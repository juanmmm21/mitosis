use crate::CHUNK_SIZE;
use crate::message::{Command, ExitStatus, FromGuest, Renewal, Search, ToGuest};
use crate::wire::{ProtocolError, read_message, write_message};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("the machine closed the connection")]
    Closed,
    #[error("the agent answered out of turn")]
    Unexpected,
    #[error("inside the machine: {0}")]
    Refused(String),
    #[error("handling the data failed: {0}")]
    Local(#[source] io::Error),
}

/// Trozo de salida de un programa en marcha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
}

/// Una petición al agente, por una conexión recién abierta.
#[derive(Debug)]
pub struct Client {
    stream: UnixStream,
}

impl Client {
    #[must_use]
    pub fn new(stream: UnixStream) -> Self {
        Self { stream }
    }

    /// Ejecuta un programa y entrega su salida según llega. Con `input` vacío, el programa ve su
    /// entrada cerrada desde el principio.
    pub fn run(
        mut self,
        command: Command,
        input: Option<Box<dyn Read + Send>>,
        mut output: impl FnMut(Output<'_>) -> io::Result<()>,
    ) -> Result<ExitStatus, ClientError> {
        write_message(&mut self.stream, &ToGuest::Run(command))?;
        match input {
            None => {
                // Puede fallar si el programa ni llegó a arrancar; la respuesta dirá por qué.
                let _ = write_message(&mut self.stream, &ToGuest::InputEnd);
            }
            Some(input) => {
                let stream = self.stream.try_clone().map_err(ClientError::Local)?;
                // Suelto a propósito: leer de un terminal no se puede cortar, y el programa puede
                // acabar sin que nadie haya tecleado nada.
                std::thread::spawn(move || {
                    // Si el programa ya acabó, el fallo al escribir no le importa a nadie; el
                    // resultado llega por el otro lado.
                    let _ = send_input(input, &stream);
                });
            }
        }
        let status = loop {
            match self.next()? {
                FromGuest::Stdout(data) => output(Output::Stdout(&data)),
                FromGuest::Stderr(data) => output(Output::Stderr(&data)),
                FromGuest::Exited(status) => break status,
                _ => return Err(ClientError::Unexpected),
            }
            .map_err(ClientError::Local)?;
        };
        // El hilo de la entrada guarda otra copia del socket: sin esto seguiría abierto.
        let _ = self.stream.shutdown(Shutdown::Both);
        Ok(status)
    }

    /// Copia un fichero del invitado a `output` y devuelve su tamaño. Quien llama pone el tope.
    pub fn read_file(mut self, path: &[u8], output: &mut impl Write) -> Result<u64, ClientError> {
        let path = path.to_vec();
        write_message(&mut self.stream, &ToGuest::ReadFile { path })?;
        self.collect(output)
    }

    /// Copia a `output` las líneas que coinciden, como `ruta:número:texto`, y devuelve cuánto ocupan. Quien
    /// llama pone el tope.
    pub fn search(mut self, search: Search, output: &mut impl Write) -> Result<u64, ClientError> {
        write_message(&mut self.stream, &ToGuest::Search(search))?;
        self.collect(output)
    }

    fn collect(&mut self, output: &mut impl Write) -> Result<u64, ClientError> {
        let mut size = 0;
        loop {
            match self.next()? {
                FromGuest::Data(data) => {
                    output.write_all(&data).map_err(ClientError::Local)?;
                    size += data.len() as u64;
                }
                FromGuest::Done => return Ok(size),
                _ => return Err(ClientError::Unexpected),
            }
        }
    }

    /// Crea o sustituye un fichero del invitado, con las carpetas que falten. Sin `mode` conserva los
    /// permisos que tuviera.
    pub fn write_file(
        mut self,
        path: &[u8],
        mode: Option<u32>,
        input: impl Read,
    ) -> Result<(), ClientError> {
        let path = path.to_vec();
        write_message(&mut self.stream, &ToGuest::WriteFile { path, mode })?;
        // Si falla a medias, el agente ya ha dicho por qué: eso es lo que hay que contar.
        let sent = send_input(input, &self.stream);
        match (self.next(), sent) {
            (Ok(FromGuest::Done), sent) => sent,
            (Ok(_), _) => Err(ClientError::Unexpected),
            (Err(ClientError::Refused(reason)), _) => Err(ClientError::Refused(reason)),
            (Err(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        }
    }

    /// Da a un clon recién despertado su azar, su hora y su identidad, y espera a que confirme.
    pub fn renew(mut self, renewal: Renewal, limit: Duration) -> Result<(), ClientError> {
        write_message(&mut self.stream, &ToGuest::Renew(renewal))?;
        let mut answer = Deadline {
            stream: &self.stream,
            end: Instant::now() + limit,
        };
        match receive(&mut answer)? {
            FromGuest::Done => Ok(()),
            _ => Err(ClientError::Unexpected),
        }
    }

    fn next(&mut self) -> Result<FromGuest, ClientError> {
        receive(&mut self.stream)
    }
}

/// Lectura con un tope para el total: el de un socket es por llamada, y un invitado que mandase los
/// bytes de uno en uno lo alargaría sin fin.
struct Deadline<'a> {
    stream: &'a UnixStream,
    end: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        match self.stream.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Err(io::ErrorKind::TimedOut.into())
            }
            other => other,
        }
    }
}

