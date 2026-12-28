mod judge;
mod names;
mod race;
mod run;

use clap::{Args, Parser, Subcommand};
use mitosis::{Agent, Destination, Toolbox};
use mt_vm::{Config, Host, Initramfs, MAX_CPUS, Machine, Outcome};
use names::{NameError, Names};
use race::{RaceArgs, RaceError, race};
use run::{Program, execute};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const COMMAND_LINE: &str = "console=ttyS0 reboot=k panic=-1";
/// Fallo de mitosis y no del programa que se ejecuta dentro, como hace Docker.
const OWN_FAILURE: u8 = 125;
/// Lo que devuelve un programa al que le cierran la salida (128 + SIGPIPE).
const BROKEN_PIPE: u8 = 141;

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
        #[command(flatten)]
        machine: MachineArgs,
    },
    /// Boot a machine from a disk image and run a program inside
    ///
    /// The image is never modified: whatever the machine writes is gone when it stops.
    Run {
        #[command(flatten)]
        machine: MachineArgs,
        /// Root disk: an ext4 image
        #[arg(long, env = "MITOSIS_DISK")]
        disk: PathBuf,
        /// Directory for the temporary file with the machine's writes
        #[arg(long, default_value = "/var/tmp")]
        scratch: PathBuf,
        /// Let `mitosis exec` reach the machine under this name; without a program, it stays up
        #[arg(long, required_unless_present = "program")]
        name: Option<String>,
        /// Run without memory and CPU limits, for systems without a systemd user session
        #[arg(long)]
        no_limits: bool,
        /// Let the machine connect to this domain and port, like crates.io:443; can be repeated
        ///
        /// Without it the network is closed. The exact name only, not its subdomains. Private networks
        /// and this computer stay out of reach even if the name leads to them.
        #[arg(long, value_name = "DOMAIN:PORT")]
        allow: Vec<Destination>,
        #[command(flatten)]
        program: ProgramArgs,
    },
    /// Run a program inside a machine started with `mitosis run --name`
    Exec {
        name: String,
        #[command(flatten)]
        program: ProgramArgs,
    },
    /// Let Claude Code work inside a machine started with `mitosis run --name`
    ///
    /// Its only tools are the ones of `mitosis mcp`. If it announces anything else, it is stopped.
    Agent(AgentArgs),
    /// Give the same task to several agents, each in its own clone of a prepared project
    ///
    /// The project is copied into a machine, prepared and frozen. Every agent works in a clone without network,
    /// and all that comes out of it is a patch. Then every patch is tested in a clean clone. The ones that pass
    /// are listed on standard output, the smallest first. The repository is not touched. Needs a systemd user
    /// session.
    Race(Box<RaceArgs>),
    /// Serve the tools of a named machine to an agent, over MCP on standard input and output
    #[command(name = mitosis::MCP_COMMAND)]
    Mcp {
        name: String,
        #[command(flatten)]
        place: PlaceArgs,
    },
    /// Serve one machine to the supervisor that started this process
    #[command(hide = true, name = mitosis::MACHINE_COMMAND)]
    Machine,
}

#[derive(Debug, Args)]
struct MachineArgs {
    #[command(flatten)]
    linux: LinuxArgs,
    /// Processors of the guest
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=i64::from(MAX_CPUS)))]
    cpus: u8,
    /// Stop the machine after this many seconds
    #[arg(long)]
    timeout: Option<u64>,
}

#[derive(Debug, Args)]
struct LinuxArgs {
    /// Uncompressed x86_64 kernel (vmlinux)
    #[arg(long, env = "MITOSIS_KERNEL")]
    kernel: PathBuf,
    /// Static executable to run as init (mt-agent)
    #[arg(long, env = "MITOSIS_INIT")]
    init: PathBuf,
    /// Guest memory in MiB
    #[arg(long, default_value_t = 512, value_parser = clap::value_parser!(u64).range(32..=3072))]
    memory: u64,
    /// Show the guest's console, including the kernel's boot messages
    #[arg(long)]
    verbose: bool,
}

#[derive(Debug, Args)]
struct PlaceArgs {
    /// Folder of the machine where the agent works
    #[arg(long, short = 'C', value_name = "PATH", default_value = "/root", value_parser = absolute)]
    directory: String,
}

fn absolute(path: &str) -> Result<String, &'static str> {
    if path.starts_with('/') {
        Ok(path.to_owned())
    } else {
        Err("it must be an absolute path")
    }
}

