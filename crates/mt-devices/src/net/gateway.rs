use super::{GATEWAY_MAC, Mac};
use std::net::Ipv4Addr;

const BROADCAST: Mac = [0xff; 6];
const ETHERNET_HEADER: usize = 14;
const KIND_IPV4: [u8; 2] = [0x08, 0x00];
const KIND_ARP: [u8; 2] = [0x08, 0x06];

const ARP_SIZE: usize = 28;
/// Ethernet e IPv4, con direcciones de 6 y 4 bytes.
const ARP_FORMAT: [u8; 6] = [0, 1, 0x08, 0, 6, 4];
const ARP_REQUEST: [u8; 2] = [0, 1];
const ARP_REPLY: [u8; 2] = [0, 2];

const IPV4_HEADER: usize = 20;
const DO_NOT_FRAGMENT: u8 = 0x40;
const TIME_TO_LIVE: u8 = 64;
const PROTOCOL_ICMP: u8 = 1;
const PROTOCOL_TCP: u8 = 6;

const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_UNREACHABLE: u8 = 3;
const ICMP_PROHIBITED: u8 = 13;

const TCP_HEADER: usize = 20;
const TCP_FIN: u8 = 1;
const TCP_SYN: u8 = 2;
const TCP_RST: u8 = 4;
const TCP_ACK: u8 = 16;

/// La puerta de enlace, que es todo lo que hay en la red del invitado.
///
/// Dice dónde está y rechaza lo demás en nombre de quien sea. Callar también cerraría la red, pero cada
/// conexión de dentro se quedaría minutos esperando.
#[derive(Debug)]
pub(super) struct Gateway {
    address: Ipv4Addr,
}

impl Gateway {
    pub fn new(address: Ipv4Addr) -> Self {
        Self { address }
    }

    pub fn address(&self) -> Ipv4Addr {
        self.address
    }

    /// Lo que se contesta a una trama del invitado. Lo que no se entiende se ignora.
    pub fn answer(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let (header, payload) = frame.split_first_chunk::<ETHERNET_HEADER>()?;
        let [t0, t1, t2, t3, t4, t5, s0, s1, s2, s3, s4, s5, k0, k1] = *header;
        let target = [t0, t1, t2, t3, t4, t5];
        let guest = [s0, s1, s2, s3, s4, s5];
        let kind = [k0, k1];
        let answer = match kind {
            KIND_ARP if target == GATEWAY_MAC || target == BROADCAST => self.locate(payload)?,
            KIND_IPV4 if target == GATEWAY_MAC => self.refuse(&Packet::parse(payload)?)?,
            _ => return None,
        };
        Some([&guest[..], &GATEWAY_MAC, &kind, &answer].concat())
    }

    /// Contesta a quién pregunta por la dirección de la puerta de enlace.
    fn locate(&self, payload: &[u8]) -> Option<Vec<u8>> {
        // La trama puede traer relleno detrás.
        let request = payload.first_chunk::<ARP_SIZE>()?;
        let address = self.address.octets();
        if request[..6] != ARP_FORMAT || request[6..8] != ARP_REQUEST || request[24..] != address {
            return None;
        }
        let asker = &request[8..18];
        Some([&ARP_FORMAT[..], &ARP_REPLY, &GATEWAY_MAC, &address, asker].concat())
    }

    fn refuse(&self, packet: &Packet<'_>) -> Option<Vec<u8>> {
        match packet.protocol {
            // Por ICMP no serviría: si llega mientras el programa aún está dentro de `connect`, y aquí
            // llega así, Linux solo lo apunta y espera a reintentar.
            PROTOCOL_TCP => {
                let segment = reset(packet)?;
                Some(ipv4(packet.target, packet.source, PROTOCOL_TCP, &segment))
            }
            // A un aviso de error no se le contesta con otro.
            PROTOCOL_ICMP if packet.body.first() != Some(&ICMP_ECHO_REQUEST) => None,
            _ => {
                let message = prohibited(packet);
                let source = self.address.octets();
                Some(ipv4(source, packet.source, PROTOCOL_ICMP, &message))
            }
        }
    }
}

/// Un paquete IPv4 entero, o el primer trozo de uno.
struct Packet<'a> {
    source: [u8; 4],
    target: [u8; 4],
    protocol: u8,
    header: &'a [u8],
    body: &'a [u8],
}

