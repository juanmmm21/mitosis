//! A dónde pueden salir las máquinas: una lista de nombres con su puerto, y nunca a una red privada ni a
//! este mismo equipo (ADR 0003).

use crate::outside::{Lookup, Name, Outside, look_up};
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};

/// Las direcciones que se recuerdan de cada nombre. Los hay que dan otras en cada pregunta, y dentro
/// pueden preguntar sin parar.
const MAX_REMEMBERED: usize = 256;

/// Lo que no es Internet, con los bits de cada red: el registro de direcciones especiales de IANA, la
/// multidifusión y lo reservado.
const NOT_PUBLIC: [(Ipv4Addr, u32); 15] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    // Operadoras, y también VPN como Tailscale.
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    // Enlace local: ahí dan sus claves las nubes.
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Un nombre y el puerto que se abre en él, escrito `crates.io:443`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    name: Name,
    port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DestinationError {
    #[error("the port is missing: write it like crates.io:443")]
    NoPort,
    #[error("the port has to be a number from 1 to 65535")]
    BadPort,
    #[error("that is not a full domain name; addresses and wildcards are not accepted")]
    BadName,
}

impl FromStr for Destination {
    type Err = DestinationError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (name, port) = text.rsplit_once(':').ok_or(DestinationError::NoPort)?;
        let port = match port.parse() {
            Ok(0) | Err(_) => return Err(DestinationError::BadPort),
            Ok(port) => port,
        };
        // Ningún dominio acaba en una parte que empiece por cifra, y las direcciones sí, se escriban como
        // se escriban.
        let is_address = |name: &Name| {
            let last = name.as_str().rsplit('.').next();
            last.is_some_and(|label| label.starts_with(|first: char| first.is_ascii_digit()))
        };
        let name = Name::new(name).filter(|name| !is_address(name));
        let name = name.ok_or(DestinationError::BadName)?;
        Ok(Self { name, port })
    }
}

/// Deja salir solo a los destinos de una lista.
///
/// Las máquinas llegan pidiendo una dirección, no un nombre: se recuerda cuáles salieron de cada nombre
/// permitido. Quien traiga una sabida de otra parte tiene que volver a preguntar.
#[derive(Debug)]
pub struct AllowList {
    ports: BTreeMap<Name, Vec<u16>>,
    /// De la más vieja a la más reciente.
    remembered: Mutex<BTreeMap<Name, VecDeque<Ipv4Addr>>>,
    look_up: fn(&Name) -> Lookup,
}

impl AllowList {
    #[must_use]
    pub fn new(destinations: impl IntoIterator<Item = Destination>) -> Self {
        Self::with_lookup(destinations, look_up)
    }

    /// Con otra forma de buscar los nombres. Lo que devuelva pasa por el mismo filtro.
    #[must_use]
    pub fn with_lookup(
        destinations: impl IntoIterator<Item = Destination>,
        look_up: fn(&Name) -> Lookup,
    ) -> Self {
        let mut ports: BTreeMap<Name, Vec<u16>> = BTreeMap::new();
        for Destination { name, port } in destinations {
            ports.entry(name).or_default().push(port);
        }
        Self {
            ports,
            remembered: Mutex::default(),
            look_up,
        }
    }

    fn remember(&self, name: &Name, addresses: &[Ipv4Addr]) {
        let mut remembered = self
            .remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let known = remembered.entry(name.clone()).or_default();
        known.retain(|address| !addresses.contains(address));
        known.extend(addresses);
        let excess = known.len().saturating_sub(MAX_REMEMBERED);
        known.drain(..excess);
    }
}

impl Outside for AllowList {
    fn route(&self, address: SocketAddrV4) -> Option<SocketAddr> {
        let remembered = self
            .remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let allowed = remembered.iter().any(|(name, addresses)| {
            addresses.contains(address.ip())
                && self
                    .ports
                    .get(name)
                    .is_some_and(|ports| ports.contains(&address.port()))
        });
        drop(remembered);
        // Se mira otra vez: las direcciones de este equipo cambian.
        (allowed && is_outside(*address.ip())).then_some(address.into())
    }

