use crate::ram::GuestRam;
use crate::virtio::{Queue, QueueError, VirtioDevice};
use crate::waker::Waker;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::ops::Bound;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

const DEVICE_ID: u32 = 19;
const HOST_CID: u64 = 2;
/// El mismo en todas las máquinas: nadie de fuera lo ve, y así un clon no tiene que cambiarlo.
const GUEST_CID: u64 = 3;
const FIRST_HOST_PORT: u32 = 1024;

const HEADER_SIZE: usize = 44;
const MAX_PAYLOAD: usize = 64 << 10;
/// Lo que se guarda por conexión cuando el proceso de fuera lee más despacio que el invitado.
const BUFFER_SIZE: u32 = 256 << 10;
const MAX_CONNECTIONS: usize = 64;
/// Rechazos sin entregar a partir de los que se deja de atender al invitado, para que no crezcan.
const MAX_RESETS: usize = 128;
/// Paquetes por vuelta, para no retener el dispositivo mientras la vCPU quiere tocarlo.
const PACKETS_PER_ROUND: usize = 64;

const TYPE_STREAM: u16 = 1;
const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RESET: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_DATA: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;
const SHUTDOWN_RECEIVE: u32 = 1;
const SHUTDOWN_SEND: u32 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Header {
    source_cid: u64,
    target_cid: u64,
    source_port: u32,
    target_port: u32,
    len: u32,
    kind: u16,
    op: u16,
    flags: u32,
    buffer_size: u32,
    forwarded: u32,
}

impl Header {
    fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut raw = [0; HEADER_SIZE];
        raw[..8].copy_from_slice(&self.source_cid.to_le_bytes());
        raw[8..16].copy_from_slice(&self.target_cid.to_le_bytes());
        raw[16..20].copy_from_slice(&self.source_port.to_le_bytes());
        raw[20..24].copy_from_slice(&self.target_port.to_le_bytes());
        raw[24..28].copy_from_slice(&self.len.to_le_bytes());
        raw[28..30].copy_from_slice(&self.kind.to_le_bytes());
        raw[30..32].copy_from_slice(&self.op.to_le_bytes());
        raw[32..36].copy_from_slice(&self.flags.to_le_bytes());
        raw[36..40].copy_from_slice(&self.buffer_size.to_le_bytes());
        raw[40..].copy_from_slice(&self.forwarded.to_le_bytes());
        raw
    }

    fn decode(raw: &[u8; HEADER_SIZE]) -> Self {
        let u16_at = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
        let u32_at = |at: usize| u32::from(u16_at(at)) | (u32::from(u16_at(at + 2)) << 16);
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        Self {
            source_cid: u64_at(0),
            target_cid: u64_at(8),
            source_port: u32_at(16),
            target_port: u32_at(20),
            len: u32_at(24),
            kind: u16_at(28),
            op: u16_at(30),
            flags: u32_at(32),
            buffer_size: u32_at(36),
            forwarded: u32_at(40),
        }
    }

    /// Rechazo de un paquete que no va a ninguna conexión.
    fn refusal(&self) -> Self {
        Self {
            source_cid: self.target_cid,
            target_cid: self.source_cid,
            source_port: self.target_port,
            target_port: self.source_port,
            kind: self.kind,
            op: OP_RESET,
            ..Self::default()
        }
    }
}

/// Puertos del invitado que conoce el dispositivo.
#[derive(Clone, Copy, Debug)]
pub struct VsockPorts {
    /// Donde escucha el agente: ahí va cada conexión de fuera.
    pub agent: u32,
    /// El agente llama a este puerto del anfitrión cuando ya escucha. La llamada se rechaza, como
    /// todas las que salen del invitado: lo que cuenta es que haya llegado.
    pub ready: u32,
}

/// Abre conexiones con el agente desde este mismo proceso.
#[derive(Clone, Debug)]
pub struct Connector {
    streams: Sender<UnixStream>,
    waker: Waker,
}

