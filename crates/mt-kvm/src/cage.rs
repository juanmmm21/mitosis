//! Encierra el proceso de una máquina (ADR 0003). No es de KVM, pero pide llamadas al sistema sin
//! envoltorio y el `unsafe` no sale de este crate (ADR 0001).
//!
//! El proceso conserva lo que ya tenga abierto y nada más: ni ficheros, ni red, ni otros procesos.

use crate::error::{Error, Result};
use crate::sys;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

/// Cierra la puerta a este proceso, para siempre. Lo que haga falta de fuera tiene que estar ya abierto.
///
/// Hay que llamarla antes de crear ningún hilo, porque Landlock solo alcanza a los que nazcan después.
/// Si algo falla, el proceso no debe seguir: puede haberse quedado a medio encerrar.
pub fn enclose() -> Result<()> {
    require_single_thread()?;
    share_one_heap()?;
    enclose_thread()
}

/// Que todos los hilos pidan memoria al montón principal. Los que glibc da a los demás miran un fichero de
/// `/proc` al encoger, y eso aquí dentro mata el proceso. No quita los que ya hubiera.
fn share_one_heap() -> Result<()> {
    #[cfg(target_env = "gnu")]
    // SAFETY: argumentos enteros.
    if unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) } == 0 {
        return Err(Error::Os {
            operation: "sharing one heap among threads",
            source: io::ErrorKind::Unsupported.into(),
        });
    }
    Ok(())
}

/// Encierra a este hilo y a los que cree.
fn enclose_thread() -> Result<()> {
    // SAFETY: argumentos enteros. Sin esto, un fallo del filtro volcaría a disco la RAM del invitado.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } < 0 {
        return Err(Error::last_os("making the process undumpable"));
    }
    // SAFETY: argumentos enteros. Lo exigen Landlock y seccomp a quien no es root.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
        return Err(Error::last_os("giving up new privileges"));
    }
    forbid_files()?;
    forbid_calls()
}

fn require_single_thread() -> Result<()> {
    let threads = std::fs::read_dir("/proc/self/task").map_err(|source| Error::Os {
        operation: "counting threads",
        source,
    })?;
    match threads.count() {
        1 => Ok(()),
        count => Err(Error::TooLateToEnclose(count)),
    }
}

/// `landlock_ruleset_attr` de `<linux/landlock.h>`.
#[repr(C)]
struct Ruleset {
    files: u64,
    network: u64,
    scoped: u64,
}

const LANDLOCK_VERSION: libc::c_uint = 1;

/// Todo lo que sabe prohibir cada versión de Landlock.
fn everything(version: i32) -> Ruleset {
    let rights: u32 = match version {
        ..=1 => 13,
        2 => 14,
        3 | 4 => 15,
        _ => 16,
    };
    Ruleset {
        files: (1 << rights) - 1,
        // Abrir puertos TCP y conectarse a ellos.
        network: if version >= 4 { 0b11 } else { 0 },
        // Sockets abstractos y señales a procesos de fuera.
        scoped: if version >= 6 { 0b11 } else { 0 },
    }
}

fn landlock_version() -> Result<i32> {
    // SAFETY: sin reglas, solo pregunta la versión.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            ptr::null::<Ruleset>(),
            0usize,
            LANDLOCK_VERSION,
        )
    };
    if version < 1 {
        return Err(Error::last_os("asking for Landlock"));
    }
    Ok(version as i32)
}

/// Landlock sin una sola excepción. Lo que un kernel viejo no sepa prohibir lo para el filtro de llamadas.
fn forbid_files() -> Result<()> {
    let ruleset = everything(landlock_version()?);
    // SAFETY: puntero a una estructura viva con su tamaño. Lo que el kernel no conoce va a cero, que es
    // como pide que se le pase.
    let raw = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const ruleset,
            size_of::<Ruleset>(),
            0,
        )
    };
    if raw < 0 {
        return Err(Error::last_os("creating the Landlock rules"));
    }
    // SAFETY: descriptor nuevo que nadie más posee.
    let rules = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    // SAFETY: descriptor válido y argumento entero.
    if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0) } < 0 {
        return Err(Error::last_os("applying the Landlock rules"));
    }
    Ok(())
}

/// Qué se hace con una llamada al sistema. Los argumentos se miran por sus 32 bits de abajo, que son
/// los únicos que usa el kernel en todos los casos de [`rules`].
enum Rule {
    Allow,
    /// El argumento tiene que ser uno de estos.
    OneOf(u32, Vec<u32>),
    /// `argumento & máscara` tiene que dar esto.
    Bits {
        argument: u32,
        mask: u32,
        value: u32,
    },
    /// Como si el kernel no la tuviera: quien la usa sabe apañarse con otra.
    Missing,
}

