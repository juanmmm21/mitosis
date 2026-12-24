//! Lo que comparten las pruebas que ponen máquinas de verdad en su proceso.

// Cada fichero de pruebas compila esto por su cuenta, y no todos lo usan entero.
#![allow(dead_code)]

use mitosis::{Boot, Limits, Running, Supervisor};
use mt_protocol::{Client, Command, ExitStatus, Output};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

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
    let running = supervisor.boot(Boot {
        kernel: &path("MITOSIS_KERNEL"),
        init: &path("MITOSIS_INIT"),
        disk: &path("MITOSIS_DISK"),
        memory: 128 << 20,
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
    assert_eq!(status.unwrap(), ExitStatus::Code(0), "{text}");
    text
}