impl Connector {
    /// La conexión se puede usar ya; lo escrito espera a que el agente esté listo. Si la máquina
    /// acaba, se cierra.
    pub fn connect(&self) -> io::Result<UnixStream> {
        let (ours, theirs) = UnixStream::pair()?;
        self.streams
            .send(theirs)
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
        self.waker.wake();
        Ok(ours)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Falta mandar la petición al invitado.
    New,
    /// Falta que conteste.
    Connecting,
    Established,
    /// El invitado ya la dio por cerrada; solo queda entregar fuera lo que mandó.
    Draining,
}

#[derive(Debug)]
struct Connection {
    stream: Arc<UnixStream>,
    state: State,
    /// Datos del invitado que el proceso de fuera aún no ha leído.
    to_host: VecDeque<u8>,
    /// Bytes enviados al invitado, y su último anuncio de cuánto le cabe y cuánto ha consumido.
    sent: u32,
    peer_buffer: u32,
    peer_forwarded: u32,
    /// Bytes entregados fuera, y los que el invitado sabe que lo están.
    forwarded: u32,
    announced: u32,
    credit_requested: bool,
    host_finished: bool,
    guest_sends_no_more: bool,
    guest_receives_no_more: bool,
    write_closed: bool,
    failed: bool,
}

impl Connection {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream: Arc::new(stream),
            state: State::New,
            to_host: VecDeque::new(),
            sent: 0,
            peer_buffer: 0,
            peer_forwarded: 0,
            forwarded: 0,
            announced: 0,
            credit_requested: false,
            host_finished: false,
            guest_sends_no_more: false,
            guest_receives_no_more: false,
            write_closed: false,
            failed: false,
        })
    }

    /// Cuánto más admite el invitado, según lo que él mismo dice.
    fn credit(&self) -> u32 {
        let in_flight = self.sent.wrapping_sub(self.peer_forwarded);
        self.peer_buffer.saturating_sub(in_flight)
    }

    fn wants_host_data(&self) -> bool {
        self.state == State::Established && !self.host_finished && !self.guest_receives_no_more
    }

    /// Espera al invitado, así que no se está leyendo de fuera y nadie vería que han colgado.
    fn is_stalled(&self) -> bool {
        match self.state {
            State::New | State::Connecting => true,
            State::Established => self.wants_host_data() && self.credit() == 0,
            State::Draining => false,
        }
    }

    fn host_hung_up(&self) -> bool {
        let mut fds = [PollFd::new(&*self.stream, PollFlags::empty())];
        let polled = poll(&mut fds, Some(&Timespec::default()));
        polled.is_ok() && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
    }

    fn receive(&mut self, header: &Header, payload: &[u8]) {
        self.peer_buffer = header.buffer_size;
        self.peer_forwarded = header.forwarded;
        match (header.op, self.state) {
            (OP_RESPONSE, State::Connecting) => self.state = State::Established,
            (OP_RESET, _) => self.state = State::Draining,
            (OP_SHUTDOWN, State::Established) => {
                self.guest_receives_no_more |= header.flags & SHUTDOWN_RECEIVE != 0;
                self.guest_sends_no_more |= header.flags & SHUTDOWN_SEND != 0;
            }
            (OP_DATA, State::Established)
                if !self.guest_sends_no_more
                    && self.to_host.len() + payload.len() <= BUFFER_SIZE as usize =>
            {
                self.to_host.extend(payload);
                self.flush();
            }
            (OP_CREDIT_UPDATE, State::Established) => {}
            (OP_CREDIT_REQUEST, State::Established) => self.credit_requested = true,
            _ => self.failed = true,
        }
    }

    /// Entrega fuera lo que admita el socket.
    fn flush(&mut self) {
        while !self.to_host.is_empty() {
            match (&*self.stream).write(self.to_host.as_slices().0) {
                Ok(0) => self.failed = true,
                Ok(count) => {
                    self.to_host.drain(..count);
                    self.forwarded = self.forwarded.wrapping_add(count as u32);
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => self.failed = true,
            }
            return;
        }
        if self.guest_sends_no_more && !self.write_closed {
            self.write_closed = true;
            // Si el otro lado ya se fue, no queda nadie a quien decírselo.
            let _ = self.stream.shutdown(Shutdown::Write);
        }
    }

    /// Lo siguiente que hay que decirle al invitado: operación, indicadores y, en `payload`, datos.
    fn next_packet(&mut self, payload: &mut Vec<u8>, capacity: usize) -> Option<(u16, u32)> {
        match self.state {
            State::New => {
                self.state = State::Connecting;
                return Some((OP_REQUEST, 0));
            }
            State::Connecting | State::Draining => return None,
            State::Established => {}
        }
        let len = capacity.min(MAX_PAYLOAD).min(self.credit() as usize);
        if self.wants_host_data() && len > 0 {
            payload.resize(len, 0);
            match (&*self.stream).read(payload) {
                Ok(0) => {
                    payload.clear();
                    self.host_finished = true;
                    return Some((OP_SHUTDOWN, SHUTDOWN_SEND));
                }
                Ok(count) => {
                    payload.truncate(count);
                    self.sent = self.sent.wrapping_add(count as u32);
                    return Some((OP_DATA, 0));
                }
                Err(error) => {
                    payload.clear();
                    self.failed = !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    );
                }
            }
        }
        // Se avisa antes de que el invitado crea que no cabe nada más.
        let unannounced = self.forwarded.wrapping_sub(self.announced);
        if self.credit_requested || unannounced >= BUFFER_SIZE / 4 {
            return Some((OP_CREDIT_UPDATE, 0));
        }
        None
    }

    fn is_finished(&self) -> bool {
        let closed = self.guest_sends_no_more && self.guest_receives_no_more;
        self.to_host.is_empty() && (closed || self.state == State::Draining)
    }
}