#[derive(Debug, Args)]
struct AgentArgs {
    name: String,
    /// What it has to do
    task: String,
    #[command(flatten)]
    place: PlaceArgs,
    /// Model, as Claude Code calls it
    #[arg(long)]
    model: Option<String>,
    /// Stop the agent after this many seconds
    #[arg(long)]
    timeout: Option<u64>,
    /// Most it can spend, in dollars at API prices; checked between turns
    #[arg(long, value_name = "USD", value_parser = money)]
    budget: Option<f64>,
    /// Claude Code executable
    #[arg(long, default_value = "claude")]
    claude: PathBuf,
}

fn money(amount: &str) -> Result<f64, &'static str> {
    match amount.parse() {
        Ok(amount) if f64::is_finite(amount) && amount > 0.0 => Ok(amount),
        _ => Err("it must be an amount above zero, like 2.50"),
    }
}

#[derive(Debug, Args)]
struct ProgramArgs {
    /// Pass standard input to the program
    #[arg(long, short)]
    interactive: bool,
    /// Set an environment variable
    #[arg(long, short, value_name = "NAME=VALUE")]
    env: Vec<std::ffi::OsString>,
    /// Working directory inside the machine
    #[arg(long, short = 'C', value_name = "PATH")]
    directory: Option<PathBuf>,
    /// Program and its arguments
    #[arg(last = true)]
    program: Vec<std::ffi::OsString>,
}

