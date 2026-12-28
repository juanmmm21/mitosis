//! TCP terminado aquí mismo: por dentro se habla segmento a segmento con el invitado y por fuera hay un
//! socket normal, ya conectado, que ha abierto otro.
//!
//! Entre los dos solo hay memoria, así que no hay red que cuidar: ni control de congestión ni nada
//! opcional. El invitado sí puede tirar lo que le llega, por falta de sitio, y por eso se repite.

use super::line::{Operator, Request};
use super::segment::{ACK, FIN, Flow, PSH, RST, Reply, SYN, Segment};
use crate::waker::{Interest, Source};
use rustix::event::PollFlags;
use rustix::net::sockopt::set_socket_linger;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Conexiones a la vez, contando las que se están abriendo y los cortes sin entregar.
const MAX_CONNECTIONS: usize = 64;
/// Lo que se guarda en cada sentido. Es lo más que se puede anunciar sin escalar la ventana, y con el
/// invitado a unos microsegundos no hace falta más.
const BUFFER_SIZE: usize = u16::MAX as usize;
/// Lo que cabe en 1500 bytes sin las cabeceras.
const MAX_SEGMENT: u16 = 1460;
/// Lo que manda el protocolo si el otro lado no dice nada.
const DEFAULT_SEGMENT: u16 = 536;
/// Quien pida menos solo quiere dar trabajo.
const MIN_SEGMENT: u16 = 64;

/// Por encima de lo que Linux puede tardar en confirmar algo que ya tiene.
const RETRY: Duration = Duration::from_millis(500);
/// Cada cuánto se pregunta si sigue ahí a quien no tiene nada que confirmar.
const PROBE: Duration = Duration::from_secs(10);
/// Intentos seguidos sin respuesta antes de darlo por perdido: algo menos de un minuto.
const MAX_TRIES: u32 = 8;

/// Una conexión que el invitado tiene que dar por cortada.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Cut {
    flow: Flow,
    sequence: u32,
    acknowledged: u32,
}

impl Cut {
    fn seal(&self) -> Vec<u8> {
        let reply = Reply {
            sequence: self.sequence,
            acknowledged: self.acknowledged,
            flags: RST | ACK,
            window: 0,
            max_segment: None,
        };
        reply.seal(&self.flow, [&[], &[]])
    }
}

/// Una conexión pedida fuera y sin contestar.
#[derive(Debug)]
struct Pending {
    id: u32,
    /// Lo que se le confirmará al invitado.
    received: u32,
    window: u16,
    max_segment: u16,
}

