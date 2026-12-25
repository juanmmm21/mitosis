//! El programa entero contra máquinas de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const LIMIT: &str = "--timeout=20";

fn mitosis(arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mitosis"));
    command.args(arguments).stdin(Stdio::null());
    command
}

fn run_script(script: &str) -> Output {
    let output = mitosis(&["run", LIMIT, "--", "sh", "-c", script]).output();
    output.unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

/// Máquina con nombre que se para al soltarla.
struct Named {
    process: Child,
    runtime: tempfile::TempDir,
}

impl Named {
    fn start(name: &str) -> Self {
        let runtime = tempfile::tempdir().unwrap();
        // Los nombres van aparte, pero el systemd que pone los topes es el de siempre.
        let real = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        for entry in ["systemd", "bus"] {
            symlink(real.join(entry), runtime.path().join(entry)).unwrap();
        }
        let process = mitosis(&["run", LIMIT, "--name", name])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .spawn()
            .unwrap();
        let machine = Self { process, runtime };
        let socket = machine.runtime.path().join(format!("mitosis/{name}.sock"));
        let start = Instant::now();
        while !socket.exists() {
            assert!(start.elapsed() < Duration::from_secs(10), "no socket");
            std::thread::sleep(Duration::from_millis(2));
        }
        machine
    }

    fn exec(&self, name: &str, program: &[&str]) -> Command {
        let mut command = mitosis(&["exec", name, "--"]);
        command
            .args(program)
            .env("XDG_RUNTIME_DIR", self.runtime.path());
        command
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn output_and_exit_code_come_out() {
    let output = run_script("uname -s; pwd; echo problem >&2; exit 5");
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(text(&output.stdout), "Linux\n/root\n");
    assert_eq!(text(&output.stderr), "problem\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_lot_of_data_goes_in_and_out_intact() {
    let data: Vec<u8> = (0..20_000_000u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut child = mitosis(&["run", LIMIT, "-i", "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let sent = data.clone();
    let writer = std::thread::spawn(move || stdin.write_all(&sent));
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(output.status.success());
    assert!(output.stdout == data, "got {} bytes", output.stdout.len());
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn the_system_inside_is_usable() {
    let output = run_script(
        "set -e; cd $(mktemp -d); git init -q .; git config user.email a@example.com
         git config user.name a; echo hi > file; git add file; git commit -qm first
         git log --format=%s; grep -c 'localhost' /etc/hosts; echo ok > /dev/shm/x; cat /dev/shm/x
         cat /sys/class/net/lo/flags",
    );
    assert_eq!(text(&output.stderr), "");
    assert_eq!(text(&output.stdout), "first\n2\nok\n0x9\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn what_a_machine_writes_is_gone_with_it() {
    let written = run_script("echo mine > /etc/mark && sync && cat /etc/mark");
    assert_eq!(text(&written.stdout), "mine\n");
    let after = run_script("test -e /etc/mark");
    assert_eq!(after.status.code(), Some(1));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn failures_say_what_happened() {
    let missing = mitosis(&["run", LIMIT, "--", "no-such-program"]).output();
    let missing = missing.unwrap();
    assert_eq!(missing.status.code(), Some(125));
    assert!(text(&missing.stderr).contains("cannot run no-such-program"));

    let slow = mitosis(&["run", "--timeout=1", "--", "sleep", "60"]).output();
    let slow = slow.unwrap();
    assert_eq!(slow.status.code(), Some(125));
    assert!(text(&slow.stderr).contains("did not finish in 1 s"));

    // El padre del programa es el agente: sin él, el invitado entra en pánico.
    let crash = run_script("kill -9 $PPID; sleep 60");
    assert_eq!(crash.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&crash.stderr);
    assert!(stderr.contains("Kernel panic"), "{stderr}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_named_machine_serves_several_programs_and_keeps_its_disk() {
    let machine = Named::start("shared");
    let first = machine
        .exec("shared", &["sh", "-c", "echo kept > /mark"])
        .status();
    assert!(first.unwrap().success());

    let running: Vec<Child> = (0..16)
        .map(|n| {
            let script = format!("sleep 0.2; cat /mark; echo {n}");
            let mut command = machine.exec("shared", &["sh", "-c", &script]);
            command.stdout(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for (n, child) in running.into_iter().enumerate() {
        let output = child.wait_with_output().unwrap();
        assert_eq!(text(&output.stdout), format!("kept\n{n}\n"));
    }
    let unknown = machine.exec("other", &["true"]).output().unwrap();
    assert!(text(&unknown.stderr).contains("no machine called other"));
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn two_machines_from_one_image_do_not_see_each_other() {
    let (one, two) = (Named::start("one"), Named::start("two"));
    for (machine, name) in [(&one, "one"), (&two, "two")] {
        let script = format!("test ! -e /mark && echo {name} > /mark && sync");
        let status = machine.exec(name, &["sh", "-c", &script]).status();
        assert!(status.unwrap().success());
    }
    for (machine, name) in [(&one, "one"), (&two, "two")] {
        let script = "echo 3 > /proc/sys/vm/drop_caches; cat /mark";
        let output = machine.exec(name, &["sh", "-c", script]).output().unwrap();
        assert_eq!(text(&output.stdout), format!("{name}\n"));
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn leaving_kills_the_program_inside() {
    let machine = Named::start("orphans");
    let mut client = machine.exec("orphans", &["sleep", "4321"]).spawn().unwrap();
    let count = || {
        let script = "ps -eo args | grep -c '^sleep 4321'";
        let output = machine.exec("orphans", &["sh", "-c", script]).output();
        text(&output.unwrap().stdout).trim().to_owned()
    };
    let wait_for = |expected: &str| {
        let start = Instant::now();
        while count() != expected {
            assert!(start.elapsed() < Duration::from_secs(5), "not {expected}");
        }
    };
    wait_for("1");
    client.kill().unwrap();
    client.wait().unwrap();
    wait_for("0");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn without_systemd_it_only_runs_if_told_to_go_without_limits() {
    let nowhere = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| {
        let arguments = [&["run", LIMIT], extra, &["--", "echo", "inside"]].concat();
        mitosis(&arguments)
            .env("XDG_RUNTIME_DIR", nowhere.path())
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()
            .unwrap()
    };
    let refused = run(&[]);
    assert_eq!(refused.status.code(), Some(125));
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("limiting memory and CPU"), "{stderr}");
    let accepted = run(&["--no-limits"]);
    assert_eq!(text(&accepted.stdout), "inside\n");
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_machine_can_use_all_the_memory_it_was_given() {
    let script = "mount -o remount,size=100% /dev/shm
        head -c 420M /dev/urandom > /dev/shm/x && wc -c < /dev/shm/x";
    let output = run_script(script);
    assert_eq!(
        text(&output.stdout),
        "440401920\n",
        "{}",
        text(&output.stderr)
    );
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn allowing_a_domain_keeps_the_rest_closed() {
    let script = "bash -c 'exec 3<>/dev/tcp/1.1.1.1/443' 2>&1; getent ahosts example.com; echo $?";
    // Reservado para no existir nunca: con Internet o sin él da igual.
    let arguments = ["run", LIMIT, "--allow", "mitosis.invalid:443", "--"];
    let output = mitosis(&[&arguments[..], &["sh", "-c", script]].concat()).output();
    let output = output.unwrap();
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Connection refused"), "{stdout}");
    assert!(stdout.ends_with("\n2\n"), "{stdout}");

    let wrong = mitosis(&["run", "--allow", "1.1.1.1:443", "--", "true"]).output();
    let wrong = wrong.unwrap();
    assert_eq!(wrong.status.code(), Some(2));
    assert!(text(&wrong.stderr).contains("not a full domain name"));
}
