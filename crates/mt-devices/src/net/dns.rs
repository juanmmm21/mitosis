//! El servidor de nombres del invitado. Entiende lo justo: una pregunta por mensaje, y solo salen fuera las
//! que buscan las direcciones de un nombre corriente.
//!
//! Ninguna se queda sin contestar, porque quien pregunta tarda segundos en cansarse.

use super::line::{MAX_ADDRESSES, Operator, Request};
use super::name::{Lookup, Name};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddrV4};

pub(super) const PORT: u16 = 53;

/// Preguntas a la vez, contando las contestaciones sin entregar.
const MAX_QUERIES: usize = 64;

const HEADER_SIZE: usize = 12;
const TYPE_IPV4: [u8; 2] = [0, 1];
const TYPE_IPV6: [u8; 2] = [0, 28];
const CLASS_INTERNET: [u8; 2] = [0, 1];
/// El nombre está al principio del mensaje, en la pregunta.
const SAME_NAME: [u8; 2] = [0xc0, HEADER_SIZE as u8];
/// Segundos que valen las direcciones. El plazo de verdad no se sabe: el sistema no lo dice.
const TIME_TO_LIVE: [u8; 4] = [0, 0, 0, 30];

const IS_RESPONSE: u8 = 0x80;
const OPERATION: u8 = 0x78;
const WANTS_RECURSION: u8 = 1;
const DOES_RECURSION: u8 = 0x80;

/// Lo más que ocupa una respuesta: así nunca hay que decir que no cabe y que pregunten por TCP.
#[cfg(test)]
const MAX_RESPONSE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    Fine = 0,
    Malformed = 1,
    Failed = 2,
    Unknown = 3,
    Unsupported = 4,
}

/// Una pregunta tal y como la hizo el invitado, sin lo que traiga detrás. Sirve para volver a hacerla.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Query {
    client: SocketAddrV4,
    message: Vec<u8>,
}

/// Qué hacer con un mensaje del invitado.
enum Parsed<'a> {
    /// Contestar ya, repitiendo esta parte.
    Settled(&'a [u8], Code),
    /// Buscar el nombre que se pregunta en esta parte.
    Wanted(&'a [u8], Name),
}

/// `None` si no es una pregunta: a una respuesta no se le contesta con otra.
fn parse(message: &[u8]) -> Option<Parsed<'_>> {
    let header = message.first_chunk::<HEADER_SIZE>()?;
    if header[2] & IS_RESPONSE != 0 {
        return None;
    }
    if header[2] & OPERATION != 0 {
        return Some(Parsed::Settled(header, Code::Unsupported));
    }
    let question = (header[4..6] == [0, 1]).then(|| read_name(message));
    let Some((name, name_end)) = question.flatten() else {
        return Some(Parsed::Settled(header, Code::Malformed));
    };
    let end = name_end + 4;
    let Some(&[k0, k1, c0, c1]) = message.get(name_end..end) else {
        return Some(Parsed::Settled(header, Code::Malformed));
    };
    let asked = &message[..end];
    let is_address = matches!([k0, k1], TYPE_IPV4 | TYPE_IPV6) && [c0, c1] == CLASS_INTERNET;
    Some(if !is_address {
        // De lo demás no hay nada. No quiere decir que el nombre no exista.
        Parsed::Settled(asked, Code::Fine)
    } else if let Some(name) = Name::new(&name) {
        Parsed::Wanted(asked, name)
    } else {
        Parsed::Settled(asked, Code::Unknown)
    })
}

/// El nombre de la pregunta y dónde acaba. Los abreviados no valen: no hay nada antes que repetir.
fn read_name(message: &[u8]) -> Option<(String, usize)> {
    /// Con las longitudes y el final.
    const MAX_ENCODED: usize = 255;
    const MAX_LABEL: usize = 63;
    let mut name = String::new();
    let mut at = HEADER_SIZE;
    loop {
        let len = usize::from(*message.get(at)?);
        at += 1;
        if at + len - HEADER_SIZE > MAX_ENCODED || len > MAX_LABEL {
            return None;
        }
        if len == 0 {
            return Some((name, at));
        }
        if !name.is_empty() {
            name.push('.');
        }
        // Un punto dentro de un trozo no separa nada: se cambia por algo que ningún nombre lleva.
        let label = message.get(at..at + len)?;
        name.extend(label.iter().map(|&byte| match byte {
            b'.' => ' ',
            byte => char::from(byte),
        }));
        at += len;
    }
}

