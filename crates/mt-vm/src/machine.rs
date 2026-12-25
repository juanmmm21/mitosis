use crate::boot;
use crate::bus::{Bus, Device, FrozenDevice, Ram, lock};
use crate::dump::RegisterDump;
use crate::error::{Error, Result};
use crate::template::Template;
use mt_devices::virtio::{Mmio, QueueError};
use mt_devices::{BlankLayer, Block, Net, Outward, Overlay, Serial, Vsock, Waker};
use mt_kvm::sys::CpuidEntry;
use mt_kvm::{Exit, GuestMemory, Kvm, PageMap, Vcpu, Vm};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const SERIAL_PORT: u16 = 0x3f8;
const SERIAL_LAST_PORT: u16 = SERIAL_PORT + 7;
const SERIAL_IRQ: u32 = 4;
/// Controlador de teclado: es por donde un PC sin ACPI se reinicia a sí mismo.
const KEYBOARD_COMMAND_PORT: u16 = 0x64;
const KEYBOARD_RESET: u8 = 0xfe;

/// Lo que las máquinas usan del anfitrión, ya abierto: con esto en la mano, su proceso se puede encerrar.
#[derive(Debug)]
pub struct Host {
    kvm: Kvm,
    pages: PageMap,
}

impl Host {
    pub fn open() -> Result<Self> {
        Ok(Self {
            kvm: Kvm::open()?,
            pages: PageMap::open()?,
        })
    }
}

#[derive(Debug)]
pub struct Config {
    pub memory: u64,
    /// De 1 a [`MAX_CPUS`](crate::MAX_CPUS). Con más de una, la máquina no se puede congelar.
    pub cpus: u8,
    /// Aparece en el invitado como `/dev/vda`.
    pub disk: Option<Overlay>,
    /// Canal con el agente del invitado.
    pub vsock: Option<Vsock>,
    /// Aparece como `eth0`.
    pub net: Option<Net>,
}

/// Cómo acabó una ejecución que no falló.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// El invitado pidió reiniciar, que es como se apaga aquí.
    Finished,
    Interrupted,
}

/// Un dispositivo con hilo propio y lo que necesita el hilo que lo atiende.
#[derive(Debug)]
struct Served<D> {
    device: Arc<Mutex<Mmio<D>>>,
    waker: Waker,
    line: u32,
}

impl<D: Outward> Served<D> {
    fn attach(
        bus: &mut Bus,
        device: Mmio<D>,
        kind: impl FnOnce(Arc<Mutex<Mmio<D>>>) -> Device,
    ) -> Result<Self> {
        let waker = device.device().waker();
        let device = Arc::new(Mutex::new(device));
        let line = bus.attach(kind(Arc::clone(&device)))?;
        Ok(Self {
            device,
            waker,
            line,
        })
    }

    /// Atiende al dispositivo hasta que acabe la ejecución.
    fn serve(&self, vm: &Vm, ram: &Ram, round: &Round<'_>) -> Result<()> {
        while !round.ended.load(Ordering::SeqCst) {
            let (interrupt, interest) = lock(&self.device)
                .service(|device, queues| device.service(queues, ram))
                .map_err(in_device(D::NAME))?;
            if interrupt {
                vm.pulse_irq(self.line)?;
            }
            let waited = interest.wait(&self.waker);
            waited.map_err(|source| Error::Waiting {
                name: D::NAME,
                source,
            })?;
        }
        Ok(())
    }
}

/// Para una máquina en marcha desde otro hilo.
#[derive(Clone, Debug)]
pub struct Kicker {
    requested: Arc<AtomicBool>,
    vcpus: Arc<[mt_kvm::Kicker]>,
}

impl Kicker {
    fn new(vcpus: &[Vcpu]) -> Self {
        Self {
            requested: Arc::default(),
            vcpus: vcpus.iter().map(Vcpu::kicker).collect(),
        }
    }

