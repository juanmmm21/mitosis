use crate::ram::{BadAddress, GuestRam};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

const DESCRIPTOR_SIZE: u64 = 16;
const DESCRIPTOR_NEXT: u16 = 1;
const DESCRIPTOR_WRITE: u16 = 2;
const DESCRIPTOR_INDIRECT: u16 = 4;
const AVAILABLE_NO_INTERRUPT: u16 = 1;
const RING_HEADER: u64 = 4;
const USED_ELEMENT: u64 = 8;

/// Algo que un controlador correcto nunca haría. Para la máquina.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Address(#[from] BadAddress),
    #[error("queue size {0} is zero, too large or not a power of two")]
    Size(u32),
    #[error("queue ring at {0:#x} is misaligned")]
    Alignment(u64),
    #[error("driver announced {0} buffers, more than the queue holds")]
    TooManyAvailable(u16),
    #[error("descriptor index {0} is out of range")]
    DescriptorIndex(u16),
    #[error("descriptor chain loops")]
    Loop,
    #[error("indirect descriptors were not negotiated")]
    Indirect,
    #[error("readable descriptor after a writable one")]
    Order,
    #[error("descriptor chain longer than 4 GiB")]
    TooLong,
    #[error("the saved state belongs to another kind of device")]
    ForeignState,
    #[error("malformed request: {0}")]
    Request(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Buffer {
    address: u64,
    len: u32,
}

/// Un tramo seguido de bytes repartido en varios trozos de memoria del invitado.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Buffers {
    parts: Vec<Buffer>,
    len: u64,
}

impl Buffers {
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn read(&self, ram: &dyn GuestRam, offset: u64, out: &mut [u8]) -> Result<(), QueueError> {
        let len = out.len();
        self.each(offset, len, |address, range| {
            ram.read(address, &mut out[range])
        })
    }

    pub fn write(&self, ram: &dyn GuestRam, offset: u64, data: &[u8]) -> Result<(), QueueError> {
        self.each(offset, data.len(), |address, range| {
            ram.write(address, &data[range])
        })
    }

    /// Llama a `copy` con cada trozo de memoria y qué parte del búfer propio le toca.
    fn each(
        &self,
        offset: u64,
        len: usize,
        mut copy: impl FnMut(u64, std::ops::Range<usize>) -> Result<(), BadAddress>,
    ) -> Result<(), QueueError> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.len => {}
            _ => return Err(QueueError::Request("buffer shorter than its contents")),
        }
        let mut skip = offset;
        let mut done = 0;
        for part in &self.parts {
            if done == len {
                break;
            }
            let part_len = u64::from(part.len);
            if skip >= part_len {
                skip -= part_len;
                continue;
            }
            let count = (part_len - skip).min((len - done) as u64) as usize;
            copy(part.address + skip, done..done + count)?;
            done += count;
            skip = 0;
        }
        Ok(())
    }

    fn push(&mut self, buffer: Buffer) {
        self.len += u64::from(buffer.len);
        self.parts.push(buffer);
    }
}

/// Petición del controlador, ya validada: todos sus trozos están dentro de la memoria.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chain {
    head: u16,
    pub readable: Buffers,
    pub writable: Buffers,
}

/// Cola «split» de virtio 1.x vista desde el dispositivo.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Queue {
    pub(crate) max_size: u16,
    pub(crate) size: u32,
    pub(crate) ready: bool,
    pub(crate) descriptors: u64,
    pub(crate) available: u64,
    pub(crate) used: u64,
    next_available: u16,
    next_used: u16,
}

