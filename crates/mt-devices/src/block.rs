use crate::overlay::{BLOCK_SIZE, Overlay};
use crate::ram::GuestRam;
use crate::virtio::{Chain, Queue, QueueError, VirtioDevice};

const DEVICE_ID: u32 = 2;
const FEATURE_SEGMENT_MAX: u64 = 1 << 2;
const FEATURE_BLOCK_SIZE: u64 = 1 << 6;

const QUEUE_SIZE: u16 = 256;
const SECTOR_SIZE: u64 = 512;
const HEADER_SIZE: u64 = 16;
const SERIAL_SIZE: u64 = 20;
const SERIAL: &[u8] = b"mitosis";
/// Tope de una petición. Linux no pasa de 4 MiB, y mientras se atiende la vCPU está parada: sin
/// tope, un invitado podría pedir gigas y dejar al anfitrión sin forma de cortarle.
const MAX_REQUEST: u64 = 16 << 20;
const COPY_CHUNK: usize = 128 << 10;

const REQUEST_READ: u32 = 0;
const REQUEST_WRITE: u32 = 1;
const REQUEST_GET_ID: u32 = 8;
const STATUS_OK: u8 = 0;
const STATUS_IO_ERROR: u8 = 1;
const STATUS_UNSUPPORTED: u8 = 2;

/// virtio-blk sobre un [`Overlay`].
///
/// No ofrece `FLUSH`: la capa vive y muere con el proceso, así que no hay un corte de luz al que
/// sobrevivir y cada `fsync` del invitado sale gratis.
#[derive(Debug)]
pub struct Block {
    disk: Overlay,
    buffer: Vec<u8>,
}

impl Block {
    #[must_use]
    pub fn new(disk: Overlay) -> Self {
        Self {
            disk,
            buffer: vec![0; COPY_CHUNK],
        }
    }

    #[must_use]
    pub fn into_disk(self) -> Overlay {
        self.disk
    }

    /// Atiende una petición y devuelve los bytes escritos en ella.
    fn serve(&mut self, chain: &Chain, ram: &dyn GuestRam) -> Result<u32, QueueError> {
        let mut header = [0; HEADER_SIZE as usize];
        chain.readable.read(ram, 0, &mut header)?;
        let [t0, t1, t2, t3, _, _, _, _, s0, s1, s2, s3, s4, s5, s6, s7] = header;
        let kind = u32::from_le_bytes([t0, t1, t2, t3]);
        let sector = u64::from_le_bytes([s0, s1, s2, s3, s4, s5, s6, s7]);
        let status_at = chain
            .writable
            .len()
            .checked_sub(1)
            .ok_or(QueueError::Request("disk request without a status byte"))?;

        let (status, written) = match kind {
            REQUEST_READ => match self.read(chain, ram, sector, status_at)? {
                true => (STATUS_OK, status_at),
                false => (STATUS_IO_ERROR, 0),
            },
            REQUEST_WRITE => match self.write(chain, ram, sector)? {
                true => (STATUS_OK, 0),
                false => (STATUS_IO_ERROR, 0),
            },
            REQUEST_GET_ID if status_at >= SERIAL_SIZE => {
                let mut serial = [0; SERIAL_SIZE as usize];
                serial[..SERIAL.len()].copy_from_slice(SERIAL);
                chain.writable.write(ram, 0, &serial)?;
                (STATUS_OK, SERIAL_SIZE)
            }
            _ => (STATUS_UNSUPPORTED, 0),
        };
        chain.writable.write(ram, status_at, &[status])?;
        Ok(written as u32 + 1)
    }

    fn read(
        &mut self,
        chain: &Chain,
        ram: &dyn GuestRam,
        sector: u64,
        len: u64,
    ) -> Result<bool, QueueError> {
        let Some(start) = self.locate(sector, len) else {
            return Ok(false);
        };
        let mut done = 0;
        while done < len {
            let part = &mut self.buffer[..(len - done).min(COPY_CHUNK as u64) as usize];
            if self.disk.read_at(start + done, part).is_err() {
                return Ok(false);
            }
            chain.writable.write(ram, done, part)?;
            done += part.len() as u64;
        }
        Ok(true)
    }

