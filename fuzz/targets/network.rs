#![no_main]
//! La red de dentro: tramas, conexiones y preguntas de un invitado hostil, con un supervisor y un servidor
//! de fuera que tampoco se portan.

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use mitosis_fuzz::{Act, BUFFERS, Guest, Part, Race, Tampering, few, narrow_pair};
use mt_devices::virtio::QueueError;
use mt_devices::{Line, Net};
use rustix::net::{
    AddressFamily, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags,
    SocketType, recv, sendmsg, socketpair,
};
use std::io::{IoSlice, Read, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, Shutdown};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;

const GATEWAY: [u8; 4] = [10, 0, 2, 1];
const GUEST: [u8; 4] = [10, 0, 2, 2];
const REMOTE: [u8; 4] = [1, 1, 1, 1];
const GUEST_MAC: [u8; 6] = *b"\x02mtss\x02";
const GATEWAY_MAC: [u8; 6] = *b"\x02mtss\x01";
const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const FIRST_PORT: u16 = 40_000;

const RX: usize = 0;
const TX: usize = 1;
const NET_HEADER: usize = 12;
const MAX_FRAME: usize = 1514;
const RX_BUFFERS: u64 = BUFFERS + 0x1_0000;
const RX_BUFFER: u64 = 0x600;
const RX_SLOTS: u64 = 64;

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;
const MAX_FLOWS: usize = 80;
const FILES_SPACE: usize = rustix::cmsg_space!(ScmRights(1));

#[derive(Arbitrary, Debug)]
enum Step {
    Any(Act),
    Frame(Vec<u8>, Option<Race>),
    /// Un paquete bien envuelto con cualquier cosa dentro.
    Packet {
        protocol: Protocol,
        to_gateway: bool,
        body: Vec<u8>,
    },
    Segment(Segment),
    /// Una conexión abierta como es debido, que es de donde salen los casos interesantes.
    Open {
        flow: u8,
        window: u16,
    },
    /// Lo siguiente que tocaría decir en ella, con lo recibido ya confirmado.
    Talk {
        flow: u8,
        len: u16,
        window: u16,
        ends: bool,
    },
    /// Quién tiene la dirección de la puerta de enlace.
    Locate(Tampering),
    Question {
        port: u8,
        id: u8,
        flags: u8,
        is_ipv6: bool,
        kind: Option<u8>,
        labels: Vec<u8>,
        rest: Vec<u8>,
        /// Bytes que se quedan por el camino.
        lost: Option<u8>,
    },
    /// Huecos para lo que venga.
    Offer(u8),
    Answer(Answer),
    HangUp,
    ServerWrites {
        server: u8,
        len: u16,
    },
    ServerReads {
        server: u8,
        len: u16,
    },
    ServerFinishes(u8),
    ServerLeaves(u8),
    Freeze(Tampering),
}

/// Los números van respecto a por dónde va la conexión: al azar no se acertaría nunca.
#[derive(Arbitrary, Debug)]
struct Segment {
    flow: u8,
    sequence: i8,
    acknowledged: i16,
    flags: u8,
    window: u16,
    options: Vec<u8>,
    len: u16,
}

#[derive(Arbitrary, Debug)]
enum Protocol {
    Icmp,
    Tcp,
    Udp,
    Other(u8),
}

#[derive(Arbitrary, Debug)]
enum Answer {
    Connected,
    Refused,
    Addresses(Vec<[u8; 4]>),
    /// Clase y contenido, con sentido o sin él.
    Other(u8, Vec<u8>),
    /// A una llamada que nadie ha hecho.
    Stray(u32),
}

/// Por dónde va una conexión, según el invitado.
#[derive(Clone, Copy, Default)]
struct Flow {
    ours: u32,
    theirs: u32,
}

