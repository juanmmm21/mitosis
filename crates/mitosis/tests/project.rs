//! Un repositorio que acaba en una plantilla, con máquinas de verdad. `scripts/kvm-test.sh` prepara lo que
//! necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{boot, boot_with, reaching, shell, supervisor};
use mitosis::{Prepared, Project, ProjectError, Recipe, Running};
use mt_protocol::{ExitStatus, Output};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(20);

fn git(repository: &Path, arguments: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
        .args(arguments)
        .status();
    assert!(status.unwrap().success(), "{arguments:?}");
}

/// Con todo lo que una copia descuidada pierde o se lleva de más. `format` es el de sus identificadores.
fn repository(format: &str) -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path();
    git(path, &["init", "-q", "--object-format", format]);
    let write = |name: &str, content: &str| fs::write(path.join(name), content).unwrap();
    let commit = |message| {
        git(path, &["add", "-A"]);
        let commit = [
            "commit",
            "-q",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            message,
        ];
        git(path, &commit);
    };
    write("password", "an old mistake\n");
    commit("first");
    fs::remove_file(path.join("password")).unwrap();
    write(".gitignore", ".env\n/target/\n");
    // `git archive` se dejaría las pruebas.
    write(".gitattributes", "/tests export-ignore\n");
    fs::create_dir(path.join("tests")).unwrap();
    write("tests/check", "#!/bin/sh\ngrep -q library target/built\n");
    fs::set_permissions(path.join("tests/check"), PermissionsExt::from_mode(0o755)).unwrap();
    symlink("tests/check", path.join("check")).unwrap();
    write("with ñ", "\n");
    write("lock", "none\n");
    commit("second");
    write(".env", "KEY=secret\n");
    write("lock", "not committed\n");
    folder
}

fn prepare(machine: Running, repository: &Path, script: &str) -> Result<Prepared, ProjectError> {
    let recipe = Recipe {
        script,
        limit: LIMIT,
    };
    Project::open(repository, "HEAD")?.prepare(machine, recipe, |_| Ok(()))
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn every_clone_starts_from_the_prepared_project() {
    let folder = repository("sha1");
    // Las dependencias vienen de fuera, y solo se puede salir mientras se prepara.
    let online = reaching(|mut stream| {
        stream.read_exact(&mut [0]).unwrap();
        stream.write_all(b"library\n").unwrap();
    });
    let fetch = "exec 3<>/dev/tcp/open.example/80 && echo >&3 && cat <&3";
    let script = format!("mkdir target; ({fetch}) > target/built; echo locked > lock; echo ready");
    let recipe = Recipe {
        script: &script,
        limit: LIMIT,
    };
    let mut said = Vec::new();
    let project = Project::open(folder.path(), "HEAD").unwrap();
    let prepared = project
        .prepare(boot_with(&online), recipe, |output| {
            let (Output::Stdout(data) | Output::Stderr(data)) = output;
            said.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
    assert_eq!(String::from_utf8(said).unwrap(), "ready\n");

    let [one, two] = [(); 2].map(|()| supervisor().clone_of(&prepared.template).unwrap());
    for clone in [&one, &two] {
        // Compilado y con sus pruebas, sin más historia que el punto de partida y sin nada pendiente.
        let seen = shell(
            clone,
            "cd /work && ./check && git status --porcelain && cat lock && ls -A && git rev-parse HEAD
             git log --format=%s; git cat-file --batch-all-objects --batch-check | grep -c commit",
        );
        let files = ".env\n";
        assert!(!seen.contains(files), "{seen}");
        let expected = format!(
            "locked\n.git\n.gitattributes\n.gitignore\ncheck\nlock\ntarget\ntests\nwith ñ\n{}\nprepared\nbase\n2\n",
            prepared.base
        );
        assert_eq!(seen, expected);
        let closed = shell(clone, &format!("bash -c '{fetch}' 2>&1 || echo closed"));
        assert!(closed.ends_with("closed\n"), "{closed}");
    }
    let diff = format!("cd /work && git diff {}", prepared.base);
    shell(&one, "echo mine > /work/lock");
    assert!(shell(&one, &diff).contains("+mine"));
    assert_eq!(shell(&two, &diff), "");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_clone_has_nothing_of_the_preparation_left_to_write() {
    let folder = repository("sha256");
    let script = "mkdir target && head -c 40M /dev/urandom > target/big";
    let prepared = prepare(boot(), folder.path(), script).unwrap();
    assert_eq!(prepared.base.len(), 64);
    let clone = supervisor().clone_of(&prepared.template).unwrap();
    // La séptima cifra son los sectores escritos, que siguen contando desde la plantilla.
    let written = "sync; awk '{print $7}' /sys/block/vda/stat";
    let sectors = |text: String| text.trim().parse::<u64>().unwrap();
    let first = sectors(shell(&clone, "awk '{print $7}' /sys/block/vda/stat"));
    assert!(first > 80_000, "{first}");
    let more = sectors(shell(&clone, written)) - first;
    assert!(more < 2_000, "{more}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_preparation_that_fails_leaves_no_template() {
    let folder = repository("sha1");
    let failed = prepare(boot(), folder.path(), "exit 3");
    match failed {
        Err(ProjectError::Prepare(ending)) => assert_eq!(ending.0, ExitStatus::Code(3)),
        other => panic!("{other:?}"),
    }

    let recipe = Recipe {
        script: "sleep 60",
        limit: Duration::from_secs(1),
    };
    let start = Instant::now();
    let project = Project::open(folder.path(), "HEAD").unwrap();
    let slow = project.prepare(boot(), recipe, |_| Ok(()));
    assert!(matches!(slow, Err(ProjectError::TimedOut(_))), "{slow:?}");
    assert!(start.elapsed() < Duration::from_secs(10));

    let crash = prepare(boot(), folder.path(), "kill -9 $PPID; sleep 60");
    match crash {
        Err(ProjectError::Machine(mitosis::Error::Stopped { console, .. })) => {
            assert!(console.contains("Kernel panic"), "{console}");
        }
        other => panic!("{other:?}"),
    }

    let machine = boot();
    shell(&machine, "mkdir /work && touch /work/file");
    match prepare(machine, folder.path(), "") {
        Err(ProjectError::Load(reason)) => assert!(reason.contains("not empty"), "{reason}"),
        other => panic!("{other:?}"),
    }

    // Un objeto que falta en el repositorio: la culpa es de git y no de la máquina.
    let objects = folder.path().join(".git/objects");
    let project = Project::open(folder.path(), "HEAD").unwrap();
    fs::rename(&objects, folder.path().join("away")).unwrap();
    fs::create_dir(&objects).unwrap();
    let recipe = Recipe {
        script: "",
        limit: LIMIT,
    };
    let broken = project.prepare(boot(), recipe, |_| Ok(()));
    assert!(matches!(broken, Err(ProjectError::Pack)), "{broken:?}");
}
