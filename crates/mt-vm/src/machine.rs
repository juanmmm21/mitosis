use crate::boot;
use crate::bus::{Bus, Device, FrozenDevice, Ram, lock};
use crate::dump::RegisterDump;
use crate::error::{Error, Result};
use crate::template::Template;
use mt_devices::virtio::{Mmio, QueueError};
use mt_devices::{BlankLayer, Block, Net, Outward, Overlay, Serial, Vsock, Waker};
use mt_kvm::{Exit, GuestMemory, Kicker, Kvm, PageMap, Vcpu, Vm};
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

    /// Atiende al dispositivo hasta que `stop` valga `true`.
    fn serve(&self, vm: &Vm, ram: &Ram, stop: &AtomicBool) -> Result<()> {
        while !stop.load(Ordering::Acquire) {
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

/// Una máquina de una sola vCPU.
#[derive(Debug)]
pub struct Machine<W> {
    vcpu: Vcpu,
    vm: Vm,
    serial: Serial<W>,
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

impl<W: Write> Machine<W> {
    /// Arranca un `vmlinux` con su initramfs.
    pub fn linux(
        host: &Host,
        config: Config,
        kernel: &[u8],
        initramfs: &[u8],
        command_line: &str,
        console: W,
    ) -> Result<Self> {
        Self::build(host, config, console, |vcpu, memory, bus| {
            let command_line = format!("{command_line}{}", bus.kernel_parameters());
            boot::prepare_linux(vcpu, memory, kernel, initramfs, &command_line)
        })
    }

    /// Ejecuta código suelto de 64 bits cargado en 1 MiB, sin sistema operativo.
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
        let memory = Arc::new(GuestMemory::new(size)?);
        let (vm, mut vcpu) = create(&host.kvm, &memory)?;
        vcpu.set_cpuid(&boot::single_cpu(host.kvm.supported_cpuid()?))?;
        let mut bus = Bus::new(Ram(Arc::clone(&memory)));
        if let Some(disk) = config.disk {
            bus.attach(Device::Disk(Mmio::new(Block::new(disk))))?;
        }
        let channel = match config.vsock {
            Some(vsock) => Some(Served::attach(&mut bus, Mmio::new(vsock), Device::Channel)?),
            None => None,
        };
        let net = match config.net {
            Some(net) => Some(Served::attach(&mut bus, Mmio::new(net), Device::Network)?),
            None => None,
        };
        load(&mut vcpu, &memory, &bus)?;
        Ok(Self {
            vcpu,
            vm,
            serial: Serial::new(console),
            bus,
            channel,
            net,
        })
    }

    /// Congela la máquina. Solo vale tras [`Outcome::Interrupted`]. La original no sobrevive: quien
    /// quiera seguir con ella saca un clon, que sigue donde estaba salvo por las conexiones abiertas
    /// con el agente y por la red, que se cierran.
    pub fn freeze(self) -> Result<Template> {
        let Self {
            vcpu,
            vm,
            serial,
            mut bus,
            channel,
            net,
        } = self;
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
            serial: serial.save(),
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
                    bus.attach(Device::Disk(disk))?;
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
        let (vm, mut vcpu) = create(&host.kvm, &memory.0)?;
        vm.restore(&mut vcpu, &template.vm)?;
        Ok(Self {
            vcpu,
            vm,
            serial: Serial::restore(console, template.serial.clone()),
            bus,
            channel,
            net: network,
        })
    }

    #[must_use]
    pub fn kicker(&self) -> Kicker {
        self.vcpu.kicker()
    }

    /// Ejecuta hasta que el invitado termine, falle o lo corte un [`Kicker`].
    pub fn run(&mut self) -> Result<Outcome> {
        let Self {
            vcpu,
            vm,
            serial,
            bus,
            channel,
            net,
        } = self;
        let stop = AtomicBool::new(false);
        let ram = bus.ram().clone();
        thread::scope(|scope| {
            let (vm, ram, stop) = (&*vm, &ram, &stop);
            let channel = channel
                .as_ref()
                .map(|channel| attend(scope, channel, vcpu.kicker(), vm, ram, stop));
            let net = net
                .as_ref()
                .map(|net| attend(scope, net, vcpu.kicker(), vm, ram, stop));
            let outcome = run_vcpu(vcpu, vm, serial, bus);
            stop.store(true, Ordering::Release);
            let workers = [channel, net].into_iter().flatten();
            // Se despierta a todos antes de esperar a ninguno.
            let workers: Vec<_> = workers
                .map(|(worker, waker)| {
                    waker.wake();
                    worker
                })
                .collect();
            let served = workers.into_iter().map(|worker| match worker.join() {
                Ok(served) => served,
                Err(panic) => std::panic::resume_unwind(panic),
            });
            served.fold(Ok(()), Result::and).and(outcome)
        })
    }
}

/// Pone un dispositivo en su hilo. Devuelve también con qué despertarlo.
fn attend<'scope, D: Outward + Send>(
    scope: &'scope thread::Scope<'scope, '_>,
    device: &'scope Served<D>,
    kicker: Kicker,
    vm: &'scope Vm,
    ram: &'scope Ram,
    stop: &'scope AtomicBool,
) -> (thread::ScopedJoinHandle<'scope, Result<()>>, &'scope Waker) {
    let worker = scope.spawn(move || {
        let result = device.serve(vm, ram, stop);
        // Sin él, la máquina no sirve: que `run` acabe y lo cuente.
        if result.is_err() {
            kicker.kick();
        }
        result
    });
    (worker, &device.waker)
}

fn in_device(name: &'static str) -> impl FnOnce(QueueError) -> Error {
    move |source| Error::Device { name, source }
}

fn create(kvm: &Kvm, memory: &Arc<GuestMemory>) -> Result<(Vm, Vcpu)> {
    let vm = kvm.create_vm(Arc::clone(memory))?;
    vm.create_interrupt_controller()?;
    let vcpu = vm.create_vcpu(0)?;
    Ok((vm, vcpu))
}

fn run_vcpu<W: Write>(
    vcpu: &mut Vcpu,
    vm: &Vm,
    serial: &mut Serial<W>,
    bus: &mut Bus,
) -> Result<Outcome> {
    let reason = loop {
        match vcpu.run()? {
            Exit::PortWrite {
                port: port @ SERIAL_PORT..=SERIAL_LAST_PORT,
                size,
                data,
            } => {
                let register = (port - SERIAL_PORT) as u8;
                for access in data.chunks_exact(size) {
                    if serial.write(register, access[0]).map_err(Error::Console)? {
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
                    access[0] = serial.read(register);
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
            Exit::Interrupted => return Ok(Outcome::Interrupted),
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
        return Err(Error::CrashedWithoutTrace { reason });
    }
    Err(Error::Crashed {
        reason,
        registers: Box::new(registers),
    })
}
