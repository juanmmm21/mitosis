//! Por dónde pide una máquina lo que necesita de fuera. Ella no puede abrir ninguna conexión (ADR 0003):
//! dice a dónde quiere ir y, si le dejan, recibe el socket ya conectado. Tampoco puede preguntar por un
//! nombre.

use super::name::{Lookup, MAX_NAME, Name};
use crate::waker::{Interest, Source};
use rustix::event::PollFlags;
use rustix::io::Errno;
use rustix::net::sockopt::set_socket_send_buffer_size;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recv, recvmsg, send, sendmsg,
    socketpair,
};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

/// Número de llamada y qué clase de mensaje es. Detrás va lo propio de cada una.
const HEADER_SIZE: usize = 5;
/// Dirección y puerto, o el socket.
const CONNECTION: u8 = 0;
/// El nombre, o sus direcciones.
const NAME: u8 = 1;
const NAME_UNKNOWN: u8 = 2;
const NAME_FAILED: u8 = 3;

/// Las direcciones de un nombre que se cuentan; de sobra para que un programa pruebe con otra.
pub(super) const MAX_ADDRESSES: usize = 8;
const MAX_CALL: usize = HEADER_SIZE + MAX_NAME;
const MAX_ANSWER: usize = HEADER_SIZE + MAX_ADDRESSES * 4;
const FILES_SPACE: usize = rustix::cmsg_space!(ScmRights(1));

/// El lado de la máquina. Nunca espera.
#[derive(Debug)]
pub struct Line(OwnedFd);

/// El lado de quien decide. Lo que llega por aquí no es de fiar.
#[derive(Debug)]
pub struct Switchboard(OwnedFd);

/// Lo que pide una máquina.
#[derive(Debug)]
pub struct Call {
    id: u32,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Una conexión con esta dirección.
    Connect(SocketAddrV4),
    /// Las direcciones de este nombre.
    Resolve(Name),
}

/// La contestación a una llamada.
#[derive(Debug)]
pub(super) struct Answer {
    pub id: u32,
    pub reply: Reply,
}

#[derive(Debug)]
pub(super) enum Reply {
    /// El socket, o nada si no puede ser.
    Connection(Option<TcpStream>),
    Name(Lookup),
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

    fn call(&self, id: u32, request: &Request) -> io::Result<()> {
        let mut message = Vec::with_capacity(MAX_CALL);
        message.extend(id.to_le_bytes());
        match request {
            Request::Connect(address) => {
                message.push(CONNECTION);
                message.extend(address.ip().octets());
                message.extend(address.port().to_le_bytes());
            }
            Request::Resolve(name) => {
                message.push(NAME);
                message.extend(name.as_str().as_bytes());
            }
        }
        retry(|| send(&self.0, &message, SendFlags::DONTWAIT | SendFlags::NOSIGNAL))?;
        Ok(())
    }

    /// La siguiente contestación, si ha llegado ya.
    fn answer(&self) -> io::Result<Option<Answer>> {
        // Un byte de más, para notar los mensajes largos.
        let mut message = [0; MAX_ANSWER + 1];
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let flags = RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC;
        let received = retry(|| {
            let mut parts = [IoSliceMut::new(&mut message)];
            recvmsg(&self.0, &mut parts, &mut ancillary, flags)
        });
        let len = match received {
            Ok(received) => received.bytes,
            Err(Errno::AGAIN) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut files = ancillary.drain().filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(files) => Some(files),
            _ => None,
        });
        let stream = files.next().and_then(|mut files| files.next());
        let nonsense = || io::Error::from(io::ErrorKind::UnexpectedEof);
        let (id, kind, rest) = split(&message, len).ok_or_else(nonsense)?;
        let reply = match kind {
            CONNECTION => Reply::Connection(stream.map(TcpStream::from)),
            NAME if rest.len() <= MAX_ADDRESSES * 4 => {
                let addresses = rest.as_chunks::<4>().0;
                let addresses = addresses.iter().copied().map(Ipv4Addr::from);
                Reply::Name(Lookup::Addresses(addresses.collect()))
            }
            NAME_UNKNOWN => Reply::Name(Lookup::Unknown),
            NAME_FAILED => Reply::Name(Lookup::Failed),
            _ => return Err(nonsense()),
        };
        Ok(Some(Answer { id, reply }))
    }
}

