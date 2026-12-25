use crate::MACHINE_COMMAND;
use crate::console::printable;
use crate::control::{Control, ControlError, Reply, Request};
use crate::family::{Family, LimitError, Limits, Need, Place, Refusal, Seat};
use crate::outside::{Outside, attend};
use mt_protocol::{Client, ClientError, ENTROPY_SIZE, ProtocolError, Renewal};
use mt_vm::{BlankLayer, Child, Line, Template, spawn};
use rustix::process::Signal;
use rustix::rand::{GetRandomFlags, getrandom};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Crear la máquina, sin contar lo que tarde en arrancar lo de dentro.
const START_LIMIT: Duration = Duration::from_secs(10);
/// Que un clon confirme su puesta a punto. Es amplio porque la plantilla puede haberse congelado
/// mientras aún arrancaba.
const RENEW_LIMIT: Duration = Duration::from_secs(20);
/// Congelar un clon copia su memoria, que puede ser de gigas.
const FREEZE_LIMIT: Duration = Duration::from_secs(60);
/// Lo que se espera a que un proceso que ha cortado cuente por qué.
pub(crate) const LAST_WORDS: Duration = Duration::from_secs(1);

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
    #[error("the process of a machine was killed for trying something its cage forbids")]
    Forbidden,
    #[error("the machine used up its {} MiB of memory and the kernel killed it", .0 >> 20)]
    OutOfMemory(u64),
    #[error("it does not fit: {} MiB over {place}", .missing.div_ceil(1 << 20))]
    NoRoom { missing: u64, place: Place },
    #[error("limiting memory and CPU: {0}")]
    Limits(#[from] LimitError),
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

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Full { missing, place } => Self::NoRoom { missing, place },
            Refusal::Limit(error) => Self::Limits(error),
        }
    }
}

/// Lo que hace falta para arrancar un Linux desde cero.
#[derive(Clone, Copy, Debug)]
pub struct Boot<'a> {
    pub kernel: &'a Path,
    pub init: &'a Path,
    /// Imagen ext4, que nunca se modifica.
    pub disk: &'a Path,
    /// En bytes.
    pub memory: u64,
    /// De 1 a [`MAX_CPUS`](mt_vm::MAX_CPUS). Con más de una, la máquina no se puede congelar.
    pub cpus: u8,
    pub command_line: &'a str,
    /// Sacar la consola del invitado por la salida de errores de este proceso.
    pub verbose: bool,
}

/// Pone cada máquina en su propio proceso y le pasa abierto todo lo que necesita.
///
/// Las plantillas son suyas: una [`Template`] vive mientras alguien la tenga en este proceso.
///
/// Con [`Limits`], él y sus copias forman una familia, y lo que gasten todas sus máquinas tiene un tope.
/// Un clon de la plantilla de otra familia cuenta en la suya solo por lo que escriba.
#[derive(Clone, Debug)]
pub struct Supervisor {
    program: PathBuf,
    scratch: PathBuf,
    family: Option<Arc<Family>>,
    outside: Option<Arc<dyn Outside>>,
}

/// Una máquina en marcha en otro proceso. Al soltarla se para y se pierde lo que tuviera.
#[derive(Debug)]
pub struct Running {
    control: Control,
    process: Process,
    /// Detrás de `process`: el sitio no queda libre hasta que él ha acabado.
    seat: Option<Seat>,
}

#[derive(Debug)]
struct Process {
    child: Mutex<Child>,
    id: u32,
}

impl Process {
    fn new(child: Child) -> Self {
        let id = child.id();
        let child = Mutex::new(child);
        Self { child, id }
    }

    /// Se asegura de que acaba y devuelve la señal que lo mató, si fue una. A quien ya se estaba muriendo
    /// no le cambia la causa que lo maten después.
    fn end(&self) -> Option<Signal> {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        // Si ya ha acabado, no hay nada que matar.
        let _ = child.kill();
        Signal::from_named_raw(child.wait().ok()?.signal()?)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}

impl Supervisor {
    /// `scratch` es la carpeta donde van las capas de disco, en ficheros sin nombre. Los topes necesitan
    /// systemd de usuario: donde no lo haya, falla en vez de seguir sin ellos.
    pub fn new(scratch: PathBuf, limits: Option<Limits>) -> Result<Self> {
        // El fichero que se está ejecutando, aunque lo hayan sustituido por otra versión.
        Self::with_program(PathBuf::from("/proc/self/exe"), scratch, limits)
    }