impl<'a> Packet<'a> {
    fn parse(payload: &'a [u8]) -> Option<Self> {
        let fixed = payload.first_chunk::<IPV4_HEADER>()?;
        let header_len = usize::from(fixed[0] & 0xf) * 4;
        let total_len = usize::from(u16::from_be_bytes([fixed[2], fixed[3]]));
        let (header, body) = payload.get(..total_len)?.split_at_checked(header_len)?;
        let is_later_fragment = u16::from_be_bytes([fixed[6], fixed[7]]) & 0x1fff != 0;
        if fixed[0] >> 4 != 4
            || header_len < IPV4_HEADER
            || checksum(&[header]) != 0
            || is_later_fragment
        {
            return None;
        }
        Some(Self {
            source: [fixed[12], fixed[13], fixed[14], fixed[15]],
            target: [fixed[16], fixed[17], fixed[18], fixed[19]],
            protocol: fixed[9],
            header,
            body,
        })
    }
}

/// El segmento que corta una conexión, tal y como lo mandaría un equipo sin nadie en ese puerto.
fn reset(packet: &Packet<'_>) -> Option<Vec<u8>> {
    let header = packet.body.first_chunk::<TCP_HEADER>()?;
    let [
        s0,
        s1,
        t0,
        t1,
        q0,
        q1,
        q2,
        q3,
        a0,
        a1,
        a2,
        a3,
        offset,
        flags,
        ..,
    ] = *header;
    let header_len = usize::from(offset >> 4) * 4;
    if header_len < TCP_HEADER || flags & TCP_RST != 0 {
        return None;
    }
    let data = packet.body.len().checked_sub(header_len)?;
    // Quien ya tiene conexión la reconoce por su propio número; a quien llama hay que confirmarle el suyo.
    let (sequence, acknowledged, flags) = if flags & TCP_ACK != 0 {
        ([a0, a1, a2, a3], [0; 4], TCP_RST)
    } else {
        let marks = u32::from(flags & TCP_SYN != 0) + u32::from(flags & TCP_FIN != 0);
        let next = u32::from_be_bytes([q0, q1, q2, q3]).wrapping_add(data as u32 + marks);
        ([0; 4], next.to_be_bytes(), TCP_RST | TCP_ACK)
    };
    let mut segment = [&[t0, t1, s0, s1][..], &sequence, &acknowledged].concat();
    segment.extend([(TCP_HEADER as u8 / 4) << 4, flags, 0, 0, 0, 0, 0, 0]);
    let pseudo_header = [0, PROTOCOL_TCP, 0, TCP_HEADER as u8];
    let sum = checksum(&[&packet.target, &packet.source, &pseudo_header, &segment]);
    segment[16..18].copy_from_slice(&sum.to_be_bytes());
    Some(segment)
}

/// «Prohibido por el administrador», con el principio del paquete para que se sepa de quién era.
fn prohibited(packet: &Packet<'_>) -> Vec<u8> {
    const QUOTED: usize = 8;
    let body = &packet.body[..packet.body.len().min(QUOTED)];
    let start = [ICMP_UNREACHABLE, ICMP_PROHIBITED, 0, 0, 0, 0, 0, 0];
    let mut message = [&start[..], packet.header, body].concat();
    let sum = checksum(&[&message]);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    message
}