/// Número, clase y contenido de un mensaje de `len` bytes.
fn split(message: &[u8], len: usize) -> Option<(u32, u8, &[u8])> {
    let (header, rest) = message.get(..len)?.split_first_chunk::<HEADER_SIZE>()?;
    let [i0, i1, i2, i3, kind] = *header;
    Some((u32::from_le_bytes([i0, i1, i2, i3]), kind, rest))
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
        let mut message = [0; MAX_CALL + 1];
        let received = retry(|| recv(&self.0, &mut message[..], RecvFlags::empty()));
        let (_, len) = match received {
            Err(Errno::CONNRESET) => return Ok(None),
            received => received?,
        };
        let call = split(&message, len).and_then(|(id, kind, rest)| {
            let request = match (kind, rest) {
                (CONNECTION, &[a0, a1, a2, a3, p0, p1]) => Request::Connect(SocketAddrV4::new(
                    [a0, a1, a2, a3].into(),
                    u16::from_le_bytes([p0, p1]),
                )),
                (NAME, name) => Request::Resolve(Name::new(str::from_utf8(name).ok()?)?),
                _ => return None,
            };
            Some(Call { id, request })
        });
        Ok(call)
    }

    /// Entrega el socket, o dice que no. Espera si la máquina tiene respuestas sin recoger.
    pub fn connected(&self, call: &Call, stream: Option<BorrowedFd<'_>>) -> io::Result<()> {
        self.answer(call, CONNECTION, &[], stream)
    }

    /// Dice lo que se sabe del nombre, con [`MAX_ADDRESSES`] direcciones como mucho. Espera igual.
    pub fn resolved(&self, call: &Call, lookup: &Lookup) -> io::Result<()> {
        match lookup {
            Lookup::Addresses(addresses) => {
                let addresses = addresses.iter().take(MAX_ADDRESSES);
                let addresses: Vec<u8> = addresses.flat_map(Ipv4Addr::octets).collect();
                self.answer(call, NAME, &addresses, None)
            }
            Lookup::Unknown => self.answer(call, NAME_UNKNOWN, &[], None),
            Lookup::Failed => self.answer(call, NAME_FAILED, &[], None),
        }
    }

    fn answer(
        &self,
        call: &Call,
        kind: u8,
        rest: &[u8],
        file: Option<BorrowedFd<'_>>,
    ) -> io::Result<()> {
        let files = file.as_slice();
        let [i0, i1, i2, i3] = call.id.to_le_bytes();
        let header = [i0, i1, i2, i3, kind];
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !files.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(files)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parts = [&header, rest].map(IoSlice::new);
        retry(|| sendmsg(&self.0, &parts, &mut ancillary, SendFlags::NOSIGNAL))?;
        Ok(())
    }
}

/// Lleva la cuenta de lo que ha pedido la máquina.
#[derive(Debug)]
pub(super) struct Operator {
    /// Sin línea no hay a quién pedirle nada.
    line: Option<Arc<Line>>,
    next_call: u32,
    /// Llamadas sin contestar, aunque ya no interesen.
    unanswered: usize,
}

/// Fuera ya no hay nadie: ni contestarán lo pendiente ni se puede pedir más.
#[derive(Debug)]
pub(super) struct HungUp;

