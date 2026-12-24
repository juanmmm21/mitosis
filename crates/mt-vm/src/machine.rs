use crate::boot;
use crate::bus::{Bus, Ram};
use crate::dump::RegisterDump;
use crate::error::{Error, Result};
use mt_devices::virtio::Mmio;
use mt_devices::{Block, Overlay, Serial};
use mt_kvm::{Exit, GuestMemory, Kicker, Kvm, Vcpu, Vm};
use std::io::Write;
use std::sync::{Arc, Mutex};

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
}

/// Cómo acabó una ejecución que no falló.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// El invitado pidió reiniciar, que es como se apaga aquí.
    Finished,
    Interrupted,
}

/// Una máquina de una sola vCPU.
#[derive(Debug)]
pub struct Machine<W> {
    vcpu: Vcpu,
    vm: Vm,
    serial: Serial<W>,
    bus: Bus,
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
        let vm = kvm.create_vm(Arc::clone(&memory))?;
        vm.create_interrupt_controller()?;
        let mut vcpu = vm.create_vcpu(0)?;
        vcpu.set_cpuid(&boot::single_cpu(kvm.supported_cpuid()?))?;
        let mut bus = Bus::new(Ram(Arc::clone(&memory)));
        if let Some(disk) = config.disk {
            let disk = Mmio::new(Block::new(disk));
            bus.attach("disk", Arc::new(Mutex::new(disk)))?;
        }
        load(&mut vcpu, &memory, &bus)?;
        Ok(Self {
            vcpu,
            vm,
            serial: Serial::new(console),
            bus,
        })
    }

    #[must_use]
    pub fn kicker(&self) -> Kicker {
        self.vcpu.kicker()
    }

    /// Ejecuta hasta que el invitado termine, falle o lo corte un [`Kicker`].
    pub fn run(&mut self) -> Result<Outcome> {
        let reason = loop {
            match self.vcpu.run()? {
                Exit::PortWrite {
                    port: port @ SERIAL_PORT..=SERIAL_LAST_PORT,
                    size,
                    data,
                } => {
                    let register = (port - SERIAL_PORT) as u8;
                    for access in data.chunks_exact(size) {
                        if self
                            .serial
                            .write(register, access[0])
                            .map_err(Error::Console)?
                        {
                            self.vm.pulse_irq(SERIAL_IRQ)?;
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
                        access[0] = self.serial.read(register);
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
                    if let Some(line) = self.bus.write(address, data)? {
                        self.vm.pulse_irq(line)?;
                    }
                }
                Exit::MmioRead { address, data } => {
                    if !self.bus.read(address, data) {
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
            regs: self.vcpu.regs()?,
            special: self.vcpu.special_regs()?,
        };
        if registers.is_power_on_state() {
            return Err(Error::CrashedWithoutTrace { reason });
        }
        Err(Error::Crashed {
            reason,
            registers: Box::new(registers),
        })
    }
}