impl Pending {
    fn cut(&self, flow: Flow) -> Cut {
        Cut {
            flow,
            sequence: 0,
            acknowledged: self.received,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Greeting {
    Unsent,
    Sent,
    Confirmed,
}

#[derive(Debug)]
struct Connection {
    socket: Arc<TcpStream>,
    greeting: Greeting,
    max_segment: usize,

    /// Datos del invitado que fuera aún no han admitido.
    to_host: VecDeque<u8>,
    /// Siguiente número que se espera de él.
    received: u32,
    /// Hasta dónde se le ha dicho que puede mandar.
    announced: u32,
    guest_finished: bool,
    write_closed: bool,
    ack_due: bool,

    /// Datos para el invitado, desde el primero sin confirmar.
    to_guest: VecDeque<u8>,
    /// Número de ese primero.
    confirmed: u32,
    /// Cuánto se ha mandado a partir de ahí en este intento, y lo más que se ha llegado a mandar. El
    /// cierre cuenta como un byte más detrás de los datos.
    sent: usize,
    farthest: usize,
    window: usize,
    host_finished: bool,
    /// El invitado ya ha confirmado el cierre.
    end_confirmed: bool,

    timer: Option<Instant>,
    tries: u32,
    probe_due: bool,
    failed: bool,
}

impl Connection {
    fn new(socket: TcpStream, pending: &Pending, sequence: u32) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        // Cerrar así corta en vez de despedirse. Vale también si muere el proceso: fuera nadie toma por
        // entero algo que se quedó a medias. Las que acaban bien lo quitan antes.
        set_socket_linger(&socket, Some(Duration::ZERO))?;
        Ok(Self {
            socket: Arc::new(socket),
            greeting: Greeting::Unsent,
            max_segment: usize::from(pending.max_segment),
            to_host: VecDeque::new(),
            received: pending.received,
            announced: pending.received,
            guest_finished: false,
            write_closed: false,
            ack_due: false,
            to_guest: VecDeque::new(),
            confirmed: sequence,
            sent: 0,
            farthest: 0,
            window: usize::from(pending.window),
            host_finished: false,
            end_confirmed: false,
            timer: None,
            tries: 0,
            probe_due: false,
            failed: false,
        })
    }

    fn receive(&mut self, segment: &Segment<'_>) {
        if !segment.has(ACK) || segment.has(SYN) {
            return;
        }
        let confirmed = segment.acknowledged.wrapping_sub(self.confirmed) as usize;
        match self.greeting {
            Greeting::Confirmed if confirmed <= self.farthest => {
                self.confirm(confirmed);
                self.window = usize::from(segment.window);
            }
            // Un número viejo o inventado; los datos que traiga valen igual.
            Greeting::Confirmed => {}
            Greeting::Sent if confirmed == 1 => {
                self.greeting = Greeting::Confirmed;
                self.confirmed = segment.acknowledged;
                self.window = usize::from(segment.window);
                self.timer = None;
            }
            Greeting::Sent | Greeting::Unsent => return,
        }
        self.tries = 0;

        // Todo lo que no sea una simple confirmación al día se contesta: puede ser una pregunta.
        let ends = segment.has(FIN);
        self.ack_due |= segment.sequence != self.received || !segment.data.is_empty() || ends;
        // Puede repetir algo que ya se tiene. Lo que se adelante no se guarda: lo volverá a mandar.
        let repeated = self.received.wrapping_sub(segment.sequence) as usize;
        let Some(new) = segment
            .data
            .get(repeated..)
            .filter(|_| !self.guest_finished)
        else {
            return;
        };
        let taken = new.len().min(self.room());
        self.to_host.extend(&new[..taken]);
        self.received = self.received.wrapping_add(taken as u32);
        if ends && taken == new.len() {
            self.guest_finished = true;
            self.received = self.received.wrapping_add(1);
        }
    }

    fn confirm(&mut self, count: usize) {
        let data = count.min(self.to_guest.len());
        self.to_guest.drain(..data);
        self.end_confirmed |= count > data;
        self.confirmed = self.confirmed.wrapping_add(count as u32);
        self.sent = self.sent.saturating_sub(count);
        self.farthest -= count;
        if count > 0 || self.farthest == 0 {
            self.timer = None;
        }
    }

    /// Lo que aún cabe del invitado.
    fn room(&self) -> usize {
        BUFFER_SIZE - self.to_host.len()
    }

    /// Entrega fuera lo que admita el socket.
    fn flush(&mut self) {
        while !self.to_host.is_empty() {
            match (&*self.socket).write(self.to_host.as_slices().0) {
                Ok(0) => self.failed = true,
                Ok(count) => {
                    self.to_host.drain(..count);
                    continue;
                }
                Err(error) => self.failed |= !is_passing(&error),
            }
            return;
        }
        if self.guest_finished && !self.write_closed {
            self.write_closed = true;
            // Si el otro lado ya se fue, no queda nadie a quien decírselo.
            let _ = self.socket.shutdown(Shutdown::Write);
        }
    }

    /// Cuánto se puede leer de fuera: nunca más de lo que el invitado admite ya.
    fn wanted(&self) -> usize {
        if self.greeting != Greeting::Confirmed || self.host_finished {
            return 0;
        }
        self.window.saturating_sub(self.to_guest.len())
    }

    fn fill(&mut self, scratch: &mut Vec<u8>) {
        let wanted = self.wanted();
        if wanted == 0 || self.failed {
            return;
        }
        scratch.resize(BUFFER_SIZE, 0);
        match (&*self.socket).read(&mut scratch[..wanted]) {
            Ok(0) => self.host_finished = true,
            Ok(count) => self.to_guest.extend(&scratch[..count]),
            Err(error) => self.failed |= !is_passing(&error),
        }
    }

    /// Cuánto se espera al invitado antes de insistir, si es que se le espera.
    fn patience(&self) -> Option<Duration> {
        if self.greeting == Greeting::Sent || self.farthest > 0 {
            return Some((RETRY * 2u32.saturating_pow(self.tries)).min(PROBE));
        }
        // Sin sitio, la noticia de que ya lo hay podría perderse. Y quien cerró su lado puede haberse ido
        // del todo sin que nadie lo note.
        let could_be_gone = self.window == 0 || self.guest_finished;
        let is_quiet = self.greeting == Greeting::Confirmed && !self.end_confirmed;
        (is_quiet && could_be_gone).then_some(PROBE)
    }

    fn set_timer(&mut self, now: Instant) {
        if let Some(patience) = self.patience() {
            self.timer.get_or_insert(now + patience);
        }
    }

    fn check_timer(&mut self, now: Instant) {
        // Lo que acaba de llegar puede haberlo quitado sin que haya nada nuevo que mandar.
        self.set_timer(now);
        if self.timer.is_none_or(|timer| timer > now) {
            return;
        }
        self.timer = None;
        self.tries += 1;
        self.failed |= self.tries > MAX_TRIES;
        self.sent = 0;
        if self.greeting == Greeting::Sent {
            self.greeting = Greeting::Unsent;
        }
        // Si no hay nada que repetir, o no le cabe, hay que hacerle hablar.
        self.probe_due = self.farthest == 0 || self.window == 0;
    }

    /// El siguiente segmento que hay que mandarle, si hay alguno.
    fn next_packet(&mut self, flow: &Flow, now: Instant) -> Option<Vec<u8>> {
        let was_quiet = self.farthest == 0;
        let packet = self.compose(flow)?;
        if was_quiet && self.farthest > 0 {
            self.timer = None;
        }
        self.set_timer(now);
        Some(packet)
    }

    fn compose(&mut self, flow: &Flow) -> Option<Vec<u8>> {
        // Detrás de todo lo mandado, que es donde van los segmentos sin nada.
        let mut offset = self.farthest;
        let mut flags = ACK;
        let mut len = 0;
        let mut max_segment = None;
        let unsent = self.to_guest.len().saturating_sub(self.sent);
        let allowed = self.window.saturating_sub(self.sent);
        let sendable = unsent.min(allowed).min(self.max_segment);
        match self.greeting {
            Greeting::Sent => return None,
            Greeting::Unsent => {
                self.greeting = Greeting::Sent;
                flags |= SYN;
                max_segment = Some(MAX_SEGMENT);
            }
            Greeting::Confirmed if sendable > 0 => {
                (offset, len) = (self.sent, sendable);
                self.sent += len;
                if self.sent == self.to_guest.len() {
                    flags |= PSH;
                }
            }
            Greeting::Confirmed
                if self.host_finished
                    && !self.end_confirmed
                    && self.sent == self.to_guest.len() =>
            {
                offset = self.sent;
                self.sent += 1;
                flags |= FIN;
            }
            Greeting::Confirmed if self.probe_due => {}
            Greeting::Confirmed if self.ack_due || self.has_opened() => {}
            Greeting::Confirmed => return None,
        }
        let mut sequence = self.confirmed.wrapping_add(offset as u32);
        if std::mem::take(&mut self.probe_due) && len == 0 && flags == ACK {
            // Uno que ya tiene: TCP obliga a contestar diciendo por dónde va.
            sequence = self.confirmed.wrapping_sub(1);
        }
        self.farthest = self.farthest.max(self.sent);
        self.ack_due = false;
        let window = self.room() as u16;
        self.announced = self.received.wrapping_add(u32::from(window));
        let reply = Reply {
            sequence,
            acknowledged: self.received,
            flags,
            window,
            max_segment,
        };
        // Los datos pueden estar partidos en dos trozos.
        let (front, back) = self.to_guest.as_slices();
        let part = |slice: &[u8], start: usize| {
            let from = offset.saturating_sub(start).min(slice.len());
            let to = (offset + len).saturating_sub(start).min(slice.len());
            from..to
        };
        let data = [&front[part(front, 0)], &back[part(back, front.len())]];
        Some(reply.seal(flow, data))
    }

    /// Cabe bastante más de lo que se le ha dicho.
    fn has_opened(&self) -> bool {
        let edge = self.received.wrapping_add(self.room() as u32);
        edge.wrapping_sub(self.announced) as usize >= BUFFER_SIZE / 2
    }

    fn is_finished(&self) -> bool {
        self.end_confirmed && self.write_closed && !self.ack_due
    }

    /// La suelta sin cortar: lo que quede de camino hacia fuera llega.
    fn part(&self) {
        // Solo puede fallar con un descriptor que no sea un socket.
        let _ = set_socket_linger(&*self.socket, None);
    }

    fn cut(&self, flow: Flow) -> Cut {
        Cut {
            flow,
            sequence: self.confirmed.wrapping_add(self.farthest as u32),
            acknowledged: self.received,
        }
    }
}

fn is_passing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Todas las conexiones del invitado.
#[derive(Debug)]
pub(super) struct Tcp {
    pending: BTreeMap<Flow, Pending>,
    connections: BTreeMap<Flow, Connection>,
    cuts: VecDeque<Cut>,
    next_sequence: u32,
    last_served: Flow,
    scratch: Vec<u8>,
}

impl Tcp {
    pub fn new() -> Self {
        let nobody = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
        Self {
            pending: BTreeMap::new(),
            connections: BTreeMap::new(),
            cuts: VecDeque::new(),
            next_sequence: 0,
            last_served: Flow {
                guest: nobody,
                remote: nobody,
            },
            scratch: Vec::new(),
        }
    }

    /// Lo que hay que cortar en quien despierte de una copia de esta máquina: todo.
    pub fn save(&self) -> Vec<Cut> {
        let pending = self
            .pending
            .iter()
            .map(|(flow, pending)| pending.cut(*flow));
        let connections = self.connections.iter();
        let open = connections.map(|(flow, connection)| connection.cut(*flow));
        self.cuts
            .iter()
            .cloned()
            .chain(pending)
            .chain(open)
            .collect()
    }

    /// Devuelve `false` si son más de las que puede haber.
    #[must_use]
    pub fn resume(&mut self, cuts: Vec<Cut>) -> bool {
        let fits = cuts.len() <= MAX_CONNECTIONS;
        self.cuts = cuts.into();
        fits
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.connections.clear();
        self.cuts.clear();
    }

    /// Atiende un segmento. `false` si no es de ninguna conexión ni puede abrir una.
    pub fn receive(&mut self, segment: &Segment<'_>, operator: &mut Operator) -> bool {
        let flow = segment.flow;
        if segment.flags & (SYN | ACK | RST | FIN) == SYN {
            return self.open(segment, operator);
        }
        if segment.has(RST) {
            // Al soltar el socket, el corte llega también fuera.
            let known = self.pending.remove(&flow).is_some();
            return self.connections.remove(&flow).is_some() || known;
        }
        if let Some(connection) = self.connections.get_mut(&flow) {
            connection.receive(segment);
            return true;
        }
        self.pending.contains_key(&flow)
    }

    fn open(&mut self, segment: &Segment<'_>, operator: &mut Operator) -> bool {
        let flow = segment.flow;
        let received = segment.sequence.wrapping_add(1);
        let pending = self.pending.get(&flow).map(|pending| pending.received);
        let connection = self.connections.get(&flow);
        let opening = connection.filter(|connection| connection.greeting != Greeting::Confirmed);
        if pending.or(opening.map(|opening| opening.received)) == Some(received) {
            // Repite porque aún no se le ha contestado.
            return true;
        }
        // Con otro número es una conexión nueva: de la anterior ya no se acuerda.
        self.pending.remove(&flow);
        self.connections.remove(&flow);

        let count = self.pending.len() + self.connections.len() + self.cuts.len();
        if count >= MAX_CONNECTIONS {
            return false;
        }
        let Some(id) = operator.call(&Request::Connect(flow.remote)) else {
            return false;
        };
        let max_segment = segment.max_segment().unwrap_or(DEFAULT_SEGMENT);
        let pending = Pending {
            id,
            received,
            window: segment.window,
            max_segment: max_segment.clamp(MIN_SEGMENT, MAX_SEGMENT),
        };
        self.pending.insert(flow, pending);
        true
    }

    /// Mueve todo lo que se pueda mover sin esperar.
    pub fn advance(&mut self, now: Instant) {
        for connection in self.connections.values_mut() {
            connection.check_timer(now);
            connection.flush();
            connection.fill(&mut self.scratch);
        }
        self.sweep();
    }

    /// La contestación a la llamada `id`.
    pub fn connected(&mut self, id: u32, stream: Option<TcpStream>) {
        let mut pending = self.pending.iter();
        let flow = pending.find(|(_, pending)| pending.id == id);
        // Puede que el invitado ya no la quiera.
        let Some(flow) = flow.map(|(flow, _)| *flow) else {
            return;
        };
        let Some(pending) = self.pending.remove(&flow) else {
            return;
        };
        // Nadie más que nosotros habla con el invitado, así que no hace falta que sea impredecible.
        let sequence = self.next_sequence;
        self.next_sequence = sequence.wrapping_add(1 << 20);
        match stream.and_then(|stream| Connection::new(stream, &pending, sequence).ok()) {
            Some(connection) => {
                self.connections.insert(flow, connection);
            }
            None => self.cuts.push_back(pending.cut(flow)),
        }
    }

    /// Las llamadas pendientes ya no las contestará nadie.
    pub fn abandon(&mut self) {
        while let Some((flow, pending)) = self.pending.pop_first() {
            self.cuts.push_back(pending.cut(flow));
        }
    }

    /// Retira las conexiones acabadas.
    pub fn sweep(&mut self) {
        let cuts = &mut self.cuts;
        self.connections.retain(|flow, connection| {
            if connection.failed {
                cuts.push_back(connection.cut(*flow));
                return false;
            }
            let finished = connection.is_finished();
            if finished {
                connection.part();
            }
            !finished
        });
    }

    /// Lo siguiente para el invitado. Por turnos, para que una conexión que no para no calle a las demás.
    pub fn next_packet(&mut self, now: Instant) -> Option<Vec<u8>> {
        if let Some(cut) = self.cuts.pop_front() {
            return Some(cut.seal());
        }
        let last = self.last_served;
        for turn in [
            (Bound::Excluded(last), Bound::Unbounded),
            (Bound::Unbounded, Bound::Included(last)),
        ] {
            for (flow, connection) in self.connections.range_mut(turn) {
                if let Some(packet) = connection.next_packet(flow, now) {
                    self.last_served = *flow;
                    return Some(packet);
                }
            }
        }
        None
    }

    pub fn watch(&self, interest: &mut Interest) {
        for connection in self.connections.values() {
            let mut events = PollFlags::empty();
            if connection.wanted() > 0 {
                events |= PollFlags::IN;
            }
            if !connection.to_host.is_empty() {
                events |= PollFlags::OUT;
            }
            // `poll` avisa siempre de que han colgado: incluir una sin nada que mover la haría girar en
            // vacío.
            if !events.is_empty() {
                interest.watch(Arc::clone(&connection.socket) as Source, events);
            }
            if let Some(timer) = connection.timer {
                interest.wake_at(timer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::line::{HungUp, Line, Reply as Told, Switchboard};
    use super::super::segment::tests::{FLOW, body, segment};
    use super::*;
    use proptest::prelude::*;
    use rustix::net::sockopt::set_socket_recv_buffer_size;
    use std::net::TcpListener;
    use std::os::fd::AsFd;

    const GUEST_START: u32 = u32::MAX - 100;
    const OPENED: u32 = GUEST_START + 1;

    /// Un extremo que se queda la prueba y el que se lleva la máquina.
    fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        ours.set_nodelay(true).unwrap();
        let limit = Some(Duration::from_secs(5));
        ours.set_read_timeout(limit).unwrap();
        (ours, listener.accept().unwrap().0)
    }

    /// Un segmento que le ha llegado al invitado.
    #[derive(Debug, PartialEq)]
    struct Heard {
        sequence: u32,
        acknowledged: u32,
        flags: u8,
        window: usize,
        data: Vec<u8>,
    }

    fn hear(packet: &[u8]) -> Heard {
        let body = body(packet);
        let u32_at = |at: usize| u32::from_be_bytes(*body[at..].first_chunk().unwrap());
        let header = usize::from(body[12] >> 4) * 4;
        Heard {
            sequence: u32_at(4),
            acknowledged: u32_at(8),
            flags: body[13],
            window: usize::from(u16::from_be_bytes([body[14], body[15]])),
            data: body[header..].to_vec(),
        }
    }

    struct Bench {
        tcp: Tcp,
        operator: Operator,
        switchboard: Switchboard,
        now: Instant,
    }

    impl Bench {
        fn new() -> Self {
            let (line, switchboard) = Line::new().unwrap();
            Self {
                tcp: Tcp::new(),
                operator: Operator::new(Some(line)),
                switchboard,
                now: Instant::now(),
            }
        }

        fn receive(&mut self, segment: &Segment<'_>) -> bool {
            self.tcp.receive(segment, &mut self.operator)
        }

        fn collect(&mut self) {
            loop {
                match self.operator.answer() {
                    Ok(None) => return,
                    Ok(Some(answer)) => match answer.reply {
                        Told::Connection(stream) => self.tcp.connected(answer.id, stream),
                        Told::Name(_) => panic!("nobody asked for a name"),
                    },
                    Err(HungUp) => self.tcp.abandon(),
                }
            }
        }

        fn round(&mut self) -> Vec<Heard> {
            self.collect();
            self.tcp.advance(self.now);
            let packets = std::iter::from_fn(|| self.tcp.next_packet(self.now));
            let heard = packets.map(|packet| hear(&packet)).collect();
            self.tcp.sweep();
            heard
        }

        /// Una vuelta en la que tiene que salir un segmento y nada más.
        fn single(&mut self) -> Heard {
            let mut heard = self.round();
            assert_eq!(heard.len(), 1, "{heard:?}");
            heard.remove(0)
        }

        fn send(&mut self, sequence: u32, acknowledged: u32, flags: u8, data: &[u8]) {
            assert!(self.receive(&segment(FLOW, sequence, acknowledged, flags, data)));
        }

        fn send_with_window(&mut self, sequence: u32, acknowledged: u32, window: u16) {
            let segment = Segment {
                window,
                ..segment(FLOW, sequence, acknowledged, ACK, b"")
            };
            assert!(self.receive(&segment));
        }

        /// Abre una conexión y devuelve su extremo de fuera y el número por el que va la máquina.
        fn open(&mut self) -> (TcpStream, u32) {
            self.send(GUEST_START, 0, SYN, b"");
            assert!(self.round().is_empty(), "nobody has answered yet");
            let call = self.switchboard.next_call().unwrap().unwrap();
            assert_eq!(call.request, Request::Connect(FLOW.remote));
            let (ours, theirs) = sockets();
            self.switchboard
                .connected(&call, Some(theirs.as_fd()))
                .unwrap();
            let greeting = self.single();
            assert_eq!((greeting.flags, greeting.acknowledged), (SYN | ACK, OPENED));
            let next = greeting.sequence.wrapping_add(1);
            self.send(OPENED, next, ACK, b"");
            assert!(self.round().is_empty());
            (ours, next)
        }

        fn is_empty(&self) -> bool {
            self.tcp.connections.is_empty() && self.tcp.pending.is_empty()
        }
    }

    /// No espera contestación de nadie.
    fn is_idle(bench: &Bench) -> bool {
        let mut interest = Interest::default();
        bench.operator.watch(&mut interest);
        interest.is_idle()
    }

    fn read(stream: &mut TcpStream, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        stream.read_exact(&mut data).unwrap();
        data
    }

    #[test]
    fn a_whole_conversation() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        bench.send(OPENED, next, ACK | PSH, b"ping");
        let heard = bench.single();
        assert_eq!((heard.flags, heard.acknowledged), (ACK, OPENED + 4));
        assert_eq!(read(&mut outside, 4), b"ping");

        outside.write_all(b"pong").unwrap();
        outside.shutdown(Shutdown::Write).unwrap();
        let heard = bench.single();
        assert_eq!((heard.sequence, &heard.data[..]), (next, &b"pong"[..]));
        let end = bench.single();
        assert_eq!((end.sequence, end.flags), (next + 4, ACK | FIN));
        bench.send(OPENED + 4, next + 5, ACK, b"");
        assert!(bench.round().is_empty());

        // El invitado aún puede hablar; lo que diga justo antes de despedirse también llega.
        bench.send(OPENED + 4, next + 5, ACK | FIN, b"bye");
        assert_eq!(bench.single().acknowledged, OPENED + 8);
        assert!(bench.is_empty());
        let mut rest = Vec::new();
        outside.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"bye", "and it ends well, without a reset");
    }

    #[test]
    fn a_quiet_connection_waits_without_a_deadline() {
        let mut bench = Bench::new();
        let (mut outside, _) = bench.open();
        let interest = |bench: &Bench| {
            let mut interest = Interest::default();
            bench.tcp.watch(&mut interest);
            interest
        };
        assert!(!interest(&bench).is_due().unwrap());
        bench.now += Duration::from_secs(3600);
        assert!(bench.round().is_empty(), "nobody has to be asked anything");
        outside.write_all(b"hi").unwrap();
        assert!(interest(&bench).is_due().unwrap());
    }

    #[test]
    fn what_does_not_fit_outside_waits_for_room() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        outside.set_nonblocking(true).unwrap();
        let mut sequence = OPENED;
        // Hasta que ya no se entrega nada fuera.
        while bench.tcp.connections[&FLOW].to_host.is_empty() {
            bench.send(sequence, next, ACK, &[7; 1400]);
            sequence = sequence.wrapping_add(1400);
            bench.round();
        }
        let is_due = |bench: &Bench| {
            let mut interest = Interest::default();
            bench.tcp.watch(&mut interest);
            interest.is_due().unwrap()
        };
        assert!(!is_due(&bench));
        while outside.read(&mut [0; 0x1_0000]).is_ok() {}
        assert!(is_due(&bench), "there is room now");
    }

    #[test]
    fn only_a_clean_greeting_opens() {
        let mut bench = Bench::new();
        for flags in [SYN | ACK, SYN | RST, SYN | FIN, ACK, FIN] {
            assert!(!bench.receive(&segment(FLOW, 7, 0, flags, b"")));
            assert!(bench.is_empty(), "{flags:#x}");
        }
    }

    #[test]
    fn a_no_from_outside_cuts_the_call() {
        let mut bench = Bench::new();
        bench.send(GUEST_START, 0, SYN, b"");
        // Repetir la llamada no pide otra.
        bench.send(GUEST_START, 0, SYN, b"");
        let call = bench.switchboard.next_call().unwrap().unwrap();
        bench.switchboard.connected(&call, None).unwrap();
        let no = bench.single();
        assert_eq!((no.flags, no.acknowledged), (RST | ACK, OPENED));
        assert!(bench.is_empty() && is_idle(&bench));

        // Y si se va quien decide, las que esperaban se cortan y las siguientes ni se intentan.
        bench.send(GUEST_START, 0, SYN, b"");
        bench.switchboard = Line::new().unwrap().1;
        assert_eq!(bench.single().flags, RST | ACK);
        assert!(bench.operator.is_closed());
        assert!(!bench.receive(&segment(FLOW, 7, 0, SYN, b"")));
    }

    #[test]
    fn an_answer_nobody_wants_any_more_is_dropped() {
        let mut bench = Bench::new();
        bench.send(GUEST_START, 0, SYN, b"");
        let first = bench.switchboard.next_call().unwrap().unwrap();
        // Cambia de idea y vuelve a llamar desde el mismo puerto.
        bench.send(OPENED, 0, RST, b"");
        bench.send(5, 0, SYN, b"");
        let second = bench.switchboard.next_call().unwrap().unwrap();
        let (mut ours, theirs) = sockets();
        bench
            .switchboard
            .connected(&first, Some(theirs.as_fd()))
            .unwrap();
        drop(theirs);
        assert!(bench.round().is_empty());
        assert_eq!(ours.read(&mut [0]).unwrap(), 0, "it was left open");
        bench.switchboard.connected(&second, None).unwrap();
        assert_eq!(bench.single().acknowledged, 6);
    }

    #[test]
    fn what_the_guest_loses_is_sent_again() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        outside.write_all(&[7; 3000]).unwrap();
        let first = bench.round();
        assert_eq!(first.len(), 3);
        assert!(bench.round().is_empty());
        // Solo le llegó el primero.
        bench.send(OPENED, next + 1460, ACK, b"");
        bench.now += RETRY - Duration::from_millis(1);
        assert!(bench.round().is_empty(), "too soon");
        bench.now += Duration::from_secs(1);
        assert!(bench.round() == first[1..]);
        // Lo confirma todo, aunque fuese del primer intento.
        bench.send(OPENED, next + 3000, ACK, b"");
        bench.now += PROBE * 2;
        assert!(bench.round().is_empty());
    }

    #[test]
    fn a_guest_that_never_answers_is_given_up() {
        let mut bench = Bench::new();
        let (mut outside, _) = bench.open();
        outside.write_all(b"hello?").unwrap();
        let mut tries = 0;
        let cut = loop {
            let heard = bench.single();
            if heard.flags & RST != 0 {
                break heard;
            }
            assert_eq!(heard.data, b"hello?");
            tries += 1;
            bench.now += PROBE;
        };
        assert_eq!((tries, cut.acknowledged), (MAX_TRIES + 1, OPENED));
        assert!(bench.is_empty());
        let error = outside.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
    }

    #[test]
    fn nothing_goes_past_the_window_of_the_guest() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        bench.send_with_window(OPENED, next, 2000);
        outside.write_all(&[7; 5000]).unwrap();
        let sizes = |heard: Vec<Heard>| heard.iter().map(|h| h.data.len()).collect::<Vec<_>>();
        assert_eq!(sizes(bench.round()), [1460, 540]);
        bench.send_with_window(OPENED, next + 2000, 0);
        assert!(bench.round().is_empty());
        // Se le pregunta de vez en cuando, con un número que ya tiene, por si se perdió el aviso.
        bench.now += PROBE;
        let probe = bench.single();
        assert_eq!((probe.sequence, probe.flags), (next + 1999, ACK));
        bench.send_with_window(OPENED, next + 2000, 9000);
        assert_eq!(sizes(bench.round()), [1460, 1460, 80]);
        // Si se echa atrás, lo que haya que repetir se ajusta a lo que ahora admite.
        bench.send_with_window(OPENED, next + 2000, 500);
        assert!(bench.round().is_empty());
        bench.now += RETRY;
        assert_eq!(sizes(bench.round()), [500]);
    }

