//! Las manos de un agente dentro de su máquina (ADR 0003): ejecutar, leer, escribir, cambiar y buscar.

use crate::excerpt::{Bounded, Excerpt, MAX_TEXT, Window, readable};
use mt_protocol::{Client, ClientError, Command, ExitStatus, Output, Search};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

pub const NAMES: [&str; 5] = ["run", "read_file", "write_file", "edit_file", "search"];

const RUN_LIMIT: u64 = 120;
const MAX_RUN_LIMIT: u64 = 3600;
/// Mover un fichero o buscar.
const FILE_LIMIT: Duration = Duration::from_secs(60);
const DEFAULT_LINES: u64 = 2000;
/// Lo más que se cambia de una vez: hay que traerlo entero.
const MAX_EDITED: usize = 8 << 20;
/// Un modelo escribe para bash, pero una imagen mínima puede no traerlo.
const SHELL: &str = r#"command -v bash >/dev/null && exec bash -c "$1"; exec sh -c "$1""#;

type Connect = dyn Fn() -> Result<UnixStream, String> + Send + Sync;

/// Las herramientas de una máquina. Todas actúan dentro de ella, y no hay ninguna que toque el anfitrión.
pub struct Toolbox {
    connect: Box<Connect>,
    directory: String,
}

impl fmt::Debug for Toolbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Toolbox")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

/// Una llamada en marcha, que se puede cortar desde otro hilo. Al cortar la conexión, el agente de dentro
/// mata lo que hubiera lanzado.
#[derive(Debug, Default)]
pub struct Call {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    stream: Option<UnixStream>,
    stopped: Option<Stop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    TimedOut(Duration),
}

