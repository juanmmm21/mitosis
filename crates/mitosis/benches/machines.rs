//! Lo que cuestan una máquina y sus clones, en tiempo y en memoria. Se lanza con `scripts/bench.sh`, que
//! prepara lo que necesita.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
mod common;

use clap::Parser;
use common::{boot_with, boot_with_cpus, reaching, shell, supervisor};
use mitosis::Running;
use mt_vm::Template;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::thread;
use std::time::{Duration, Instant};

const MIB: f64 = (1 << 20) as f64;
/// Lo que se deja a los clones para que acaben lo que tuvieran a medias antes de medir su memoria.
const SETTLE: Duration = Duration::from_secs(2);
/// Lo que escribe cada clon para ver cuánto cuesta uno que trabaja. De paso delata a un medidor que no
/// cuente bien, porque se sabe lo que tiene que salir.
const WRITTEN_MIB: u32 = 16;

// Los objetivos del proyecto. Son eso, objetivos: lo que se cuenta es lo medido.
const BOOT_TARGET: Duration = Duration::from_millis(150);
const CLONE_TARGET: Duration = Duration::from_millis(20);
const IDLE_TARGET_MIB: f64 = 15.0;

#[derive(Debug, Parser)]
struct Options {
    /// Machines booted from scratch
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
    boots: u32,
    /// Clones created one after another
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    clones: u32,
    /// Idle clones kept alive at once to measure their memory
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(2..))]
    together: u32,
    /// Processors of every machine
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    /// Always passed by `cargo bench`
    #[arg(long, hide = true)]
    bench: bool,
}

struct Samples {
    name: &'static str,
    times: Vec<Duration>,
    target: Option<Duration>,
}

impl Samples {
    fn new(name: &'static str, target: Option<Duration>) -> Self {
        Self {
            name,
            times: Vec::new(),
            target,
        }
    }

    fn time<T>(&mut self, action: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = action();
        self.times.push(start.elapsed());
        result
    }

    /// La primera vez paga cachés frías que las demás no ven.
    fn forget_warm_up(&mut self) {
        self.times.clear();
    }

    fn print(mut self) {
        self.times.sort_unstable();
        let last = self.times.len() - 1;
        let ms = |time: Duration| time.as_secs_f64() * 1e3;
        // Por rango más cercano: siempre es una medida que ocurrió de verdad.
        let at = |percent: usize| ms(self.times[(self.times.len() * percent).div_ceil(100) - 1]);
        let target = self.target.map_or_else(String::new, |target| {
            let verdict = if at(50) < ms(target) { "met" } else { "MISSED" };
            format!("  target {:.0}: {verdict}", ms(target))
        });
        println!(
            "{:<34}{:>5}{:>9.2}{:>9.2}{:>9.2}{target}",
            self.name,
            last + 1,
            at(50),
            at(95),
            ms(self.times[last]),
        );
    }
}

/// Memoria que el kernel cobra al cgroup de las máquinas, en bytes. La caché de disco
/// no entra: se puede tirar.
#[derive(Clone, Copy)]
struct Usage {
    /// Páginas propias de cada proceso: aquí cae lo que un clon ensucia.
    private: f64,
    /// Los `memfd`: aquí caen las plantillas.
    shared: f64,
    /// Tablas de páginas y estructuras de KVM, que no salen en la memoria de ningún proceso.
    kernel: f64,
}

impl Usage {
    fn now() -> Self {
        let group = supervisor().group().unwrap();
        let stat = fs::read_to_string(group.join("memory.stat")).unwrap();
        let field = |name: &str| {
            let value = stat
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
            value.unwrap().parse().unwrap()
        };
        Self {
            private: field("anon"),
            shared: field("shmem"),
            kernel: field("kernel"),
        }
    }

    /// Lo que ha crecido desde `before`, repartido entre `count`.
    fn print_since(self, name: &str, before: Self, count: u32) -> f64 {
        let each = |now: f64, before: f64| (now - before) / f64::from(count) / MIB;
        let private = each(self.private, before.private);
        let shared = each(self.shared, before.shared);
        let kernel = each(self.kernel, before.kernel);
        let total = private + shared + kernel;
        print!("{name:<34}{private:>9.2}{shared:>10.2}{kernel:>9.2}{total:>9.2}");
        total
    }
}

/// Lo que ocupa de verdad la memoria de una plantilla, sin sus huecos.
fn size_of_memory(template: &Template) -> f64 {
    let (_, files) = template.export();
    let memory = fs::File::from(files[0].try_clone_to_owned().unwrap());
    memory.metadata().unwrap().blocks() as f64 * 512.0 / MIB
}

fn answer(machine: &Running) {
    shell(machine, "true");
}

fn measure_boot(times: u32, cpus: u8) {
    let mut first_answer = Samples::new("boot to first answer", Some(BOOT_TARGET));
    let mut freeze = Samples::new("freeze a booted machine", None);
    for round in 0..=times {
        let machine = first_answer.time(|| {
            let machine = boot_with_cpus(supervisor(), cpus);
            answer(&machine);
            machine
        });
        freeze.time(|| machine.freeze().unwrap());
        if round == 0 {
            first_answer.forget_warm_up();
            freeze.forget_warm_up();
        }
    }
    first_answer.print();
    freeze.print();
}

