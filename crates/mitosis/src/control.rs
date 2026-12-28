//! Lo que se dicen el supervisor y el proceso de cada máquina, con descriptores de por medio.
//!
//! Un mensaje es la longitud en 32 bits, con los descriptores pegados a ella, y el contenido.

use mt_vm::TemplateState;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Tope del kernel para un solo envío.
const MAX_FILES: usize = 253;
/// Sobra para el mapa de bloques de cientos de capas. Ya leído ocupa hasta ocho veces más, porque un número
/// pequeño viaja en un byte.
const MAX_CONTENTS: usize = 16 << 20;
const LENGTH_SIZE: usize = 4;
const FILES_SPACE: usize = rustix::cmsg_space!(ScmRights(MAX_FILES));
/// Lo que se espera a que el otro lado haga sitio.
const SEND_LIMIT: Duration = Duration::from_secs(10);

/// Lo que pide el supervisor. El primer mensaje crea la máquina.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    /// Con cinco ficheros: kernel, init, imagen del disco y los dos de una capa vacía.
    Boot {
        memory: u64,
        cpus: u8,
        command_line: String,
        /// Sacar la consola por la salida de errores.
        verbose: bool,
        /// Detrás va un fichero más: la línea por la que pide conexiones.
        online: bool,
    },
    /// Con los ficheros de la plantilla y, si tiene disco, los dos de una capa vacía.
    Clone {
        state: Box<TemplateState>,
        /// Como en `Boot`.
        online: bool,
    },
    /// Con un socket que hay que conectar al agente.
    Connect,
    Freeze,
}

/// Lo que contesta el proceso de la máquina.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Started,
    /// Con los ficheros de la plantilla. Es lo último que dice.
    Frozen(Box<TemplateState>),
    Failed(String),
    /// La máquina paró sin que nadie lo pidiera.
    Stopped {
        reason: String,
        console: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("no answer in time")]
    TimedOut,
    #[error("message of {0} bytes is too large")]
    TooLarge(usize),
    #[error("{0} files do not fit in one message")]
    TooManyFiles(usize),
    #[error("malformed message: {0}")]
    Malformed(#[from] postcard::Error),
    #[error("message with contents or files that do not belong to it")]
    Mismatch,
}

type Result<T> = std::result::Result<T, ControlError>;

#[derive(Debug)]
pub(crate) struct Control {
    socket: UnixStream,
}

impl Control {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_write_timeout(Some(SEND_LIMIT))?;
        Ok(Self { socket })
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Self::new(self.socket.try_clone()?)
    }

    pub fn send<M: Serialize>(&self, message: &M, files: &[BorrowedFd<'_>]) -> Result<()> {
        let contents = postcard::to_stdvec(message)?;
        if contents.len() > MAX_CONTENTS {
            return Err(ControlError::TooLarge(contents.len()));
        }
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if files.len() > MAX_FILES
            || (!files.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(files)))
        {
            return Err(ControlError::TooManyFiles(files.len()));
        }
        let length = (contents.len() as u32).to_le_bytes();
        let sent = loop {
            let parts = [IoSlice::new(&length)];
            match sendmsg(&self.socket, &parts, &mut ancillary, SendFlags::NOSIGNAL) {
                Err(rustix::io::Errno::INTR) => {}
                other => break other.map_err(|error| timed(error.into()))?,
            }
        };
        let mut socket = &self.socket;
        socket.write_all(&length[sent..]).map_err(timed)?;
        socket.write_all(&contents).map_err(timed)
    }

    /// Lee un mensaje entero. `None` si el otro lado cerró entre mensajes.
    pub fn receive<M: DeserializeOwned>(
        &self,
        limit: Option<Duration>,
    ) -> Result<Option<(M, Vec<OwnedFd>)>> {
        // Un plazo que no cabe en el reloj es como no tenerlo.
        let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
        let mut files = Vec::new();
        let mut length = [0; LENGTH_SIZE];
        let mut done = 0;
        while done < LENGTH_SIZE {
            self.wait_until(deadline)?;
            match self.receive_part(&mut length[done..], &mut files)? {
                0 if done == 0 => return Ok(None),
                0 => return Err(io::Error::from(ErrorKind::UnexpectedEof).into()),
                count => done += count,
            }
        }
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_CONTENTS {
            return Err(ControlError::TooLarge(length));
        }
        let mut contents = Vec::new();
        let mut chunk = [0; 16 << 10];
        while contents.len() < length {
            self.wait_until(deadline)?;
            let wanted = chunk.len().min(length - contents.len());
            match (&self.socket).read(&mut chunk[..wanted]) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof).into()),
                Ok(count) => contents.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(timed(error)),
            }
        }
        match postcard::take_from_bytes(&contents)? {
            (message, []) => Ok(Some((message, files))),
            _ => Err(ControlError::Mismatch),
        }
    }

    fn receive_part(&self, out: &mut [u8], files: &mut Vec<OwnedFd>) -> Result<usize> {
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let received = loop {
            let mut parts = [IoSliceMut::new(out)];
            let flags = RecvFlags::CMSG_CLOEXEC;
            match recvmsg(&self.socket, &mut parts, &mut ancillary, flags) {
                Err(rustix::io::Errno::INTR) => {}
                other => break other.map_err(|error| timed(error.into()))?,
            }
        };
        for message in ancillary.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = message {
                files.extend(received);
            }
        }
        // Pasa, por ejemplo, al llegar al tope de descriptores del proceso.
        if received.flags.contains(ReturnFlags::CTRUNC) {
            return Err(ControlError::Mismatch);
        }
        Ok(received.bytes)
    }

    /// Prepara el socket para que la siguiente lectura no pase de `deadline`.
    fn wait_until(&self, deadline: Option<Instant>) -> Result<()> {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Err(ControlError::TimedOut);
        }
        Ok(self.socket.set_read_timeout(left)?)
    }
}

