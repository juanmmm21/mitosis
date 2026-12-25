use crate::{files, identity, run, search};
use mt_protocol::{AGENT_PORT, FromGuest, ProtocolError, READY_PORT, ToGuest};
use mt_protocol::{read_message, write_message};
use std::convert::Infallible;
use std::io;
use std::thread;
use vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockListener, VsockStream};

/// Por qué no se pudo cumplir una petición.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    /// Se le cuenta a quien la pidió.
    #[error("{0}")]
    Refused(String),
    /// La conexión ya no sirve para contar nada.
    #[error(transparent)]
    Connection(#[from] ProtocolError),
}

impl RequestError {
    pub fn refused(action: &str, error: &io::Error) -> Self {
        Self::Refused(format!("{action}: {error}"))
    }
}

/// Si la máquina se creó con un canal hacia fuera.
pub fn has_channel() -> bool {
    vsock::get_local_cid().is_ok_and(|cid| cid != VMADDR_CID_ANY)
}

pub fn serve() -> io::Result<Infallible> {
    let listener = VsockListener::bind_with_cid_port(VMADDR_CID_ANY, AGENT_PORT)?;
    announce()?;
    loop {
        let (stream, _) = listener.accept()?;
        let worker = thread::Builder::new().spawn(move || {
            if let Err(error) = answer(&stream) {
                eprintln!("mitosis: request failed: {error}");
            }
        });
        // Sin hilo la conexión se cierra sola, y quien llamó lo ve.
        if let Err(error) = worker {
            eprintln!("mitosis: cannot start a worker: {error}");
        }
    }
}

/// Avisa al hipervisor de que ya hay quien conteste. La llamada siempre se rechaza.
fn announce() -> io::Result<()> {
    match VsockStream::connect_with_cid_port(VMADDR_CID_HOST, READY_PORT) {
        Err(error) if error.kind() != io::ErrorKind::ConnectionReset => Err(error),
        _ => Ok(()),
    }
}

fn answer(mut stream: &VsockStream) -> Result<(), ProtocolError> {
    let result = match read_message(&mut stream)? {
        None => return Ok(()),
        Some(ToGuest::Run(command)) => run::run(stream, &command),
        Some(ToGuest::ReadFile { path }) => files::read(stream, &path),
        Some(ToGuest::WriteFile { path, mode }) => files::write(stream, &path, mode),
        Some(ToGuest::Search(request)) => search::search(stream, &request),
        Some(ToGuest::Renew(renewal)) => match identity::renew(&renewal) {
            Ok(()) => write_message(&mut stream, &FromGuest::Done).map_err(Into::into),
            Err(error) => Err(RequestError::Refused(error.to_string())),
        },
        Some(ToGuest::Input(_) | ToGuest::InputEnd) => {
            Err(RequestError::Refused("input without a request".to_owned()))
        }
    };
    match result {
        Ok(()) => Ok(()),
        Err(RequestError::Refused(reason)) => {
            write_message(&mut stream, &FromGuest::Failed(reason))
        }
        Err(RequestError::Connection(error)) => Err(error),
    }
}
