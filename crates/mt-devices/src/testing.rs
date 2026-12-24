//! Memoria de mentira y un controlador virtio mínimo, para probar los dispositivos sin KVM.

use crate::ram::{BadAddress, GuestRam};
use crate::virtio::Queue;
use std::cell::RefCell;

pub(crate) struct Ram(RefCell<Vec<u8>>);

impl Ram {
    pub fn new(size: usize) -> Self {
        Self::from_bytes(vec![0; size])
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(RefCell::new(bytes))
    }

    pub fn bytes(&self, address: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.read(address, &mut out).unwrap();
        out
    }
}

impl GuestRam for Ram {
    fn size(&self) -> u64 {
        self.0.borrow().len() as u64
    }

    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), BadAddress> {
        self.check(address, out.len() as u64)?;
        let start = address as usize;
        out.copy_from_slice(&self.0.borrow()[start..start + out.len()]);
        Ok(())
    }

    fn write(&self, address: u64, data: &[u8]) -> Result<(), BadAddress> {
        self.check(address, data.len() as u64)?;
        let start = address as usize;
        self.0.borrow_mut()[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn load_index(&self, address: u64) -> Result<u16, BadAddress> {
        let mut out = [0; 2];
        self.read(address, &mut out)?;
        Ok(u16::from_le_bytes(out))
    }

    fn store_index(&self, address: u64, value: u16) -> Result<(), BadAddress> {
        self.write(address, &value.to_le_bytes())
    }
}

/// Lado del invitado de una cola. Reutiliza los descriptores en círculo.
pub(crate) struct Driver {
    pub base: u64,
    pub size: u16,
    next_descriptor: u16,
    next_available: u16,
    last_used: u16,
}

impl Driver {
    pub fn new(ram: &Ram, base: u64, size: u16) -> Self {
        let driver = Self {
            base,
            size,
            next_descriptor: 0,
            next_available: 0,
            last_used: 0,
        };
        ram.write(base, &vec![0; 0x1000]).unwrap();
        driver
    }

    pub fn available(&self) -> u64 {
        self.base + 0x800
    }

    pub fn used(&self) -> u64 {
        self.base + 0xa00
    }

    pub fn device_queue(&self, ram: &Ram) -> Queue {
        let mut queue = Queue::new(self.size);
        queue.size = u32::from(self.size);
        queue.descriptors = self.base;
        queue.available = self.available();
        queue.used = self.used();
        queue.enable(ram).unwrap();
        queue
    }

    pub fn start_near_wraparound(&mut self, ram: &Ram) {
        self.next_available = u16::MAX - 20;
        self.last_used = self.next_available;
        ram.store_index(self.available() + 2, self.next_available)
            .unwrap();
        ram.store_index(self.used() + 2, self.last_used).unwrap();
    }

    pub fn raw_descriptor(&self, ram: &Ram, index: u16, fields: (u64, u32, u16, u16)) {
        let at = self.base + u64::from(index) * 16;
        ram.write(at, &fields.0.to_le_bytes()).unwrap();
        ram.write(at + 8, &fields.1.to_le_bytes()).unwrap();
        ram.write(at + 12, &fields.2.to_le_bytes()).unwrap();
        ram.write(at + 14, &fields.3.to_le_bytes()).unwrap();
    }

    pub fn publish(&mut self, ram: &Ram, head: u16) {
        let slot = u64::from(self.next_available % self.size);
        ram.write(self.available() + 4 + slot * 2, &head.to_le_bytes())
            .unwrap();
        self.next_available = self.next_available.wrapping_add(1);
        ram.store_index(self.available() + 2, self.next_available)
            .unwrap();
    }

    pub fn add(&mut self, ram: &Ram, readable: &[(u64, u32)], writable: &[(u64, u32)]) {
        let head = self.next_descriptor % self.size;
        let total = readable.len() + writable.len();
        let buffers = readable
            .iter()
            .map(|buffer| (buffer, 0))
            .chain(writable.iter().map(|buffer| (buffer, 2)));
        for (position, (buffer, flags)) in buffers.enumerate() {
            let index = self.next_descriptor % self.size;
            self.next_descriptor = self.next_descriptor.wrapping_add(1);
            let more = u16::from(position + 1 < total);
            let next = self.next_descriptor % self.size;
            self.raw_descriptor(ram, index, (buffer.0, buffer.1, flags | more, next));
        }
        self.publish(ram, head);
    }

    pub fn suppress_interrupts(&self, ram: &Ram) {
        ram.store_index(self.available(), 1).unwrap();
    }

    /// Bytes escritos por el dispositivo en la siguiente petición terminada.
    pub fn take_used(&mut self, ram: &Ram) -> Option<u32> {
        if ram.load_index(self.used() + 2).unwrap() == self.last_used {
            return None;
        }
        let slot = u64::from(self.last_used % self.size);
        self.last_used = self.last_used.wrapping_add(1);
        let bytes = ram.bytes(self.used() + 4 + slot * 8 + 4, 4);
        Some(u32::from_le_bytes(*bytes.first_chunk().unwrap()))
    }
}
