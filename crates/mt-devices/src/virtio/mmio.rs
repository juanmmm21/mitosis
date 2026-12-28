use super::{FEATURE_VERSION_1, Queue, QueueError};
use crate::ram::GuestRam;
use serde::{Deserialize, Serialize};

const MAGIC: u32 = u32::from_le_bytes(*b"virt");
const VERSION: u32 = 2;
const VENDOR: u32 = u32::from_le_bytes(*b"mtss");

const STATUS_FEATURES_OK: u32 = 8;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_MASK: u32 = 0xff;
const INTERRUPT_USED_BUFFER: u32 = 1;

mod register {
    pub const MAGIC: u64 = 0x00;
    pub const VERSION: u64 = 0x04;
    pub const DEVICE_ID: u64 = 0x08;
    pub const VENDOR_ID: u64 = 0x0c;
    pub const DEVICE_FEATURES: u64 = 0x10;
    pub const DEVICE_FEATURES_SELECT: u64 = 0x14;
    pub const DRIVER_FEATURES: u64 = 0x20;
    pub const DRIVER_FEATURES_SELECT: u64 = 0x24;
    pub const QUEUE_SELECT: u64 = 0x30;
    pub const QUEUE_SIZE_MAX: u64 = 0x34;
    pub const QUEUE_SIZE: u64 = 0x38;
    pub const QUEUE_READY: u64 = 0x44;
    pub const QUEUE_NOTIFY: u64 = 0x50;
    pub const INTERRUPT_STATUS: u64 = 0x60;
    pub const INTERRUPT_ACK: u64 = 0x64;
    pub const STATUS: u64 = 0x70;
    pub const QUEUE_DESCRIPTORS: u64 = 0x80;
    pub const QUEUE_AVAILABLE: u64 = 0x90;
    pub const QUEUE_USED: u64 = 0xa0;
    pub const SHARED_MEMORY: std::ops::RangeInclusive<u64> = 0xb0..=0xbc;
    pub const CONFIG: u64 = 0x100;
}

/// Lo que distingue a un dispositivo virtio de otro.
pub trait VirtioDevice {
    /// Identificador de la especificación (2 es disco, 19 es vsock).
    fn id(&self) -> u32;
    /// Funciones que ofrece, aparte de [`FEATURE_VERSION_1`].
    fn features(&self) -> u64;
    /// Tamaño máximo de cada cola, potencias de dos.
    fn queue_sizes(&self) -> &'static [u16];
    /// Espacio de configuración propio; lo que quede más allá se lee como ceros.
    fn config(&self) -> Vec<u8>;
    /// El controlador avisa de que hay trabajo en `queue`. Devuelve si hay que interrumpirle.
    fn notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<bool, QueueError>;
    /// Deja acabado lo que el controlador ya haya pedido, antes de congelar la máquina. Devuelve si
    /// hay que interrumpirle.
    fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError>;
    fn reset(&mut self);
}

/// Un dispositivo detrás de su página de registros.
#[derive(Debug)]
pub struct Mmio<D> {
    device: D,
    state: MmioState,
}

/// Lo que el invitado ha dejado puesto en los registros y las colas, sin lo propio del dispositivo.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MmioState {
    queues: Vec<Queue>,
    device_features_select: u32,
    driver_features_select: u32,
    driver_features: u64,
    queue_select: u32,
    interrupt_status: u32,
    status: u32,
}

impl<D: VirtioDevice> Mmio<D> {
    /// Bytes de espacio físico que ocupa.
    pub const SIZE: u64 = 0x1000;

    pub fn new(device: D) -> Self {
        let queues = device.queue_sizes().iter().copied().map(Queue::new);
        let state = MmioState {
            queues: queues.collect(),
            device_features_select: 0,
            driver_features_select: 0,
            driver_features: 0,
            queue_select: 0,
            interrupt_status: 0,
            status: 0,
        };
        Self { device, state }
    }

