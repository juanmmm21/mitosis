//! Dispositivos emulados. No saben nada de KVM: reciben accesos y dicen si hay interrupción.

mod block;
mod net;
mod overlay;
mod ram;
mod serial;
#[cfg(test)]
mod testing;
pub mod virtio;
mod vsock;
mod waker;

pub use block::Block;
pub use net::Net;
pub use overlay::{BLOCK_SIZE, BlankLayer, Image, ImageState, Overlay};
pub use ram::{BadAddress, GuestRam};
pub use serial::{Serial, SerialState};
pub use vsock::{Connector, Interest, Vsock, VsockPorts, VsockState};
pub use waker::Waker;
