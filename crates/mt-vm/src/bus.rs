//! Página de registros de cada dispositivo virtio y su línea de interrupción.

use crate::error::{Error, Result};
use mt_devices::virtio::{Mmio, MmioState, QueueError};
use mt_devices::{BadAddress, Block, GuestRam, Image, Net, NetState, Vsock, VsockState};
use mt_kvm::GuestMemory;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Por encima de toda la RAM posible y por debajo de los controladores de interrupciones.
const FIRST_ADDRESS: u64 = 0xd000_0000;
const WINDOW: u64 = 0x1000;
/// Líneas del PIC que un PC deja libres para tarjetas.
const LINES: [u32; MAX_DEVICES] = [5, 9, 10, 11];
pub(crate) const MAX_DEVICES: usize = 4;

/// La RAM del invitado tal y como la ven los dispositivos.
#[derive(Clone, Debug)]
pub(crate) struct Ram(pub Arc<GuestMemory>);

impl GuestRam for Ram {
    fn size(&self) -> u64 {
        self.0.size()
    }

    fn read(&self, address: u64, out: &mut [u8]) -> std::result::Result<(), BadAddress> {
        let len = out.len() as u64;
        self.0
            .read(address, out)
            .map_err(|_| BadAddress { address, len })
    }

    fn write(&self, address: u64, data: &[u8]) -> std::result::Result<(), BadAddress> {
        self.0.write(address, data).map_err(|_| BadAddress {
            address,
            len: data.len() as u64,
        })
    }

    fn load_index(&self, address: u64) -> std::result::Result<u16, BadAddress> {
        self.0
            .load_u16(address)
            .map_err(|_| BadAddress { address, len: 2 })
    }

    fn store_index(&self, address: u64, value: u16) -> std::result::Result<(), BadAddress> {
        self.0
            .store_u16(address, value)
            .map_err(|_| BadAddress { address, len: 2 })
    }
}

/// Los tocan todas las vCPU, y el canal y la red tienen además su propio hilo.
pub(crate) enum Device {
    Disk(Mutex<Mmio<Block>>),
    Channel(Arc<Mutex<Mmio<Vsock>>>),
    Network(Arc<Mutex<Mmio<Net>>>),
}

impl Device {
    fn name(&self) -> &'static str {
        match self {
            Self::Disk(_) => "disk",
            Self::Channel(_) => "vsock",
            Self::Network(_) => "network card",
        }
    }

    fn drain(&self, ram: &Ram) -> std::result::Result<bool, QueueError> {
        match self {
            Self::Disk(disk) => lock(disk).drain(ram),
            Self::Channel(channel) => lock(channel).drain(ram),
            Self::Network(net) => lock(net).drain(ram),
        }
    }
}

/// Un dispositivo congelado, del que salen los de todos los clones.
#[derive(Clone, Debug)]
pub(crate) enum FrozenDevice {
    Disk(MmioState, Image),
    Channel(MmioState, VsockState),
    Network(MmioState, NetState),
}

pub(crate) struct Bus {
    ram: Ram,
    devices: Vec<Device>,
}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.devices.iter().map(Device::name))
            .finish()
    }
}

impl Bus {
    pub fn new(ram: Ram) -> Self {
        Self {
            ram,
            devices: Vec::new(),
        }
    }

    pub fn ram(&self) -> &Ram {
        &self.ram
    }

    /// Conecta un dispositivo y devuelve su línea de interrupción. El orden decide dónde queda.
    pub fn attach(&mut self, device: Device) -> Result<u32> {
        let line = *LINES
            .get(self.devices.len())
            .ok_or(Error::TooManyDevices(MAX_DEVICES))?;
        self.devices.push(device);
        Ok(line)
    }

    /// Acaba lo que haya en las colas y devuelve las líneas que hay que activar.
    pub fn drain(&self) -> Result<Vec<u32>> {
        let mut lines = Vec::new();
        for (device, line) in self.devices.iter().zip(LINES) {
            let interrupt = device.drain(&self.ram).map_err(|source| Error::Device {
                name: device.name(),
                source,
            })?;
            if interrupt {
                lines.push(line);
            }
        }
        Ok(lines)
    }

    /// Los dispositivos en su orden, y la memoria.
    pub fn freeze(self) -> Result<(Vec<FrozenDevice>, Ram)> {
        let devices = self.devices.into_iter().map(|device| match device {
            Device::Disk(disk) => {
                let disk = disk.into_inner().unwrap_or_else(PoisonError::into_inner);
                let registers = disk.save();
                let image = disk.into_device().into_disk().freeze();
                Ok(FrozenDevice::Disk(registers, image.map_err(Error::Layer)?))
            }
            Device::Channel(channel) => {
                let channel = lock(&channel);
                Ok(FrozenDevice::Channel(
                    channel.save(),
                    channel.device().save(),
                ))
            }
            Device::Network(net) => {
                let net = lock(&net);
                Ok(FrozenDevice::Network(net.save(), net.device().save()))
            }
        });
        Ok((devices.collect::<Result<_>>()?, self.ram))
    }

