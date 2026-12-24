//! El proceso de una máquina. Nace, hace lo que pide el supervisor y muere con ella o con él.

use crate::AGENT_CHANNEL;
use crate::console::Console;
use crate::control::{Control, ControlError, Reply, Request};
use mt_vm::{
    Config, Connector, Fresh, Image, Initramfs, Kicker, Machine, Outcome, Overlay, Template, Vsock,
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
    #[error("opening the channel with the agent: {0}")]
    Channel(#[source] io::Error),
    #[error("the first request has to create the machine and bring its files")]
    Request,
}

type Started = (Machine<Console>, Option<Connector>);

/// Atiende a un supervisor hasta que la máquina acabe. Si el supervisor desaparece antes, termina el
/// proceso entero: nadie más puede usar la máquina.
pub fn serve(supervisor: UnixStream) -> Result<(), ControlError> {
    let control = Control::new(supervisor)?;
    let Some((request, files)) = control.receive(None)? else {
        return Ok(());
    };
    let console = Console::default();
    let (mut machine, connector) = match start(request, files, console.clone()) {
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
            Ok(Some((Request::Boot { .. } | Request::Clone(_), _))) | Ok(None) | Err(_) => {
                process::exit(0)
            }
        }
    }
}

fn start(
    request: Request,
    mut files: Vec<OwnedFd>,
    console: Console,
) -> Result<Started, StartError> {
    match request {
        Request::Boot {
            memory,
            command_line,
        } => {
            let [kernel, init, base, layer] =
                <[OwnedFd; 4]>::try_from(files).map_err(|_| StartError::Request)?;
            let kernel = read("kernel", kernel)?;
            let initramfs = Initramfs::with_init(&read("init", init)?)?.finish()?;
            let disk = Image::new(base.into())
                .and_then(|image| Overlay::new(image, layer.into()))
                .map_err(|error| StartError::File("disk", error))?;
            let (vsock, connector) =
                Vsock::new(AGENT_CHANNEL, None).map_err(StartError::Channel)?;
            let config = Config {
                memory,
                disk: Some(disk),
                vsock: Some(vsock),
            };
            let machine = Machine::linux(config, &kernel, &initramfs, &command_line, console)?;
            Ok((machine, Some(connector)))
        }
        Request::Clone(state) => {
            let layer = if state.has_disk() { files.pop() } else { None };
            let has_channel = state.has_channel();
            let template = Template::import(*state, files)?;
            let (vsock, connector) = if has_channel {
                Some(Vsock::new(AGENT_CHANNEL, None).map_err(StartError::Channel)?).unzip()
            } else {
                (None, None)
            };
            let fresh = Fresh {
                layer: layer.map(File::from),
                vsock,
            };
            let machine = Machine::from_template(&template, fresh, console)?;
            Ok((machine, connector))
        }
        Request::Connect | Request::Freeze => Err(StartError::Request),
    }
}

fn read(name: &'static str, file: OwnedFd) -> Result<Vec<u8>, StartError> {
    let mut contents = Vec::new();
    File::from(file)
        .read_to_end(&mut contents)
        .map_err(|error| StartError::File(name, error))?;
    Ok(contents)
}
