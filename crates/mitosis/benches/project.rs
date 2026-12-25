//! Lo que gasta un clon que compila de verdad. Se lanza con `scripts/bench-project.sh`, que prepara lo que
//! necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
mod common;

use clap::Parser;
use common::path;
use mitosis::{
    AllowList, Boot, Destination, Limits, PROJECT_DIRECTORY, Project, Recipe, Running, Supervisor,
};
use mt_protocol::{Client, Command, ExitStatus, Output};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const MIB: f64 = (1 << 20) as f64;
const LIMIT: Duration = Duration::from_secs(600);
const SAMPLING: Duration = Duration::from_millis(20);

#[derive(Debug, Parser)]
#[command(args_override_self = true)]
struct Options {
    #[arg(long)]
    repository: PathBuf,
    #[arg(long, default_value = "HEAD")]
    revision: String,
    /// Shell command that leaves the project compiled
    #[arg(long)]
    prepare: String,
    /// Shell command for every clone
    #[arg(long)]
    task: String,
    /// Reachable while preparing; clones have no network
    #[arg(long)]
    allow: Vec<Destination>,
    /// Clones working at the same time
    #[arg(long, default_value_t = 2)]
    clones: u32,
    /// Processors of every machine
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    /// Guest memory in MiB
    #[arg(long, default_value_t = 1536)]
    memory: u64,
    /// What every clone can write, in MiB
    #[arg(long, default_value_t = 1024)]
    room: u64,
    /// Directory for the disk layers; if it lives in memory, they count as memory of the machines
    #[arg(long, default_value = "/var/tmp")]
    scratch: PathBuf,
    /// Always passed by `cargo bench`
    #[arg(long, hide = true)]
    bench: bool,
}

/// Memoria propia del cgroup de una máquina, en bytes. Sin caché de disco: se puede tirar.
fn usage(machine: &Running) -> Option<f64> {
    let group = fs::read_to_string(format!("/proc/{}/cgroup", machine.process_id())).ok()?;
    let group = group.trim().strip_prefix("0::")?;
    let stat = fs::read_to_string(format!("/sys/fs/cgroup{group}/memory.stat")).ok()?;
    let field = |name: &str| {
        let mut values = stat.lines().filter_map(|line| line.split_once(' '));
        let (_, value) = values.find(|(key, _)| *key == name)?;
        value.parse::<f64>().ok()
    };
    Some(field("anon")? + field("shmem")? + field("kernel")?)
}

fn run(machine: &Running, script: &str) -> Vec<u8> {
    let command = Command {
        arguments: ["sh", "-c", script].map(Into::into).to_vec(),
        directory: PROJECT_DIRECTORY.into(),
        ..Command::default()
    };
    let mut said = Vec::new();
    let stream = machine.connect().unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    let status = Client::new(stream).run(command, None, |output| {
        let (Output::Stdout(data) | Output::Stderr(data)) = output;
        said.extend_from_slice(data);
        Ok(())
    });
    let status = status.unwrap_or_else(|error| {
        let end = machine.wait_for_end(Some(Duration::from_secs(2)));
        panic!("{error}: {end}")
    });
    let text = String::from_utf8_lossy(&said);
    assert_eq!(status, ExitStatus::Code(0), "{text}");
    said
}

/// Lo que lleva escrito en su disco, en bytes.
fn written(machine: &Running) -> f64 {
    let sectors = run(machine, "sync; awk '{print $7}' /sys/block/vda/stat");
    let sectors = String::from_utf8(sectors).unwrap();
    sectors.trim().parse::<f64>().unwrap() * 512.0
}

fn main() {
    let options = Options::parse();
    let memory = options.memory << 20;
    let room = options.room << 20;
    let limits = Limits {
        // La plantilla puede llegar a ser la RAM entera, y cada clon trae además su proceso.
        memory: memory + u64::from(options.clones) * (room + (64 << 20)) + (128 << 20),
        room,
        cpus: options.clones * u32::from(options.cpus) + 1,
    };
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mitosis"));
    let supervisor = Supervisor::with_program(program, options.scratch, Some(limits)).unwrap();
    let project = Project::open(&options.repository, &options.revision).unwrap();
    let online = supervisor
        .clone()
        .reaching(Arc::new(AllowList::new(options.allow)));
    let start = Instant::now();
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
    let prepared = project.prepare(machine.unwrap(), recipe, |output| {
        let (Output::Stdout(data) | Output::Stderr(data)) = output;
        io::stderr().write_all(data)
    });
    let template = prepared.unwrap().template;
    let prepared_in = start.elapsed();
    let size = || {
        let (_, files) = template.export();
        let memory = fs::File::from(files[0].try_clone_to_owned().unwrap());
        memory.metadata().unwrap().blocks() as f64 * 512.0 / MIB
    };
    println!(
        "ready in {:.1} s, template of {:.0} MiB",
        prepared_in.as_secs_f64(),
        size()
    );

    println!(
        "{:<8}{:>10}{:>16}{:>16}",
        "clone", "task (s)", "peak mem (MiB)", "disk (MiB)"
    );
    let clones: Vec<_> = (0..options.clones)
        .map(|_| supervisor.clone_of(&template).unwrap())
        .collect();
    thread::scope(|scope| {
        for (number, clone) in clones.iter().enumerate() {
            let task = &options.task;
            scope.spawn(move || {
                let before = written(clone);
                let (done, wait) = mpsc::channel::<()>();
                let (time, peak) = thread::scope(move |scope| {
                    let sampler = scope.spawn(move || {
                        let mut peak = 0f64;
                        // Si la orden falla, el canal se cierra solo y esto también acaba.
                        while wait.recv_timeout(SAMPLING) == Err(RecvTimeoutError::Timeout) {
                            peak = peak.max(usage(clone).unwrap_or_default());
                        }
                        peak
                    });
                    let start = Instant::now();
                    run(clone, task);
                    let time = start.elapsed().as_secs_f64();
                    drop(done);
                    (time, sampler.join().unwrap())
                });
                let disk = (written(clone) - before) / MIB;
                let peak = peak / MIB;
                println!("{:<8}{time:>10.1}{peak:>16.0}{disk:>16.0}", number + 1);
            });
        }
    });
    println!("template of {:.0} MiB afterwards", size());
}
