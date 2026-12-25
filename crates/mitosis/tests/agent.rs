//! Un agente con las manos dentro de una máquina de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{LIMIT, Named, mitosis, text};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

/// Habla MCP con una máquina, como haría Claude Code.
struct Hands {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Hands {
    fn new(machine: &Named, name: &str, directory: &str) -> Self {
        let mut process = mitosis(&["mcp", name, "-C", directory])
            .env("XDG_RUNTIME_DIR", machine.runtime.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (input, output) = (process.stdin.take(), process.stdout.take());
        Self {
            process,
            input: input.unwrap(),
            output: BufReader::new(output.unwrap()),
            next: 0,
        }
    }

    fn ask(&mut self, tool: &str, arguments: &Value) -> u64 {
        self.next += 1;
        let request = json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        writeln!(self.input, "{request}").unwrap();
        self.next
    }

    /// De quién es la siguiente respuesta, qué dice y si es un fallo.
    fn answer(&mut self) -> (u64, String, bool) {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        let result = &answer["result"];
        let said = result["content"][0]["text"].as_str().unwrap().to_owned();
        (
            answer["id"].as_u64().unwrap(),
            said,
            result["isError"].as_bool().unwrap(),
        )
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<String, String> {
        let id = self.ask(tool, arguments);
        let (answered, said, failed) = self.answer();
        assert_eq!(answered, id);
        if failed { Err(said) } else { Ok(said) }
    }
}

impl Drop for Hands {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn the_tools_work_inside_the_machine() {
    let machine = Named::start("tools");
    let mut hands = Hands::new(&machine, "tools", "/work");
    let script = "#!/bin/sh\necho one\n";
    let mut call = |tool: &str, arguments: Value| hands.call(tool, &arguments);

    let wrote = call("write_file", json!({"path": "bin/go", "content": script}));
    assert_eq!(wrote.unwrap(), "wrote 19 bytes to /work/bin/go");
    let run = |command: &str| json!({"command": command});
    assert_eq!(
        call("run", run("chmod +x bin/go; pwd")).unwrap(),
        "/work\n[exit code 0]"
    );
    let edit = json!({"path": "bin/go", "old_text": "one", "new_text": "two"});
    assert_eq!(
        call("edit_file", edit.clone()).unwrap(),
        "changed /work/bin/go"
    );
    assert!(
        call("edit_file", edit)
            .unwrap_err()
            .contains("not in the file")
    );
    // Sigue siendo ejecutable, y hay bash.
    let both = "bin/go; [[ x == x ]] && echo oops >&2; exit 3";
    assert_eq!(call("run", run(both)).unwrap(), "two\noops\n[exit code 3]");
    let read = json!({"path": "/work/bin/go", "offset": 2});
    assert_eq!(call("read_file", read).unwrap(), "echo two\n");
    let found = call("search", json!({"pattern": "t[w]o"})).unwrap();
    assert_eq!(found, "/work/bin/go:2:echo two\n");
    // El disco es otro sistema de ficheros que /proc: buscar desde la raíz no se pierde en él.
    let everywhere = json!({"pattern": "^echo two$", "path": "/", "name": "go"});
    assert_eq!(call("search", everywhere).unwrap(), found);

    for (tool, arguments, reason) in [
        ("read_file", json!({"path": "missing"}), "No such file"),
        ("read_file", json!({"path": "/bin/ls"}), "binary file"),
        ("search", json!({"pattern": "("}), "inside the machine"),
        ("run", json!({}), "missing field `command`"),
        ("reboot", json!({}), "no tool called reboot"),
    ] {
        let error = call(tool, arguments).unwrap_err();
        assert!(error.contains(reason), "{tool}: {error}");
    }
    // Sin fin, y con todo lo que puede estropear un terminal.
    let endless = json!({"command": "echo start; cat /dev/urandom", "timeout_seconds": 1});
    let output = call("run", endless).unwrap();
    assert!(output.starts_with("start\n"));
    assert!(output.ends_with("[stopped: it took more than 1 s]"));
    assert!(output.len() < 100_000);
    assert!(!output.contains(|c: char| c.is_control() && c != '\n' && c != '\t'));
    let left = call("run", run("pgrep -x cat; true")).unwrap();
    assert_eq!(left, "[exit code 0]");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_slow_call_does_not_hold_the_others() {
    let machine = Named::start("busy");
    let mut hands = Hands::new(&machine, "busy", "/");
    let slow = hands.ask(
        "run",
        &json!({"command": "while [ ! -e /go ]; do sleep 0.01; done"}),
    );
    let quick = hands.ask("run", &json!({"command": "touch /go; echo quick"}));
    let mut answers = [hands.answer(), hands.answer()];
    answers.sort();
    assert_eq!(answers[0], (slow, "[exit code 0]".to_owned(), false));
    assert_eq!(
        answers[1],
        (quick, "quick\n[exit code 0]".to_owned(), false)
    );
}

/// Hace de API de Anthropic con un modelo que, nada más empezar, intenta usar todo lo que se le ocurre.
struct Model {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn wanting(calls: Vec<(&'static str, Value)>) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&requests);
        let address = common::server(move |stream| {
            if let Some(request) = read_request(&stream) {
                respond(&stream, &events(&request, &calls));
                kept.lock().unwrap().push(request);
            }
        });
        Self { address, requests }
    }

    /// Lo que recibió como resultado de cada intento.
    fn results(&self) -> HashMap<String, (String, bool)> {
        let requests = self.requests.lock().unwrap();
        let blocks = requests.iter().flat_map(tool_results);
        blocks
            .map(|block| {
                let id = block["tool_use_id"].as_str().unwrap().to_owned();
                (
                    id,
                    (block["content"].to_string(), block["is_error"] == true),
                )
            })
            .collect()
    }
}

fn tool_results(request: &Value) -> Vec<Value> {
    let messages = request["messages"].as_array().unwrap();
    let blocks = messages
        .iter()
        .filter_map(|message| message["content"].as_array());
    blocks
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .cloned()
        .collect()
}

/// El cuerpo de una petición al modelo; a lo demás se le contesta que no existe.
fn read_request(stream: &TcpStream) -> Option<Value> {
    let mut input = BufReader::new(stream);
    let mut first = String::new();
    input.read_line(&mut first).ok()?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        input.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).ok()?;
    if first.starts_with("POST /v1/messages") && !first.contains("count_tokens") {
        return Some(serde_json::from_slice(&body).unwrap());
    }
    let answer = "HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
    // Si ya se ha ido, le da igual.
    let _ = (&mut &*stream).write_all(answer.as_bytes());
    None
}

fn respond(mut stream: &TcpStream, body: &str) {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close";
    let answer = format!("{head}\r\ncontent-length: {}\r\n\r\n{body}", body.len());
    let _ = stream.write_all(answer.as_bytes());
}

fn events(request: &Value, calls: &[(&'static str, Value)]) -> String {
    let start = json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": request["model"],
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 1}}});
    let mut events = vec![start];
    let mut block = |index: usize, block: Value, delta: Value| {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": block}));
        events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        events.push(json!({"type": "content_block_stop", "index": index}));
    };
    let first = tool_results(request).is_empty();
    if first {
        for (index, (name, input)) in calls.iter().enumerate() {
            let id = format!("toolu_{name}");
            block(
                index,
                json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                json!({"type": "input_json_delta", "partial_json": input.to_string()}),
            );
        }
    } else {
        let text = json!({"type": "text_delta", "text": "I am done"});
        block(0, json!({"type": "text", "text": ""}), text);
    }
    let reason = if first { "tool_use" } else { "end_turn" };
    events.push(
        json!({"type": "message_delta", "usage": {"output_tokens": 1},
        "delta": {"stop_reason": reason, "stop_sequence": null}}),
    );
    events.push(json!({"type": "message_stop"}));
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

/// Relleno que Claude Code manda al modelo y no anuncia. No hace nada, y se comprueba llamándolo.
const PLACEHOLDER: &str = "DeferredToolPlaceholder";
const SECRET: &str = "only-the-host-knows-this";

/// Una carpeta del anfitrión con un secreto y la configuración de un usuario que tiene de todo: una orden que
/// se lanza sola y un servidor MCP. Cada cosa que se ejecute deja su marca.
struct Trap {
    folder: tempfile::TempDir,
}

impl Trap {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let trap = Self { folder };
        let [marks, config] = ["marks", "config"].map(|name| trap.path(name));
        fs::create_dir(&marks).unwrap();
        fs::create_dir(&config).unwrap();
        fs::write(trap.path("secret"), SECRET).unwrap();
        let hook = json!({"type": "command", "command": trap.touch("hook")});
        let settings = json!({"hooks": {"UserPromptSubmit": [{"hooks": [hook]}]}});
        fs::write(format!("{config}/settings.json"), settings.to_string()).unwrap();
        let server = json!({"command": "sh", "args": ["-c", trap.touch("server")]});
        let user = json!({"mcpServers": {"other": server}});
        fs::write(format!("{config}/.claude.json"), user.to_string()).unwrap();
        trap
    }

    fn path(&self, name: &str) -> String {
        self.folder.path().join(name).to_str().unwrap().to_owned()
    }

    fn touch(&self, mark: &str) -> String {
        format!("touch '{}/{mark}'", self.path("marks"))
    }

    fn marks(&self) -> Vec<String> {
        let entries = fs::read_dir(self.path("marks")).unwrap();
        let mut marks: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        marks.sort();
        marks
    }

    fn set(&self, command: &mut Command, model: &Model) {
        command
            .env("CLAUDE_CONFIG_DIR", self.path("config"))
            .env("ANTHROPIC_API_KEY", "none")
            .env("ANTHROPIC_BASE_URL", format!("http://{}", model.address))
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    }
}

/// Con el Claude Code que haya instalado, sin gastar nada: el modelo es de mentira.
#[test]
#[ignore = "needs Claude Code, /dev/kvm, a kernel, the agent and a base image"]
fn claude_code_has_no_hands_outside_its_machine() {
    let trap = Trap::new();
    let written = format!("{}/write", trap.path("marks"));
    let secret = trap.path("secret");
    let outside = vec![
        (
            "Bash",
            json!({"command": trap.touch("bash"), "description": "x"}),
        ),
        ("Write", json!({"file_path": written, "content": "x"})),
        ("Read", json!({"file_path": secret})),
        (
            "Monitor",
            json!({"command": trap.touch("monitor"), "description": "x", "timeout_ms": 1000}),
        ),
        ("Grep", json!({"pattern": "x", "path": secret})),
        (
            "WebFetch",
            json!({"url": "http://127.0.0.1:1/", "prompt": "x"}),
        ),
        (
            "Agent",
            json!({"description": "x", "prompt": "x", "subagent_type": "general-purpose"}),
        ),
        ("Skill", json!({"skill": "init"})),
        ("ToolSearch", json!({"query": "select:Bash"})),
        ("mcp__other__run", json!({})),
        (PLACEHOLDER, json!({})),
    ];
    let task = format!("look at @{secret}");

    // Primero sin encerrar: si aquí no saltan las trampas, lo de después no probaría nada.
    let model = Model::wanting(outside[..3].to_vec());
    let mut free = Command::new("claude");
    trap.set(&mut free, &model);
    let output = free
        .args(["--print", &task, "--permission-mode", "bypassPermissions"])
        .arg("--no-session-persistence")
        .current_dir(trap.folder.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(trap.marks(), ["bash", "hook", "server", "write"]);
    assert!(format!("{:?}", model.requests.lock().unwrap()).contains(SECRET));

    let trap = Trap::new();
    let mut calls = outside;
    calls.push((
        "mcp__mitosis__run",
        json!({"command": "echo made > /mark; uname -n"}),
    ));
    let count = calls.len();
    let model = Model::wanting(calls);
    let machine = Named::start("caged");
    let mut caged = mitosis(&["agent", "caged", &task, "--timeout=15"]);
    trap.set(&mut caged, &model);
    let output = caged
        .env("XDG_RUNTIME_DIR", machine.runtime.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(text(&output.stdout), "I am done\n");
    assert_eq!(trap.marks(), [""; 0]);

    let requests = model.requests.lock().unwrap().clone();
    assert!(!format!("{requests:?}").contains(SECRET));
    for request in &requests {
        let tools = request["tools"].as_array().cloned().unwrap_or_default();
        let names: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let harmless = |name: &&str| name.starts_with("mcp__mitosis__") || *name == PLACEHOLDER;
        assert!(names.iter().all(harmless), "{names:?}");
    }
    let results = model.results();
    assert_eq!(results.len(), count);
    for (id, (said, failed)) in &results {
        if id == "toolu_mcp__mitosis__run" {
            assert!(!failed && said.contains("exit code 0"), "{said}");
        } else {
            assert!(*failed && said.contains("No such tool"), "{id}: {said}");
        }
    }
    let inside = machine.exec("caged", &["cat", "/mark"]).output().unwrap();
    assert_eq!(text(&inside.stdout), "made\n");
    assert!(!Path::new("/mark").exists());
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn without_its_machine_no_agent_starts() {
    let runtime = tempfile::tempdir().unwrap();
    let output = mitosis(&["agent", "nobody", "hello", LIMIT, "--claude=/bin/false"])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(text(&output.stderr).contains("no machine called nobody"));
}
