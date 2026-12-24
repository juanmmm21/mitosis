//! Dispositivos emulados. No saben nada de KVM: reciben accesos y dicen si hay interrupción.

mod serial;

pub use serial::Serial;
