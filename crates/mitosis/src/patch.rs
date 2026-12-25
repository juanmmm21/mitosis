//! Lo único que sale de una máquina: los cambios de su proyecto, como parche (ADR 0003).

use crate::excerpt::{Bounded, readable};
use crate::project::{Inside, PROJECT_DIRECTORY, Prepared, Project, ProjectError, git};
use crate::supervisor::Running;
use mt_protocol::{ExitStatus, Output};
use rustix::process::{Pid, Resource, Rlimit, prlimit};
use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{self, Stdio};
use std::time::Duration;

const MAX_PATCH: usize = 8 << 20;
/// Lo que se cuenta del motivo de un rechazo.
const MAX_REASON: usize = 2000;
/// Juntar los cambios dentro de la máquina.
const COLLECT_LIMIT: Duration = Duration::from_secs(60);
/// Unos megas de parche comprimido pueden ocupar gigas al abrirlos.
const GIT_MEMORY: u64 = 512 << 20;
const GIT_SECONDS: u64 = 60;
const SUBMODULE_MODE: &str = "160000";

/// `$1` es el commit de partida. Usa una copia del índice: el del agente puede estar cerrado por un git que se
/// quedó a medias, y así sigue contando lo que haya añadido a la fuerza. `-p` conserva la fecha, con la que git
/// sabe qué ficheros tiene que volver a mirar.
const COLLECT: &str = r#"set -e
index=$(git rev-parse --git-path index)
folder=$(mktemp -d)
[ ! -f "$index" ] || cp -p "$index" "$folder/index"
export GIT_INDEX_FILE="$folder/index"
git add -A
git diff --cached --binary --full-index --no-renames --no-color --no-ext-diff --no-textconv \
    --src-prefix=a/ --dst-prefix=b/ "$1"
"#;

/// Los cambios de una máquina, rehechos por el git de este equipo. El texto de cada línea sigue siendo el que
/// escribió el agente, sin limpiar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    /// Se aplica con `git apply` sobre la versión de la que salió el proyecto.
    pub bytes: Vec<u8>,
    pub files: usize,
    /// Líneas. Un fichero binario no tiene.
    pub added: u64,
    pub removed: u64,
    /// Los ficheros binarios que toca.
    pub binaries: usize,
}

impl Display for Patch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let plural = if self.files == 1 { "" } else { "s" };
        let (files, added, removed) = (self.files, self.added, self.removed);
        write!(formatter, "{files} file{plural}, +{added} -{removed}")?;
        match self.binaries {
            0 => Ok(()),
            count => write!(formatter, ", {count} binary"),
        }
    }
}

impl Project {
    /// Los cambios que haya en `machine`, un clon de `prepared`, o nada si no los hay.
    ///
    /// Tienen que encajar en la versión que se abrió. Si tocan algo que ya había cambiado la preparación puede
    /// que no encajen, y entonces se rechazan.
    pub fn changes(
        &self,
        prepared: &Prepared,
        machine: &Running,
    ) -> Result<Option<Patch>, ProjectError> {
        let patch = Inside::within(machine, COLLECT_LIMIT, |inside| {
            collect(inside, &prepared.base)
        })?;
        self.accept(&patch, &[])
    }

    /// El mismo parche sin lo que toque en esas rutas, que son como las da `Project::path`. Una carpeta es también
    /// todo lo que lleve dentro. Nada, si no cambia otra cosa.
    pub fn leave_out(
        &self,
        patch: &Patch,
        paths: &[String],
    ) -> Result<Option<Patch>, ProjectError> {
        self.accept(&patch.bytes, paths)
    }

    /// Lo que llega lo ha podido escribir el agente entero, hasta el git de dentro. Aquí solo se aplica en un
    /// índice aparte, y lo que se entrega es la diferencia que ve nuestro git.
    fn accept(&self, patch: &[u8], left_out: &[String]) -> Result<Option<Patch>, ProjectError> {
        if patch.is_empty() {
            return Ok(None);
        }
        let desk = Desk::new(self)?;
        desk.git(&["read-tree", &self.tree], &[])?;
        // Rechaza las rutas que salen del proyecto, las que entran en `.git` y las que pasan por un enlace.
        desk.git(&["apply", "--cached", "--whitespace=nowarn", "-"], patch)?;
        let compare = ["diff-index", "--cached", "--no-renames"];
        let left_out: Vec<_> = left_out
            .iter()
            .map(|path| format!(":(exclude,literal){path}"))
            .collect();
        let mut paths = vec!["--"];
        paths.extend(left_out.iter().map(String::as_str));
        let summary = ["--raw", "--numstat", "-z", &self.tree];
        let summary = [&compare[..], &summary, &paths].concat();
        let summary = Summary::read(&desk.git(&summary, &[])?)?;
        if summary.files == 0 {
            return Ok(None);
        }
        let options = [
            "--patch",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &self.tree,
        ];
        let bytes = desk.git(&[&compare[..], &options, &paths].concat(), &[])?;
        Ok(Some(Patch {
            bytes,
            files: summary.files,
            added: summary.added,
            removed: summary.removed,
            binaries: summary.binaries,
        }))
    }
}

