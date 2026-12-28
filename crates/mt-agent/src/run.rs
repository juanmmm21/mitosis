use crate::server::RequestError;
use mt_protocol::{CHUNK_SIZE, Command, ExitStatus, FromGuest, ProtocolError, ToGuest};
use mt_protocol::{read_message, write_message};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::{Errno, ioctl_fionbio};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};

const ENVIRONMENT: [(&str, &str); 4] = [
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("USER", "root"),
    ("LANG", "C.UTF-8"),
];
/// Lo más que puede guardar una tubería: tras acabar el programa no puede quedar más suyo.
const MAX_LEFTOVER: usize = 1 << 20;

/// Ejecuta `command` y va mandando su salida. Si quien lo pidió cuelga, mata todo su grupo.
pub fn run<S: Copy + Read + Write + AsFd>(
    mut stream: S,
    command: &Command,
) -> Result<(), RequestError> {
    let mut job = Job::start(command)?;
    let status = job.attend(stream)?;
    Ok(write_message(&mut stream, &FromGuest::Exited(status))?)
}

/// Lo que va hacia la entrada del programa.
struct Input {
    /// `None` cuando ya se cerró.
    pipe: Option<ChildStdin>,
    pending: Vec<u8>,
    ended: bool,
}

impl Input {
    /// Escribe lo que quepa y cierra si no va a haber más.
    fn flush(&mut self) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            self.pending.clear();
            return Ok(());
        };
        if !self.pending.is_empty() {
            match pipe.write(&self.pending) {
                Ok(count) => drop(self.pending.drain(..count)),
                Err(error) if would_block(&error) => {}
                // El programa cerró su entrada: está en su derecho, y lo que llegue ya sobra.
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                    self.pending.clear();
                    self.ended = true;
                }
                Err(error) => return Err(error),
            }
        }
        if self.ended && self.pending.is_empty() {
            self.pipe = None;
        }
        Ok(())
    }
}

struct Job {
    child: Child,
    group: Pid,
    exit: OwnedFd,
    input: Input,
    finished: bool,
}

impl Job {
    fn start(command: &Command) -> Result<Self, RequestError> {
        let [program, arguments @ ..] = &command.arguments[..] else {
            return Err(RequestError::Refused("no program to run".to_owned()));
        };
        let program = OsStr::from_bytes(program);
        let mut builder = std::process::Command::new(program);
        builder
            .args(arguments.iter().map(|argument| OsStr::from_bytes(argument)))
            .env_clear()
            .envs(ENVIRONMENT)
            .current_dir(directory(&command.directory))
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for variable in &command.environment {
            let mut parts = variable.splitn(2, |byte| *byte == b'=');
            match (parts.next(), parts.next()) {
                (Some(name), Some(value)) if !name.is_empty() => {
                    builder.env(OsStr::from_bytes(name), OsStr::from_bytes(value));
                }
                _ => {
                    let reason = "environment variables must look like NAME=value";
                    return Err(RequestError::Refused(reason.to_owned()));
                }
            }
        }
        let refused = |error: &io::Error| {
            RequestError::refused(&format!("cannot run {}", program.display()), error)
        };
        let mut child = builder.spawn().map_err(|error| refused(&error))?;
        let group = Pid::from_child(&child);
        let exit = pidfd_open(group, PidfdFlags::empty());
        let input = Input {
            pipe: child.stdin.take(),
            pending: Vec::new(),
            ended: false,
        };
        match exit {
            Ok(exit) => Ok(Self {
                child,
                group,
                exit,
                input,
                finished: false,
            }),
            Err(error) => {
                // Sin forma de seguirlo no se puede dejar suelto.
                let _ = child.kill().and_then(|()| child.wait());
                Err(refused(&error.into()))
            }
        }
    }