    fn write(
        &mut self,
        chain: &Chain,
        ram: &dyn GuestRam,
        sector: u64,
    ) -> Result<bool, QueueError> {
        let len = chain.readable.len() - HEADER_SIZE;
        let Some(start) = self.locate(sector, len) else {
            return Ok(false);
        };
        let mut done = 0;
        while done < len {
            let part = &mut self.buffer[..(len - done).min(COPY_CHUNK as u64) as usize];
            chain.readable.read(ram, HEADER_SIZE + done, part)?;
            if self.disk.write_at(start + done, part).is_err() {
                return Ok(false);
            }
            done += part.len() as u64;
        }
        Ok(true)
    }

    /// Posición en el disco, si la petición cabe en él y son sectores enteros.
    fn locate(&self, sector: u64, len: u64) -> Option<u64> {
        let start = sector.checked_mul(SECTOR_SIZE)?;
        let end = start.checked_add(len)?;
        (len.is_multiple_of(SECTOR_SIZE) && len <= MAX_REQUEST && end <= self.disk.size())
            .then_some(start)
    }
}

impl VirtioDevice for Block {
    fn id(&self) -> u32 {
        DEVICE_ID
    }

    fn features(&self) -> u64 {
        FEATURE_SEGMENT_MAX | FEATURE_BLOCK_SIZE
    }