    /// La ejecución en curso, o la siguiente si no hay ninguna, acaba con [`Outcome::Interrupted`].
    pub fn kick(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.disturb();
    }

    /// Saca a todas las vCPU del invitado. Cada una decide si vuelve a entrar.
    fn disturb(&self) {
        for vcpu in self.vcpus.iter() {
            vcpu.kick();
        }
    }
}

/// Una ejecución de la máquina: todos sus hilos acaban en cuanto acaba uno.
struct Round<'a> {
    kicker: &'a Kicker,
    wakers: Vec<&'a Waker>,
    ended: AtomicBool,
}

impl Round<'_> {
    /// Hay que mirarlo después de que a la vCPU la hayan cortado, no antes: así no se escapa ningún aviso.
    fn is_over(&self) -> bool {
        self.ended.load(Ordering::SeqCst) || self.kicker.requested.load(Ordering::SeqCst)
    }

    /// Al soltar lo que devuelve, se acaba. También por un pánico, o los demás hilos seguirían para siempre.
    fn ends_here(&self) -> Ending<'_> {
        Ending(self)
    }
}

struct Ending<'a>(&'a Round<'a>);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::SeqCst);
        self.0.kicker.disturb();
        for waker in &self.0.wakers {
            waker.wake();
        }
    }
}

/// Una máquina, con un hilo por vCPU mientras está en marcha.
#[derive(Debug)]
pub struct Machine<W> {
    vcpus: Vec<Vcpu>,
    kicker: Kicker,
    vm: Vm,
    serial: Mutex<Serial<W>>,
    bus: Bus,
    channel: Option<Served<Vsock>>,
    net: Option<Served<Net>>,
}

/// Lo que un clon no comparte con nadie. Lleva justo lo que tuviera la máquina original.
#[derive(Debug, Default)]
pub struct Fresh {
    /// Para lo que escriba en el disco.
    pub layer: Option<BlankLayer>,
    pub vsock: Option<Vsock>,
    pub net: Option<Net>,
}

impl<W: Write + Send> Machine<W> {
    /// Arranca un `vmlinux` con su initramfs.
    pub fn linux(
        host: &Host,
        config: Config,
        kernel: &[u8],
        initramfs: &[u8],
        command_line: &str,
        console: W,
    ) -> Result<Self> {
        let cpus = config.cpus;
        Self::build(host, config, console, |vcpu, memory, bus| {
            let command_line = format!("{command_line}{}", bus.kernel_parameters());
            boot::prepare_linux(vcpu, memory, kernel, initramfs, &command_line, cpus)
        })
    }

    /// Ejecuta código suelto de 64 bits cargado en 1 MiB, sin sistema operativo. Empieza la primera vCPU;
    /// las demás esperan a que las encienda, como en un PC.
    pub fn bare(host: &Host, config: Config, code: &[u8], console: W) -> Result<Self> {
        Self::build(host, config, console, |vcpu, memory, _| {
            memory.write(boot::HIGH_MEMORY, code)?;
            boot::enter_long_mode(vcpu, memory, boot::HIGH_MEMORY, 0)
        })
    }

    fn build(
        host: &Host,
        config: Config,
        console: W,
        load: impl FnOnce(&mut Vcpu, &GuestMemory, &Bus) -> Result<()>,
    ) -> Result<Self> {
        let size = config.memory;
        boot::check_memory(size)?;
        boot::check_cpus(config.cpus)?;
        let memory = Arc::new(GuestMemory::new(size)?);
        let vm = create(&host.kvm, &memory)?;
        let cpuid = host.kvm.supported_cpuid()?;
        let create = |id| create_vcpu(&vm, &cpuid, id, config.cpus);
        let mut first = create(0)?;
        let mut bus = Bus::new(Ram(Arc::clone(&memory)));
        if let Some(disk) = config.disk {
            bus.attach(Device::Disk(Mutex::new(Mmio::new(Block::new(disk)))))?;
        }
        let channel = match config.vsock {
            Some(vsock) => Some(Served::attach(&mut bus, Mmio::new(vsock), Device::Channel)?),
            None => None,
        };
        let net = match config.net {
            Some(net) => Some(Served::attach(&mut bus, Mmio::new(net), Device::Network)?),
            None => None,
        };
        load(&mut first, &memory, &bus)?;
        let mut vcpus = vec![first];
        for id in 1..config.cpus {
            vcpus.push(create(id)?);
        }
        Ok(Self {
            kicker: Kicker::new(&vcpus),
            vcpus,
            vm,
            serial: Mutex::new(Serial::new(console)),
            bus,
            channel,
            net,
        })
    }

