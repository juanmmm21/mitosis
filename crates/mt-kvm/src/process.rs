//! Un proceso que nace ya dentro de un cgroup. No es de KVM: está aquí porque la biblioteca estándar no
//! sabe hacerlo y el `unsafe` no sale de este crate (ADR 0001).

use std::ffi::{CStr, CString, c_char, c_int};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

/// Lo tiene para escribir quien crea un proceso, solo mientras lo crea.
static BIRTHS: RwLock<()> = RwLock::new(());

/// Mientras dure, [`spawn`] no crea ningún proceso, que se llevaría copia de los mapas de este.
pub(crate) fn hold_births() -> RwLockReadGuard<'static, ()> {
    BIRTHS.read().unwrap_or_else(PoisonError::into_inner)
}

/// `clone_args` de `<linux/sched.h>`.
#[repr(C)]
#[derive(Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

/// Un proceso hijo. Como con el de la biblioteca estándar, soltarlo ni lo para ni lo recoge.
#[derive(Debug)]
pub struct Child {
    id: u32,
    status: Option<ExitStatus>,
}

/// Ejecuta `program`, que es una ruta, con un argumento y `input` de entrada estándar. No hereda ni
/// variables de entorno ni carpeta, y su salida se tira.
///
/// Con `group`, la carpeta de un cgroup, nace dentro. Meterlo después obliga al kernel a esperar a todas
/// las CPU, y son unos 10 ms.
pub fn spawn(
    program: &Path,
    argument: &str,
    input: BorrowedFd<'_>,
    group: Option<BorrowedFd<'_>>,
) -> io::Result<Child> {
    // Todo lo que pide memoria, antes de duplicar el proceso: después puede haber cerrojos de otros hilos
    // que ya no suelte nadie.
    let program = CString::new(program.as_os_str().as_bytes())?;
    let argument = CString::new(argument)?;
    let arguments = [program.as_ptr(), argument.as_ptr(), ptr::null()];
    let output = OpenOptions::new().write(true).open("/dev/null")?;
    // Por encima de los estándar, para que al colocar uno no se pise otro.
    let input = duplicate(input)?;
    let output = duplicate(output.as_fd())?;
    let (mut failure, report) = pipe()?;

    let args = CloneArgs {
        flags: group.map_or(0, |_| CLONE_INTO_CGROUP),
        exit_signal: libc::SIGCHLD as u64,
        cgroup: group.map_or(0, |group| group.as_raw_fd() as u64),
        ..CloneArgs::default()
    };
    let blocked = BlockedSignals::new()?;
    let births = BIRTHS.write().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: `args` está viva y mide lo que se dice. Sin `CLONE_VM` el hijo tiene su copia de todo, como
    // con `fork`, y solo pasa por `become_program`, que no pide memoria ni cerrojos.
    let id = unsafe { libc::syscall(libc::SYS_clone3, &raw const args, size_of::<CloneArgs>()) };
    if id == 0 {
        become_program(
            &program,
            &arguments,
            input.as_raw_fd(),
            output.as_raw_fd(),
            report.as_raw_fd(),
        );
    }
    let failed = io::Error::last_os_error();
    drop(births);
    drop(blocked);
    if id < 0 {
        return Err(failed);
    }
    let mut child = Child {
        id: id as u32,
        status: None,
    };
    // Se cierra solo al ejecutar el programa; si llega algo, es el error.
    drop(report);
    let mut code = [0; size_of::<c_int>()];
    match failure.read_exact(&mut code) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(child),
        result => {
            // Se está yendo, o no se sabe qué hace: en los dos casos sobra.
            child.kill()?;
            child.wait()?;
            result?;
            Err(io::Error::from_raw_os_error(c_int::from_ne_bytes(code)))
        }
    }
}

/// Lo que hace el hijo. Solo llamadas que se pueden usar tras duplicar un proceso con varios hilos.
fn become_program(
    program: &CStr,
    arguments: &[*const c_char; 3],
    input: RawFd,
    output: RawFd,
    report: RawFd,
) -> ! {
    let environment: [*const c_char; 1] = [ptr::null()];
    // SAFETY: los punteros son a cadenas y listas vivas y acabadas en nulo, y los descriptores están
    // abiertos. `_exit` no pasa por nada de lo que quedara a medias en el padre.
    unsafe {
        let mut none = MaybeUninit::<libc::sigset_t>::uninit();
        if libc::dup2(input, 0) >= 0
            && libc::dup2(output, 1) >= 0
            && libc::chdir(c"/".as_ptr()) == 0
            && libc::sigemptyset(none.as_mut_ptr()) == 0
            && libc::sigprocmask(libc::SIG_SETMASK, none.as_ptr(), ptr::null_mut()) == 0
        {
            libc::execve(program.as_ptr(), arguments.as_ptr(), environment.as_ptr());
        }
        let code = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or_default();
        libc::write(report, (&raw const code).cast(), size_of::<c_int>());
        libc::_exit(127)
    }
}