fn ipv4(source: [u8; 4], target: [u8; 4], protocol: u8, body: &[u8]) -> Vec<u8> {
    let len = ((IPV4_HEADER + body.len()) as u16).to_be_bytes();
    let mut packet = vec![0x45, 0, len[0], len[1], 0, 0, DO_NOT_FRAGMENT, 0];
    packet.extend([TIME_TO_LIVE, protocol, 0, 0]);
    packet.extend(source.into_iter().chain(target));
    let sum = checksum(&[&packet]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet.extend(body);
    packet
}

/// La suma de Internet de varios tramos seguidos; solo el último puede ser impar. Da cero sobre algo que
/// ya lleve la suya bien puesta. Ninguno pasa de una trama, así que el acumulador no se desborda.
fn checksum(parts: &[&[u8]]) -> u16 {
    let words = parts.iter().flat_map(|part| part.chunks(2));
    let mut sum: u32 = words
        .map(|word| u32::from(word[0]) << 8 | word.get(1).copied().map_or(0, u32::from))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{GUEST_MAC, MAX_FRAME};
    use super::*;
    use proptest::prelude::*;

    const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 1);
    const GUEST: [u8; 4] = [10, 0, 2, 2];
    const OUTSIDE: [u8; 4] = [1, 1, 1, 1];

    pub fn arp_request(target: Ipv4Addr) -> Vec<u8> {
        let ethernet = [&BROADCAST[..], &GUEST_MAC, &KIND_ARP].concat();
        let asked = [&[0; 6][..], &target.octets()].concat();
        [
            &ethernet[..],
            &ARP_FORMAT,
            &ARP_REQUEST,
            &GUEST_MAC,
            &GUEST,
            &asked,
        ]
        .concat()
    }

    fn answer(frame: &[u8]) -> Option<Vec<u8>> {
        Gateway::new(ADDRESS).answer(frame)
    }

    fn frame(packet: &[u8]) -> Vec<u8> {
        [&GATEWAY_MAC[..], &GUEST_MAC, &KIND_IPV4, packet].concat()
    }

    /// Comprueba la envoltura de una respuesta y devuelve quién la firma y lo que lleva dentro.
    fn open(answer: &[u8], protocol: u8) -> ([u8; 4], Vec<u8>) {
        assert_eq!(answer[..6], GUEST_MAC);
        assert_eq!(answer[6..12], GATEWAY_MAC);
        let packet = Packet::parse(&answer[ETHERNET_HEADER..]).unwrap();
        assert_eq!((packet.target, packet.protocol), (GUEST, protocol));
        (packet.source, packet.body.to_vec())
    }

    fn tcp(sequence: u32, acknowledged: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut segment = vec![0x9c, 0x40, 0, 80];
        segment.extend(sequence.to_be_bytes());
        segment.extend(acknowledged.to_be_bytes());
        segment.extend([0x50, flags, 0xff, 0xff, 0, 0, 0, 0]);
        segment.extend(data);
        frame(&ipv4(GUEST, OUTSIDE, PROTOCOL_TCP, &segment))
    }

    #[test]
    fn checksum_matches_the_example_of_rfc_1071() {
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&[&bytes]), !0xddf2);
        assert_eq!(checksum(&[&bytes[..4], &bytes[4..]]), !0xddf2);
        assert_eq!(checksum(&[&[0x12]]), !0x1200);
    }

    #[test]
    fn only_the_gateway_answers_to_its_address() {
        let mut request = arp_request(ADDRESS);
        request.extend([0; 18]);
        let reply = answer(&request).unwrap();
        let expected = [
            &GUEST_MAC[..],
            &GATEWAY_MAC,
            &KIND_ARP,
            &ARP_FORMAT,
            &ARP_REPLY,
            &GATEWAY_MAC,
            &ADDRESS.octets(),
            &GUEST_MAC,
            &GUEST,
        ];
        assert_eq!(reply, expected.concat());
        assert_eq!(answer(&reply), None, "a reply is not a question");
        assert_eq!(answer(&arp_request(GUEST.into())), None);
    }

    #[test]
    fn connections_are_cut_by_whoever_was_called() {
        // Al llamar, cuando ya la había, y al despedirse con datos de por medio.
        for (sent, sequence, acknowledged, flags) in [
            (tcp(u32::MAX, 0, TCP_SYN, b""), 0, 0, TCP_RST | TCP_ACK),
            (tcp(7, 99, TCP_ACK, b"data"), 99, 0, TCP_RST),
            (tcp(7, 0, TCP_FIN, b"data"), 0, 12, TCP_RST | TCP_ACK),
        ] {
            let (source, segment) = open(&answer(&sent).unwrap(), PROTOCOL_TCP);
            assert_eq!(source, OUTSIDE);
            assert_eq!(segment[..4], [0, 80, 0x9c, 0x40]);
            assert_eq!(segment[4..8], u32::to_be_bytes(sequence));
            assert_eq!(segment[8..12], u32::to_be_bytes(acknowledged));
            assert_eq!((segment[12], segment[13]), (0x50, flags));
            let pseudo_header = [0, PROTOCOL_TCP, 0, 20];
            let parts = [&OUTSIDE[..], &GUEST, &pseudo_header, &segment];
            assert_eq!(checksum(&parts), 0);
        }
        assert_eq!(answer(&tcp(7, 0, TCP_RST, b"")), None);
    }

    #[test]
    fn everything_else_is_prohibited_with_a_quote() {
        let echo = [ICMP_ECHO_REQUEST, 0, 0, 0, 0, 1, 0, 1, 9, 9];
        for (protocol, body) in [(17, &b"ports and payload"[..]), (PROTOCOL_ICMP, &echo)] {
            let sent = ipv4(GUEST, OUTSIDE, protocol, body);
            let (source, message) = open(&answer(&frame(&sent)).unwrap(), PROTOCOL_ICMP);
            assert_eq!(source, ADDRESS.octets());
            assert_eq!(message[..2], [3, 13]);
            assert_eq!(checksum(&[&message]), 0);
            assert_eq!(message[8..], sent[..IPV4_HEADER + 8]);
            // Es un aviso de error.
            let error = ipv4(GUEST, OUTSIDE, PROTOCOL_ICMP, &message);
            assert_eq!(answer(&frame(&error)), None);
        }
    }

    #[test]
    fn what_makes_no_sense_gets_no_answer() {
        let good = ipv4(GUEST, OUTSIDE, 17, b"12345678");
        assert!(answer(&frame(&good)).is_some());
        // Cambia unos bytes de la cabecera y le vuelve a poner una suma correcta.
        let changed = |changes: &[(usize, u8)]| {
            let mut packet = good.clone();
            for (at, value) in changes {
                packet[*at] = *value;
            }
            packet[10..12].fill(0);
            let sum = checksum(&[&packet[..IPV4_HEADER]]);
            packet[10..12].copy_from_slice(&sum.to_be_bytes());
            answer(&frame(&packet))
        };
        assert!(changed(&[]).is_some());
        assert_eq!(changed(&[(0, 0x65)]), None, "version");
        assert_eq!(changed(&[(0, 0x44)]), None, "header too short");
        assert_eq!(changed(&[(0, 0x4f)]), None, "header past the end");
        assert_eq!(changed(&[(3, 29)]), None, "longer than the frame");
        assert_eq!(changed(&[(3, 19)]), None, "shorter than its header");
        assert_eq!(changed(&[(7, 1)]), None, "later fragment");
        let mut corrupt = good.clone();
        corrupt[15] ^= 1;
        assert_eq!(answer(&frame(&corrupt)), None);
        let mut elsewhere = frame(&good);
        elsewhere[..6].copy_from_slice(&BROADCAST);
        assert_eq!(answer(&elsewhere), None);
    }

    proptest! {
        /// Paquetes casi válidos: la respuesta, si la hay, cabe en una trama y vuelve a quien preguntó.
        #[test]
        fn any_packet_gets_a_sane_answer(
            source in any::<[u8; 4]>(), target in any::<[u8; 4]>(),
            protocol in prop_oneof![Just(PROTOCOL_TCP), Just(PROTOCOL_ICMP), any::<u8>()],
            options in 0usize..=10,
            body in prop::collection::vec(any::<u8>(), 0..1400),
        ) {
            let mut packet = ipv4(source, target, protocol, &body);
            packet.splice(IPV4_HEADER..IPV4_HEADER, vec![1; options * 4]);
            let len = packet.len() as u16;
            packet[0] = 0x45 + options as u8;
            packet[2..4].copy_from_slice(&len.to_be_bytes());
            packet[10..12].fill(0);
            let sum = checksum(&[&packet[..IPV4_HEADER + options * 4]]);
            packet[10..12].copy_from_slice(&sum.to_be_bytes());
            if let Some(reply) = answer(&frame(&packet)) {
                prop_assert!(reply.len() <= MAX_FRAME);
                prop_assert_eq!(&reply[..6], &GUEST_MAC);
                let reply = Packet::parse(&reply[ETHERNET_HEADER..]).unwrap();
                prop_assert_eq!(reply.target, source);
            } else {
                prop_assert!(protocol == PROTOCOL_TCP || protocol == PROTOCOL_ICMP);
            }
        }

        #[test]
        fn any_bytes_are_harmless(
            kind in prop::sample::select(vec![KIND_ARP, KIND_IPV4]),
            bytes in prop::collection::vec(any::<u8>(), 0..100),
        ) {
            answer(&bytes);
            answer(&[&GATEWAY_MAC[..], &GUEST_MAC, &kind, &bytes].concat());
        }
    }
}