/// Lo que usa una máquina desde que se encierra hasta que acaba. Todo lo demás la mata.
fn rules() -> Vec<(libc::c_long, Rule)> {
    use Rule::{Allow, Bits, Missing, OneOf};
    // SAFETY: sin requisitos.
    let process = unsafe { libc::getpid() };
    // Primero lo del camino caliente, con `KVM_RUN` delante.
    let mut requests: Vec<u32> = sys::REQUESTS
        .iter()
        .map(|&request| request as u32)
        .collect();
    requests.push(libc::FIONBIO as u32);
    // Memoria que se pueda ejecutar, ninguna más de la que ya hay.
    let not_executable = |argument| Bits {
        argument,
        mask: libc::PROT_EXEC as u32,
        value: 0,
    };
    // Con esto, un envío abre una conexión sin pasar por `connect`, y Landlock no siempre lo ha mirado.
    let not_connecting = |argument| Bits {
        argument,
        mask: libc::MSG_FASTOPEN as u32,
        value: 0,
    };
    let mut rules = vec![(libc::SYS_ioctl, OneOf(1, requests))];
    let allowed = [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_ppoll,
        libc::SYS_futex,
        libc::SYS_recvfrom,
        libc::SYS_recvmsg,
        libc::SYS_shutdown,
        libc::SYS_close,
        libc::SYS_fstat,
        libc::SYS_fdatasync,
        libc::SYS_lseek,
        libc::SYS_ftruncate,
        libc::SYS_memfd_create,
        libc::SYS_eventfd2,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_clock_gettime,
        libc::SYS_getrandom,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_set_robust_list,
        libc::SYS_rseq,
        libc::SYS_sigaltstack,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_restart_syscall,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ];
    rules.extend(allowed.map(|call| (call, Allow)));
    rules.extend([
        (libc::SYS_sendto, not_connecting(3)),
        (libc::SYS_sendmsg, not_connecting(2)),
        // Lo de cualquier socket, no lo propio de IP o de TCP.
        (
            libc::SYS_setsockopt,
            OneOf(1, vec![libc::SOL_SOCKET as u32]),
        ),
        (libc::SYS_mmap, not_executable(2)),
        (libc::SYS_mprotect, not_executable(2)),
        // Sin F_SETOWN, que haría llegar señales a otros procesos.
        (
            libc::SYS_fcntl,
            OneOf(
                1,
                [
                    libc::F_DUPFD_CLOEXEC,
                    libc::F_GETFD,
                    libc::F_GETFL,
                    libc::F_ADD_SEALS,
                    libc::F_GET_SEALS,
                ]
                .map(|command| command as u32)
                .to_vec(),
            ),
        ),
        // Señales, solo a hilos propios.
        (libc::SYS_tgkill, OneOf(0, vec![process as u32])),
        // Hilos sí, procesos no.
        (
            libc::SYS_clone,
            Bits {
                argument: 0,
                mask: libc::CLONE_THREAD as u32,
                value: libc::CLONE_THREAD as u32,
            },
        ),
        // Sus opciones van en memoria, donde el filtro no puede mirar.
        (libc::SYS_clone3, Missing),
        // Aceptan rutas, y con ellas se puede averiguar qué ficheros hay.
        (libc::SYS_statx, Missing),
        (libc::SYS_newfstatat, Missing),
    ]);
    rules
}

/// Desplazamientos dentro de `seccomp_data`.
const CALL_NUMBER: u32 = 0;
const ARCHITECTURE: u32 = 4;
const ARGUMENTS: u32 = 16;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

fn statement(code: u32, value: u32) -> libc::sock_filter {
    jump(code, value, 0, 0)
}

fn jump(code: u32, value: u32, if_true: u8, if_false: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: if_true,
        jf: if_false,
        k: value,
    }
}

