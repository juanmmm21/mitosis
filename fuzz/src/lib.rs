//! Un invitado hostil para los dispositivos: usa las colas como es debido o como le da la gana, y cambia la
//! memoria mientras se lee.

use arbitrary::Arbitrary;
use mt_devices::virtio::{Mmio, MmioState, QueueError, VirtioDevice};
use mt_devices::{BadAddress, GuestRam, Interest, Outward};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::net::sockopt::set_socket_send_buffer_size;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::os::unix::net::UnixStream;

/// Donde los datos no pisan ninguna cola.
pub const BUFFERS: u64 = 0x1_0000;
const RAM_SIZE: usize = 0x4_0000;
const QUEUE_SPACE: u64 = 0x3000;
/// Vueltas de sobra para mover todo lo que cabe en una entrada.
const MAX_ROUNDS: usize = 2000;

const DRIVER_FEATURES: u64 = 0x20;
const DRIVER_FEATURES_SELECT: u64 = 0x24;
const QUEUE_SELECT: u64 = 0x30;
const QUEUE_SIZE: u64 = 0x38;
const QUEUE_READY: u64 = 0x44;
const QUEUE_NOTIFY: u64 = 0x50;
const STATUS: u64 = 0x70;
const QUEUE_ADDRESSES: [u64; 3] = [0x80, 0x90, 0xa0];
const READY_STATUS: u32 = 0xf;

const NEXT: u16 = 1;
const WRITABLE: u16 = 2;

/// Un cambio que hace el invitado cuando el dispositivo ya ha leído algo.
#[derive(Arbitrary, Clone, Copy, Debug)]
pub struct Race {
    after: u8,
    place: u8,
    offset: u8,
    value: u16,
}

impl Race {
    /// Donde el dispositivo mira: los datos y las tres partes de cada cola. En otro sitio no notaría nada.
    fn address(self) -> u64 {
        let start = match self.place.checked_sub(0x80) {
            None => BUFFERS,
            Some(part) => ring_parts(usize::from(part) / 3 % 3)[usize::from(part) % 3],
        };
        start + u64::from(self.offset % 32) * 2
    }
}

#[derive(Debug)]
pub struct Ram {
    bytes: RefCell<Vec<u8>>,
    race: Cell<Option<Race>>,
}

impl Ram {
    fn new() -> Self {
        Self {
            bytes: RefCell::new(vec![0; RAM_SIZE]),
            race: Cell::new(None),
        }
    }

    /// Lo que no cabe no se escribe.
    pub fn put(&self, address: u64, data: &[u8]) {
        let _ = self.write(address, data);
    }

    /// Lo que ve el invitado; ceros si no cabe.
    pub fn get(&self, address: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        // Sin pasar por `read`: solo cuentan las lecturas del dispositivo.
        let _ = self.copy(address, &mut out);
        out
    }

    fn copy(&self, address: u64, out: &mut [u8]) -> Result<(), BadAddress> {
        self.check(address, out.len() as u64)?;
        let start = address as usize;
        out.copy_from_slice(&self.bytes.borrow()[start..start + out.len()]);
        Ok(())
    }

    fn step_race(&self) {
        if let Some(race) = self.race.take() {
            // Atender una petición son pocas lecturas: esperar a más sería no llegar nunca.
            match (race.after % 16).checked_sub(1) {
                Some(after) => self.race.set(Some(Race { after, ..race })),
                None => self.put(race.address(), &race.value.to_le_bytes()),
            }
        }
    }
}

