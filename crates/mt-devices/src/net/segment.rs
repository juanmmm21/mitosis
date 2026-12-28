//! Segmentos TCP: leer los del invitado y montar los que van hacia él.

use super::packet::{PROTOCOL_TCP, Packet, checksum, ipv4};
use serde::{Deserialize, Serialize};
use std::net::SocketAddrV4;

const HEADER_SIZE: usize = 20;
pub(super) const FIN: u8 = 1;
pub(super) const SYN: u8 = 2;
pub(super) const RST: u8 = 4;
pub(super) const PSH: u8 = 8;
pub(super) const ACK: u8 = 16;

const OPTION_END: u8 = 0;
const OPTION_PADDING: u8 = 1;
const OPTION_MAX_SEGMENT: u8 = 2;

/// Los dos extremos de una conexión, que es lo que la distingue de las demás.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Flow {
    pub guest: SocketAddrV4,
    pub remote: SocketAddrV4,
}

/// Un segmento del invitado. Su suma no se mira: el cable es memoria, y si miente se perjudica él.
#[derive(Debug)]
pub(super) struct Segment<'a> {
    pub flow: Flow,
    pub sequence: u32,
    pub acknowledged: u32,
    pub flags: u8,
    pub window: u16,
    pub options: &'a [u8],
    pub data: &'a [u8],
}

impl<'a> Segment<'a> {
    pub fn parse(packet: &Packet<'a>) -> Option<Self> {
        let fixed = packet.body.first_chunk::<HEADER_SIZE>()?;
        let u16_at = |at: usize| u16::from_be_bytes([fixed[at], fixed[at + 1]]);
        let u32_at = |at: usize| u32::from(u16_at(at)) << 16 | u32::from(u16_at(at + 2));
        let header_len = usize::from(fixed[12] >> 4) * 4;
        let (header, data) = packet.body.split_at_checked(header_len)?;
        Some(Self {
            flow: Flow {
                guest: SocketAddrV4::new(packet.source.into(), u16_at(0)),
                remote: SocketAddrV4::new(packet.target.into(), u16_at(2)),
            },
            sequence: u32_at(4),
            acknowledged: u32_at(8),
            flags: fixed[13],
            window: u16_at(14),
            options: header.get(HEADER_SIZE..)?,
            data,
        })
    }

    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// Lo más que quiere recibir de una vez, si lo dice.
    pub fn max_segment(&self) -> Option<u16> {
        let mut options = self.options;
        loop {
            options = match *options {
                [OPTION_END, ..] | [] => return None,
                [OPTION_PADDING, ref rest @ ..] => rest,
                [OPTION_MAX_SEGMENT, 4, high, low, ..] => {
                    return Some(u16::from_be_bytes([high, low]));
                }
                // La longitud cuenta los dos bytes que van delante del contenido.
                [_, len, ..] if len >= 2 => options.get(usize::from(len)..)?,
                _ => return None,
            };
        }
    }

    /// El paquete que corta la conexión, tal y como lo mandaría un equipo sin nadie en ese puerto.
    pub fn refusal(&self) -> Option<Vec<u8>> {
        if self.has(RST) {
            return None;
        }
        // Quien ya tiene conexión la reconoce por su propio número; a quien llama hay que confirmarle el
        // suyo.
        let (sequence, acknowledged, flags) = if self.has(ACK) {
            (self.acknowledged, 0, RST)
        } else {
            let marks = u32::from(self.has(SYN)) + u32::from(self.has(FIN));
            let next = self.sequence.wrapping_add(self.data.len() as u32 + marks);
            (0, next, RST | ACK)
        };
        let reply = Reply {
            sequence,
            acknowledged,
            flags,
            window: 0,
            max_segment: None,
        };
        Some(reply.seal(&self.flow, [&[], &[]]))
    }
}

/// Cabecera de un segmento hacia el invitado.
#[derive(Clone, Copy, Debug)]
pub(super) struct Reply {
    pub sequence: u32,
    pub acknowledged: u32,
    pub flags: u8,
    pub window: u16,
    pub max_segment: Option<u16>,
}