    /// Pone `device` donde estaba el que dejó `state`. Se comprueba como si lo mandase el invitado,
    /// porque puede venir de un proceso que él haya tomado.
    pub fn restore(device: D, state: MmioState, ram: &dyn GuestRam) -> Result<Self, QueueError> {
        let mmio = Self { device, state };
        let sizes = mmio.state.queues.iter().map(|queue| &queue.max_size);
        let fits = sizes.eq(mmio.device.queue_sizes())
            && (mmio.state.status & STATUS_FEATURES_OK == 0 || mmio.accepts_features());
        if !fits {
            return Err(QueueError::ForeignState);
        }
        for queue in mmio.state.queues.iter().filter(|queue| queue.ready) {
            queue.check(ram)?;
        }
        Ok(mmio)
    }

    #[must_use]
    pub fn save(&self) -> MmioState {
        self.state.clone()
    }

    #[must_use]
    pub fn device(&self) -> &D {
        &self.device
    }

    #[must_use]
    pub fn into_device(self) -> D {
        self.device
    }

    /// Vacía las colas para congelar. Devuelve `true` si hay que lanzar la interrupción.
    pub fn drain(&mut self, ram: &dyn GuestRam) -> Result<bool, QueueError> {
        let (interrupt, ()) =
            self.service(|device, queues| Ok((device.drain(queues, ram)?, ())))?;
        Ok(interrupt)
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if let Some(start) = offset.checked_sub(register::CONFIG) {
            let config = self.device.config();
            let start = usize::try_from(start).unwrap_or(usize::MAX);
            for (out, byte) in data.iter_mut().zip(config.iter().skip(start)) {
                *out = *byte;
            }
        } else if data.len() == 4 {
            data.copy_from_slice(&self.read_register(offset).to_le_bytes());
        }
    }

    /// Escribe un registro. Devuelve `true` si hay que lanzar la interrupción.
    pub fn write(
        &mut self,
        offset: u64,
        data: &[u8],
        ram: &dyn GuestRam,
    ) -> Result<bool, QueueError> {
        // Los registros son de 32 bits, y ningún dispositivo de aquí tiene configuración escribible.
        match <[u8; 4]>::try_from(data) {
            Ok(value) if offset < register::CONFIG => {
                self.write_register(offset, u32::from_le_bytes(value), ram)
            }
            _ => Ok(false),
        }
    }

    /// Trabajo que no empieza en el invitado. No hace nada si el controlador aún no está listo.
    pub fn service<T: Default>(
        &mut self,
        work: impl FnOnce(&mut D, &mut [Queue]) -> Result<(bool, T), QueueError>,
    ) -> Result<(bool, T), QueueError> {
        if self.state.status & STATUS_DRIVER_OK == 0 {
            return Ok((false, T::default()));
        }
        let (interrupt, value) = work(&mut self.device, &mut self.state.queues)?;
        Ok((self.raise(interrupt), value))
    }

    fn raise(&mut self, interrupt: bool) -> bool {
        if interrupt {
            self.state.interrupt_status |= INTERRUPT_USED_BUFFER;
        }
        interrupt
    }

    fn offered(&self) -> u64 {
        self.device.features() | FEATURE_VERSION_1
    }

    fn accepts_features(&self) -> bool {
        self.state.driver_features & FEATURE_VERSION_1 != 0
            && self.state.driver_features & !self.offered() == 0
    }

    fn selected(&self) -> Option<&Queue> {
        self.state.queues.get(self.state.queue_select as usize)
    }

    fn read_register(&self, offset: u64) -> u32 {
        match offset {
            register::MAGIC => MAGIC,
            register::VERSION => VERSION,
            register::DEVICE_ID => self.device.id(),
            register::VENDOR_ID => VENDOR,
            register::DEVICE_FEATURES => match self.state.device_features_select {
                0 => self.offered() as u32,
                1 => (self.offered() >> 32) as u32,
                _ => 0,
            },
            register::QUEUE_SIZE_MAX => self.selected().map_or(0, |q| u32::from(q.max_size)),
            register::QUEUE_READY => self.selected().map_or(0, |q| u32::from(q.ready)),
            register::INTERRUPT_STATUS => self.state.interrupt_status,
            register::STATUS => self.state.status,
            // Longitud -1: la forma de decir que no hay regiones de memoria compartida.
            offset if register::SHARED_MEMORY.contains(&offset) => u32::MAX,
            _ => 0,
        }
    }