/// Traduce las reglas a un programa BPF. Solo salta hacia delante, y cada regla acaba decidiendo.
fn compile(rules: &[(libc::c_long, Rule)]) -> Vec<libc::sock_filter> {
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    let allow = statement(RETURN, libc::SECCOMP_RET_ALLOW);
    let kill = statement(RETURN, libc::SECCOMP_RET_KILL_PROCESS);

    let mut program = vec![
        statement(LOAD, ARCHITECTURE),
        jump(EQUAL, AUDIT_ARCH_X86_64, 1, 0),
        kill,
        statement(LOAD, CALL_NUMBER),
    ];
    for (call, rule) in rules {
        let body = match rule {
            Rule::Allow => vec![allow],
            Rule::Missing => vec![statement(
                RETURN,
                libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
            )],
            Rule::OneOf(argument, values) => {
                let mut body = vec![statement(LOAD, ARGUMENTS + 8 * argument)];
                // Quien acierta salta por encima de los que quedan y de `kill`.
                let distances = (1..=values.len()).rev();
                let checks = values.iter().zip(distances);
                body.extend(checks.map(|(&value, left)| jump(EQUAL, value, left as u8, 0)));
                body.extend([kill, allow]);
                body
            }
            Rule::Bits {
                argument,
                mask,
                value,
            } => vec![
                statement(LOAD, ARGUMENTS + 8 * argument),
                statement(AND, *mask),
                jump(EQUAL, *value, 1, 0),
                kill,
                allow,
            ],
        };
        // Los saltos son de un byte: una lista más larga haría saltar a donde no es.
        assert!(body.len() <= usize::from(u8::MAX), "the rule is too long");
        program.push(jump(EQUAL, *call as u32, 0, body.len() as u8));
        program.extend(body);
    }
    program.push(kill);
    program
}

fn forbid_calls() -> Result<()> {
    let mut program = compile(&rules());
    let filter = libc::sock_fprog {
        len: u16::try_from(program.len()).map_err(|_| Error::Os {
            operation: "building the system call filter",
            source: io::ErrorKind::InvalidInput.into(),
        })?,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: puntero a un programa vivo durante la llamada, con su longitud. El kernel lo copia.
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &raw const filter,
        )
    };
    if result != 0 {
        return Err(Error::last_os("installing the system call filter"));
    }
    Ok(())
}

