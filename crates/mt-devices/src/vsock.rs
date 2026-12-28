use crate::ram::GuestRam;
use crate::virtio::{Queue, QueueError, VirtioDevice};
use crate::waker::{Interest, Outward, Source, Waker};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::ops::Bound;
use std::os::unix::net::UnixStream;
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
/// Los que admite un estado ajeno: los de arriba más los de las conexiones que cayeran a la vez.
const MAX_SAVED_RESETS: usize = 2 * (MAX_RESETS + MAX_CONNECTIONS);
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
const EVENT_TRANSPORT_RESET: u32 = 0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
        self.hand_over(theirs)?;
        Ok(ours)
    }

    /// Como [`Connector::connect`], con un socket que ya tiene a alguien al otro lado.
    pub fn hand_over(&self, stream: UnixStream) -> io::Result<()> {
        self.streams
            .send(stream)
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
        self.waker.wake();
        Ok(())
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

/// virtio-vsock con el otro extremo en sockets Unix (ADR 0003).
///
/// Solo se conecta de fuera adentro, y siempre al agente. El trabajo se hace
/// en su propio hilo ([`Outward`]).
#[derive(Debug)]
pub struct Vsock {
    ports: VsockPorts,
    waker: Waker,
    incoming: Receiver<UnixStream>,
    guest_ready: bool,
    /// Por puerto del anfitrión, que es distinto en cada una.
    connections: BTreeMap<u32, Connection>,
    next_port: u32,
    last_served: u32,
    resets: VecDeque<Header>,
    warning: Warning,
    payload: Vec<u8>,
}

/// Lo que tiene que saber otro [`Vsock`] para seguir hablando con el mismo invitado. Las conexiones
/// no pasan: su otro extremo es de este proceso.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VsockState {
    guest_ready: bool,
    next_port: u32,
    resets: VecDeque<Header>,
    warning: Warning,
}

/// Aviso al invitado de que sus conexiones se cortaron al congelar la máquina.
///
/// Al leerlo cierra todas las que tenga abiertas. Va por su propia cola, sin orden respecto a los
/// datos, así que no se abre ninguna nueva hasta que conste que lo ha leído: la cerraría también.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Warning {
    NotNeeded,
    Unsent,
    /// Al leerlo, el invitado devuelve el hueco y deja de haber puesto `announced`.
    Unread {
        announced: u16,
    },
}

impl Warning {
    /// Manda el aviso si falta y hay hueco. Devuelve si hay que interrumpir.
    fn advance(&mut self, events: &mut Queue, ram: &dyn GuestRam) -> Result<bool, QueueError> {
        match *self {
            Self::NotNeeded => Ok(false),
            Self::Unread { announced } => {
                if events.announced(ram)? != announced {
                    *self = Self::NotNeeded;
                }
                Ok(false)
            }
            Self::Unsent => {
                let Some(chain) = events.pop(ram)? else {
                    return Ok(false);
                };
                // Antes de entregarlo: el invitado puede leerlo y devolver el hueco al instante.
                let announced = events.announced(ram)?;
                let event = EVENT_TRANSPORT_RESET.to_le_bytes();
                chain.writable.write(ram, 0, &event)?;
                *self = Self::Unread { announced };
                events.complete(ram, &chain, event.len() as u32)
            }
        }
    }
}

impl Vsock {
    pub fn new(ports: VsockPorts) -> io::Result<(Self, Connector)> {
        let waker = Waker::new()?;
        let (streams, incoming) = channel();
        let connector = Connector {
            streams,
            waker: waker.clone(),
        };
        let device = Self {
            ports,
            waker,
            incoming,
            guest_ready: false,
            connections: BTreeMap::new(),
            next_port: FIRST_HOST_PORT,
            last_served: 0,
            resets: VecDeque::new(),
            warning: Warning::NotNeeded,
            payload: Vec::new(),
        };
        Ok((device, connector))
    }

    #[must_use]
    pub fn save(&self) -> VsockState {
        VsockState {
            guest_ready: self.guest_ready,
            // Se sigue contando donde iba: un paquete rezagado de una conexión muerta no puede
            // caer en una nueva con el mismo puerto.
            next_port: self.next_port,
            resets: self.resets.clone(),
            warning: if self.connections.is_empty() {
                self.warning
            } else {
                Warning::Unsent
            },
        }
    }

