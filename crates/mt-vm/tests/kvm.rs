//! Pruebas con una máquina de verdad. Necesitan `/dev/kvm`; `scripts/kvm-test.sh` prepara el resto.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use mt_protocol::{
    AGENT_PORT, Client, ClientError, Command, ExitStatus, GATEWAY_ADDRESS, Output, READY_PORT,
};
use mt_vm::{
    BlankLayer, Config, Connector, Error, Fresh, Host, Image, Initramfs, MAX_CPUS, Machine, Net,
    Outcome, Overlay, Template, Vsock, VsockPorts,
};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

#[derive(Clone, Default)]
struct Console(Arc<Mutex<Vec<u8>>>);

impl Console {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for Console {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Corre la máquina con tiempo límite: una vCPU mal puesta se cuelga sin decir nada.
fn run(mut machine: Machine<Console>, limit: Duration) -> Result<Outcome, Error> {
    run_for(&mut machine, limit)
}

fn run_for(machine: &mut Machine<Console>, limit: Duration) -> Result<Outcome, Error> {
    let kicker = machine.kicker();
    let (finished, wait) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if wait.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            kicker.kick();
        }
    });
    let outcome = machine.run();
    drop(finished);
    watchdog.join().unwrap();
    outcome
}

fn host() -> Host {
    Host::open().unwrap()
}

fn blank() -> BlankLayer {
    BlankLayer::new(tempfile::tempfile().unwrap()).unwrap()
}

fn bare_config() -> Config {
    Config {
        memory: 4 * MIB,
        cpus: 1,
        disk: None,
        vsock: None,
        net: None,
    }
}

fn run_bare(code: &[u8]) -> (Result<Outcome, Error>, String) {
    let console = Console::default();
    let machine = Machine::bare(&host(), bare_config(), code, console.clone()).unwrap();
    let outcome = run(machine, Duration::from_millis(500));
    (outcome, console.text())
}