impl Operator {
    pub fn new(line: Option<Line>) -> Self {
        Self {
            line: line.map(Arc::new),
            next_call: 0,
            unanswered: 0,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.line.is_none()
    }

    /// Pide algo y devuelve el número que traerá la contestación. `None` si no se puede pedir.
    pub fn call(&mut self, request: &Request) -> Option<u32> {
        let id = self.next_call;
        self.line.as_ref()?.call(id, request).ok()?;
        self.next_call = id.wrapping_add(1);
        self.unanswered += 1;
        Some(id)
    }

    /// La siguiente contestación, si ha llegado ya.
    pub fn answer(&mut self) -> Result<Option<Answer>, HungUp> {
        let Some(line) = self.line.as_ref().filter(|_| self.unanswered > 0) else {
            return Ok(None);
        };
        match line.answer() {
            Ok(answer) => {
                self.unanswered -= usize::from(answer.is_some());
                Ok(answer)
            }
            Err(_) => {
                self.line = None;
                self.unanswered = 0;
                Err(HungUp)
            }
        }
    }

    pub fn watch(&self, interest: &mut Interest) {
        if let Some(line) = self.line.as_ref().filter(|_| self.unanswered > 0) {
            interest.watch(Arc::clone(line) as Source, PollFlags::IN);
        }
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
    use std::net::TcpListener;

    const REQUEST: Request = Request::Connect(SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 0x5678));

    #[test]
    fn a_call_gets_its_socket_or_a_no() {
        let (line, switchboard) = Line::new().unwrap();
        assert!(line.answer().unwrap().is_none());
        line.call(7, &REQUEST).unwrap();
        line.call(8, &REQUEST).unwrap();
        let calls = [(); 2].map(|()| switchboard.next_call().unwrap().unwrap());
        assert_eq!(calls[0].request, REQUEST);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (theirs, _) = listener.accept().unwrap();
        // Al revés de como llegaron.
        switchboard.connected(&calls[1], None).unwrap();
        switchboard
            .connected(&calls[0], Some(theirs.as_fd()))
            .unwrap();
        drop(theirs);
        let no = line.answer().unwrap().unwrap();
        assert!(no.id == 8 && matches!(no.reply, Reply::Connection(None)));
        let yes = line.answer().unwrap().unwrap();
        assert_eq!(yes.id, 7);
        let Reply::Connection(Some(mut stream)) = yes.reply else {
            panic!("no socket")
        };
        stream.write_all(b"hi").unwrap();
        drop(stream);
        let mut heard = String::new();
        ours.read_to_string(&mut heard).unwrap();
        assert_eq!(heard, "hi");
    }

    #[test]
    fn a_name_gets_its_addresses_or_a_reason() {
        let (line, switchboard) = Line::new().unwrap();
        let longest = [&"a.".repeat(126)[..], "b"].concat();
        assert_eq!(longest.len(), MAX_NAME);
        for text in ["crates.io", &longest] {
            let request = Request::Resolve(Name::new(text).unwrap());
            line.call(3, &request).unwrap();
            assert_eq!(switchboard.next_call().unwrap().unwrap().request, request);
        }
        line.call(9, &REQUEST).unwrap();
        let call = switchboard.next_call().unwrap().unwrap();
        let many: Vec<_> = (0..20).map(|n| Ipv4Addr::new(1, 2, 3, n)).collect();
        let few = Lookup::Addresses(many[..MAX_ADDRESSES].to_vec());
        for (told, heard) in [
            (Lookup::Addresses(many), &few),
            (Lookup::Addresses(vec![]), &Lookup::Addresses(vec![])),
            (Lookup::Unknown, &Lookup::Unknown),
            (Lookup::Failed, &Lookup::Failed),
        ] {
            switchboard.resolved(&call, &told).unwrap();
            let answer = line.answer().unwrap().unwrap();
            assert_eq!(answer.id, 9);
            assert!(matches!(&answer.reply, Reply::Name(lookup) if lookup == heard));
        }
    }

    #[test]
    fn nonsense_ends_the_conversation() {
        for message in [
            &[][..],
            &[0; HEADER_SIZE - 1],
            &[0; HEADER_SIZE + 5],
            &[0; HEADER_SIZE + 7],
            &[0; 4096],
            &[0, 0, 0, 0, NAME],
            b"\0\0\0\0\x01two words",
            b"\0\0\0\0\x01\xff",
            &[&[0, 0, 0, 0, NAME][..], &[b'a'; 4096]].concat(),
            b"\0\0\0\0\x07name",
        ] {
            let (line, switchboard) = Line::new().unwrap();
            send(&line, message, SendFlags::empty()).unwrap();
            assert!(switchboard.next_call().unwrap().is_none(), "{message:?}");
        }
        let (line, switchboard) = Line::new().unwrap();
        drop(line);
        assert!(switchboard.next_call().unwrap().is_none());
        let (line, switchboard) = Line::new().unwrap();
        drop(switchboard);
        assert!(line.answer().is_err());
        assert!(line.call(1, &REQUEST).is_err());
    }

    #[test]
    fn an_answer_that_does_not_fit_is_nonsense() {
        let (line, switchboard) = Line::new().unwrap();
        let most = [&[0, 0, 0, 0, NAME][..], &[1; MAX_ADDRESSES * 4]].concat();
        send(&switchboard.0, &most, SendFlags::empty()).unwrap();
        assert!(line.answer().unwrap().is_some());
        // Un solo byte de más ya no se puede tomar por un mensaje recortado que vale.
        for extra in [1, 4, 400] {
            let (line, switchboard) = Line::new().unwrap();
            let message = [&most[..], &vec![1; extra]].concat();
            send(&switchboard.0, &message, SendFlags::empty()).unwrap();
            assert!(line.answer().is_err(), "{extra}");
        }
        let (line, switchboard) = Line::new().unwrap();
        let name = [&[0, 0, 0, 0, NAME][..], "a.".repeat(127).as_bytes()].concat();
        assert_eq!(name.len(), MAX_CALL + 1);
        send(&line, &name, SendFlags::empty()).unwrap();
        assert!(switchboard.next_call().unwrap().is_none());
    }

    #[test]
    fn only_an_operator_with_calls_listens() {
        let (line, switchboard) = Line::new().unwrap();
        let mut operator = Operator::new(Some(line));
        let is_idle = |operator: &Operator| {
            let mut interest = Interest::default();
            operator.watch(&mut interest);
            interest.is_idle()
        };
        assert!(is_idle(&operator));
        assert_eq!(operator.call(&REQUEST), Some(0));
        assert!(!is_idle(&operator));
        let call = switchboard.next_call().unwrap().unwrap();
        switchboard.connected(&call, None).unwrap();
        assert_eq!(operator.answer().unwrap().unwrap().id, 0);
        assert!(is_idle(&operator));
        // Que se vaya quien decide no le importa a quien no espera nada.
        drop(switchboard);
        assert!(operator.answer().unwrap().is_none());
        assert!(!operator.is_closed());
        assert_eq!(operator.call(&REQUEST), None);
    }

    #[test]
    fn neither_side_piles_up_what_the_other_ignores() {
        let (line, switchboard) = Line::new().unwrap();
        let mut calls = 0;
        while line.call(calls, &REQUEST).is_ok() {
            calls += 1;
        }
        assert!(calls < 1000, "{calls}");
        let call = switchboard.next_call().unwrap().unwrap();
        let file = tempfile::tempfile().unwrap();
        let sender = std::thread::spawn(move || {
            let answers =
                (0..).take_while(|_| switchboard.connected(&call, Some(file.as_fd())).is_ok());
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