    /// Congela la máquina. Solo vale tras [`Outcome::Interrupted`]. La original no sobrevive: quien
    /// quiera seguir con ella saca un clon, que sigue donde estaba salvo por las conexiones abiertas
    /// con el agente y por la red, que se cierran.
    ///
    /// Solo con una vCPU: con más, falla con [`Error::SeveralCpus`].
    pub fn freeze(self) -> Result<Template> {
        let Self {
            vcpus,
            kicker: _,
            vm,
            serial,
            bus,
            channel,
            net,
        } = self;
        let [vcpu] = <[Vcpu; 1]>::try_from(vcpus).map_err(|_| Error::SeveralCpus)?;
        // Las interrupciones de lo que se acaba aquí forman parte del estado que se guarda después.
        for line in bus.drain()? {
            vm.pulse_irq(line)?;
        }
        let state = vm.save(&vcpu)?;
        let (devices, ram) = bus.freeze()?;
        // Todos tienen la memoria a mano, y para sellarla no puede quedar nadie.
        drop((vcpu, vm, channel, net));
        let memory = Arc::into_inner(ram.0).ok_or(Error::MemoryInUse)?;
        Ok(Template {
            memory: memory.seal()?,
            vm: state,
            serial: lock(&serial).save(),
            devices,
        })
    }

    /// Pone en marcha una máquina que sigue donde se congeló `template`, sin que el invitado note el
    /// tiempo que ha pasado.
    pub fn from_template(
        host: &Host,
        template: &Template,
        fresh: Fresh,
        console: W,
    ) -> Result<Self> {
        const DISK: &str = "disk layer";
        const CHANNEL: &str = "channel";
        const NETWORK: &str = "network card";
        let Fresh {
            mut layer,
            mut vsock,
            mut net,
        } = fresh;
        let memory = Ram(Arc::new(template.memory.fork(&host.pages)?));
        let mut bus = Bus::new(memory.clone());
        let mut channel = None;
        let mut network = None;
        for device in template.devices.iter().cloned() {
            match device {
                FrozenDevice::Disk(registers, image) => {
                    let layer = layer.take().ok_or(Error::PartMismatch(DISK))?;
                    let disk = Overlay::new(image, layer).map_err(Error::Layer)?;
                    let disk = Mmio::restore(Block::new(disk), registers, &memory)
                        .map_err(in_device("disk"))?;
                    bus.attach(Device::Disk(Mutex::new(disk)))?;
                }
                FrozenDevice::Channel(registers, state) => {
                    let vsock = vsock.take().ok_or(Error::PartMismatch(CHANNEL))?;
                    let vsock = vsock
                        .resume(state)
                        .and_then(|vsock| Mmio::restore(vsock, registers, &memory))
                        .map_err(in_device("vsock"))?;
                    channel = Some(Served::attach(&mut bus, vsock, Device::Channel)?);
                }
                FrozenDevice::Network(registers, state) => {
                    let net = net.take().ok_or(Error::PartMismatch(NETWORK))?;
                    let net = net
                        .resume(state)
                        .and_then(|net| Mmio::restore(net, registers, &memory))
                        .map_err(in_device(Net::NAME))?;
                    network = Some(Served::attach(&mut bus, net, Device::Network)?);
                }
            }
        }
        if layer.is_some() {
            return Err(Error::PartMismatch(DISK));
        }
        if vsock.is_some() {
            return Err(Error::PartMismatch(CHANNEL));
        }
        if net.is_some() {
            return Err(Error::PartMismatch(NETWORK));
        }
        let vm = create(&host.kvm, &memory.0)?;
        let mut vcpu = vm.create_vcpu(0)?;
        vm.restore(&mut vcpu, &template.vm)?;
        Ok(Self {
            kicker: Kicker::new(std::slice::from_ref(&vcpu)),
            vcpus: vec![vcpu],
            vm,
            serial: Mutex::new(Serial::restore(console, template.serial.clone())),
            bus,
            channel,
            net: network,
        })
    }

