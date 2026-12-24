//! Lo que se dicen el anfitrión y el agente del invitado. Cada conexión es una sola petición.
//!
//! Un mensaje es un byte de tipo, la longitud en 32 bits y el contenido. Ningún lado se fía del otro:
//! los tamaños tienen tope y todo se comprueba al leer.

mod client;
mod message;
mod wire;

pub use client::{Client, ClientError, Output};
pub use message::{Command, ENTROPY_SIZE, ExitStatus, FromGuest, Renewal, ToGuest};
pub use wire::{MAX_MESSAGE, ProtocolError, read_message, write_message};

/// Puerto del invitado donde escucha el agente.
pub const AGENT_PORT: u32 = 1024;
/// Puerto del anfitrión al que llama el agente cuando ya escucha.
pub const READY_PORT: u32 = 1025;
/// Trozo en el que se mandan los datos.
pub const CHUNK_SIZE: usize = 32 << 10;