impl GuestRam for Ram {
    fn size(&self) -> u64 {
        RAM_SIZE as u64
    }

    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), BadAddress> {
        self.copy(address, out)?;
        self.step_race();
        Ok(())
    }

    fn write(&self, address: u64, data: &[u8]) -> Result<(), BadAddress> {
        self.check(address, data.len() as u64)?;
        let start = address as usize;
        self.bytes.borrow_mut()[start..start + data.len()].copy_from_slice(data);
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

/// Lo que puede hacer el invitado con cualquier dispositivo.
#[derive(Arbitrary, Debug)]
pub enum Act {
    Read {
        offset: u16,
        len: u8,
    },
    Register {
        index: u8,
        value: u32,
    },
    Notify(u8),
    Memory {
        address: u32,
        data: Vec<u8>,
    },
    /// Una petición bien puesta en la cola, con los trozos que sean.
    Submit {
        queue: u8,
        parts: Vec<Part>,
        race: Option<Race>,
    },
    /// Descriptores enlazados como quiera, empezando por el primero.
    Tangle {
        queue: u8,
        links: Vec<Link>,
    },
    Restart,
}

#[derive(Arbitrary, Clone, Copy, Debug)]
pub struct Link {
    address: u32,
    len: u8,
    writable: bool,
    /// Si es el último, lo que diga de cuál va detrás no cuenta.
    is_last: bool,
    next: u8,
    /// Indicadores que nadie ha negociado.
    extra: Option<u8>,
}

#[derive(Arbitrary, Clone, Copy, Debug)]
pub struct Part {
    pub address: u32,
    pub len: u16,
    pub writable: bool,
}

/// Cambios en un estado guardado, como los haría un proceso tomado por el invitado.
#[derive(Arbitrary, Debug)]
pub struct Tampering {
    patches: Vec<(u16, u8)>,
}

impl Tampering {
    /// `None` si ya no se entiende. Sin cambios, tiene que quedar igual.
    pub fn apply<S: Serialize + DeserializeOwned>(&self, state: &S) -> Option<S> {
        let mut bytes = postcard::to_stdvec(state).expect("a state that cannot be written");
        for (at, value) in &self.patches {
            let len = bytes.len();
            bytes[usize::from(*at) % len] = *value;
        }
        let state = postcard::from_bytes(&bytes).ok();
        assert!(state.is_some() || !self.is_empty(), "unreadable state");
        state
    }

    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }

    /// Un estado propio y sin tocar siempre se acepta; uno retocado puede que no.
    pub fn judge<T, E: std::fmt::Debug>(&self, result: Result<T, E>) -> Option<T> {
        match result {
            Err(error) if self.is_empty() => panic!("own state refused: {error:?}"),
            result => result.ok(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Ring {
    size: u16,
    descriptor: u16,
    available: u16,
    used: u16,
}

/// Una máquina con un solo dispositivo.
#[derive(Debug)]
pub struct Guest<D> {
    pub ram: Ram,
    device: Mmio<D>,
    rings: Vec<Ring>,
}

impl<D: VirtioDevice> Guest<D> {
    pub fn new(device: D) -> Self {
        let sizes = device.queue_sizes();
        let ring = |size: &u16| Ring {
            size: *size,
            ..Ring::default()
        };
        let mut guest = Self {
            ram: Ram::new(),
            rings: sizes.iter().map(ring).collect(),
            device: Mmio::new(device),
        };
        guest.start().expect("a correct driver was refused");
        guest
    }

    /// Lo que hace un controlador de verdad al arrancar.
    fn start(&mut self) -> Result<(), QueueError> {
        self.set(STATUS, 0)?;
        self.set(DRIVER_FEATURES_SELECT, 1)?;
        self.set(DRIVER_FEATURES, 1)?;
        self.set(STATUS, READY_STATUS & !4)?;
        for queue in 0..self.rings.len() {
            let base = ring_base(queue);
            self.ram.put(base, &[0; QUEUE_SPACE as usize]);
            self.set(QUEUE_SELECT, queue as u32)?;
            let size = self.rings[queue].size;
            self.set(QUEUE_SIZE, u32::from(size))?;
            for (register, address) in QUEUE_ADDRESSES.into_iter().zip(ring_parts(queue)) {
                self.set(register, address as u32)?;
                self.set(register + 4, 0)?;
            }
            self.set(QUEUE_READY, 1)?;
            self.rings[queue] = Ring {
                size,
                ..Ring::default()
            };
        }
        self.set(STATUS, READY_STATUS)
    }

    fn set(&mut self, offset: u64, value: u32) -> Result<(), QueueError> {
        self.device
            .write(offset, &value.to_le_bytes(), &self.ram)
            .map(|_| ())
    }

    /// Un error para la máquina, así que ahí acaba todo.
    pub fn act(&mut self, act: Act) -> Result<(), QueueError> {
        match act {
            Act::Read { offset, len } => {
                self.device
                    .read(u64::from(offset), &mut vec![0; usize::from(len % 9)]);
                Ok(())
            }
            Act::Register { index, value } => self.set(u64::from(index) * 4, value),
            Act::Notify(queue) => self.notify(usize::from(queue)),
            Act::Memory { address, data } => {
                self.ram.put(u64::from(address) % RAM_SIZE as u64, &data);
                Ok(())
            }
            Act::Submit {
                queue,
                mut parts,
                race,
            } => {
                parts.sort_by_key(|part| part.writable);
                parts.iter_mut().for_each(|part| part.address %= 0x4_1000);
                self.submit(usize::from(queue), &parts, race)
            }
            Act::Tangle { queue, links } => {
                let queue = usize::from(queue) % self.rings.len();
                for (index, link) in links.iter().take(256).enumerate() {
                    let part = Part {
                        address: link.address % 0x4_1000,
                        len: link.len.into(),
                        writable: link.writable,
                    };
                    let next = few(link.next, links.len()) as u16;
                    let more = if link.is_last { 0 } else { NEXT };
                    let flags = more | u16::from(link.extra.unwrap_or(0));
                    self.describe(queue, index as u16, &part, flags, next);
                }
                self.publish(queue, 0)
            }
            Act::Restart => self.start(),
        }
    }

    pub fn notify(&mut self, queue: usize) -> Result<(), QueueError> {
        self.set(QUEUE_NOTIFY, queue as u32)
    }

    /// Pone una petición en la cola y avisa. Con `race`, la cambia mientras la atienden.
    pub fn submit(
        &mut self,
        queue: usize,
        parts: &[Part],
        race: Option<Race>,
    ) -> Result<(), QueueError> {
        let queue = queue % self.rings.len();
        let mut ring = self.rings[queue];
        let parts = &parts[..parts.len().min(usize::from(ring.size))];
        if parts.is_empty() {
            return Ok(());
        }
        let head = ring.descriptor % ring.size;
        for (position, part) in parts.iter().enumerate() {
            let index = ring.descriptor % ring.size;
            ring.descriptor = ring.descriptor.wrapping_add(1);
            let next = ring.descriptor % ring.size;
            let flags = if position + 1 < parts.len() { NEXT } else { 0 };
            self.describe(queue, index, part, flags, next);
        }
        self.rings[queue] = ring;
        self.ram.race.set(race);
        self.publish(queue, head)
    }

    fn describe(&self, queue: usize, index: u16, part: &Part, flags: u16, next: u16) {
        let [descriptors, _, _] = ring_parts(queue);
        let flags = flags | if part.writable { WRITABLE } else { 0 };
        let mut raw = [0; 16];
        raw[..8].copy_from_slice(&u64::from(part.address).to_le_bytes());
        raw[8..12].copy_from_slice(&u32::from(part.len).to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..].copy_from_slice(&next.to_le_bytes());
        self.ram.put(descriptors + u64::from(index) * 16, &raw);
    }

    fn publish(&mut self, queue: usize, head: u16) -> Result<(), QueueError> {
        let [_, available, _] = ring_parts(queue);
        let ring = &mut self.rings[queue];
        let slot = u64::from(ring.available % ring.size) * 2;
        self.ram.put(available + 4 + slot, &head.to_le_bytes());
        ring.available = ring.available.wrapping_add(1);
        self.ram.put(available + 2, &ring.available.to_le_bytes());
        self.notify(queue)
    }

    /// La siguiente petición terminada: su primer descriptor y lo escrito.
    pub fn take_used(&mut self, queue: usize) -> Option<(u32, u32)> {
        let [_, _, used] = ring_parts(queue);
        let ring = &mut self.rings[queue];
        if self.ram.get(used + 2, 2) == ring.used.to_le_bytes() {
            return None;
        }
        let slot = u64::from(ring.used % ring.size) * 8;
        ring.used = ring.used.wrapping_add(1);
        let element = self.ram.get(used + 4 + slot, 8);
        let (id, len) = element.split_at(4);
        let number = |bytes: &[u8]| {
            bytes
                .iter()
                .rev()
                .fold(0, |n, byte| n << 8 | u32::from(*byte))
        };
        Some((number(id), number(len)))
    }

    /// Dónde está el primer trozo de una petición.
    pub fn buffer(&self, queue: usize, id: u32) -> Option<u64> {
        let [descriptors, _, _] = ring_parts(queue);
        let raw = self.ram.get(descriptors + u64::from(id) * 16, 8);
        Some(u64::from_le_bytes(*raw.first_chunk()?))
    }

    /// Congela la máquina y sigue en un clon, con el dispositivo que haga `wake` a partir del viejo.
    /// `None` si el estado estaba retocado y no se ha aceptado.
    pub fn freeze(
        mut self,
        tampering: &Tampering,
        wake: impl FnOnce(D) -> Option<D>,
    ) -> Result<Option<Self>, QueueError> {
        self.device.drain(&self.ram)?;
        let state: Option<MmioState> = tampering.apply(&self.device.save());
        let (Some(state), Some(device)) = (state, wake(self.device.into_device())) else {
            return Ok(None);
        };
        let device = tampering.judge(Mmio::restore(device, state, &self.ram));
        Ok(device.map(|device| Self { device, ..self }))
    }
}

impl<D: Outward> Guest<D> {
    pub fn service(&mut self) -> Result<Interest, QueueError> {
        let ram = &self.ram;
        let (_, interest) = self
            .device
            .service(|device, queues| device.service(queues, ram))?;
        Ok(interest)
    }

    /// Si nadie hace nada, el hilo del dispositivo tiene que acabar durmiéndose.
    pub fn settle(&mut self) -> Result<(), QueueError> {
        for _ in 0..MAX_ROUNDS {
            if !self.service()?.is_due().expect("poll") {
                return Ok(());
            }
        }
        panic!("the device never goes to sleep");
    }
}

/// Elige entre `count`, casi siempre uno de los primeros: repetir con el mismo es lo que lleva lejos.
pub fn few(choice: u8, count: usize) -> usize {
    let count = if choice < 0xc0 { count.min(3) } else { count };
    usize::from(choice) % count.max(1)
}

fn ring_base(queue: usize) -> u64 {
    0x1000 + queue as u64 * QUEUE_SPACE
}

/// Descriptores, pedidas y terminadas. Caben 256 de cada.
fn ring_parts(queue: usize) -> [u64; 3] {
    let base = ring_base(queue);
    [base, base + 0x1000, base + 0x2000]
}

/// La punta de fuera y la del dispositivo, en la que cabe muy poco: así también se llega a llenar.
pub fn narrow_pair() -> (UnixStream, UnixStream) {
    let (ours, theirs) = UnixStream::pair().expect("socket");
    ours.set_nonblocking(true).expect("socket");
    set_socket_send_buffer_size(&theirs, 1).expect("socket");
    (ours, theirs)
}

/// Fichero sin nombre y solo en memoria.
pub fn blank_file() -> File {
    memfd_create("fuzz", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
        .expect("memfd")
        .into()
}
