//! Topes de memoria y CPU para un supervisor y todas sus máquinas (ADR 0004).

use mt_vm::MAX_UNSAVED;
use rustix::param::page_size;
use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Lo que se espera a que systemd cree el grupo.
const GROUP_LIMIT: Duration = Duration::from_secs(10);
const SLICE: &str = "mitosis.slice";
/// Lo que mide un bloque en `st_blocks`, sea cual sea el sistema de ficheros.
const BLOCK_SIZE: u64 = 512;
/// Lo que gasta el proceso de una máquina además de la memoria del invitado, sin las tablas de páginas.
const PROCESS_SIZE: u64 = 8 << 20;
const KEEPER: &str = "keeper";

/// Lo que pueden gastar entre todas las máquinas de un [`Supervisor`](crate::Supervisor).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Memoria de todas juntas, plantillas incluidas, en bytes.
    pub memory: u64,
    /// Memoria que puede escribir cada clon, en bytes. Se le guarda entera desde que nace, y si se pasa
    /// lo mata el kernel, solo a él.
    pub room: u64,
    /// CPU enteras que pueden ocupar a la vez.
    pub cpus: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum LimitError {
    #[error("creating a group with systemd: {0}")]
    Group(String),
    #[error("systemd did not apply the {0} limit")]
    Ignored(&'static str),
    #[error("dividing its group between machines: {0}")]
    Divide(#[source] io::Error),
    #[error("moving a machine into its group: {0}")]
    Adopt(#[source] io::Error),
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{0} has nothing usable")]
    Malformed(PathBuf),
}

type Result<T> = std::result::Result<T, LimitError>;

/// Dónde no cabe algo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Family,
    Computer,
}

impl Display for Place {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Family => "the limit of its family",
            Self::Computer => "the memory available in this computer",
        })
    }
}

/// Para qué quiere memoria una máquina.
#[derive(Debug)]
pub(crate) enum Need {
    /// Arranca de cero: toda su RAM.
    Original { memory: u64 },
    /// Escribe sobre la memoria de esta plantilla.
    Clone { template: File },
    /// Un clon que se congela: copia entera su memoria.
    Copy { size: u64 },
}

impl Need {
    pub fn clone_of(template: BorrowedFd<'_>) -> io::Result<Self> {
        let template = File::from(template.try_clone_to_owned()?);
        Ok(Self::Clone { template })
    }

    /// Lo más que puede gastar una máquina recién creada.
    fn cap(&self, room: u64) -> Result<u64> {
        Ok(match self {
            Self::Original { memory } => with_process(*memory, *memory),
            Self::Clone { template } => {
                let (size, used) = size_and_use(template)?;
                // El kernel le cobra a él la página que hace nacer en la plantilla.
                let growth = size.saturating_sub(used).min(room);
                with_process(room, size).saturating_add(growth)
            }
            Self::Copy { size } => *size,
        })
    }
}

/// `memory` más lo que gasta el proceso de una máquina de `size` bytes y lo que tenga a medio escribir en su
/// disco. Las tablas de páginas son dos, la suya y la de KVM, a 8 bytes por cada 4 KiB; se cuenta el doble.
fn with_process(memory: u64, size: u64) -> u64 {
    memory
        .saturating_add(PROCESS_SIZE)
        .saturating_add(MAX_UNSAVED)
        .saturating_add(size / 128)
}

#[derive(Debug)]
struct Member {
    id: u64,
    /// Aún no lo hay cuando se le guarda el sitio.
    process: Option<u32>,
    need: Need,
}

#[derive(Debug)]
pub(crate) struct Family {
    group: Group,
    limits: Limits,
    members: Mutex<Vec<Member>>,
    next_id: AtomicU64,
}

/// El sitio de una máquina en su familia. Queda libre al soltarlo.
#[derive(Debug)]
pub(crate) struct Seat {
    family: Arc<Family>,
    id: u64,
    cap: u64,
}

/// Lo que falta para que algo quepa.
#[derive(Debug)]
pub(crate) enum Refusal {
    Full { missing: u64, place: Place },
    Limit(LimitError),
}

impl From<LimitError> for Refusal {
    fn from(error: LimitError) -> Self {
        Self::Limit(error)
    }
}

