//! El proceso de una máquina. Nace, hace lo que pide el supervisor y muere con ella o con él.

use crate::AGENT_CHANNEL;
use crate::console::Console;
use crate::control::{Control, ControlError, Reply, Request};
use mt_protocol::GATEWAY_ADDRESS;
use mt_vm::{
    BlankLayer, Config, Connector, Fresh, Host, Image, Initramfs, Kicker, Line, Machine, Net,
    Outcome, Overlay, Template, Vsock,
};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process;
use std::thread;

#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error(transparent)]
    Machine(#[from] mt_vm::Error),
    #[error("reading the {0}: {1}")]
    File(&'static str, #[source] io::Error),
    #[error("the {0} does not fit in the memory of the machine")]
    TooLarge(&'static str),
    #[error("opening the channel with the agent: {0}")]
    Channel(#[source] io::Error),
    #[error("setting up the network: {0}")]
    Network(#[source] io::Error),
    #[error("the first request has to create the machine and bring its files")]
    Request,
}

type Started = (Machine<Console>, Option<Connector>);

/// Atiende a un supervisor hasta que la máquina acabe. Si el supervisor desaparece antes, termina el
/// proceso entero: nadie más puede usar la máquina.
///
/// Encierra el proceso antes de leer nada, así que hay que llamarla sin más hilos en marcha.
pub fn serve(supervisor: UnixStream) -> Result<(), ControlError> {
    let control = Control::new(supervisor)?;
    let host = match prepare() {
        Ok(host) => host,
        Err(error) => return control.send(&Reply::Failed(error.to_string()), &[]),
    };
    let Some((request, files)) = control.receive(None)? else {
        return Ok(());
    };
    let console = Console::new(matches!(request, Request::Boot { verbose: true, .. }));
    let (mut machine, connector) = match start(&host, request, files, console.clone()) {
        Ok(started) => started,
        Err(error) => return control.send(&Reply::Failed(error.to_string()), &[]),
    };
    control.send(&Reply::Started, &[])?;
    let requests = control.try_clone()?;
    let kicker = machine.kicker();
    // Suelto a propósito: espera en el socket, y el proceso acaba sin él.
    thread::spawn(move || listen(&requests, connector.as_ref(), &kicker));

    let stopped = |reason: String| Reply::Stopped {
        reason,
        console: console.tail(),
    };
    let reply = match machine.run() {
        // Solo la corta `listen`, y solo para congelarla.
        Ok(Outcome::Interrupted) => match machine.freeze() {
            Ok(template) => {
                let (state, files) = template.export();
                return control.send(&Reply::Frozen(Box::new(state)), &files);
            }
            Err(error) => Reply::Failed(error.to_string()),
        },
        Ok(Outcome::Finished) => stopped("the guest shut down".to_owned()),
        Err(error) => stopped(error.to_string()),
    };
    control.send(&reply, &[])
}

/// Abre lo único que no puede traer el supervisor y cierra la puerta.
fn prepare() -> Result<Host, mt_vm::Error> {
    let host = Host::open()?;
    mt_vm::enclose()?;
    Ok(host)
}

/// Lo que pide el supervisor con la máquina en marcha.
fn listen(control: &Control, connector: Option<&Connector>, kicker: &Kicker) {
    loop {
        match control.receive(None) {
            Ok(Some((Request::Connect, files))) => {
                let stream = <[OwnedFd; 1]>::try_from(files);
                if let (Some(connector), Ok([stream])) = (connector, stream) {
                    // Si la máquina ya paró, el socket se cierra y quien lo pidió lo ve.
                    let _ = connector.hand_over(stream.into());
                }
            }
            Ok(Some((Request::Freeze, _))) => return kicker.kick(),
            Ok(Some((Request::Boot { .. } | Request::Clone { .. }, _))) | Ok(None) | Err(_) => {
                process::exit(0)
            }
        }
    }
}

fn start(
    host: &Host,
    request: Request,
    mut files: Vec<OwnedFd>,
    console: Console,
) -> Result<Started, StartError> {
    let online = matches!(
        request,
        Request::Boot { online: true, .. } | Request::Clone { online: true, .. }
    );
    let line = if online {
        Some(Line::from(files.pop().ok_or(StartError::Request)?))
    } else {
        None
    };
    let net = || Net::new(GATEWAY_ADDRESS, line).map_err(StartError::Network);
    match request {
        Request::Boot {
            memory,
            cpus,
            command_line,
            verbose: _,
            online: _,
        } => {
            let [kernel, init, base, writable, read_only] =
                <[OwnedFd; 5]>::try_from(files).map_err(|_| StartError::Request)?;
            let kernel = read("kernel", kernel, memory)?;
            let initramfs = Initramfs::with_init(&read("init", init, memory)?)?.finish()?;
            let disk = Image::new(base.into())
                .and_then(|image| Overlay::new(image, blank(writable, read_only)))
                .map_err(|error| StartError::File("disk", error))?;
            let (vsock, connector) = Vsock::new(AGENT_CHANNEL).map_err(StartError::Channel)?;
            let config = Config {
                memory,
                cpus,
                disk: Some(disk),
                vsock: Some(vsock),
                net: Some(net()?),
            };
            let machine =
                Machine::linux(host, config, &kernel, &initramfs, &command_line, console)?;
            Ok((machine, Some(connector)))
        }
        Request::Clone { state, online: _ } => {
            let layer = if state.has_disk() {
                let read_only = files.pop().ok_or(StartError::Request)?;
                let writable = files.pop().ok_or(StartError::Request)?;
                Some(blank(writable, read_only))
            } else {
                None
            };
            let has_channel = state.has_channel();
            let net = state.has_network().then(net).transpose()?;
            let template = Template::import(*state, files)?;
            let (vsock, connector) = if has_channel {
                Some(Vsock::new(AGENT_CHANNEL).map_err(StartError::Channel)?).unzip()
            } else {
                (None, None)
            };
            let fresh = Fresh { layer, vsock, net };
            let machine = Machine::from_template(host, &template, fresh, console)?;
            Ok((machine, connector))
        }
        Request::Connect | Request::Freeze => Err(StartError::Request),
    }
}

fn blank(writable: OwnedFd, read_only: OwnedFd) -> BlankLayer {
    BlankLayer {
        writable: writable.into(),
        read_only: read_only.into(),
    }
}

/// Lee un fichero que tiene que caber en la memoria de la máquina. Si no, se niega antes de llenar la de
/// aquí: basta con equivocarse y dar una imagen de disco por kernel.
fn read(name: &'static str, file: OwnedFd, limit: u64) -> Result<Vec<u8>, StartError> {
    let mut contents = Vec::new();
    let read = File::from(file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut contents)
        .map_err(|error| StartError::File(name, error))?;
    if read as u64 > limit {
        return Err(StartError::TooLarge(name));
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_file_has_to_fit() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"kernel").unwrap();
        let open = || OwnedFd::from(File::open(file.path()).unwrap());
        assert_eq!(read("kernel", open(), 6).unwrap(), b"kernel");
        let result = read("kernel", open(), 5);
        assert!(matches!(result, Err(StartError::TooLarge("kernel"))));
    }
}
