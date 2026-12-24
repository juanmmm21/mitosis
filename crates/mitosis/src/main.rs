use clap::{Parser, Subcommand};
use mt_vm::{Config, Initramfs, Machine, Outcome};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const COMMAND_LINE: &str = "console=ttyS0 reboot=k panic=-1";

#[derive(Debug, Parser)]
#[command(version, about = "A from-scratch KVM hypervisor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Boot a Linux kernel with a single program as its init
    Boot {
        /// Uncompressed x86_64 kernel (vmlinux)
        #[arg(long)]
        kernel: PathBuf,
        /// Static executable to run as init
        #[arg(long)]
        init: PathBuf,
        /// Guest memory in MiB
        #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(32..=3072))]
        memory: u64,
        /// Stop the machine after this many seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Show the kernel's boot messages
        #[arg(long)]
        verbose: bool,
    },
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Machine(#[from] mt_vm::Error),
    #[error("the guest did not finish in {0} s")]
    TimedOut(u64),
    #[error("the guest was interrupted")]
    Interrupted,
}

fn main() -> ExitCode {
    let Command::Boot {
        kernel,
        init,
        memory,
        timeout,
        verbose,
    } = Cli::parse().command;
    match boot(&kernel, &init, memory << 20, timeout, verbose) {
        Ok(elapsed) => {
            eprintln!("guest finished after {:.1} ms", elapsed.as_secs_f64() * 1e3);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("mitosis: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Tiempo desde que se empieza a crear la máquina hasta que el invitado se apaga.
fn boot(
    kernel: &Path,
    init: &Path,
    memory: u64,
    timeout: Option<u64>,
    verbose: bool,
) -> Result<Duration, Error> {
    let kernel = read(kernel)?;
    let initramfs = Initramfs::with_init(&read(init)?)?.finish()?;
    let command_line = if verbose {
        COMMAND_LINE.to_owned()
    } else {
        format!("{COMMAND_LINE} quiet")
    };

    let start = Instant::now();
    let mut machine = Machine::linux(
        Config {
            memory,
            disk: None,
            vsock: None,
        },
        &kernel,
        &initramfs,
        &command_line,
        io::stdout(),
    )?;
    let (finished, wait) = mpsc::channel::<()>();
    if let Some(seconds) = timeout {
        let kicker = machine.kicker();
        thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(seconds))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                kicker.kick();
            }
        });
    }
    let outcome = machine.run()?;
    drop(finished);
    match (outcome, timeout) {
        (Outcome::Finished, _) => Ok(start.elapsed()),
        (Outcome::Interrupted, Some(seconds)) => Err(Error::TimedOut(seconds)),
        (Outcome::Interrupted, None) => Err(Error::Interrupted),
    }
}

fn read(path: &Path) -> Result<Vec<u8>, Error> {
    std::fs::read(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })
}
