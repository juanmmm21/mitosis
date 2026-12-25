//! Lo que se dicen el anfitrión y el agente del invitado. Cada conexión es una sola petición.
//!
//! Un mensaje es un byte de tipo, la longitud en 32 bits y el contenido. Ningún lado se fía del otro:
//! los tamaños tienen tope y todo se comprueba al leer.

mod client;
mod message;
mod wire;

use std::net::Ipv4Addr;

pub use client::{Client, ClientError, Output};
pub use message::{Command, ENTROPY_SIZE, ExitStatus, FromGuest, Renewal, Search, ToGuest};
pub use wire::{MAX_MESSAGE, ProtocolError, read_message, write_message};

/// Puerto del invitado donde escucha el agente.
pub const AGENT_PORT: u32 = 1024;
/// Puerto del anfitrión al que llama el agente cuando ya escucha.
pub const READY_PORT: u32 = 1025;
/// Trozo en el que se mandan los datos.
pub const CHUNK_SIZE: usize = 32 << 10;

/// La red de toda máquina, siempre la misma porque ninguna ve la de otra. Con solo estas dos
/// direcciones, el invitado manda a la puerta de enlace todo lo que no sea suyo.
pub const GUEST_ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const GATEWAY_ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 1);
pub const NETWORK_PREFIX: u8 = 30;
