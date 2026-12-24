//! virtio-net sin nada del anfitrión detrás: al otro lado del cable solo está [`Gateway`] (ADR 0003).

mod gateway;

use crate::ram::GuestRam;
use crate::virtio::{Queue, QueueError, VirtioDevice};
use gateway::Gateway;
use std::collections::VecDeque;
use std::net::Ipv4Addr;

const DEVICE_ID: u32 = 1;
const FEATURE_MAC: u64 = 1 << 5;

/// La cabecera de virtio 1, que lleva siempre el número de búferes.
const HEADER_SIZE: usize = 12;
const BUFFER_COUNT_AT: usize = 10;
/// Trama de Ethernet con 1500 bytes dentro.
const MAX_FRAME: usize = 1514;
/// Respuestas que esperan a que el invitado deje sitio. Las que no caben se pierden, como en un cable.
const MAX_WAITING: usize = 64;

type Mac = [u8; 6];
/// La misma en todas las máquinas, que no comparten red: así un clon no tiene que cambiarla.
const GUEST_MAC: Mac = *b"\x02mtss\x02";
const GATEWAY_MAC: Mac = *b"\x02mtss\x01";

/// Tarjeta de red cerrada: se puede hablar con ella y contesta que no a todo.
///
/// Como el disco, trabaja en el hilo de la vCPU.
#[derive(Debug)]
pub struct Net {
    gateway: Gateway,
    waiting: VecDeque<Vec<u8>>,
}

