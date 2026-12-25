//! Qué cuenta el supervisor cuando la jaula mata a una máquina. Va solo en su fichero: escribe un programa
//! y lo ejecuta, y otra prueba que creara un proceso a la vez lo tendría abierto.

#![allow(clippy::unwrap_used)]

use mitosis::{Boot, Error, Supervisor};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

#[test]
fn a_process_killed_by_its_cage_is_told_apart() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("anything");
    fs::write(&file, "x").unwrap();
    let start = |script: &str| {
        let program = folder.path().join("machine.sh");
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
        let supervisor = Supervisor::with_program(program, folder.path().to_owned(), None).unwrap();
        let boot = Boot {
            kernel: &file,
            init: &file,
            disk: &file,
            memory: 128 << 20,
            cpus: 1,
            command_line: "",
            verbose: false,
        };
        supervisor.boot(boot).unwrap_err()
    };
    // Con lo pedido sin leer y leyéndolo antes: el socket se corta de dos maneras distintas.
    for read in ["", "head -c 9 >/dev/null; "] {
        let killed = start(&format!("{read}kill -SYS $$"));
        assert!(matches!(killed, Error::Forbidden), "{killed}");
        let gone = start(&format!("{read}exit 0"));
        assert!(
            matches!(gone, Error::Vanished | Error::Control(_)),
            "{gone}"
        );
    }
}
