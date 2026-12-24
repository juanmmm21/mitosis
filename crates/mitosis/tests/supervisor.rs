//! El supervisor con máquinas de verdad, cada una en su proceso. `scripts/kvm-test.sh` prepara lo que
//! necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use mitosis::{Boot, Error, Running, Supervisor};
use mt_protocol::{Client, Command, ExitStatus, Output};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

const ORPHAN: &str = "MITOSIS_TEST_ORPHAN";

fn supervisor() -> Supervisor {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mitosis"));
    Supervisor::with_program(program, std::env::temp_dir())
}

fn path(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).expect("run scripts/kvm-test.sh"))
}

fn boot() -> Running {
    let running = supervisor().boot(Boot {
        kernel: &path("MITOSIS_KERNEL"),
        init: &path("MITOSIS_INIT"),
        disk: &path("MITOSIS_DISK"),
        memory: 128 << 20,
        command_line: "console=ttyS0 reboot=k panic=-1 quiet",
    });
    running.unwrap()
}

/// Ejecuta una orden de shell que tiene que ir bien. Con tope de tiempo, por si nadie contesta.
fn shell(machine: &Running, script: &str) -> String {
    let command = Command {
        arguments: ["sh", "-c", script].map(Into::into).to_vec(),
        ..Command::default()
    };
    let stream = machine.connect().unwrap();
    let limit = Some(Duration::from_secs(20));
    stream.set_read_timeout(limit).unwrap();
    let mut text = Vec::new();
    let status = Client::new(stream).run(command, None, |output| {
        let (Output::Stdout(data) | Output::Stderr(data)) = output;
        text.extend_from_slice(data);
        Ok(())
    });
    let text = String::from_utf8(text).unwrap();
    assert_eq!(status.unwrap(), ExitStatus::Code(0), "{text}");
    text
}

fn is_running(process: u32) -> bool {
    Path::new(&format!("/proc/{process}")).exists()
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn clones_in_their_own_processes_share_the_past_but_not_the_present() {
    // En /dev/shm, que solo es memoria, y en el disco.
    const READ: &str = "cat /dev/shm/note /srv/note";
    let original = boot();
    let first = original.process_id();
    shell(&original, "echo past | tee /dev/shm/note > /srv/note; sync");
    let template = original.freeze().unwrap();
    assert!(!is_running(first), "the original outlived its template");

    let clones: Vec<Running> = (0..4)
        .map(|_| supervisor().clone_of(&template).unwrap())
        .collect();
    let processes: BTreeSet<u32> = clones.iter().map(Running::process_id).collect();
    assert_eq!(processes.len(), 4);
    // Ninguno vuelve a leer hasta que todos han escrito.
    let written = Barrier::new(4);
    thread::scope(|scope| {
        for (number, clone) in clones.iter().enumerate() {
            let written = &written;
            scope.spawn(move || {
                let before = shell(clone, READ);
                let write = format!("echo {number} | tee /dev/shm/note > /srv/note; sync");
                shell(clone, &write);
                written.wait();
                // Sin caché que tape el disco.
                let read = format!("echo 3 > /proc/sys/vm/drop_caches; {READ}");
                let after = shell(clone, &read);
                assert_eq!(before, "past\npast\n");
                assert_eq!(after, format!("{number}\n{number}\n"));
            });
        }
    });

    // Un clon también sirve de plantilla, y la primera sigue como estaba.
    let third = clones.into_iter().nth(2).unwrap().freeze().unwrap();
    for process in processes {
        assert!(!is_running(process), "a clone was left behind");
    }
    for (template, expected) in [(&third, "2\n2\n"), (&template, "past\npast\n")] {
        let clone = supervisor().clone_of(template).unwrap();
        assert_eq!(shell(&clone, READ), expected);
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_clone_that_dies_does_not_take_the_others_with_it() {
    let original = boot();
    shell(&original, "true");
    let template = original.freeze().unwrap();
    let clone = || supervisor().clone_of(&template).unwrap();
    let (killed, crashed, healthy) = (clone(), clone(), clone());

    let kill = std::process::Command::new("kill")
        .args(["-9", &killed.process_id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    // Un pánico del invitado: el supervisor cuenta qué pasó.
    let command = Command {
        arguments: ["sh", "-c", "kill -9 $PPID; sleep 60"]
            .map(Into::into)
            .to_vec(),
        ..Command::default()
    };
    let stream = crashed.connect().unwrap();
    assert!(Client::new(stream).run(command, None, |_| Ok(())).is_err());
    match crashed.wait_for_end(Duration::from_secs(10)) {
        Error::Stopped { console, .. } => assert!(console.contains("Kernel panic"), "{console}"),
        other => panic!("{other}"),
    }
    let end = killed.freeze().map(|_| ()).unwrap_err();
    assert!(matches!(end, Error::Vanished | Error::Control(_)), "{end}");

    assert_eq!(shell(&healthy, "echo alive"), "alive\n");
    assert_eq!(shell(&clone(), "echo alive"), "alive\n");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_machine_that_cannot_start_says_why() {
    let refused = supervisor().boot(Boot {
        // No es un kernel.
        kernel: &path("MITOSIS_DISK"),
        init: &path("MITOSIS_INIT"),
        disk: &path("MITOSIS_DISK"),
        memory: 128 << 20,
        command_line: "",
    });
    match refused {
        Err(Error::Refused(reason)) => assert!(reason.contains("vmlinux"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// No comprueba nada por sí sola: es el supervisor que muere en la prueba de abajo.
#[test]
#[ignore = "helper of machines_die_with_their_supervisor"]
fn supervisor_that_dies() {
    if std::env::var_os(ORPHAN).is_none() {
        return;
    }
    let machine = boot();
    shell(&machine, "true");
    println!("\nmachine {}", machine.process_id());
    // Sin pasar por ningún `Drop`.
    std::process::abort();
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn machines_die_with_their_supervisor() {
    let mut supervisor = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "--nocapture",
            "supervisor_that_dies",
        ])
        .env(ORPHAN, "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(supervisor.stdout.take().unwrap());
    let machine = output
        .lines()
        .find_map(|line| Some(line.unwrap().strip_prefix("machine ")?.parse().unwrap()));
    let machine: u32 = machine.expect("the supervisor never started its machine");
    assert!(!supervisor.wait().unwrap().success());
    let start = Instant::now();
    while is_running(machine) {
        assert!(start.elapsed() < Duration::from_secs(5), "still running");
        thread::sleep(Duration::from_millis(5));
    }
}