    fn attend<S: Copy + Read + Write + AsFd>(
        &mut self,
        mut stream: S,
    ) -> Result<ExitStatus, RequestError> {
        let mut stdout = self.child.stdout.take();
        let mut stderr = self.child.stderr.take();
        for pipe in [
            stdout.as_ref().map(AsFd::as_fd),
            stderr.as_ref().map(AsFd::as_fd),
            self.input.pipe.as_ref().map(AsFd::as_fd),
        ]
        .into_iter()
        .flatten()
        {
            ioctl_fionbio(pipe, true).map_err(failed)?;
        }

        loop {
            let ready = self.wait(
                stream.as_fd(),
                stdout.as_ref().map(AsFd::as_fd),
                stderr.as_ref().map(AsFd::as_fd),
            )?;
            if ready.gone {
                return Err(hung_up());
            }
            if ready.request {
                match read_message(&mut stream)? {
                    Some(ToGuest::Input(data)) => self.input.pending = data,
                    Some(ToGuest::InputEnd) => self.input.ended = true,
                    Some(_) => return Err(RequestError::Refused("one request at a time".into())),
                    None => return Err(hung_up()),
                }
            }
            self.input.flush().map_err(failed)?;
            if ready.stdout {
                forward(&mut stdout, stream, FromGuest::Stdout)?;
            }
            if ready.stderr {
                forward(&mut stderr, stream, FromGuest::Stderr)?;
            }
            if ready.exit {
                let status = self.child.wait().map_err(failed)?;
                self.finished = true;
                // Solo lo que ya esté escrito: un proceso en segundo plano puede haber heredado la
                // salida, y esperar a que la cierre sería no acabar nunca.
                leftover(&mut stdout, stream, FromGuest::Stdout)?;
                leftover(&mut stderr, stream, FromGuest::Stderr)?;
                return Ok(match (status.code(), status.signal()) {
                    (Some(code), _) => ExitStatus::Code(code as u8),
                    (None, signal) => ExitStatus::Signal(signal.unwrap_or(0) as u8),
                });
            }
        }
    }

    fn wait(
        &self,
        stream: BorrowedFd<'_>,
        stdout: Option<BorrowedFd<'_>>,
        stderr: Option<BorrowedFd<'_>>,
    ) -> Result<Ready, RequestError> {
        // Mientras el programa no lea lo que ya tiene, no se admite más: el freno llega así hasta
        // quien lo manda.
        let mut wanted = PollFlags::RDHUP;
        if self.input.pending.is_empty() {
            wanted |= PollFlags::IN;
        }
        let mut fds = vec![
            PollFd::from_borrowed_fd(stream, wanted),
            PollFd::new(&self.exit, PollFlags::IN),
        ];
        let mut add = |fd: Option<_>, events| {
            fd.map(|fd| {
                fds.push(PollFd::from_borrowed_fd(fd, events));
                fds.len() - 1
            })
        };
        let stdout = add(stdout, PollFlags::IN);
        let stderr = add(stderr, PollFlags::IN);
        let pipe = self.input.pipe.as_ref().map(AsFd::as_fd);
        add(
            pipe.filter(|_| !self.input.pending.is_empty()),
            PollFlags::OUT,
        );
        loop {
            match poll(&mut fds, None) {
                Ok(_) => break,
                Err(Errno::INTR) => {}
                Err(error) => return Err(failed(error)),
            }
        }
        let is_ready = |index: Option<usize>| index.is_some_and(|i| !fds[i].revents().is_empty());
        let request = fds[0].revents();
        Ok(Ready {
            gone: request.intersects(PollFlags::RDHUP | PollFlags::HUP | PollFlags::ERR),
            request: request.contains(PollFlags::IN),
            exit: is_ready(Some(1)),
            stdout: is_ready(stdout),
            stderr: is_ready(stderr),
        })
    }
}

impl Drop for Job {
    /// Si se deja a medias, no queda nada en marcha.
    fn drop(&mut self) {
        if !self.finished {
            // Aún no se ha recogido al hijo, así que su número no puede ser ya de otro.
            let _ = kill_process_group(self.group, Signal::KILL);
            let _ = self.child.wait();
        }
    }
}

struct Ready {
    gone: bool,
    request: bool,
    exit: bool,
    stdout: bool,
    stderr: bool,
}

