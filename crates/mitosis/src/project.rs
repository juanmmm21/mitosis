//! Mete un repositorio en una máquina, lo prepara y la congela: de ahí salen los clones de los agentes
//! (ADR 0003).

use crate::call::{Call, Stop, shell};
use crate::excerpt::Excerpt;
use crate::supervisor::{Error, LAST_WORDS, Running, is_cut_off};
use mt_protocol::{ClientError, Command, ExitStatus, Output};
use mt_vm::Template;
use std::fmt::{self, Display, Formatter};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{self, Child, Stdio};
use std::time::Duration;

/// Dónde queda el proyecto dentro de la máquina.
pub const PROJECT_DIRECTORY: &str = "/work";

/// `$1` es el árbol, que llega empaquetado por la entrada, y `$2` el tipo de sus identificadores. Queda un repositorio con un solo commit.
const LOAD: &str = r#"set -e
mkdir -p /work
cd /work
[ -z "$(ls -A)" ] || { echo "/work is not empty in this image" >&2; exit 1; }
git init -q --object-format="$2"
git config user.name mitosis
git config user.email mitosis@localhost
git index-pack --stdin >/dev/null
git reset -q --hard "$(git commit-tree -m base "$1")"
"#;

/// Lo que la preparación haya cambiado también es punto de partida: si no, saldría en el parche de todos.
///
/// El `sync` es para los clones: lo que quede por escribir lo escribiría cada uno en su capa.
const SETTLE: &str = r#"set -e
git add -A
git diff --cached --quiet || git commit -q --no-verify -m prepared
git rev-parse HEAD
sync
"#;

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("running git: {0}")]
    Git(#[source] io::Error),
    #[error("{path}: {reason}")]
    Repository { path: PathBuf, reason: String },
    #[error("{0} is a submodule, and submodules are not copied")]
    Submodule(String),
    #[error("git could not pack the project")]
    Pack,
    #[error("copying the project into the machine: {0}")]
    Load(String),
    #[error("preparing the project: {0}")]
    Prepare(Ending),
    #[error("saving the prepared project: {0}")]
    Settle(String),
    #[error("it took more than {} s", .0.as_secs())]
    TimedOut(Duration),
    #[error("collecting the changes: {0}")]
    Collect(String),
    #[error("the changes do not make an acceptable patch: {0}")]
    Patch(String),
    #[error("the changes do not fit in the prepared project: {0}")]
    Fit(String),
    #[error("{0:?} is not a path of the project, counting from its root")]
    NoSuchPath(String),
    #[error("the patch is larger than {} MiB", .0 >> 20)]
    PatchTooLarge(usize),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Machine(#[from] Error),
}

/// Cómo acabó una orden que tenía que ir bien.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ending(pub ExitStatus);

impl Display for Ending {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            ExitStatus::Code(code) => write!(formatter, "exit code {code}"),
            ExitStatus::Signal(signal) => write!(formatter, "killed by signal {signal}"),
        }
    }
}

/// Una versión de un repositorio de este equipo: los ficheros de un commit, sin su historia ni nada que no
/// esté en git, que es donde suelen vivir las claves.
#[derive(Clone, Debug)]
pub struct Project {
    pub(crate) repository: PathBuf,
    pub(crate) tree: String,
}

/// Cómo dejar un proyecto listo para trabajar en él.
#[derive(Clone, Copy, Debug)]
pub struct Recipe<'a> {
    /// Orden de shell que baja las dependencias y compila; vacía, nada.
    pub script: &'a str,
    /// Para todo junto, también la copia.
    pub limit: Duration,
}

/// Una máquina congelada con un proyecto dentro.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub template: Template,
    /// Commit del que parten todos los clones. Fuera no existe: lo hace la máquina.
    pub base: String,
}