impl Queue {
    #[must_use]
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.max_size);
    }

    /// Da la cola por configurada. Desde aquí las direcciones ya no cambian.
    pub(crate) fn enable(&mut self, ram: &dyn GuestRam) -> Result<(), QueueError> {
        self.check(ram)?;
        self.next_available = 0;
        self.next_used = 0;
        self.ready = true;
        Ok(())
    }

    /// Comprueba que los anillos caben en la memoria.
    pub(crate) fn check(&self, ram: &dyn GuestRam) -> Result<(), QueueError> {
        if !self.size.is_power_of_two() || self.size > u32::from(self.max_size) {
            return Err(QueueError::Size(self.size));
        }
        let size = u64::from(self.size);
        for (address, alignment, len) in [
            (self.descriptors, 16, size * DESCRIPTOR_SIZE),
            (self.available, 2, RING_HEADER + size * 2),
            (self.used, 4, RING_HEADER + size * USED_ELEMENT),
        ] {
            if !address.is_multiple_of(alignment) {
                return Err(QueueError::Alignment(address));
            }
            ram.check(address, len)?;
        }
        Ok(())
    }

    /// Cuántas peticiones hay sin atender.
    pub fn pending(&self, ram: &dyn GuestRam) -> Result<u16, QueueError> {
        if !self.ready {
            return Ok(0);
        }
        let index = ram.load_index(self.available + 2)?;
        let pending = index.wrapping_sub(self.next_available);
        if u32::from(pending) > self.size {
            return Err(QueueError::TooManyAvailable(pending));
        }
        Ok(pending)
    }

    /// Peticiones que ha puesto el controlador desde que activó la cola, en 16 bits que dan la vuelta.
    pub fn announced(&self, ram: &dyn GuestRam) -> Result<u16, QueueError> {
        Ok(self.next_available.wrapping_add(self.pending(ram)?))
    }

    /// Saca la siguiente petición. Hay que devolverla con [`Queue::complete`] o [`Queue::put_back`].
    pub fn pop(&mut self, ram: &dyn GuestRam) -> Result<Option<Chain>, QueueError> {
        if self.pending(ram)? == 0 {
            return Ok(None);
        }
        let slot = self.available + RING_HEADER + self.slot(self.next_available) * 2;
        let mut head = [0; 2];
        ram.read(slot, &mut head)?;
        let chain = self.walk(ram, u16::from_le_bytes(head))?;
        self.next_available = self.next_available.wrapping_add(1);
        Ok(Some(chain))
    }

    /// Deshace el último [`Queue::pop`], si al final no había nada que hacer con la petición.
    pub fn put_back(&mut self, _chain: Chain) {
        self.next_available = self.next_available.wrapping_sub(1);
    }

    /// Devuelve la petición con `written` bytes escritos. Dice si el controlador quiere interrupción.
    pub fn complete(
        &mut self,
        ram: &dyn GuestRam,
        chain: &Chain,
        written: u32,
    ) -> Result<bool, QueueError> {
        let slot = self.used + RING_HEADER + self.slot(self.next_used) * USED_ELEMENT;
        let mut element = [0; USED_ELEMENT as usize];
        element[..4].copy_from_slice(&u32::from(chain.head).to_le_bytes());
        element[4..].copy_from_slice(&written.to_le_bytes());
        ram.write(slot, &element)?;
        self.next_used = self.next_used.wrapping_add(1);
        ram.store_index(self.used + 2, self.next_used)?;
        // El controlador reactiva las interrupciones y luego mira el índice; aquí es al revés. Sin
        // la barrera, los dos podrían leer lo viejo y la petición quedaría sin avisar.
        fence(Ordering::SeqCst);
        Ok(ram.load_index(self.available)? & AVAILABLE_NO_INTERRUPT == 0)
    }

    fn slot(&self, index: u16) -> u64 {
        u64::from(u32::from(index) & (self.size - 1))
    }

    fn walk(&self, ram: &dyn GuestRam, head: u16) -> Result<Chain, QueueError> {
        let mut chain = Chain {
            head,
            readable: Buffers::default(),
            writable: Buffers::default(),
        };
        let mut index = head;
        for _ in 0..self.size {
            if u32::from(index) >= self.size {
                return Err(QueueError::DescriptorIndex(index));
            }
            let mut raw = [0; DESCRIPTOR_SIZE as usize];
            ram.read(
                self.descriptors + u64::from(index) * DESCRIPTOR_SIZE,
                &mut raw,
            )?;
            let [
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                a6,
                a7,
                l0,
                l1,
                l2,
                l3,
                f0,
                f1,
                n0,
                n1,
            ] = raw;
            let buffer = Buffer {
                address: u64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]),
                len: u32::from_le_bytes([l0, l1, l2, l3]),
            };
            let flags = u16::from_le_bytes([f0, f1]);

            if flags & DESCRIPTOR_INDIRECT != 0 {
                return Err(QueueError::Indirect);
            }
            ram.check(buffer.address, u64::from(buffer.len))?;
            if flags & DESCRIPTOR_WRITE != 0 {
                chain.writable.push(buffer);
            } else if chain.writable.parts.is_empty() {
                chain.readable.push(buffer);
            } else {
                return Err(QueueError::Order);
            }
            if chain.readable.len + chain.writable.len > u64::from(u32::MAX) {
                return Err(QueueError::TooLong);
            }
            if flags & DESCRIPTOR_NEXT == 0 {
                return Ok(chain);
            }
            index = u16::from_le_bytes([n0, n1]);
        }
        Err(QueueError::Loop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;

    #[test]
    fn a_chain_arrives_whole_and_comes_back() {
        let ram = Ram::new(0x10000);
        let mut driver = Driver::new(&ram, 0x1000, 8);
        let mut queue = driver.device_queue(&ram);
        ram.write(0x5000, b"hello ").unwrap();
        ram.write(0x6000, b"world").unwrap();
        driver.add(
            &ram,
            &[(0x5000, 6), (0x6000, 5)],
            &[(0x7000, 3), (0x7800, 8)],
        );

        let chain = queue.pop(&ram).unwrap().unwrap();
        assert_eq!((chain.readable.len(), chain.writable.len()), (11, 11));
        let mut out = [0; 7];
        chain.readable.read(&ram, 4, &mut out).unwrap();
        assert_eq!(&out, b"o world");
        chain.writable.write(&ram, 1, b"abcd").unwrap();
        assert_eq!(ram.bytes(0x7000, 3), b"\0ab");
        assert_eq!(ram.bytes(0x7800, 2), b"cd");
        assert!(chain.writable.write(&ram, 8, b"abcd").is_err());

        assert!(queue.complete(&ram, &chain, 5).unwrap());
        assert_eq!(driver.take_used(&ram), Some(5));
        assert_eq!(driver.take_used(&ram), None);
        assert!(queue.pop(&ram).unwrap().is_none());
    }

    #[test]
    fn a_returned_chain_is_seen_again() {
        let ram = Ram::new(0x10000);
        let mut driver = Driver::new(&ram, 0x1000, 4);
        let mut queue = driver.device_queue(&ram);
        driver.add(&ram, &[(0x5000, 1)], &[]);
        let chain = queue.pop(&ram).unwrap().unwrap();
        assert!(!chain.readable.is_empty() && chain.writable.is_empty());
        queue.put_back(chain.clone());
        assert_eq!(queue.pop(&ram).unwrap(), Some(chain));
    }

    #[test]
    fn interrupts_can_be_suppressed() {
        let ram = Ram::new(0x10000);
        let mut driver = Driver::new(&ram, 0x1000, 4);
        let mut queue = driver.device_queue(&ram);
        driver.add(&ram, &[(0x5000, 1)], &[]);
        driver.suppress_interrupts(&ram);
        let chain = queue.pop(&ram).unwrap().unwrap();
        assert!(!queue.complete(&ram, &chain, 0).unwrap());
    }

    #[test]
    fn hostile_chains_are_errors() {
        let one = |descriptor: (u64, u32, u16, u16)| {
            let ram = Ram::new(0x10000);
            let mut driver = Driver::new(&ram, 0x1000, 4);
            let mut queue = driver.device_queue(&ram);
            driver.raw_descriptor(&ram, 0, descriptor);
            driver.publish(&ram, 0);
            queue.pop(&ram).unwrap_err()
        };
        assert_eq!(one((0x5000, 1, DESCRIPTOR_NEXT, 0)), QueueError::Loop);
        assert_eq!(
            one((0x5000, 1, DESCRIPTOR_NEXT, 4)),
            QueueError::DescriptorIndex(4)
        );
        assert_eq!(
            one((0x5000, 1, DESCRIPTOR_INDIRECT, 0)),
            QueueError::Indirect
        );
        assert!(matches!(one((0xffff, 2, 0, 0)), QueueError::Address(_)));
        assert!(matches!(one((u64::MAX, 2, 0, 0)), QueueError::Address(_)));
    }

    #[test]
    fn the_rings_have_to_fit_to_the_last_byte() {
        const END: u64 = 0x1000;
        let ram = Ram::new(END as usize);
        let enable = |change: &dyn Fn(&mut Queue)| {
            let mut queue = Queue::new(16);
            queue.size = 8;
            (queue.descriptors, queue.available, queue.used) = (0, 0x200, 0x400);
            change(&mut queue);
            let result = queue.enable(&ram);
            assert_eq!(queue.is_ready(), result.is_ok());
            result
        };
        // Con ocho huecos, lo que ocupa cada anillo según el estándar.
        assert_eq!(enable(&|queue| queue.descriptors = END - 128), Ok(()));
        assert_eq!(enable(&|queue| queue.available = END - 20), Ok(()));
        assert_eq!(enable(&|queue| queue.used = END - 68), Ok(()));
        for beyond in [
            enable(&|queue| queue.descriptors = END - 112),
            enable(&|queue| queue.available = END - 18),
            enable(&|queue| queue.used = END - 64),
        ] {
            assert!(matches!(beyond, Err(QueueError::Address(_))), "{beyond:?}");
        }
        for (crooked, address) in [
            (enable(&|queue| queue.descriptors = 8), 8),
            (enable(&|queue| queue.available = 1), 1),
            (enable(&|queue| queue.used = 2), 2),
        ] {
            assert_eq!(crooked, Err(QueueError::Alignment(address)));
        }
        assert_eq!(enable(&|queue| queue.size = 16), Ok(()));
        for size in [0, 3, 12, 32, 1 << 31] {
            let refused = enable(&|queue| queue.size = size);
            assert_eq!(refused, Err(QueueError::Size(size)));
        }
    }

    #[test]
    fn a_chain_cannot_be_longer_than_its_length_can_tell() {
        const PART: u32 = 1 << 30;
        // Nadie la toca, así que no se llega a gastar.
        let ram = Ram::new(PART as usize);
        let pop = |last: u32| {
            let mut driver = Driver::new(&ram, 0x1000, 8);
            let mut queue = driver.device_queue(&ram);
            driver.add(&ram, &[(0, PART); 2], &[(0, PART), (0, last)]);
            queue.pop(&ram).map(|chain| {
                let chain = chain.unwrap();
                chain.readable.len() + chain.writable.len()
            })
        };
        assert_eq!(pop(PART - 1), Ok(u64::from(u32::MAX)));
        assert_eq!(pop(PART), Err(QueueError::TooLong));
    }

    #[test]
    fn available_index_cannot_run_ahead_of_the_queue() {
        let ram = Ram::new(0x10000);
        let driver = Driver::new(&ram, 0x1000, 4);
        let queue = driver.device_queue(&ram);
        ram.store_index(queue.available + 2, 5).unwrap();
        assert_eq!(queue.pending(&ram), Err(QueueError::TooManyAvailable(5)));
    }

    proptest! {
        /// Memoria y direcciones al azar: o error o una cadena que cabe entera en la memoria.
        #[test]
        fn random_memory_never_escapes(
            contents in prop::collection::vec(any::<u8>(), 2048),
            size in prop::sample::select(vec![1u32, 2, 4, 8, 16]),
            descriptors in 0u64..150, available in 0u64..1100, used in 0u64..550,
        ) {
            let ram = Ram::from_bytes(contents);
            let mut queue = Queue::new(16);
            queue.size = size;
            queue.descriptors = descriptors * 16;
            queue.available = available * 2;
            queue.used = used * 4;
            if queue.enable(&ram).is_ok() {
                for _ in 0..40 {
                    let Ok(Some(chain)) = queue.pop(&ram) else { break };
                    for part in chain.readable.parts.iter().chain(&chain.writable.parts) {
                        prop_assert!(part.address + u64::from(part.len) <= ram.size());
                    }
                    if queue.complete(&ram, &chain, 0).is_err() { break }
                }
            }
        }

        /// Descriptores casi válidos, para que las cadenas largas también se recorran.
        #[test]
        fn plausible_descriptors_never_escape(
            table in prop::collection::vec((0u64..0x11000, 0u32..0x2000, 0u16..8, 0u16..9), 8),
            heads in prop::collection::vec(0u16..9, 1..8),
        ) {
            let ram = Ram::new(0x10000);
            let mut driver = Driver::new(&ram, 0x1000, 8);
            let mut queue = driver.device_queue(&ram);
            for (index, descriptor) in table.into_iter().enumerate() {
                driver.raw_descriptor(&ram, index as u16, descriptor);
            }
            for head in &heads {
                driver.publish(&ram, *head);
            }
            while let Ok(Some(chain)) = queue.pop(&ram) {
                prop_assert!(chain.readable.parts.len() + chain.writable.parts.len() <= 8);
                let mut data = vec![0; chain.readable.len() as usize];
                chain.readable.read(&ram, 0, &mut data).unwrap();
            }
        }

        /// Los índices dan la vuelta a 16 bits sin perder ni repetir nada.
        #[test]
        fn requests_arrive_in_order(batches in prop::collection::vec(1usize..=8, 1..60)) {
            let ram = Ram::new(0x10000);
            let mut driver = Driver::new(&ram, 0x1000, 8);
            driver.start_near_wraparound(&ram);
            let mut queue = driver.device_queue(&ram);
            queue.next_available = u16::MAX - 20;
            queue.next_used = u16::MAX - 20;
            let mut sent = 0u32;
            let mut seen = 0u32;
            for batch in batches {
                for _ in 0..batch {
                    sent += 1;
                    driver.add(&ram, &[(0x5000, sent)], &[]);
                }
                while let Some(chain) = queue.pop(&ram).unwrap() {
                    seen += 1;
                    prop_assert_eq!(chain.readable.len(), u64::from(seen));
                    queue.complete(&ram, &chain, seen).unwrap();
                    prop_assert_eq!(driver.take_used(&ram), Some(seen));
                }
            }
            prop_assert_eq!(sent, seen);
        }
    }
}