    /// Sigue donde lo dejó otro. Hay que llamarlo antes de ponerlo en marcha.
    ///
    /// El estado puede venir de un proceso que haya tomado el invitado, así que solo se acepta lo que
    /// este dispositivo pudo guardar.
    pub fn resume(self, state: VsockState) -> Result<Self, QueueError> {
        let only_resets = state
            .resets
            .iter()
            .all(|header| header.op == OP_RESET && header.len == 0);
        if !only_resets
            || state.resets.len() > MAX_SAVED_RESETS
            || state.next_port < FIRST_HOST_PORT
        {
            return Err(QueueError::ForeignState);
        }
        Ok(Self {
            guest_ready: state.guest_ready,
            next_port: state.next_port,
            resets: state.resets,
            warning: state.warning,
            ..self
        })
    }

    /// Mientras no, las conexiones esperan fuera.
    fn is_accepting(&self) -> bool {
        self.guest_ready
            && self.warning == Warning::NotNeeded
            && self.connections.len() < MAX_CONNECTIONS
    }

    fn accept(&mut self) {
        while self.is_accepting() {
            let Ok(stream) = self.incoming.try_recv() else {
                return;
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
        let mut interest = Interest::now(unfinished);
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
                let stream: Source = Arc::clone(&connection.stream) as Source;
                interest.watch(stream, events);
            }
        }
        interest
    }
}

impl Outward for Vsock {
    const NAME: &str = "vsock";

    fn waker(&self) -> Waker {
        self.waker.clone()
    }