/// La respuesta a `asked`, que es la cabecera y, si se entendió, la pregunta.
fn respond(asked: &[u8], code: Code, addresses: &[Ipv4Addr]) -> Vec<u8> {
    let addresses = &addresses[..addresses.len().min(MAX_ADDRESSES)];
    let mut response = asked.to_vec();
    response[2] = IS_RESPONSE | asked[2] & (OPERATION | WANTS_RECURSION);
    response[3] = DOES_RECURSION | code as u8;
    response[4..HEADER_SIZE].fill(0);
    response[5] = u8::from(asked.len() > HEADER_SIZE);
    response[7] = addresses.len() as u8;
    for address in addresses {
        response.extend([SAME_NAME, TYPE_IPV4, CLASS_INTERNET].as_flattened());
        response.extend(TIME_TO_LIVE);
        response.extend([0, 4]);
        response.extend(address.octets());
    }
    response
}

#[derive(Debug)]
enum State {
    Asked(u32),
    Answered(Vec<u8>),
}

#[derive(Debug)]
struct Pending {
    query: Query,
    name: Name,
    state: State,
}

impl Pending {
    fn settle(&mut self, code: Code, addresses: &[Ipv4Addr]) {
        // IPv6 no hay, pero si el nombre no existe o no se sabe hay que decir lo mismo que en IPv4: Linux
        // pregunta por las dos y, si una dice que existe, da por buena esa.
        let kind = self.query.message.len() - 4;
        let addresses = if self.query.message[kind..].starts_with(&TYPE_IPV4) {
            addresses
        } else {
            &[]
        };
        self.state = State::Answered(respond(&self.query.message, code, addresses));
    }
}

#[derive(Debug)]
pub(super) struct Dns {
    queries: Vec<Pending>,
    /// Lo que no hizo falta preguntar al despertar.
    settled: Vec<(SocketAddrV4, Vec<u8>)>,
}

impl Dns {
    pub fn new() -> Self {
        Self {
            queries: Vec::new(),
            settled: Vec::new(),
        }
    }

    /// Las preguntas que se quedan a medias. Quien despierte de una copia de esta máquina las hace de nuevo.
    pub fn save(&self) -> Vec<Query> {
        self.queries
            .iter()
            .map(|pending| pending.query.clone())
            .collect()
    }

    /// Devuelve `false` si son más de las que puede haber.
    #[must_use]
    pub fn resume(&mut self, queries: Vec<Query>, operator: &mut Operator) -> bool {
        if queries.len() > MAX_QUERIES {
            return false;
        }
        for query in queries {
            if let Some(response) = self.receive(query.client, &query.message, operator) {
                self.settled.push((query.client, response));
            }
        }
        true
    }

    pub fn reset(&mut self) {
        self.queries.clear();
        self.settled.clear();
    }

    /// Atiende un mensaje y devuelve lo que se pueda contestar ya.
    pub fn receive(
        &mut self,
        client: SocketAddrV4,
        message: &[u8],
        operator: &mut Operator,
    ) -> Option<Vec<u8>> {
        let (asked, name) = match parse(message)? {
            Parsed::Settled(asked, code) => return Some(respond(asked, code, &[])),
            Parsed::Wanted(asked, name) => (asked, name),
        };
        if operator.is_closed() {
            // «No quiero» haría que algunos programas siguieran esperando otra respuesta.
            return Some(respond(asked, Code::Unknown, &[]));
        }
        let query = Query {
            client,
            message: asked.to_vec(),
        };
        if self.queries.iter().any(|known| known.query == query) {
            // Repite porque aún no se le ha contestado.
            return None;
        }
        let call = if self.queries.len() < MAX_QUERIES {
            // Si ya se está buscando, vale la misma contestación.
            let known = self.queries.iter().find_map(|known| match known.state {
                State::Asked(call) if known.name == name => Some(call),
                _ => None,
            });
            known.or_else(|| operator.call(&Request::Resolve(name.clone())))
        } else {
            None
        };
        let Some(call) = call else {
            return Some(respond(asked, Code::Failed, &[]));
        };
        self.queries.push(Pending {
            query,
            name,
            state: State::Asked(call),
        });
        None
    }

    /// La contestación a la llamada `id`.
    pub fn resolved(&mut self, id: u32, lookup: &Lookup) {
        let (code, addresses) = match lookup {
            Lookup::Addresses(addresses) => (Code::Fine, &addresses[..]),
            Lookup::Unknown => (Code::Unknown, &[][..]),
            Lookup::Failed => (Code::Failed, &[][..]),
        };
        for pending in &mut self.queries {
            if matches!(pending.state, State::Asked(call) if call == id) {
                pending.settle(code, addresses);
            }
        }
    }