impl Project {
    /// `revision` es lo que entienda git: una rama, un commit, `HEAD`.
    pub fn open(repository: &Path, revision: &str) -> Result<Self, ProjectError> {
        let tree = format!("{revision}^{{tree}}");
        let arguments = ["rev-parse", "--verify", "--end-of-options", &tree];
        let tree = ask(repository, &arguments)?.trim().to_owned();
        let files = ask(repository, &["ls-tree", "-r", "--full-tree", "-z", &tree])?;
        // Se quedaría en una carpeta vacía, y el fallo saldría lejos de aquí.
        let submodule = files.split('\0').find(|entry| entry.starts_with("160000 "));
        if let Some((_, path)) = submodule.and_then(|entry| entry.split_once('\t')) {
            return Err(ProjectError::Submodule(path.escape_debug().to_string()));
        }
        Ok(Self {
            repository: repository.to_owned(),
            tree,
        })
    }

    /// Comprueba que `path` está en esta versión y lo devuelve como lo escribe git. Es relativo a la raíz del
    /// proyecto, aunque se haya abierto desde una subcarpeta.
    pub fn path(&self, path: &str) -> Result<String, ProjectError> {
        let missing = || ProjectError::NoSuchPath(path.to_owned());
        let parts: Option<Vec<_>> = Path::new(path)
            .components()
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let path = parts
            .filter(|parts| !parts.is_empty())
            .ok_or_else(missing)?;
        let path = path.join("/");
        let object = format!("{}:{path}", self.tree);
        let arguments = ["rev-parse", "--verify", "--end-of-options", &object];
        ask(&self.repository, &arguments).map_err(|error| match error {
            ProjectError::Repository { .. } => missing(),
            other => other,
        })?;
        Ok(path)
    }