impl Net {
    /// `gateway` es la dirección por la que el invitado sale a todas partes.
    #[must_use]
    pub fn new(gateway: Ipv4Addr) -> Self {
        Self {
            gateway: Gateway::new(gateway),
            waiting: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn gateway(&self) -> Ipv4Addr {
        self.gateway.address()
    }

    /// Entrega las respuestas que quepan. Devuelve si hay que interrumpir.
    fn deliver(&mut self, rx: &mut Queue, ram: &dyn GuestRam) -> Result<bool, QueueError> {
        let mut interrupt = false;
        while !self.waiting.is_empty() {
            let Some(chain) = rx.pop(ram)? else { break };
            if chain.writable.len() < (HEADER_SIZE + MAX_FRAME) as u64 {
                return Err(QueueError::Request("network buffer smaller than a frame"));
            }
            let Some(frame) = self.waiting.pop_front() else {
                break;
            };
            let mut header = [0; HEADER_SIZE];
            header[BUFFER_COUNT_AT] = 1;
            chain.writable.write(ram, 0, &header)?;
            chain.writable.write(ram, HEADER_SIZE as u64, &frame)?;
            interrupt |= rx.complete(ram, &chain, (HEADER_SIZE + frame.len()) as u32)?;
        }
        Ok(interrupt)
    }
}

impl VirtioDevice for Net {
    fn id(&self) -> u32 {
        DEVICE_ID
    }

    /// Sin nada que delegue sumas de comprobación o tramas gigantes: el invitado las manda acabadas.
    fn features(&self) -> u64 {
        FEATURE_MAC
    }

    fn queue_sizes(&self) -> &'static [u16] {
        &[128, 128]
    }

    fn config(&self) -> Vec<u8> {
        GUEST_MAC.to_vec()
    }

    fn notify(
        &mut self,
        _queue: usize,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<bool, QueueError> {
        let [rx, tx] = queues else {
            return Err(QueueError::Request("the network has exactly two queues"));
        };
        let mut interrupt = self.deliver(rx, ram)?;
        let mut buffer = [0; MAX_FRAME];
        while let Some(chain) = tx.pop(ram)? {
            let len = chain
                .readable
                .len()
                .checked_sub(HEADER_SIZE as u64)
                .ok_or(QueueError::Request("network packet without its header"))?;
            // Una trama mayor no es un ataque: basta con que dentro suban la MTU. Se pierde y ya está.
            if let Some(frame) = buffer.get_mut(..len as usize) {
                chain.readable.read(ram, HEADER_SIZE as u64, frame)?;
                if self.waiting.len() < MAX_WAITING {
                    self.waiting.extend(self.gateway.answer(frame));
                }
            }
            interrupt |= tx.complete(ram, &chain, 0)?;
            interrupt |= self.deliver(rx, ram)?;
        }
        Ok(interrupt)
    }

    fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError> {
        self.notify(0, queues, ram)
    }

    fn reset(&mut self) {
        self.waiting.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 1);
    const TX_BUFFER: u64 = 0x4000;
    const RX_BUFFER: u64 = 0x8000;
    const FULL_BUFFER: u32 = (HEADER_SIZE + MAX_FRAME) as u32;

    struct Guest {
        ram: Ram,
        device: Net,
        rx: Driver,
        tx: Driver,
        queues: [Queue; 2],
    }

    impl Guest {
        fn new() -> Self {
            let ram = Ram::new(0x1_0000);
            let rx = Driver::new(&ram, 0x1000, 16);
            let tx = Driver::new(&ram, 0x2000, 16);
            let queues = [&rx, &tx].map(|driver| driver.device_queue(&ram));
            Self {
                ram,
                device: Net::new(GATEWAY),
                rx,
                tx,
                queues,
            }
        }

        fn offer(&mut self, len: u32) -> Result<bool, QueueError> {
            self.rx.add(&self.ram, &[], &[(RX_BUFFER, len)]);
            self.device.notify(0, &mut self.queues, &self.ram)
        }

        /// Manda `len` bytes, cabecera incluida, y gasta el hueco.
        fn send(&mut self, len: u32) -> Result<bool, QueueError> {
            self.tx.add(&self.ram, &[(TX_BUFFER, len)], &[]);
            let result = self.device.notify(1, &mut self.queues, &self.ram);
            assert_eq!(self.tx.take_used(&self.ram), result.is_ok().then_some(0));
            result
        }

        fn ask_for_the_gateway(&mut self) -> Result<bool, QueueError> {
            let request = gateway::tests::arp_request(GATEWAY);
            self.ram
                .write(TX_BUFFER + HEADER_SIZE as u64, &request)
                .unwrap();
            self.send((HEADER_SIZE + request.len()) as u32)
        }
    }

    #[test]
    fn an_answer_comes_back_with_its_header() {
        let mut guest = Guest::new();
        assert!(!guest.offer(FULL_BUFFER).unwrap());
        assert!(guest.ask_for_the_gateway().unwrap());
        assert_eq!(guest.rx.take_used(&guest.ram), Some(12 + 42));
        let bytes = guest.ram.bytes(RX_BUFFER, 12 + 42);
        assert_eq!(bytes[..12], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(bytes[12..18], GUEST_MAC);
        assert_eq!(bytes[18..24], GATEWAY_MAC);
    }

    #[test]
    fn answers_wait_for_room_but_not_without_end() {
        let mut guest = Guest::new();
        for _ in 0..MAX_WAITING + 10 {
            guest.ask_for_the_gateway().unwrap();
        }
        assert_eq!(guest.device.waiting.len(), MAX_WAITING);
        for left in (0..MAX_WAITING).rev() {
            assert!(guest.offer(FULL_BUFFER).unwrap());
            assert_eq!(guest.rx.take_used(&guest.ram), Some(12 + 42));
            assert_eq!(guest.device.waiting.len(), left);
        }
        assert!(!guest.offer(FULL_BUFFER).unwrap());
    }

    #[test]
    fn a_frame_too_big_is_lost_and_nothing_else() {
        let mut guest = Guest::new();
        guest.send(FULL_BUFFER + 1).unwrap();
        guest.send(HEADER_SIZE as u32).unwrap();
        assert!(guest.device.waiting.is_empty());
        guest.ask_for_the_gateway().unwrap();
        assert_eq!(guest.device.waiting.len(), 1);
    }

    #[test]
    fn malformed_buffers_are_errors() {
        let short = Guest::new().send(HEADER_SIZE as u32 - 1);
        assert!(matches!(short, Err(QueueError::Request(_))));
        let mut guest = Guest::new();
        guest.ask_for_the_gateway().unwrap();
        let small = guest.offer(FULL_BUFFER - 1);
        assert!(matches!(small, Err(QueueError::Request(_))));
    }

    proptest! {
        #[test]
        fn any_traffic_is_harmless(
            contents in prop::collection::vec(any::<u8>(), 0x1000),
            steps in prop::collection::vec(
                (any::<bool>(), 0x4000u64..0x1_1000, 0u32..3000), 1..40,
            ),
        ) {
            let mut guest = Guest::new();
            guest.ram.write(TX_BUFFER, &contents).unwrap();
            for (sends, address, len) in steps {
                let result = if sends {
                    guest.tx.add(&guest.ram, &[(address, len)], &[]);
                    guest.device.notify(1, &mut guest.queues, &guest.ram)
                } else {
                    guest.rx.add(&guest.ram, &[], &[(address, len)]);
                    guest.device.notify(0, &mut guest.queues, &guest.ram)
                };
                // Un error para la máquina.
                if result.is_err() { break }
                prop_assert!(guest.device.waiting.len() <= MAX_WAITING);
            }
        }
    }
}
