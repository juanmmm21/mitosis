//! Lanza a Claude Code con las manos dentro de una máquina y sin nada del anfitrión (ADR 0003).

use crate::excerpt::readable;
use crate::{MCP_COMMAND, tools};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const SERVER: &str = "mitosis";
/// Lo único que pasa de nuestro entorno: encontrar la sesión del usuario, los nombres de las máquinas y la
/// salida a Internet. Otras variables cambian qué herramientas tiene Claude Code.
const ENVIRONMENT: [&str; 17] = [
    "HOME",
    "PATH",
    "USER",
    "LANG",
    "XDG_CONFIG_HOME",
    "XDG_RUNTIME_DIR",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
];

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("starting {program}: {source}")]
    Start { program: PathBuf, source: io::Error },
    #[error("preparing an empty folder for the agent: {0}")]
    Folder(#[source] io::Error),
    #[error("the agent has something besides the tools of its machine, so it was stopped: {0}")]
    NotCaged(String),
    #[error("the agent started without the tools of its machine")]
    NoTools,
    #[error("the agent did not finish in {} s", .0.as_secs())]
    TimedOut(Duration),
    #[error("the agent left without an answer")]
    Vanished,
}

/// Cómo acabó un agente que llegó a trabajar.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// Lo que contestó o, si no pudo acabar, por qué. Sin caracteres de control.
    pub answer: Result<String, String>,
    /// En dólares, a precio de API, según Claude Code. Con una suscripción no se cobra, pero mide el cupo.
    pub cost: Option<f64>,
    pub turns: Option<u64>,
}

/// Un agente que solo puede actuar dentro de una máquina con nombre.
#[derive(Clone, Copy, Debug)]
pub struct Agent<'a> {
    /// Claude Code; si es solo un nombre, se busca en el `PATH`.
    pub program: &'a Path,
    /// El ejecutable de mitosis, que le sirve las herramientas.
    pub mitosis: &'a Path,
    /// El nombre de la máquina.
    pub machine: &'a str,
    /// Carpeta de dentro en la que trabaja.
    pub directory: &'a str,
    pub model: Option<&'a str>,
    /// Tope de gasto, en dólares. Lo cuenta Claude Code entre un turno y el siguiente, así que el último puede
    /// pasarse.
    pub budget: Option<f64>,
}

enum Event {
    Caged(Result<(), AgentError>),
    Finished(Report),
}

/// Al soltarlo no queda nada en marcha.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        // Si ya ha acabado, no hay nada que matar.
        let _ = self.0.kill().and_then(|()| self.0.wait());
    }
}

impl Agent<'_> {
    /// Le da el encargo y espera a que acabe.
    pub fn work(&self, task: &str, limit: Option<Duration>) -> Result<Report, AgentError> {
        // Un plazo que no cabe en el reloj es como no tenerlo.
        let end = limit.and_then(|limit| Some((limit, Instant::now().checked_add(limit)?)));
        // Vacía: un `@fichero` en el encargo se lee sin pasar por ninguna herramienta, y solo alcanza la
        // carpeta de trabajo.
        let folder = tempfile::tempdir().map_err(AgentError::Folder)?;
        let failed = |source| AgentError::Start {
            program: self.program.to_owned(),
            source,
        };
        // Una ruta relativa lo es a nuestra carpeta y no a la suya. Un nombre suelto se busca en el `PATH`.
        let program = if self.program.components().count() > 1 {
            std::path::absolute(self.program).map_err(failed)?
        } else {
            self.program.to_owned()
        };
        let mut child = Command::new(program)
            .args(self.arguments())
            .current_dir(folder.path())
            .env_clear()
            .envs(
                ENVIRONMENT
                    .iter()
                    .filter_map(|name| Some((name, std::env::var_os(name)?))),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let (input, output) = (child.stdin.take(), child.stdout.take());
        let _process = Process(child);
        let (Some(input), Some(output)) = (input, output) else {
            return Err(AgentError::Vanished);
        };
        let (events, received) = mpsc::channel();
        let task = task.to_owned();
        // Suelto a propósito: acaba cuando el proceso cierra la salida, y al salir de aquí ya ha muerto.
        thread::spawn(move || attend(input, &task, output, &events));

        let mut caged = false;
        loop {
            let event = match end {
                None => received.recv().map_err(RecvTimeoutError::from),
                Some((_, end)) => {
                    received.recv_timeout(end.saturating_duration_since(Instant::now()))
                }
            };
            match (event, end) {
                (Ok(Event::Caged(result)), _) => {
                    result?;
                    caged = true;
                }
                // Sin haber dicho qué tiene no se da nada por bueno.
                (Ok(Event::Finished(Report { answer: Ok(_), .. })), _) if !caged => {
                    return Err(AgentError::NotCaged("it never said what it has".to_owned()));
                }
                (Ok(Event::Finished(report)), _) => return Ok(report),
                (Err(RecvTimeoutError::Timeout), Some((limit, _))) => {
                    return Err(AgentError::TimedOut(limit));
                }
                (Err(_), _) => return Err(AgentError::Vanished),
            }
        }
    }

    /// Varias se solapan a propósito, por si una versión cambia lo que hace alguna: ver el ADR 0003.
    fn arguments(&self) -> Vec<OsString> {
        let server = json!({"mcpServers": {SERVER: {
            "command": self.mitosis.to_string_lossy(),
            "args": [MCP_COMMAND, self.machine, "--directory", self.directory],
        }}});
        let server = server.to_string();
        let allowed = format!("mcp__{SERVER}");
        let mut arguments = vec![
            // Ninguna herramienta propia.
            "--tools",
            "",
            // Ni las de los servidores MCP del usuario y de su cuenta, que `--tools` no quita.
            "--strict-mcp-config",
            "--mcp-config",
            &server,
            // Ni sus ajustes, que pueden traer órdenes que se lanzan solas.
            "--setting-sources",
            "",
            // Un encargo que empiece por una barra es texto, no una orden.
            "--disable-slash-commands",
            // Que `@/ruta` no salga de la carpeta de trabajo. También quita ajustes y servidores.
            "--restricted",
            // Lo que no esté permitido aquí se niega sin preguntar.
            "--permission-mode",
            "dontAsk",
            "--allowedTools",
            &allowed,
            "--no-session-persistence",
            "--output-format",
            "stream-json",
            "--verbose",
        ];
        if let Some(model) = self.model {
            arguments.extend(["--model", model]);
        }
        let budget = self.budget.map(|budget| budget.to_string());
        if let Some(budget) = &budget {
            arguments.extend(["--max-budget-usd", budget]);
        }
        // Al final: `--allowedTools` y `--mcp-config` se comen todo lo que no empiece por un guion.
        arguments.push("--print");
        arguments.into_iter().map(OsString::from).collect()
    }
}

