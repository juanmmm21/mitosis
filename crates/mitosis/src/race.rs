//! Varios agentes con el mismo encargo, cada uno en un clon de la misma plantilla. De cada uno sale un parche, y
//! se quedan los que pasan las pruebas.

use crate::judge::{Entry, Judge};
use crate::names::{Names, Reservation};
use crate::run::reachable;
use crate::{Error, LinuxArgs};
use clap::Args;
use mitosis::{
    Agent, AgentError, AllowList, Boot, Destination, Limits, PROJECT_DIRECTORY, Patch, Prepared,
    Project, ProjectError, Recipe, Report, Running, Supervisor, try_out,
};
use mt_protocol::{ExitStatus, Output};
use mt_vm::MAX_CPUS;
use std::fs;
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// El proceso de un clon y sus tablas de páginas.
const CLONE_OVERHEAD: u64 = 64 << 20;
const FAMILY_OVERHEAD: u64 = 128 << 20;
/// Lo que devuelve un shell que no puede ejecutar lo que se le pide.
const NOT_EXECUTABLE: u8 = 126;
const NOT_FOUND: u8 = 127;
/// Han trabajado, pero ningún parche pasa las pruebas.
const NO_WINNER: u8 = 1;

#[derive(Debug, Args)]
pub struct RaceArgs {
    /// What every agent has to do
    task: String,
    /// Git repository of the project
    #[arg(long, default_value = ".")]
    repository: PathBuf,
    /// Commit or branch to start from; what is not committed is left out
    #[arg(long, default_value = "HEAD")]
    revision: String,
    /// Shell command that installs the dependencies and compiles the project, once for everybody
    #[arg(long, value_name = "COMMAND", default_value = "")]
    prepare: String,
    /// Domain and port that can be reached while preparing, and only then; can be repeated
    #[arg(long, value_name = "DOMAIN:PORT")]
    allow: Vec<Destination>,
    /// Shell command that passes when the project is right
    #[arg(long, value_name = "COMMAND")]
    test: String,
    /// File or folder that has to stay as it is, like the tests; can be repeated
    ///
    /// Counts from the root of the repository. The changes that an agent makes there stay in its patch, but the
    /// patch is judged without them. Whatever decides how the tests run is worth protecting too.
    #[arg(long, value_name = "PATH")]
    protect: Vec<String>,
    /// How many agents compete
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..=32))]
    agents: u32,
    /// Most that all the agents together can spend, in dollars at API prices
    ///
    /// Everyone gets an equal share. Claude Code checks it between turns, so the last one can go over. With a
    /// subscription nothing is charged, but it is still a measure of the quota used.
    #[arg(long, value_name = "USD", value_parser = crate::money)]
    budget: f64,
    /// Folder for the patches; it must be new or empty
    #[arg(long, value_name = "PATH")]
    output: PathBuf,
    /// Model, as Claude Code calls it
    #[arg(long)]
    model: Option<String>,
    /// Stop every agent after this many seconds and keep what it has done
    #[arg(long, default_value_t = 1800)]
    timeout: u64,
    /// Seconds to prepare the project
    #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
    prepare_timeout: u64,
    /// Seconds to run the tests
    #[arg(long, value_name = "SECONDS", default_value_t = 600)]
    test_timeout: u64,
    #[command(flatten)]
    linux: LinuxArgs,
    /// Processors of every machine, also while preparing
    ///
    /// All the machines together never use more than the agents or these, whichever is more, plus one. Compiling
    /// with more of them also takes more memory. By default 4, or as many as this computer has.
    #[arg(long, default_value_t = usual_cpus(), hide_default_value = true, value_parser = clap::value_parser!(u8).range(1..=i64::from(MAX_CPUS)))]
    cpus: u8,
    /// Root disk: an ext4 image with git and whatever the project needs
    #[arg(long, env = "MITOSIS_DISK")]
    disk: PathBuf,
    /// Memory that every clone can write, in MiB; as much as the guest has by default
    #[arg(long)]
    room: Option<u64>,
    /// Directory for the temporary files with the machines' writes
    #[arg(long, default_value = "/var/tmp")]
    scratch: PathBuf,
    /// Claude Code executable
    #[arg(long, default_value = "claude")]
    claude: PathBuf,
}