/// Cada intento va en un proceso aparte, que es esta misma prueba con [`PROBE`] puesto: lo de aquí no
/// tiene vuelta atrás.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuestMemory, PAGE_SIZE, PageMap};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, ExitStatus};

    const PROBE: &str = "MITOSIS_TEST_PROBE";
    const DENIED: i32 = 10;
    const DONE: i32 = 11;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Walls {
        None,
        Files,
        All,
    }

    type Attempt = fn() -> io::Result<()>;

    fn check(result: libc::c_long) -> io::Result<()> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn call(number: libc::c_long, arguments: [libc::c_long; 4]) -> io::Result<()> {
        let [a, b, c, d] = arguments;
        // SAFETY: los usos de abajo pasan enteros, descriptores que no existen o punteros nulos, que el
        // kernel rechaza por su cuenta.
        check(unsafe { libc::syscall(number, a, b, c, d) })
    }

    fn parent() -> libc::c_long {
        // SAFETY: sin requisitos.
        libc::c_long::from(unsafe { libc::getppid() })
    }

    /// Lo que Landlock tiene que parar él solo, sin ayuda del filtro, y desde qué versión.
    const WITH_FILES: [(&str, i32, Attempt); 7] = [
        ("read a file", 1, || File::open("/etc/passwd").map(|_| ())),
        ("list a directory", 1, || std::fs::read_dir("/").map(|_| ())),
        ("create a file", 1, || tempfile::tempfile().map(|_| ())),
        // La capa de disco que un clon comparte con sus hermanos y que solo recibe para leer.
        ("reopen a file to write it", 1, || {
            let layer = std::env::var("MITOSIS_TEST_LAYER").map_err(io::Error::other)?;
            let path = format!("/proc/self/fd/{layer}");
            OpenOptions::new().write(true).open(path).map(|_| ())
        }),
        ("connect over TCP", 4, || {
            let address = std::env::var("MITOSIS_TEST_TCP").map_err(io::Error::other)?;
            TcpStream::connect(address).map(|_| ())
        }),
        ("reach an abstract socket", 6, || {
            let name = std::env::var("MITOSIS_TEST_NAME").map_err(io::Error::other)?;
            let address = SocketAddr::from_abstract_name(name)?;
            UnixStream::connect_addr(&address).map(|_| ())
        }),
        ("signal another process", 6, || {
            call(libc::SYS_kill, [parent(), 0, 0, 0])
        }),
    ];

    /// Lo que mata al proceso, aunque la llamada fuese a fallar igual.
    const WITH_CALLS: [(&str, Attempt); 21] = [
        ("open", || File::open("/dev/null").map(|_| ())),
        ("ask about a path", || call(libc::SYS_access, [0, 0, 0, 0])),
        ("delete", || call(libc::SYS_unlink, [0, 0, 0, 0])),
        ("socket", || UnixStream::pair().map(|_| ())),
        ("connect", || call(libc::SYS_connect, [-1, 0, 0, 0])),
        ("connect by sending", || {
            call(libc::SYS_sendto, [-1, 0, 0, libc::MSG_FASTOPEN.into()])
        }),
        ("connect by sending a message", || {
            call(libc::SYS_sendmsg, [-1, 0, libc::MSG_FASTOPEN.into(), 0])
        }),
        ("tune TCP", || {
            call(libc::SYS_setsockopt, [-1, libc::IPPROTO_TCP.into(), 0, 0])
        }),
        ("execute", || call(libc::SYS_execve, [0, 0, 0, 0])),
        ("fork", || {
            call(libc::SYS_clone, [libc::SIGCHLD.into(), 0, 0, 0])
        }),
        ("signal a process", || {
            call(libc::SYS_kill, [parent(), 0, 0, 0])
        }),
        ("signal a thread of another process", || {
            call(libc::SYS_tgkill, [parent(), parent(), 0, 0])
        }),
        ("signal through a file", || {
            call(libc::SYS_fcntl, [0, libc::F_SETOWN.into(), parent(), 0])
        }),
        ("trace", || call(libc::SYS_ptrace, [-1, 0, 0, 0])),
        ("map executable memory", || {
            let protection = libc::c_long::from(libc::PROT_READ | libc::PROT_EXEC);
            call(libc::SYS_mmap, [0, 0, protection, 0])
        }),
        ("make memory executable", || {
            call(libc::SYS_mprotect, [0, 0, libc::PROT_EXEC.into(), 0])
        }),
        // Escribir en la terminal de quien lo lanzó, como si tecleara.
        ("type in the terminal", || {
            call(libc::SYS_ioctl, [-1, libc::TIOCSTI as i64, 0, 0])
        }),
        // KVM_CREATE_DEVICE, que no usamos.
        ("ask KVM for something else", || {
            call(libc::SYS_ioctl, [-1, 0xc00c_aee0, 0, 0])
        }),
        ("become dumpable", || {
            call(libc::SYS_prctl, [libc::PR_SET_DUMPABLE.into(), 1, 0, 0])
        }),
        ("load a program in the kernel", || {
            call(libc::SYS_bpf, [-1, 0, 0, 0])
        }),
        // `read` con el número de la otra ABI de 64 bits.
        ("use the x32 calls", || call(0x4000_0000, [-1, 0, 0, 0])),
    ];

    /// Lo que una máquina hace en su vida, sin KVM.
    fn live() -> io::Result<()> {
        let layer = tempfile::tempfile()?;
        let pages = PageMap::open().map_err(io::Error::other)?;
        share_one_heap().map_err(io::Error::other)?;
        enclose_thread().map_err(io::Error::other)?;

        layer.write_all_at(b"mine", 0)?;
        let memory = GuestMemory::new(4 * PAGE_SIZE).map_err(io::Error::other)?;
        let template = memory.seal().map_err(io::Error::other)?;
        let clone = template.fork(&pages).map_err(io::Error::other)?;
        clone
            .write(PAGE_SIZE, b"mine")
            .and_then(|()| clone.seal())
            .map_err(io::Error::other)?;
        let threads: Vec<_> = (0..4u8)
            .map(|n| std::thread::spawn(move || vec![n; 8 << 20].len()))
            .collect();
        for thread in threads {
            thread.join().map_err(|_| io::Error::other("a thread"))?;
        }
        // Trozos pequeños, que salen del montón: al soltarlos, encoge.
        let small = std::thread::spawn(|| (0..4000).map(|_| vec![7u8; 10_000]).collect::<Vec<_>>());
        let small = small.join().map_err(|_| io::Error::other("a thread"))?;
        assert_eq!(small.len(), 4000);
        std::thread::spawn(move || drop(small))
            .join()
            .map_err(|_| io::Error::other("a thread"))?;
        // Que un fallo nuestro se pueda leer antes de acabar.
        let failure = std::thread::spawn(|| panic!("on purpose")).join();
        assert!(failure.is_err());
        // Lo que se rechaza sin matar, porque la biblioteca estándar lo intenta y tiene alternativa.
        let refused = call(libc::SYS_statx, [0, 0, 0, 0]).map_err(|error| error.raw_os_error());
        assert_eq!(refused, Err(Some(libc::ENOSYS)));
        Ok(())
    }

    #[test]
    fn probe() {
        let Ok(probe) = std::env::var(PROBE) else {
            return;
        };
        let (walls, name) = probe.split_once(':').unwrap();
        if name == "live" {
            live().unwrap();
            std::process::exit(DONE);
        }
        let files = WITH_FILES.iter().map(|&(name, _, attempt)| (name, attempt));
        let mut attempts = files.chain(WITH_CALLS);
        let (_, attempt) = attempts.find(|(known, _)| *known == name).unwrap();
        match walls {
            "Files" => {
                // SAFETY: argumentos enteros.
                let result = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
                assert_eq!(result, 0);
                forbid_files().unwrap();
            }
            "All" => enclose_thread().unwrap(),
            _ => {}
        }
        match attempt() {
            Ok(()) => std::process::exit(DONE),
            Err(error) => {
                eprintln!("{name}: {error}");
                std::process::exit(DENIED);
            }
        }
    }

    fn start(walls: Walls, name: &str, environment: &[(&str, String)]) -> ExitStatus {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cage::tests::probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE, format!("{walls:?}:{name}"))
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .output()
            .unwrap();
        let mut errors = io::stderr().lock();
        writeln!(errors, "{walls:?}, {name}: {}", output.status).unwrap();
        errors.write_all(&output.stderr).unwrap();
        output.status
    }

    #[test]
    fn what_a_machine_needs_still_works_inside() {
        assert_eq!(start(Walls::All, "live", &[]).code(), Some(DONE));
    }

    #[test]
    fn landlock_alone_stops_what_would_work_outside() {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let name = format!("mitosis-test-{}", std::process::id());
        let _abstract =
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
        let layer = tempfile::tempfile().unwrap();
        let layer = File::open(format!("/proc/self/fd/{}", layer.as_raw_fd())).unwrap();
        // SAFETY: descriptor válido y argumento entero: que lo hereden los procesos de los intentos.
        let result = unsafe { libc::fcntl(layer.as_raw_fd(), libc::F_SETFD, 0) };
        assert_eq!(result, 0);
        let environment = [
            ("MITOSIS_TEST_TCP", tcp.local_addr().unwrap().to_string()),
            ("MITOSIS_TEST_NAME", name),
            ("MITOSIS_TEST_LAYER", layer.as_raw_fd().to_string()),
        ];
        let version = landlock_version().unwrap();
        for (attempt, needs, _) in WITH_FILES {
            let outside = start(Walls::None, attempt, &environment);
            assert_eq!(outside.code(), Some(DONE), "{attempt} fails on its own");
            if version >= needs {
                let inside = start(Walls::Files, attempt, &environment);
                assert_eq!(inside.code(), Some(DENIED), "{attempt}");
            }
            let caged = start(Walls::All, attempt, &environment);
            assert_eq!(caged.signal(), Some(libc::SIGSYS), "{attempt}");
        }
    }

    #[test]
    fn a_forbidden_call_kills_the_process() {
        for (attempt, _) in WITH_CALLS {
            let outside = start(Walls::None, attempt, &[]);
            assert!(outside.code().is_some(), "{attempt} dies on its own");
            let caged = start(Walls::All, attempt, &[]);
            assert_eq!(caged.signal(), Some(libc::SIGSYS), "{attempt}");
        }
    }

    /// Creer que hay menos de lo que hay encerraría peor sin que nada más lo notara.
    #[test]
    fn landlock_is_at_least_what_the_kernel_brings() {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
        let mut numbers = release.split(|c: char| !c.is_ascii_digit());
        let mut next = || numbers.next().unwrap().parse::<u32>().unwrap();
        let kernel = (next(), next());
        let known = [
            ((5, 13), 1),
            ((5, 19), 2),
            ((6, 2), 3),
            ((6, 7), 4),
            ((6, 10), 5),
            ((6, 12), 6),
        ];
        let expected = known.iter().rev().find(|(since, _)| *since <= kernel);
        let version = landlock_version().unwrap();
        assert!(version >= expected.unwrap().1, "{version} on {release}");
    }

    /// Pedirle a un kernel lo que no conoce lo rechaza entero, y pedirle de menos deja algo abierto.
    #[test]
    fn each_landlock_is_asked_for_all_it_knows() {
        for (version, files, network, scoped) in [
            (1, 0x1fff, 0, 0),
            (2, 0x3fff, 0, 0),
            (3, 0x7fff, 0, 0),
            (4, 0x7fff, 3, 0),
            (5, 0xffff, 3, 0),
            (6, 0xffff, 3, 3),
            (7, 0xffff, 3, 3),
        ] {
            let rules = everything(version);
            let asked = (rules.files, rules.network, rules.scoped);
            assert_eq!(asked, (files, network, scoped), "version {version}");
        }
    }

    #[test]
    fn with_other_threads_around_it_is_too_late() {
        // Esta prueba ya tiene al menos el hilo principal al lado.
        let result = std::thread::spawn(enclose).join().unwrap();
        assert!(matches!(result, Err(Error::TooLateToEnclose(_))));
    }
}