impl Family {
    pub fn new(limits: Limits) -> Result<Self> {
        Ok(Self {
            group: Group::new(limits)?,
            limits,
            members: Mutex::default(),
            next_id: AtomicU64::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.group.path
    }

    /// Le guarda sitio a una máquina que aún no tiene proceso.
    pub fn admit(self: &Arc<Self>, need: Need) -> std::result::Result<Seat, Refusal> {
        let cap = need.cap(self.limits.room)?;
        // Sin soltarlo hasta apuntarla: dos a la vez no pueden contar con el mismo hueco.
        let mut members = self.members();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        members.push(Member {
            id,
            process: None,
            need,
        });
        if let Err(refusal) = self.check(&members) {
            members.pop();
            return Err(refusal);
        }
        drop(members);
        // Desde aquí, al soltarlo deja la familia como estaba.
        let seat = Seat {
            family: Arc::clone(self),
            id,
            cap,
        };
        self.group.make_place(id, cap)?;
        Ok(seat)
    }

    fn members(&self) -> MutexGuard<'_, Vec<Member>> {
        self.members.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Que lo prometido a todas quepa en lo que queda.
    fn check(&self, members: &[Member]) -> std::result::Result<(), Refusal> {
        let promised = promised(members, self.limits.room)?;
        let family = self.limits.memory.saturating_sub(self.group.usage()?);
        let (left, place) = [
            (family, Place::Family),
            (available_memory()?, Place::Computer),
        ]
        .into_iter()
        .min_by_key(|(left, _)| *left)
        .unwrap_or((family, Place::Family));
        match promised.checked_sub(left) {
            None | Some(0) => Ok(()),
            Some(missing) => Err(Refusal::Full { missing, place }),
        }
    }
}

impl Seat {
    /// La carpeta de su cgroup, para que su proceso nazca dentro.
    pub fn directory(&self) -> Result<File> {
        File::open(self.family.group.place(self.id)).map_err(LimitError::Adopt)
    }

    /// Mete un proceso que ha nacido fuera. Tiene que ser antes de que gaste nada: lo ya gastado seguiría
    /// contando fuera.
    pub fn adopt(&self, process: u32) -> Result<()> {
        let adopted = self.family.group.ask_to_adopt(self.id, process);
        adopted.map_err(LimitError::Adopt)
    }

    /// Dice qué proceso lo ocupa, para saber cuánto lleva gastado de lo suyo.
    pub fn belongs_to(&self, process: u32) {
        let mut members = self.family.members();
        if let Some(member) = members.iter_mut().find(|m| m.id == self.id) {
            member.process = Some(process);
        }
    }

    /// Guarda sitio para la copia que hace un clon al congelarse y le deja hacerla.
    pub fn reserve_copy(&self) -> std::result::Result<(), Refusal> {
        let mut members = self.family.members();
        let Some(member) = members.iter_mut().find(|m| m.id == self.id) else {
            return Ok(());
        };
        let Need::Clone { template } = &member.need else {
            return Ok(());
        };
        let (_, used) = size_and_use(template)?;
        let size = used.saturating_add(resident(member.process).private);
        member.need = Need::Copy { size };
        self.family.check(&members)?;
        let cap = self.cap.saturating_add(size);
        Ok(self.family.group.cap(self.id, cap)?)
    }

    /// Si el kernel ha matado a esta máquina por memoria.
    pub fn ran_out_of_memory(&self) -> bool {
        self.family.group.was_killed(self.id)
    }

    /// Lo más que podía gastar, en bytes.
    pub fn memory_limit(&self) -> u64 {
        self.cap
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.family.group.forget(self.id);
        self.family.members().retain(|m| m.id != self.id);
    }
}

/// Lo que pueden llegar a pedir entre todas, además de lo que ya gastan.
///
/// Lo que un clon toca donde la plantilla no tenía nada ocupa sitio también en ella, una sola vez para
/// todos (ADR 0002). Como mucho crece hasta llenar sus huecos, y no más de lo que les queda por escribir.
fn promised(members: &[Member], room: u64) -> Result<u64> {
    let mut total = 0u64;
    let mut templates: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for Member { process, need, .. } in members {
        let left = match need {
            Need::Original { memory } => {
                with_process(*memory, *memory).saturating_sub(resident(*process).total)
            }
            Need::Copy { size } => *size,
            Need::Clone { template } => {
                let (size, used) = size_and_use(template)?;
                let left = with_process(room, size).saturating_sub(resident(*process).private);
                let inode = metadata(template)?.ino();
                let (_, writes) = templates
                    .entry(inode)
                    .or_insert((size.saturating_sub(used), 0));
                *writes = writes.saturating_add(left);
                left
            }
        };
        total = total.saturating_add(left);
    }
    let growth = templates.values().map(|(holes, writes)| *holes.min(writes));
    Ok(growth.fold(total, u64::saturating_add))
}

fn metadata(template: &File) -> Result<fs::Metadata> {
    template.metadata().map_err(|source| LimitError::Read {
        path: "the memory of a template".into(),
        source,
    })
}

/// Lo que mide la memoria de una plantilla y lo que ocupa de verdad.
fn size_and_use(template: &File) -> Result<(u64, u64)> {
    let metadata = metadata(template)?;
    Ok((metadata.size(), metadata.blocks() * BLOCK_SIZE))
}

/// Memoria física de un proceso, en bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Resident {
    total: u64,
    /// Sin lo que viene de ficheros ni de un `memfd`: en un clon, lo que ha escrito.
    private: u64,
}

/// Un proceso que ya no está no ocupa nada: se le sigue guardando su sitio entero hasta que se suelte.
fn resident(process: Option<u32>) -> Resident {
    process
        .and_then(|process| fs::read_to_string(format!("/proc/{process}/statm")).ok())
        .and_then(|text| parse_resident(&text, page_size() as u64))
        .unwrap_or_default()
}

fn parse_resident(statm: &str, page: u64) -> Option<Resident> {
    let mut fields = statm.split_ascii_whitespace().skip(1);
    let mut next = || fields.next()?.parse::<u64>().ok()?.checked_mul(page);
    let (total, shared) = (next()?, next()?);
    Some(Resident {
        total,
        private: total.saturating_sub(shared),
    })
}

fn available_memory() -> Result<u64> {
    let path = Path::new("/proc/meminfo");
    let kib = field(&read(path)?, "MemAvailable:").ok_or(LimitError::Malformed(path.into()))?;
    Ok(kib.saturating_mul(1 << 10))
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|source| LimitError::Read {
        path: path.to_owned(),
        source,
    })
}

