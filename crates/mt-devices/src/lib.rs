//! Dispositivos emulados. No saben nada de KVM: reciben accesos y dicen si hay interrupción.

mod ram;
mod serial;
#[cfg(test)]
mod testing;
pub mod virtio;

pub use ram::{BadAddress, GuestRam};
pub use serial::Serial;