    #[must_use]
    pub fn kicker(&self) -> Kicker {
        self.kicker.clone()
    }

    /// Ejecuta hasta que el invitado termine, falle o lo corte un [`Kicker`].
    pub fn run(&mut self) -> Result<Outcome> {
        let Self {
            vcpus,
            kicker,
            vm,
            serial,
            bus,
            channel,
            net,
        } = self;
        let wakers = [
            channel.as_ref().map(|channel| &channel.waker),
            net.as_ref().map(|net| &net.waker),
        ];
        let round = Round {
            kicker,
            wakers: wakers.into_iter().flatten().collect(),
            ended: AtomicBool::new(false),
        };
        let platform = Platform { vm, serial, bus };
        let outcome = thread::scope(|scope| {
            let (round, platform, ram) = (&round, &platform, bus.ram());
            // Si alguien no arranca o entra en pánico, que acaben los que ya estén en marcha.
            let ending = round.ends_here();
            let channel = channel
                .as_ref()
                .map(|channel| attend(scope, channel, platform.vm, ram, round));
            let net = net
                .as_ref()
                .map(|net| attend(scope, net, platform.vm, ram, round));
            let mut vcpus = (0..).zip(vcpus.iter_mut());
            let first = vcpus.next();
            let others: Vec<_> = vcpus
                .map(|(cpu, vcpu)| {
                    scope.spawn(move || {
                        let _ending = round.ends_here();
                        platform.run_vcpu(cpu, vcpu, round)
                    })
                })
                .collect();
            let first = first.map(|(cpu, vcpu)| platform.run_vcpu(cpu, vcpu, round));
            drop(ending);
            let served = [channel, net].into_iter().flatten().map(join);
            served.fold(Ok(()), Result::and)?;
            let outcomes = first.into_iter().chain(others.into_iter().map(join));
            // Todas acaban cortadas menos la que tuvo un motivo, que es el que cuenta.
            outcomes
                .reduce(|one, other| match (one?, other?) {
                    (Outcome::Interrupted, outcome) | (outcome, _) => Ok(outcome),
                })
                .unwrap_or(Ok(Outcome::Interrupted))
        });
        if matches!(outcome, Ok(Outcome::Interrupted)) {
            kicker.requested.store(false, Ordering::SeqCst);
        }
        outcome
    }
}

/// Pone un dispositivo en su hilo.
fn attend<'scope, D: Outward + Send>(
    scope: &'scope thread::Scope<'scope, '_>,
    device: &'scope Served<D>,
    vm: &'scope Vm,
    ram: &'scope Ram,
    round: &'scope Round<'_>,
) -> thread::ScopedJoinHandle<'scope, Result<()>> {
    scope.spawn(move || {
        // Si falla, la máquina no sirve sin él.
        let _ending = round.ends_here();
        device.serve(vm, ram, round)
    })
}