    /// Lo que hay que añadir a la línea de órdenes para que Linux encuentre los dispositivos.
    pub fn kernel_parameters(&self) -> String {
        (0u64..)
            .zip(LINES)
            .take(self.devices.len())
            .map(|(index, line)| {
                let address = FIRST_ADDRESS + index * WINDOW;
                format!(" virtio_mmio.device=4K@{address:#x}:{line}")
            })
            .collect()
    }

    /// Devuelve `false` si ahí no hay nadie.
    pub fn read(&self, address: u64, data: &mut [u8]) -> bool {
        let Some((index, offset)) = locate(address) else {
            return false;
        };
        match self.devices.get(index) {
            Some(Device::Disk(disk)) => lock(disk).read(offset, data),
            Some(Device::Channel(channel)) => lock(channel).read(offset, data),
            Some(Device::Network(net)) => lock(net).read(offset, data),
            None => return false,
        }
        true
    }

    /// Devuelve la línea que hay que activar, si el dispositivo pide interrupción.
    pub fn write(&self, address: u64, data: &[u8]) -> Result<Option<u32>> {
        let Some((index, offset)) = locate(address) else {
            return Ok(None);
        };
        let Some(device) = self.devices.get(index) else {
            return Ok(None);
        };
        let result = match device {
            Device::Disk(disk) => lock(disk).write(offset, data, &self.ram),
            Device::Channel(channel) => lock(channel).write(offset, data, &self.ram),
            Device::Network(net) => lock(net).write(offset, data, &self.ram),
        };
        let interrupt = result.map_err(|source| Error::Device {
            name: device.name(),
            source,
        })?;
        Ok(LINES.get(index).copied().filter(|_| interrupt))
    }
}

/// Qué dispositivo hay en una dirección y qué registro suyo es.
fn locate(address: u64) -> Option<(usize, u64)> {
    let offset = address.checked_sub(FIRST_ADDRESS)?;
    let index = usize::try_from(offset / WINDOW).ok()?;
    Some((index, offset % WINDOW))
}

/// Un pánico en otro hilo ya para la máquina por su lado; aquí no hay que añadir el segundo.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mt_devices::BlankLayer;
    use mt_devices::Overlay;
    use mt_kvm::PAGE_SIZE;

    #[test]
    fn draining_finishes_what_the_guest_asked_without_notifying() {
        let memory = Arc::new(GuestMemory::new(0x10000).unwrap());
        let mut bus = Bus::new(Ram(Arc::clone(&memory)));
        let base = tempfile::tempfile().unwrap();
        base.set_len(PAGE_SIZE).unwrap();
        let disk = Overlay::new(
            Image::new(base).unwrap(),
            BlankLayer::new(tempfile::tempfile().unwrap()).unwrap(),
        )
        .unwrap();
        bus.attach(Device::Disk(Mutex::new(Mmio::new(Block::new(disk)))))
            .unwrap();
        // Lo que hace un controlador: aceptar virtio 1, configurar la cola y ponerse en marcha.
        let registers: [(u64, u32); 9] = [
            (0x24, 1),
            (0x20, 1),
            (0x70, 0xb),
            (0x38, 4),
            (0x80, 0x1000),
            (0x90, 0x2000),
            (0xa0, 0x3000),
            (0x44, 1),
            (0x70, 0xf),
        ];
        for (register, value) in registers {
            let line = bus.write(FIRST_ADDRESS + register, &value.to_le_bytes());
            assert_eq!(line.unwrap(), None);
        }
        assert_eq!(bus.drain().unwrap(), [0; 0]);

        // Una operación que no existe: cabecera de 16 bytes y un byte para el resultado.
        const STATUS: u64 = 0x5000;
        const UNSUPPORTED: u8 = 2;
        memory.write(0x4000, &99u32.to_le_bytes()).unwrap();
        for (slot, address, len, flags) in
            [(0x1000, 0x4000u64, 16u32, 1u16), (0x1010, STATUS, 1, 2)]
        {
            memory.write(slot, &address.to_le_bytes()).unwrap();
            memory.write(slot + 8, &len.to_le_bytes()).unwrap();
            memory.write(slot + 12, &flags.to_le_bytes()).unwrap();
            memory.write(slot + 14, &1u16.to_le_bytes()).unwrap();
        }
        memory.store_u16(0x2002, 1).unwrap();
        assert_eq!(bus.drain().unwrap(), [LINES[0]]);
        let mut status = [0xff];
        memory.read(STATUS, &mut status).unwrap();
        assert_eq!(status, [UNSUPPORTED]);
    }
}
