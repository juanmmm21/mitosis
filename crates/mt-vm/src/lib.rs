//! Máquina virtual: carga del kernel, estado inicial de la CPU y bucle de la vCPU.

mod boot;
mod dump;
mod elf;
mod error;
mod initramfs;
mod machine;

pub use dump::RegisterDump;
pub use error::{Error, Result};
pub use initramfs::Initramfs;
pub use machine::{Config, Machine, Outcome};
pub use mt_kvm::Kicker;