    #[test]
    fn a_slow_outside_slows_the_guest_down() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        let mut sequence = OPENED;
        let mut window = BUFFER_SIZE;
        let mut total = 0;
        while window > 0 {
            let chunk = vec![7; window.min(1000)];
            bench.send(sequence, next, ACK, &chunk);
            sequence = sequence.wrapping_add(chunk.len() as u32);
            total += chunk.len();
            let heard = bench.single();
            assert_eq!(heard.acknowledged, sequence, "it took all it had offered");
            window = heard.window;
        }
        // Lo que no cabe no se confirma, ni la despedida que lleve detrás.
        bench.send(sequence, next, ACK | FIN, b"x");
        let refused = bench.single();
        assert_eq!((refused.acknowledged, refused.window), (sequence, 0));
        // En cuanto fuera leen, se le dice que ya cabe, sin que tenga que preguntar.
        let reader = std::thread::spawn(move || (read(&mut outside, total), outside));
        let mut last = refused;
        while !reader.is_finished() {
            last = bench.round().pop().unwrap_or(last);
        }
        let (all, _still_open) = reader.join().unwrap();
        last = bench.round().pop().unwrap_or(last);
        assert!(all.iter().all(|byte| *byte == 7));
        assert_eq!(last.acknowledged, sequence);
        assert!(last.window >= BUFFER_SIZE / 2, "{}", last.window);
    }

    #[test]
    fn a_goodbye_waits_for_what_is_still_on_its_way() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        // Fuera casi no cabe nada: el resto espera en el socket de la máquina.
        set_socket_recv_buffer_size(&outside, 8 << 10).unwrap();
        outside.shutdown(Shutdown::Write).unwrap();
        assert_eq!(bench.single().flags, ACK | FIN);
        let mut sequence = OPENED;
        for _ in 0..60 {
            bench.send(sequence, next + 1, ACK, &[7; 1000]);
            sequence = sequence.wrapping_add(1000);
            bench.round();
        }
        bench.send(sequence, next + 1, ACK | FIN, b"");
        bench.round();
        assert!(bench.is_empty(), "nothing left to do here");
        let mut all = Vec::new();
        outside.read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), 60_000);
    }

    #[test]
    fn repeated_and_early_segments_are_sorted_out() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        for (offset, data, expected) in [
            (0, &b"abc"[..], 3),
            (0, b"abc", 3),
            (1, b"bcde", 5),
            (9, b"early", 5),
            // Así pregunta Linux si hay alguien.
            (4, b"", 5),
        ] {
            bench.send(OPENED + offset, next, ACK, data);
            assert_eq!(bench.single().acknowledged, OPENED + expected);
        }
        // Sin confirmación o con otra llamada dentro no es de esta conexión.
        bench.send(OPENED + 5, next, 0, b"no");
        bench.send(OPENED + 5, next, SYN | ACK, b"no");
        assert!(bench.round().is_empty());
        bench.send(OPENED + 5, next, ACK | FIN, b"");
        bench.send(OPENED + 5, next, ACK | FIN, b"");
        bench.send(OPENED + 6, next, ACK, b"after the end");
        assert_eq!(bench.single().acknowledged, OPENED + 6);
        let mut all = String::new();
        outside.read_to_string(&mut all).unwrap();
        assert_eq!(all, "abcde");
    }

    #[test]
    fn a_reset_goes_through_both_ways() {
        let mut bench = Bench::new();
        let (mut outside, _) = bench.open();
        bench.send(OPENED, 0, RST, b"");
        assert!(bench.is_empty() && bench.round().is_empty());
        let error = outside.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);

        let mut bench = Bench::new();
        let (outside, next) = bench.open();
        set_socket_linger(&outside, Some(Duration::ZERO)).unwrap();
        drop(outside);
        let cut = bench.single();
        let expected = (RST | ACK, next, OPENED);
        assert_eq!((cut.flags, cut.sequence, cut.acknowledged), expected);
    }

    #[test]
    fn a_guest_that_closed_and_forgot_is_found_out() {
        let mut bench = Bench::new();
        let (_outside, next) = bench.open();
        bench.send(OPENED, next, ACK | FIN, b"");
        assert_eq!(bench.single().acknowledged, OPENED + 1);
        bench.now += PROBE;
        assert_eq!(bench.single().sequence, next - 1);
        bench.send(OPENED + 1, 0, RST, b"");
        assert!(bench.is_empty());
    }

    #[test]
    fn whoever_wakes_from_a_copy_gets_every_connection_cut() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        outside.write_all(b"unread").unwrap();
        assert_eq!(bench.single().data, b"unread");
        let other = Flow {
            guest: SocketAddrV4::new(*FLOW.guest.ip(), 9),
            ..FLOW
        };
        assert!(bench.receive(&segment(other, 50, 0, SYN, b"")));
        let mut clone = Tcp::new();
        assert!(clone.resume(bench.tcp.save()));
        assert_eq!(clone.save().len(), 2, "a copy of a copy keeps them");
        let mut cuts: Vec<_> =
            std::iter::from_fn(|| clone.next_packet(bench.now).map(|packet| hear(&packet)))
                .map(|heard| (heard.flags, heard.sequence, heard.acknowledged))
                .collect();
        cuts.sort_unstable();
        let expected = [(RST | ACK, 0, 51), (RST | ACK, next + 6, OPENED)];
        assert_eq!(cuts, expected);

        let cut = bench.tcp.save().remove(0);
        assert!(!Tcp::new().resume(vec![cut; MAX_CONNECTIONS + 1]));
    }

    #[test]
    fn there_is_a_limit_even_without_reading_the_cuts() {
        let mut bench = Bench::new();
        let mut accepted = 0;
        for port in 1..=500 {
            let flow = Flow {
                guest: SocketAddrV4::new(*FLOW.guest.ip(), port),
                ..FLOW
            };
            if bench.receive(&segment(flow, 0, 0, SYN, b"")) {
                accepted += 1;
                let call = bench.switchboard.next_call().unwrap().unwrap();
                bench.switchboard.connected(&call, None).unwrap();
                bench.collect();
            }
        }
        assert_eq!((accepted, bench.tcp.cuts.len()), (64, 64));
    }

    #[test]
    fn open_connections_count_too() {
        let mut bench = Bench::new();
        let _open = bench.open();
        let accepted = (1..=500).filter(|port| {
            let flow = Flow {
                guest: SocketAddrV4::new(*FLOW.guest.ip(), *port),
                ..FLOW
            };
            let accepted = bench.receive(&segment(flow, 0, 0, SYN, b""));
            if accepted {
                bench.switchboard.next_call().unwrap().unwrap();
            }
            accepted
        });
        assert_eq!(accepted.count(), MAX_CONNECTIONS - 1);
        bench.tcp.reset();
        assert!(bench.is_empty() && bench.round().is_empty());
    }

    #[test]
    fn a_lost_greeting_is_repeated_until_it_is_confirmed() {
        let mut bench = Bench::new();
        bench.send(GUEST_START, 0, SYN, b"");
        let call = bench.switchboard.next_call().unwrap().unwrap();
        let (_ours, theirs) = sockets();
        let theirs = Some(theirs.as_fd());
        bench.switchboard.connected(&call, theirs).unwrap();
        let greeting = bench.single();
        // Ni que llame otra vez ni un número que no es el suyo cambian nada.
        bench.send(GUEST_START, 0, SYN, b"");
        bench.send(OPENED, greeting.sequence.wrapping_add(2), ACK, b"");
        assert!(bench.round().is_empty() && is_idle(&bench));
        bench.now += RETRY;
        assert_eq!(bench.single(), greeting);
        bench.send(OPENED, greeting.sequence.wrapping_add(1), ACK, b"");
        bench.now += PROBE * 2;
        assert!(bench.round().is_empty(), "and then there is nothing to say");
    }

    #[test]
    fn it_insists_less_and_less_while_nothing_moves() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        outside.write_all(&[7; 3000]).unwrap();
        let first = bench.round();
        let flags: Vec<_> = first.iter().map(|heard| heard.flags).collect();
        assert_eq!(flags, [ACK, ACK, ACK | PSH]);
        let almost = RETRY - Duration::from_millis(1);
        // Repetir lo que ya había confirmado no le da más tiempo; confirmar algo nuevo, sí.
        bench.now += almost;
        bench.send(OPENED, next, ACK, b"");
        assert!(bench.round().is_empty());
        bench.now += Duration::from_millis(1);
        assert!(bench.round() == first);
        bench.now += almost;
        bench.send(OPENED, next + 1460, ACK, b"");
        assert!(bench.round().is_empty());
        bench.now += almost;
        assert!(bench.round().is_empty());
        bench.now += Duration::from_millis(1);
        assert!(bench.round() == first[1..]);
        // La segunda espera sin noticias dura el doble.
        bench.now += RETRY;
        assert!(bench.round().is_empty());
        bench.now += RETRY;
        assert!(bench.round() == first[1..]);
    }

    #[test]
    fn data_does_not_wait_for_an_older_and_longer_timer() {
        let mut bench = Bench::new();
        let (mut outside, next) = bench.open();
        bench.send(OPENED, next, ACK | FIN, b"");
        bench.single();
        // Que dé señales de vida aplaza la pregunta.
        bench.now += PROBE - Duration::from_secs(1);
        bench.send(OPENED + 1, next, ACK, b"");
        bench.now += Duration::from_secs(1);
        assert!(bench.round().is_empty());
        outside.write_all(b"news").unwrap();
        assert_eq!(bench.single().data, b"news");
        bench.now += RETRY;
        assert_eq!(bench.single().data, b"news");
    }

    #[test]
    fn a_finished_outside_does_not_keep_the_worker_spinning() {
        let mut bench = Bench::new();
        let (outside, next) = bench.open();
        let is_due = |bench: &Bench| {
            let mut interest = Interest::default();
            bench.tcp.watch(&mut interest);
            interest.is_due().unwrap()
        };
        assert!(!is_due(&bench));
        outside.shutdown(Shutdown::Write).unwrap();
        assert!(is_due(&bench));
        assert_eq!(bench.single().flags, ACK | FIN);
        assert!(!is_due(&bench));
        // Confirmado el cierre ya no hay nada que preguntarle, aunque no le quepa nada.
        bench.send_with_window(OPENED, next + 1, 0);
        bench.now += PROBE * 2;
        assert!(bench.round().is_empty());
        assert!(!is_due(&bench));
    }

    /// El TCP de un invitado sencillo, para hablar por un cable que pierde segmentos.
    struct Peer {
        outgoing: Vec<u8>,
        confirmed: usize,
        incoming: Vec<u8>,
        base: u32,
        heard_end: bool,
    }

    impl Peer {
        fn expected(&self) -> u32 {
            let len = self.incoming.len() as u32 + u32::from(self.heard_end);
            self.base.wrapping_add(len)
        }

        fn hear(&mut self, heard: &Heard) {
            assert_eq!(heard.flags & RST, 0, "cut");
            let confirmed = heard.acknowledged.wrapping_sub(OPENED) as usize;
            assert!(confirmed <= self.outgoing.len() + 1);
            self.confirmed = self.confirmed.max(confirmed);
            if heard.sequence == self.expected() && !self.heard_end {
                self.incoming.extend(&heard.data);
                self.heard_end = heard.flags & FIN != 0;
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Con un cable que pierde de todo en los dos sentidos, llega cada byte, una vez y en orden.
        #[test]
        fn everything_arrives_over_a_bad_wire(
            up in 0usize..200_000,
            down in 0usize..200_000,
            sizes in prop::collection::vec(1usize..1460, 1..8),
            windows in prop::collection::vec(1u16.., 1..8),
            seed in 1u64..,
        ) {
            let pattern = |len: usize, factor: usize| -> Vec<u8> {
                (0..len).map(|n| (n * factor / 251) as u8).collect()
            };
            // Uno de cada cinco. Sin repetirse: un patrón fijo puede perder siempre lo mismo.
            let mut random = seed;
            let mut lost = move || {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random % 5 == 0
            };
            let mut windows = windows.into_iter().cycle();
            let mut bench = Bench::new();
            let (mut outside, base) = bench.open();
            let (sent, received) = (pattern(down, 7), pattern(up, 13));
            let mut peer = Peer {
                outgoing: received.clone(),
                confirmed: 0,
                incoming: Vec::new(),
                base,
                heard_end: false,
            };
            let source = sent.clone();
            let outer = std::thread::spawn(move || {
                let mut reader = outside.try_clone().unwrap();
                let writer = std::thread::spawn(move || {
                    outside.write_all(&source).unwrap();
                    outside.shutdown(Shutdown::Write).unwrap();
                });
                let mut all = Vec::new();
                let result = reader.read_to_end(&mut all);
                writer.join().unwrap();
                result.map(|_| all)
            });
            let mut window = BUFFER_SIZE;
            // Por reloj y no por vueltas: el otro extremo es un hilo, y puede tardar en tocarle.
            let limit = Instant::now() + Duration::from_secs(10);
            while Instant::now() < limit {
                if bench.is_empty() {
                    break;
                }
                // Todo lo que le dejan, desde lo último confirmado.
                let mut at = peer.confirmed;
                for size in sizes.iter().cycle() {
                    let end = (at + size)
                        .min(peer.outgoing.len())
                        .min(peer.confirmed + window);
                    let last = end >= peer.outgoing.len();
                    let data = peer.outgoing.get(at..end).unwrap_or_default().to_vec();
                    let number = OPENED.wrapping_add(at as u32);
                    let segment = Segment {
                        window: windows.next().unwrap(),
                        ..segment(FLOW, number, peer.expected(), if last { ACK | FIN } else { ACK }, &data)
                    };
                    if !lost() && !bench.is_empty() {
                        bench.receive(&segment);
                    }
                    at = end;
                    if last || data.is_empty() {
                        break;
                    }
                }
                for heard in bench.round() {
                    if !lost() {
                        peer.hear(&heard);
                        window = heard.window;
                    }
                }
                bench.now += Duration::from_millis(100);
            }
            prop_assert!(bench.is_empty(), "it never ended");
            prop_assert!(peer.incoming == sent);
            prop_assert!(outer.join().unwrap().unwrap() == received);
        }

        /// Segmentos sin pies ni cabeza alrededor de una conexión de verdad.
        #[test]
        fn any_segments_are_harmless(
            steps in prop::collection::vec((
                prop_oneof![Just(0u32), 0u32..70_000, any::<u32>()],
                prop_oneof![Just(0u32), 0u32..70_000, any::<u32>()],
                prop_oneof![Just(ACK), Just(SYN), any::<u8>()],
                any::<u16>(),
                0usize..1460,
                0u64..20,
            ), 1..60),
        ) {
            let mut bench = Bench::new();
            let (mut outside, next) = bench.open();
            outside.write_all(&[1; 10_000]).unwrap();
            let data = [2; 1460];
            for (sequence, acknowledged, flags, window, len, seconds) in steps {
                let segment = Segment {
                    window,
                    ..segment(
                        FLOW,
                        OPENED.wrapping_add(sequence),
                        next.wrapping_add(acknowledged),
                        flags,
                        &data[..len],
                    )
                };
                bench.receive(&segment);
                bench.now += Duration::from_secs(seconds);
                for heard in bench.round() {
                    prop_assert!(heard.data.len() <= usize::from(MAX_SEGMENT));
                }
                for connection in bench.tcp.connections.values() {
                    prop_assert!(connection.to_host.len() <= BUFFER_SIZE);
                    prop_assert!(connection.to_guest.len() <= BUFFER_SIZE);
                    prop_assert!(connection.farthest <= connection.to_guest.len() + 1);
                }
            }
        }
    }
}