/// El número que sigue a `name` en un fichero de líneas «nombre valor».
fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut words = line.split_ascii_whitespace();
        (words.next() == Some(name)).then(|| words.next()?.parse().ok())?
    })
}

/// Un `scope` de systemd: así lo crea quien manda en los cgroups del usuario, y no hace falta root. Cada
/// máquina va dentro en el suyo, con su propio tope.
///
/// Con uno solo para todas, el tope de la familia no bastaba: desde que el kernel mata a quien se pasa
/// hasta que recupera su memoria hay unos milisegundos en los que, si otra pide, la mata también.
#[derive(Debug)]
struct Group {
    path: PathBuf,
    /// Mantiene vivo el grupo aunque no haya máquinas, y acaba en cuanto se cierra `door`: también si
    /// este proceso muere sin despedirse.
    keeper: Child,
    door: Option<UnixStream>,
}

impl Group {
    fn new(limits: Limits) -> Result<Self> {
        let failed = |error: io::Error| LimitError::Group(error.to_string());
        let (door, theirs) = UnixStream::pair().map_err(failed)?;
        door.set_read_timeout(Some(GROUP_LIMIT)).map_err(failed)?;
        let output = OwnedFd::from(theirs.try_clone().map_err(failed)?);
        let keeper = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect"])
            .arg("--no-ask-password")
            .arg(format!("--slice={SLICE}"))
            // Con esto systemd deja que otro meta procesos en el grupo.
            .args(["-p", "Delegate=yes"])
            // Si el kernel mata a una por memoria, systemd no tiene que parar a las demás.
            .args(["-p", "OOMPolicy=continue"])
            .args(["-p", &format!("MemoryMax={}", limits.memory)])
            // Sin swap no hay memoria que se escape de la cuenta.
            .args(["-p", "MemorySwapMax=0"])
            .args(["-p", &format!("CPUQuota={}%", u64::from(limits.cpus) * 100)])
            .args(["--", "cat"])
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(output))
            .stderr(Stdio::piped())
            // Un Ctrl-C en el terminal no tiene que llevárselo antes que a las máquinas.
            .process_group(0)
            .spawn()
            .map_err(|error| LimitError::Group(format!("systemd-run: {error}")))?;
        let mut group = Self {
            path: PathBuf::new(),
            keeper,
            door: Some(door),
        };
        group.wait_until_ready()?;
        group.path = group_of(group.keeper.id())?;
        group.verify()?;
        group.divide()?;
        Ok(group)
    }

    /// `cat` solo devuelve lo que se le manda cuando systemd-run ya le ha dado paso dentro del grupo.
    fn wait_until_ready(&mut self) -> Result<()> {
        let echo = self.door.as_ref().map_or(Ok(()), |mut door| {
            door.write_all(b"\n")?;
            door.read_exact(&mut [0])
        });
        let Err(error) = echo else {
            return Ok(());
        };
        // Si se ha ido, lo que cuenta es lo que dijera; si no contesta, no se puede esperar a que lo diga.
        let _ = self.keeper.kill();
        let mut reason = String::new();
        if let Some(mut stderr) = self.keeper.stderr.take() {
            let _ = stderr.read_to_string(&mut reason);
        }
        let reason = reason.trim();
        Err(LimitError::Group(if reason.is_empty() {
            error.to_string()
        } else {
            reason.to_owned()
        }))
    }

    /// systemd se calla si no puede aplicar un tope, por ejemplo porque nadie le ha cedido ese control.
    fn verify(&self) -> Result<()> {
        for (file, name) in [
            ("memory.max", "memory"),
            ("memory.swap.max", "swap"),
            ("cpu.max", "CPU"),
        ] {
            match fs::read_to_string(self.path.join(file)) {
                Ok(value) if !value.starts_with("max") => {}
                // Un kernel sin swap no tiene el fichero.
                Err(error) if name == "swap" && error.kind() == ErrorKind::NotFound => {}
                _ => return Err(LimitError::Ignored(name)),
            }
        }
        Ok(())
    }

    /// Un cgroup solo reparte memoria entre otros si no tiene procesos propios.
    fn divide(&self) -> Result<()> {
        let keeper = self.path.join(KEEPER);
        fs::create_dir(&keeper)
            .and_then(|()| fs::write(keeper.join("cgroup.procs"), self.keeper.id().to_string()))
            .and_then(|()| fs::write(self.path.join("cgroup.subtree_control"), "+memory"))
            .map_err(LimitError::Divide)
    }

    /// El cgroup de una máquina.
    fn place(&self, id: u64) -> PathBuf {
        self.path.join(place_name(id))
    }

    fn make_place(&self, id: u64, cap: u64) -> Result<()> {
        fs::create_dir(self.place(id)).map_err(LimitError::Divide)?;
        self.cap(id, cap)
    }

    fn cap(&self, id: u64, cap: u64) -> Result<()> {
        let file = self.place(id).join("memory.max");
        fs::write(file, cap.to_string()).map_err(LimitError::Divide)
    }

    /// Quien viene de una sesión que no es de systemd de usuario (ssh, un servicio del sistema) no puede
    /// poner nada en el grupo. systemd sí, a cambio de unos milisegundos.
    fn ask_to_adopt(&self, id: u64, process: u32) -> io::Result<()> {
        let output = Command::new("busctl")
            .args(["--user", "--quiet", "call"])
            .args(["org.freedesktop.systemd1", "/org/freedesktop/systemd1"])
            .arg("org.freedesktop.systemd1.Manager")
            .args(["AttachProcessesToUnit", "ssau"])
            .arg(self.path.file_name().unwrap_or_default())
            .arg(format!("/{}", place_name(id)))
            .args(["1", &process.to_string()])
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        let reason = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(reason.trim().to_owned()))
    }

    /// Quita el sitio de un proceso que ya ha acabado. Lo que dejase en una plantilla pasa a contar en la
    /// familia.
    fn forget(&self, id: u64) {
        // Si no se puede, se queda vacío hasta que systemd se lleve el grupo entero.
        let _ = fs::remove_dir(self.place(id));
    }

    fn was_killed(&self, id: u64) -> bool {
        fs::read_to_string(self.place(id).join("memory.events"))
            .is_ok_and(|events| field(&events, "oom_kill").is_some_and(|kills| kills > 0))
    }

    /// Memoria que no se puede recuperar. La caché de ficheros sí, así que no cuenta.
    fn usage(&self) -> Result<u64> {
        let path = self.path.join("memory.current");
        let current: u64 = read(&path)?
            .trim()
            .parse()
            .map_err(|_| LimitError::Malformed(path))?;
        let path = self.path.join("memory.stat");
        let stat = read(&path)?;
        // Estas dos listas no llevan los `memfd`, que el campo `file` sí cuenta.
        let cache = field(&stat, "active_file").zip(field(&stat, "inactive_file"));
        let (active, inactive) = cache.ok_or(LimitError::Malformed(path))?;
        Ok(current.saturating_sub(active.saturating_add(inactive)))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.door = None;
        // Si ya ha acabado, no hay nada que matar.
        let _ = self.keeper.kill();
        let _ = self.keeper.wait();
    }
}