fn join<T>(worker: thread::ScopedJoinHandle<'_, T>) -> T {
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn in_device(name: &'static str) -> impl FnOnce(QueueError) -> Error {
    move |source| Error::Device { name, source }
}

fn create(kvm: &Kvm, memory: &Arc<GuestMemory>) -> Result<Vm> {
    let vm = kvm.create_vm(Arc::clone(memory))?;
    vm.create_interrupt_controller()?;
    Ok(vm)
}

fn create_vcpu(vm: &Vm, supported: &[CpuidEntry], id: u8, cpus: u8) -> Result<Vcpu> {
    let mut vcpu = vm.create_vcpu(id)?;
    let cpuid = boot::cpuid_for(supported.to_vec(), id, cpus);
    boot::prepare_cpu(&mut vcpu, &cpuid)?;
    Ok(vcpu)
}

/// Lo que comparten todas las vCPU de una máquina.
struct Platform<'a, W> {
    vm: &'a Vm,
    serial: &'a Mutex<Serial<W>>,
    bus: &'a Bus,
}

impl<W: Write> Platform<'_, W> {
    fn run_vcpu(&self, cpu: usize, vcpu: &mut Vcpu, round: &Round<'_>) -> Result<Outcome> {
        let Self { vm, serial, bus } = *self;
        let reason = loop {
            match vcpu.run()? {
                Exit::PortWrite {
                    port: port @ SERIAL_PORT..=SERIAL_LAST_PORT,
                    size,
                    data,
                } => {
                    let register = (port - SERIAL_PORT) as u8;
                    for access in data.chunks_exact(size) {
                        if lock(serial)
                            .write(register, access[0])
                            .map_err(Error::Console)?
                        {
                            vm.pulse_irq(SERIAL_IRQ)?;
                        }
                    }
                }
                Exit::PortRead {
                    port: port @ SERIAL_PORT..=SERIAL_LAST_PORT,
                    size,
                    data,
                } => {
                    let register = (port - SERIAL_PORT) as u8;
                    for access in data.chunks_exact_mut(size) {
                        access.fill(0);
                        access[0] = lock(serial).read(register);
                    }
                }
                Exit::PortWrite {
                    port: KEYBOARD_COMMAND_PORT,
                    data: [KEYBOARD_RESET],
                    ..
                } => {
                    return Ok(Outcome::Finished);
                }
                // Cero dice «sin órdenes pendientes»; con unos, Linux esperaría antes de reiniciar.
                Exit::PortRead {
                    port: KEYBOARD_COMMAND_PORT,
                    data,
                    ..
                } => data.fill(0),
                Exit::MmioWrite { address, data } => {
                    if let Some(line) = bus.write(address, data)? {
                        vm.pulse_irq(line)?;
                    }
                }
                Exit::MmioRead { address, data } => {
                    if !bus.read(address, data) {
                        data.fill(0xff);
                    }
                }
                // Un bus sin nadie al otro lado: se ignora lo escrito y se leen unos.
                Exit::PortWrite { .. } => {}
                Exit::PortRead { data, .. } => data.fill(0xff),
                Exit::Interrupted if round.is_over() => return Ok(Outcome::Interrupted),
                // Un aviso que ya se atendió en la ejecución anterior.
                Exit::Interrupted => {}
                Exit::Halted => break "it halted with nothing to wake it up".to_owned(),
                Exit::Shutdown => break "triple fault".to_owned(),
                Exit::FailedEntry { reason } => {
                    break format!("the processor refused the guest state ({reason:#x})");
                }
                Exit::InternalError { suberror } => break format!("KVM internal error {suberror}"),
                Exit::Other(reason) => break format!("unhandled KVM exit {reason}"),
            }
        };
        let registers = RegisterDump {
            regs: vcpu.regs()?,
            special: vcpu.special_regs()?,
        };
        if registers.is_power_on_state() {
            return Err(Error::CrashedWithoutTrace { cpu, reason });
        }
        Err(Error::Crashed {
            cpu,
            reason,
            registers: Box::new(registers),
        })
    }
}
