use crate::names::Names;
use crate::{Error, MachineArgs};
use mitosis::ControlError::TimedOut;
use mitosis::Error::Control;
use mitosis::{AllowList, Boot, Destination, Limits, Running, Supervisor};
use mt_protocol::ClientError::{Closed, Protocol};
use mt_protocol::{Client, ExitStatus, Output};
use rustix::net::{Shutdown, shutdown};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// Lo que se le deja a una máquina que ha cortado la conexión para que acabe por su cuenta.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Lo que se deja a una máquina por encima de su RAM, para su proceso y lo que el kernel gaste en ella.
const OVERHEAD: u64 = 64 << 20;
/// Para los hilos que atienden el canal y la red, aparte de las vCPU.
const SERVICE_CPUS: u32 = 1;

/// Lo que se quiere ejecutar dentro.
#[derive(Debug)]
pub struct Program {
    pub arguments: Vec<OsString>,
    pub environment: Vec<OsString>,
    pub directory: PathBuf,
    pub interactive: bool,
}

/// Arranca una máquina con disco, en su propio proceso. Con programa, dura lo que él; sin programa, hasta
/// que la paren.
pub fn run(
    args: &MachineArgs,
    disk: &Path,
    scratch: &Path,
    limited: bool,
    allow: Vec<Destination>,
    name: Option<&str>,
    program: Option<Program>,
) -> Result<u8, Error> {
    let (listener, _reservation) = match name {
        Some(name) => Some(Names::of_user()?.reserve(name)?).unzip(),
        None => (None, None),
    };
    let limits = limited.then(|| Limits {
        memory: args.linux.memory_size() + OVERHEAD,
        room: 0,
        cpus: u32::from(args.cpus) + SERVICE_CPUS,
    });
    let mut supervisor = Supervisor::new(scratch.to_owned(), limits)?;
    if !allow.is_empty() {
        supervisor = supervisor.reaching(Arc::new(AllowList::new(allow)));
    }
    let machine = supervisor.boot(Boot {
        kernel: &args.linux.kernel,
        init: &args.linux.init,
        disk,
        memory: args.linux.memory_size(),
        cpus: args.cpus,
        command_line: &args.linux.command_line(),
        verbose: args.linux.verbose,
    })?;
    let machine = Arc::new(machine);
    let request = match program {
        Some(program) => Some((machine.connect()?, program)),
        None => None,
    };
    if let Some(listener) = listener {
        let machine = Arc::clone(&machine);
        // Suelto a propósito: espera a quien llame, y el proceso acaba sin él.
        thread::spawn(move || serve_callers(&listener, &machine));
    }
    let Some((stream, program)) = request else {
        return Err(match machine.wait_for_end(args.limit()) {
            Control(TimedOut) => args.timed_out(),
            end => end.into(),
        });
    };

    let (finished, result) = mpsc::channel();
    // Aparte, porque puede estar esperando a la entrada estándar cuando venza el plazo.
    let program = thread::spawn(move || finished.send(execute(stream, program)));
    let result = match args.limit() {
        Some(limit) => result.recv_timeout(limit),
        None => result.recv().map_err(RecvTimeoutError::from),
    };
    match result {
        // Lo normal es que se esté cayendo: si se la corta ya, no llega a contar por qué.
        Ok(Err(Error::Client(error @ (Closed | Protocol(_))))) => {
            Err(match machine.wait_for_end(Some(LAST_WORDS)) {
                Control(TimedOut) => error.into(),
                end => end.into(),
            })
        }
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(args.timed_out()),
        // Solo se va sin contestar si ha entrado en pánico.
        Err(RecvTimeoutError::Disconnected) => match program.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(_) => Err(Error::Client(Closed)),
        },
    }
}

/// Se puede llegar a la máquina por su nombre mientras dura `work`.
pub fn reachable<T>(listener: &UnixListener, machine: &Running, work: impl FnOnce() -> T) -> T {
    thread::scope(|scope| {
        scope.spawn(|| serve_callers(listener, machine));
        // Dentro, para que el hilo acabe también si `work` entra en pánico.
        let _closed = Closing(listener);
        work()
    })
}

/// Al soltarlo, quien esperaba conexiones deja de esperar y a quien llame se le rechaza.
struct Closing<'a>(&'a UnixListener);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        // Solo falla si ya estaba cerrado.
        let _ = shutdown(self.0, Shutdown::Both);
    }
}

/// Pasa a la máquina cada conexión de `mitosis exec`.
fn serve_callers(listener: &UnixListener, machine: &Running) {
    // Si la máquina ya no está, que nadie se quede esperando a que le atiendan.
    let _closed = Closing(listener);
    for stream in listener.incoming() {
        let handed_over = match stream {
            Ok(stream) => machine.hand_over(&stream).is_ok(),
            Err(error) => matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
            ),
        };
        // Insistir sería dar vueltas en vacío.
        if !handed_over {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_go_as_they_came() {
        let odd = OsString::from_vec(vec![0xff, b' ']);
        let values = into_bytes(vec!["echo".into(), odd]);
        assert_eq!(values, [&b"echo"[..], &[0xff, b' ']]);
    }
}
