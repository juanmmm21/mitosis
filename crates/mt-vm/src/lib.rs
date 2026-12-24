//! Máquina virtual: carga del kernel, estado inicial de la CPU y bucle de la vCPU.

mod boot;
mod bus;
mod dump;
mod elf;
mod error;
mod initramfs;
mod machine;
mod mp_table;

pub use dump::RegisterDump;
pub use error::{Error, Result};
pub use initramfs::Initramfs;
pub use machine::{Config, Fresh, Machine, Outcome, Template};
pub use mt_devices::{Connector, Image, Overlay, Vsock, VsockPorts};
pub use mt_kvm::Kicker;