/// Así cuenta el kernel que se ha pasado el plazo de un socket.
fn timed(error: io::Error) -> ControlError {
    if error.kind() == ErrorKind::WouldBlock {
        ControlError::TimedOut
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;

    const LIMIT: Option<Duration> = Some(Duration::from_secs(5));

    fn pair() -> (Control, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        (Control::new(ours).unwrap(), theirs)
    }

    #[test]
    fn messages_keep_their_own_files() {
        let (control, theirs) = pair();
        let other = Control::new(theirs).unwrap();
        let files: Vec<File> = (0..MAX_FILES as u8)
            .map(|n| {
                let file = tempfile::tempfile().unwrap();
                file.write_all_at(&[n], 0).unwrap();
                file
            })
            .collect();
        let borrowed: Vec<_> = files.iter().map(AsFd::as_fd).collect();
        let long = "x".repeat(100_000);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                control.send(&long, &borrowed).unwrap();
                control.send(&"second", &borrowed[7..8]).unwrap();
                control.send(&"third", &[]).unwrap();
            });
            for (text, expected) in [(&long[..], 0..MAX_FILES), ("second", 7..8), ("third", 0..0)] {
                let (message, files) = other.receive::<String>(LIMIT).unwrap().unwrap();
                assert!(message == text);
                let marks = files.into_iter().map(|file| {
                    let mut mark = [0];
                    File::from(file).read_exact_at(&mut mark, 0).unwrap();
                    usize::from(mark[0])
                });
                assert!(marks.eq(expected));
            }
        });
        let too_many = vec![files[0].as_fd(); MAX_FILES + 1];
        let refused = control.send(&"x", &too_many);
        assert!(matches!(refused, Err(ControlError::TooManyFiles(_))));
        drop(control);
        assert!(other.receive::<String>(LIMIT).unwrap().is_none());
    }

    #[test]
    fn nonsense_from_the_other_side_is_an_error() {
        let receive = |bytes: &[u8]| {
            let (control, mut theirs) = pair();
            theirs.write_all(bytes).unwrap();
            drop(theirs);
            control.receive::<Reply>(LIMIT).map(|_| ())
        };
        assert!(receive(&[]).is_ok());
        assert!(receive(&[1, 0, 0, 0, 0]).is_ok());
        assert!(matches!(receive(&[1, 0]), Err(ControlError::Io(_))));
        assert!(matches!(
            receive(&[9, 0, 0, 0, 0]),
            Err(ControlError::Io(_))
        ));
        assert!(matches!(
            receive(&[0xff; 4]),
            Err(ControlError::TooLarge(_))
        ));
        assert!(matches!(
            receive(&[1, 0, 0, 0, 99]),
            Err(ControlError::Malformed(_))
        ));
        assert!(matches!(
            receive(&[2, 0, 0, 0, 0, 0]),
            Err(ControlError::Mismatch)
        ));
    }

    #[test]
    fn a_silent_or_slow_side_runs_out_of_time() {
        let (control, mut theirs) = pair();
        let limit = Some(Duration::from_millis(60));
        let silent = control.receive::<Reply>(limit);
        assert!(matches!(silent, Err(ControlError::TimedOut)));
        // Un byte de vez en cuando no estira el plazo.
        std::thread::spawn(move || {
            theirs.write_all(&1000u32.to_le_bytes()).unwrap();
            while theirs.write_all(&[0]).is_ok() {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let slow = control.receive::<Reply>(limit);
        assert!(matches!(slow, Err(ControlError::TimedOut)));
    }

    #[test]
    fn a_limit_beyond_the_clock_is_no_limit() {
        let (control, theirs) = pair();
        let other = Control::new(theirs).unwrap();
        control.send(&"here", &[]).unwrap();
        let (message, _) = other
            .receive::<String>(Some(Duration::MAX))
            .unwrap()
            .unwrap();
        assert_eq!(message, "here");
    }

    #[test]
    fn the_largest_message_goes_through_and_no_more() {
        let (control, theirs) = pair();
        let other = Control::new(theirs).unwrap();
        // El texto lleva delante su longitud, en cuatro bytes.
        let largest = "x".repeat(MAX_CONTENTS - 4);
        std::thread::scope(|scope| {
            scope.spawn(|| control.send(&largest, &[]).unwrap());
            let (message, _) = other.receive::<String>(LIMIT).unwrap().unwrap();
            assert!(message == largest);
        });
        let refused = control.send(&(largest + "x"), &[]);
        assert!(matches!(refused, Err(ControlError::TooLarge(_))));
    }

    proptest! {
        /// El que manda decide los bytes y dónde se parten, y aun así solo hay un mensaje o un error.
        #[test]
        fn any_bytes_are_a_message_or_an_error(
            claimed in prop_oneof![Just(None), any::<u32>().prop_map(Some)],
            parts in prop::collection::vec(prop::collection::vec(prop_oneof![0u8..6, any::<u8>()], 1..40), 0..6),
        ) {
            let (control, mut theirs) = pair();
            let len: usize = parts.iter().map(Vec::len).sum();
            theirs.write_all(&claimed.unwrap_or(len as u32).to_le_bytes()).unwrap();
            for part in &parts {
                theirs.write_all(part).unwrap();
            }
            drop(theirs);
            let first = control.receive::<Reply>(LIMIT);
            prop_assert!(!matches!(first, Ok(None) | Err(ControlError::TimedOut)));
            if claimed.is_none() && first.is_ok() {
                prop_assert!(matches!(control.receive::<Reply>(LIMIT), Ok(None)));
            }
        }
    }
}
