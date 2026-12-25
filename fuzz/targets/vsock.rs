#![no_main]
//! El canal con el agente, con las dos puntas portándose mal.

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use mitosis_fuzz::{Act, BUFFERS, Guest, Part, Race, Tampering, few, narrow_pair};
use mt_devices::virtio::QueueError;
use mt_devices::{Connector, Vsock, VsockPorts};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

const PORTS: VsockPorts = VsockPorts {
    agent: 50,
    ready: 60,
};
const FIRST_HOST_PORT: u32 = 1024;
const MAX_HOSTS: usize = 80;
const RX: usize = 0;
const TX: usize = 1;
const EVENTS: usize = 2;
const TX_DATA: u64 = BUFFERS + 44;
const RX_DATA: u64 = BUFFERS + 0x1_0000;

#[derive(Arbitrary, Debug)]
enum Step {
    Any(Act),
    Packet(Packet, Option<Race>),
    /// El agente dice que ya escucha.
    Ready,
    /// Hueco para lo que venga.
    Offer(u16),
    OfferEvent,
    Connect,
    /// Una conexión abierta como es debido, que es de donde salen los casos interesantes.
    Open {
        buffer_size: u32,
    },
    HostWrites {
        host: u8,
        len: u16,
    },
    HostReads {
        host: u8,
        len: u16,
    },
    HostFinishes(u8),
    HostLeaves(u8),
    Freeze(Tampering),
}

#[derive(Arbitrary, Debug)]
struct Packet {
    /// Contando desde el primero que usa el dispositivo; casi siempre, uno de los primeros.
    port: u8,
    op: u8,
    flags: u8,
    len: u16,
    /// Lo que dice que mide, si miente.
    claimed: Option<u32>,
    buffer_size: u32,
    forwarded: u32,
}

impl Packet {
    fn encode(&self) -> Vec<u8> {
        let port = FIRST_HOST_PORT + few(self.port, 200) as u32;
        raw(PORTS.agent, port, self)
    }
}

fn raw(source: u32, target: u32, packet: &Packet) -> Vec<u8> {
    [
        &3u64.to_le_bytes()[..],
        &2u64.to_le_bytes(),
        &source.to_le_bytes(),
        &target.to_le_bytes(),
        &packet.claimed.unwrap_or(packet.len.into()).to_le_bytes(),
        &1u16.to_le_bytes(),
        &u16::from(packet.op % 9).to_le_bytes(),
        &u32::from(packet.flags).to_le_bytes(),
        &packet.buffer_size.to_le_bytes(),
        &packet.forwarded.to_le_bytes(),
    ]
    .concat()
}

struct Bench {
    guest: Guest<Vsock>,
    connector: Connector,
    hosts: Vec<UnixStream>,
}

impl Bench {
    fn send(&mut self, header: &[u8], len: u16, race: Option<Race>) -> Result<(), QueueError> {
        self.guest.ram.put(BUFFERS, header);
        let part = |address: u64, len| Part {
            address: address as u32,
            len,
            writable: false,
        };
        self.guest
            .submit(TX, &[part(BUFFERS, 44), part(TX_DATA, len)], race)
    }

    fn offer(&mut self, queue: usize, len: u16) -> Result<(), QueueError> {
        let part = Part {
            address: RX_DATA as u32,
            len,
            writable: true,
        };
        self.guest.submit(queue, &[part], None)
    }

    fn host(&mut self, index: u8) -> Option<&mut UnixStream> {
        let index = few(index, self.hosts.len());
        self.hosts.get_mut(index)
    }

    /// El puerto del que viene la última llamada, si sigue escrita en el hueco.
    fn last_called(&self) -> Option<u32> {
        let header = self.guest.ram.get(RX_DATA, 44);
        let port = u32::from_le_bytes(*header[16..].first_chunk()?);
        (header[30] == 1).then_some(port)
    }

    fn step(&mut self, step: Step) -> Result<(), QueueError> {
        match step {
            Step::Any(act) => self.guest.act(act)?,
            Step::Packet(packet, race) => self.send(&packet.encode(), packet.len, race)?,
            Step::Ready => {
                let call = Packet {
                    port: 0,
                    op: 1,
                    flags: 0,
                    len: 0,
                    claimed: None,
                    buffer_size: 0,
                    forwarded: 0,
                };
                self.send(&raw(PORTS.agent, PORTS.ready, &call), 0, None)?;
            }
            Step::Open { buffer_size } => {
                self.offer(RX, 4096)?;
                for step in [Step::Ready, Step::Connect] {
                    self.step(step)?;
                }
                let Some(port) = self.last_called() else {
                    return Ok(());
                };
                let accept = Packet {
                    port: 0,
                    op: 2,
                    flags: 0,
                    len: 0,
                    claimed: None,
                    buffer_size,
                    forwarded: 0,
                };
                self.send(&raw(PORTS.agent, port, &accept), 0, None)?;
            }
            Step::Offer(len) => self.offer(RX, len)?,
            Step::OfferEvent => self.offer(EVENTS, 4)?,
            Step::Connect if self.hosts.len() < MAX_HOSTS => {
                let (host, theirs) = narrow_pair();
                self.connector.hand_over(theirs).expect("connect");
                self.hosts.push(host);
            }
            Step::HostWrites { host, len } => {
                if let Some(host) = self.host(host) {
                    let _ = host.write(&vec![6; usize::from(len)]);
                }
            }
            Step::HostReads { host, len } => {
                if let Some(host) = self.host(host) {
                    let _ = host.read(&mut vec![0; usize::from(len)]);
                }
            }
            Step::HostFinishes(host) => {
                if let Some(host) = self.host(host) {
                    let _ = host.shutdown(Shutdown::Write);
                }
            }
            Step::HostLeaves(host) => {
                if !self.hosts.is_empty() {
                    let count = self.hosts.len();
                    self.hosts.swap_remove(usize::from(host) % count);
                }
            }
            Step::Connect | Step::Freeze(_) => {}
        }
        self.guest.service().map(|_| ())
    }

    fn freeze(self, tampering: &Tampering) -> Option<Self> {
        let mut connector = None;
        let clone = self.guest.freeze(tampering, |old| {
            let state = tampering.apply(&old.save())?;
            let (device, new) = Vsock::new(PORTS).expect("device");
            connector = Some(new);
            tampering.judge(device.resume(state))
        });
        Some(Self {
            guest: clone.ok()??,
            connector: connector?,
            hosts: Vec::new(),
        })
    }
}

fuzz_target!(|steps: Vec<Step>| {
    let (device, connector) = Vsock::new(PORTS).expect("device");
    let mut bench = Bench {
        guest: Guest::new(device),
        connector,
        hosts: Vec::new(),
    };
    for step in steps {
        if let Step::Freeze(tampering) = &step {
            match bench.freeze(tampering) {
                Some(clone) => bench = clone,
                None => return,
            }
        }
        if bench.step(step).is_err() {
            return;
        }
    }
    let _ = bench.guest.settle();
});
