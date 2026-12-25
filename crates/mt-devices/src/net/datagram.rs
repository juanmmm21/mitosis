//! Datagramas UDP: leer los del invitado y montar los que van hacia él.

use super::packet::{PROTOCOL_UDP, Packet, checksum, ipv4};
use std::net::SocketAddrV4;

const HEADER_SIZE: usize = 8;

/// Un datagrama del invitado. Su suma no se mira, como la de TCP.
#[derive(Debug, PartialEq)]
pub(super) struct Datagram<'a> {
    pub guest: SocketAddrV4,
    pub remote: SocketAddrV4,
    pub data: &'a [u8],
}

impl<'a> Datagram<'a> {
    /// `None` también si es solo el primer trozo de uno partido.
    pub fn parse(packet: &Packet<'a>) -> Option<Self> {
        let [s0, s1, t0, t1, l0, l1, _, _] = *packet.body.first_chunk::<HEADER_SIZE>()?;
        let len = usize::from(u16::from_be_bytes([l0, l1]));
        Some(Self {
            guest: SocketAddrV4::new(packet.source.into(), u16::from_be_bytes([s0, s1])),
            remote: SocketAddrV4::new(packet.target.into(), u16::from_be_bytes([t0, t1])),
            data: packet.body.get(HEADER_SIZE..len)?,
        })
    }
}

/// El paquete entero con lo que `remote` le dice a `guest`.
pub(super) fn seal(remote: SocketAddrV4, guest: SocketAddrV4, data: &[u8]) -> Vec<u8> {
    let len = ((HEADER_SIZE + data.len()) as u16).to_be_bytes();
    let ports = [remote.port().to_be_bytes(), guest.port().to_be_bytes()].concat();
    let mut datagram = [&ports[..], &len, &[0; 2], data].concat();
    let (source, target) = (remote.ip().octets(), guest.ip().octets());
    let pseudo_header = [0, PROTOCOL_UDP, len[0], len[1]];
    // Cero querría decir que no lleva suma; en su lugar va el otro cero que tiene esta aritmética.
    let sum = match checksum(&[&source, &target, &pseudo_header, &datagram]) {
        0 => u16::MAX,
        sum => sum,
    };
    datagram[6..8].copy_from_slice(&sum.to_be_bytes());
    ipv4(source, target, PROTOCOL_UDP, &datagram)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const REMOTE: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 1), 53);
    const GUEST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 40_000);

    #[test]
    fn a_sealed_datagram_says_what_it_was_given() {
        // Con estos dos bytes la suma daría cero.
        for data in [&b"odd"[..], b"", &[0x4b, 0x62]] {
            let packet = seal(REMOTE, GUEST, data);
            let packet = Packet::parse(&packet).unwrap();
            let len = [0, packet.body.len() as u8];
            let pseudo_header = [0, PROTOCOL_UDP, len[0], len[1]];
            let parts = [
                &packet.source[..],
                &packet.target,
                &pseudo_header,
                packet.body,
            ];
            assert_eq!(checksum(&parts), 0);
            assert_ne!(packet.body[6..8], [0, 0]);
            // Leído como si fuera del invitado, los papeles se cambian.
            let read = Datagram::parse(&packet).unwrap();
            assert_eq!((read.guest, read.remote, read.data), (REMOTE, GUEST, data));
        }
    }

    #[test]
    fn lengths_that_lie_are_refused() {
        for (len, data) in [(7, 4), (13, 4), (0, 0)] {
            let mut body = vec![0, 1, 0, 2, 0, len, 0, 0];
            body.extend(vec![0; data]);
            let packet = ipv4([1; 4], [2; 4], PROTOCOL_UDP, &body);
            assert_eq!(Datagram::parse(&Packet::parse(&packet).unwrap()), None);
        }
        let short = ipv4([1; 4], [2; 4], PROTOCOL_UDP, &[0; 7]);
        assert_eq!(Datagram::parse(&Packet::parse(&short).unwrap()), None);
    }
}