impl Call {
    /// Corta lo que esté haciendo y lo que intente después. Cuenta el primer motivo.
    pub fn stop(&self, reason: Stop) {
        let mut state = self.lock();
        state.stopped.get_or_insert(reason);
        if let Some(stream) = &state.stream {
            // Si ya se había cortado sola, no queda nada que cortar.
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn stopped(&self) -> Option<Stop> {
        self.lock().stopped
    }

    fn connected(&self, stream: UnixStream) -> Result<Client, Failure> {
        let copy = stream.try_clone().map_err(ClientError::Local)?;
        let mut state = self.lock();
        if state.stopped.is_some() {
            return Err(ClientError::Closed.into());
        }
        state.stream = Some(copy);
        Ok(Client::new(stream))
    }

    /// Hace `work` y lo corta si pasa de `limit`.
    fn within<T: Send>(&self, limit: Duration, work: impl FnOnce() -> T) -> T {
        thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            scope.spawn(move || {
                if wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                    self.stop(Stop::TimedOut(limit));
                }
            });
            let result = work();
            drop(done);
            result
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Por qué no se hizo lo que se pedía, para contárselo al agente.
#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("{0}")]
    Told(String),
    #[error(transparent)]
    Client(#[from] ClientError),
}

fn told(reason: impl Into<String>) -> Failure {
    Failure::Told(reason.into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    command: String,
    directory: Option<String>,
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    path: String,
    offset: Option<u64>,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteFile {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditFile {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    pattern: String,
    path: Option<String>,
    name: Option<String>,
}

impl Toolbox {
    /// `connect` abre una conexión nueva con el agente de la máquina. `directory` es una ruta absoluta de
    /// dentro: de ahí parten las relativas y ahí se ejecutan las órdenes.
    pub fn new(
        connect: impl Fn() -> Result<UnixStream, String> + Send + Sync + 'static,
        directory: &str,
    ) -> Self {
        let connect = Box::new(connect);
        let directory = directory.trim_end_matches('/').to_owned();
        Self { connect, directory }
    }

    /// Las herramientas tal y como las describe MCP.
    pub fn describe(&self) -> Value {
        let here = self.resolve("");
        let path =
            json!({"type": "string", "description": format!("Absolute, or relative to {here}")});
        let tool = |name: &str, description: String, required: &[&str], properties: Value| {
            json!({"name": name, "description": description, "inputSchema": {
                "type": "object", "properties": properties, "required": required,
                "additionalProperties": false,
            }})
        };
        let count = |description: String| json!({"type": "integer", "minimum": 1, "description": description});
        json!([
            tool(
                "run",
                format!(
                    "Run a shell command inside the machine, as root, and get its output and exit code. \
                     Starts in {here}; each call is a new shell. It has no input or terminal. A long output \
                     loses its middle. To leave something running, use setsid and redirect its output."
                ),
                &["command"],
                json!({
                    "command": {"type": "string"},
                    "directory": path,
                    "timeout_seconds": count(format!(
                        "It is killed after this long; {RUN_LIMIT} by default, {MAX_RUN_LIMIT} at most"
                    )),
                }),
            ),
            tool(
                "read_file",
                "Read a text file of the machine.".to_owned(),
                &["path"],
                json!({
                    "path": path,
                    "offset": count("First line, counting from 1".to_owned()),
                    "limit": count(format!("How many lines; {DEFAULT_LINES} by default")),
                }),
            ),
            tool(
                "write_file",
                "Create or replace a file of the machine, with any missing folders. Permissions are kept."
                    .to_owned(),
                &["path", "content"],
                json!({"path": path, "content": {"type": "string"}}),
            ),
            tool(
                "edit_file",
                "Replace a piece of text in a file of the machine. It must match exactly, and only once \
                 unless replace_all is set."
                    .to_owned(),
                &["path", "old_text", "new_text"],
                json!({
                    "path": path,
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                    "replace_all": {"type": "boolean"},
                }),
            ),
            tool(
                "search",
                "Search the files of the machine line by line. Gives path:line:text. Skips .git, binary \
                 files and symbolic links."
                    .to_owned(),
                &["pattern"],
                json!({
                    "pattern": {"type": "string", "description": "Regular expression, as in Rust's regex"},
                    "path": path,
                    "name": {"type": "string", "description": "Only files with this name, like *.rs"},
                }),
            ),
        ])
    }

    /// Usa una herramienta. Las dos respuestas son para el agente; el error es que no se pudo hacer.
    pub fn call(&self, name: &str, arguments: Value, call: &Call) -> Result<String, String> {
        let result = match name {
            "run" => return self.run(arguments, call).map_err(|error| error.to_string()),
            "read_file" => call.within(FILE_LIMIT, || self.read_file(arguments, call)),
            "write_file" => call.within(FILE_LIMIT, || self.write_file(arguments, call)),
            "edit_file" => call.within(FILE_LIMIT, || self.edit_file(arguments, call)),
            "search" => call.within(FILE_LIMIT, || self.search(arguments, call)),
            _ => Err(told(format!("there is no tool called {name}"))),
        };
        result.map_err(|error| match call.stopped() {
            Some(reason) => explain(reason),
            None => error.to_string(),
        })
    }

    fn run(&self, arguments: Value, call: &Call) -> Result<String, Failure> {
        let request: Run = parse(arguments)?;
        let directory = self.resolve(request.directory.as_deref().unwrap_or_default());
        let arguments = ["sh", "-c", SHELL, "sh", &request.command];
        let command = Command {
            arguments: arguments.map(Into::into).to_vec(),
            directory: directory.into_bytes(),
            ..Command::default()
        };
        let seconds = request.timeout_seconds.unwrap_or(RUN_LIMIT);
        let limit = Duration::from_secs(seconds.clamp(1, MAX_RUN_LIMIT));
        let mut excerpt = Excerpt::default();
        let result = call.within(limit, || {
            self.client(call)?
                .run(command, None, |output| {
                    let (Output::Stdout(data) | Output::Stderr(data)) = output;
                    excerpt.push(data);
                    Ok(())
                })
                .map_err(Failure::from)
        });
        let end = match (result, call.stopped()) {
            (Ok(ExitStatus::Code(code)), _) => format!("exit code {code}"),
            (Ok(ExitStatus::Signal(signal)), _) => format!("killed by signal {signal}"),
            (Err(_), Some(reason)) => explain(reason),
            (Err(error), None) => return Err(error),
        };
        let mut text = excerpt.into_text();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(format!("{text}[{end}]"))
    }

    fn read_file(&self, arguments: Value, call: &Call) -> Result<String, Failure> {
        let request: ReadFile = parse(arguments)?;
        let count = request.limit.unwrap_or(DEFAULT_LINES);
        let mut window = Window::new(request.offset.unwrap_or(1), count);
        let path = self.resolve(&request.path);
        let result = self.client(call)?.read_file(path.as_bytes(), &mut window);
        match result {
            Err(ClientError::Local(_)) if window.is_full() => {}
            result => drop(result?),
        }
        window
            .into_text()
            .map_err(|reason| told(format!("{path}: {reason}")))
    }

    fn write_file(&self, arguments: Value, call: &Call) -> Result<String, Failure> {
        let request: WriteFile = parse(arguments)?;
        let path = self.resolve(&request.path);
        self.client(call)?
            .write_file(path.as_bytes(), None, request.content.as_bytes())?;
        Ok(format!("wrote {} bytes to {path}", request.content.len()))
    }

    fn edit_file(&self, arguments: Value, call: &Call) -> Result<String, Failure> {
        let request: EditFile = parse(arguments)?;
        let path = self.resolve(&request.path);
        let mut whole = Bounded::new(MAX_EDITED);
        let result = self.client(call)?.read_file(path.as_bytes(), &mut whole);
        if whole.overflowed {
            return Err(told(format!("{path}: too large to edit, use run")));
        }
        result?;
        // Pasarlo a texto a la fuerza estropearía lo que no se ha pedido cambiar.
        let before = String::from_utf8(whole.data)
            .map_err(|_| told(format!("{path}: not UTF-8 text, use run")))?;
        let (after, count) =
            replace(&before, &request).map_err(|reason| told(format!("{path}: {reason}")))?;
        self.client(call)?
            .write_file(path.as_bytes(), None, after.as_bytes())?;
        Ok(match count {
            1 => format!("changed {path}"),
            _ => format!("changed {path} in {count} places"),
        })
    }

    fn search(&self, arguments: Value, call: &Call) -> Result<String, Failure> {
        let request: Find = parse(arguments)?;
        let path = self.resolve(request.path.as_deref().unwrap_or_default());
        let search = Search {
            pattern: request.pattern,
            path: path.into_bytes(),
            name: request.name.unwrap_or_default(),
        };
        let mut found = Bounded::new(MAX_TEXT);
        let result = self.client(call)?.search(search, &mut found);
        if !found.overflowed {
            result?;
        }
        if found.data.is_empty() {
            return Ok("[no matches]".to_owned());
        }
        if !found.overflowed {
            return Ok(readable(&found.data));
        }
        // La última puede haberse quedado a medias.
        let end = found.data.iter().rposition(|byte| *byte == b'\n');
        found.data.truncate(end.map_or(0, |end| end + 1));
        let note = "[there are more: narrow the search]";
        Ok(readable(&found.data) + note)
    }

    fn client(&self, call: &Call) -> Result<Client, Failure> {
        call.connected((self.connect)().map_err(told)?)
    }

    fn resolve(&self, path: &str) -> String {
        match path {
            "" | "." if self.directory.is_empty() => "/".to_owned(),
            "" | "." => self.directory.clone(),
            path if path.starts_with('/') => path.to_owned(),
            path => format!("{}/{path}", self.directory),
        }
    }
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, Failure> {
    serde_json::from_value(arguments).map_err(|error| told(format!("wrong arguments: {error}")))
}

fn explain(reason: Stop) -> String {
    match reason {
        Stop::Cancelled => "cancelled".to_owned(),
        Stop::TimedOut(limit) => format!("stopped: it took more than {} s", limit.as_secs()),
    }
}

/// El texto cambiado y en cuántos sitios.
fn replace(before: &str, request: &EditFile) -> Result<(String, usize), &'static str> {
    let (mut old, mut new) = (request.old_text.clone(), request.new_text.clone());
    if old.is_empty() {
        return Err("old_text is empty");
    }
    // Al leer no se enseñan los retornos de carro, así que nadie podría acertar con ellos.
    if before.contains("\r\n") && !old.contains('\r') {
        old = old.replace('\n', "\r\n");
        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    match before.matches(&old).count() {
        0 => Err("old_text is not in the file"),
        2.. if !request.replace_all => {
            Err("old_text is there more than once: add context or set replace_all")
        }
        count => Ok((before.replace(&old, &new), count)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str, replace_all: bool) -> EditFile {
        EditFile {
            path: String::new(),
            old_text: old.to_owned(),
            new_text: new.to_owned(),
            replace_all,
        }
    }

    #[test]
    fn an_edit_is_exact_and_unambiguous() {
        let changed = |text: &str, request: &EditFile| replace(text, request);
        assert_eq!(
            changed("a b a", &edit("b", "c", false)).unwrap(),
            ("a c a".to_owned(), 1)
        );
        assert!(changed("a b a", &edit("a", "c", false)).is_err());
        assert_eq!(
            changed("a b a", &edit("a", "c", true)).unwrap(),
            ("c b c".to_owned(), 2)
        );
        assert!(changed("a b a", &edit("z", "c", true)).is_err());
        assert!(changed("a b a", &edit("", "c", true)).is_err());
        assert_eq!(
            changed("a\r\nb\r\n", &edit("a\nb", "x\ny\nz", false)).unwrap(),
            ("x\r\ny\r\nz\r\n".to_owned(), 1)
        );
    }

    #[test]
    fn paths_start_from_the_directory() {
        let nowhere = || Err("closed".to_owned());
        let work = Toolbox::new(nowhere, "/work/");
        let root = Toolbox::new(nowhere, "/");
        for (path, in_work, in_root) in [
            ("", "/work", "/"),
            (".", "/work", "/"),
            ("src/a", "/work/src/a", "/src/a"),
            ("/etc", "/etc", "/etc"),
        ] {
            assert_eq!(work.resolve(path), in_work);
            assert_eq!(root.resolve(path), in_root);
        }
    }

    #[test]
    fn the_names_are_the_ones_described() {
        let toolbox = Toolbox::new(|| Err("closed".to_owned()), "/");
        let described = toolbox.describe();
        let names: Vec<_> = described.as_array().unwrap().iter().collect();
        assert!(names.iter().map(|tool| &tool["name"]).eq(NAMES));
        for name in NAMES {
            let error = toolbox.call(name, json!({"x": 1}), &Call::default());
            assert!(error.unwrap_err().starts_with("wrong arguments"), "{name}");
        }
        let gone = toolbox.call("run", json!({"command": "x"}), &Call::default());
        assert_eq!(gone.unwrap_err(), "closed");
    }

    /// Una máquina que acepta la conexión y no contesta nunca.
    fn silent() -> Toolbox {
        let kept = Mutex::new(Vec::new());
        let connect = move || {
            let (ours, theirs) = UnixStream::pair().map_err(|error| error.to_string())?;
            kept.lock().unwrap().push(theirs);
            Ok(ours)
        };
        Toolbox::new(connect, "/")
    }

    #[test]
    fn a_silent_machine_does_not_hold_a_call_forever() {
        let arguments = json!({"command": "x", "timeout_seconds": 1});
        let result = silent().call("run", arguments, &Call::default());
        assert_eq!(result.unwrap(), "[stopped: it took more than 1 s]");

        let (toolbox, call) = (silent(), Call::default());
        thread::scope(|scope| {
            let reading = scope.spawn(|| toolbox.call("read_file", json!({"path": "/x"}), &call));
            // Da igual si llega antes o después de conectar: las dos veces se corta.
            call.stop(Stop::Cancelled);
            assert_eq!(reading.join().unwrap().unwrap_err(), "cancelled");
        });
    }
}