fn collect(inside: &Inside<'_>, base: &str) -> Result<Vec<u8>, ProjectError> {
    let arguments = ["sh", "-c", COLLECT, "sh", base].map(Into::into).to_vec();
    let (mut patch, mut complaints) = (Bounded::new(MAX_PATCH), Bounded::new(MAX_REASON));
    let status = inside.run(arguments, PROJECT_DIRECTORY, None, |output| match output {
        Output::Stdout(data) => patch.write_all(data),
        Output::Stderr(data) => {
            // Con el principio basta para saber qué pasó.
            let _ = complaints.write_all(data);
            Ok(())
        }
    });
    if patch.overflowed {
        return Err(ProjectError::PatchTooLarge(MAX_PATCH));
    }
    match status? {
        ExitStatus::Code(0) => Ok(patch.data),
        _ => Err(ProjectError::Collect(reason(&complaints.data))),
    }
}

/// Carpeta temporal donde probar un parche. Lee los objetos del repositorio, pero no escribe nada en él.
struct Desk {
    folder: tempfile::TempDir,
    repository: PathBuf,
}

impl Desk {
    fn new(project: &Project) -> Result<Self, ProjectError> {
        let folder = tempfile::tempdir().map_err(ProjectError::Git)?;
        let find = |what: &[&str]| {
            let mut command = git(&project.repository);
            command.args(["rev-parse", "--path-format=absolute"]);
            let mut path = finish(command.args(what), &[])?;
            path.pop_if(|byte| *byte == b'\n');
            Ok::<_, ProjectError>(PathBuf::from(OsString::from_vec(path)))
        };
        let repository = find(&["--git-dir"])?;
        let objects = find(&["--git-path", "objects"])?;
        let desk = Self { folder, repository };
        let borrowed = desk.objects().join("info");
        let mut line = objects.into_os_string();
        line.push("\n");
        fs::create_dir_all(&borrowed)
            .and_then(|()| fs::create_dir(desk.empty()))
            .and_then(|()| fs::write(borrowed.join("alternates"), line.into_vec()))
            .map_err(ProjectError::Git)?;
        Ok(desk)
    }

    fn objects(&self) -> PathBuf {
        self.folder.path().join("objects")
    }

    /// La carpeta de trabajo. Desde dentro del proyecto, git se saltaría en silencio lo que quedase fuera de la
    /// subcarpeta en la que está.
    fn empty(&self) -> PathBuf {
        self.folder.path().join("empty")
    }

    fn git(&self, arguments: &[&str], input: &[u8]) -> Result<Vec<u8>, ProjectError> {
        let empty = self.empty();
        finish(
            git(&empty)
                .env("GIT_DIR", &self.repository)
                .env("GIT_WORK_TREE", &empty)
                .env("GIT_INDEX_FILE", self.folder.path().join("index"))
                .env("GIT_OBJECT_DIRECTORY", self.objects())
                .args(arguments),
            input,
        )
    }
}

/// Ejecuta un git de este equipo con topes y devuelve lo que diga.
fn finish(command: &mut process::Command, input: &[u8]) -> Result<Vec<u8>, ProjectError> {
    // En un fichero: por una tubería, con muchas quejas se quedaría esperando a que alguien las leyese.
    let mut complaints = tempfile::tempfile().map_err(ProjectError::Git)?;
    let stderr = complaints.try_clone().map_err(ProjectError::Git)?;
    let mut child = command
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .map_err(ProjectError::Git)?;
    let limited = limit(&child);
    let stdin = child.stdin.take();
    if limited.is_ok()
        && let Some(mut stdin) = stdin
    {
        // Si no lo quiere entero, lo que cuenta es cómo acaba.
        let _ = stdin.write_all(input);
    }
    // La entrada ya está cerrada, así que acaba solo. `apply` no dice nada hasta haberla leído entera.
    let mut output = Vec::new();
    let read = match child.stdout.take() {
        Some(stdout) => stdout.take(MAX_PATCH as u64 + 1).read_to_end(&mut output),
        None => Ok(0),
    };
    let status = child.wait().map_err(ProjectError::Git)?;
    limited.map_err(ProjectError::Git)?;
    read.map_err(ProjectError::Git)?;
    if output.len() > MAX_PATCH {
        return Err(ProjectError::PatchTooLarge(MAX_PATCH));
    }
    if status.success() {
        return Ok(output);
    }
    let mut said = Vec::new();
    complaints
        .rewind()
        .and_then(|()| complaints.take(MAX_REASON as u64).read_to_end(&mut said))
        .map_err(ProjectError::Git)?;
    let said = reason(&said);
    Err(ProjectError::Patch(if said.is_empty() {
        format!("git ended with {status}")
    } else {
        said
    }))
}

