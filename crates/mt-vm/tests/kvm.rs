//! Pruebas con una máquina de verdad. Necesitan `/dev/kvm`; `scripts/kvm-test.sh` prepara el resto.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use mt_protocol::{AGENT_PORT, Client, ClientError, Command, ExitStatus, Output, READY_PORT};
use mt_vm::{Config, Connector, Error, Initramfs, Machine, Outcome, Overlay, Vsock, VsockPorts};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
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

fn bare_config() -> Config {
    Config {
        memory: 4 * MIB,
        disk: None,
        vsock: None,
    }
}

fn run_bare(code: &[u8]) -> (Result<Outcome, Error>, String) {
    let console = Console::default();
    let machine = Machine::bare(bare_config(), code, console.clone()).unwrap();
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
    let mut machine = Machine::bare(bare_config(), &[0xeb, 0xfe], Console::default()).unwrap();
    machine.kicker().kick();
    assert_eq!(machine.run().unwrap(), Outcome::Interrupted);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_goes_on_where_it_was_in_a_new_machine() {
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
    let mut machine = Machine::bare(bare_config(), &code, console.clone()).unwrap();
    let mut written = 0;
    for _ in 0..20 {
        let outcome = run_for(&mut machine, Duration::from_millis(20));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        let total = console.0.lock().unwrap().len();
        assert!(total > written, "the guest made no progress");
        written = total;
        machine.rebuild().unwrap();
    }
    let bytes = console.0.lock().unwrap();
    let wrong = (0usize..).zip(bytes.iter()).find(|(n, b)| **b != *n as u8);
    assert_eq!(wrong, None);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_machine_that_finished_cannot_move() {
    let code = [0xb0, 0xfe, 0xe6, 0x64]; // mov al, 0xfe; out 0x64, al
    let mut machine = Machine::bare(bare_config(), &code, Console::default()).unwrap();
    let outcome = run_for(&mut machine, Duration::from_millis(500));
    assert_eq!(outcome.unwrap(), Outcome::Finished);
    assert!(matches!(
        machine.rebuild(),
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
        Config {
            memory: 128 * MIB,
            disk,
            vsock: None,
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
    let layer = tempfile::tempfile().unwrap();
    let text = boot_linux(Some(Overlay::new(base, layer).unwrap()));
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
        Overlay::new(base, layer.try_clone().unwrap()).unwrap(),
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

/// Una máquina con disco y canal; hay que ponerla en marcha para que el agente conteste.
fn machine_with_agent() -> (Machine<Console>, Connector) {
    let base = std::fs::File::open(path("MITOSIS_DISK")).unwrap();
    let disk = Overlay::new(base, tempfile::tempfile().unwrap()).unwrap();
    let ports = VsockPorts {
        agent: AGENT_PORT,
        ready: READY_PORT,
    };
    let (vsock, connector) = Vsock::new(ports, None).unwrap();
    let initramfs = Initramfs::with_init(&input("MITOSIS_INIT")).unwrap();
    let machine = Machine::linux(
        Config {
            memory: 128 * MIB,
            disk: Some(disk),
            vsock: Some(vsock),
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
    let (machine, connector) = machine_with_agent();
    let kicker = machine.kicker();
    let guest = thread::spawn(move || run(machine, Duration::from_secs(15)));
    let client = || Client::new(connector.connect().unwrap());

    let contents: Vec<u8> = (0..3_000_000u32).map(|n| (n / 11) as u8).collect();
    let target = b"/srv/new/folder/data";
    client().write_file(target, 0o640, &contents[..]).unwrap();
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

/// Ejecuta una orden de shell en el invitado y devuelve lo que escribe.
fn shell(connector: &Connector, script: &str) -> String {
    let command = Command {
        arguments: ["sh", "-c", script].map(Into::into).to_vec(),
        ..Command::default()
    };
    let mut text = Vec::new();
    let client = Client::new(connector.connect().unwrap());
    let status = client.run(command, None, |output| {
        let (Output::Stdout(data) | Output::Stderr(data)) = output;
        text.extend_from_slice(data);
        Ok(())
    });
    let text = String::from_utf8(text).unwrap();
    assert_eq!(status.unwrap(), ExitStatus::Code(0), "{text}");
    text
}

/// Corre la máquina a trozos mientras `work` habla con ella, con `between` en cada corte.
fn run_in_slices<T: Send + 'static>(
    machine: &mut Machine<Console>,
    work: impl FnOnce() -> T + Send + 'static,
    mut between: impl FnMut(&mut Machine<Console>),
) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    let work = thread::spawn(work);
    while !work.is_finished() {
        assert!(Instant::now() < deadline, "the guest stopped answering");
        let outcome = run_for(machine, Duration::from_millis(40));
        assert_eq!(outcome.unwrap(), Outcome::Interrupted);
        between(machine);
    }
    work.join().unwrap()
}

#[test]
#[ignore = "needs /dev/kvm, a kernel, the agent and a base image"]
fn linux_does_not_notice_that_its_machine_is_replaced() {
    let (mut machine, connector) = machine_with_agent();
    let mut moves = 0;
    // Disco, canal, temporizadores y registros vectoriales, con la máquina cambiando sin parar.
    let work = move || {
        shell(
            &connector,
            "for i in $(seq 100); do echo $i; sleep 0.01; done
             head -c 30000000 /dev/urandom > /srv/data
             sync
             echo 3 > /proc/sys/vm/drop_caches
             sha256sum < /srv/data > /srv/first
             echo 3 > /proc/sys/vm/drop_caches
             sha256sum < /srv/data | cmp - /srv/first && echo same",
        )
    };
    let text = run_in_slices(&mut machine, work, |machine| {
        machine.rebuild().unwrap();
        moves += 1;
    });
    let expected: String = (1..=100).map(|n| format!("{n}\n")).collect();
    assert_eq!(text, expected + "same\n");
    assert!(moves >= 10, "{moves}");
}
