//! Página de registros de cada dispositivo virtio y su línea de interrupción.

use crate::error::{Error, Result};
use mt_devices::virtio::{Mmio, QueueError, VirtioDevice};
use mt_devices::{BadAddress, GuestRam};
use mt_kvm::GuestMemory;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Por encima de toda la RAM posible y por debajo de los controladores de interrupciones.
const FIRST_ADDRESS: u64 = 0xd000_0000;
const WINDOW: u64 = 0x1000;
/// Líneas del PIC que un PC deja libres para tarjetas.
const LINES: [u32; 4] = [5, 9, 10, 11];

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

trait Registers: Send {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(
        &mut self,
        offset: u64,
        data: &[u8],
        ram: &dyn GuestRam,
    ) -> std::result::Result<bool, QueueError>;
}

impl<D: VirtioDevice + Send> Registers for Mmio<D> {
    fn read(&self, offset: u64, data: &mut [u8]) {
        Mmio::read(self, offset, data);
    }

    fn write(
        &mut self,
        offset: u64,
        data: &[u8],
        ram: &dyn GuestRam,
    ) -> std::result::Result<bool, QueueError> {
        Mmio::write(self, offset, data, ram)
    }
}

struct Slot {
    name: &'static str,
    registers: Arc<Mutex<dyn Registers>>,
}

pub(crate) struct Bus {
    ram: Ram,
    slots: Vec<Slot>,
}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.slots.iter().map(|slot| slot.name))
            .finish()
    }
}

impl Bus {
    pub fn new(ram: Ram) -> Self {
        Self {
            ram,
            slots: Vec::new(),
        }
    }

    pub fn ram(&self) -> &Ram {
        &self.ram
    }

    /// Conecta un dispositivo y devuelve su línea de interrupción.
    pub fn attach<D: VirtioDevice + Send + 'static>(
        &mut self,
        name: &'static str,
        device: Arc<Mutex<Mmio<D>>>,
    ) -> Result<u32> {
        let line = *LINES
            .get(self.slots.len())
            .ok_or(Error::TooManyDevices(LINES.len()))?;
        self.slots.push(Slot {
            name,
            registers: device,
        });
        Ok(line)
    }

    /// Lo que hay que añadir a la línea de órdenes para que Linux encuentre los dispositivos.
    pub fn kernel_parameters(&self) -> String {
        (0u64..)
            .zip(LINES)
            .take(self.slots.len())
            .map(|(index, line)| {
                let address = FIRST_ADDRESS + index * WINDOW;
                format!(" virtio_mmio.device=4K@{address:#x}:{line}")
            })
            .collect()
    }

    /// Devuelve `false` si ahí no hay nadie.
    pub fn read(&self, address: u64, data: &mut [u8]) -> bool {
        match self.find(address) {
            Some((slot, _, offset)) => {
                lock(&slot.registers).read(offset, data);
                true
            }
            None => false,
        }
    }

    /// Devuelve la línea que hay que activar, si el dispositivo pide interrupción.
    pub fn write(&self, address: u64, data: &[u8]) -> Result<Option<u32>> {
        let Some((slot, line, offset)) = self.find(address) else {
            return Ok(None);
        };
        let interrupt = lock(&slot.registers)
            .write(offset, data, &self.ram)
            .map_err(|source| Error::Device {
                name: slot.name,
                source,
            })?;
        Ok(interrupt.then_some(line))
    }

    fn find(&self, address: u64) -> Option<(&Slot, u32, u64)> {
        let offset = address.checked_sub(FIRST_ADDRESS)?;
        let index = usize::try_from(offset / WINDOW).ok()?;
        Some((self.slots.get(index)?, *LINES.get(index)?, offset % WINDOW))
    }
}

/// Un pánico en otro hilo ya para la máquina por su lado; aquí no hay que añadir el segundo.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
