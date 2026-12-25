//! Máquina virtual: carga del kernel, estado inicial de la CPU y bucle de la vCPU.

mod boot;
mod bus;
mod dump;
mod elf;
mod error;
mod initramfs;
mod machine;
mod mp_table;
mod template;

pub use boot::MAX_CPUS;
pub use dump::RegisterDump;
pub use error::{Error, Result};
pub use initramfs::Initramfs;
pub use machine::{Config, Fresh, Host, Kicker, Machine, Outcome};
pub use mt_devices::{
    BlankLayer, Call, Connector, Image, Line, Lookup, MAX_UNSAVED, Name, Net, Overlay, Request,
    Switchboard, Vsock, VsockPorts,
};
pub use mt_kvm::resolver::{ResolveError, resolve};
pub use mt_kvm::{Child, Error as KvmError, enclose, spawn};
pub use template::{Template, TemplateState};