impl Child {
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Lo mata, si no ha acabado ya.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: no toca memoria. El número es suyo mientras nadie lo recoja, y eso solo lo hace `wait`.
        match unsafe { libc::kill(self.id as libc::pid_t, libc::SIGKILL) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        if let Some(status) = self.status {
            return Ok(status);
        }
        let mut status = 0;
        // SAFETY: escribe un entero en `status`, que está vivo.
        while unsafe { libc::waitpid(self.id as libc::pid_t, &raw mut status, 0) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        let status = ExitStatus::from_raw(status);
        self.status = Some(status);
        Ok(status)
    }
}

/// Todas las señales de este hilo en espera, para que ningún manejador del programa corra en el hijo.
struct BlockedSignals {
    previous: libc::sigset_t,
}

impl BlockedSignals {
    fn new() -> io::Result<Self> {
        let mut all = MaybeUninit::uninit();
        let mut previous = MaybeUninit::uninit();
        // SAFETY: `sigfillset` inicia `all`, y `pthread_sigmask` lo lee y escribe `previous`.
        let result = unsafe {
            libc::sigfillset(all.as_mut_ptr());
            libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), previous.as_mut_ptr())
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        // SAFETY: ha ido bien, así que está escrito.
        let previous = unsafe { previous.assume_init() };
        Ok(Self { previous })
    }
}

impl Drop for BlockedSignals {
    fn drop(&mut self) {
        // SAFETY: lee la lista que dio el propio kernel.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.previous, ptr::null_mut())
        };
    }
}

fn duplicate(file: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    // SAFETY: no toca memoria y el descriptor está abierto.
    let copy = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: recién creado, y nadie más lo tiene.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// La punta de escribir también queda por encima de los descriptores estándar.
fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: escribe dos enteros en `ends`.
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: recién creados, y nadie más los tiene.
    let (read, write) = unsafe { (File::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    // La original se cierra aquí: con dos abiertas, quien lee esperaría para siempre.
    Ok((read, duplicate(write.as_fd())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    fn shell(script: &str) -> (Child, UnixStream) {
        // `sh -s` lee de la entrada lo que tiene que hacer, y por ella contesta.
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let child = spawn(Path::new("/bin/sh"), "-s", theirs.as_fd(), None).unwrap();
        writeln!(ours, "{script}").unwrap();
        (child, ours)
    }

    #[test]
    fn it_gets_its_input_and_nothing_else() {
        // Las señales se miran antes de lanzar nada: al esperar a un hijo, dash las bloquea un instante, y
        // después las deja todas libres, vinieran como vinieran.
        let script = "while read -r name mask; do
                test $name = SigBlk: && signals=$mask
            done < /proc/$$/status
            output=$(readlink /proc/$$/fd/1)
            { pwd; tr '\\0' '\\n' < /proc/$$/environ
            echo signals $signals; echo $output; } >&0; exit 7";
        let (mut child, mut ours) = shell(script);
        assert_eq!(child.wait().unwrap().code(), Some(7));
        assert_eq!(child.wait().unwrap().code(), Some(7));
        child.kill().unwrap();
        let mut text = String::new();
        ours.read_to_string(&mut text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "/", "{text}");
        assert!(lines.contains(&"signals 0000000000000000"), "{text}");
        assert!(lines.contains(&"/dev/null"), "{text}");
        assert!(!text.contains("PATH="), "{text}");
    }

    #[test]
    fn it_can_be_killed() {
        let (mut child, _ours) = shell("kill -STOP $$");
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn what_cannot_run_is_an_error_here() {
        let (_ours, theirs) = UnixStream::pair().unwrap();
        for (program, expected) in [
            ("/no/such/program", io::ErrorKind::NotFound),
            ("/etc/hostname", io::ErrorKind::PermissionDenied),
        ] {
            let error = spawn(Path::new(program), "", theirs.as_fd(), None).unwrap_err();
            assert_eq!(error.kind(), expected, "{program}");
        }
    }

    #[test]
    fn a_group_that_is_not_one_is_refused() {
        let (_ours, theirs) = UnixStream::pair().unwrap();
        let folder = File::open("/").unwrap();
        let program = Path::new("/bin/true");
        assert!(spawn(program, "", theirs.as_fd(), Some(folder.as_fd())).is_err());
    }

    #[test]
    fn a_new_process_does_not_take_guest_memory_with_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let (_ours, theirs) = UnixStream::pair().unwrap();
                    let mut child =
                        spawn(Path::new("/bin/true"), "", theirs.as_fd(), None).unwrap();
                    child.wait().unwrap();
                }
            });
            let sealed = (0..300).try_for_each(|_| {
                std::thread::sleep(std::time::Duration::from_micros(500));
                crate::GuestMemory::new(1 << 20)?.seal().map(drop)
            });
            done.store(true, Ordering::Relaxed);
            sealed.unwrap();
        });
    }
}