/// Manda un trozo de la salida, si lo hay. Devuelve cuánto; al llegar al final, suelta la tubería.
fn forward<P: Read>(
    pipe: &mut Option<P>,
    mut stream: impl Write,
    wrap: fn(Vec<u8>) -> FromGuest,
) -> Result<usize, RequestError> {
    let Some(source) = pipe else { return Ok(0) };
    let mut buffer = vec![0; CHUNK_SIZE];
    match source.read(&mut buffer) {
        Ok(0) => {
            *pipe = None;
            Ok(0)
        }
        Ok(count) => {
            buffer.truncate(count);
            write_message(&mut stream, &wrap(buffer))?;
            Ok(count)
        }
        Err(error) if would_block(&error) => Ok(0),
        Err(error) => Err(failed(error)),
    }
}

fn leftover<P: Read>(
    pipe: &mut Option<P>,
    mut stream: impl Write,
    wrap: fn(Vec<u8>) -> FromGuest,
) -> Result<(), RequestError> {
    let mut total = 0;
    while total < MAX_LEFTOVER {
        match forward(pipe, &mut stream, wrap)? {
            0 => break,
            count => total += count,
        }
    }
    Ok(())
}

/// La carpeta pedida o, si no hay, la del usuario; una imagen mínima puede no tenerla.
fn directory(requested: &[u8]) -> &Path {
    if !requested.is_empty() {
        return Path::new(OsStr::from_bytes(requested));
    }
    let home = Path::new("/root");
    if home.is_dir() { home } else { Path::new("/") }
}