impl ProgramArgs {
    fn program(self) -> Option<Program> {
        (!self.program.is_empty()).then_some(Program {
            arguments: self.program,
            environment: self.env,
            directory: self.directory.unwrap_or_default(),
            interactive: self.interactive,
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{path}: {source}")]
    File { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Name(#[from] NameError),
    #[error(transparent)]
    Machine(#[from] mt_vm::Error),
    #[error(transparent)]
    Client(#[from] mt_protocol::ClientError),
    #[error(transparent)]
    Running(#[from] mitosis::Error),
    #[error("receiving the socket of the supervisor: {0}")]
    Setup(#[source] io::Error),
    #[error("the machine did not finish in {0} s")]
    TimedOut(u64),
    #[error("talking to the supervisor: {0}")]
    Supervisor(#[from] mitosis::ControlError),
    #[error(transparent)]
    Agent(#[from] mitosis::AgentError),
    #[error("the agent could not finish: {0}")]
    Unfinished(String),
    #[error(transparent)]
    Project(#[from] mitosis::ProjectError),
    #[error(transparent)]
    Race(#[from] RaceError),
    #[error("serving the tools of the machine: {0}")]
    Tools(#[source] io::Error),
    #[error("finding this program: {0}")]
    Itself(#[source] io::Error),
    #[error("no program to run")]
    NoProgram,
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Boot { machine } => boot(&machine),
        Command::Run {
            machine,
            disk,
            scratch,
            name,
            no_limits,
            allow,
            program,
        } => run::run(
            &machine,
            &disk,
            &scratch,
            !no_limits,
            allow,
            name.as_deref(),
            program.program(),
        ),
        Command::Exec { name, program } => exec(&name, program),
        Command::Agent(args) => agent(&args),
        Command::Race(args) => race(&args),
        Command::Mcp { name, place } => mcp(name, &place),
        Command::Machine => machine(),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(Error::Client(mt_protocol::ClientError::Local(error)))
            if error.kind() == io::ErrorKind::BrokenPipe =>
        {
            ExitCode::from(BROKEN_PIPE)
        }
        Err(error) => {
            eprintln!("mitosis: {error}");
            ExitCode::from(OWN_FAILURE)
        }
    }
}

/// Arranca sin disco, canal ni red y cuenta lo que tarda en apagarse desde que se empieza a crear.
fn boot(args: &MachineArgs) -> Result<u8, Error> {
    let kernel = read(&args.linux.kernel)?;
    let initramfs = Initramfs::with_init(&read(&args.linux.init)?)?.finish()?;
    let config = Config {
        memory: args.linux.memory_size(),
        cpus: args.cpus,
        disk: None,
        vsock: None,
        net: None,
    };
    let start = Instant::now();
    let host = Host::open()?;
    mt_vm::enclose().map_err(mt_vm::Error::from)?;
    let command_line = args.linux.command_line();
    let mut machine = Machine::linux(
        &host,
        config,
        &kernel,
        &initramfs,
        &command_line,
        io::stdout(),
    )?;
    let kicker = machine.kicker();
    let (finished, wait) = mpsc::channel::<()>();
    if let Some(limit) = args.limit() {
        thread::spawn(move || {
            if wait.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
                kicker.kick();
            }
        });
    }
    let outcome = machine.run()?;
    drop(finished);
    let elapsed: Duration = start.elapsed();
    match outcome {
        Outcome::Finished => {
            eprintln!("guest finished after {:.1} ms", elapsed.as_secs_f64() * 1e3);
            Ok(0)
        }
        Outcome::Interrupted => Err(args.timed_out()),
    }
}

fn exec(name: &str, program: ProgramArgs) -> Result<u8, Error> {
    let program = program.program().ok_or(Error::NoProgram)?;
    execute(Names::of_user()?.connect(name)?, program)
}

fn agent(args: &AgentArgs) -> Result<u8, Error> {
    // Antes de gastar nada: sin máquina, el agente no tendría qué hacer.
    drop(Names::of_user()?.connect(&args.name)?);
    let agent = Agent {
        program: &args.claude,
        mitosis: &std::env::current_exe().map_err(Error::Itself)?,
        machine: &args.name,
        directory: &args.place.directory,
        model: args.model.as_deref(),
        budget: args.budget,
    };
    let report = agent.work(&args.task, args.timeout.map(Duration::from_secs))?;
    println!("{}", report.answer.map_err(Error::Unfinished)?);
    Ok(0)
}

fn mcp(name: String, place: &PlaceArgs) -> Result<u8, Error> {
    let names = Names::of_user()?;
    let connect = move || names.connect(&name).map_err(|error| error.to_string());
    let toolbox = Toolbox::new(connect, &place.directory);
    mitosis::serve_tools(io::stdin().lock(), io::stdout(), &toolbox).map_err(Error::Tools)?;
    Ok(0)
}

/// El supervisor deja su socket en la entrada estándar: así llega sin tocar los demás descriptores.
fn machine() -> Result<u8, Error> {
    let socket = io::stdin().as_fd().try_clone_to_owned();
    mitosis::serve_machine(UnixStream::from(socket.map_err(Error::Setup)?))?;
    Ok(0)
}

impl MachineArgs {
    fn limit(&self) -> Option<Duration> {
        self.timeout.map(Duration::from_secs)
    }

    fn timed_out(&self) -> Error {
        Error::TimedOut(self.timeout.unwrap_or_default())
    }
}

impl LinuxArgs {
    /// En bytes.
    fn memory_size(&self) -> u64 {
        self.memory << 20
    }

    fn command_line(&self) -> String {
        // La consola serie es lenta: cada byte para la máquina.
        let quiet = if self.verbose { "" } else { " quiet" };
        format!("{COMMAND_LINE}{quiet}")
    }
}

fn read(path: &Path) -> Result<Vec<u8>, Error> {
    std::fs::read(path).map_err(|source| Error::File {
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_is_an_amount_above_zero() {
        assert_eq!(money("2.50"), Ok(2.5));
        for nonsense in ["0", "-1", "-0.0", "inf", "NaN", "", "2,50"] {
            assert!(money(nonsense).is_err(), "{nonsense}");
        }
    }

    #[test]
    fn the_folder_of_an_agent_does_not_depend_on_ours() {
        assert_eq!(absolute("/work"), Ok("/work".to_owned()));
        for relative in ["", "work", "./work", "~/work"] {
            assert!(absolute(relative).is_err(), "{relative}");
        }
    }

    #[test]
    fn the_options_of_a_machine_are_the_ones_asked_for() {
        let parse = |extra: &[&str]| -> Result<MachineArgs, clap::Error> {
            let fixed = ["mitosis", "boot", "--kernel", "k", "--init", "i"];
            let cli = Cli::try_parse_from(fixed.iter().chain(extra))?;
            match cli.command {
                Command::Boot { machine } => Ok(machine),
                other => panic!("{other:?}"),
            }
        };
        let args = parse(&["--memory", "64", "--timeout", "9"]).unwrap();
        assert_eq!(args.linux.memory_size(), 64 << 20);
        assert_eq!(args.limit(), Some(Duration::from_secs(9)));
        assert!(args.linux.command_line().ends_with(" quiet"));
        let args = parse(&["--verbose"]).unwrap();
        assert_eq!(args.limit(), None);
        assert!(!args.linux.command_line().contains("quiet"));
        for nonsense in [
            ["--memory", "31"],
            ["--memory", "3073"],
            ["--cpus", "0"],
            ["--cpus", "17"],
        ] {
            assert!(parse(&nonsense).is_err(), "{nonsense:?}");
        }
    }
}
