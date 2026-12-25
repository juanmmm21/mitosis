//! La prueba reina: una familia de clones, de varias generaciones, que escribe a la vez en los mismos
//! sitios. Se mira desde dentro de cada máquina y también desde fuera, byte a byte, en lo que queda
//! congelado. `scripts/kvm-test.sh` prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{boot_with_cpus, shell, supervisor};
use mitosis::Running;
use mt_vm::Template;
use rustix::fs::{SeekFrom, seek};
use rustix::io::Errno;
use std::collections::BTreeSet;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::FileExt;
use std::thread;

/// Con su número y el salto de línea mide 16 bytes: así ninguna marca queda a caballo entre dos páginas,
/// donde la mitad de una y la mitad de otra parecerían una tercera.
const MARK: &[u8] = b"~mitosis-";
const MARK_DIGITS: usize = 6;

/// Cada máquina rellena con su marca un fichero propio y otro que se disputan todas, en `/dev/shm`, que
/// solo es memoria, y en el disco. El disputado se escribe encima, sin vaciarlo antes: así todas van a
/// las mismas páginas y a los mismos bloques.
const TOOLS: &str = r#"
    fill() { yes "$1" | head -c "$2" 1<> "$3"; }
    holds() { yes "$1" | head -c "$2" | cmp - "$3"; }
    own=2097152 disputed=8388608 places="/dev/shm /srv"
"#;

/// El número de una máquina dice de quién viene: la 21 es hija de la 2, y la 2, de la original, la 0.
fn lineage(machine: u32) -> BTreeSet<u32> {
    let ancestors =
        std::iter::successors(Some(machine), |number| (*number > 0).then_some(number / 10));
    ancestors.collect()
}

fn mark(machine: u32) -> String {
    let prefix = std::str::from_utf8(MARK).unwrap();
    format!("{prefix}{machine:0width$}", width = MARK_DIGITS)
}

fn run(machine: &Running, script: &str) -> String {
    shell(machine, &format!("set -e\n{TOOLS}\n{script}"))
}

/// Deja a la máquina reescribiendo y releyendo lo suyo hasta que se le diga. Vuelve cuando ya ha dado
/// una vuelta entera.
fn start_writing(machine: &Running, number: u32) {
    let mark = mark(number);
    run(
        machine,
        &format!(
            r#"
            for place in $places; do
                mkdir -p $place/own
                fill '{mark}' $own $place/own/{number}
            done
            rm -f /dev/shm/stop /dev/shm/stopped /dev/shm/rounds
            cat > /dev/shm/write <<'END'
            {TOOLS}
            while ! test -e /dev/shm/stop; do
                for place in $places; do fill '{mark}' $disputed $place/disputed; done
                # Sin caché que tape el disco.
                sync
                echo 3 > /proc/sys/vm/drop_caches
                for place in $places; do
                    holds '{mark}' $disputed $place/disputed >> /srv/broken 2>&1
                done
                echo >> /dev/shm/rounds
            done
            touch /dev/shm/stopped
END
            setsid sh /dev/shm/write > /dev/null 2>&1 < /dev/null &
            until test -s /dev/shm/rounds; do sleep 0.01; done"#
        ),
    );
}

/// Espera a que dé otra vuelta entera, empezada después de llamar.
fn keeps_writing(machine: &Running) {
    run(
        machine,
        "count() { wc -l < /dev/shm/rounds; }
        target=$(($(count) + 2))
        until test $(count) -ge $target; do sleep 0.01; done",
    );
}

/// Para lo que `number` dejó escribiendo, aquí o en la plantilla de la que sale esta máquina, y
/// comprueba que lo que hay es lo suyo y lo de sus antepasados, y nada de nadie más.
fn check(machine: &Running, number: u32) {
    let mine = mark(number);
    let mut script = format!(
        "touch /dev/shm/stop
        until test -e /dev/shm/stopped; do sleep 0.01; done
        sync
        echo 3 > /proc/sys/vm/drop_caches
        cat /srv/broken
        for place in $places; do holds '{mine}' $disputed $place/disputed; done\n"
    );
    for ancestor in lineage(number) {
        let mark = mark(ancestor);
        script +=
            &format!("for place in $places; do holds '{mark}' $own $place/own/{ancestor}; done\n");
    }
    script += "for place in $places; do ls $place/own; done";
    let found = run(machine, &script);
    let mut expected: Vec<String> = lineage(number).iter().map(u32::to_string).collect();
    expected.sort();
    let expected = expected.join("\n") + "\n";
    assert_eq!(found, expected.repeat(2), "machine {number}");
}

