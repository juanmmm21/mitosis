//! Dispositivos emulados. No saben nada de KVM: reciben accesos y dicen si hay interrupción.

mod block;
mod bounded;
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
pub use bounded::bounded;
pub use net::{Call, Line, Lookup, Name, Net, NetState, Request, Switchboard};
pub use overlay::{BLOCK_SIZE, BlankLayer, Image, ImageState, MAX_UNSAVED, Overlay};
pub use ram::{BadAddress, GuestRam};
pub use serial::{Serial, SerialState};
pub use vsock::{Connector, Vsock, VsockPorts, VsockState};
pub use waker::{Interest, Outward, Waker};