    fn service(
        &mut self,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<(bool, Interest), QueueError> {
        let [rx, tx, events] = queues else {
            return Err(QueueError::Request("vsock has exactly three queues"));
        };
        let mut interrupt = self.warning.advance(events, ram)?;
        self.accept();
        interrupt |= self.receive(tx, ram)?;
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

    /// Lo último que mandó el invitado llega a quien siga escuchando, que verá cerrarse la conexión.
    fn drain(&mut self, queues: &mut [Queue], ram: &dyn GuestRam) -> Result<bool, QueueError> {
        let [_rx, tx, _events] = queues else {
            return Err(QueueError::Request("vsock has exactly three queues"));
        };
        self.receive(tx, ram)
    }

    fn reset(&mut self) {
        self.connections.clear();
        self.resets.clear();
        self.warning = Warning::NotNeeded;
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
    const EVENT_BUFFER: u64 = 0x7000;

    /// Un invitado que habla con el dispositivo paquete a paquete.
    struct Guest {
        ram: Ram,
        device: Vsock,
        connector: Connector,
        rx: Driver,
        tx: Driver,
        events: Driver,
        queues: Vec<Queue>,
        next_rx: u64,
        interest: Interest,
    }

    fn from_agent(op: u16, host_port: u32, len: u32) -> Header {
        Header {
            source_cid: GUEST_CID,
            target_cid: HOST_CID,
            source_port: PORTS.agent,
            target_port: host_port,
            len,
            kind: TYPE_STREAM,
            op,
            buffer_size: 10_000,
            ..Header::default()
        }
    }

    impl Guest {
        fn new() -> Self {
            let ram = Ram::new(0x4_0000);
            let (device, connector) = Vsock::new(PORTS).unwrap();
            let mut rx = Driver::new(&ram, 0x1000, 16);
            let tx = Driver::new(&ram, 0x2000, 16);
            let mut events = Driver::new(&ram, 0x3000, 4);
            let queues = [&rx, &tx, &events].map(|driver| driver.device_queue(&ram));
            for _ in 0..4 {
                events.add(&ram, &[], &[(EVENT_BUFFER, 4)]);
            }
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
                events,
                queues: queues.into(),
                next_rx: 0,
                interest: Interest::default(),
            }
        }

        /// Cambia el dispositivo por otro, como al congelar y poner en marcha la máquina.
        fn freeze_and_resume(&mut self) {
            self.device.drain(&mut self.queues, &self.ram).unwrap();
            // Tiene los sockets abiertos, como el hilo del canal, que al congelar ya ha acabado.
            self.interest = Interest::default();
            let state = self.device.save();
            let (device, connector) = Vsock::new(PORTS).unwrap();
            self.device = device.resume(state).unwrap();
            self.connector = connector;
        }

        /// Lee un aviso, si lo hay, y devuelve su hueco como hace Linux.
        fn read_event(&mut self) -> bool {
            let Some(len) = self.events.take_used(&self.ram) else {
                return false;
            };
            assert_eq!((len, self.ram.bytes(EVENT_BUFFER, 4)), (4, vec![0; 4]));
            self.events.add(&self.ram, &[], &[(EVENT_BUFFER, 4)]);
            true
        }

        fn service(&mut self) {
            (_, self.interest) = self.device.service(&mut self.queues, &self.ram).unwrap();
        }

        /// Pone un paquete en la cola sin que el dispositivo lo vea aún.
        fn post(&mut self, header: Header, payload: &[u8]) {
            self.ram.write(TX_BUFFER, &header.encode()).unwrap();
            self.ram.write(TX_BUFFER + 0x100, payload).unwrap();
            let data = (TX_BUFFER + 0x100, payload.len() as u32);
            self.tx
                .add(&self.ram, &[(TX_BUFFER, HEADER_SIZE as u32), data], &[]);
        }

        fn send_raw(&mut self, header: Header, payload: &[u8]) {
            self.post(header, payload);
            self.service();
        }

        fn send(&mut self, op: u16, host_port: u32, flags: u32, forwarded: u32, payload: &[u8]) {
            let header = Header {
                flags,
                forwarded,
                ..from_agent(op, host_port, payload.len() as u32)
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
    fn it_introduces_itself_as_the_channel_it_is() {
        let (device, _connector) = Vsock::new(PORTS).unwrap();
        assert_eq!((device.id(), device.features()), (19, 0));
        assert_eq!(device.queue_sizes(), [128, 128, 8]);
        assert_eq!(device.config(), 3u64.to_le_bytes());
    }

    #[test]
    fn a_refusal_goes_back_to_who_asked() {
        let mut guest = Guest::new();
        let mut header = from_agent(OP_DATA, 7777, 0);
        header.kind = 9;
        guest.send_raw(header, b"");
        let packets = guest.receive();
        let expected = Header {
            source_cid: HOST_CID,
            target_cid: GUEST_CID,
            source_port: 7777,
            target_port: PORTS.agent,
            kind: 9,
            op: OP_RESET,
            ..Header::default()
        };
        assert_eq!(packets, [(expected, Vec::new())]);
    }

    #[test]
    fn a_packet_for_someone_else_never_reaches_a_connection() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        let good = from_agent(OP_DATA, port, 4);
        for header in [
            Header {
                source_cid: 9,
                ..good
            },
            Header {
                target_cid: 9,
                ..good
            },
            Header { kind: 9, ..good },
            Header {
                source_port: 9,
                ..good
            },
            Header {
                target_port: 9,
                ..good
            },
        ] {
            guest.send_raw(header, b"fake");
            assert_eq!(guest.receive_ops(), [OP_RESET], "{header:?}");
        }
        let nothing = host.read(&mut [0; 8]).unwrap_err();
        assert_eq!(nothing.kind(), io::ErrorKind::WouldBlock);
        guest.send_raw(good, b"real");
        assert_eq!(host.read(&mut [0; 8]).unwrap(), 4);
    }

    #[test]
    fn only_a_call_to_its_port_says_the_agent_is_ready() {
        let mut guest = Guest::new();
        let _host = guest.connector.connect().unwrap();
        let good = from_agent(OP_REQUEST, PORTS.ready, 0);
        for header in [
            Header {
                source_cid: 9,
                ..good
            },
            Header {
                op: OP_DATA,
                ..good
            },
            Header {
                target_port: 9,
                ..good
            },
        ] {
            guest.send_raw(header, b"");
            assert_eq!(guest.receive_ops(), [OP_RESET], "{header:?}");
        }
        guest.send_raw(good, b"");
        assert_eq!(guest.receive_ops(), [OP_RESET, OP_REQUEST]);
    }

    #[test]
    fn a_cut_names_the_connection() {
        let mut guest = Guest::new();
        guest.announce();
        let (_host, port) = guest.connected();
        // Contestar dos veces no tiene sentido.
        guest.send(OP_RESPONSE, port, 0, 0, b"");
        let expected = Header {
            source_cid: HOST_CID,
            target_cid: GUEST_CID,
            source_port: port,
            target_port: PORTS.agent,
            kind: TYPE_STREAM,
            op: OP_RESET,
            ..Header::default()
        };
        assert_eq!(guest.receive(), [(expected, Vec::new())]);
    }

    #[test]
    fn the_largest_packet_goes_through() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        guest.send(OP_DATA, port, 0, 0, &[5; 0x4000]);
        let mut out = vec![0; 0x4000];
        host.read_exact(&mut out).unwrap();
        assert!(out == [5; 0x4000]);
        let full = from_agent(OP_DATA, port, MAX_PAYLOAD as u32);
        guest.ram.write(TX_BUFFER, &full.encode()).unwrap();
        let parts = [(TX_BUFFER, HEADER_SIZE as u32), (0x2_0000, full.len)];
        guest.tx.add(&guest.ram, &parts, &[]);
        guest.service();
        host.read_exact(&mut out).unwrap();
        // Solo la cabecera, que miente sobre lo que trae.
        guest.post(from_agent(OP_DATA, port, MAX_PAYLOAD as u32 + 1), b"");
        let result = guest.device.service(&mut guest.queues, &guest.ram);
        assert!(matches!(
            result,
            Err(QueueError::Request("vsock packet too large"))
        ));
    }

    #[test]
    fn whatever_moves_is_told_to_the_guest() {
        let mut guest = Guest::new();
        let moved = |guest: &mut Guest| {
            let (interrupt, _) = guest.device.service(&mut guest.queues, &guest.ram).unwrap();
            interrupt
        };
        assert!(!moved(&mut guest));
        guest.announce();
        // Solo lo que ha mandado él: no hay nada que contestar.
        let (mut host, port) = guest.connected();
        guest.post(from_agent(OP_DATA, port, 4), b"ping");
        assert!(moved(&mut guest));
        assert!(!moved(&mut guest));
        // Y solo lo que llega de fuera.
        host.write_all(b"pong").unwrap();
        assert!(moved(&mut guest));
        assert!(!moved(&mut guest));
    }

    #[test]
    fn only_so_many_are_attended_at_once() {
        let mut guest = Guest::new();
        guest.announce();
        let hosts: Vec<_> = (0..MAX_CONNECTIONS + 1)
            .map(|_| guest.connector.connect().unwrap())
            .collect();
        guest.receive();
        assert_eq!(guest.device.connections.len(), MAX_CONNECTIONS);
        // El que espera fuera entra cuando otro se va.
        let port = *guest.device.connections.keys().next().unwrap();
        guest.send(OP_RESET, port, 0, 0, b"");
        guest.receive();
        assert_eq!(guest.device.connections.len(), MAX_CONNECTIONS);
        assert!(!guest.device.connections.contains_key(&port));
        drop(hosts);
    }

    #[test]
    fn what_did_not_fit_in_a_round_is_not_forgotten() {
        let mut guest = Guest::new();
        guest.announce();
        while guest.device.resets.len() < MAX_RESETS {
            guest.send(OP_DATA, 9, 0, 0, b"");
        }
        guest.post(from_agent(OP_DATA, 9, 0), b"");
        guest.service();
        assert!(
            !guest.interest.is_due().unwrap(),
            "trying again makes no room"
        );
        assert!(guest.receive().len() > MAX_RESETS);
        assert!(guest.device.resets.is_empty());
    }

    /// Cambia el sitio que ofrece el invitado por `count` búferes de `len` bytes.
    fn offer(guest: &mut Guest, count: usize, len: u32) {
        guest.rx = Driver::new(&guest.ram, 0x4000, 128);
        for _ in 0..count {
            guest.rx.add(&guest.ram, &[], &[(RX_BUFFERS, len)]);
        }
        guest.queues[0] = guest.rx.device_queue(&guest.ram);
    }

    #[test]
    fn a_round_that_ends_early_asks_for_another() {
        let refusal = from_agent(OP_RESET, 9, 0);
        let mut guest = Guest::new();
        offer(&mut guest, 100, RX_BUFFER);
        guest.device.resets.extend([refusal; 100]);
        guest.service();
        assert_eq!(guest.device.resets.len(), 100 - PACKETS_PER_ROUND);
        assert!(guest.interest.is_due().unwrap(), "there is more to send");
        guest.service();
        assert!(guest.device.resets.is_empty());
        assert!(!guest.interest.is_due().unwrap());

        // Al empezar no se podía atender al invitado; al acabar, sí.
        offer(&mut guest, 1, RX_BUFFER);
        guest.device.resets.extend([refusal; MAX_RESETS]);
        guest.post(from_agent(OP_DATA, 9, 0), b"");
        guest.service();
        assert!(guest.interest.is_due().unwrap(), "there is more to receive");
    }

    #[test]
    fn what_the_guest_has_no_room_for_wakes_nobody() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, _port) = guest.connected();
        offer(&mut guest, 0, 0);
        host.write_all(b"ping").unwrap();
        guest.service();
        assert!(!guest.interest.is_due().unwrap(), "no buffers");

        // Y con búferes, pero sin que el programa de dentro lea lo que ya tiene.
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, _port) = guest.connected();
        host.write_all(&[7; 10_001]).unwrap();
        let received: usize = guest.receive().iter().map(|(_, data)| data.len()).sum();
        assert_eq!(received, 10_000);
        guest.service();
        assert!(!guest.interest.is_due().unwrap(), "no credit");
    }