    /// Con otro ejecutable de mitosis, para quien use esto desde su propio programa. Es una ruta: no se
    /// busca en el PATH.
    pub fn with_program(
        program: PathBuf,
        scratch: PathBuf,
        limits: Option<Limits>,
    ) -> Result<Self> {
        let family = limits.map(Family::new).transpose()?.map(Arc::new);
        Ok(Self {
            program,
            scratch,
            family,
            outside: None,
        })
    }

    /// Deja que las máquinas que cree desde ahora se conecten a donde diga `outside`. Sin esto, su red está
    /// cerrada y no hay ni a quién pedírselo.
    #[must_use]
    pub fn reaching(self, outside: Arc<dyn Outside>) -> Self {
        Self {
            outside: Some(outside),
            ..self
        }
    }

    /// El cgroup de sus máquinas, si tienen topes.
    #[must_use]
    pub fn group(&self) -> Option<&Path> {
        self.family.as_deref().map(Family::path)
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
            cpus: boot.cpus,
            command_line: boot.command_line.to_owned(),
            verbose: boot.verbose,
            online: self.outside.is_some(),
        };
        let files = [
            kernel.as_fd(),
            init.as_fd(),
            disk.as_fd(),
            layer.writable.as_fd(),
            layer.read_only.as_fd(),
        ];
        let memory = boot.memory;
        self.start(&request, &files, Need::Original { memory })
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
        // El primer fichero es siempre la memoria.
        let memory = *files.first().ok_or(Error::Unexpected)?;
        let need = Need::clone_of(memory).map_err(Error::Process)?;
        let layer = state.has_disk().then(|| self.layer()).transpose()?;
        if let Some(layer) = &layer {
            files.extend([layer.writable.as_fd(), layer.read_only.as_fd()]);
        }
        let request = Request::Clone {
            state: Box::new(state),
            online: self.outside.is_some(),
        };
        self.start(&request, &files, need)?.renewed()
    }

    fn layer(&self) -> Result<BlankLayer> {
        tempfile::tempfile_in(&self.scratch)
            .and_then(BlankLayer::new)
            .map_err(|source| Error::File {
                path: self.scratch.clone(),
                source,
            })
    }

    fn start(&self, request: &Request, files: &[BorrowedFd<'_>], need: Need) -> Result<Running> {
        let line = match &self.outside {
            Some(outside) => {
                let (line, switchboard) = Line::new().map_err(Error::Process)?;
                attend(switchboard, Arc::clone(outside)).map_err(Error::Process)?;
                Some(line)
            }
            None => None,
        };
        let (ours, theirs) = UnixStream::pair().map_err(Error::Process)?;
        let control = Control::new(ours).map_err(Error::Process)?;
        let family = self.family.as_ref();
        let seat = family.map(|family| family.admit(need)).transpose()?;
        // Sin nuestro entorno, donde puede haber claves: ese proceso trata con el invitado.
        let start = |group: Option<BorrowedFd<'_>>| {
            let child = spawn(&self.program, MACHINE_COMMAND, theirs.as_fd(), group);
            child.map(Process::new)
        };
        let process = match &seat {
            None => start(None),
            Some(seat) => match start(Some(seat.directory()?.as_fd())) {
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    let process = start(None).map_err(Error::Process)?;
                    seat.adopt(process.id)?;
                    Ok(process)
                }
                result => result,
            },
        }
        .map_err(Error::Process)?;
        // Con otra copia abierta aquí, no se notaría cuando ese proceso cuelgue.
        drop(theirs);
        if let Some(seat) = &seat {
            seat.belongs_to(process.id);
        }
        let running = Running {
            control,
            process,
            seat,
        };
        let line_file = line.as_ref().map(Line::as_fd);
        let files: Vec<_> = files.iter().copied().chain(line_file).collect();
        running.send(request, &files)?;
        // Igual que antes: si la máquina muere, quien atiende sus llamadas lo tiene que notar.
        drop(line);
        match running.reply(Some(START_LIMIT))? {
            (Reply::Started, _) => Ok(running),
            (other, _) => Err(explain(other)),
        }
    }
}

