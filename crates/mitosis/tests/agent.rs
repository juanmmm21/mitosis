//! Un agente con las manos dentro de una máquina de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::model::Model;
use common::{LIMIT, Named, mitosis, text};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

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
        command.env("CLAUDE_CONFIG_DIR", self.path("config"));
        model.replace_the_real_one(command);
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