/// Entrega el encargo y cuenta lo que importa de lo que va diciendo.
fn attend(mut input: ChildStdin, task: &str, output: ChildStdout, events: &Sender<Event>) {
    // Por la entrada, para que no se vea en la lista de procesos. Si falla es que ya se ha ido, y lo dirá
    // la salida.
    let _ = input.write_all(task.as_bytes());
    drop(input);
    for line in BufReader::new(output).lines() {
        let Ok(line) = line else { return };
        let Some(event) = serde_json::from_str(&line)
            .ok()
            .as_ref()
            .and_then(read_event)
        else {
            continue;
        };
        // Sin nadie esperando, tampoco hay nada que hacer.
        if events.send(event).is_err() {
            return;
        }
    }
}

fn read_event(message: &Value) -> Option<Event> {
    match (message["type"].as_str()?, message["subtype"].as_str()) {
        ("system", Some("init")) => Some(Event::Caged(check(message))),
        ("result", kind) => {
            let text = readable(message["result"].as_str().unwrap_or_default().as_bytes());
            let answer = if message["is_error"] == false && kind == Some("success") {
                Ok(text)
            } else if text.is_empty() {
                Err(readable(kind.unwrap_or("no reason").as_bytes()))
            } else {
                Err(text)
            };
            Some(Event::Finished(Report {
                answer,
                cost: message["total_cost_usd"].as_f64(),
                turns: message["num_turns"].as_u64(),
            }))
        }
        _ => None,
    }
}

