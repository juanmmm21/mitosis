//! Primer proceso del invitado. De momento prepara el sistema, da señales de vida y apaga.

mod system;

use rustix::system::{RebootCommand, reboot};
use std::convert::Infallible;
use std::error::Error;
use std::process::ExitCode;

fn main() -> ExitCode {
    // Si `init` acaba, el kernel entra en pánico: es la forma de que el fallo se vea fuera.
    let Err(error) = run();
    eprintln!("mitosis: init failed: {error}");
    ExitCode::FAILURE
}

fn run() -> Result<Infallible, Box<dyn Error>> {
    if std::process::id() != 1 {
        return Err("this program only runs as the guest's init".into());
    }
    let root = if system::prepare()? {
        "disk"
    } else {
        "initramfs"
    };

    let uptime = std::fs::read_to_string("/proc/uptime")?;
    let seconds = uptime.split(' ').next().unwrap_or_default();
    println!("mitosis: init ready on {root}, kernel up for {seconds} s");

    reboot(RebootCommand::Restart)?;
    Err("the kernel ignored the reboot request".into())
}