    fn resolve(&self, name: &Name) -> Lookup {
        if !self.ports.contains_key(name) {
            return Lookup::Unknown;
        }
        let mut addresses = match (self.look_up)(name) {
            Lookup::Addresses(addresses) if !addresses.is_empty() => addresses,
            other => return other,
        };
        addresses.retain(|address| is_outside(*address));
        // Ni se dice que lo prohibido existe: sería contar cómo es la red de aquí.
        if addresses.is_empty() {
            return Lookup::Unknown;
        }
        self.remember(name, &addresses);
        Lookup::Addresses(addresses)
    }
}

/// Si es de Internet y no de este equipo.
fn is_outside(address: Ipv4Addr) -> bool {
    is_public(address) && !is_ours(address)
}

fn is_public(address: Ipv4Addr) -> bool {
    !NOT_PUBLIC.iter().any(|(network, bits)| {
        let mask = u32::MAX << (u32::BITS - bits);
        address.to_bits() & mask == network.to_bits()
    })
}

/// Un equipo puede tener una dirección pública. El kernel solo deja usar como origen las propias; ante
/// cualquier otro error se da por nuestra.
fn is_ours(address: Ipv4Addr) -> bool {
    match UdpSocket::bind((address, 0)) {
        Ok(_) => true,
        Err(error) => error.kind() != ErrorKind::AddrNotAvailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    const SITE: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    const MIRROR: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);
    const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    fn list(destinations: &[&str], look_up: fn(&Name) -> Lookup) -> AllowList {
        let destinations = destinations.iter().map(|text| text.parse().unwrap());
        AllowList::with_lookup(destinations, look_up)
    }

    fn name(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    fn reaches(list: &AllowList, address: Ipv4Addr, port: u16) -> bool {
        let asked = SocketAddrV4::new(address, port);
        let route = list.route(asked);
        assert!(route.is_none_or(|route| route == asked.into()));
        route.is_some()
    }

    fn internet(name: &Name) -> Lookup {
        Lookup::Addresses(match name.as_str() {
            "site.example" => vec![SITE],
            "other.example" => vec![MIRROR],
            "mixed.example" => vec![ROUTER, SITE, Ipv4Addr::LOCALHOST],
            "inside.example" => vec![ROUTER],
            "empty.example" => vec![],
            "broken.example" => return Lookup::Failed,
            name => panic!("{name} should not have been looked up"),
        })
    }

    #[test]
    fn destinations_are_a_name_and_a_port() {
        let destination: Destination = "Crates.IO:443".parse().unwrap();
        assert_eq!(destination.name.as_str(), "crates.io");
        assert_eq!(destination.port, 443);
        for (text, error) in [
            ("crates.io", DestinationError::NoPort),
            ("crates.io:", DestinationError::BadPort),
            ("crates.io:0", DestinationError::BadPort),
            ("crates.io:65536", DestinationError::BadPort),
            ("crates.io:https", DestinationError::BadPort),
            (":443", DestinationError::BadName),
            ("*.crates.io:443", DestinationError::BadName),
            ("https://crates.io:443", DestinationError::BadName),
            ("1.1.1.1:443", DestinationError::BadName),
            ("0x7f000001:443", DestinationError::BadName),
            ("[::1]:443", DestinationError::BadName),
        ] {
            assert_eq!(text.parse::<Destination>(), Err(error), "{text}");
        }
    }

    #[test]
    fn only_what_came_from_an_allowed_name_opens_and_only_on_its_ports() {
        let destinations = ["site.example:443", "site.example:80", "other.example:22"];
        let list = list(&destinations, internet);
        // Saber la dirección no basta: nadie ha preguntado aún.
        assert!(!reaches(&list, SITE, 443));
        let found = list.resolve(&name("SITE.example"));
        assert_eq!(found, Lookup::Addresses(vec![SITE]));
        list.resolve(&name("other.example"));
        for (address, port, open) in [
            (SITE, 443, true),
            (SITE, 80, true),
            (SITE, 22, false),
            (MIRROR, 22, true),
            (MIRROR, 443, false),
            (Ipv4Addr::new(1, 0, 0, 1), 443, false),
        ] {
            assert_eq!(reaches(&list, address, port), open, "{address}:{port}");
        }
    }

    #[test]
    fn other_names_are_not_even_looked_up() {
        let list = list(&["site.example:443"], internet);
        for other in ["secret.site.example", "example", "site.example.evil.test"] {
            assert_eq!(list.resolve(&name(other)), Lookup::Unknown);
        }
    }

    #[test]
    fn an_allowed_name_does_not_open_the_local_network() {
        let names = ["mixed", "inside", "empty", "broken"];
        let destinations = names.map(|name| format!("{name}.example:80"));
        let list = list(&destinations.each_ref().map(String::as_str), internet);
        let found = names.map(|text| list.resolve(&name(&format!("{text}.example"))));
        let expected = [
            Lookup::Addresses(vec![SITE]),
            Lookup::Unknown,
            Lookup::Addresses(vec![]),
            Lookup::Failed,
        ];
        assert_eq!(found, expected);
        assert!(reaches(&list, SITE, 80));
        assert!(!reaches(&list, ROUTER, 80));
        assert!(!reaches(&list, Ipv4Addr::LOCALHOST, 80));
        // Ni aunque se hubiera colado en la memoria.
        list.remember(&name("inside.example"), &[ROUTER, Ipv4Addr::LOCALHOST]);
        assert!(!reaches(&list, ROUTER, 80));
        assert!(!reaches(&list, Ipv4Addr::LOCALHOST, 80));
    }

    #[test]
    fn a_name_that_keeps_changing_does_not_fill_the_memory() {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        fn changing(_: &Name) -> Lookup {
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            Lookup::Addresses(vec![SITE, Ipv4Addr::from_bits(0x0800_0000 + next)])
        }
        let list = list(&["site.example:443"], changing);
        for _ in 0..1000 {
            list.resolve(&name("site.example"));
        }
        let remembered = list.remembered.lock().unwrap()[&name("site.example")].len();
        assert_eq!(remembered, MAX_REMEMBERED);
        // La que sigue saliendo no se olvida; las viejas, sí.
        assert!(reaches(&list, SITE, 443));
        assert!(reaches(&list, Ipv4Addr::from_bits(0x0800_0000 + 999), 443));
        assert!(!reaches(&list, Ipv4Addr::from_bits(0x0800_0000), 443));
    }

    #[test]
    fn asking_again_does_not_push_out_other_addresses() {
        static MOVED: AtomicBool = AtomicBool::new(false);
        fn moving(_: &Name) -> Lookup {
            let moved = MOVED.swap(true, Ordering::Relaxed);
            Lookup::Addresses(vec![if moved { MIRROR } else { SITE }])
        }
        let list = list(&["site.example:443"], moving);
        for _ in 0..=MAX_REMEMBERED {
            list.resolve(&name("site.example"));
        }
        assert!(reaches(&list, SITE, 443));
        assert!(reaches(&list, MIRROR, 443));
    }

    #[test]
    fn private_networks_are_blocked_up_to_their_edges() {
        for (first, last) in [
            ("0.0.0.0", "0.255.255.255"),
            ("10.0.0.0", "10.255.255.255"),
            ("100.64.0.0", "100.127.255.255"),
            ("127.0.0.0", "127.255.255.255"),
            ("169.254.0.0", "169.254.255.255"),
            ("172.16.0.0", "172.31.255.255"),
            ("192.0.0.0", "192.0.0.255"),
            ("192.0.2.0", "192.0.2.255"),
            ("192.88.99.0", "192.88.99.255"),
            ("192.168.0.0", "192.168.255.255"),
            ("198.18.0.0", "198.19.255.255"),
            ("198.51.100.0", "198.51.100.255"),
            ("203.0.113.0", "203.0.113.255"),
            ("224.0.0.0", "255.255.255.255"),
        ] {
            let [first, last] = [first, last].map(|text| text.parse::<Ipv4Addr>().unwrap());
            assert!(!is_public(first) && !is_public(last), "{first}-{last}");
            let before = first.to_bits().checked_sub(1).map(Ipv4Addr::from_bits);
            let after = last.to_bits().checked_add(1).map(Ipv4Addr::from_bits);
            for neighbour in [before, after].into_iter().flatten() {
                assert!(is_public(neighbour), "{neighbour}");
            }
        }
    }

    #[test]
    fn the_addresses_of_this_computer_are_known() {
        assert!(is_ours(Ipv4Addr::LOCALHOST));
        assert!(!is_ours(SITE));
    }
}
