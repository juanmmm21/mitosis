//! Los topes de una familia con máquinas de verdad. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{boot_with, limited, shell};
use mitosis::{Error, Limits, Place, Running, Supervisor};
use mt_protocol::{Client, Command};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

fn family(memory: u64, room: u64, cpus: u32) -> Supervisor {
    limited(Limits {
        memory: memory * MIB,
        room: room * MIB,
        cpus,
    })
}

/// Escribe tanta memoria dentro. El `/dev/shm` de fábrica solo deja la mitad de la RAM.
fn fill(mib: u32) -> String {
    format!("mount -o remount,size=100% /dev/shm && head -c {mib}M /dev/urandom > /dev/shm/filled")
}

fn number(supervisor: &Supervisor, file: &str, name: &str) -> u64 {
    let text = fs::read_to_string(supervisor.group().unwrap().join(file)).unwrap();
    let mut lines = text.lines();
    let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
    value.unwrap().parse().unwrap()
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_clone_that_does_not_fit_is_refused_and_the_rest_go_on() {
    let family = family(400, 64, 4);
    let original = boot_with(&family);
    shell(&original, "true");
    let template = original.freeze().unwrap();
    let mut clones: Vec<Running> = Vec::new();
    let missing = loop {
        assert!(clones.len() < 7, "more clones than the family can hold");
        match family.clone_of(&template) {
            Ok(clone) => clones.push(clone),
            Err(Error::NoRoom { missing, place }) => {
                assert_eq!(place, Place::Family);
                break missing;
            }
            Err(other) => panic!("{other}"),
        }
    };
    assert!(clones.len() >= 2, "only {} fit", clones.len());
    assert!((1..=64 * MIB).contains(&missing), "{missing}");

    // Lo prometido se cumple: todas gastan lo suyo a la vez y no muere ninguna.
    let writers: Vec<_> = clones
        .drain(..)
        .map(|clone| thread::spawn(move || (shell(&clone, &fill(56)), clone)))
        .collect();
    let mut clones: Vec<Running> = writers.into_iter().map(|w| w.join().unwrap().1).collect();
    assert_eq!(number(&family, "memory.events", "oom_kill"), 0);
    let full = family.clone_of(&template);
    assert!(matches!(full, Err(Error::NoRoom { .. })), "{full:?}");

    // El sitio de la que se va queda libre.
    drop(clones.pop());
    let another = family.clone_of(&template).unwrap();
    assert_eq!(shell(&another, "echo alive"), "alive\n");
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_machine_that_uses_up_the_memory_dies_alone_and_says_why() {
    let family = family(300, 32, 4);
    let original = boot_with(&family);
    shell(&original, "true");
    let template = original.freeze().unwrap();
    let (greedy, modest) = (
        family.clone_of(&template).unwrap(),
        family.clone_of(&template).unwrap(),
    );
    let command = Command {
        arguments: ["sh", "-c", &fill(95)].map(Into::into).to_vec(),
        ..Command::default()
    };
    let stream = greedy.connect().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    assert!(Client::new(stream).run(command, None, |_| Ok(())).is_err());
    let end = greedy.wait_for_end(Some(Duration::from_secs(10)));
    assert!(matches!(end, Error::OutOfMemory(_)), "{end}");
    // Y nunca otra: el kernel solo mira dentro del grupo de quien se pasa.
    assert_eq!(shell(&modest, "echo alive"), "alive\n");
    drop(greedy);

    // Que a otra la maten a mano, después, no es quedarse sin memoria.
    let killed = family.clone_of(&template).unwrap();
    let kill = std::process::Command::new("kill")
        .args(["-9", &killed.process_id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let end = killed.wait_for_end(Some(Duration::from_secs(10)));
    assert!(matches!(end, Error::Vanished | Error::Control(_)), "{end}");
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn writing_a_lot_to_disk_with_the_memory_full_kills_nobody() {
    let limits = Limits {
        memory: 640 * MIB,
        room: 128 * MIB,
        cpus: 4,
    };
    // En `/tmp`, que puede estar en memoria, la capa contaría como memoria de la máquina.
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mitosis"));
    let family = Supervisor::with_program(program, "/var/tmp".into(), Some(limits)).unwrap();
    // Linux llena de caché toda su RAM, y lo que aún no ha llegado al disco de fuera se le cobra a la máquina.
    let write = "for i in 1 2 3; do head -c 256M /dev/zero > /big; sync; done";
    let original = boot_with(&family);
    shell(&original, write);
    let clone = family.clone_of(&original.freeze().unwrap()).unwrap();
    shell(&clone, write);
    assert_eq!(number(&family, "memory.events", "oom_kill"), 0);
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_clone_is_not_frozen_if_its_copy_would_not_fit() {
    let family = family(290, 48, 4);
    let original = boot_with(&family);
    shell(&original, "true");
    let template = original.freeze().unwrap();
    let modest = family.clone_of(&template).unwrap();
    let large = family.clone_of(&template).unwrap();
    // Cabe lo que escribe, pero no otra copia de todo.
    shell(&large, &fill(40));
    let refused = large.freeze().map(|_| ());
    assert!(matches!(refused, Err(Error::NoRoom { .. })), "{refused:?}");
    assert_eq!(shell(&modest, "echo alive"), "alive\n");
    let copy = modest.freeze().unwrap();
    let clone = family.clone_of(&copy).unwrap();
    assert_eq!(shell(&clone, "echo alive"), "alive\n");
    assert_eq!(number(&family, "memory.events", "oom_kill"), 0);
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn a_family_cannot_use_more_cpu_than_it_was_given() {
    let family = family(1024, 16, 1);
    let original = boot_with(&family);
    shell(&original, "true");
    let template = original.freeze().unwrap();
    let clones: Vec<Running> = (0..4)
        .map(|_| family.clone_of(&template).unwrap())
        .collect();
    for clone in &clones {
        shell(
            clone,
            "setsid sh -c 'while :; do :; done' > /dev/null 2>&1 &",
        );
    }
    let used = || number(&family, "cpu.stat", "usage_usec");
    let (start, before) = (Instant::now(), used());
    thread::sleep(Duration::from_secs(2));
    let share = (used() - before) as f64 / start.elapsed().as_micros() as f64;
    // El tope se reparte en periodos de 100 ms, así que no es exacto. Por abajo no se comprueba casi nada:
    // el equipo puede estar ocupado.
    assert!((0.3..1.2).contains(&share), "{share} CPUs");
}

#[test]
#[ignore = "needs /dev/kvm, systemd, a kernel, the agent and a base image"]
fn every_machine_is_in_the_group_and_the_group_goes_with_them() {
    let family = family(1024, 16, 2);
    let group = family.group().unwrap().to_owned();
    // La carpeta donde está una máquina, que tiene que ser solo suya.
    let place = |machine: &Running| {
        let path = format!("/proc/{}/cgroup", machine.process_id());
        let own = fs::read_to_string(path).unwrap();
        let own = Path::new("/sys/fs/cgroup").join(own.trim().strip_prefix("0::/").unwrap());
        assert_eq!(own.parent(), Some(&*group), "outside its family");
        let members = fs::read_to_string(own.join("cgroup.procs")).unwrap();
        assert_eq!(members.trim(), machine.process_id().to_string());
        own
    };
    let original = boot_with(&family);
    let old = place(&original);
    let template = original.freeze().unwrap();
    assert!(!old.exists(), "its group was left behind");
    let clone = family.clone_of(&template).unwrap();
    place(&clone);
    // Mientras quede una máquina, sigue habiendo topes.
    drop(family);
    shell(&clone, "true");
    place(&clone);
    drop(clone);
    let start = Instant::now();
    while group.exists() {
        assert!(start.elapsed() < Duration::from_secs(5), "still there");
        thread::sleep(Duration::from_millis(5));
    }
}