fn checksum(parts: &[&[u8]]) -> u16 {
    let bytes = parts.concat();
    let pairs = bytes.chunks(2).map(|pair| {
        let low = pair.get(1).copied().unwrap_or(0);
        u32::from(u16::from_be_bytes([pair[0], low]))
    });
    let sum: u32 = pairs.sum();
    let folded = (sum & 0xffff) + (sum >> 16);
    !((folded & 0xffff) + (folded >> 16)) as u16
}

fn frame(protocol: u8, target: [u8; 4], body: &[u8]) -> Vec<u8> {
    let len = ((20 + body.len()) as u16).to_be_bytes();
    let mut header = [
        &[0x45, 0, len[0], len[1], 0, 0, 0, 0, 64, protocol, 0, 0][..],
        &GUEST,
        &target,
    ]
    .concat();
    let sum = checksum(&[&header]);
    header[10..12].copy_from_slice(&sum.to_be_bytes());
    [&GATEWAY_MAC[..], &GUEST_MAC, &[8, 0], &header, body].concat()
}

struct Bench {
    guest: Guest<Net>,
    supervisor: Option<OwnedFd>,
    calls: Vec<[u8; 4]>,
    servers: Vec<UnixStream>,
    flows: [Flow; MAX_FLOWS],
    next_slot: u64,
}

fn device() -> (Net, OwnedFd) {
    let (machine, supervisor) = socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .expect("line");
    let device = Net::new(Ipv4Addr::from(GATEWAY), Some(Line::from(machine)));
    (device.expect("device"), supervisor)
}

impl Bench {
    fn send(&mut self, frame: &[u8]) -> Result<(), QueueError> {
        self.send_racing(frame, None)
    }

    fn send_racing(&mut self, frame: &[u8], race: Option<Race>) -> Result<(), QueueError> {
        let data = [&[0; NET_HEADER][..], frame].concat();
        self.guest.ram.put(BUFFERS, &data);
        let part = Part {
            address: BUFFERS as u32,
            len: data.len() as u16,
            writable: false,
        };
        self.guest.submit(TX, &[part], race)
    }

    fn segment(&self, segment: &Segment) -> Vec<u8> {
        let index = few(segment.flow, MAX_FLOWS);
        let flow = self.flows[index];
        let options = &segment.options[..segment.options.len().min(40) / 4 * 4];
        let port = FIRST_PORT + index as u16;
        let sequence = flow.ours.wrapping_add_signed(segment.sequence.into());
        let acknowledged = flow.theirs.wrapping_add_signed(segment.acknowledged.into());
        let body = [
            &port.to_be_bytes()[..],
            &80u16.to_be_bytes(),
            &sequence.to_be_bytes(),
            &acknowledged.to_be_bytes(),
            &[(5 + options.len() as u8 / 4) << 4, segment.flags],
            &segment.window.to_be_bytes(),
            &[0; 4],
            options,
            &vec![7; usize::from(segment.len) % 1461],
        ]
        .concat();
        frame(TCP, REMOTE, &body)
    }

    fn open(&mut self, flow: u8, window: u16) -> Result<(), QueueError> {
        for flags in [SYN, ACK] {
            self.say(flow, flags, window, 0)?;
            self.listen()?;
            if flags == SYN {
                self.answer(Answer::Connected);
                self.offer(2)?;
                self.listen()?;
            }
        }
        Ok(())
    }

    fn say(&mut self, flow: u8, flags: u8, window: u16, len: u16) -> Result<(), QueueError> {
        let segment = Segment {
            flow,
            sequence: 0,
            acknowledged: 0,
            flags,
            window,
            options: Vec::new(),
            len,
        };
        self.send(&self.segment(&segment))
    }

    fn listen(&mut self) -> Result<(), QueueError> {
        self.guest.service()?;
        self.collect_calls();
        self.hear();
        Ok(())
    }