#[derive(Debug)]
enum Source {
    Stream(Arc<UnixStream>),
    Listener(Arc<UnixListener>),
}

/// Qué tiene que pasar fuera para que [`Vsock::service`] vuelva a tener trabajo.
#[derive(Debug, Default)]
pub struct Interest {
    unfinished: bool,
    sources: Vec<(Source, PollFlags)>,
}

impl Interest {
    pub fn wait(&self, waker: &Waker) -> io::Result<()> {
        let sources = self.sources.iter().map(|(source, events)| match source {
            Source::Stream(stream) => (stream.as_fd(), *events),
            Source::Listener(listener) => (listener.as_fd(), *events),
        });
        waker.wait(sources, self.unfinished)
    }
}

/// virtio-vsock con el otro extremo en sockets Unix (ADR 0003).
///
/// Solo se conecta de fuera adentro, y siempre al agente. El trabajo lo hace quien llame a
/// [`Vsock::service`] desde su propio hilo; la vCPU solo le avisa.
#[derive(Debug)]
pub struct Vsock {
    ports: VsockPorts,
    waker: Waker,
    listener: Option<Arc<UnixListener>>,
    incoming: Receiver<UnixStream>,
    guest_ready: bool,
    /// Por puerto del anfitrión, que es distinto en cada una.
    connections: BTreeMap<u32, Connection>,
    next_port: u32,
    last_served: u32,
    resets: VecDeque<Header>,
    payload: Vec<u8>,
}

impl Vsock {
    /// Además del [`Connector`], acepta conexiones de otros procesos por `listener`.
    pub fn new(ports: VsockPorts, listener: Option<UnixListener>) -> io::Result<(Self, Connector)> {
        if let Some(listener) = &listener {
            listener.set_nonblocking(true)?;
        }
        let waker = Waker::new()?;
        let (streams, incoming) = channel();
        let connector = Connector {
            streams,
            waker: waker.clone(),
        };
        let device = Self {
            ports,
            waker,
            listener: listener.map(Arc::new),
            incoming,
            guest_ready: false,
            connections: BTreeMap::new(),
            next_port: FIRST_HOST_PORT,
            last_served: 0,
            resets: VecDeque::new(),
            payload: Vec::new(),
        };
        Ok((device, connector))
    }