fn measure_clones(template: &Template, times: u32) {
    let mut ready = Samples::new("clone, ready to work", Some(CLONE_TARGET));
    let mut first_answer = Samples::new("clone to first answer", None);
    let mut freeze = Samples::new("freeze a clone", None);
    let mut discard = Samples::new("discard a clone", None);
    for round in 0..=times {
        let clone = first_answer.time(|| {
            let clone = ready.time(|| supervisor().clone_of(template).unwrap());
            answer(&clone);
            clone
        });
        freeze.time(|| clone.freeze().unwrap());
        let clone = supervisor().clone_of(template).unwrap();
        answer(&clone);
        discard.time(|| drop(clone));
        if round == 0 {
            for samples in [&mut ready, &mut first_answer, &mut freeze, &mut discard] {
                samples.forget_warm_up();
            }
        }
    }
    for samples in [ready, first_answer, freeze, discard] {
        samples.print();
    }
}

/// Cada clon contesta una orden y se queda parado. El primero se cuenta aparte porque hace crecer la
/// plantilla para todos (ADR 0002).
fn measure_memory(template: &Template, together: u32) {
    let start = || {
        let clone = supervisor().clone_of(template).unwrap();
        answer(&clone);
        clone
    };
    let template_before = size_of_memory(template);
    let empty = Usage::now();
    let first = start();
    thread::sleep(SETTLE);
    let with_one = Usage::now();
    let others: Vec<Running> = (1..together).map(|_| start()).collect();
    thread::sleep(SETTLE);
    let with_all = Usage::now();
    let template_after = size_of_memory(template);
    let write = format!("head -c {WRITTEN_MIB}M /dev/urandom > /dev/shm/written");
    for clone in others.iter().chain([&first]) {
        shell(clone, &write);
    }
    thread::sleep(SETTLE);
    let with_written = Usage::now();
    let template_written = size_of_memory(template);
    drop((first, others));

    with_one.print_since("first idle clone", empty, 1);
    println!();
    let name = format!("each of the next {}", together - 1);
    let each = with_all.print_since(&name, with_one, together - 1);
    let verdict = if each < IDLE_TARGET_MIB {
        "met"
    } else {
        "MISSED"
    };
    println!("  target {IDLE_TARGET_MIB:.0}: {verdict}");
    let name = format!("extra after writing {WRITTEN_MIB} MiB each");
    with_written.print_since(&name, with_all, together);
    println!(
        "\n\ntemplate memory (MiB): {template_before:.1} when frozen, {template_after:.1} with idle clones, \
         {template_written:.1} after they write"
    );
}

/// Con el otro extremo en este mismo equipo: es lo que cuesta pasar por la máquina, no lo que da una red.
fn measure_network() {
    const MOVED_MIB: u32 = 256;
    const CALLS: u32 = 200;
    let machine = boot_with(&reaching(|mut stream: TcpStream| {
        // La primera letra dice qué hacer con el resto.
        let mut order = [0];
        if stream.read_exact(&mut order).is_err() {
            return;
        }
        let zeros = vec![0; 1 << 20];
        let result = match &order {
            b"d" => (0..MOVED_MIB).try_for_each(|_| stream.write_all(&zeros)),
            _ => io::copy(&mut stream, &mut io::sink()).map(|_| ()),
        };
        result
            .and_then(|()| stream.shutdown(Shutdown::Write))
            .unwrap();
    }));
    // Mide el reloj de dentro, sin contar lo que tarda en arrancar el programa.
    let time = |body: &str| -> f64 {
        let script = format!(
            r#"perl -MIO::Socket::INET -MTime::HiRes=time -e '
                sub dial {{ IO::Socket::INET->new(PeerAddr => "203.0.113.7:80") or die "connect: $!" }}
                $start = time; {body}; print time - $start'"#
        );
        shell(&machine, &script).parse().unwrap()
    };
    let down = "$s = dial; syswrite $s, q(d); 1 while sysread $s, $b, 1 << 20";
    let up = format!(
        "$s = dial; $b = chr(0) x (1 << 20); syswrite $s, q(u);
         for (1..{MOVED_MIB}) {{ $n = 0; $n += syswrite $s, $b, 1 << 20, $n while $n < 1 << 20 }}
         shutdown $s, 1; sysread $s, $b, 1"
    );
    let calls = format!("for (1..{CALLS}) {{ $s = dial; close $s }}");
    println!(
        "\nnetwork: {:.0} MiB/s in, {:.0} MiB/s out, {:.2} ms per connection",
        f64::from(MOVED_MIB) / time(down),
        f64::from(MOVED_MIB) / time(&up),
        time(&calls) * 1e3 / f64::from(CALLS),
    );
}

fn main() {
    let options = Options::parse();
    println!(
        "{:<34}{:>5}{:>9}{:>9}{:>9}",
        "time (ms)", "runs", "median", "p95", "max"
    );
    measure_boot(options.boots, options.cpus);
    let original = boot_with_cpus(supervisor(), options.cpus);
    answer(&original);
    let template = original.freeze().unwrap();
    measure_clones(&template, options.clones);

    // Con otra plantilla: la de antes ya ha crecido con sus clones.
    let original = boot_with_cpus(supervisor(), options.cpus);
    answer(&original);
    let template = original.freeze().unwrap();
    println!(
        "\n{:<34}{:>9}{:>10}{:>9}{:>9}",
        "memory (MiB)", "private", "template", "kernel", "total"
    );
    measure_memory(&template, options.together);
    measure_network();
}