    /// Las preguntas pendientes ya no las contestará nadie.
    pub fn abandon(&mut self) {
        for pending in &mut self.queries {
            if matches!(pending.state, State::Asked(_)) {
                pending.settle(Code::Failed, &[]);
            }
        }
    }

    /// Lo siguiente que hay que entregar, y a quién.
    pub fn next_response(&mut self) -> Option<(SocketAddrV4, Vec<u8>)> {
        if let Some(response) = self.settled.pop() {
            return Some(response);
        }
        let answered = |pending: &Pending| matches!(pending.state, State::Answered(_));
        let at = self.queries.iter().position(answered)?;
        let Pending { query, state, .. } = self.queries.remove(at);
        match state {
            State::Answered(response) => Some((query.client, response)),
            State::Asked(_) => None,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::line::{Answer, Line, Reply, Switchboard};
    use super::*;
    use proptest::prelude::*;

    pub const CLIENT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 40_000);
    const IPV6: u8 = 28;

    /// Como las hace Linux: con recursión y una opción detrás.
    pub fn question(id: u8, name: &str, kind: u8) -> Vec<u8> {
        let mut message = vec![0, id, WANTS_RECURSION, 0x20, 0, 1, 0, 0, 0, 0, 0, 1];
        for label in name.split('.') {
            message.push(label.len() as u8);
            message.extend(label.as_bytes());
        }
        message.extend([0, 0, kind, 0, 1]);
        message.extend([0, 0, 41, 5, 0xc0, 0, 0, 0, 0, 0, 0]);
        message
    }

    /// Comprueba la envoltura y devuelve el código y las direcciones.
    fn read(asked: &[u8], response: &[u8]) -> (u8, Vec<Ipv4Addr>) {
        assert!(response.len() <= MAX_RESPONSE);
        assert_eq!(response[..2], asked[..2]);
        assert_eq!(response[2], IS_RESPONSE | WANTS_RECURSION);
        assert_eq!(response[3] & 0xf0, DOES_RECURSION);
        assert_eq!(response[4..7], [0, 1, 0]);
        assert_eq!(response[8..12], [0; 4]);
        let question_end = asked.len() - 11;
        assert_eq!(response[12..question_end], asked[12..question_end]);
        let (records, rest) = response[question_end..].as_chunks::<16>();
        assert!(rest.is_empty());
        assert_eq!(records.len(), usize::from(response[7]));
        let addresses = records.iter().map(|record| {
            assert_eq!(record[..12], [0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
            Ipv4Addr::from(*record[12..].first_chunk().unwrap())
        });
        (response[3] & 0xf, addresses.collect())
    }

    struct Bench {
        dns: Dns,
        operator: Operator,
        switchboard: Switchboard,
    }

    impl Bench {
        fn new() -> Self {
            let (line, switchboard) = Line::new().unwrap();
            Self {
                dns: Dns::new(),
                operator: Operator::new(Some(line)),
                switchboard,
            }
        }

        fn ask(&mut self, message: &[u8]) -> Option<Vec<u8>> {
            self.dns.receive(CLIENT, message, &mut self.operator)
        }

        /// Contesta a la siguiente llamada, que tiene que ser por `name`.
        fn tell(&mut self, name: &str, lookup: &Lookup) {
            let call = self.switchboard.next_call().unwrap().unwrap();
            assert_eq!(call.request, Request::Resolve(Name::new(name).unwrap()));
            self.switchboard.resolved(&call, lookup).unwrap();
            let Ok(Some(Answer {
                id,
                reply: Reply::Name(lookup),
            })) = self.operator.answer()
            else {
                panic!("no answer")
            };
            self.dns.resolved(id, &lookup);
        }
    }

    #[test]
    fn a_name_is_looked_up_outside() {
        let mut bench = Bench::new();
        // Hay quien mezcla mayúsculas y espera verlas igual en la respuesta.
        let asked = question(1, "Crates.IO", 1);
        let addresses: Vec<_> = (0..8).map(|n| Ipv4Addr::new(9, 8, 7, n)).collect();
        for (lookup, expected) in [
            (Lookup::Addresses(addresses.clone()), (0, addresses)),
            (Lookup::Addresses(vec![]), (0, vec![])),
            (Lookup::Unknown, (3, vec![])),
            (Lookup::Failed, (2, vec![])),
        ] {
            assert_eq!(bench.ask(&asked), None);
            assert_eq!(bench.ask(&asked), None, "asking again changes nothing");
            assert_eq!(bench.dns.next_response(), None);
            bench.tell("crates.io", &lookup);
            let (client, response) = bench.dns.next_response().unwrap();
            assert_eq!(client, CLIENT);
            assert_eq!(read(&asked, &response), expected);
            assert_eq!(bench.dns.next_response(), None);
        }
    }

    #[test]
    fn both_kinds_of_address_share_an_answer() {
        let mut bench = Bench::new();
        let messages = [(1, 1), (2, IPV6)].map(|(id, kind)| question(id, "crates.io", kind));
        let address = Ipv4Addr::new(9, 8, 7, 6);
        for (lookup, code, addresses) in [
            (Lookup::Addresses(vec![address]), 0, vec![address]),
            (Lookup::Unknown, 3, vec![]),
            (Lookup::Failed, 2, vec![]),
        ] {
            for message in &messages {
                assert_eq!(bench.ask(message), None);
            }
            bench.tell("crates.io", &lookup);
            for (message, addresses) in messages.iter().zip([addresses, vec![]]) {
                let (_, response) = bench.dns.next_response().unwrap();
                assert_eq!(read(message, &response), (code, addresses));
            }
        }
        // Una búsqueda ya contestada no se aprovecha.
        assert_eq!(bench.ask(&messages[0]), None);
        bench.tell("crates.io", &Lookup::Unknown);
        assert_eq!(bench.ask(&messages[1]), None);
        bench.tell("crates.io", &Lookup::Unknown);
    }

    #[test]
    fn the_longest_answer_fits() {
        let mut bench = Bench::new();
        let name = [&"a.".repeat(126)[..], "b"].concat();
        let asked = question(1, &name, 1);
        assert_eq!(bench.ask(&asked), None);
        let addresses = vec![Ipv4Addr::BROADCAST; 100];
        bench.tell(&name, &Lookup::Addresses(addresses));
        let (_, response) = bench.dns.next_response().unwrap();
        assert_eq!(read(&asked, &response).1.len(), MAX_ADDRESSES);
    }

    #[test]
    fn what_does_not_need_to_go_out_does_not() {
        let mut bench = Bench::new();
        for (name, kind, code) in [
            ("crates.io", 15, 0),
            ("crates.io", 16, 0),
            ("two words", 1, 3),
        ] {
            let asked = question(1, name, kind);
            let response = bench.ask(&asked).unwrap();
            assert_eq!(read(&asked, &response), (code, vec![]));
        }
        let mut dotted = question(1, "a-b", 1);
        dotted[14] = b'.';
        assert_eq!(bench.ask(&dotted).unwrap()[3] & 0xf, 3);
        assert!(bench.dns.queries.is_empty());
        // Y si la red está cerrada, nada.
        let asked = question(1, "crates.io", 1);
        let mut closed = Operator::new(None);
        let response = bench.dns.receive(CLIENT, &asked, &mut closed).unwrap();
        assert_eq!(read(&asked, &response), (3, vec![]));
    }

    #[test]
    fn nonsense_is_told_so() {
        let mut bench = Bench::new();
        let good = question(1, "crates.io", 1);
        let mut code_with = |changes: &[(usize, u8)], len: usize| {
            let mut message = good[..len].to_vec();
            for (at, value) in changes {
                message[*at] = *value;
            }
            let response = bench.ask(&message)?;
            // Solo vuelve la cabecera, y no dice que haya nada detrás.
            assert_eq!(response.len(), HEADER_SIZE);
            assert_eq!(response[4..], [0; 8]);
            Some(response[3] & 0xf)
        };
        assert_eq!(code_with(&[(2, IS_RESPONSE)], good.len()), None);
        assert_eq!(code_with(&[], HEADER_SIZE - 1), None);
        assert_eq!(code_with(&[(2, 0x28)], good.len()), Some(4), "an update");
        for (changes, len, why) in [
            (&[][..], HEADER_SIZE, "no question"),
            (&[], HEADER_SIZE + 5, "half a name"),
            (&[], HEADER_SIZE + 11, "no type"),
            (&[], HEADER_SIZE + 14, "half a class"),
            (&[(5, 0)], good.len(), "no questions"),
            (&[(5, 2)], good.len(), "two questions"),
            (&[(12, 0xc0), (13, 12)], good.len(), "a name inside itself"),
            (&[(12, 64)], good.len(), "a long label"),
        ] {
            assert_eq!(code_with(changes, len), Some(1), "{why}");
        }
        let endless = question(1, &["a"; 128].join("."), 1);
        assert_eq!(bench.ask(&endless).unwrap()[3] & 0xf, 1);
    }

    #[test]
    fn each_name_gets_its_own_answer() {
        let mut bench = Bench::new();
        let [one, two] =
            [(1, "crates.io"), (2, "github.com")].map(|(id, name)| question(id, name, 1));
        assert_eq!(bench.ask(&one), None);
        assert_eq!(bench.ask(&two), None);
        let address = Ipv4Addr::new(9, 8, 7, 6);
        bench.tell("crates.io", &Lookup::Addresses(vec![address]));
        let (_, response) = bench.dns.next_response().unwrap();
        assert_eq!(read(&one, &response), (0, vec![address]));
        assert_eq!(bench.dns.next_response(), None, "nobody has said yet");
        bench.tell("github.com", &Lookup::Unknown);
        let (_, response) = bench.dns.next_response().unwrap();
        assert_eq!(read(&two, &response), (3, vec![]));
    }

    #[test]
    fn the_longest_label_is_a_name() {
        let mut bench = Bench::new();
        let name = "a".repeat(63);
        assert_eq!(bench.ask(&question(1, &name, 1)), None);
        bench.tell(&name, &Lookup::Unknown);
    }

    #[test]
    fn starting_again_forgets_the_questions() {
        let mut bench = Bench::new();
        assert_eq!(bench.ask(&question(1, "crates.io", 1)), None);
        bench.dns.reset();
        bench.dns.abandon();
        assert_eq!(bench.dns.next_response(), None);
        assert!(bench.dns.save().is_empty());
    }

    #[test]
    fn whoever_wakes_up_asks_again() {
        let mut bench = Bench::new();
        let messages = [1, 2].map(|id| question(id, "crates.io", 1));
        for message in &messages {
            assert_eq!(bench.ask(message), None);
        }
        // Una contestada y sin entregar, y la otra a medias.
        bench.tell("crates.io", &Lookup::Unknown);
        let saved = bench.dns.save();
        assert_eq!(saved.len(), 2);

        let mut clone = Bench::new();
        assert!(clone.dns.resume(saved.clone(), &mut clone.operator));
        clone.tell("crates.io", &Lookup::Addresses(vec![]));
        for message in &messages {
            let (_, response) = clone.dns.next_response().unwrap();
            assert_eq!(read(message, &response), (0, vec![]));
        }
        // En uno cerrado se contestan solas.
        let (mut closed, mut nobody) = (Dns::new(), Operator::new(None));
        assert!(closed.resume(saved.clone(), &mut nobody));
        let mut heard = [(); 2].map(|()| closed.next_response().unwrap().1);
        heard.sort_unstable();
        for (message, response) in messages.iter().zip(&heard) {
            assert_eq!(read(message, response), (3, vec![]));
        }
        let most = vec![saved[0].clone(); MAX_QUERIES];
        assert!(Dns::new().resume(most, &mut nobody));
        let many = vec![saved[0].clone(); MAX_QUERIES + 1];
        assert!(!Dns::new().resume(many, &mut nobody));
    }

    #[test]
    fn nobody_is_left_waiting() {
        let mut bench = Bench::new();
        for id in 0..MAX_QUERIES as u8 {
            assert_eq!(bench.ask(&question(id, "crates.io", 1)), None);
        }
        let asked = question(200, "crates.io", 1);
        let response = bench.ask(&asked).unwrap();
        assert_eq!(read(&asked, &response), (2, vec![]));
        bench.dns.abandon();
        for id in 0..MAX_QUERIES as u8 {
            let (_, response) = bench.dns.next_response().unwrap();
            assert_eq!(read(&question(id, "crates.io", 1), &response).0, 2);
        }
        assert_eq!(bench.dns.next_response(), None);
    }

    proptest! {
        /// Una pregunta con lo que sea cambiado: o se busca, o recibe una respuesta con sus mismos datos.
        #[test]
        fn any_message_is_harmless(
            changes in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..8),
            tail in prop::collection::vec(any::<u8>(), 0..300),
            cut in any::<prop::sample::Index>(),
        ) {
            let mut message = question(1, "static.crates.io", 1);
            message.extend(tail);
            for (at, value) in changes {
                let at = at.index(message.len());
                message[at] = value;
            }
            message.truncate(cut.index(message.len()) + 1);
            let mut bench = Bench::new();
            if let Some(response) = bench.ask(&message) {
                prop_assert!(response.len() <= MAX_RESPONSE);
                prop_assert_eq!(&response[..2], &message[..2]);
                prop_assert_eq!(&response[12..], &message[12..response.len()]);
            } else if let Some(pending) = bench.dns.queries.first() {
                prop_assert!(message.starts_with(&pending.query.message));
                prop_assert!(bench.switchboard.next_call().unwrap().is_some());
            }
        }
    }
}