    fn offer(&mut self, count: u8) -> Result<(), QueueError> {
        for _ in 0..count % 130 {
            let part = Part {
                address: (RX_BUFFERS + self.next_slot * RX_BUFFER) as u32,
                len: (NET_HEADER + MAX_FRAME) as u16,
                writable: true,
            };
            self.next_slot = (self.next_slot + 1) % RX_SLOTS;
            self.guest.submit(RX, &[part], None)?;
        }
        Ok(())
    }

    /// Mira lo que ha llegado, si la memoria aún dice dónde está.
    fn hear(&mut self) {
        while let Some((id, len)) = self.guest.take_used(RX) {
            let Some(address) = self.guest.buffer(RX, id) else {
                continue;
            };
            let len = (len as usize).min(NET_HEADER + MAX_FRAME);
            let bytes = self.guest.ram.get(address, len);
            let Some(packet) = bytes.get(NET_HEADER + 14..) else {
                continue;
            };
            let is_segment = packet.len() >= 40 && packet[9] == TCP;
            if !is_segment {
                continue;
            }
            let u16_at = |at: usize| u16::from_be_bytes([packet[at], packet[at + 1]]);
            let u32_at = |at: usize| u32::from(u16_at(at)) << 16 | u32::from(u16_at(at + 2));
            let index = usize::from(u16_at(22).wrapping_sub(FIRST_PORT));
            let Some(flow) = self.flows.get_mut(index) else {
                continue;
            };
            let flags = packet[33];
            let header = 20 + usize::from(packet[32] >> 4) * 4;
            let marks = u32::from(flags & SYN != 0) + u32::from(flags & FIN != 0);
            if flags & RST == 0 {
                let data = packet.len().saturating_sub(header) as u32;
                flow.theirs = u32_at(24).wrapping_add(data + marks);
                flow.ours = u32_at(28);
            }
        }
    }

    fn collect_calls(&mut self) {
        let Some(supervisor) = &self.supervisor else {
            return;
        };
        let mut message = [0; 300];
        while let Ok((_, len)) = recv(supervisor, &mut message[..], RecvFlags::DONTWAIT) {
            if len < 5 {
                return;
            }
            self.calls
                .push([message[0], message[1], message[2], message[3]]);
        }
    }

    fn answer(&mut self, answer: Answer) {
        let (id, kind, rest) = match answer {
            Answer::Stray(id) => (Some(id.to_le_bytes()), 0, Vec::new()),
            Answer::Other(kind, rest) => (self.calls.pop(), kind, rest),
            Answer::Addresses(addresses) => {
                (self.calls.pop(), 1, addresses.as_flattened().to_vec())
            }
            Answer::Refused => (self.calls.pop(), 0, Vec::new()),
            Answer::Connected => {
                let Some(id) = self.calls.pop() else { return };
                let (ours, theirs) = narrow_pair();
                self.servers.push(ours);
                return self.tell(&[&id[..], &[0]].concat(), Some(theirs));
            }
        };
        if let Some(id) = id {
            self.tell(&[&id[..], &[kind], &rest].concat(), None);
        }
    }

    fn tell(&self, message: &[u8], file: Option<UnixStream>) {
        let Some(supervisor) = &self.supervisor else {
            return;
        };
        let files: Vec<_> = file.iter().map(AsFd::as_fd).collect();
        let mut space = [MaybeUninit::uninit(); FILES_SPACE];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !files.is_empty() {
            assert!(ancillary.push(SendAncillaryMessage::ScmRights(&files)));
        }
        let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
        let _ = sendmsg(supervisor, &[IoSlice::new(message)], &mut ancillary, flags);
    }

    fn server(&mut self, index: u8) -> Option<&mut UnixStream> {
        let index = few(index, self.servers.len());
        self.servers.get_mut(index)
    }