impl Reply {
    /// El paquete entero, firmado por el otro extremo. Los datos pueden venir en dos trozos seguidos.
    pub fn seal(&self, flow: &Flow, data: [&[u8]; 2]) -> Vec<u8> {
        let options = self.max_segment.map(|size| {
            let [high, low] = size.to_be_bytes();
            [OPTION_MAX_SEGMENT, 4, high, low]
        });
        let options = options.as_ref().map_or(&[][..], |options| options);
        let header_len = HEADER_SIZE + options.len();
        let len = header_len + data[0].len() + data[1].len();
        let mut segment = Vec::with_capacity(len);
        segment.extend(flow.remote.port().to_be_bytes());
        segment.extend(flow.guest.port().to_be_bytes());
        segment.extend(self.sequence.to_be_bytes());
        segment.extend(self.acknowledged.to_be_bytes());
        segment.extend([(header_len as u8 / 4) << 4, self.flags]);
        segment.extend(self.window.to_be_bytes());
        segment.extend([0; 4]); // suma y urgente
        segment.extend(options);
        segment.extend(data[0]);
        segment.extend(data[1]);
        let (source, target) = (flow.remote.ip().octets(), flow.guest.ip().octets());
        let [high, low] = (len as u16).to_be_bytes();
        let pseudo_header = [0, PROTOCOL_TCP, high, low];
        let sum = checksum(&[&source, &target, &pseudo_header, &segment]);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());
        ipv4(source, target, PROTOCOL_TCP, &segment)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    pub const FLOW: Flow = Flow {
        guest: SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 40_000),
        remote: SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 80),
    };

    /// Un segmento ya leído, con el destino que se diga. Las llamadas piden el tamaño de siempre.
    pub fn segment(
        flow: Flow,
        sequence: u32,
        acknowledged: u32,
        flags: u8,
        data: &[u8],
    ) -> Segment<'_> {
        Segment {
            flow,
            sequence,
            acknowledged,
            flags,
            window: u16::MAX,
            options: if flags == SYN { &[2, 4, 5, 0xb4] } else { &[] },
            data,
        }
    }

    /// Abre un paquete hacia el invitado y comprueba su suma. Devuelve el cuerpo TCP.
    pub fn body(packet: &[u8]) -> Vec<u8> {
        let packet = Packet::parse(packet).unwrap();
        assert_eq!(packet.protocol, PROTOCOL_TCP);
        let len = (packet.body.len() as u16).to_be_bytes();
        let pseudo_header = [0, PROTOCOL_TCP, len[0], len[1]];
        let parts = [
            &packet.source[..],
            &packet.target,
            &pseudo_header,
            packet.body,
        ];
        assert_eq!(checksum(&parts), 0, "bad checksum");
        packet.body.to_vec()
    }

    #[test]
    fn a_sealed_segment_says_what_it_was_given() {
        let reply = Reply {
            sequence: 0x0102_0304,
            acknowledged: 0x0506_0708,
            flags: SYN | ACK,
            window: 0x090a,
            max_segment: Some(1460),
        };
        // Un número impar de datos y los trozos partidos en impar: la suma no puede ir por trozos.
        let body = body(&reply.seal(&FLOW, [b"abc", b"de"]));
        assert_eq!(body[..4], [0, 80, 0x9c, 0x40]);
        assert_eq!(body[4..12], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(body[12..16], [0x60, SYN | ACK, 9, 10]);
        assert_eq!(body[20..], *b"\x02\x04\x05\xb4abcde");
    }

    #[test]
    fn the_size_of_a_segment_is_found_among_the_options() {
        let find = |options: &[u8]| {
            let segment = Segment {
                options,
                ..segment(FLOW, 0, 0, SYN, b"")
            };
            segment.max_segment()
        };
        assert_eq!(find(&[2, 4, 5, 0xb4]), Some(1460));
        assert_eq!(find(&[1, 1, 8, 4, 9, 9, 2, 4, 0, 99]), Some(99));
        for nonsense in [
            &[][..],
            &[0, 2, 4, 5, 5],
            &[0, 2, 2, 4, 5, 5],
            &[2, 3, 5],
            &[8, 0, 2, 4, 5, 5],
            &[8, 1, 2, 4, 5, 5],
            &[8, 40, 1],
            &[8],
            &[2, 4, 5],
        ] {
            assert_eq!(find(nonsense), None, "{nonsense:?}");
        }
    }
}