    #[test]
    fn a_buffer_where_no_data_fits_is_an_error() {
        for (len, fits) in [(HEADER_SIZE as u32, false), (HEADER_SIZE as u32 + 1, true)] {
            let mut guest = Guest::new();
            offer(&mut guest, 1, len);
            let result = guest.device.service(&mut guest.queues, &guest.ram);
            assert_eq!(result.is_ok(), fits, "{len}");
        }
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
    fn it_listens_only_to_what_it_can_move() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        guest.service();
        assert!(!guest.interest.is_due().unwrap(), "nothing to do");
        host.write_all(b"ping").unwrap();
        assert!(guest.interest.is_due().unwrap());
        assert_eq!(guest.receive()[0].1, b"ping");
        assert!(!guest.interest.is_due().unwrap());
        // Con algo guardado, lo que cuenta es que fuera haya sitio.
        while guest.device.connections[&port].to_host.is_empty() {
            guest.send(OP_DATA, port, 0, 4, &[9; 0x4000]);
        }
        assert!(!guest.interest.is_due().unwrap(), "nobody has read");
        while host.read(&mut [0; 0x4000]).is_ok() {}
        assert!(guest.interest.is_due().unwrap());
    }

    #[test]
    fn a_driver_that_starts_again_finds_nothing_of_before() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, _) = guest.connected();
        guest.device.reset();
        let _new = guest.connector.connect().unwrap();
        assert!(guest.receive().is_empty(), "the agent is not ready yet");
        assert_eq!(host.read(&mut [0; 8]).unwrap(), 0);
        guest.send(OP_REQUEST, PORTS.ready, 0, 0, b"");
        assert_eq!(guest.receive_ops(), [OP_RESET, OP_REQUEST]);
    }

    #[test]
    fn a_guest_that_stops_sending_still_receives() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        guest.send(OP_DATA, port, 0, 0, b"last");
        guest.send(OP_SHUTDOWN, port, SHUTDOWN_SEND, 0, b"");
        let mut out = Vec::new();
        host.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"last");
        host.write_all(b"still").unwrap();
        assert_eq!(guest.receive()[0].1, b"still");
        // Ha dicho que no mandaría más: si lo hace, se le corta.
        guest.send(OP_DATA, port, 0, 0, b"more");
        assert_eq!(guest.receive_ops(), [OP_RESET]);
    }

    #[test]
    fn a_guest_that_stops_receiving_still_sends() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        guest.send(OP_SHUTDOWN, port, SHUTDOWN_RECEIVE, 0, b"");
        host.write_all(b"nobody hears this").unwrap();
        assert!(guest.receive().is_empty());
        guest.send(OP_DATA, port, 0, 0, b"still");
        let mut out = [0; 8];
        assert_eq!(host.read(&mut out).unwrap(), 5);
        assert_eq!(&out[..5], b"still");
    }

    #[test]
    fn the_guest_hears_about_room_when_it_asks_or_runs_low() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        guest.send(OP_CREDIT_REQUEST, port, 0, 0, b"");
        let packets = guest.receive();
        let [(answer, _)] = &packets[..] else {
            panic!("{packets:?}")
        };
        assert_eq!(answer.op, OP_CREDIT_UPDATE);
        assert_eq!((answer.buffer_size, answer.forwarded), (256 << 10, 0));

        // Un cuarto del sitio, en cuatro veces.
        let mut buffer = vec![0; 0x4000];
        for turn in 1..=4 {
            guest.send(OP_DATA, port, 0, 0, &[1; 0x4000]);
            host.read_exact(&mut buffer).unwrap();
            let packets = guest.receive();
            let told: Vec<u32> = packets.iter().map(|(header, _)| header.forwarded).collect();
            let expected: &[u32] = if turn == 4 { &[4 * 0x4000] } else { &[] };
            assert_eq!(told, expected, "turn {turn}");
        }
    }

    #[test]
    fn sending_to_someone_who_left_cuts_the_connection() {
        let mut guest = Guest::new();
        guest.announce();
        let (host, port) = guest.connected();
        drop(host);
        guest.send(OP_DATA, port, 0, 0, b"anyone?");
        assert!(guest.receive_ops().contains(&OP_RESET));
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
        assert!(guest.interest.is_idle());
    }

    #[test]
    fn freezing_cuts_connections_and_the_guest_hears_before_any_new_one() {
        let mut guest = Guest::new();
        guest.announce();
        let (mut host, port) = guest.connected();
        // Mandado justo antes de parar: el dispositivo aún no lo ha visto.
        guest.post(from_agent(OP_DATA, port, 4), b"last");
        guest.freeze_and_resume();
        let mut out = Vec::new();
        host.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"last");

        let _new = guest.connector.connect().unwrap();
        assert!(guest.receive().is_empty(), "the guest would cut it off");
        assert!(guest.interest.is_idle());
        assert!(guest.read_event());
        let packets = guest.receive();
        assert_eq!(packets[0].0.op, OP_REQUEST);
        assert_ne!(packets[0].0.source_port, port);
        assert!(!guest.read_event());
    }

    #[test]
    fn state_this_device_could_not_have_saved_is_refused() {
        let saved = || {
            let mut guest = Guest::new();
            guest.send(OP_DATA, 7777, 0, 0, b"");
            let refusal = from_agent(OP_REQUEST, 7777, 0).refusal();
            guest.device.resets.push_back(refusal);
            guest.device.save()
        };
        let resume = |state| Vsock::new(PORTS).unwrap().0.resume(state).map(|_| ());
        assert_eq!(resume(saved()), Ok(()));
        let mut state = saved();
        state.resets[0].len = u32::MAX;
        assert_eq!(resume(state), Err(QueueError::ForeignState));
        let mut state = saved();
        state.resets[0].op = OP_DATA;
        assert_eq!(resume(state), Err(QueueError::ForeignState));
        let mut state = saved();
        state.next_port = 0;
        assert_eq!(resume(state), Err(QueueError::ForeignState));
        let mut state = saved();
        state.resets = vec![state.resets[0]; MAX_SAVED_RESETS].into();
        assert_eq!(resume(state.clone()), Ok(()));
        state.resets.push_back(state.resets[0]);
        assert_eq!(resume(state), Err(QueueError::ForeignState));
    }

    #[test]
    fn freezing_again_before_the_guest_hears_keeps_waiting() {
        let mut guest = Guest::new();
        guest.announce();
        let _host = guest.connected();
        // La primera vez, antes de que dé tiempo a mandar el aviso; la segunda, ya mandado.
        guest.freeze_and_resume();
        guest.freeze_and_resume();
        guest.service();
        guest.freeze_and_resume();
        let _new = guest.connector.connect().unwrap();
        assert!(guest.receive().is_empty());
        assert!(guest.read_event());
        assert_eq!(guest.receive_ops(), [OP_REQUEST]);
        assert!(!guest.read_event());
    }

    #[test]
    fn an_announcement_made_while_freezing_is_not_lost() {
        let mut guest = Guest::new();
        guest.post(from_agent(OP_REQUEST, PORTS.ready, 0), b"");
        guest.freeze_and_resume();
        let _new = guest.connector.connect().unwrap();
        assert_eq!(guest.receive_ops(), [OP_RESET, OP_REQUEST]);
        assert!(!guest.read_event(), "there was nothing to cut");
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
        Freezes,
        ReadsEvent,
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
            1 => Just(Step::Freezes),
            1 => Just(Step::ReadsEvent),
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
                    Step::Freezes => guest.freeze_and_resume(),
                    Step::ReadsEvent => { guest.read_event(); }
                }
                prop_assert!(guest.device.resets.len() <= MAX_RESETS + MAX_CONNECTIONS);
                for connection in guest.device.connections.values() {
                    prop_assert!(connection.to_host.len() <= BUFFER_SIZE as usize);
                }
            }
        }
    }
}