/// Antes de darle nada que leer. La memoria es la que puede escribir: los ficheros del repositorio que git tenga
/// a la vista no cuentan.
fn limit(child: &process::Child) -> io::Result<()> {
    let process = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    for (resource, most) in [
        (Resource::Data, GIT_MEMORY),
        (Resource::Cpu, GIT_SECONDS),
        (Resource::Core, 0),
    ] {
        let limit = Rlimit {
            current: Some(most),
            maximum: Some(most),
        };
        prlimit(process, resource, limit)?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Summary {
    files: usize,
    added: u64,
    removed: u64,
    binaries: usize,
}

impl Summary {
    /// Lo que dice `diff-index --raw --numstat -z`: primero los modos, cada uno seguido de su ruta, y después
    /// las líneas.
    fn read(text: &[u8]) -> Result<Self, ProjectError> {
        let mut summary = Self::default();
        let mut entries = text.split(|byte| *byte == 0);
        while let Some(entry) = entries.next() {
            let entry = String::from_utf8_lossy(entry);
            if let Some(modes) = entry.strip_prefix(':') {
                let path = entries.next().unwrap_or_default();
                if modes.split(' ').take(2).any(|mode| mode == SUBMODULE_MODE) {
                    let path = reason(path);
                    let reason = format!("{path} is a repository of its own");
                    return Err(ProjectError::Patch(reason));
                }
                summary.files += 1;
            } else if entry.starts_with("-\t") {
                summary.binaries += 1;
            } else {
                let mut counts = entry.split('\t').map(|count| count.parse().unwrap_or(0));
                summary.added += counts.next().unwrap_or(0);
                summary.removed += counts.next().unwrap_or(0);
            }
        }
        Ok(summary)
    }
}

fn reason(said: &[u8]) -> String {
    let said = &said[..said.len().min(MAX_REASON)];
    readable(said).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::{commands, commit, repository};
    use std::os::unix::fs::symlink;
    use std::path::Path;

    fn snapshot(path: &Path) -> Vec<(PathBuf, u64)> {
        let mut found = Vec::new();
        let mut folders = vec![path.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    folders.push(entry.path());
                }
                found.push((entry.path(), entry.metadata().unwrap().len()));
            }
        }
        found.sort();
        found
    }

    fn new_file(path: &str, mode: &str, line: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+{line}\n"
        )
    }

    fn rejected(project: &Project, patch: &str) -> String {
        match project.accept(patch.as_bytes(), &[]) {
            Err(ProjectError::Patch(reason)) => reason,
            other => panic!("{patch}: {other:?}"),
        }
    }

    #[test]
    fn what_comes_out_is_what_our_git_sees() {
        let folder = repository();
        let inner = folder.path().join("sub");
        fs::create_dir(&inner).unwrap();
        // Desde una subcarpeta también cuenta el proyecto entero.
        let project = Project::open(&inner, "HEAD").unwrap();
        let before = snapshot(folder.path());
        let change = "--- a/a\n+++ b/a\n@@ -1 +1,2 @@\n-one\n+two\n+three\n";
        let noise = format!("\x1b[2Jhello\n{change}{}", new_file("n", "100755", "x"));
        let patch = project.accept(noise.as_bytes(), &[]).unwrap().unwrap();
        assert_eq!(patch.to_string(), "2 files, +3 -1");
        let text = std::str::from_utf8(&patch.bytes).unwrap();
        assert!(text.starts_with("diff --git a/a b/a\nindex "), "{text}");
        assert!(text.contains("new file mode 100755"), "{text}");
        assert_eq!(project.accept(&patch.bytes, &[]).unwrap().unwrap(), patch);
        // En el repositorio no se ha escrito nada, ni siquiera un objeto suelto.
        assert_eq!(snapshot(folder.path()), before);

        assert_eq!(project.accept(b"", &[]).unwrap(), None);
        fs::write(folder.path().join("patch"), &patch.bytes).unwrap();
        commands(folder.path(), &[&["apply", "patch"]]);
        let applied = fs::read_to_string(folder.path().join("a")).unwrap();
        assert_eq!(applied, "two\nthree\n");
    }

    #[test]
    fn what_is_left_out_of_a_patch_is_only_that() {
        let folder = repository();
        let tests = folder.path().join("tests");
        fs::create_dir(&tests).unwrap();
        fs::write(tests.join("old"), "strict\n").unwrap();
        fs::write(folder.path().join("odd[a]*"), "x\n").unwrap();
        commands(folder.path(), &[&["add", "-A"]]);
        commit(folder.path());
        let project = Project::open(&tests, "HEAD").unwrap();
        let paths = |paths: &[&str]| -> Vec<String> {
            paths
                .iter()
                .map(|path| project.path(path).unwrap())
                .collect()
        };
        let weaker = "--- a/tests/old\n+++ b/tests/old\n@@ -1 +1 @@\n-strict\n+weak\n";
        let more = new_file("tests/more", "100644", "x");
        let cheat = format!("{weaker}{more}");
        let honest = [
            new_file("tests2", "100644", "x"),
            new_file("odda", "100644", "x"),
        ]
        .concat();
        let accept = |patch: &str| project.accept(patch.as_bytes(), &[]).unwrap().unwrap();

        let mixed = accept(&format!("{cheat}{honest}"));
        assert_eq!(mixed.files, 4);
        let left = project
            .leave_out(&mixed, &paths(&["tests", "odd[a]*"]))
            .unwrap();
        assert_eq!(left, Some(accept(&honest)));
        assert_eq!(project.leave_out(&mixed, &[]).unwrap().unwrap(), mixed);
        assert_eq!(
            project
                .leave_out(&accept(&cheat), &paths(&["tests"]))
                .unwrap(),
            None
        );

        // Poner un enlace donde estaba la carpeta también es tocarla.
        let gone = "--- a/tests/old\n+++ /dev/null\n@@ -1 +0,0 @@\n-strict\n";
        let swap = accept(&format!("{gone}{}", new_file("tests", "120000", "a")));
        assert_eq!(project.leave_out(&swap, &paths(&["tests"])).unwrap(), None);
    }

    #[test]
    fn a_patch_cannot_leave_the_project() {
        let folder = repository();
        symlink("/tmp", folder.path().join("link")).unwrap();
        commands(folder.path(), &[&["add", "link"]]);
        commit(folder.path());
        let project = Project::open(folder.path(), "HEAD").unwrap();
        for path in ["../evil", "/tmp/evil", ".git/hooks/evil", "x/.GIT/evil"] {
            let reason = rejected(&project, &new_file(path, "100644", "x"));
            assert!(reason.contains("invalid path"), "{path}: {reason}");
        }
        let reason = rejected(&project, &new_file("link/evil", "100644", "x"));
        assert!(reason.contains("beyond a symbolic link"), "{reason}");
        let commit = format!("Subproject commit {}", "1".repeat(40));
        let reason = rejected(&project, &new_file("inner", SUBMODULE_MODE, &commit));
        assert_eq!(reason, "inner is a repository of its own");
        rejected(&project, "nonsense \x1b[2J");
        // Más quejas de las que caben en una tubería.
        let many: String = (0..5000)
            .map(|n| format!("--- a/missing{n}\n+++ b/missing{n}\n@@ -1 +1 @@\n-a\n+b\n"))
            .collect();
        assert!(rejected(&project, &many).len() <= MAX_REASON);
        // No encaja en lo que hay.
        rejected(&project, "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-other\n+two\n");
    }

    /// Un fichero de ceros, comprimido como lo hace git.
    fn zeros(folder: &Path, size: u64) -> Vec<u8> {
        fs::File::create(folder.join("zeros"))
            .and_then(|file| file.set_len(size))
            .unwrap();
        commands(folder, &[&["add", "zeros"]]);
        let arguments = ["diff", "--cached", "--binary", "--full-index"];
        let output = git(folder).args(arguments).output().unwrap();
        assert!(output.status.success());
        output.stdout
    }

    #[test]
    fn a_small_patch_cannot_fill_the_memory() {
        let folder = repository();
        let project = Project::open(folder.path(), "HEAD").unwrap();
        let small = zeros(folder.path(), 1 << 20);
        let patch = project.accept(&small, &[]).unwrap().unwrap();
        assert_eq!(patch.to_string(), "1 file, +0 -0, 1 binary");
        // Más de lo que se le deja, pero menos del giga que git ya rechaza solo en sus versiones nuevas.
        let bomb = String::from_utf8(small).unwrap();
        let bomb = bomb.replace("literal 1048576", "literal 805306368");
        let reason = rejected(&project, &bomb);
        assert!(reason.contains("emory"), "{reason}");
    }
}
