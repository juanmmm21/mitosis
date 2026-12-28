//! virtio-net sin nada del anfitrión detrás: al otro lado del cable solo está [`Gateway`] (ADR 0003).

mod datagram;
mod dns;
mod gateway;
mod line;
mod name;
mod packet;
mod segment;
mod tcp;

use crate::ram::GuestRam;
use crate::virtio::{Queue, QueueError, VirtioDevice};
use crate::waker::{Interest, Outward, Waker};
use dns::Query;
use gateway::Gateway;
pub use line::{Call, Line, Request, Switchboard};
pub use name::{Lookup, Name};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::time::Instant;
use tcp::Cut;

const DEVICE_ID: u32 = 1;
const FEATURE_MAC: u64 = 1 << 5;

/// La cabecera de virtio 1, que lleva siempre el número de búferes.
const HEADER_SIZE: usize = 12;
const BUFFER_COUNT_AT: usize = 10;
/// Trama de Ethernet con 1500 bytes dentro.
const MAX_FRAME: usize = 1514;
/// Respuestas que esperan a que el invitado deje sitio. Las que no caben se pierden, como en un cable.
const MAX_WAITING: usize = 64;
/// Tramas por vuelta en cada sentido, para no retener el dispositivo mientras la vCPU quiere tocarlo.
const FRAMES_PER_ROUND: usize = 128;

type Mac = [u8; 6];
/// La misma en todas las máquinas, que no comparten red: así un clon no tiene que cambiarla.
const GUEST_MAC: Mac = *b"\x02mtss\x02";
const GATEWAY_MAC: Mac = *b"\x02mtss\x01";

/// Tarjeta de red del invitado.
///
/// Sin [`Line`] está cerrada: contesta que no a todo. El trabajo se hace en su propio hilo
/// ([`Outward`]).
#[derive(Debug)]
pub struct Net {
    waker: Waker,
    gateway: Gateway,
    waiting: VecDeque<Vec<u8>>,
}

/// Lo que tiene que saber otra [`Net`] para seguir con el mismo invitado: las conexiones que tiene por
/// abiertas y ya no lo están, porque los sockets son de este proceso, y las preguntas sin contestar.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetState {
    cuts: Vec<Cut>,
    queries: Vec<Query>,
}

impl Net {
    /// `gateway` es la dirección por la que el invitado sale a todas partes, y `line`, a quién se le piden
    /// las conexiones y los nombres.
    pub fn new(gateway: Ipv4Addr, line: Option<Line>) -> io::Result<Self> {
        Ok(Self {
            waker: Waker::new()?,
            gateway: Gateway::new(gateway, line),
            waiting: VecDeque::new(),
        })
    }

    #[must_use]
    pub fn save(&self) -> NetState {
        self.gateway.save()
    }

    /// Sigue donde lo dejó otra. Hay que llamarla antes de ponerla en marcha.
    pub fn resume(mut self, state: NetState) -> Result<Self, QueueError> {
        if self.gateway.resume(state) {
            Ok(self)
        } else {
            Err(QueueError::ForeignState)
        }
    }

    /// Lo que manda el invitado. Devuelve si hay que interrumpir.
    fn receive(&mut self, tx: &mut Queue, ram: &dyn GuestRam) -> Result<bool, QueueError> {
        let mut interrupt = false;
        let mut buffer = [0; MAX_FRAME];
        for _ in 0..FRAMES_PER_ROUND {
            let Some(chain) = tx.pop(ram)? else { break };
            let len = chain
                .readable
                .len()
                .checked_sub(HEADER_SIZE as u64)
                .ok_or(QueueError::Request("network packet without its header"))?;
            // Una trama mayor no es un ataque: basta con que dentro suban la MTU. Se pierde y ya está.
            if let Some(frame) = buffer.get_mut(..len as usize) {
                chain.readable.read(ram, HEADER_SIZE as u64, frame)?;
                let answer = self.gateway.answer(frame);
                if self.waiting.len() < MAX_WAITING {
                    self.waiting.extend(answer);
                }
            }
            interrupt |= tx.complete(ram, &chain, 0)?;
        }
        Ok(interrupt)
    }