/// A partir de cuatro, preparar mejora ya poco y el escritorio se queda sin sitio.
fn usual_cpus() -> u8 {
    const USUAL: u8 = 4;
    let host = thread::available_parallelism().map_or(1, usize::from);
    u8::try_from(host).map_or(USUAL, |host| host.min(USUAL))
}

#[derive(Debug, thiserror::Error)]
pub enum RaceError {
    #[error("{0} is not empty")]
    OutputInUse(PathBuf),
    #[error("the test command cannot run: exit code {0}")]
    BrokenTest(u8),
    #[error("running the tests before any change: {0}")]
    Test(#[source] ProjectError),
    #[error("not every agent can have a machine, so none has started: {0}")]
    Clones(#[source] mitosis::Error),
}

/// Un agente a punto de empezar.
struct Contestant {
    number: u32,
    name: String,
    machine: Running,
    listener: UnixListener,
    _reservation: Reservation,
}

struct Attempt {
    report: Result<Report, AgentError>,
    /// Lo que haya cambiado, si llegó a trabajar.
    changes: Option<Result<Option<Patch>, ProjectError>>,
    elapsed: Duration,
}

pub fn race(args: &RaceArgs) -> Result<u8, Error> {
    // Lo que puede fallar sin esperar, antes que nada.
    claim(&args.output)?;
    let names = Names::of_user()?;
    let mitosis = std::env::current_exe().map_err(Error::Itself)?;
    let project = Project::open(&args.repository, &args.revision)?;
    let protected = args
        .protect
        .iter()
        .map(|path| project.path(path))
        .collect::<Result<Vec<_>, _>>()?;
    if protected.is_empty() {
        eprintln!("nothing is protected: an agent can pass the tests by changing them");
    }
    let supervisor = Supervisor::new(args.scratch.clone(), Some(args.limits()))?;

    let start = Instant::now();
    let prepared = args.prepare(&project, &supervisor)?;
    eprintln!("project ready in {:.1} s", start.elapsed().as_secs_f64());
    args.check_tests(&supervisor, &prepared)?;

    // Todos antes de que empiece ninguno: si no caben, no se ha gastado nada.
    let contestants = (1..=args.agents)
        .map(|number| enter(number, &names, &supervisor, &prepared))
        .collect::<Result<Vec<_>, _>>()?;
    let task = args.briefing(&protected);
    let attempts: Vec<_> = thread::scope(|scope| {
        let running: Vec<_> = contestants
            .into_iter()
            .map(|contestant| {
                let (task, mitosis) = (&task, &mitosis);
                let (project, prepared) = (&project, &prepared);
                scope.spawn(move || {
                    let number = contestant.number;
                    let attempt = args.compete(contestant, mitosis, task, project, prepared);
                    tell(number, &attempt);
                    let saved = save(&args.output, number, &attempt);
                    (attempt, saved)
                })
            })
            .collect();
        running
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });

    let costs = attempts.iter().map(|(attempt, _)| attempt.cost());
    // `sum` de nada da menos cero, y se vería el signo.
    let known = costs.clone().flatten().fold(0.0, |sum, cost| sum + cost);
    let unknown = costs.filter(Option::is_none).count();
    let note = match unknown {
        0 => String::new(),
        count => format!(", without {count} that did not say"),
    };
    eprintln!("spent ${known:.3} of ${:.2}{note}", args.budget);

    let mut entries = Vec::new();
    for (number, (attempt, saved)) in (1..).zip(attempts) {
        saved?;
        if let Some(Ok(Some(patch))) = attempt.changes {
            entries.push(Entry {
                number,
                patch,
                elapsed: attempt.elapsed,
            });
        }
    }
    let judge = Judge {
        project: &project,
        prepared: &prepared,
        supervisor: &supervisor,
        protected: &protected,
        test: &args.test,
        limit: Duration::from_secs(args.test_timeout),
        folder: &args.output,
    };
    let ranking = judge.rank(entries)?;
    for number in &ranking {
        println!("{}", patch_path(&args.output, *number).display());
    }
    match ranking.first() {
        Some(winner) => {
            eprintln!("patch {winner} wins");
            Ok(0)
        }
        None => {
            eprintln!("no patch passes the tests");
            Ok(NO_WINNER)
        }
    }
}

impl RaceArgs {
    fn limits(&self) -> Limits {
        let (memory, room) = (self.linux.memory_size(), self.room());
        Limits {
            // La plantilla puede llegar a ser la RAM entera.
            memory: memory + u64::from(self.agents) * (room + CLONE_OVERHEAD) + FAMILY_OVERHEAD,
            room,
            // Los agentes pasan casi todo el rato esperando al modelo: sus vCPU se reparten estas.
            cpus: self.agents.max(self.cpus.into()) + 1,
        }
    }

    /// En bytes. Un clon no puede escribir más que toda su RAM.
    fn room(&self) -> u64 {
        let memory = self.linux.memory_size();
        self.room
            .map_or(memory, |room| room.saturating_mul(1 << 20).min(memory))
    }

    fn prepare(&self, project: &Project, supervisor: &Supervisor) -> Result<Prepared, Error> {
        let mut online = supervisor.clone();
        if !self.allow.is_empty() {
            online = online.reaching(Arc::new(AllowList::new(self.allow.clone())));
        }
        let machine = online.boot(Boot {
            kernel: &self.linux.kernel,
            init: &self.linux.init,
            disk: &self.disk,
            memory: self.linux.memory_size(),
            cpus: self.cpus,
            command_line: &self.linux.command_line(),
            verbose: self.linux.verbose,
        })?;
        let recipe = Recipe {
            script: &self.prepare,
            limit: Duration::from_secs(self.prepare_timeout),
        };
        Ok(project.prepare(machine, recipe, show)?)
    }

    /// En un clon que se tira. Que fallen es lo normal si el encargo es arreglarlas; que no se puedan ejecutar
    /// es que la orden o la preparación están mal, y ningún agente lo arreglaría.
    fn check_tests(&self, supervisor: &Supervisor, prepared: &Prepared) -> Result<(), Error> {
        let machine = supervisor.clone_of(&prepared.template)?;
        let limit = Duration::from_secs(self.test_timeout);
        match try_out(&machine, &self.test, limit, show).map_err(RaceError::Test)? {
            ExitStatus::Code(0) => {
                eprintln!("the tests already pass before any change: passing them proves little")
            }
            ExitStatus::Code(code @ (NOT_EXECUTABLE | NOT_FOUND)) => {
                return Err(RaceError::BrokenTest(code).into());
            }
            _ => eprintln!("the tests fail before any change"),
        }
        Ok(())
    }

    fn briefing(&self, protected: &[String]) -> String {
        let judged = if protected.is_empty() {
            String::new()
        } else {
            format!(
                "\n\nIt will be run without your changes to these paths, so do not rely on them:\n\n{}",
                protected.join("\n")
            )
        };
        format!(
            "The project is in {PROJECT_DIRECTORY}, inside your machine, with its dependencies ready. There is no \
             network. Do the task below by changing the files there: your changes are collected when you finish, \
             committed or not. This command tells whether the project is right:\n\n{}{judged}\n\nTask:\n\n{}",
            self.test, self.task
        )
    }

    fn compete(
        &self,
        contestant: Contestant,
        mitosis: &Path,
        task: &str,
        project: &Project,
        prepared: &Prepared,
    ) -> Attempt {
        let agent = Agent {
            program: &self.claude,
            mitosis,
            machine: &contestant.name,
            directory: PROJECT_DIRECTORY,
            model: self.model.as_deref(),
            budget: Some(self.budget / f64::from(self.agents)),
        };
        let machine = &contestant.machine;
        let start = Instant::now();
        let report = reachable(&contestant.listener, machine, || {
            agent.work(task, Some(Duration::from_secs(self.timeout)))
        });
        let elapsed = start.elapsed();
        // Quedarse sin tiempo o sin cupo no quita que lo hecho pueda valer.
        let worked = matches!(report, Ok(_) | Err(AgentError::TimedOut(_)));
        Attempt {
            changes: worked.then(|| project.changes(prepared, machine)),
            report,
            elapsed,
        }
    }
}

impl Attempt {
    fn cost(&self) -> Option<f64> {
        self.report.as_ref().ok()?.cost
    }
}

/// Los parches de otra vez han costado cupo: no se pisan.
fn claim(output: &Path) -> Result<(), Error> {
    let error = |source| Error::File {
        path: output.to_owned(),
        source,
    };
    fs::create_dir_all(output).map_err(error)?;
    let mut entries = fs::read_dir(output).map_err(error)?;
    if entries.next().is_some() {
        return Err(RaceError::OutputInUse(output.to_owned()).into());
    }
    Ok(())
}

fn enter(
    number: u32,
    names: &Names,
    supervisor: &Supervisor,
    prepared: &Prepared,
) -> Result<Contestant, Error> {
    let name = format!("race-{}-{number}", process::id());
    let (listener, reservation) = names.reserve(&name)?;
    let machine = supervisor
        .clone_of(&prepared.template)
        .map_err(RaceError::Clones)?;
    eprintln!("agent {number} works in {name}");
    Ok(Contestant {
        number,
        name,
        machine,
        listener,
        _reservation: reservation,
    })
}

fn show(output: Output<'_>) -> io::Result<()> {
    let (Output::Stdout(data) | Output::Stderr(data)) = output;
    io::stderr().write_all(data)
}

fn tell(number: u32, attempt: &Attempt) {
    let ending = match &attempt.report {
        Ok(Report { answer: Ok(_), .. }) => "finished".to_owned(),
        Ok(Report {
            answer: Err(reason),
            ..
        }) => format!("could not finish ({reason})"),
        Err(error) => error.to_string(),
    };
    let cost = match attempt.cost() {
        Some(cost) => format!(", ${cost:.3}"),
        None => String::new(),
    };
    let changes = match &attempt.changes {
        None => String::new(),
        Some(Ok(None)) => ", no changes".to_owned(),
        Some(Ok(Some(patch))) => format!(", {patch}"),
        Some(Err(error)) => format!(", no patch: {error}"),
    };
    let elapsed = attempt.elapsed.as_secs();
    eprintln!("agent {number}: {ending}, {elapsed} s{cost}{changes}");
}

fn patch_path(folder: &Path, number: u32) -> PathBuf {
    folder.join(format!("{number}.patch"))
}

/// Guarda lo que contestó y su parche.
fn save(folder: &Path, number: u32, attempt: &Attempt) -> Result<(), Error> {
    let write = |path: PathBuf, content: &[u8]| {
        fs::write(&path, content).map_err(|source| Error::File { path, source })
    };
    if let Ok(Report {
        answer: Ok(answer), ..
    }) = &attempt.report
    {
        write(folder.join(format!("{number}.txt")), answer.as_bytes())?;
    }
    match &attempt.changes {
        Some(Ok(Some(patch))) => write(patch_path(folder, number), &patch.bytes),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command};
    use clap::Parser;

    const MIB: u64 = 1 << 20;

    fn race(options: &[&str]) -> RaceArgs {
        let base = [
            "mitosis", "race", "fix it", "--test", "true", "--budget", "1",
        ];
        let files = [
            "--output", "o", "--kernel", "k", "--init", "i", "--disk", "d",
        ];
        let arguments = base.iter().chain(&files).chain(options);
        match Cli::try_parse_from(arguments).unwrap().command {
            Command::Race(arguments) => *arguments,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_family_has_room_for_its_template_and_every_clone() {
        let options = ["--memory", "1024", "--agents", "3", "--cpus", "2"];
        let limits = race(&[&options[..], &["--room", "200"]].concat()).limits();
        assert_eq!(limits.room, 200 * MIB);
        assert_eq!(limits.memory, (1024 + 3 * (200 + 64) + 128) * MIB);
        assert_eq!(limits.cpus, 4);
        // Un clon no puede escribir más que su RAM.
        assert_eq!(race(&options).room(), 1024 * MIB);
        let huge = u64::MAX.to_string();
        let race = race(&[&options[..], &["--room", &huge]].concat());
        assert_eq!(race.room(), 1024 * MIB);
    }

    #[test]
    fn patches_of_another_time_are_not_overwritten() {
        let folder = tempfile::tempdir().unwrap();
        let output = folder.path().join("new/patches");
        claim(&output).unwrap();
        claim(&output).unwrap();
        fs::write(patch_path(&output, 1), "patch").unwrap();
        assert!(output.join("1.patch").exists());
        let result = claim(&output);
        assert!(matches!(
            result,
            Err(Error::Race(RaceError::OutputInUse(_)))
        ));
    }
}