    #[must_use]
    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// Mueve todo lo que se pueda mover sin esperar.
    pub fn service(
        &mut self,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<(bool, Interest), QueueError> {
        let [rx, tx, _events] = queues else {
            return Err(QueueError::Request("vsock has exactly three queues"));
        };
        self.accept();
        let mut interrupt = self.receive(tx, ram)?;
        for connection in self.connections.values_mut() {
            connection.flush();
            connection.failed |= connection.is_stalled() && connection.host_hung_up();
        }
        self.sweep();
        let (sent, more) = self.send(rx, ram)?;
        interrupt |= sent;

        let unfinished = more
            || self
                .connections
                .values()
                .any(|connection| connection.failed)
            || (self.resets.len() < MAX_RESETS && tx.pending(ram)? > 0);
        Ok((interrupt, self.interest(unfinished, rx.pending(ram)? > 0)))
    }

    /// Antes de que el agente escuche no se acepta a nadie: las conexiones esperan fuera.
    fn accept(&mut self) {
        while self.guest_ready && self.connections.len() < MAX_CONNECTIONS {
            let stream = match self.incoming.try_recv() {
                Ok(stream) => stream,
                Err(_) => match self.listener.as_ref().map(|listener| listener.accept()) {
                    None => return,
                    Some(Ok((stream, _))) => stream,
                    Some(Err(error)) => match error.kind() {
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted => continue,
                        io::ErrorKind::WouldBlock => return,
                        // Insistir sería dar vueltas en vacío; sin él, a quien llame se le rechaza.
                        _ => {
                            self.listener = None;
                            return;
                        }
                    },
                },
            };
            let Ok(connection) = Connection::new(stream) else {
                continue;
            };
            while self.connections.contains_key(&self.next_port) {
                self.advance_port();
            }
            self.connections.insert(self.next_port, connection);
            self.advance_port();
        }
    }

    fn advance_port(&mut self) {
        self.next_port = self.next_port.checked_add(1).unwrap_or(FIRST_HOST_PORT);
    }

    /// Lo que manda el invitado.
    fn receive(&mut self, tx: &mut Queue, ram: &dyn GuestRam) -> Result<bool, QueueError> {
        let mut interrupt = false;
        while self.resets.len() < MAX_RESETS {
            let Some(chain) = tx.pop(ram)? else { break };
            let mut raw = [0; HEADER_SIZE];
            chain.readable.read(ram, 0, &mut raw)?;
            let header = Header::decode(&raw);
            let len = header.len as usize;
            if len > MAX_PAYLOAD {
                return Err(QueueError::Request("vsock packet too large"));
            }
            let mut payload = std::mem::take(&mut self.payload);
            payload.resize(len, 0);
            chain.readable.read(ram, HEADER_SIZE as u64, &mut payload)?;
            self.dispatch(&header, &payload);
            self.payload = payload;
            interrupt |= tx.complete(ram, &chain, 0)?;
        }
        Ok(interrupt)
    }

    fn dispatch(&mut self, header: &Header, payload: &[u8]) {
        let addressed = header.source_cid == GUEST_CID
            && header.target_cid == HOST_CID
            && header.kind == TYPE_STREAM;
        if addressed && header.op == OP_REQUEST && header.target_port == self.ports.ready {
            self.guest_ready = true;
            // Puede haber conexiones esperando a esto.
            self.waker.wake();
        } else if addressed
            && header.source_port == self.ports.agent
            && let Some(connection) = self.connections.get_mut(&header.target_port)
        {
            connection.receive(header, payload);
            return;
        }
        // Un rechazo no se contesta: los dos lados se quedarían devolviéndoselo.
        if header.op != OP_RESET {
            self.resets.push_back(header.refusal());
        }
    }

    /// Retira las conexiones acabadas y se lo dice al invitado si aún no lo sabe.
    fn sweep(&mut self) {
        let ports = self.ports;
        let resets = &mut self.resets;
        self.connections.retain(|port, connection| {
            let over = connection.failed || connection.is_finished();
            // A quien nunca se llegó a llamar tampoco hay que colgarle.
            if over && !matches!(connection.state, State::New | State::Draining) {
                resets.push_back(Header {
                    source_cid: HOST_CID,
                    target_cid: GUEST_CID,
                    source_port: *port,
                    target_port: ports.agent,
                    kind: TYPE_STREAM,
                    op: OP_RESET,
                    ..Header::default()
                });
            }
            !over
        });
    }

    /// Lo que va hacia el invitado. Devuelve si interrumpirle y si quedó algo por la prisa.
    fn send(&mut self, rx: &mut Queue, ram: &dyn GuestRam) -> Result<(bool, bool), QueueError> {
        let mut interrupt = false;
        for _ in 0..PACKETS_PER_ROUND {
            let Some(chain) = rx.pop(ram)? else {
                return Ok((interrupt, false));
            };
            let capacity = (chain.writable.len() as usize)
                .checked_sub(HEADER_SIZE)
                .filter(|capacity| *capacity > 0)
                .ok_or(QueueError::Request("vsock buffer without room for data"))?;
            self.payload.clear();
            let Some(header) = self.next_packet(capacity) else {
                rx.put_back(chain);
                return Ok((interrupt, false));
            };
            chain.writable.write(ram, 0, &header.encode())?;
            chain
                .writable
                .write(ram, HEADER_SIZE as u64, &self.payload)?;
            interrupt |= rx.complete(ram, &chain, HEADER_SIZE as u32 + header.len)?;
        }
        Ok((interrupt, true))
    }

    /// Por turnos, para que una conexión que no para no deje sin hablar a las demás.
    fn next_packet(&mut self, capacity: usize) -> Option<Header> {
        if let Some(reset) = self.resets.pop_front() {
            return Some(reset);
        }
        let after = (Bound::Excluded(self.last_served), Bound::Unbounded);
        let next = self.connections.range(after).map(|(port, _)| *port);
        let first = self.connections.range(..=self.last_served);
        let turns: Vec<u32> = next.chain(first.map(|(port, _)| *port)).collect();
        for port in turns {
            let Some(connection) = self.connections.get_mut(&port) else {
                continue;
            };
            if let Some((op, flags)) = connection.next_packet(&mut self.payload, capacity) {
                self.last_served = port;
                connection.credit_requested = false;
                connection.announced = connection.forwarded;
                return Some(Header {
                    source_cid: HOST_CID,
                    target_cid: GUEST_CID,
                    source_port: port,
                    target_port: self.ports.agent,
                    len: self.payload.len() as u32,
                    kind: TYPE_STREAM,
                    op,
                    flags,
                    buffer_size: BUFFER_SIZE,
                    forwarded: connection.forwarded,
                });
            }
        }
        None
    }

    fn interest(&self, unfinished: bool, guest_can_receive: bool) -> Interest {
        let mut sources = Vec::new();
        if self.guest_ready
            && self.connections.len() < MAX_CONNECTIONS
            && let Some(listener) = &self.listener
        {
            sources.push((Source::Listener(Arc::clone(listener)), PollFlags::IN));
        }
        for connection in self.connections.values() {
            let mut events = PollFlags::empty();
            if connection.wants_host_data() && connection.credit() > 0 && guest_can_receive {
                events |= PollFlags::IN;
            }
            if !connection.to_host.is_empty() {
                events |= PollFlags::OUT;
            }
            // `poll` avisa siempre de que han colgado: incluir una conexión sin nada pendiente la
            // haría girar en vacío.
            if !events.is_empty() || connection.is_stalled() {
                sources.push((Source::Stream(Arc::clone(&connection.stream)), events));
            }
        }
        Interest {
            unfinished,
            sources,
        }
    }
}

impl VirtioDevice for Vsock {
    fn id(&self) -> u32 {
        DEVICE_ID
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_sizes(&self) -> &'static [u16] {
        &[128, 128, 8]
    }