    /// Lo que va hacia el invitado, mientras haya sitio. Devuelve si interrumpirle y si quedó algo por la
    /// prisa.
    fn deliver(
        &mut self,
        rx: &mut Queue,
        ram: &dyn GuestRam,
        now: Instant,
    ) -> Result<(bool, bool), QueueError> {
        let mut interrupt = false;
        for _ in 0..FRAMES_PER_ROUND {
            let Some(chain) = rx.pop(ram)? else {
                return Ok((interrupt, false));
            };
            let waiting = self.waiting.pop_front();
            let Some(frame) = waiting.or_else(|| self.gateway.next_frame(now)) else {
                rx.put_back(chain);
                return Ok((interrupt, false));
            };
            if chain.writable.len() < (HEADER_SIZE + MAX_FRAME) as u64 {
                return Err(QueueError::Request("network buffer smaller than a frame"));
            }
            let mut header = [0; HEADER_SIZE];
            header[BUFFER_COUNT_AT] = 1;
            chain.writable.write(ram, 0, &header)?;
            chain.writable.write(ram, HEADER_SIZE as u64, &frame)?;
            interrupt |= rx.complete(ram, &chain, (HEADER_SIZE + frame.len()) as u32)?;
        }
        Ok((interrupt, true))
    }
}

impl Outward for Net {
    const NAME: &str = "network card";

    fn waker(&self) -> Waker {
        self.waker.clone()
    }

    fn service(
        &mut self,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<(bool, Interest), QueueError> {
        let [rx, tx] = queues else {
            return Err(QueueError::Request("the network has exactly two queues"));
        };
        let now = Instant::now();
        let mut interrupt = self.receive(tx, ram)?;
        self.gateway.advance(now);
        let (delivered, more) = self.deliver(rx, ram, now)?;
        interrupt |= delivered;
        // Alguna solo esperaba a mandar la última confirmación.
        self.gateway.sweep();

        let mut interest = Interest::now(more || tx.pending(ram)? > 0);
        self.gateway.watch(&mut interest);
        Ok((interrupt, interest))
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
        _queues: &mut [Queue],
        _ram: &dyn GuestRam,
    ) -> Result<bool, QueueError> {
        self.waker.wake();
        Ok(false)
    }

    /// Las conexiones no siguen: al despertar, el invitado las verá cortarse.
    fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError> {
        // Basta una vuelta: la vCPU está parada y la cola no tiene más sitio que eso.
        let (interrupt, _) = self.service(queues, ram)?;
        Ok(interrupt)
    }

    fn reset(&mut self) {
        self.waiting.clear();
        self.gateway.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;
    use rustix::net::sockopt::set_socket_linger;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;
    use std::time::Duration;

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
                device: Net::new(GATEWAY, None).unwrap(),
                rx,
                tx,
                queues,
            }
        }

        fn service(&mut self) -> Result<bool, QueueError> {
            let (interrupt, _) = self.device.service(&mut self.queues, &self.ram)?;
            Ok(interrupt)
        }

        fn offer(&mut self, len: u32) -> Result<bool, QueueError> {
            self.rx.add(&self.ram, &[], &[(RX_BUFFER, len)]);
            self.service()
        }

