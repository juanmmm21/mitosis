use crate::console::Console;
use crate::names::Names;
use crate::{Error, MachineArgs};
use mt_protocol::ClientError::{Closed, Protocol};
use mt_protocol::{AGENT_PORT, Client, ExitStatus, Output, READY_PORT};
use mt_vm::{Image, Kicker, Machine, Outcome, Overlay, Vsock, VsockPorts};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

/// Lo que se le deja a una máquina que ha cortado la conexión para que acabe por su cuenta.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Lo que se quiere ejecutar dentro.
#[derive(Debug)]
pub struct Program {
    pub arguments: Vec<OsString>,
    pub environment: Vec<OsString>,
    pub directory: PathBuf,
    pub interactive: bool,
}

/// Tiempo máximo de una máquina. Al soltarlo se cancela.
pub struct Limit {
    seconds: Option<u64>,
    reached: Arc<AtomicBool>,
    _cancel: Sender<()>,
}

impl Limit {
    pub fn start(seconds: Option<u64>, kicker: Kicker) -> Self {
        let (cancel, cancelled) = mpsc::channel();
        let reached = Arc::new(AtomicBool::new(false));
        if let Some(seconds) = seconds {
            let reached = Arc::clone(&reached);
            thread::spawn(move || {
                let limit = Duration::from_secs(seconds);
                if cancelled.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                    reached.store(true, Ordering::SeqCst);
                    kicker.kick();
                }
            });
        }
        Self {
            seconds,
            reached,
            _cancel: cancel,
        }
    }

    fn was_reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    /// Por qué se cortó la máquina.
    pub fn explain(&self) -> Error {
        match self.seconds {
            Some(seconds) if self.was_reached() => Error::TimedOut(seconds),
            _ => Error::Interrupted,
        }
    }
}

/// Arranca una máquina con disco. Con programa, dura lo que él; sin programa, hasta que la paren.
pub fn run(
    args: &MachineArgs,
    disk: &Path,
    scratch: &Path,
    name: Option<&str>,
    program: Option<Program>,
) -> Result<u8, Error> {
    let (kernel, initramfs) = args.load()?;
    let at = |path: &Path| {
        let path = path.to_owned();
        move |source| Error::File { path, source }
    };
    let base = File::open(disk).map_err(at(disk))?;
    let layer = tempfile::tempfile_in(scratch).map_err(at(scratch))?;
    let overlay = Overlay::new(Image::new(base).map_err(at(disk))?, layer).map_err(at(scratch))?;

    let (listener, _reservation) = match name {
        Some(name) => {
            let (listener, reservation) = Names::of_user()?.reserve(name)?;
            (Some(listener), Some(reservation))
        }
        None => (None, None),
    };
    let ports = VsockPorts {
        agent: AGENT_PORT,
        ready: READY_PORT,
    };
    let (vsock, connector) = Vsock::new(ports, listener).map_err(Error::Setup)?;
    let mut config = args.config();
    config.disk = Some(overlay);
    config.vsock = Some(vsock);

    let console = Console::new(args.verbose);
    let mut machine = Machine::linux(
        config,
        &kernel,
        &initramfs,
        &args.command_line(),
        console.clone(),
    )?;
    let kicker = machine.kicker();
    let limit = Limit::start(args.timeout, kicker.clone());
    let request = match program {
        Some(program) => Some((connector.connect().map_err(Error::Setup)?, program)),
        None => None,
    };
    // La máquina se destruye al acabar su hilo, y con ella se cierra la conexión del programa.
    let (ended, wait_end) = mpsc::channel::<()>();
    let guest = thread::spawn(move || {
        let outcome = machine.run();
        drop(ended);
        outcome
    });

    let result = request.map(|(stream, program)| execute(stream, program));
    let cut_off = matches!(result, Some(Err(Error::Client(Closed | Protocol(_)))));
    if cut_off {
        // Lo normal es que se esté cayendo: si se la corta ya, no llega a contar por qué.
        let _ = wait_end.recv_timeout(LAST_WORDS);
    }
    if result.is_some() {
        kicker.kick();
    }
    let outcome = match guest.join() {
        Ok(outcome) => outcome,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    match (result, outcome) {
        (Some(result), _) if !cut_off => result,
        (_, Err(error)) => Err(error.into()),
        (_, Ok(Outcome::Finished)) => Err(Error::Stopped(console.tail())),
        (Some(result), _) if !limit.was_reached() => result,
        (_, Ok(Outcome::Interrupted)) => Err(limit.explain()),
    }
}

/// Ejecuta un programa por una conexión con el agente y devuelve el código con el que hay que salir.
pub fn execute(stream: UnixStream, program: Program) -> Result<u8, Error> {
    let command = mt_protocol::Command {
        arguments: into_bytes(program.arguments),
        environment: into_bytes(program.environment),
        directory: program.directory.into_os_string().into_vec(),
    };
    let input = program
        .interactive
        .then(|| Box::new(io::stdin()) as Box<dyn Read + Send>);
    let status = Client::new(stream).run(command, input, |output| match output {
        Output::Stdout(data) => write(io::stdout().lock(), data),
        Output::Stderr(data) => write(io::stderr().lock(), data),
    })?;
    Ok(match status {
        ExitStatus::Code(code) => code,
        ExitStatus::Signal(signal) => signal.saturating_add(128),
    })
}

fn write(mut output: impl Write, data: &[u8]) -> io::Result<()> {
    output.write_all(data)?;
    output.flush()
}

fn into_bytes(values: Vec<OsString>) -> Vec<Vec<u8>> {
    values.into_iter().map(OsString::into_vec).collect()
}
