//! Lo que comparten las pruebas que ponen máquinas de verdad en su proceso.

// Cada fichero de pruebas compila esto por su cuenta, y no todos lo usan entero.
#![allow(dead_code)]

pub mod model;

use mitosis::{Boot, Limits, Lookup, Name, Outside, Running, Supervisor};
use mt_protocol::{Client, Command, ExitStatus, Output};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{self, Child, Stdio};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

const LAST_WORDS: Duration = Duration::from_secs(2);

/// Una sola familia para todo el proceso, con un tope que protege al resto del equipo.
pub fn supervisor() -> &'static Supervisor {
    static SHARED: LazyLock<Supervisor> = LazyLock::new(|| {
        limited(Limits {
            memory: 4 << 30,
            room: 128 << 20,
            cpus: 64,
        })
    });
    &SHARED
}

pub fn limited(limits: Limits) -> Supervisor {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mitosis"));
    Supervisor::with_program(program, std::env::temp_dir(), Some(limits)).unwrap()
}

pub fn path(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).expect("run scripts/kvm-test.sh"))
}

pub fn boot() -> Running {
    boot_with(supervisor())
}

pub fn boot_with(supervisor: &Supervisor) -> Running {
    boot_with_cpus(supervisor, 1)
}

pub fn boot_with_cpus(supervisor: &Supervisor, cpus: u8) -> Running {
    let running = supervisor.boot(Boot {
        kernel: &path("MITOSIS_KERNEL"),
        init: &path("MITOSIS_INIT"),
        disk: &path("MITOSIS_DISK"),
        memory: 128 << 20,
        cpus,
        command_line: "console=ttyS0 reboot=k panic=-1 quiet",
        verbose: false,
    });
    running.unwrap()
}

/// Ejecuta una orden de shell que tiene que ir bien. Con tope de tiempo, por si nadie contesta.
pub fn shell(machine: &Running, script: &str) -> String {
    let command = Command {
        arguments: ["sh", "-c", script].map(Into::into).to_vec(),
        ..Command::default()
    };
    let stream = machine.connect().unwrap();
    let limit = Some(Duration::from_secs(20));
    stream.set_read_timeout(limit).unwrap();
    let mut text = Vec::new();
    let status = Client::new(stream).run(command, None, |output| {
        let (Output::Stdout(data) | Output::Stderr(data)) = output;
        text.extend_from_slice(data);
        Ok(())
    });
    let text = String::from_utf8(text).unwrap();
    // Si ha cortado, quien sabe por qué es la máquina.
    let status = status
        .unwrap_or_else(|error| panic!("{error}: {}", machine.wait_for_end(Some(LAST_WORDS))));
    assert_eq!(status, ExitStatus::Code(0), "{text}");
    text
}

/// Un sitio inventado, con su nombre, que lleva a un servidor de la prueba. Todo lo demás está cerrado.
#[derive(Debug)]
struct OnlyThis(SocketAddr);

/// La dirección es de las reservadas para documentación.
const OPEN: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 80);

impl Outside for OnlyThis {
    fn route(&self, address: SocketAddrV4) -> Option<SocketAddr> {
        (address == OPEN).then_some(self.0)
    }

    fn resolve(&self, name: &Name) -> Lookup {
        match name.as_str() {
            "open.example" => Lookup::Addresses(vec![*OPEN.ip()]),
            "empty.example" => Lookup::Addresses(vec![]),
            "broken.example" => Lookup::Failed,
            "slow.example" => {
                thread::sleep(Duration::from_secs(2));
                Lookup::Addresses(vec![*OPEN.ip()])
            }
            _ => Lookup::Unknown,
        }
    }
}

/// Un servidor que atiende cada conexión con `serve`, y máquinas que solo llegan a él.
pub fn reaching(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> Supervisor {
    let address = server(serve);
    supervisor().clone().reaching(Arc::new(OnlyThis(address)))
}

pub fn server(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let serve = Arc::new(serve);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let serve = Arc::clone(&serve);
            thread::spawn(move || serve(stream.unwrap()));
        }
    });
    address
}

/// Lo que dura como mucho una máquina de las pruebas del programa entero.
pub const LIMIT: &str = "--timeout=20";

pub fn mitosis(arguments: &[&str]) -> process::Command {
    let mut command = process::Command::new(env!("CARGO_BIN_EXE_mitosis"));
    command.args(arguments).stdin(Stdio::null());
    command
}

pub fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

/// Un `XDG_RUNTIME_DIR` para la prueba: los nombres van aparte, pero el systemd que pone los topes es el de
/// siempre.
pub fn runtime() -> tempfile::TempDir {
    let runtime = tempfile::tempdir().unwrap();
    let real = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    for entry in ["systemd", "bus"] {
        symlink(real.join(entry), runtime.path().join(entry)).unwrap();
    }
    runtime
}

/// Máquina con nombre que se para al soltarla.
pub struct Named {
    process: Child,
    pub runtime: tempfile::TempDir,
}

impl Named {
    pub fn start(name: &str) -> Self {
        let runtime = runtime();
        let process = mitosis(&["run", LIMIT, "--name", name])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .spawn()
            .unwrap();
        let machine = Self { process, runtime };
        let socket = machine.runtime.path().join(format!("mitosis/{name}.sock"));
        let start = Instant::now();
        while !socket.exists() {
            assert!(start.elapsed() < Duration::from_secs(10), "no socket");
            std::thread::sleep(Duration::from_millis(2));
        }
        machine
    }

    pub fn exec(&self, name: &str, program: &[&str]) -> process::Command {
        let mut command = mitosis(&["exec", name, "--"]);
        command
            .args(program)
            .env("XDG_RUNTIME_DIR", self.runtime.path());
        command
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