fn receive(input: &mut impl Read) -> Result<FromGuest, ClientError> {
    match read_message(input)? {
        Some(FromGuest::Failed(reason)) => Err(ClientError::Refused(printable(&reason))),
        Some(message) => Ok(message),
        None => Err(ClientError::Closed),
    }
}

fn send_input(mut input: impl Read, mut stream: &UnixStream) -> Result<(), ClientError> {
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => return Ok(write_message(&mut stream, &ToGuest::InputEnd)?),
            Ok(count) => {
                write_message(&mut stream, &ToGuest::Input(buffer[..count].to_vec()))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                // Cortar es la forma de que el otro lado no dé por bueno un envío a medias.
                let _ = stream.shutdown(Shutdown::Both);
                return Err(ClientError::Local(error));
            }
        }
    }
}

/// El texto viene del invitado: sin secuencias que muevan el cursor ni cambien el terminal.
fn printable(text: &str) -> String {
    text.chars()
        .take(500)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// Hace de agente: lee `requests` mensajes y contesta con `replies`.
    fn agent(
        requests: usize,
        replies: Vec<FromGuest>,
    ) -> (Client, thread::JoinHandle<Vec<ToGuest>>) {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let received = (0..requests)
                .map(|_| read_message(&mut theirs).unwrap().unwrap())
                .collect();
            for reply in replies {
                write_message(&mut theirs, &reply).unwrap();
            }
            received
        });
        (Client::new(ours), handle)
    }

    #[test]
    fn run_streams_both_outputs_and_returns_the_status() {
        let replies = vec![
            FromGuest::Stdout(b"a".to_vec()),
            FromGuest::Stderr(b"b".to_vec()),
            FromGuest::Exited(ExitStatus::Code(3)),
        ];
        let (client, handle) = agent(3, replies);
        let mut seen = Vec::new();
        let input: Box<dyn Read + Send> = Box::new(&b"in"[..]);
        let status = client.run(Command::default(), Some(input), |output| {
            seen.push(match output {
                Output::Stdout(data) => (1, data.to_vec()),
                Output::Stderr(data) => (2, data.to_vec()),
            });
            Ok(())
        });
        assert_eq!(status.unwrap(), ExitStatus::Code(3));
        assert_eq!(seen, [(1, b"a".to_vec()), (2, b"b".to_vec())]);
        let received = handle.join().unwrap();
        assert_eq!(
            received[1..],
            [ToGuest::Input(b"in".to_vec()), ToGuest::InputEnd]
        );
    }

    #[test]
    fn a_machine_that_dies_is_an_error() {
        let (client, _) = agent(2, vec![FromGuest::Stdout(b"a".to_vec())]);
        let result = client.run(Command::default(), None, |_| Ok(()));
        assert!(matches!(result, Err(ClientError::Closed)));
    }

    fn renewal() -> Renewal {
        Renewal {
            entropy: [7; crate::ENTROPY_SIZE],
            time: Duration::new(1_800_000_000, 5),
        }
    }

    #[test]
    fn a_clone_is_ready_only_when_it_says_so() {
        let limit = Duration::from_secs(10);
        let (client, handle) = agent(1, vec![FromGuest::Done]);
        client.renew(renewal(), limit).unwrap();
        assert_eq!(handle.join().unwrap(), [ToGuest::Renew(renewal())]);

        let (client, _) = agent(1, vec![FromGuest::Exited(ExitStatus::Code(0))]);
        let result = client.renew(renewal(), limit);
        assert!(matches!(result, Err(ClientError::Unexpected)));
        let (client, _) = agent(1, Vec::new());
        let result = client.renew(renewal(), limit);
        assert!(matches!(result, Err(ClientError::Closed)));
    }

    #[test]
    fn an_answer_in_tiny_pieces_does_not_stretch_the_limit() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        // Una salida larguísima, byte a byte, hasta que quien escucha se cansa.
        let drip = thread::spawn(move || {
            let mut bytes = [1, 0, 0, 1, 0].into_iter().chain(std::iter::repeat(0));
            while theirs.write_all(&[bytes.next().unwrap()]).is_ok() {
                thread::sleep(Duration::from_millis(5));
            }
        });
        let start = Instant::now();
        let result = Client::new(ours).renew(renewal(), Duration::from_millis(200));
        match result {
            Err(ClientError::Protocol(ProtocolError::Io(error))) => {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            }
            other => panic!("{other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        drip.join().unwrap();
    }

    #[test]
    fn refusals_cannot_touch_the_terminal() {
        let (client, _) = agent(1, vec![FromGuest::Failed("no\x1b[2J".to_owned())]);
        match client.read_file(b"/x", &mut Vec::new()) {
            Err(ClientError::Refused(reason)) => assert_eq!(reason, "no [2J"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn data_is_copied_until_the_agent_is_done() {
        let replies = || {
            vec![
                FromGuest::Data(b"one ".to_vec()),
                FromGuest::Data(b"two".to_vec()),
                FromGuest::Done,
            ]
        };
        let (client, handle) = agent(1, replies());
        let mut copied = Vec::new();
        assert_eq!(client.read_file(b"/x", &mut copied).unwrap(), 7);
        assert_eq!(copied, b"one two");
        let path = b"/x".to_vec();
        assert_eq!(handle.join().unwrap(), [ToGuest::ReadFile { path }]);

        let (client, handle) = agent(1, replies());
        let mut found = Vec::new();
        assert_eq!(client.search(Search::default(), &mut found).unwrap(), 7);
        assert_eq!(found, b"one two");
        assert_eq!(handle.join().unwrap(), [ToGuest::Search(Search::default())]);
    }

    /// Da lo que tiene tras una señal que corta la primera lectura.
    struct Interrupted<'a>(Option<io::ErrorKind>, &'a [u8]);

    impl Read for Interrupted<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.take() {
                Some(kind) => Err(kind.into()),
                None => self.1.read(buffer),
            }
        }
    }

    #[test]
    fn a_file_is_sent_whole_even_if_a_signal_cuts_a_read() {
        let (client, handle) = agent(3, vec![FromGuest::Done]);
        let input = Interrupted(Some(io::ErrorKind::Interrupted), b"text");
        client.write_file(b"/x", Some(0o600), input).unwrap();
        let request = ToGuest::WriteFile {
            path: b"/x".to_vec(),
            mode: Some(0o600),
        };
        assert_eq!(
            handle.join().unwrap(),
            [request, ToGuest::Input(b"text".to_vec()), ToGuest::InputEnd]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_taken_as_sent() {
        let (client, handle) = agent(1, Vec::new());
        let input = Interrupted(Some(io::ErrorKind::PermissionDenied), b"text");
        match client.write_file(b"/x", None, input) {
            Err(ClientError::Local(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
            other => panic!("{other:?}"),
        }
        handle.join().unwrap();
    }
}