fn place_name(id: u64) -> String {
    format!("machine-{id}")
}

fn group_of(process: u32) -> Result<PathBuf> {
    let path = PathBuf::from(format!("/proc/{process}/cgroup"));
    let text = read(&path)?;
    let group = text.lines().find_map(|line| line.strip_prefix("0::/"));
    let group = group.ok_or(LimitError::Malformed(path))?;
    Ok(Path::new("/sys/fs/cgroup").join(group))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn template(size: u64, used: usize) -> File {
        let mut file = tempfile::tempfile_in("/dev/shm").unwrap();
        file.write_all(&vec![1; used]).unwrap();
        file.set_len(size).unwrap();
        file
    }

    fn clone_of(template: &File) -> Member {
        Member {
            id: 0,
            process: None,
            need: Need::Clone {
                template: template.try_clone().unwrap(),
            },
        }
    }

    /// Lo que cuesta el proceso de una máquina de 64 MiB.
    const PROCESS: u64 = PROCESS_SIZE + MAX_UNSAVED + MIB / 2;

    #[test]
    fn a_template_grows_once_for_all_its_clones() {
        let small = template(64 * MIB, 32 << 20);
        let room = 20 * MIB - PROCESS;
        // Lo suyo, y otro tanto en la plantilla.
        let one = [clone_of(&small)];
        assert_eq!(promised(&one, room).unwrap(), 40 * MIB);
        let four: Vec<Member> = (0..4).map(|_| clone_of(&small)).collect();
        // Los huecos de la plantilla no dan para más de 32.
        assert_eq!(promised(&four, room).unwrap(), (80 + 32) * MIB);
        let other = template(64 * MIB, 0);
        let mixed = [clone_of(&small), clone_of(&other)];
        let room = 40 * MIB - PROCESS;
        assert_eq!(promised(&mixed, room).unwrap(), (80 + 32 + 40) * MIB);
    }

    #[test]
    fn a_clone_may_use_its_room_and_what_the_template_grows() {
        let cap = |template: File| Need::Clone { template }.cap(10 * MIB).unwrap();
        assert_eq!(cap(template(64 * MIB, 0)), 20 * MIB + PROCESS);
        assert_eq!(cap(template(64 * MIB, 60 << 20)), 14 * MIB + PROCESS);
    }

    #[test]
    fn originals_and_copies_count_whole() {
        let members = [
            Member {
                id: 0,
                process: None,
                need: Need::Original { memory: 128 * MIB },
            },
            Member {
                id: 0,
                process: None,
                need: Need::Copy { size: 40 * MIB },
            },
        ];
        let expected = with_process(128 * MIB, 128 * MIB) + 40 * MIB;
        assert_eq!(promised(&members, MIB).unwrap(), expected);
    }

    #[test]
    fn what_is_already_used_is_not_promised_again() {
        let member = |need| Member {
            id: 0,
            process: Some(std::process::id()),
            need,
        };
        let whole = 1 << 40;
        let left = promised(&[member(Need::Original { memory: whole })], 0).unwrap();
        assert!(left < with_process(whole, whole));
    }

    #[test]
    fn kernel_files_are_understood() {
        let resident = parse_resident("9000 700 200 1 0 300 0\n", 4096).unwrap();
        assert_eq!(resident.total, 700 * 4096);
        assert_eq!(resident.private, 500 * 4096);
        assert_eq!(parse_resident("9000 700", 4096), None);
        let events = "low 0\noom 7\noom_kill 3\noom_group_kill 1\n";
        assert_eq!(field(events, "oom_kill"), Some(3));
        assert_eq!(field(events, "max"), None);
    }
}
