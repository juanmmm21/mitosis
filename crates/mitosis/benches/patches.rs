//! Pasa a los parches de una carrera unas pruebas que los agentes no vieron: dice si el que gana está bien de verdad o
//! solo aprueba. Se lanza con `scripts/check-patches.sh`, que prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
mod common;

use clap::Parser;
use common::path;
use mitosis::{
    AllowList, Boot, Destination, Limits, Patch, Project, Recipe, Supervisor, try_patch,
};
use mt_protocol::Output;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(600);

#[derive(Debug, Parser)]
struct Options {
    #[arg(long)]
    repository: PathBuf,
    #[arg(long, default_value = "HEAD")]
    revision: String,
    /// Shell command that leaves the project compiled
    #[arg(long)]
    prepare: String,
    /// Shell command that adds the unseen tests and runs them, once the patch is applied
    #[arg(long)]
    test: String,
    /// Path whose changes do not count, as in the race
    #[arg(long)]
    protect: Vec<String>,
    /// Reachable while preparing
    #[arg(long)]
    allow: Vec<Destination>,
    /// Processors of every machine
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    /// Guest memory in MiB
    #[arg(long, default_value_t = 1536)]
    memory: u64,
    /// Directory for the disk layers
    #[arg(long, default_value = "/var/tmp")]
    scratch: PathBuf,
    /// Always passed by `cargo bench`
    #[arg(long, hide = true)]
    bench: bool,
    /// Absolute paths: `cargo bench` runs this from the folder of the crate
    #[arg(required = true)]
    patches: Vec<PathBuf>,
}

fn show(output: Output<'_>) -> io::Result<()> {
    let (Output::Stdout(data) | Output::Stderr(data)) = output;
    io::stderr().write_all(data)
}

fn main() {
    let options = Options::parse();
    // Antes de preparar nada: un nombre mal puesto no tiene que costar un minuto.
    let patches: Vec<_> = options
        .patches
        .iter()
        .map(|path| match fs::read(path) {
            Ok(bytes) => (path.display(), bytes),
            Err(error) => panic!("{}: {error}", path.display()),
        })
        .collect();
    let memory = options.memory << 20;
    let limits = Limits {
        // La plantilla, un clon cada vez y sus procesos.
        memory: 2 * memory + (192 << 20),
        room: memory,
        cpus: u32::from(options.cpus) + 1,
    };
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mitosis"));
    let supervisor = Supervisor::with_program(program, options.scratch, Some(limits)).unwrap();
    let project = Project::open(&options.repository, &options.revision).unwrap();
    let online = supervisor
        .clone()
        .reaching(Arc::new(AllowList::new(options.allow)));
    let machine = online.boot(Boot {
        kernel: &path("MITOSIS_KERNEL"),
        init: &path("MITOSIS_INIT"),
        disk: &path("MITOSIS_DISK"),
        memory,
        cpus: options.cpus,
        command_line: "console=ttyS0 reboot=k panic=-1 quiet",
        verbose: false,
    });
    let recipe = Recipe {
        script: &options.prepare,
        limit: LIMIT,
    };
    let prepared = project.prepare(machine.unwrap(), recipe, show).unwrap();

    for (name, bytes) in patches {
        let whole = Patch {
            bytes,
            files: 0,
            added: 0,
            removed: 0,
            binaries: 0,
        };
        let Some(patch) = project.leave_out(&whole, &options.protect).unwrap() else {
            println!("{name}: only changes what is protected");
            continue;
        };
        let clone = supervisor.clone_of(&prepared.template).unwrap();
        let trial = try_patch(&clone, &patch, &options.test, LIMIT);
        let verdict = if trial.passed() { "right" } else { "WRONG" };
        println!(
            "{name}: {verdict}, {} lines added and {} removed",
            patch.added, patch.removed
        );
        if !trial.passed() {
            println!("{:?}\n{}", trial.outcome, trial.output);
        }
    }
}
