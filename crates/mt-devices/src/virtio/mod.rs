//! virtio 1.x: colas y transporte por registros en memoria (virtio-mmio, versión 2).

mod mmio;
mod queue;

pub use mmio::{Mmio, MmioState, VirtioDevice};
pub use queue::{Buffers, Chain, Queue, QueueError};

/// Dispositivo moderno, sin la compatibilidad con virtio 0.9.
pub const FEATURE_VERSION_1: u64 = 1 << 32;