/// Todo lo que guarda una plantilla: su memoria entera, la imagen base y las capas de disco.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    digest: u64,
    /// De qué máquinas hay marcas, estén donde estén: también en memoria ya liberada.
    marks: BTreeSet<u32>,
}

impl Contents {
    fn of(template: &Template) -> Self {
        const CHUNK: usize = 1 << 20;
        // Para no perder una marca que caiga entre dos trozos.
        const OVERLAP: usize = MARK.len() + MARK_DIGITS - 1;
        let zeros = vec![0; CHUNK + OVERLAP];
        let mut buffer = zeros.clone();
        let mut digest = DefaultHasher::new();
        let mut marks = BTreeSet::new();
        for (index, file) in template.export().1.into_iter().enumerate() {
            let file = File::from(file.try_clone_to_owned().unwrap());
            let size = file.metadata().unwrap().len();
            let mut next = 0;
            // Saltando los huecos: los discos son enormes y casi todo es hueco.
            while let Some(data) = next_data(&file, next) {
                let offset = data - data % CHUNK as u64;
                next = offset + CHUNK as u64;
                let len = buffer.len().min((size - offset) as usize);
                let chunk = &mut buffer[..len];
                file.read_exact_at(chunk, offset).unwrap();
                // Cada byte cuenta una vez, y las páginas a cero no cuentan: el kernel las va reservando
                // en la plantilla donde antes había hueco, sin que cambie lo que se lee (ADR 0002).
                let own = &chunk[..len.min(CHUNK)];
                if *own != zeros[..own.len()] {
                    (index, offset, own).hash(&mut digest);
                    marks.extend(marks_in(chunk));
                }
            }
        }
        Self {
            digest: digest.finish(),
            marks,
        }
    }
}

/// Dónde está lo siguiente que ocupa sitio en el fichero, si queda algo.
fn next_data(file: &File, from: u64) -> Option<u64> {
    match seek(file, SeekFrom::Data(from)) {
        Ok(position) => Some(position),
        Err(Errno::NXIO) => None,
        Err(error) => panic!("{error}"),
    }
}

fn marks_in(bytes: &[u8]) -> impl Iterator<Item = u32> {
    bytes.split(|byte| *byte == MARK[0]).filter_map(|piece| {
        let digits = piece.strip_prefix(&MARK[1..])?.get(..MARK_DIGITS)?;
        std::str::from_utf8(digits).ok()?.parse().ok()
    })
}

/// Una máquina congelada y lo que tenía justo entonces.
struct Frozen {
    number: u32,
    template: Template,
    contents: Contents,
}

impl Frozen {
    fn new(machine: Running, number: u32) -> Self {
        let template = machine.freeze().unwrap();
        let contents = Contents::of(&template);
        assert_eq!(contents.marks, lineage(number), "machine {number}");
        Self {
            number,
            template,
            contents,
        }
    }

    fn new_clone(&self) -> Running {
        let clone = supervisor().clone_of(&self.template).unwrap();
        check(&clone, self.number);
        clone
    }

    /// Clones que nacen y se ponen a escribir a la vez.
    fn children<const N: usize>(&self, numbers: [u32; N]) -> [Running; N] {
        thread::scope(|scope| {
            let child = |number| {
                scope.spawn(move || {
                    let clone = self.new_clone();
                    start_writing(&clone, number);
                    clone
                })
            };
            numbers.map(child).map(|child| child.join().unwrap())
        })
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_family_of_clones_only_shares_its_ancestors() {
    let original = boot_with_cpus(supervisor(), 4);
    start_writing(&original, 0);
    // Todas se congelan a media escritura, y son sus clones quienes la acaban.
    let origin = Frozen::new(original, 0);

    let [first, second, third] = origin.children([1, 2, 3]);
    let second = Frozen::new(second, 2);
    let [older, younger] = second.children([21, 22]);
    let older = Frozen::new(older, 21);
    let [last] = older.children([211]);
    let last = Frozen::new(last, 211);

    // Las que no se han congelado han seguido a lo suyo todo este rato.
    let alive = [(first, 1), (third, 3), (younger, 22)];
    for (machine, _) in &alive {
        keeps_writing(machine);
    }
    let alive = alive.map(|(machine, number)| {
        check(&machine, number);
        Frozen::new(machine, number)
    });

    // Ninguna plantilla ha cambiado ni un byte, y de todas siguen saliendo clones como el primer día.
    for frozen in [origin, second, older, last].iter().chain(&alive) {
        frozen.new_clone();
        let now = Contents::of(&frozen.template);
        assert_eq!(now, frozen.contents, "machine {}", frozen.number);
    }
}