    fn config(&self) -> Vec<u8> {
        GUEST_CID.to_le_bytes().to_vec()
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

    fn reset(&mut self) {
        self.connections.clear();
        self.resets.clear();
        self.guest_ready = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Driver, Ram};
    use proptest::prelude::*;

    const PORTS: VsockPorts = VsockPorts {
        agent: 50,
        ready: 60,
    };
    const RX_BUFFERS: u64 = 0x1_0000;
    const RX_BUFFER: u32 = 0x1000;
    const TX_BUFFER: u64 = 0x8000;

    /// Un invitado que habla con el dispositivo paquete a paquete.
    struct Guest {
        ram: Ram,
        device: Vsock,
        connector: Connector,
        rx: Driver,
        tx: Driver,
        queues: Vec<Queue>,
        next_rx: u64,
        interest: Interest,
    }

    impl Guest {
        fn new() -> Self {
            let ram = Ram::new(0x4_0000);
            let (device, connector) = Vsock::new(PORTS, None).unwrap();
            let mut rx = Driver::new(&ram, 0x1000, 16);
            let tx = Driver::new(&ram, 0x2000, 16);
            let queues = vec![rx.device_queue(&ram), tx.device_queue(&ram), Queue::new(8)];
            for index in 0..16 {
                let buffer = RX_BUFFERS + index * u64::from(RX_BUFFER);
                rx.add(&ram, &[], &[(buffer, RX_BUFFER)]);
            }
            Self {
                ram,
                device,
                connector,
                rx,
                tx,
                queues,
                next_rx: 0,
                interest: Interest::default(),
            }
        }

        fn service(&mut self) {
            (_, self.interest) = self.device.service(&mut self.queues, &self.ram).unwrap();
        }

        fn send_raw(&mut self, header: Header, payload: &[u8]) {
            self.ram.write(TX_BUFFER, &header.encode()).unwrap();
            self.ram.write(TX_BUFFER + 0x100, payload).unwrap();
            let data = (TX_BUFFER + 0x100, payload.len() as u32);
            self.tx
                .add(&self.ram, &[(TX_BUFFER, HEADER_SIZE as u32), data], &[]);
            self.service();
        }

        fn send(&mut self, op: u16, host_port: u32, flags: u32, forwarded: u32, payload: &[u8]) {
            let header = Header {
                source_cid: GUEST_CID,
                target_cid: HOST_CID,
                source_port: PORTS.agent,
                target_port: host_port,
                len: payload.len() as u32,
                kind: TYPE_STREAM,
                op,
                flags,
                buffer_size: 10_000,
                forwarded,
            };
            self.send_raw(header, payload);
        }

        fn announce(&mut self) {
            let port = PORTS.ready;
            self.send(OP_REQUEST, port, 0, 0, b"");
            assert_eq!(self.receive_ops(), [OP_RESET]);
        }

        fn receive(&mut self) -> Vec<(Header, Vec<u8>)> {
            self.service();
            let mut packets = Vec::new();
            while let Some(len) = self.rx.take_used(&self.ram) {
                let buffer = RX_BUFFERS + (self.next_rx % 16) * u64::from(RX_BUFFER);
                self.next_rx += 1;
                let bytes = self.ram.bytes(buffer, len as usize);
                let header = Header::decode(bytes.first_chunk().unwrap());
                packets.push((header, bytes[HEADER_SIZE..].to_vec()));
                self.rx.add(&self.ram, &[], &[(buffer, RX_BUFFER)]);
                self.service();
            }
            packets
        }

        fn receive_ops(&mut self) -> Vec<u16> {
            self.receive().iter().map(|(header, _)| header.op).collect()
        }

        /// Conexión ya establecida y su puerto en el anfitrión.
        fn connected(&mut self) -> (UnixStream, u32) {
            let stream = self.connector.connect().unwrap();
            let packets = self.receive();
            let [(request, _)] = &packets[..] else {
                panic!("{packets:?}")
            };
            assert_eq!((request.op, request.target_port), (OP_REQUEST, PORTS.agent));
            self.send(OP_RESPONSE, request.source_port, 0, 0, b"");
            stream.set_nonblocking(true).unwrap();
            (stream, request.source_port)
        }
    }

    #[test]
    fn nobody_is_connected_until_the_agent_is_ready() {
        let mut guest = Guest::new();
        let mut early = guest.connector.connect().unwrap();
        early.write_all(b"early").unwrap();
        assert!(guest.receive().is_empty());
        guest.send(OP_REQUEST, PORTS.ready, 0, 0, b"");
        let packets = guest.receive();
        assert_eq!((packets[0].0.op, packets[1].0.op), (OP_RESET, OP_REQUEST));
        guest.send(OP_RESPONSE, packets[1].0.source_port, 0, 0, b"");
        assert_eq!(guest.receive()[0].1, b"early");
    }

    #[test]
    fn data_flows_both_ways_and_both_closes_are_told() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        host.write_all(b"ping").unwrap();
        assert_eq!(guest.receive()[0].1, b"ping");
        guest.send(OP_DATA, port, 0, 4, b"pong");
        let mut out = [0; 8];
        assert_eq!(host.read(&mut out).unwrap(), 4);

        host.shutdown(Shutdown::Write).unwrap();
        let packets = guest.receive();
        assert_eq!(
            (packets[0].0.op, packets[0].0.flags),
            (OP_SHUTDOWN, SHUTDOWN_SEND)
        );
        guest.send(OP_DATA, port, 0, 4, b"bye");
        guest.send(OP_SHUTDOWN, port, SHUTDOWN_SEND | SHUTDOWN_RECEIVE, 4, b"");
        assert_eq!(guest.receive_ops(), [OP_RESET]);
        assert_eq!(host.read(&mut out).unwrap(), 3);
        assert_eq!(host.read(&mut out).unwrap(), 0);
        assert!(guest.device.connections.is_empty());
    }

