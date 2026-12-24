use crate::MACHINE_COMMAND;
use crate::console::printable;
use crate::control::{Control, ControlError, Reply, Request};
use mt_protocol::{Client, ClientError, ENTROPY_SIZE, ProtocolError, Renewal};
use mt_vm::Template;
use rustix::rand::{GetRandomFlags, getrandom};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Crear la máquina, sin contar lo que tarde en arrancar lo de dentro.
const START_LIMIT: Duration = Duration::from_secs(10);
/// Que un clon confirme su puesta a punto. Es amplio porque la plantilla puede haberse congelado
/// mientras aún arrancaba.
const RENEW_LIMIT: Duration = Duration::from_secs(20);
/// Congelar un clon copia su memoria, que puede ser de gigas.
const FREEZE_LIMIT: Duration = Duration::from_secs(60);
/// Lo que se espera a que un proceso que ha cortado cuente por qué.
const LAST_WORDS: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    File { path: PathBuf, source: io::Error },
    #[error("starting the process of a machine: {0}")]
    Process(#[source] io::Error),
    #[error("talking to the process of a machine: {0}")]
    Control(#[from] ControlError),
    #[error("the process of a machine ended without saying why")]
    Vanished,
    #[error("the process of a machine answered out of turn")]
    Unexpected,
    #[error("the process of a machine could not do it: {0}")]
    Refused(String),
    #[error("the machine stopped on its own: {reason}\n{console}")]
    Stopped { reason: String, console: String },
    #[error("the frozen machine cannot be used: {0}")]
    Template(#[source] mt_vm::Error),
    #[error("the frozen machine has no agent to tell its clones apart")]
    NoAgent,
    #[error("getting the clone ready: {0}")]
    Renewal(#[source] ClientError),
    #[error("getting random bytes for a clone: {0}")]
    Entropy(#[source] io::Error),
    #[error("this computer's clock is set before 1970")]
    Clock,
}

type Result<T> = std::result::Result<T, Error>;

/// Lo que hace falta para arrancar un Linux desde cero.
#[derive(Clone, Copy, Debug)]
pub struct Boot<'a> {
    pub kernel: &'a Path,
    pub init: &'a Path,
    /// Imagen ext4, que nunca se modifica.
    pub disk: &'a Path,
    /// En bytes.
    pub memory: u64,
    pub command_line: &'a str,
}

/// Pone cada máquina en su propio proceso y le pasa abierto todo lo que necesita.
///
/// Las plantillas son suyas: una [`Template`] vive mientras alguien la tenga en este proceso.
#[derive(Clone, Debug)]
pub struct Supervisor {
    program: PathBuf,
    scratch: PathBuf,
}

/// Una máquina en marcha en otro proceso. Al soltarla se para y se pierde lo que tuviera.
#[derive(Debug)]
pub struct Running {
    control: Control,
    process: Process,
}

#[derive(Debug)]
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        // Si ya ha acabado, no hay nada que matar.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Supervisor {
    /// `scratch` es la carpeta donde van las capas de disco, en ficheros sin nombre.
    #[must_use]
    pub fn new(scratch: PathBuf) -> Self {
        // El fichero que se está ejecutando, aunque lo hayan sustituido por otra versión.
        Self::with_program(PathBuf::from("/proc/self/exe"), scratch)
    }

    /// Con otro ejecutable de mitosis, para quien use esto desde su propio programa.
    #[must_use]
    pub fn with_program(program: PathBuf, scratch: PathBuf) -> Self {
        Self { program, scratch }
    }

    pub fn boot(&self, boot: Boot<'_>) -> Result<Running> {
        let files = [boot.kernel, boot.init, boot.disk].map(|path| {
            File::open(path).map_err(|source| Error::File {
                path: path.to_owned(),
                source,
            })
        });
        let [kernel, init, disk] = files;
        let (kernel, init, disk, layer) = (kernel?, init?, disk?, self.layer()?);
        let request = Request::Boot {
            memory: boot.memory,
            command_line: boot.command_line.to_owned(),
        };
        let files = [kernel.as_fd(), init.as_fd(), disk.as_fd(), layer.as_fd()];
        self.start(&request, &files)
    }

    /// Pone en marcha un clon de `template`, que sigue donde ella se congeló. Cuando vuelve, el clon ya
    /// tiene su propio azar, la hora actual y una identidad distinta de la de los demás.
    ///
    /// Lo que ya estaba en marcha dentro corre unos instantes antes de eso, y un programa con su propio
    /// generador sembrado lo sigue compartiendo: la plantilla no debe llevar claves dentro.
    pub fn clone_of(&self, template: &Template) -> Result<Running> {
        let (state, mut files) = template.export();
        if !state.has_channel() {
            return Err(Error::NoAgent);
        }
        let layer = state.has_disk().then(|| self.layer()).transpose()?;
        files.extend(layer.as_ref().map(AsFd::as_fd));
        self.start(&Request::Clone(Box::new(state)), &files)?
            .renewed()
    }

    fn layer(&self) -> Result<File> {
        tempfile::tempfile_in(&self.scratch).map_err(|source| Error::File {
            path: self.scratch.clone(),
            source,
        })
    }

    fn start(&self, request: &Request, files: &[BorrowedFd<'_>]) -> Result<Running> {
        let (ours, theirs) = UnixStream::pair().map_err(Error::Process)?;
        let control = Control::new(ours).map_err(Error::Process)?;
        // Sin nuestro entorno, donde puede haber claves: ese proceso trata con el invitado.
        let process = Command::new(&self.program)
            .arg(MACHINE_COMMAND)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .spawn()
            .map_err(Error::Process)?;
        let running = Running {
            control,
            process: Process(process),
        };
        running.send(request, files)?;
        match running.reply(START_LIMIT)? {
            (Reply::Started, _) => Ok(running),
            (other, _) => Err(explain(other)),
        }
    }
}

impl Running {
    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.process.0.id()
    }

    /// Abre una conexión con el agente. Se puede usar ya; lo escrito espera a que esté listo. Si la
    /// máquina acaba o se congela, se cierra.
    pub fn connect(&self) -> Result<UnixStream> {
        let (ours, theirs) = UnixStream::pair().map_err(|error| Error::Control(error.into()))?;
        self.send(&Request::Connect, &[theirs.as_fd()])?;
        Ok(ours)
    }

    fn renewed(self) -> Result<Self> {
        let agent = Client::new(self.connect()?);
        let mut entropy = [0; ENTROPY_SIZE];
        // Hasta 256 bytes el kernel los da todos o falla.
        getrandom(&mut entropy, GetRandomFlags::empty())
            .map_err(|error| Error::Entropy(error.into()))?;
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Clock)?;
        match agent.renew(Renewal { entropy, time }, RENEW_LIMIT) {
            Ok(()) => Ok(self),
            // Si ha cortado, el clon se está cayendo y es él quien sabe por qué.
            Err(error) if is_cut_off(&error) => Err(self.wait_for_end(LAST_WORDS)),
            Err(error) => Err(Error::Renewal(error)),
        }
    }

    /// Congela la máquina. Su proceso acaba antes de que la plantilla exista para nadie: así no queda
    /// quien pudiera cambiarla.
    pub fn freeze(self) -> Result<Template> {
        self.send(&Request::Freeze, &[])?;
        let (state, files) = match self.reply(FREEZE_LIMIT)? {
            (Reply::Frozen(state), files) => (state, files),
            (other, _) => return Err(explain(other)),
        };
        drop(self);
        Template::import(*state, files).map_err(Error::Template)
    }

    /// Espera a que la máquina pare sola y dice por qué. Es lo que toca cuando el agente corta sin que
    /// nadie se lo pida: suele estar cayéndose, y congelarla entonces guardaría la caída.
    pub fn wait_for_end(self, limit: Duration) -> Error {
        match self.reply(limit) {
            Ok((reply, _)) => explain(reply),
            Err(error) => error,
        }
    }

    /// Si el proceso ya no escucha, lo que interesa es lo que dijo antes de irse.
    fn send(&self, request: &Request, files: &[BorrowedFd<'_>]) -> Result<()> {
        match self.control.send(request, files) {
            Err(ControlError::Io(_)) => Err(explain(self.reply(LAST_WORDS)?.0)),
            other => Ok(other?),
        }
    }

    fn reply(&self, limit: Duration) -> Result<(Reply, Vec<OwnedFd>)> {
        self.control.receive(Some(limit))?.ok_or(Error::Vanished)
    }
}

fn is_cut_off(error: &ClientError) -> bool {
    match error {
        ClientError::Closed => true,
        ClientError::Protocol(ProtocolError::Io(error)) => error.kind() != io::ErrorKind::TimedOut,
        _ => false,
    }
}

/// Por qué no llegó la respuesta que se esperaba. Los textos pueden venir del invitado.
fn explain(reply: Reply) -> Error {
    match reply {
        Reply::Failed(reason) => Error::Refused(printable(&reason)),
        Reply::Stopped { reason, console } => Error::Stopped {
            reason: printable(&reason),
            console: printable(&console),
        },
        Reply::Started | Reply::Frozen(_) => Error::Unexpected,
    }
}