    fn write_register(
        &mut self,
        offset: u64,
        value: u32,
        ram: &dyn GuestRam,
    ) -> Result<bool, QueueError> {
        match offset {
            register::DEVICE_FEATURES_SELECT => self.state.device_features_select = value,
            register::DRIVER_FEATURES_SELECT => self.state.driver_features_select = value,
            register::DRIVER_FEATURES if self.state.status & STATUS_FEATURES_OK == 0 => {
                match self.state.driver_features_select {
                    0 => set_low(&mut self.state.driver_features, value),
                    1 => set_high(&mut self.state.driver_features, value),
                    _ => {}
                }
            }
            register::QUEUE_SELECT => self.state.queue_select = value,
            register::QUEUE_NOTIFY if self.state.status & STATUS_DRIVER_OK != 0 => {
                let queue = value as usize;
                if self.state.queues.get(queue).is_some_and(Queue::is_ready) {
                    let interrupt = self.device.notify(queue, &mut self.state.queues, ram)?;
                    return Ok(self.raise(interrupt));
                }
            }
            register::INTERRUPT_ACK => self.state.interrupt_status &= !value,
            register::STATUS => self.write_status(value),
            _ => self.write_queue(offset, value, ram)?,
        }
        Ok(false)
    }

    fn write_status(&mut self, value: u32) {
        if value == 0 {
            self.device.reset();
            for queue in &mut self.state.queues {
                queue.reset();
            }
            self.state.driver_features = 0;
            self.state.interrupt_status = 0;
            self.state.status = 0;
            return;
        }
        let mut status = value & STATUS_MASK;
        if !self.accepts_features() {
            // Es como se le dice que no: el controlador relee el estado y ve que falta el bit.
            status &= !(STATUS_FEATURES_OK | STATUS_DRIVER_OK);
        }
        self.state.status = status;
    }

    fn write_queue(
        &mut self,
        offset: u64,
        value: u32,
        ram: &dyn GuestRam,
    ) -> Result<(), QueueError> {
        let Some(queue) = self.state.queues.get_mut(self.state.queue_select as usize) else {
            return Ok(());
        };
        if offset == register::QUEUE_READY {
            if value == 0 {
                queue.reset();
            } else if !queue.ready {
                queue.enable(ram)?;
            }
            return Ok(());
        }
        // Una cola en marcha no se mueve: sus direcciones ya están validadas.
        if queue.ready {
            return Ok(());
        }
        match offset {
            register::QUEUE_SIZE => queue.size = value,
            register::QUEUE_DESCRIPTORS => set_low(&mut queue.descriptors, value),
            register::QUEUE_AVAILABLE => set_low(&mut queue.available, value),
            register::QUEUE_USED => set_low(&mut queue.used, value),
            _ => match offset.checked_sub(4) {
                Some(register::QUEUE_DESCRIPTORS) => set_high(&mut queue.descriptors, value),
                Some(register::QUEUE_AVAILABLE) => set_high(&mut queue.available, value),
                Some(register::QUEUE_USED) => set_high(&mut queue.used, value),
                _ => {}
            },
        }
        Ok(())
    }
}

fn set_low(target: &mut u64, value: u32) {
    *target = (*target & !u64::from(u32::MAX)) | u64::from(value);
}

