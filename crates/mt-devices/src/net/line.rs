//! Por dónde pide una máquina sus conexiones. Ella no puede abrir ninguna (ADR 0003): dice a dónde quiere
//! ir y, si le dejan, recibe el socket ya conectado.

use rustix::io::Errno;
use rustix::net::sockopt::set_socket_send_buffer_size;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recv, recvmsg, send, sendmsg,
    socketpair,
};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::{SocketAddrV4, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// Número de llamada, dirección y puerto.
const CALL_SIZE: usize = 10;
const ID_SIZE: usize = 4;
const FILES_SPACE: usize = rustix::cmsg_space!(ScmRights(1));

/// El lado de la máquina. Nunca espera.
#[derive(Debug)]
pub struct Line(OwnedFd);

/// El lado de quien decide. Lo que llega por aquí no es de fiar.
#[derive(Debug)]
pub struct Switchboard(OwnedFd);

/// Una máquina quiere conectarse a `address`.
#[derive(Debug)]
pub struct Call {
    id: u32,
    pub address: SocketAddrV4,
}

/// La contestación a una llamada: el socket, o nada si no puede ser.
#[derive(Debug)]
pub(super) struct Answer {
    pub id: u32,
    pub stream: Option<TcpStream>,
}

impl Line {
    pub fn new() -> io::Result<(Self, Switchboard)> {
        // De mensajes enteros: ni se parten ni se juntan.
        let (line, switchboard) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        // El kernel lo sube a su mínimo, unas pocas respuestas. Cada una lleva un descriptor en vuelo, y de
        // esos hay un tope para todo el usuario: una máquina que no los recoja no puede gastarlo.
        set_socket_send_buffer_size(&switchboard, 1)?;
        Ok((Self(line), Switchboard(switchboard)))
    }

    pub(super) fn call(&self, id: u32, address: SocketAddrV4) -> io::Result<()> {
        let [i0, i1, i2, i3] = id.to_le_bytes();
        let [a0, a1, a2, a3] = address.ip().octets();
        let [p0, p1] = address.port().to_le_bytes();
        let message: [u8; CALL_SIZE] = [i0, i1, i2, i3, a0, a1, a2, a3, p0, p1];
        retry(|| send(&self.0, &message, SendFlags::DONTWAIT | SendFlags::NOSIGNAL))?;
        Ok(())
    }

    /// La siguiente contestación, si ha llegado ya.
    pub(super) fn answer(&self) -> io::Result<Option<Answer>> {
        let mut id = [0; ID_SIZE];
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let flags = RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC;
        let received = retry(|| {
            let mut parts = [IoSliceMut::new(&mut id)];
            recvmsg(&self.0, &mut parts, &mut ancillary, flags)
        });
        match received {
            Ok(received) if received.bytes == ID_SIZE => {}
            Ok(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Err(Errno::AGAIN) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let mut files = ancillary.drain().filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(files) => Some(files),
            _ => None,
        });
        let stream = files.next().and_then(|mut files| files.next());
        Ok(Some(Answer {
            id: u32::from_le_bytes(id),
            stream: stream.map(TcpStream::from),
        }))
    }
}

impl AsFd for Line {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Para el proceso de la máquina, que recibe la suya ya hecha.
impl From<OwnedFd> for Line {
    fn from(fd: OwnedFd) -> Self {
        Self(fd)
    }
}

impl Switchboard {
    /// Espera la siguiente llamada. `None` cuando ya no habrá más: la máquina ha acabado o no habla como
    /// debe.
    pub fn next_call(&self) -> io::Result<Option<Call>> {
        // Un byte de más, para notar los mensajes largos.
        let mut message = [0; CALL_SIZE + 1];
        let received = retry(|| recv(&self.0, &mut message[..], RecvFlags::empty()));
        let (_, len) = match received {
            Err(Errno::CONNRESET) => return Ok(None),
            received => received?,
        };
        let [i0, i1, i2, i3, a0, a1, a2, a3, p0, p1, _] = message;
        Ok((len == CALL_SIZE).then(|| Call {
            id: u32::from_le_bytes([i0, i1, i2, i3]),
            address: SocketAddrV4::new([a0, a1, a2, a3].into(), u16::from_le_bytes([p0, p1])),
        }))
    }

    /// Entrega el socket, o dice que no. Espera si la máquina tiene respuestas sin recoger.
    pub fn answer(&self, call: &Call, stream: Option<BorrowedFd<'_>>) -> io::Result<()> {
        let files = stream.as_slice();
        let id = call.id.to_le_bytes();
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !files.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(files)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parts = [IoSlice::new(&id)];
        retry(|| sendmsg(&self.0, &parts, &mut ancillary, SendFlags::NOSIGNAL))?;
        Ok(())
    }
}

fn retry<T>(mut call: impl FnMut() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
    loop {
        match call() {
            Err(Errno::INTR) => {}
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};

    const ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 0x5678);

    #[test]
    fn a_call_gets_its_socket_or_a_no() {
        let (line, switchboard) = Line::new().unwrap();
        assert!(line.answer().unwrap().is_none());
        line.call(7, ADDRESS).unwrap();
        line.call(8, ADDRESS).unwrap();
        let calls = [(); 2].map(|()| switchboard.next_call().unwrap().unwrap());
        assert_eq!(calls[0].address, ADDRESS);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (theirs, _) = listener.accept().unwrap();
        // Al revés de como llegaron.
        switchboard.answer(&calls[1], None).unwrap();
        switchboard.answer(&calls[0], Some(theirs.as_fd())).unwrap();
        drop(theirs);
        let no = line.answer().unwrap().unwrap();
        assert!(no.id == 8 && no.stream.is_none());
        let yes = line.answer().unwrap().unwrap();
        assert_eq!(yes.id, 7);
        yes.stream.unwrap().write_all(b"hi").unwrap();
        let mut heard = String::new();
        ours.read_to_string(&mut heard).unwrap();
        assert_eq!(heard, "hi");
    }

    #[test]
    fn nonsense_ends_the_conversation() {
        for len in [0, CALL_SIZE - 1, CALL_SIZE + 1, 4096] {
            let (line, switchboard) = Line::new().unwrap();
            send(&line, &vec![0; len], SendFlags::empty()).unwrap();
            assert!(switchboard.next_call().unwrap().is_none(), "{len}");
        }
        let (line, switchboard) = Line::new().unwrap();
        drop(line);
        assert!(switchboard.next_call().unwrap().is_none());
        let (line, switchboard) = Line::new().unwrap();
        drop(switchboard);
        assert!(line.answer().is_err());
        assert!(line.call(1, ADDRESS).is_err());
    }

    #[test]
    fn neither_side_piles_up_what_the_other_ignores() {
        let (line, switchboard) = Line::new().unwrap();
        let mut calls = 0;
        while line.call(calls, ADDRESS).is_ok() {
            calls += 1;
        }
        assert!(calls < 1000, "{calls}");
        let call = switchboard.next_call().unwrap().unwrap();
        let file = tempfile::tempfile().unwrap();
        let sender = std::thread::spawn(move || {
            let answers =
                (0..).take_while(|_| switchboard.answer(&call, Some(file.as_fd())).is_ok());
            answers.count()
        });
        // Se queda esperando con pocas en vuelo, y se entera de que la máquina ha acabado.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!sender.is_finished());
        drop(line);
        let answers = sender.join().unwrap();
        assert!((1..64).contains(&answers), "{answers}");
    }
}
