use super::line::Line;
use super::packet::{PROTOCOL_ICMP, PROTOCOL_TCP, Packet, checksum, ipv4};
use super::segment::Segment;
use super::tcp::Tcp;
use super::{GATEWAY_MAC, GUEST_MAC, Mac};
use std::net::Ipv4Addr;
use std::time::Instant;

const BROADCAST: Mac = [0xff; 6];
const ETHERNET_HEADER: usize = 14;
const KIND_IPV4: [u8; 2] = [0x08, 0x00];
const KIND_ARP: [u8; 2] = [0x08, 0x06];

const ARP_SIZE: usize = 28;
/// Ethernet e IPv4, con direcciones de 6 y 4 bytes.
const ARP_FORMAT: [u8; 6] = [0, 1, 0x08, 0, 6, 4];
const ARP_REQUEST: [u8; 2] = [0, 1];
const ARP_REPLY: [u8; 2] = [0, 2];

const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_UNREACHABLE: u8 = 3;
const ICMP_PROHIBITED: u8 = 13;

/// La puerta de enlace, que es todo lo que hay en la red del invitado.
///
/// Dice dónde está, abre las conexiones TCP que le dejen y rechaza lo demás en nombre de quien sea. Callar también cerraría la red, pero cada
/// conexión de dentro se quedaría minutos esperando.
#[derive(Debug)]
pub(super) struct Gateway {
    address: Ipv4Addr,
    pub tcp: Tcp,
}

impl Gateway {
    pub fn new(address: Ipv4Addr, line: Option<Line>) -> Self {
        Self {
            address,
            tcp: Tcp::new(line),
        }
    }

    /// La siguiente trama que no contesta a ninguna en concreto.
    pub fn next_frame(&mut self, now: Instant) -> Option<Vec<u8>> {
        let packet = self.tcp.next_packet(now)?;
        Some([&GUEST_MAC[..], &GATEWAY_MAC, &KIND_IPV4, &packet].concat())
    }

    /// Atiende una trama del invitado y devuelve lo que haya que contestar en el acto. Lo que no se
    /// entiende se ignora.
    pub fn answer(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let (header, payload) = frame.split_first_chunk::<ETHERNET_HEADER>()?;
        let [t0, t1, t2, t3, t4, t5, s0, s1, s2, s3, s4, s5, k0, k1] = *header;
        let target = [t0, t1, t2, t3, t4, t5];
        let guest = [s0, s1, s2, s3, s4, s5];
        let kind = [k0, k1];
        let answer = match kind {
            KIND_ARP if target == GATEWAY_MAC || target == BROADCAST => self.locate(payload)?,
            KIND_IPV4 if target == GATEWAY_MAC => self.route(&Packet::parse(payload)?)?,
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

    fn route(&mut self, packet: &Packet<'_>) -> Option<Vec<u8>> {
        match packet.protocol {
            PROTOCOL_TCP => {
                let segment = Segment::parse(packet)?;
                if self.tcp.receive(&segment) {
                    return None;
                }
                // Por ICMP no serviría: si llega mientras el programa aún está dentro de `connect`, y aquí
                // llega así, Linux solo lo apunta y espera a reintentar.
                segment.refusal()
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

#[cfg(test)]
pub(super) mod tests {
    use super::super::MAX_FRAME;
    use super::super::packet::IPV4_HEADER;
    use super::super::segment::{ACK, FIN, RST, SYN};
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
        Gateway::new(ADDRESS, None).answer(frame)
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
            (tcp(u32::MAX, 0, SYN, b""), 0, 0, RST | ACK),
            (tcp(7, 99, ACK, b"data"), 99, 0, RST),
            (tcp(7, 0, FIN, b"data"), 0, 12, RST | ACK),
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
        assert_eq!(answer(&tcp(7, 0, RST, b"")), None);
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