fn set_high(target: &mut u64, value: u32) {
    *target = (*target & u64::from(u32::MAX)) | (u64::from(value) << 32);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;

    /// Devuelve en mayúsculas lo que recibe.
    #[derive(Default)]
    struct Shout {
        resets: u32,
    }

    impl VirtioDevice for Shout {
        fn id(&self) -> u32 {
            42
        }
        fn features(&self) -> u64 {
            1 << 5
        }
        fn queue_sizes(&self) -> &'static [u16] {
            &[8, 4]
        }
        fn config(&self) -> Vec<u8> {
            vec![1, 2, 3, 4, 5, 6]
        }
        fn notify(
            &mut self,
            queue: usize,
            queues: &mut [Queue],
            ram: &dyn GuestRam,
        ) -> Result<bool, QueueError> {
            let mut interrupt = false;
            while let Some(chain) = queues[queue].pop(ram)? {
                let len = chain.readable.len().min(chain.writable.len()).min(4096);
                let mut data = vec![0; len as usize];
                chain.readable.read(ram, 0, &mut data)?;
                data.make_ascii_uppercase();
                chain.writable.write(ram, 0, &data)?;
                interrupt |= queues[queue].complete(ram, &chain, len as u32)?;
            }
            Ok(interrupt)
        }
        fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError> {
            Ok(self.notify(0, queues, ram)? | self.notify(1, queues, ram)?)
        }
        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    fn get(mmio: &Mmio<Shout>, offset: u64) -> u32 {
        let mut out = [0xff; 4];
        mmio.read(offset, &mut out);
        u32::from_le_bytes(out)
    }

    fn set(mmio: &mut Mmio<Shout>, ram: &Ram, offset: u64, value: u32) -> bool {
        mmio.write(offset, &value.to_le_bytes(), ram).unwrap()
    }

    fn negotiate(mmio: &mut Mmio<Shout>, ram: &Ram, low: u32, high: u32) -> bool {
        set(mmio, ram, register::STATUS, 0);
        set(mmio, ram, register::STATUS, 3);
        for (select, value) in [(0, low), (1, high)] {
            set(mmio, ram, register::DRIVER_FEATURES_SELECT, select);
            set(mmio, ram, register::DRIVER_FEATURES, value);
        }
        set(mmio, ram, register::STATUS, 3 | STATUS_FEATURES_OK);
        get(mmio, register::STATUS) & STATUS_FEATURES_OK != 0
    }

    /// Configura la cola 1 y devuelve el lado del invitado.
    fn second_queue(mmio: &mut Mmio<Shout>, ram: &Ram) -> Driver {
        let driver = Driver::new(ram, 0x1000, 4);
        set(mmio, ram, register::QUEUE_SELECT, 1);
        set(mmio, ram, register::QUEUE_SIZE, 4);
        for (offset, address) in [
            (register::QUEUE_DESCRIPTORS, driver.base),
            (register::QUEUE_AVAILABLE, driver.available()),
            (register::QUEUE_USED, driver.used()),
        ] {
            set(mmio, ram, offset, address as u32);
            set(mmio, ram, offset + 4, 0);
        }
        set(mmio, ram, register::QUEUE_READY, 1);
        driver
    }

    #[test]
    fn a_driver_can_set_it_up_and_use_it() {
        let ram = Ram::new(0x10000);
        let mut mmio = Mmio::new(Shout::default());
        assert_eq!(get(&mmio, 0), 0x7472_6976);
        assert_eq!((get(&mmio, 4), get(&mmio, 8)), (2, 42));
        set(&mut mmio, &ram, register::DEVICE_FEATURES_SELECT, 1);
        assert_eq!(get(&mmio, register::DEVICE_FEATURES), 1);

        assert!(negotiate(&mut mmio, &ram, 1 << 5, 1));
        let mut driver = second_queue(&mut mmio, &ram);
        assert_eq!(get(&mmio, register::QUEUE_SIZE_MAX), 4);
        assert_eq!(get(&mmio, register::QUEUE_READY), 1);

        ram.write(0x5000, b"hi").unwrap();
        driver.add(&ram, &[(0x5000, 2)], &[(0x6000, 2)]);
        assert!(
            !set(&mut mmio, &ram, register::QUEUE_NOTIFY, 1),
            "not ready yet"
        );
        set(&mut mmio, &ram, register::STATUS, 0xf);
        assert!(set(&mut mmio, &ram, register::QUEUE_NOTIFY, 1));
        assert_eq!(ram.bytes(0x6000, 2), b"HI");
        assert_eq!(driver.take_used(&ram), Some(2));
        assert_eq!(get(&mmio, register::INTERRUPT_STATUS), 1);
        set(&mut mmio, &ram, register::INTERRUPT_ACK, 1);
        assert_eq!(get(&mmio, register::INTERRUPT_STATUS), 0);

        set(&mut mmio, &ram, register::STATUS, 0);
        assert_eq!(get(&mmio, register::QUEUE_READY), 0);
        assert_eq!(mmio.device.resets, 2);
    }

    #[test]
    fn it_tells_a_driver_what_it_is() {
        let ram = Ram::new(0x1000);
        let mut mmio = Mmio::new(Shout::default());
        assert_eq!(get(&mmio, register::VENDOR_ID), VENDOR);
        for (select, features) in [(0, 1 << 5), (1, 1), (2, 0)] {
            set(&mut mmio, &ram, register::DEVICE_FEATURES_SELECT, select);
            assert_eq!(get(&mmio, register::DEVICE_FEATURES), features);
        }
        // Sin memoria compartida, su longitud es -1; lo que no existe se lee como cero.
        for offset in register::SHARED_MEMORY.step_by(4) {
            assert_eq!(get(&mmio, offset), u32::MAX);
        }
        assert_eq!(get(&mmio, 0x18), 0);
    }

    #[test]
    fn what_was_agreed_cannot_be_changed_later() {
        let ram = Ram::new(0x1000);
        let mut mmio = Mmio::new(Shout::default());
        assert!(negotiate(&mut mmio, &ram, 1 << 5, 1));
        for (select, value) in [(0, 1 << 6), (1, 0)] {
            set(&mut mmio, &ram, register::DRIVER_FEATURES_SELECT, select);
            set(&mut mmio, &ram, register::DRIVER_FEATURES, value);
        }
        assert_eq!(mmio.state.driver_features, 1 << 32 | 1 << 5);
    }

    #[test]
    fn each_half_of_an_address_goes_to_its_place() {
        let ram = Ram::new(0x1000);
        let mut mmio = Mmio::new(Shout::default());
        for (offset, address) in [
            (register::QUEUE_DESCRIPTORS, 0x1111_2222_3333_4444u64),
            (register::QUEUE_AVAILABLE, 0x5555_6666_7777_8888),
            (register::QUEUE_USED, 0x9999_aaaa_bbbb_cccc),
        ] {
            // La mitad baja, dos veces: la segunda sustituye a la primera.
            set(&mut mmio, &ram, offset, u32::MAX);
            set(&mut mmio, &ram, offset + 4, (address >> 32) as u32);
            set(&mut mmio, &ram, offset, address as u32);
        }
        let queue = &mmio.state.queues[0];
        assert_eq!(
            (queue.descriptors, queue.available, queue.used),
            (
                0x1111_2222_3333_4444,
                0x5555_6666_7777_8888,
                0x9999_aaaa_bbbb_cccc
            )
        );
    }

    #[test]
    fn nothing_moves_until_the_driver_is_ready() {
        let ram = Ram::new(0x1_0000);
        let mut mmio = Mmio::new(Shout::default());
        negotiate(&mut mmio, &ram, 0, 1);
        second_queue(&mut mmio, &ram);
        let mut calls = 0;
        let mut service = |mmio: &mut Mmio<Shout>| {
            mmio.service(|_, _| {
                calls += 1;
                Ok((true, calls))
            })
        };
        assert_eq!(service(&mut mmio), Ok((false, 0)));
        set(&mut mmio, &ram, register::STATUS, 0xf);
        assert_eq!(service(&mut mmio), Ok((true, 1)));
        // Un aviso de una cola sin configurar, o que no existe.
        for queue in [0, 2, u32::MAX] {
            assert!(!set(&mut mmio, &ram, register::QUEUE_NOTIFY, queue));
        }
    }

    #[test]
    fn unknown_or_missing_features_are_refused() {
        let ram = Ram::new(0x1000);
        let mut mmio = Mmio::new(Shout::default());
        assert!(!negotiate(&mut mmio, &ram, 1 << 6, 1));
        assert!(!negotiate(&mut mmio, &ram, 1 << 5, 0));
        set(&mut mmio, &ram, register::STATUS, 0xf);
        assert_eq!(get(&mmio, register::STATUS) & STATUS_DRIVER_OK, 0);
        assert!(negotiate(&mut mmio, &ram, 0, 1));
    }

    #[test]
    fn queues_outside_memory_are_refused() {
        let ram = Ram::new(0x1000);
        let mut mmio = Mmio::new(Shout::default());
        set(&mut mmio, &ram, register::QUEUE_SIZE, 8);
        set(&mut mmio, &ram, register::QUEUE_DESCRIPTORS + 4, 1);
        let one = 1u32.to_le_bytes();
        assert!(mmio.write(register::QUEUE_READY, &one, &ram).is_err());
        assert_eq!(get(&mmio, register::QUEUE_READY), 0);
    }

    #[test]
    fn config_reads_stop_at_its_end() {
        let mmio = Mmio::new(Shout::default());
        let mut out = [0xff; 4];
        mmio.read(register::CONFIG + 4, &mut out);
        assert_eq!(out, [5, 6, 0, 0]);
        mmio.read(u64::MAX, &mut out);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn a_restored_device_goes_on_where_the_drained_one_was() {
        let ram = Ram::new(0x10000);
        let mut mmio = Mmio::new(Shout::default());
        negotiate(&mut mmio, &ram, 0, 1);
        let mut driver = second_queue(&mut mmio, &ram);
        set(&mut mmio, &ram, register::STATUS, 0xf);
        ram.write(0x5000, b"hi").unwrap();
        // Puesta en la cola y sin avisar: es lo que queda si la máquina se para justo entonces.
        driver.add(&ram, &[(0x5000, 2)], &[(0x6000, 2)]);
        assert!(mmio.drain(&ram).unwrap());
        assert_eq!(driver.take_used(&ram), Some(2));

        let mut mmio = Mmio::restore(Shout::default(), mmio.save(), &ram).unwrap();
        assert_eq!(get(&mmio, register::INTERRUPT_STATUS), 1);
        assert!(!set(&mut mmio, &ram, register::QUEUE_NOTIFY, 1), "twice");
        ram.write(0x5000, b"yo").unwrap();
        driver.add(&ram, &[(0x5000, 2)], &[(0x6000, 2)]);
        assert!(set(&mut mmio, &ram, register::QUEUE_NOTIFY, 1));
        assert_eq!(ram.bytes(0x6000, 2), b"YO");
        assert_eq!(driver.take_used(&ram), Some(2));
    }

    #[test]
    fn saved_state_that_does_not_fit_is_refused() {
        let ram = Ram::new(0x10000);
        let mut mmio = Mmio::new(Shout::default());
        negotiate(&mut mmio, &ram, 0, 1);
        second_queue(&mut mmio, &ram);
        let restore = |state, ram: &Ram| Mmio::restore(Shout::default(), state, ram).map(|_| ());
        assert_eq!(restore(mmio.save(), &ram), Ok(()));
        let untouched = Mmio::new(Shout::default()).save();
        assert_eq!(restore(untouched, &ram), Ok(()));
        let smaller = Ram::new(0x1000);
        assert!(matches!(
            restore(mmio.save(), &smaller),
            Err(QueueError::Address(_))
        ));
        let mut features = mmio.save();
        features.driver_features |= 1 << 6;
        assert_eq!(restore(features, &ram), Err(QueueError::ForeignState));
        let mut queues = mmio.save();
        queues.queues.pop();
        assert_eq!(restore(queues, &ram), Err(QueueError::ForeignState));
    }

    fn offsets() -> impl Strategy<Value = u64> {
        prop_oneof![8 => (0u64..0x44).prop_map(|n| n * 4), 1 => any::<u64>()]
    }

    proptest! {
        #[test]
        fn any_register_sequence_is_harmless(
            contents in prop::collection::vec(any::<u8>(), 4096),
            accesses in prop::collection::vec(
                (offsets(), prop_oneof![0u32..16, 0u32..4096, any::<u32>()], any::<bool>(), 1usize..=8),
                0..300,
            ),
        ) {
            let ram = Ram::from_bytes(contents);
            let mut mmio = Mmio::new(Shout::default());
            negotiate(&mut mmio, &ram, 0, 1);
            for (offset, value, is_write, len) in accesses {
                if is_write {
                    // Un error para la máquina, así que ahí acaba la secuencia.
                    if mmio.write(offset, &value.to_le_bytes(), &ram).is_err() { break }
                } else {
                    mmio.read(offset, &mut vec![0; len]);
                }
            }
        }
    }
}