impl Running {
    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.process.id
    }

    /// Abre una conexión con el agente. Se puede usar ya; lo escrito espera a que esté listo. Si la
    /// máquina acaba o se congela, se cierra.
    pub fn connect(&self) -> Result<UnixStream> {
        let (ours, theirs) = UnixStream::pair().map_err(|error| Error::Control(error.into()))?;
        self.send(&Request::Connect, &[theirs.as_fd()])?;
        Ok(ours)
    }

    /// Como [`Running::connect`], con un socket que ya tiene a alguien al otro lado. Si falla no pregunta
    /// por qué: se puede llamar mientras otro hilo está en [`Running::wait_for_end`], y le quitaría la
    /// respuesta.
    pub fn hand_over(&self, stream: &UnixStream) -> Result<()> {
        Ok(self.control.send(&Request::Connect, &[stream.as_fd()])?)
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
            Err(error) if is_cut_off(&error) => Err(self.wait_for_end(Some(LAST_WORDS))),
            Err(error) => Err(Error::Renewal(error)),
        }
    }

    /// Congela la máquina. Su proceso acaba antes de que la plantilla exista para nadie: así no queda
    /// quien pudiera cambiarla.
    ///
    /// Si es un clon, hace falta sitio en la familia para una copia de su memoria. Si no lo hay, falla con
    /// [`Error::NoRoom`] y el clon se pierde.
    pub fn freeze(self) -> Result<Template> {
        if let Some(seat) = &self.seat {
            seat.reserve_copy()?;
        }
        self.send(&Request::Freeze, &[])?;
        let (state, files) = match self.reply(Some(FREEZE_LIMIT))? {
            (Reply::Frozen(state), files) => (state, files),
            (other, _) => return Err(explain(other)),
        };
        drop(self);
        Template::import(*state, files).map_err(Error::Template)
    }

    /// Espera a que la máquina pare sola y dice por qué. Es lo que toca cuando el agente corta sin que
    /// nadie se lo pida: suele estar cayéndose, y congelarla entonces guardaría la caída.
    pub fn wait_for_end(&self, limit: Option<Duration>) -> Error {
        match self.reply(limit) {
            Ok((reply, _)) => explain(reply),
            Err(error) => error,
        }
    }

    /// Si el proceso ya no escucha, lo que interesa es lo que dijo antes de irse.
    fn send(&self, request: &Request, files: &[BorrowedFd<'_>]) -> Result<()> {
        match self.control.send(request, files) {
            Err(ControlError::Io(_)) => Err(explain(self.reply(Some(LAST_WORDS))?.0)),
            other => Ok(other?),
        }
    }

    fn reply(&self, limit: Option<Duration>) -> Result<(Reply, Vec<OwnedFd>)> {
        let cut = match self.control.receive(limit) {
            Ok(Some(reply)) => return Ok(reply),
            Ok(None) => Error::Vanished,
            Err(error @ ControlError::Io(_)) => error.into(),
            Err(error) => return Err(error.into()),
        };
        // Ha cortado, así que ya no sirve de nada: se puede acabar con él para saber por qué.
        Err(match (self.process.end(), &self.seat) {
            (Some(Signal::SYS), _) => Error::Forbidden,
            (Some(Signal::KILL), Some(seat)) if seat.ran_out_of_memory() => {
                Error::OutOfMemory(seat.memory_limit())
            }
            _ => cut,
        })
    }
}

/// Si la máquina ha cortado, en vez de negarse o de tardar demasiado.
pub(crate) fn is_cut_off(error: &ClientError) -> bool {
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
