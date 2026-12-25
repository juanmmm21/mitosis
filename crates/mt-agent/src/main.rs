//! Primer proceso del invitado y agente que cumple lo que le piden desde fuera.
//!
//! Son dos procesos: el 1 solo prepara el sistema y recoge huérfanos, y su hijo atiende el canal. En
//! uno solo, recoger huérfanos le quitaría al agente el resultado de los programas que él lanza.

mod files;
mod identity;
mod network;
mod run;
mod search;
mod server;
mod system;

use rustix::process::{WaitOptions, wait};
use rustix::system::{RebootCommand, reboot};
use rustix::termios::tcdrain;
use std::convert::Infallible;
use std::error::Error;
use std::process::{Command, ExitCode};

const SERVE: &str = "serve";

fn main() -> ExitCode {
    let result = if std::process::id() == 1 {
        init()
    } else if std::env::args().nth(1).as_deref() == Some(SERVE) {
        server::serve().map_err(Into::into)
    } else {
        Err("this program only runs as the guest's init".into())
    };
    // Si `init` acaba, el kernel entra en pánico: es la forma de que el fallo se vea fuera.
    let Err(error) = result;
    eprintln!("mitosis: agent failed: {error}");
    drain_console();
    ExitCode::FAILURE
}

fn init() -> Result<Infallible, Box<dyn Error>> {
    let root = if system::prepare()? {
        "disk"
    } else {
        "initramfs"
    };
    let uptime = std::fs::read_to_string("/proc/uptime")?;
    let seconds = uptime.split(' ').next().unwrap_or_default();
    println!("mitosis: init ready on {root}, kernel up for {seconds} s");

    if !server::has_channel() {
        // Nadie puede pedir nada: la máquina solo se arrancó para ver que arranca.
        drain_console();
        reboot(RebootCommand::Restart)?;
        return Err("the kernel ignored the reboot request".into());
    }
    let server = Command::new("/proc/self/exe").arg(SERVE).spawn()?;
    loop {
        if let Some((pid, status)) = wait(WaitOptions::empty())?
            && pid.as_raw_nonzero().get().unsigned_abs() == server.id()
        {
            return Err(format!("the serving process ended: {status:?}").into());
        }
    }
}

/// La consola va por interrupciones: sin esperar, el reinicio se come lo último que se escribió.
fn drain_console() {
    // Si no es un terminal no hay nada que esperar.
    let _ = tcdrain(std::io::stdout());
}