    /// Lo copia en una máquina recién arrancada, lo prepara y la congela. `output` recibe lo que diga la
    /// preparación, tal cual.
    ///
    /// La red que haga falta es la de `machine`: los clones tendrán la de quien los ponga en marcha.
    pub fn prepare(
        &self,
        machine: Running,
        recipe: Recipe<'_>,
        output: impl FnMut(Output<'_>) -> io::Result<()>,
    ) -> Result<Prepared, ProjectError> {
        let base = Inside::within(&machine, recipe.limit, |inside| {
            self.load(inside)?;
            if !recipe.script.is_empty() {
                let status = inside.run(shell(recipe.script), PROJECT_DIRECTORY, None, output)?;
                if status != ExitStatus::Code(0) {
                    return Err(ProjectError::Prepare(Ending(status)));
                }
            }
            let settle = inside.quiet(&["sh", "-c", SETTLE], PROJECT_DIRECTORY, None)?;
            commit_in(&settle.map_err(ProjectError::Settle)?)
        })?;
        let template = machine.freeze()?;
        Ok(Prepared { template, base })
    }

    fn load(&self, inside: &Inside<'_>) -> Result<(), ProjectError> {
        let (mut git, pack) = self.pack()?;
        let format = if self.tree.len() == 64 {
            "sha256"
        } else {
            "sha1"
        };
        let arguments = ["sh", "-c", LOAD, "sh", &self.tree, format];
        let loaded = inside.quiet(&arguments, "", Some(Box::new(pack)))?;
        // La máquina ya no lee, así que git ha acabado o está a punto, aunque sea por eso.
        let packed = git.0.wait().map_err(ProjectError::Git)?;
        // Si el que falló fue él, lo que diga la máquina es solo que le faltan datos.
        if packed.code().is_some_and(|code| code != 0) {
            return Err(ProjectError::Pack);
        }
        loaded.map_err(ProjectError::Load)?;
        Ok(())
    }

    /// Lo que cuente git de sus fallos sale por la salida de errores de este proceso.
    fn pack(&self) -> Result<(Packer, impl Read + Send + 'static), ProjectError> {
        let mut child = git(&self.repository)
            .args(["pack-objects", "--revs", "--stdout", "-q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(ProjectError::Git)?;
        let (input, output) = (child.stdin.take(), child.stdout.take());
        let child = Packer(child);
        let (Some(mut input), Some(output)) = (input, output) else {
            return Err(ProjectError::Pack);
        };
        writeln!(input, "{}", self.tree).map_err(ProjectError::Git)?;
        Ok((child, output))
    }
}

/// Ejecuta una orden de shell en el proyecto de una máquina y dice cómo acabó. `output` recibe lo que diga, tal
/// cual.
pub fn try_out(
    machine: &Running,
    script: &str,
    limit: Duration,
    output: impl FnMut(Output<'_>) -> io::Result<()> + Send,
) -> Result<ExitStatus, ProjectError> {
    Inside::within(machine, limit, |inside| {
        inside.run(shell(script), PROJECT_DIRECTORY, None, output)
    })
}

/// Al soltarlo no queda nada en marcha.
struct Packer(Child);

impl Drop for Packer {
    fn drop(&mut self) {
        // Si ya ha acabado, no hay nada que matar.
        let _ = self.0.kill().and_then(|()| self.0.wait());
    }
}

/// Las órdenes que se dan dentro de una máquina con un plazo para todas.
pub(crate) struct Inside<'a> {
    machine: &'a Running,
    call: &'a Call,
}

impl Inside<'_> {
    pub fn within<T: Send>(
        machine: &Running,
        limit: Duration,
        work: impl FnOnce(&Inside<'_>) -> Result<T, ProjectError>,
    ) -> Result<T, ProjectError> {
        let call = Call::default();
        let result = call.within(limit, || {
            work(&Inside {
                machine,
                call: &call,
            })
        });
        match call.stopped() {
            // Aunque acabase bien: con el plazo vencido, lo de dentro puede haberse cortado a medias.
            Some(Stop::TimedOut(limit)) => Err(ProjectError::TimedOut(limit)),
            _ => result,
        }
    }

    pub fn run(
        &self,
        arguments: Vec<Vec<u8>>,
        directory: &str,
        input: Option<Box<dyn Read + Send>>,
        output: impl FnMut(Output<'_>) -> io::Result<()>,
    ) -> Result<ExitStatus, ProjectError> {
        let command = Command {
            arguments,
            directory: directory.into(),
            ..Command::default()
        };
        let client = self.call.connected(self.machine.connect()?)?;
        client.run(command, input, output).map_err(|error| {
            // Si no la hemos cortado nosotros, se está cayendo y es ella quien sabe por qué.
            if is_cut_off(&error) && self.call.stopped().is_none() {
                self.machine.wait_for_end(Some(LAST_WORDS)).into()
            } else {
                error.into()
            }
        })
    }

    /// Lo que dijo, por un lado si fue bien y por otro si no.
    pub fn quiet(
        &self,
        arguments: &[&str],
        directory: &str,
        input: Option<Box<dyn Read + Send>>,
    ) -> Result<Result<String, String>, ProjectError> {
        let arguments = arguments.iter().map(|&argument| argument.into()).collect();
        let mut said = Excerpt::default();
        let status = self.run(arguments, directory, input, |output| {
            let (Output::Stdout(data) | Output::Stderr(data)) = output;
            said.push(data);
            Ok(())
        })?;
        let said = said.into_text();
        Ok(match status {
            ExitStatus::Code(0) => Ok(said),
            other if said.trim().is_empty() => Err(Ending(other).to_string()),
            _ => Err(said.trim().to_owned()),
        })
    }
}

/// El commit que dice la máquina, que va al final: git puede avisar antes de otras cosas.
fn commit_in(said: &str) -> Result<String, ProjectError> {
    let last = said.lines().next_back().unwrap_or_default();
    let valid = matches!(last.len(), 40 | 64) && last.bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid {
        Ok(last.to_owned())
    } else {
        Err(ProjectError::Settle("git did not name its commit".into()))
    }
}

pub(crate) fn git(repository: &Path) -> process::Command {
    let mut command = process::Command::new("git");
    command.arg("-C").arg(repository);
    // Lanzado desde un hook, git manda su repositorio por aquí y ganaría al que se pide.
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        command.env_remove(variable);
    }
    command
}

fn ask(repository: &Path, arguments: &[&str]) -> Result<String, ProjectError> {
    let output = git(repository)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(ProjectError::Git)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(ProjectError::Repository {
        path: repository.to_owned(),
        reason: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    pub fn repository() -> tempfile::TempDir {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("a"), "one\n").unwrap();
        commands(folder.path(), &[&["init", "-q"], &["add", "a"]]);
        commit(folder.path());
        folder
    }

    pub fn commit(path: &Path) {
        let identity = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
        let commit = ["commit", "-q", "--no-verify", "--no-gpg-sign", "-m", "x"];
        commands(path, &[&[identity.as_slice(), &commit].concat()]);
    }

    pub fn commands(path: &Path, commands: &[&[&str]]) {
        for arguments in commands {
            assert!(git(path).args(*arguments).status().unwrap().success());
        }
    }

    #[test]
    fn a_revision_is_only_what_git_has_committed() {
        let folder = repository();
        let before = Project::open(folder.path(), "HEAD").unwrap();
        fs::write(folder.path().join("a"), "two\n").unwrap();
        fs::write(folder.path().join(".env"), "KEY=1\n").unwrap();
        let after = Project::open(folder.path(), "HEAD").unwrap();
        assert_eq!(before.tree, after.tree);

        let (mut git, mut pack) = after.pack().unwrap();
        let mut bytes = Vec::new();
        pack.read_to_end(&mut bytes).unwrap();
        assert!(git.0.wait().unwrap().success());
        // Cabecera, versión y cuántos objetos: el árbol y su único fichero, sin el commit.
        assert_eq!(bytes[..12], *b"PACK\0\0\0\x02\0\0\0\x02");
    }

    #[test]
    fn a_path_of_the_project_has_to_be_in_that_version() {
        let folder = repository();
        let inner = folder.path().join("tests/deep");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("one"), "x\n").unwrap();
        commands(folder.path(), &[&["add", "tests"]]);
        commit(folder.path());
        fs::write(folder.path().join("later"), "x\n").unwrap();
        // Desde una subcarpeta se sigue contando desde la raíz.
        let project = Project::open(&inner, "HEAD").unwrap();
        for (path, expected) in [
            ("a", "a"),
            ("tests/", "tests"),
            ("tests//deep/one", "tests/deep/one"),
        ] {
            assert_eq!(project.path(path).unwrap(), expected);
        }
        for wrong in [
            "",
            ".",
            "./a",
            "one",
            "later",
            "/a",
            "../a",
            "tests/../a",
            "a/b",
        ] {
            let result = project.path(wrong);
            assert!(
                matches!(result, Err(ProjectError::NoSuchPath(_))),
                "{wrong}: {result:?}"
            );
        }
    }

    #[test]
    fn the_commit_of_the_machine_has_to_look_like_one() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let said = format!("warning: something\n{commit}\n");
        assert_eq!(commit_in(&said).unwrap(), commit);
        for wrong in ["", "HEAD", &commit[1..], &commit.replace('0', "-")] {
            assert!(commit_in(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn what_cannot_be_copied_is_said_before_booting_anything() {
        let folder = repository();
        for revision in ["missing", "--all", ""] {
            let result = Project::open(folder.path(), revision);
            assert!(
                matches!(result, Err(ProjectError::Repository { .. })),
                "{revision}: {result:?}"
            );
        }
        let nowhere = tempfile::tempdir().unwrap();
        assert!(Project::open(nowhere.path(), "HEAD").is_err());

        let link = "160000,1234567890123456789012345678901234567890,vendor/lib";
        commands(
            folder.path(),
            &[&["update-index", "--add", "--cacheinfo", link]],
        );
        commit(folder.path());
        match Project::open(folder.path(), "HEAD") {
            Err(ProjectError::Submodule(path)) => assert_eq!(path, "vendor/lib"),
            other => panic!("{other:?}"),
        }
    }
}