    #[test]
    fn the_guest_credit_is_never_exceeded() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        host.write_all(&[7; 25_000]).unwrap();
        let total = |packets: Vec<(Header, Vec<u8>)>| packets.iter().map(|p| p.1.len()).sum();
        let mut received: usize = total(guest.receive());
        assert_eq!(received, 10_000);
        guest.send(OP_CREDIT_UPDATE, port, 0, received as u32, b"");
        received += total(guest.receive());
        assert_eq!(received, 20_000);
        guest.send(OP_CREDIT_UPDATE, port, 0, received as u32, b"");
        received += total(guest.receive());
        assert_eq!(received, 25_000);
    }

    #[test]
    fn a_slow_reader_gets_everything_even_after_the_guest_gives_up() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        let mut sent = 0;
        // Más de lo que cabe en el socket, para que quede algo guardado en el dispositivo.
        while guest.device.connections[&port].to_host.len() < 100_000 {
            guest.send(OP_DATA, port, 0, 0, &[9; 0x4000]);
            sent += 0x4000;
        }
        guest.send(OP_SHUTDOWN, port, SHUTDOWN_SEND | SHUTDOWN_RECEIVE, 0, b"");
        guest.send(OP_RESET, port, 0, 0, b"");
        let mut received = 0;
        let mut buffer = vec![0; 0x10000];
        loop {
            match host.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => received += count,
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
            }
            guest.service();
        }
        assert_eq!(received, sent);
        assert!(guest.device.connections.is_empty());
    }

    #[test]
    fn a_guest_that_ignores_our_buffer_is_cut_off() {
        let mut guest = Guest::new();
        guest.announce();
        let (_host, port) = guest.connected();
        for _ in 0..100 {
            guest.send(OP_DATA, port, 0, 0, &[1; 0x4000]);
        }
        assert!(guest.device.connections.is_empty());
        assert!(guest.receive_ops().contains(&OP_RESET));
    }

    #[test]
    fn hanging_up_is_noticed_even_without_credit() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, _) = guest.connected();
        host.write_all(&[7; 25_000]).unwrap();
        guest.receive();
        drop(host);
        guest.interest.wait(&guest.device.waker()).unwrap();
        assert_eq!(guest.receive_ops(), [OP_RESET]);
    }

    #[test]
    fn a_finished_host_does_not_keep_the_worker_spinning() {
        let mut guest = Guest::new();
        guest.announce();
        let (host, _) = guest.connected();
        drop(host);
        assert_eq!(guest.receive_ops(), [OP_SHUTDOWN]);
        assert!(guest.interest.sources.is_empty() && !guest.interest.unfinished);
    }

    #[test]
    fn calls_from_the_guest_are_refused() {
        let mut guest = Guest::new();
        guest.announce();
        guest.send(OP_REQUEST, 22, 0, 0, b"");
        let (reply, _) = guest.receive().remove(0);
        assert_eq!(
            (reply.op, reply.source_port, reply.target_port),
            (OP_RESET, 22, PORTS.agent)
        );
        guest.send(OP_RESET, 22, 0, 0, b"");
        assert!(guest.receive().is_empty());
    }

    #[test]
    fn pending_refusals_are_bounded() {
        let mut guest = Guest::new();
        guest.announce();
        for _ in 0..16 {
            guest.rx.take_used(&guest.ram);
        }
        for _ in 0..MAX_RESETS + 16 {
            guest.send(OP_REQUEST, 22, 0, 0, b"");
        }
        assert!(guest.device.resets.len() <= MAX_RESETS);
    }

    #[derive(Clone, Debug)]
    enum Step {
        Packet(Header, usize),
        HostWrites(usize),
        HostReads,
        HostLeaves,
        Connects,
        Receives,
    }

    fn step() -> impl Strategy<Value = Step> {
        let port = prop_oneof![8 => FIRST_HOST_PORT..FIRST_HOST_PORT + 4, 1 => any::<u32>()];
        let cid = prop_oneof![9 => Just(None), 1 => any::<u64>().prop_map(Some)];
        let number = || prop_oneof![0u32..20_000, any::<u32>()];
        let fields = (
            port,
            cid,
            0u16..9,
            0u32..4,
            number(),
            number(),
            0usize..5000,
        );
        let packet = fields.prop_map(|(port, cid, op, flags, buffer_size, forwarded, len)| {
            let header = Header {
                source_cid: GUEST_CID,
                target_cid: cid.unwrap_or(HOST_CID),
                source_port: PORTS.agent,
                target_port: port,
                len: len as u32,
                kind: TYPE_STREAM,
                op,
                flags,
                buffer_size,
                forwarded,
            };
            Step::Packet(header, len)
        });
        prop_oneof![
            10 => packet,
            3 => (1usize..5000).prop_map(Step::HostWrites),
            2 => Just(Step::HostReads),
            1 => Just(Step::HostLeaves),
            2 => Just(Step::Connects),
            4 => Just(Step::Receives),
        ]
    }

    proptest! {
        #[test]
        fn headers_survive_the_round_trip(raw in any::<[[u8; 11]; 4]>()) {
            let raw: [u8; HEADER_SIZE] = *raw.concat().first_chunk().unwrap();
            prop_assert_eq!(Header::decode(&raw).encode(), raw);
        }

        /// Un invitado que manda lo que le da la gana no rompe nada ni hace crecer la memoria.
        #[test]
        fn any_guest_behaviour_is_contained(steps in prop::collection::vec(step(), 1..80)) {
            let mut guest = Guest::new();
            guest.announce();
            let mut hosts: Vec<UnixStream> = Vec::new();
            for step in steps {
                match step {
                    Step::Packet(header, len) => guest.send_raw(header, &vec![5; len]),
                    Step::HostWrites(len) => if let Some(host) = hosts.last_mut() {
                        let _ = host.write(&vec![6; len]);
                    },
                    Step::HostReads => if let Some(host) = hosts.last_mut() {
                        let _ = host.read(&mut [0; 9000]);
                    },
                    Step::HostLeaves => { hosts.pop(); }
                    Step::Connects => {
                        let host = guest.connector.connect().unwrap();
                        host.set_nonblocking(true).unwrap();
                        hosts.push(host);
                    }
                    Step::Receives => { guest.receive(); }
                }
                prop_assert!(guest.device.resets.len() <= MAX_RESETS + MAX_CONNECTIONS);
                for connection in guest.device.connections.values() {
                    prop_assert!(connection.to_host.len() <= BUFFER_SIZE as usize);
                }
            }
        }
    }
}