    fn step(&mut self, step: Step) -> Result<(), QueueError> {
        match step {
            Step::Any(act) => self.guest.act(act)?,
            Step::Frame(bytes, race) => self.send_racing(&bytes, race)?,
            Step::Packet {
                protocol,
                to_gateway,
                body,
            } => {
                let protocol = match protocol {
                    Protocol::Icmp => ICMP,
                    Protocol::Tcp => TCP,
                    Protocol::Udp => UDP,
                    Protocol::Other(number) => number,
                };
                let target = if to_gateway { GATEWAY } else { REMOTE };
                self.send(&frame(protocol, target, &body))?;
            }
            Step::Segment(segment) => self.send(&self.segment(&segment))?,
            Step::Open { flow, window } => self.open(flow, window)?,
            Step::Talk {
                flow,
                len,
                window,
                ends,
            } => {
                let flags = if ends { ACK | FIN } else { ACK };
                self.say(flow, flags, window, len)?;
            }
            Step::Locate(tampering) => {
                let request = [
                    [0xff; 6],
                    GUEST_MAC,
                    [8, 6, 0, 1, 8, 0],
                    [6, 4, 0, 1, 0, 0],
                    [0; 6],
                    [0; 6],
                    [0, 0, 10, 0, 2, 1],
                ];
                if let Some(request) = tampering.apply(&request) {
                    self.send(request.as_flattened())?;
                }
            }
            Step::Question {
                port,
                id,
                flags,
                is_ipv6,
                kind,
                labels,
                rest,
                lost,
            } => {
                let mut data = vec![0, id, flags, 0, 0, 1, 0, 0, 0, 0, 0, 0];
                for len in labels.iter().map(|len| len % 64) {
                    data.push(len);
                    data.extend(vec![b'a' + len % 26; usize::from(len)]);
                }
                let kind = kind.unwrap_or(if is_ipv6 { 28 } else { 1 });
                data.extend([0, 0, kind, 0, 1]);
                data.extend(rest);
                data.truncate(data.len() - usize::from(lost.unwrap_or(0) % 12));
                let len = (8 + data.len()) as u16;
                let source = FIRST_PORT + u16::from(port);
                let ports = [source.to_be_bytes(), [0, 53], len.to_be_bytes(), [0, 0]];
                self.send(&frame(
                    UDP,
                    GATEWAY,
                    &[ports.as_flattened(), &data].concat(),
                ))?;
            }
            Step::Offer(count) => self.offer(count)?,
            Step::Answer(answer) => self.answer(answer),
            Step::HangUp => self.supervisor = None,
            Step::ServerWrites { server, len } => {
                if let Some(server) = self.server(server) {
                    let _ = server.write(&vec![6; usize::from(len)]);
                }
            }
            Step::ServerReads { server, len } => {
                if let Some(server) = self.server(server) {
                    let _ = server.read(&mut vec![0; usize::from(len)]);
                }
            }
            Step::ServerFinishes(server) => {
                if let Some(server) = self.server(server) {
                    let _ = server.shutdown(Shutdown::Write);
                }
            }
            Step::ServerLeaves(server) => {
                if !self.servers.is_empty() {
                    let count = self.servers.len();
                    self.servers.swap_remove(usize::from(server) % count);
                }
            }
            Step::Freeze(_) => {}
        }
        self.listen()
    }

    fn freeze(self, tampering: &Tampering) -> Option<Self> {
        let (new, supervisor) = device();
        let clone = self.guest.freeze(tampering, |old| {
            let state = tampering.apply(&old.save())?;
            tampering.judge(new.resume(state))
        });
        Some(Self {
            guest: clone.ok()??,
            supervisor: Some(supervisor),
            calls: Vec::new(),
            servers: Vec::new(),
            ..self
        })
    }
}

fuzz_target!(|steps: Vec<Step>| {
    let (device, supervisor) = device();
    let mut bench = Bench {
        guest: Guest::new(device),
        supervisor: Some(supervisor),
        calls: Vec::new(),
        servers: Vec::new(),
        flows: [Flow::default(); MAX_FLOWS],
        next_slot: 0,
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