fn would_block(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn failed(error: impl Into<io::Error>) -> RequestError {
    RequestError::refused("following the program", &error.into())
}

fn hung_up() -> RequestError {
    ProtocolError::Io(io::ErrorKind::ConnectionAborted.into()).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mt_protocol::{Client, ClientError, Output};
    use std::os::unix::net::UnixStream;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    /// El agente al otro lado de un socket, sin máquina.
    fn agent() -> (UnixStream, JoinHandle<()>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let mut stream = &theirs;
            let Some(ToGuest::Run(command)) = read_message(&mut stream).unwrap() else {
                panic!("not a run request")
            };
            if let Err(RequestError::Refused(reason)) = run(&theirs, &command) {
                write_message(&mut stream, &FromGuest::Failed(reason)).unwrap();
            }
        });
        (ours, handle)
    }

    fn shell(script: &str) -> Command {
        Command {
            arguments: ["sh", "-c", script].map(|part| part.into()).to_vec(),
            directory: b"/tmp".to_vec(),
            ..Command::default()
        }
    }

    fn execute(
        command: Command,
        input: Option<Vec<u8>>,
    ) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), ClientError> {
        let (stream, handle) = agent();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let input = input.map(|data| Box::new(io::Cursor::new(data)) as Box<dyn Read + Send>);
        let status = Client::new(stream).run(command, input, |output| {
            match output {
                Output::Stdout(data) => stdout.extend_from_slice(data),
                Output::Stderr(data) => stderr.extend_from_slice(data),
            }
            Ok(())
        });
        handle.join().unwrap();
        Ok((status?, stdout, stderr))
    }

    #[test]
    fn output_status_directory_and_environment() {
        let mut command = shell("echo $COLOR; pwd; echo bad >&2; exit 7");
        command.environment = vec![b"COLOR=a=b".to_vec()];
        let (status, stdout, stderr) = execute(command, None).unwrap();
        assert_eq!(status, ExitStatus::Code(7));
        assert_eq!(
            (&stdout[..], &stderr[..]),
            (&b"a=b\n/tmp\n"[..], &b"bad\n"[..])
        );
        let (status, ..) = execute(shell("kill -TERM $$"), None).unwrap();
        assert_eq!(status, ExitStatus::Signal(15));
    }

    #[test]
    fn a_lot_of_data_goes_through_without_deadlock() {
        let input: Vec<u8> = (0..5_000_000u32).map(|n| (n / 13) as u8).collect();
        let (status, stdout, _) = execute(shell("cat"), Some(input.clone())).unwrap();
        assert_eq!(status, ExitStatus::Code(0));
        assert!(stdout == input);
    }

    #[test]
    fn a_program_may_ignore_its_input() {
        let (status, stdout, _) =
            execute(shell("exec <&-; echo done"), Some(vec![0; 1 << 20])).unwrap();
        assert_eq!((status, &stdout[..]), (ExitStatus::Code(0), &b"done\n"[..]));
    }

    #[test]
    fn a_silent_program_that_reads_late_gets_it_all() {
        let input = Some(vec![7; 1_000_000]);
        let (status, stdout, _) = execute(shell("sleep 0.3; wc -c"), input).unwrap();
        assert_eq!(
            (status, stdout.trim_ascii()),
            (ExitStatus::Code(0), &b"1000000"[..])
        );
    }

    #[test]
    fn hanging_up_with_input_still_waiting_kills_the_program() {
        let (mut stream, handle) = agent();
        let start = Instant::now();
        let command = ToGuest::Run(shell("exec sleep 30"));
        write_message(&mut stream, &command).unwrap();
        // Más de lo que cabe en la tubería: con esto pendiente, el agente ya no lee del canal.
        for _ in 0..3 {
            write_message(&mut stream, &ToGuest::Input(vec![7; CHUNK_SIZE])).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        drop(stream);
        handle.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn background_processes_do_not_hold_the_answer() {
        let start = Instant::now();
        let (status, stdout, _) = execute(shell("sleep 5 & echo first"), None).unwrap();
        assert_eq!(
            (status, &stdout[..]),
            (ExitStatus::Code(0), &b"first\n"[..])
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn hanging_up_kills_everything_that_was_started() {
        let (mut stream, handle) = agent();
        let start = Instant::now();
        let command = ToGuest::Run(shell("sleep 30 & echo $!; wait"));
        write_message(&mut stream, &command).unwrap();
        let Some(FromGuest::Stdout(pid)) = read_message(&mut stream).unwrap() else {
            panic!("no output")
        };
        drop(stream);
        handle.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        let pid = String::from_utf8(pid).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        // La señal ya está enviada, pero el nieto muere a su ritmo; y si nadie lo recoge, queda como
        // zombi.
        while std::fs::read_to_string(&stat).is_ok_and(|state| !state.contains(") Z ")) {
            assert!(start.elapsed() < Duration::from_secs(10), "still running");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn what_cannot_start_is_explained() {
        for command in [
            Command::default(),
            Command {
                arguments: vec![b"/no/such/program".to_vec()],
                ..Command::default()
            },
            Command {
                environment: vec![b"nonsense".to_vec()],
                ..shell("true")
            },
            Command {
                environment: vec![b"=nameless".to_vec()],
                ..shell("true")
            },
        ] {
            assert!(matches!(
                execute(command, None),
                Err(ClientError::Refused(_))
            ));
        }
    }

    #[test]
    fn what_is_left_behind_is_told_up_to_a_limit() {
        let left = |total: usize| {
            let mut told = Vec::new();
            let pipe = io::repeat(7).take(total as u64);
            leftover(&mut Some(pipe), &mut told, FromGuest::Stdout).unwrap();
            let mut told = &told[..];
            let mut count = 0;
            while let Some(message) = read_message(&mut told).unwrap() {
                let FromGuest::Stdout(data) = message else {
                    panic!("{message:?}")
                };
                count += data.len();
            }
            count
        };
        assert_eq!(left(0), 0);
        assert_eq!(left(300_000), 300_000);
        assert_eq!(left(10 << 20), 1 << 20, "somebody may write without end");
    }

    #[test]
    fn input_waits_for_room_and_ends_with_its_reader() {
        let mut child = std::process::Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stdin.take().unwrap();
        ioctl_fionbio(&pipe, true).unwrap();
        let mut input = Input {
            pipe: Some(pipe),
            pending: vec![7; 8 << 20],
            ended: true,
        };
        // Nadie recoge lo que dice `cat`, así que acaba por no leer más.
        for _ in 0..200 {
            input.flush().unwrap();
        }
        assert!(!input.pending.is_empty() && input.pipe.is_some());
        child.kill().unwrap();
        child.wait().unwrap();
        input.flush().unwrap();
        assert!(input.pending.is_empty() && input.pipe.is_none());
    }
}
