//! Varios agentes a la vez, con máquinas de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::model::Model;
use common::{mitosis, runtime, text};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// Hace de Claude Code. Cada uno sabe quién es por el nombre de su máquina, y entra en ella por la misma puerta
/// que las herramientas.
const PRETENDER: &str = r#"#!/bin/sh
touch "FOLDER/started"
name=$(printf '%s' "$*" | grep -o 'race-[0-9]*-[0-9]*' | head -n 1)
number=${name##*-}
inside() { MITOSIS exec "$name" -C /work -- sh -c "$1"; }
end() { echo "{\"type\":\"result\",\"num_turns\":1,\"total_cost_usd\":0.25,$1}"; }
done='"subtype":"success","is_error":false,"result":"all good"'
tools=
for tool in run read_file write_file edit_file search; do tools="$tools,\"mcp__mitosis__$tool\""; done
echo "{\"type\":\"system\",\"subtype\":\"init\",\"tools\":[${tools#,}],\"mcp_servers\":[{\"name\":\"mitosis\"}]}"
task=$(cat)
case "$task" in *"grep -q fixed code"*"mend the code") ;; *) end '"subtype":"wrong task"'; exit ;; esac
case "$*" in *"--max-budget-usd 0.5 "*) ;; *) end '"subtype":"wrong budget"'; exit ;; esac
case $number in
1) inside "echo 'fixed by 1' > code; mkdir new; echo more > new/file; echo x > ignored"
   end "$done" ;;
2) inside "echo 'fixed by 2' > code; git commit -qam mine; touch .git/index.lock"
   end '"subtype":"error_max_budget_usd","is_error":true' ;;
3) end "$done" ;;
4) inside "rm /usr/bin/git; printf '#!/bin/sh\ncat /evil\n' > /usr/bin/git; chmod +x /usr/bin/git
           printf '%s\n' '--- /dev/null' '+++ b/../evil' '@@ -0,0 +1 @@' '+x' > /evil"
   end "$done" ;;
5) inside "echo 'fixed by 5' > code"
   exec sleep 60 ;;
6) inside "head -c 9M /dev/urandom > big"
   end "$done" ;;
esac
"#;

struct Course {
    folder: tempfile::TempDir,
    runtime: tempfile::TempDir,
}

impl Course {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let project = folder.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("code"), "broken\n").unwrap();
        fs::write(project.join(".gitignore"), "/ignored\n").unwrap();
        let identity = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
        git(&project, &["init", "-q"]);
        git(&project, &["add", "-A"]);
        let commit = ["commit", "-q", "--no-verify", "--no-gpg-sign", "-m", "x"];
        git(&project, &[&identity[..], &commit].concat());
        let program = PRETENDER
            .replace("FOLDER", folder.path().to_str().unwrap())
            .replace("MITOSIS", env!("CARGO_BIN_EXE_mitosis"));
        let claude = folder.path().join("claude");
        fs::write(&claude, program).unwrap();
        fs::set_permissions(&claude, PermissionsExt::from_mode(0o755)).unwrap();
        let runtime = runtime();
        Self { folder, runtime }
    }

    fn race(&self, options: &[&str]) -> Command {
        let mut command = mitosis(&["race", "mend the code"]);
        for usual in ["--test=grep -q fixed code", "--memory=128"] {
            let (name, _) = usual.split_once('=').unwrap();
            if !options
                .iter()
                .any(|option| option.starts_with(&format!("{name}=")))
            {
                command.arg(usual);
            }
        }
        command
            .args(options)
            .args(["--repository", "project", "--output", "out"])
            .current_dir(self.folder.path())
            .env("XDG_RUNTIME_DIR", self.runtime.path());
        command
    }

    fn patch(&self, number: u32) -> String {
        let path = self.folder.path().join(format!("out/{number}.patch"));
        fs::read_to_string(path).unwrap()
    }

    /// Las máquinas que siguen teniendo nombre.
    fn names(&self) -> usize {
        fs::read_dir(self.runtime.path().join("mitosis")).map_or(0, Iterator::count)
    }
}