#[test]
#[ignore = "needs /dev/kvm"]
fn runs_64_bit_code_and_stops_cleanly() {
    let (outcome, console) = run_bare(&[
        0x49, 0xb8, 0, 0, 0, 0, 1, 0, 0, 0, // mov r8, 1 << 32
        0x49, 0xc1, 0xe8, 0x20, // shr r8, 32: solo da 1 con registros de 64 bits
        0x41, 0x8d, 0x40, 0x40, // lea eax, [r8 + 0x40]
        0x66, 0xba, 0xf8, 0x03, // mov dx, 0x3f8
        0xee, // out dx, al
        0xb0, 0xfe, 0xe6, 0x64, // mov al, 0xfe; out 0x64, al
    ]);
    assert_eq!(outcome.unwrap(), Outcome::Finished);
    assert_eq!(console, "A");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn eight_bytes_at_once_where_there_is_no_device_are_harmless() {
    let (outcome, _) = run_bare(&[
        0xbb, 0, 0, 0, 0xd0, // mov ebx, 0xd0000000
        0x48, 0x89, 0x03, // mov [rbx], rax
        0x48, 0x8b, 0x03, // mov rax, [rbx]
        0xb0, 0xfe, 0xe6, 0x64, // mov al, 0xfe; out 0x64, al
    ]);
    assert_eq!(outcome.unwrap(), Outcome::Finished);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_crash_comes_with_its_registers() {
    // mov eax, 0xd0000000; jmp rax: ahí no hay memoria de la que leer instrucciones.
    let (outcome, _) = run_bare(&[0xb8, 0, 0, 0, 0xd0, 0xff, 0xe0]);
    let Err(Error::Crashed { registers, .. }) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        (registers.regs.rax, registers.regs.rip),
        (0xd000_0000, 0xd000_0000)
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_triple_fault_never_reports_registers_from_after_the_reset() {
    // mov eax, 0x1234; ud2, sin tabla de interrupciones.
    let (outcome, _) = run_bare(&[0xb8, 0x34, 0x12, 0, 0, 0x0f, 0x0b]);
    match outcome {
        Err(Error::CrashedWithoutTrace { .. }) => {}
        Err(Error::Crashed { registers, .. }) => assert_eq!(registers.regs.rax, 0x1234),
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_stuck_guest_can_be_interrupted() {
    let (outcome, _) = run_bare(&[0xeb, 0xfe]); // jmp a sí mismo
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_kick_before_running_is_not_lost() {
    let mut machine =
        Machine::bare(&host(), bare_config(), &[0xeb, 0xfe], Console::default()).unwrap();
    machine.kicker().kick();
    assert_eq!(machine.run().unwrap(), Outcome::Interrupted);
}

/// Instrucciones que escriben cada valor en su dirección, por orden.
fn storing(writes: &[(u32, u32)]) -> Vec<u8> {
    let mut program = Vec::new();
    for (address, value) in writes {
        program.push(0xbb); // mov ebx, dirección
        program.extend(address.to_le_bytes());
        program.extend([0xc7, 0x03]); // mov dword [rbx], valor
        program.extend(value.to_le_bytes());
    }
    program
}

/// Una máquina de `cpus` vCPU en la que la primera deja `code` en 0x8000, enciende la segunda ahí y se queda
/// dando vueltas. La segunda empieza en 16 bits.
fn waking_a_second_cpu(cpus: u8, code: [u8; 8]) -> Machine<Console> {
    const LAPIC: u32 = 0xfee0_0000;
    let [low, high] = [0, 4].map(|at| u32::from_le_bytes(*code[at..].first_chunk().unwrap()));
    let mut program = storing(&[
        (0x8000, low),
        (0x8004, high),
        (LAPIC + 0xf0, 0x1ff),    // encender el LAPIC propio
        (LAPIC + 0x310, 1 << 24), // destino: la vCPU 1
        (LAPIC + 0x300, 0x4500),  // INIT
        (LAPIC + 0x300, 0x4608),  // STARTUP en la página 8
    ]);
    program.extend([0xeb, 0xfe]); // jmp a sí mismo
    let config = Config {
        cpus,
        ..bare_config()
    };
    Machine::bare(&host(), config, &program, Console::default()).unwrap()
}

#[test]
#[ignore = "needs /dev/kvm"]
fn whichever_cpu_ends_the_machine_ends_it_for_all() {
    const LIMIT: Duration = Duration::from_secs(10);
    let start = Instant::now();
    // mov al, 0xfe; out 0x64, al
    let finishing = waking_a_second_cpu(4, [0xb0, 0xfe, 0xe6, 0x64, 0, 0, 0, 0]);
    let outcome = run(finishing, LIMIT);
    assert_eq!(outcome.unwrap(), Outcome::Finished);

    // lidt [0x1000], donde solo hay ceros; ud2
    let crashing = waking_a_second_cpu(4, [0x0f, 0x01, 0x1e, 0x00, 0x10, 0x0f, 0x0b, 0]);
    match run(crashing, LIMIT) {
        Err(Error::Crashed { cpu, .. } | Error::CrashedWithoutTrace { cpu, .. }) => {
            assert_eq!(cpu, 1);
        }
        other => panic!("{other:?}"),
    }
    // Sin esperar a que venza el plazo, que también las para.
    assert!(start.elapsed() < LIMIT);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_machine_with_several_cpus_can_be_interrupted_again_and_again() {
    const SLICE: Duration = Duration::from_millis(20);
    // La segunda también da vueltas; las otras dos siguen apagadas.
    let mut machine = waking_a_second_cpu(4, [0xeb, 0xfe, 0, 0, 0, 0, 0, 0]);
    for _ in 0..20 {
        let start = Instant::now();
        assert_eq!(run_for(&mut machine, SLICE).unwrap(), Outcome::Interrupted);
        // Los avisos que sobran de la vez anterior no cortan esta.
        assert!(start.elapsed() >= SLICE);
    }
    machine.kicker().kick();
    assert_eq!(machine.run().unwrap(), Outcome::Interrupted);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_cpu_that_was_still_off_is_turned_on_in_the_clone() {
    // mov al, 0xfe; out 0x64, al
    let mut machine = waking_a_second_cpu(4, [0xb0, 0xfe, 0xe6, 0x64, 0, 0, 0, 0]);
    // Congelada antes de su primera instrucción, dos veces: tampoco un clon la pierde.
    for _ in 0..2 {
        machine.kicker().kick();
        assert_eq!(machine.run().unwrap(), Outcome::Interrupted);
        let template = machine.freeze().unwrap();
        let clone =
            Machine::from_template(&host(), &template, Fresh::default(), Console::default());
        machine = clone.unwrap();
    }
    let outcome = run(machine, Duration::from_secs(10));
    assert_eq!(outcome.unwrap(), Outcome::Finished);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn freezing_while_a_cpu_turns_another_on_loses_nothing() {
    let cut_after = |time: Duration| {
        let mut machine = waking_a_second_cpu(2, [0xb0, 0xfe, 0xe6, 0x64, 0, 0, 0, 0]);
        if run_for(&mut machine, time).unwrap() == Outcome::Finished {
            return;
        }
        let template = machine.freeze().unwrap();
        let clone =
            Machine::from_template(&host(), &template, Fresh::default(), Console::default());
        let outcome = run(clone.unwrap(), Duration::from_secs(10));
        assert_eq!(outcome.unwrap(), Outcome::Finished, "cut after {time:?}");
    };
    // El corte cae cada vez un poco más tarde, hasta que la segunda ya ha acabado.
    thread::scope(|scope| {
        for first in 0..4 {
            scope.spawn(move || {
                let steps = (first..200).step_by(4);
                steps.map(Duration::from_micros).for_each(cut_after);
            });
        }
    });
}

/// Con varias vCPU, una puede haber dejado una petición en la cola sin haber llegado a avisar.
#[test]
#[ignore = "needs /dev/kvm"]
fn what_was_asked_of_the_disk_is_done_before_freezing() {
    const DISK: u32 = 0xd000_0000;
    const QUEUE: u32 = 0x20_0000;
    const HEADER: u32 = QUEUE + 0x3000;
    let mut program = storing(&[
        // Lo que hace un controlador: aceptar virtio 1, configurar la cola y ponerse en marcha.
        (DISK + 0x24, 1),
        (DISK + 0x20, 1),
        (DISK + 0x70, 0xb),
        (DISK + 0x38, 4),
        (DISK + 0x80, QUEUE),
        (DISK + 0x90, QUEUE + 0x1000),
        (DISK + 0xa0, QUEUE + 0x2000),
        (DISK + 0x44, 1),
        (DISK + 0x70, 0xf),
        // Una operación que no existe: cabecera de 16 bytes y un byte para el resultado.
        (HEADER, 99),
        (QUEUE, HEADER),
        (QUEUE + 8, 16),
        (QUEUE + 12, 1 | 1 << 16),
        (QUEUE + 16, HEADER + 0x100),
        (QUEUE + 24, 1),
        (QUEUE + 28, 2),
        // Queda pedida, sin avisar.
        (QUEUE + 0x1000, 1 << 16),
    ]);
    program.extend([
        0xe4, 0x20, // espera: in al, 0x20: interrupciones que el PIC tiene pendientes
        0xa8, 0x20, // test al, 1 << 5: la del disco
        0x74, 0xfa, // jz espera
        0xb0, 0xfe, 0xe6, 0x64, // mov al, 0xfe; out 0x64, al
    ]);
    let base = tempfile::tempfile().unwrap();
    base.set_len(MIB).unwrap();
    let config = Config {
        disk: Some(Overlay::new(Image::new(base).unwrap(), blank()).unwrap()),
        ..bare_config()
    };
    let mut machine = Machine::bare(&host(), config, &program, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(50));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let template = machine.freeze().unwrap();
    let fresh = Fresh {
        layer: Some(blank()),
        ..Fresh::default()
    };
    let clone = Machine::from_template(&host(), &template, fresh, Console::default()).unwrap();
    let outcome = run(clone, Duration::from_secs(5));
    assert_eq!(outcome.unwrap(), Outcome::Finished);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn the_number_of_cpus_has_limits() {
    for cpus in [0, MAX_CPUS + 1] {
        let config = Config {
            cpus,
            ..bare_config()
        };
        let refused = Machine::bare(&host(), config, &[0xeb, 0xfe], Console::default());
        assert!(matches!(refused, Err(Error::Cpus(count)) if count == cpus));
    }
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_goes_on_where_it_was_after_freezing() {
    let console = Console::default();
    // Cuenta en un registro vectorial y escribe cada valor, así que casi todos los cortes caen con
    // un acceso a medias.
    let code = [
        0x0f, 0x20, 0xe0, // mov rax, cr4
        0x0d, 0x00, 0x06, 0, 0, // or eax, 0x600: permite usar SSE
        0x0f, 0x22, 0xe0, // mov cr4, rax
        0xb8, 1, 0, 0, 0, // mov eax, 1
        0x66, 0x0f, 0x6e, 0xc8, // movd xmm1, eax
        0x66, 0x0f, 0xef, 0xc0, // pxor xmm0, xmm0
        0x66, 0xba, 0xf8, 0x03, // mov dx, 0x3f8
        0x66, 0x0f, 0x7e, 0xc0, // bucle: movd eax, xmm0
        0xee, // out dx, al
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0xeb, 0xf5, // jmp bucle
    ];
    let mut machine = Machine::bare(&host(), bare_config(), &code, console.clone()).unwrap();
    let mut written = 0;
    for _ in 0..20 {
        let start = Instant::now();
        // Con el PC cargado, en un rato puede no haber llegado a ejecutar nada.
        let total = loop {
            let outcome = run_for(&mut machine, Duration::from_millis(20));
            assert_eq!(outcome.unwrap(), Outcome::Interrupted);
            let total = console.0.lock().unwrap().len();
            if total > written {
                break total;
            }
            let waited = start.elapsed();
            assert!(waited < Duration::from_secs(10), "no progress");
        };
        written = total;
        let template = machine.freeze().unwrap();
        machine =
            Machine::from_template(&host(), &template, Fresh::default(), console.clone()).unwrap();
    }
    let bytes = console.0.lock().unwrap();
    let wrong = (0usize..).zip(bytes.iter()).find(|(n, b)| **b != *n as u8);
    assert_eq!(wrong, None);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn the_serial_port_keeps_its_registers_after_freezing() {
    let code = [
        0xba, 0xff, 0x03, 0, 0, // mov edx, 0x3ff: el registro que el puerto solo guarda
        0xb0, b'Z', // mov al, 'Z'
        0xee, // out dx, al
        0xba, 0xff, 0x03, 0, 0,    // otra: mov edx, 0x3ff
        0xec, // in al, dx
        0xba, 0xf8, 0x03, 0, 0,    // mov edx, 0x3f8
        0xee, // out dx, al
        0xeb, 0xf2, // jmp otra
    ];
    let mut machine = Machine::bare(&host(), bare_config(), &code, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(50));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let console = Console::default();
    let template = machine.freeze().unwrap();
    let mut machine =
        Machine::from_template(&host(), &template, Fresh::default(), console.clone()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(50));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let text = console.text();
    assert!(!text.is_empty() && text.bytes().all(|byte| byte == b'Z'));
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_machine_that_finished_cannot_be_frozen() {
    let code = [0xb0, 0xfe, 0xe6, 0x64]; // mov al, 0xfe; out 0x64, al
    let mut machine = Machine::bare(&host(), bare_config(), &code, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(500));
    assert_eq!(outcome.unwrap(), Outcome::Finished);
    assert!(matches!(
        machine.freeze(),
        Err(Error::Kvm(mt_kvm::Error::UnfinishedExit))
    ));
}

fn path(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).expect("run scripts/kvm-test.sh"))
}

fn input(variable: &str) -> Vec<u8> {
    std::fs::read(path(variable)).unwrap()
}

/// Arranca Linux con el agente como `init` hasta que se apague solo, y devuelve su consola.
fn boot_linux(disk: Option<Overlay>) -> String {
    let initramfs = Initramfs::with_init(&input("MITOSIS_INIT"))
        .unwrap()
        .finish()
        .unwrap();
    let console = Console::default();
    let machine = Machine::linux(
        &host(),
        Config {
            memory: 128 * MIB,
            cpus: 1,
            disk,
            vsock: None,
            net: None,
        },
        &input("MITOSIS_KERNEL"),
        &initramfs,
        "console=ttyS0 reboot=k panic=-1",
        console.clone(),
    )
    .unwrap();
    let outcome = run(machine, Duration::from_secs(10));
    let text = console.text();
    assert_eq!(outcome.unwrap(), Outcome::Finished, "{text}");
    text
}

#[test]
#[ignore = "needs /dev/kvm, a kernel and the agent"]
fn linux_boots_to_our_init_and_powers_off() {
    let text = boot_linux(None);
    assert!(text.contains("Linux version 6."), "{text}");
    assert!(text.contains("mitosis: init ready"), "{text}");
    assert!(!text.contains("Kernel panic"), "{text}");
    // Por el PIC, KVM pierde interrupciones cuando al anfitrión le falta CPU.
    assert!(text.contains("found SMP MP-table"), "{text}");
    assert!(!text.contains("virtual wire mode"), "{text}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel and the agent"]
fn linux_reads_the_partition_table_of_its_disk() {
    let base = tempfile::tempfile().unwrap();
    base.set_len(4 * MIB).unwrap();
    // Una partición de tipo Linux en el bloque 1, de 256 bloques de 4 KiB.
    let entry = [0, 0, 0, 0, 0x83, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0];
    base.write_all_at(&entry, 446).unwrap();
    base.write_all_at(&[0x55, 0xaa], 510).unwrap();
    let layer = blank();
    let text = boot_linux(Some(
        Overlay::new(Image::new(base).unwrap(), layer).unwrap(),
    ));
    assert!(
        text.contains("[vda] 1024 4096-byte logical blocks"),
        "{text}"
    );
    assert!(text.contains(" vda:"), "{text}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn linux_runs_from_the_base_image_without_changing_it() {
    let base = std::fs::File::open(path("MITOSIS_DISK")).unwrap();
    let before = base.metadata().unwrap();
    let layer = tempfile::tempfile().unwrap();
    let text = boot_linux(Some(
        Overlay::new(
            Image::new(base).unwrap(),
            BlankLayer::new(layer.try_clone().unwrap()).unwrap(),
        )
        .unwrap(),
    ));
    assert!(text.contains("mitosis: init ready on disk"), "{text}");
    assert!(!text.contains("EXT4-fs error"), "{text}");
    let after = std::fs::metadata(path("MITOSIS_DISK")).unwrap();
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert!(
        layer.metadata().unwrap().blocks() > 0,
        "nothing was written"
    );
}

fn channel() -> (Vsock, Connector) {
    let ports = VsockPorts {
        agent: AGENT_PORT,
        ready: READY_PORT,
    };
    Vsock::new(ports).unwrap()
}

fn net() -> Net {
    Net::new(GATEWAY_ADDRESS, None).unwrap()
}

/// Una máquina con disco, canal y red; hay que ponerla en marcha para que el agente conteste.
fn machine_with_agent(cpus: u8) -> (Machine<Console>, Connector) {
    let base = std::fs::File::open(path("MITOSIS_DISK")).unwrap();
    let disk = Overlay::new(Image::new(base).unwrap(), blank()).unwrap();
    let (vsock, connector) = channel();
    let initramfs = Initramfs::with_init(&input("MITOSIS_INIT")).unwrap();
    let machine = Machine::linux(
        &host(),
        Config {
            memory: 128 * MIB,
            cpus,
            disk: Some(disk),
            vsock: Some(vsock),
            net: Some(net()),
        },
        &input("MITOSIS_KERNEL"),
        &initramfs.finish().unwrap(),
        "console=ttyS0 reboot=k panic=-1 quiet",
        Console::default(),
    )
    .unwrap();
    (machine, connector)
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn files_go_in_and_come_out() {
    let (machine, connector) = machine_with_agent(1);
    let kicker = machine.kicker();
    let guest = thread::spawn(move || run(machine, Duration::from_secs(15)));
    let client = || Client::new(connector.connect().unwrap());

    let contents: Vec<u8> = (0..3_000_000u32).map(|n| (n / 11) as u8).collect();
    let target = b"/srv/new/folder/data";
    client()
        .write_file(target, Some(0o640), &contents[..])
        .unwrap();
    let mut back = Vec::new();
    let size = client().read_file(target, &mut back).unwrap();
    assert_eq!(size, contents.len() as u64);
    assert!(back == contents);

    let refused = client().read_file(b"/no/such/file", &mut Vec::new());
    assert!(matches!(refused, Err(ClientError::Refused(_))));

    kicker.kick();
    assert_eq!(guest.join().unwrap().unwrap(), Outcome::Interrupted);
    // Sin máquina no hay con quién hablar.
    assert!(connector.connect().is_err());
}

/// Un clon de una máquina con disco, canal y red.
fn clone_of(template: &Template) -> (Machine<Console>, Connector) {
    let (vsock, connector) = channel();
    let fresh = Fresh {
        layer: Some(blank()),
        vsock: Some(vsock),
        net: Some(net()),
    };
    let machine = Machine::from_template(&host(), template, fresh, Console::default()).unwrap();
    (machine, connector)
}

fn try_shell(connector: &Connector, script: &str) -> Result<String, ClientError> {
    let command = Command {
        arguments: ["sh", "-c", script].map(Into::into).to_vec(),
        ..Command::default()
    };
    let mut text = Vec::new();
    let status = Client::new(connector.connect().map_err(ClientError::Local)?).run(
        command,
        None,
        |output| {
            let (Output::Stdout(data) | Output::Stderr(data)) = output;
            text.extend_from_slice(data);
            Ok(())
        },
    )?;
    let text = String::from_utf8(text).unwrap();
    assert_eq!(status, ExitStatus::Code(0), "{text}");
    Ok(text)
}

/// El canal de la máquina, que cambia cada vez que se congela, y cuándo contestó por última vez.
#[derive(Clone)]
struct Line {
    connector: Arc<Mutex<Connector>>,
    answered: Arc<Mutex<Instant>>,
}

impl Line {
    fn new(connector: Connector) -> Self {
        Self {
            connector: Arc::new(Mutex::new(connector)),
            answered: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn current(&self) -> Connector {
        self.connector.lock().unwrap().clone()
    }

    /// Ejecuta una orden de shell, repitiéndola entera cada vez que la congelación la corta.
    fn shell(&self, script: &str) -> String {
        loop {
            match try_shell(&self.current(), script) {
                Ok(text) => {
                    *self.answered.lock().unwrap() = Instant::now();
                    return text;
                }
                Err(ClientError::Refused(reason)) => panic!("{reason}"),
                Err(_) => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    fn freeze_and_resume(&self, machine: Machine<Console>) -> Machine<Console> {
        let template = machine.freeze().unwrap();
        let (machine, connector) = clone_of(&template);
        *self.connector.lock().unwrap() = connector;
        machine
    }
}

/// Corre la máquina a trozos de `slice` mientras `work` habla con ella, congelándola en cada corte.
/// Los trozos crecen mientras no conteste: cada corte obliga a repetir la orden entera, y en un equipo
/// lento podría no caber nunca. Uno colgado tampoco contesta con trozos largos.
/// Devuelve también cuántas veces lo hizo.
fn freeze_during<T: Send + 'static>(
    mut machine: Machine<Console>,
    line: &Line,
    slice: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> (T, u32) {
    // Un equipo muy cargado va lento y no por eso está colgado: lo que delata un cuelgue es el silencio.
    const SILENCE: Duration = Duration::from_secs(30);
    let deadline = Instant::now() + Duration::from_secs(120);
    let work = thread::spawn(work);
    let mut times = 0;
    let (mut last_answer, mut unanswered) = (*line.answered.lock().unwrap(), 0);
    while !work.is_finished() {
        let answer = *line.answered.lock().unwrap();
        unanswered = if answer == last_answer {
            unanswered + 1
        } else {
            0
        };
        last_answer = answer;
        let silence = answer.elapsed();
        assert!(
            silence < SILENCE && Instant::now() < deadline,
            "not done after {times} freezes; last answer {silence:?} ago"
        );
        let outcome = run_for(&mut machine, slice * (1 + unanswered));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        machine = line.freeze_and_resume(machine);
        times += 1;
    }
    (work.join().unwrap(), times)
}

/// Disco, temporizadores y registros vectoriales en todas las vCPU, desde el arranque y sin parar de congelar.
fn work_through_freezes(cpus: u8) {
    let (machine, connector) = machine_with_agent(cpus);
    let line = Line::new(connector);
    // El trabajo va por su cuenta porque la conexión que lo lanza no sobrevive, y es él quien dice que ha
    // empezado: hasta que tiene su propia sesión, el corte también lo mata.
    let guest = line.clone();
    let work = move || {
        let last = cpus - 1;
        guest.shell(&format!(
            "cat > /srv/work <<'END'
                 exec > /srv/log$1 2>&1
                 for i in $(seq 100); do echo $i; sleep 0.01; done
                 head -c 30000000 /dev/urandom > /srv/data$1
                 sync /srv/data$1
                 echo 3 > /proc/sys/vm/drop_caches
                 sha256sum < /srv/data$1 > /srv/first$1
                 for round in 1 2 3; do
                     dd if=/srv/data$1 iflag=direct bs=64k status=none | sha256sum | cmp - /srv/first$1
                 done && echo same
                 touch /srv/done$1
END
             setsid sh -c '
                 mkdir /srv/started || exit 0
                 for cpu in $(seq 0 {last}); do taskset -c $cpu sh /srv/work $cpu & done
             ' > /dev/null 2>&1 < /dev/null &
             until test -e /srv/started; do sleep 0.001; done"
        ));
        let done = format!("ls /srv/done* 2> /dev/null | wc -l | grep -qx {cpus}");
        while guest.shell(&format!("{done} && echo yes || echo no")) == "no\n" {
            thread::sleep(Duration::from_millis(5));
        }
        guest.shell(&format!(
            "for cpu in $(seq 0 {last}); do cat /srv/log$cpu; done
             dmesg | grep -iE 'error|stall|lockup|hung|unstable|skew|backwards' || true"
        ))
    };
    let (text, times) = freeze_during(machine, &line, Duration::from_millis(40), work);
    let expected: String = (1..=100).map(|n| format!("{n}\n")).collect();
    assert_eq!(text, (expected + "same\n").repeat(cpus.into()));
    assert!(times >= 10, "{times}");
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn linux_does_not_notice_that_it_is_frozen() {
    work_through_freezes(1);
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn linux_does_not_notice_it_with_several_cpus_either() {
    work_through_freezes(4);
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn freezing_cuts_open_connections_on_both_sides() {
    let (mut machine, connector) = machine_with_agent(1);
    let line = Line::new(connector);
    for _ in 0..10 {
        // Un programa que no acaba solo, cortado mientras manda datos sin parar.
        let (started, wait) = mpsc::channel();
        let old = line.current();
        let flood = thread::spawn(move || {
            let command = Command {
                arguments: ["cat", "/dev/zero"].map(Into::into).to_vec(),
                ..Command::default()
            };
            Client::new(old.connect().unwrap()).run(command, None, |_| {
                let _ = started.send(());
                Ok(())
            })
        });
        let kicker = machine.kicker();
        let stop = thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            kicker.kick();
            wait
        });
        let outcome = run_for(&mut machine, Duration::from_secs(15));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        stop.join().unwrap();
        machine = line.freeze_and_resume(machine);
        assert!(flood.join().unwrap().is_err(), "the connection survived");

        // El agente se entera y mata el programa, y la conexión nueva no cae con las viejas.
        let new = line.current();
        let kicker = machine.kicker();
        let (answer, check) = mpsc::channel();
        thread::spawn(move || {
            let left = "for i in $(seq 200); do
                            pidof cat > /dev/null || { echo gone; exit; }
                            sleep 0.01
                        done; echo alive";
            answer.send(try_shell(&new, left)).unwrap();
            kicker.kick();
        });
        let outcome = run_for(&mut machine, Duration::from_secs(10));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        let left = check.try_recv().expect("the agent never answered");
        assert_eq!(left.unwrap(), "gone\n");
    }
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn a_clone_needs_the_parts_its_template_had() {
    let (mut machine, _connector) = machine_with_agent(1);
    let outcome = run_for(&mut machine, Duration::from_millis(100));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let template = machine.freeze().unwrap();
    let clone = |layer: bool, vsock: bool, with_net: bool| {
        let fresh = Fresh {
            layer: layer.then(blank),
            vsock: vsock.then(|| channel().0),
            net: with_net.then(net),
        };
        Machine::from_template(&host(), &template, fresh, Console::default()).map(|_| ())
    };
    for (layer, vsock, net) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let refused = clone(layer, vsock, net);
        assert!(matches!(refused, Err(Error::PartMismatch(_))));
    }
    clone(true, true, true).unwrap();
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_template_takes_no_parts_it_did_not_have() {
    let code = [0xeb, 0xfe]; // jmp a sí mismo
    let mut machine = Machine::bare(&host(), bare_config(), &code, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(20));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let template = machine.freeze().unwrap();
    let layer = Fresh {
        layer: Some(blank()),
        ..Fresh::default()
    };
    let net = Fresh {
        net: Some(net()),
        ..Fresh::default()
    };
    for fresh in [layer, net] {
        let clone = Machine::from_template(&host(), &template, fresh, Console::default());
        assert!(matches!(clone, Err(Error::PartMismatch(_))));
    }
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_template_from_another_process_needs_exactly_its_files() {
    let code = [0xeb, 0xfe]; // jmp a sí mismo
    let mut machine = Machine::bare(&host(), bare_config(), &code, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(20));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
    let template = machine.freeze().unwrap();
    let import = |change: &dyn Fn(&mut Vec<OwnedFd>)| {
        let (state, files) = template.export();
        let files = files.iter().map(|file| file.try_clone_to_owned().unwrap());
        let mut files = files.collect();
        change(&mut files);
        Template::import(state, files)
    };
    let refused = import(&|files| files.clear());
    assert!(matches!(refused, Err(Error::Template(_))));
    let refused = import(&|files| files.push(tempfile::tempfile().unwrap().into()));
    assert!(matches!(refused, Err(Error::Template(_))));
    let refused = import(&|files| files[0] = tempfile::tempfile().unwrap().into());
    assert!(matches!(refused, Err(Error::Kvm(_))));

    let received = import(&|_| {}).unwrap();
    let mut clone =
        Machine::from_template(&host(), &received, Fresh::default(), Console::default()).unwrap();
    let outcome = run_for(&mut clone, Duration::from_millis(20));
    assert_eq!(outcome.unwrap(), Outcome::Interrupted);
}

/// Pone la máquina en marcha mientras dura `work`, y la devuelve parada con lo que haya dado.
fn run_while<T: Send>(
    mut machine: Machine<Console>,
    work: impl FnOnce() -> T + Send,
) -> (Machine<Console>, T) {
    let kicker = machine.kicker();
    let result = thread::scope(|scope| {
        let work = scope.spawn(move || {
            let result = work();
            kicker.kick();
            result
        });
        let outcome = run_for(&mut machine, Duration::from_secs(20));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        work.join().unwrap()
    });
    (machine, result)
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn clones_running_at_once_share_the_past_but_not_the_present() {
    // En /dev/shm, que solo es memoria, y en el disco.
    const READ: &str = "cat /dev/shm/note /srv/note";
    let (machine, connector) = machine_with_agent(1);
    let (machine, _) = run_while(machine, || {
        try_shell(&connector, "echo past | tee /dev/shm/note > /srv/note").unwrap()
    });
    let template = machine.freeze().unwrap();

    // Ninguno vuelve a leer hasta que todos han escrito.
    let written = Arc::new(Barrier::new(4));
    let clones: Vec<_> = (0..4)
        .map(|number| {
            let written = Arc::clone(&written);
            let (machine, connector) = clone_of(&template);
            thread::spawn(move || {
                run_while(machine, || {
                    let before = try_shell(&connector, READ).unwrap();
                    let write = format!("echo {number} | tee /dev/shm/note > /srv/note; sync");
                    try_shell(&connector, &write).unwrap();
                    written.wait();
                    // Sin caché que tape el disco.
                    let read = format!("echo 3 > /proc/sys/vm/drop_caches; {READ}");
                    (before, try_shell(&connector, &read).unwrap())
                })
            })
        })
        .collect();
    let mut stopped = Vec::new();
    for (number, clone) in clones.into_iter().enumerate() {
        let (machine, (before, after)) = clone.join().unwrap();
        assert_eq!(before, "past\npast\n");
        assert_eq!(after, format!("{number}\n{number}\n"));
        stopped.push(machine);
    }

    // Un clon también sirve de plantilla, y la primera sigue como estaba.
    let second = stopped.remove(2).freeze().unwrap();
    for (template, expected) in [(&second, "2\n2\n"), (&template, "past\npast\n")] {
        let (machine, connector) = clone_of(template);
        let (_, text) = run_while(machine, || try_shell(&connector, READ).unwrap());
        assert_eq!(text, expected);
    }
}