        /// Manda `len` bytes, cabecera incluida, y gasta el hueco.
        fn send(&mut self, len: u32) -> Result<bool, QueueError> {
            self.tx.add(&self.ram, &[(TX_BUFFER, len)], &[]);
            let result = self.service();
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

    #[test]
    fn it_introduces_itself_as_the_card_it_is() {
        let device = Net::new(GATEWAY, None).unwrap();
        assert_eq!(device.id(), 1);
        // Solo que trae su dirección (bit 5): nada de sumas ni tramas a medias.
        assert_eq!(device.features(), 0b10_0000);
        assert_eq!(device.queue_sizes(), [128, 128]);
        assert_eq!(device.config(), b"\x02mtss\x02");
    }

    #[test]
    fn a_notice_wakes_its_thread_and_nothing_else() {
        let mut guest = Guest::new();
        assert!(!guest.device.waker().was_called());
        let interrupt = guest.device.notify(1, &mut guest.queues, &guest.ram);
        assert_eq!(interrupt, Ok(false));
        assert!(guest.device.waker().was_called());
    }

    #[test]
    fn with_nothing_left_it_goes_to_sleep() {
        let mut guest = Guest::new();
        // Sin sitio para la respuesta, la interrupción es por lo que ha mandado.
        assert!(guest.ask_for_the_gateway().unwrap());
        let (interrupt, interest) = guest.device.service(&mut guest.queues, &guest.ram).unwrap();
        assert!(!interrupt);
        assert!(interest.is_idle());
    }

    #[test]
    fn a_connection_that_breaks_is_cut_and_forgotten() {
        let (line, switchboard) = Line::new().unwrap();
        let mut guest = Guest::new();
        guest.device = Net::new(GATEWAY, Some(line)).unwrap();
        let request = gateway::tests::tcp(7, 0, segment::SYN, b"");
        let len = (HEADER_SIZE + request.len()) as u32;
        let address = TX_BUFFER + HEADER_SIZE as u64;
        guest.ram.write(address, &request).unwrap();
        guest.send(len).unwrap();
        let call = switchboard.next_call().unwrap().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let outside = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (theirs, _) = listener.accept().unwrap();
        switchboard.connected(&call, Some(theirs.as_fd())).unwrap();
        drop(theirs);
        guest.offer(FULL_BUFFER).unwrap();
        assert!(guest.rx.take_used(&guest.ram).is_some(), "it is answered");
        let sequence_at = RX_BUFFER + (HEADER_SIZE + 14 + 20 + 4) as u64;
        let sequence = guest.ram.bytes(sequence_at, 4);
        let next = u32::from_be_bytes(*sequence.first_chunk().unwrap()).wrapping_add(1);
        let greeting = gateway::tests::tcp(8, next, segment::ACK, b"");
        guest.ram.write(address, &greeting).unwrap();
        guest.send(len).unwrap();

        // Al soltarlo así, fuera se corta en vez de despedirse.
        set_socket_linger(&outside, Some(Duration::ZERO)).unwrap();
        drop(outside);
        guest.offer(FULL_BUFFER).unwrap();
        guest.service().unwrap();
        assert_eq!(guest.rx.take_used(&guest.ram), Some(len), "it is told");
        let (_, interest) = guest.device.service(&mut guest.queues, &guest.ram).unwrap();
        assert!(interest.is_idle(), "nothing is left of it");
    }

    #[test]
    fn before_freezing_it_attends_what_was_sent() {
        let mut guest = Guest::new();
        assert_eq!(guest.device.drain(&mut guest.queues, &guest.ram), Ok(false));
        let request = gateway::tests::arp_request(GATEWAY);
        let len = (HEADER_SIZE + request.len()) as u32;
        let address = TX_BUFFER + HEADER_SIZE as u64;
        guest.ram.write(address, &request).unwrap();
        guest.tx.add(&guest.ram, &[(TX_BUFFER, len)], &[]);
        assert_eq!(guest.device.drain(&mut guest.queues, &guest.ram), Ok(true));
        assert_eq!(guest.device.waiting.len(), 1);
    }

    #[test]
    fn a_driver_that_starts_again_gets_no_old_answers() {
        let mut guest = Guest::new();
        guest.ask_for_the_gateway().unwrap();
        guest.device.reset();
        assert!(!guest.offer(FULL_BUFFER).unwrap());
        assert_eq!(guest.rx.take_used(&guest.ram), None);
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
                if sends {
                    guest.tx.add(&guest.ram, &[(address, len)], &[]);
                } else {
                    guest.rx.add(&guest.ram, &[], &[(address, len)]);
                }
                let result = guest.service();
                // Un error para la máquina.
                if result.is_err() { break }
                prop_assert!(guest.device.waiting.len() <= MAX_WAITING);
            }
        }
    }
}