/// Las opciones pueden cambiar de una versión a otra: lo que cuenta es lo que él dice que tiene. Lo dice
/// antes de que el modelo haga nada.
fn check(message: &Value) -> Result<(), AgentError> {
    let list = |key: &str| {
        let list = message[key].as_array();
        list.ok_or_else(|| AgentError::NotCaged(format!("it does not list its {key}")))
    };
    let own = |tool: &Value| {
        let name = tool.as_str()?.strip_prefix("mcp__")?;
        let name = name.strip_prefix(SERVER)?.strip_prefix("__")?;
        tools::NAMES.contains(&name).then_some(())
    };
    let tools = list("tools")?;
    if let Some(other) = tools.iter().find(|tool| own(tool).is_none()) {
        return Err(AgentError::NotCaged(readable(other.to_string().as_bytes())));
    }
    let servers = list("mcp_servers")?;
    if let Some(other) = servers.iter().find(|server| server["name"] != SERVER) {
        return Err(AgentError::NotCaged(readable(other.to_string().as_bytes())));
    }
    if tools.len() < tools::NAMES.len() {
        return Err(AgentError::NoTools);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// Un programa que hace de Claude Code: `script` es lo que dice y hace.
    fn pretend(script: &str, limit: Duration) -> Result<Report, AgentError> {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("claude");
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let agent = Agent {
            program: &program,
            mitosis: Path::new("/usr/bin/mitosis"),
            machine: "box",
            directory: "/work",
            model: None,
            budget: None,
        };
        // Otra prueba puede estar lanzando un proceso con el fichero aún abierto para escribir.
        loop {
            match agent.work("do it", Some(limit)) {
                Err(AgentError::Start { source, .. })
                    if source.kind() == io::ErrorKind::ExecutableFileBusy => {}
                other => return other,
            }
        }
    }

    const LIMIT: Duration = Duration::from_secs(20);

    fn init(extra_tool: &str, extra_server: &str) -> String {
        let tools = tools::NAMES.map(|name| format!(r#""mcp__mitosis__{name}""#));
        let tools = tools.join(",");
        format!(
            r#"echo '{{"type":"system","subtype":"init","tools":[{tools}{extra_tool}],"mcp_servers":[{{"name":"mitosis"}}{extra_server}]}}'"#
        )
    }

    const DONE: &str = r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"done\u001b[2J","total_cost_usd":0.25,"num_turns":3}'"#;

    #[test]
    fn a_caged_agent_gets_the_task_and_answers() {
        let script = format!(
            r#"[ "$(cat)" = "do it" ] || exit 1; {}; {DONE}"#,
            init("", "")
        );
        let report = Report {
            answer: Ok("done[2J".to_owned()),
            cost: Some(0.25),
            turns: Some(3),
        };
        assert_eq!(pretend(&script, LIMIT).unwrap(), report);
    }

    #[test]
    fn an_agent_with_anything_else_is_stopped() {
        for announced in [
            init(r#","Bash""#, ""),
            init(r#","mcp__mitosis__other""#, ""),
            init(r#","mcp__mitosis_fake__run""#, ""),
            init(",7", ""),
            init("", r#",{"name":"palo"}"#),
            r#"echo '{"type":"system","subtype":"init"}'"#.to_owned(),
            String::new(),
        ] {
            // Si no se le parase, esperaría mucho más que el plazo.
            let wait = if announced.is_empty() { "" } else { "sleep 60" };
            let result = pretend(&format!("{announced}\n{wait}\n{DONE}"), LIMIT);
            assert!(
                matches!(result, Err(AgentError::NotCaged(_))),
                "{announced}: {result:?}"
            );
        }
        let empty = r#"echo '{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}'"#;
        assert!(matches!(pretend(empty, LIMIT), Err(AgentError::NoTools)));
    }

    #[test]
    fn failures_and_silence_are_told_apart() {
        let failed = r#"echo '{"type":"result","subtype":"error_max_turns","is_error":true}'"#;
        let report = pretend(&format!("{}; {failed}", init("", "")), LIMIT).unwrap();
        assert_eq!(report.answer, Err("error_max_turns".to_owned()));
        assert_eq!(report.cost, None);
        let result = pretend("echo nonsense", LIMIT);
        assert!(matches!(result, Err(AgentError::Vanished)), "{result:?}");
        let result = pretend("exec sleep 60", Duration::from_millis(200));
        assert!(matches!(result, Err(AgentError::TimedOut(_))), "{result:?}");
    }

    #[test]
    fn a_limit_beyond_the_clock_is_no_limit() {
        let script = format!("{}; {DONE}", init("", ""));
        assert!(pretend(&script, Duration::from_secs(u64::MAX)).is_ok());
    }

    #[test]
    fn nothing_is_left_running_when_the_time_is_up() {
        let folder = tempfile::tempdir().unwrap();
        let note = folder.path().join("id");
        let script = format!("echo $$ > '{}'; exec sleep 60", note.display());
        let result = pretend(&script, Duration::from_secs(2));
        assert!(matches!(result, Err(AgentError::TimedOut(_))), "{result:?}");
        let id = fs::read_to_string(note).unwrap();
        let process = Path::new("/proc").join(id.trim());
        assert!(!process.exists(), "{} is still there", process.display());
    }

    /// La jaula de verdad la prueba `scripts/kvm-test.sh`; esto, que nadie quite un cerrojo sin darse cuenta.
    #[test]
    fn it_is_started_with_every_lock() {
        let agent = Agent {
            program: Path::new("claude"),
            mitosis: Path::new("/usr/bin/mitosis"),
            machine: "box",
            directory: "/work",
            model: Some("haiku"),
            budget: Some(0.5),
        };
        let arguments = agent.arguments();
        let arguments: Vec<&str> = arguments
            .iter()
            .map(|text| text.to_str().unwrap())
            .collect();
        let after = |name: &str| {
            let at = arguments.iter().position(|argument| *argument == name);
            arguments[at.unwrap_or_else(|| panic!("{name} is missing")) + 1]
        };
        for (name, value) in [
            ("--tools", ""),
            ("--setting-sources", ""),
            ("--permission-mode", "dontAsk"),
            ("--allowedTools", "mcp__mitosis"),
            ("--model", "haiku"),
            ("--max-budget-usd", "0.5"),
        ] {
            assert_eq!(after(name), value, "{name}");
        }
        for name in [
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--restricted",
            "--no-session-persistence",
        ] {
            after(name);
        }
        let servers: Value = serde_json::from_str(after("--mcp-config")).unwrap();
        let server = json!({
            "command": "/usr/bin/mitosis",
            "args": ["mcp", "box", "--directory", "/work"],
        });
        assert_eq!(servers, json!({"mcpServers": {"mitosis": server}}));
        assert_eq!(arguments.last(), Some(&"--print"));
    }
}
