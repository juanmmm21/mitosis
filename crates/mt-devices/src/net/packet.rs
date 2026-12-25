//! Paquetes IPv4 y su suma de comprobación.

pub(super) const IPV4_HEADER: usize = 20;
pub(super) const PROTOCOL_ICMP: u8 = 1;
pub(super) const PROTOCOL_TCP: u8 = 6;
pub(super) const PROTOCOL_UDP: u8 = 17;
const DO_NOT_FRAGMENT: u8 = 0x40;
const TIME_TO_LIVE: u8 = 64;

/// Un paquete IPv4 entero, o el primer trozo de uno.
pub(super) struct Packet<'a> {
    pub source: [u8; 4],
    pub target: [u8; 4],
    pub protocol: u8,
    pub header: &'a [u8],
    pub body: &'a [u8],
}

impl<'a> Packet<'a> {
    pub fn parse(payload: &'a [u8]) -> Option<Self> {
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

pub(super) fn ipv4(source: [u8; 4], target: [u8; 4], protocol: u8, body: &[u8]) -> Vec<u8> {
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
pub(super) fn checksum(parts: &[&[u8]]) -> u16 {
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
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_the_example_of_rfc_1071() {
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&[&bytes]), !0xddf2);
        assert_eq!(checksum(&[&bytes[..4], &bytes[4..]]), !0xddf2);
        assert_eq!(checksum(&[&[0x12]]), !0x1200);
    }
}
