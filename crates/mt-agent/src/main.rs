//! Primer proceso del invitado. De momento monta lo básico, da señales de vida y apaga.

use rustix::mount::{MountFlags, mount};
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
    let flags = MountFlags::NOSUID | MountFlags::NOEXEC;
    mount("proc", "/proc", "proc", flags, None)?;
    mount("sysfs", "/sys", "sysfs", flags, None)?;
    mount("devtmpfs", "/dev", "devtmpfs", flags, None)?;

    let uptime = std::fs::read_to_string("/proc/uptime")?;
    let seconds = uptime.split(' ').next().unwrap_or_default();
    println!("mitosis: init ready, kernel up for {seconds} s");

    reboot(RebootCommand::Restart)?;
    Err("the kernel ignored the reboot request".into())
}