    fn queue_sizes(&self) -> &'static [u16] {
        &[QUEUE_SIZE]
    }

    fn config(&self) -> Vec<u8> {
        let mut config = vec![0; 24];
        config[..8].copy_from_slice(&(self.disk.size() / SECTOR_SIZE).to_le_bytes());
        // Dos descriptores de cada petición se van en la cabecera y el estado.
        config[12..16].copy_from_slice(&u32::from(QUEUE_SIZE - 2).to_le_bytes());
        // Con bloques de 4 KiB, Linux nunca pide un trozo de bloque y la capa no copia de más.
        config[20..24].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        config
    }

    fn notify(
        &mut self,
        _queue: usize,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<bool, QueueError> {
        let [queue] = queues else {
            return Err(QueueError::Request("the disk has exactly one queue"));
        };
        let mut interrupt = false;
        // Solo lo que ya hay: cada petición posterior trae su propio aviso. Si no, las demás vCPU podrían
        // tener a esta sirviéndoles sin fin.
        for _ in 0..queue.pending(ram)? {
            let Some(chain) = queue.pop(ram)? else { break };
            let written = self.serve(&chain, ram)?;
            interrupt |= queue.complete(ram, &chain, written)?;
        }
        Ok(interrupt)
    }

    fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError> {
        self.notify(0, queues, ram)
    }

    /// Lo escrito se queda: reiniciar el controlador no es cambiar de disco.
    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlankLayer;
    use crate::overlay::Image;
    use crate::ram::BadAddress;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;
    use std::cell::Cell;
    use std::io::Write;

    const HEADER: u64 = 0x4000;
    const DATA: u64 = 0x5000;
    const STATUS: u64 = 0x4800;

    fn device(blocks: usize) -> Block {
        let mut base = tempfile::tempfile().unwrap();
        base.write_all(&vec![b'b'; blocks * 4096]).unwrap();
        let image = Image::new(base).unwrap();
        Block::new(
            Overlay::new(
                image,
                BlankLayer::new(tempfile::tempfile().unwrap()).unwrap(),
            )
            .unwrap(),
        )
    }

    /// Lanza una petición y devuelve el estado y los bytes que dice haber escrito.
    fn request(block: &mut Block, ram: &Ram, kind: u32, sector: u64, len: u32) -> (u8, u32) {
        let mut driver = Driver::new(ram, 0x1000, 8);
        let mut queue = driver.device_queue(ram);
        ram.write(HEADER, &kind.to_le_bytes()).unwrap();
        ram.write(HEADER + 8, &sector.to_le_bytes()).unwrap();
        ram.write(STATUS, &[0xff]).unwrap();
        if kind == REQUEST_WRITE {
            driver.add(ram, &[(HEADER, 16), (DATA, len)], &[(STATUS, 1)]);
        } else {
            driver.add(ram, &[(HEADER, 16)], &[(DATA, len), (STATUS, 1)]);
        }
        assert!(
            block
                .notify(0, std::slice::from_mut(&mut queue), ram)
                .unwrap()
        );
        (ram.bytes(STATUS, 1)[0], driver.take_used(ram).unwrap())
    }

    /// Una memoria en la que, por cada petición atendida, otra vCPU ya ha puesto una más.
    struct Insistent {
        ram: Ram,
        available: u64,
        used: u64,
        answered: Cell<u32>,
    }

    impl GuestRam for Insistent {
        fn size(&self) -> u64 {
            self.ram.size()
        }
        fn read(&self, address: u64, out: &mut [u8]) -> Result<(), BadAddress> {
            self.ram.read(address, out)
        }
        fn write(&self, address: u64, data: &[u8]) -> Result<(), BadAddress> {
            self.ram.write(address, data)
        }
        fn load_index(&self, address: u64) -> Result<u16, BadAddress> {
            self.ram.load_index(address)
        }
        fn store_index(&self, address: u64, value: u16) -> Result<(), BadAddress> {
            if address == self.used + 2 {
                self.answered.set(self.answered.get() + 1);
                assert!(self.answered.get() < 100, "it never lets go");
                let next = self.ram.load_index(self.available + 2)?.wrapping_add(1);
                self.ram.store_index(self.available + 2, next)?;
            }
            self.ram.store_index(address, value)
        }
    }

    #[test]
    fn a_notice_only_serves_what_was_there_when_it_came() {
        let ram = Ram::new(0x10000);
        let mut driver = Driver::new(&ram, 0x1000, 8);
        let mut queue = driver.device_queue(&ram);
        ram.write(HEADER, &REQUEST_GET_ID.to_le_bytes()).unwrap();
        for _ in 0..2 {
            driver.add(&ram, &[(HEADER, 16)], &[(DATA, 20), (STATUS, 1)]);
        }
        let ram = Insistent {
            available: driver.available(),
            used: driver.used(),
            answered: Cell::new(0),
            ram,
        };
        let mut block = device(1);
        block
            .notify(0, std::slice::from_mut(&mut queue), &ram)
            .unwrap();
        assert_eq!(ram.answered.get(), 2);
        assert_eq!(queue.pending(&ram), Ok(2));
    }

    #[test]
    fn reads_the_base_and_its_own_writes() {
        let ram = Ram::new(0x10000);
        let mut block = device(4);
        assert_eq!(request(&mut block, &ram, REQUEST_READ, 8, 4096), (0, 4097));
        assert_eq!(ram.bytes(DATA, 4096), [b'b'; 4096]);
        ram.write(DATA, &[b'w'; 512]).unwrap();
        assert_eq!(request(&mut block, &ram, REQUEST_WRITE, 9, 512), (0, 1));
        assert_eq!(request(&mut block, &ram, REQUEST_READ, 8, 4096), (0, 4097));
        assert_eq!(ram.bytes(DATA, 512), [b'b'; 512]);
        assert_eq!(ram.bytes(DATA + 512, 512), [b'w'; 512]);
        assert_eq!(ram.bytes(DATA + 1024, 512), [b'b'; 512]);
    }

    #[test]
    fn a_long_request_is_copied_in_order() {
        // Tres trozos de copia, el último a medias, y en un sitio que no es el principio.
        let len = 2 * COPY_CHUNK + 4096;
        let ram = Ram::new(0x10_0000);
        let mut block = device(100);
        let data: Vec<u8> = (0..len).map(|index| (index / 512 % 251) as u8).collect();
        ram.write(DATA, &data).unwrap();
        let result = request(&mut block, &ram, REQUEST_WRITE, 8, len as u32);
        assert_eq!(result, (STATUS_OK, 1));
        ram.write(DATA, &vec![0; len]).unwrap();
        let result = request(&mut block, &ram, REQUEST_READ, 8, len as u32);
        assert_eq!(result, (STATUS_OK, len as u32 + 1));
        assert!(ram.bytes(DATA, len) == data);
        // Ni un sector antes ni uno después.
        for sector in [0, 8 + len as u64 / SECTOR_SIZE] {
            request(&mut block, &ram, REQUEST_READ, sector, 4096);
            assert_eq!(ram.bytes(DATA, 4096), [b'b'; 4096], "{sector}");
        }
    }

    #[test]
    fn a_request_larger_than_the_limit_is_refused() {
        let blocks = MAX_REQUEST as usize / 4096 + 1;
        let ram = Ram::new(2 * MAX_REQUEST as usize);
        let mut block = device(blocks);
        let limit = MAX_REQUEST as u32;
        let result = request(&mut block, &ram, REQUEST_READ, 0, limit);
        assert_eq!(result, (STATUS_OK, limit + 1));
        let result = request(&mut block, &ram, REQUEST_READ, 0, limit + 512);
        assert_eq!(result, (STATUS_IO_ERROR, 1));
    }

    #[test]
    fn it_introduces_itself_as_the_disk_it_is() {
        let block = device(3);
        assert_eq!(block.id(), 2);
        // Tope de trozos por petición (bit 2) y tamaño de bloque (bit 6). FLUSH, no.
        assert_eq!(block.features(), 0b100_0100);
        assert_eq!(block.queue_sizes(), [256]);
        let config = block.config();
        assert_eq!(config.len(), 24);
        assert_eq!(config[..8], 24u64.to_le_bytes(), "sectors");
        assert_eq!(config[12..16], 254u32.to_le_bytes(), "parts");
        assert_eq!(config[20..], 4096u32.to_le_bytes(), "block size");
    }

    #[test]
    fn before_freezing_it_serves_what_was_left() {
        let ram = Ram::new(0x10000);
        let mut driver = Driver::new(&ram, 0x1000, 8);
        let mut queue = driver.device_queue(&ram);
        let mut block = device(1);
        assert_eq!(
            block.drain(std::slice::from_mut(&mut queue), &ram),
            Ok(false)
        );
        ram.write(HEADER, &REQUEST_GET_ID.to_le_bytes()).unwrap();
        driver.add(&ram, &[(HEADER, 16)], &[(DATA, 20), (STATUS, 1)]);
        assert_eq!(
            block.drain(std::slice::from_mut(&mut queue), &ram),
            Ok(true)
        );
        assert_eq!(driver.take_used(&ram), Some(21));
    }

    #[test]
    fn impossible_requests_fail_without_stopping_the_machine() {
        let ram = Ram::new(0x10000);
        let mut block = device(1);
        for (kind, sector, len, status) in [
            (REQUEST_READ, 8, 512, STATUS_IO_ERROR),
            (REQUEST_READ, 7, 1024, STATUS_IO_ERROR),
            (REQUEST_WRITE, u64::MAX, 512, STATUS_IO_ERROR),
            (REQUEST_WRITE, 0, 100, STATUS_IO_ERROR),
            (REQUEST_GET_ID, 0, 5, STATUS_UNSUPPORTED),
            (99, 0, 512, STATUS_UNSUPPORTED),
        ] {
            let result = request(&mut block, &ram, kind, sector, len);
            assert_eq!(result, (status, 1), "{kind} {sector} {len}");
        }
        assert_eq!(request(&mut block, &ram, REQUEST_GET_ID, 0, 20), (0, 21));
        assert_eq!(ram.bytes(DATA, 7), b"mitosis");
    }

    #[test]
    fn requests_without_header_or_status_are_errors() {
        let ram = Ram::new(0x10000);
        for (readable, writable) in [
            (&[(HEADER, 15)][..], &[(STATUS, 1)][..]),
            (&[(HEADER, 16)], &[]),
        ] {
            let mut driver = Driver::new(&ram, 0x1000, 8);
            let mut queue = driver.device_queue(&ram);
            driver.add(&ram, readable, writable);
            let result = device(1).notify(0, std::slice::from_mut(&mut queue), &ram);
            assert!(matches!(result, Err(QueueError::Request(_))));
        }
    }

    proptest! {
        #[test]
        fn any_request_is_harmless(
            header in any::<[u8; 16]>(), kind in 0u32..10, sector in 0u64..64,
            use_random_header in any::<bool>(),
            readable in prop::collection::vec((0u64..0x10000, 0u32..9000), 0..3),
            writable in prop::collection::vec((0u64..0x10000, 0u32..9000), 0..3),
        ) {
            let ram = Ram::new(0x10000);
            let mut driver = Driver::new(&ram, 0x1000, 8);
            let mut queue = driver.device_queue(&ram);
            ram.write(HEADER, &header).unwrap();
            if !use_random_header {
                ram.write(HEADER, &kind.to_le_bytes()).unwrap();
                ram.write(HEADER + 8, &sector.to_le_bytes()).unwrap();
            }
            let mut all = vec![(HEADER, 16)];
            all.extend(readable);
            driver.add(&ram, &all, &writable);
            let _ = device(8).notify(0, std::slice::from_mut(&mut queue), &ram);
        }
    }
}