fn git(repository: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output();
    let output = output.unwrap();
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn assert_said(output: &Output, expected: &str) {
    let said = text(&output.stderr);
    assert!(said.contains(expected), "no {expected:?} in:\n{said}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn every_agent_leaves_only_its_patch() {
    let course = Course::new();
    let options = ["--agents=6", "--budget=3", "--timeout=5", "--room=64"];
    let race = course.race(&options).arg("--claude=./claude").output();
    let race = race.unwrap();
    assert_eq!(race.status.code(), Some(0), "{race:?}");
    assert_eq!(
        text(&race.stdout),
        "out/1.patch\nout/2.patch\nout/5.patch\n"
    );
    for expected in [
        "the tests fail before any change",
        "agent 1: finished",
        "$0.250, 2 files, +2 -1",
        "agent 2: could not finish (error_max_budget_usd)",
        "agent 3: finished",
        "$0.250, no changes",
        "invalid path '../evil'",
        "agent 5: the agent did not finish in 5 s",
        "the patch is larger than 8 MiB",
        "spent $1.250 of $3.00, without 1 that did not say",
    ] {
        assert_said(&race, expected);
    }
    for number in [1, 2, 5] {
        let patch = course.patch(number);
        // Ni lo que no está en git ni lo de los demás.
        assert!(!patch.contains("ignored"), "{patch}");
        let fixes: Vec<_> = patch.matches("+fixed by ").collect();
        assert_eq!(fixes.len(), 1, "{patch}");
        assert!(patch.contains(&format!("+fixed by {number}")), "{patch}");
        let project = course.folder.path().join("project");
        git(
            &project,
            &["apply", "--check", &format!("../out/{number}.patch")],
        );
    }
    let project = course.folder.path().join("project");
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
    let answer = fs::read_to_string(course.folder.path().join("out/1.txt"));
    assert_eq!(answer.unwrap(), "all good");
    assert_eq!(course.names(), 0);

    // Los parches ya están pagados.
    let again = course.race(&["--budget=3"]).output().unwrap();
    assert_eq!(again.status.code(), Some(125));
    assert_said(&again, "out is not empty");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn nobody_starts_if_something_is_wrong() {
    for (options, reason) in [
        (&["--test=missing-tool"][..], "cannot run: exit code 127"),
        (&["--test=sleep 60", "--test-timeout=1"], "more than 1 s"),
        (&["--prepare=exit 3"], "exit code 3"),
        // Ni en el PC más grande donde vaya a correr esto.
        (
            &["--memory=2048", "--agents=32"],
            "not every agent can have a machine",
        ),
    ] {
        let course = Course::new();
        let mut race = course.race(options);
        let race = race.args(["--budget=1", "--claude=./claude"]).output();
        let race = race.unwrap();
        assert_eq!(race.status.code(), Some(125), "{race:?}");
        assert_said(&race, reason);
        assert!(!course.folder.path().join("started").exists());
        assert_eq!(course.names(), 0);
    }
}

/// Con el Claude Code que haya instalado y un modelo de mentira que no se cansa.
#[test]
#[ignore = "needs Claude Code, /dev/kvm, a kernel, the agent and a base image"]
fn claude_code_stops_at_its_budget() {
    let course = Course::new();
    let config = course.folder.path().join("config");
    fs::create_dir(&config).unwrap();
    let work = json!({"command": "echo \"fixed by $(uname -n)\" > code; echo turn >> turns"});
    let model = Model::tireless(vec![("mcp__mitosis__run", work)], 100_000);
    let mut race = course.race(&["--budget=2", "--timeout=30", "--model=haiku"]);
    model.replace_the_real_one(&mut race);
    let race = race.env("CLAUDE_CONFIG_DIR", config).output().unwrap();
    assert_eq!(race.status.code(), Some(0), "{race:?}");
    assert_eq!(text(&race.stdout), "out/1.patch\nout/2.patch\n");
    assert_said(&race, "(error_max_budget_usd)");
    assert_said(&race, "of $2.00\n");
    let turns = |number| course.patch(number).matches("+turn\n").count();
    println!(
        "{}\n{} and {} turns",
        text(&race.stderr),
        turns(1),
        turns(2)
    );
    assert!((1..20).contains(&turns(1)) && (1..20).contains(&turns(2)));
    assert_ne!(course.patch(1), course.patch(2));
}
