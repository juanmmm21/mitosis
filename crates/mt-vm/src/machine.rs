use crate::boot;
use crate::bus::{Bus, Device, FrozenDevice, Ram, lock};
use crate::dump::RegisterDump;
use crate::error::{Error, Result};
use mt_devices::virtio::{Mmio, QueueError};
use mt_devices::{Block, Overlay, Serial, SerialState, Vsock, Waker};
use mt_kvm::{Exit, GuestMemory, Kicker, Kvm, Vcpu, Vm, VmState};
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

#[derive(Debug)]
pub struct Config {
    pub memory: u64,
    /// Aparece en el invitado como `/dev/vda`.
    pub disk: Option<Overlay>,
    /// Canal con el agente del invitado.
    pub vsock: Option<Vsock>,
}

/// Cómo acabó una ejecución que no falló.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// El invitado pidió reiniciar, que es como se apaga aquí.
    Finished,
    Interrupted,
}

/// El vsock y lo que necesita el hilo que lo atiende.
#[derive(Debug)]
struct Channel {
    device: Arc<Mutex<Mmio<Vsock>>>,
    waker: Waker,
    line: u32,
}

impl Channel {
    fn attach(bus: &mut Bus, vsock: Mmio<Vsock>) -> Result<Self> {
        let waker = vsock.device().waker();
        let device = Arc::new(Mutex::new(vsock));
        let line = bus.attach(Device::Channel(Arc::clone(&device)))?;
        Ok(Self {
            device,
            waker,
            line,
        })
    }

    /// Atiende el canal hasta que `stop` valga `true`.
    fn serve(&self, vm: &Vm, ram: &Ram, stop: &AtomicBool) -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            let (interrupt, interest) = lock(&self.device)
                .service(|vsock, queues| vsock.service(queues, ram))
                .map_err(in_device("vsock"))?;
            if interrupt {
                vm.pulse_irq(self.line)?;
            }
            interest.wait(&self.waker).map_err(Error::Channel)?;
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
    channel: Option<Channel>,
}

/// Una máquina parada, sin nada de KVM: su memoria, su disco y el estado de todo lo demás.
#[derive(Debug)]
pub struct Frozen {
    memory: Ram,
    vm: VmState,
    serial: SerialState,
    devices: Vec<FrozenDevice>,
}

impl<W: Write> Machine<W> {
    /// Arranca un `vmlinux` con su initramfs.
    pub fn linux(
        config: Config,
        kernel: &[u8],
        initramfs: &[u8],
        command_line: &str,
        console: W,
    ) -> Result<Self> {
        Self::build(config, console, |vcpu, memory, bus| {
            let command_line = format!("{command_line}{}", bus.kernel_parameters());
            boot::prepare_linux(vcpu, memory, kernel, initramfs, &command_line)
        })
    }

    /// Ejecuta código suelto de 64 bits cargado en 1 MiB, sin sistema operativo.
    pub fn bare(config: Config, code: &[u8], console: W) -> Result<Self> {
        Self::build(config, console, |vcpu, memory, _| {
            memory.write(boot::HIGH_MEMORY, code)?;
            boot::enter_long_mode(vcpu, memory, boot::HIGH_MEMORY, 0)
        })
    }

    fn build(
        config: Config,
        console: W,
        load: impl FnOnce(&mut Vcpu, &GuestMemory, &Bus) -> Result<()>,
    ) -> Result<Self> {
        let size = config.memory;
        if size <= boot::HIGH_MEMORY || size > boot::MAX_MEMORY {
            return Err(Error::Memory {
                size,
                reason: "it must be between 1 MiB and 3 GiB",
            });
        }
        let memory = Arc::new(GuestMemory::new(size)?);
        let kvm = Kvm::open()?;
        let (vm, mut vcpu) = create(&kvm, &memory)?;
        vcpu.set_cpuid(&boot::single_cpu(kvm.supported_cpuid()?))?;
        let mut bus = Bus::new(Ram(Arc::clone(&memory)));
        if let Some(disk) = config.disk {
            bus.attach(Device::Disk(Mmio::new(Block::new(disk))))?;
        }
        let channel = match config.vsock {
            Some(vsock) => Some(Channel::attach(&mut bus, Mmio::new(vsock))?),
            None => None,
        };
        load(&mut vcpu, &memory, &bus)?;
        Ok(Self {
            vcpu,
            vm,
            serial: Serial::new(console),
            bus,
            channel,
        })
    }

    /// Congela la máquina. Solo vale tras [`Outcome::Interrupted`]. Las conexiones abiertas con el
    /// agente se cierran; lo demás sigue como estaba al pasar por [`Machine::resume`].
    pub fn freeze(mut self) -> Result<Frozen> {
        // Las interrupciones de lo que se acaba aquí forman parte del estado que se guarda después.
        for line in self.bus.drain()? {
            self.vm.pulse_irq(line)?;
        }
        let vm = self.vm.save(&self.vcpu)?;
        let (devices, memory) = self.bus.freeze();
        Ok(Frozen {
            memory,
            vm,
            serial: self.serial.save(),
            devices,
        })
    }

    /// Pone en marcha una máquina congelada, sin que el invitado note el tiempo que lo ha estado.
    /// Lleva un `vsock` nuevo si la original tenía canal.
    pub fn resume(frozen: Frozen, mut vsock: Option<Vsock>, console: W) -> Result<Self> {
        let Frozen {
            memory,
            vm: state,
            serial,
            devices,
        } = frozen;
        let mut bus = Bus::new(memory.clone());
        let mut channel = None;
        for device in devices {
            match device {
                FrozenDevice::Disk(registers, disk) => {
                    let disk = Mmio::restore(Block::new(disk), registers, &memory)
                        .map_err(in_device("disk"))?;
                    bus.attach(Device::Disk(disk))?;
                }
                FrozenDevice::Channel(registers, state) => {
                    let vsock = vsock.take().ok_or(Error::ChannelMismatch)?.resume(state);
                    let vsock =
                        Mmio::restore(vsock, registers, &memory).map_err(in_device("vsock"))?;
                    channel = Some(Channel::attach(&mut bus, vsock)?);
                }
            }
        }
        if vsock.is_some() {
            return Err(Error::ChannelMismatch);
        }
        let (vm, mut vcpu) = create(&Kvm::open()?, &memory.0)?;
        vm.restore(&mut vcpu, &state)?;
        Ok(Self {
            vcpu,
            vm,
            serial: Serial::restore(console, serial),
            bus,
            channel,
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
        } = self;
        let Some(channel) = channel else {
            return run_vcpu(vcpu, vm, serial, bus);
        };
        let stop = AtomicBool::new(false);
        let kicker = vcpu.kicker();
        let ram = bus.ram().clone();
        thread::scope(|scope| {
            let (vm, ram, stop, channel) = (&*vm, &ram, &stop, &*channel);
            let worker = scope.spawn(move || {
                let result = channel.serve(vm, ram, stop);
                // Sin canal, la máquina no sirve: que `run` acabe y lo cuente.
                if result.is_err() {
                    kicker.kick();
                }
                result
            });
            let outcome = run_vcpu(vcpu, vm, serial, bus);
            stop.store(true, Ordering::Release);
            channel.waker.wake();
            match worker.join() {
                Ok(served) => served.and(outcome),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        })
    }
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
