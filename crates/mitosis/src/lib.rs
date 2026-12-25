//! Supervisor: guarda las plantillas y tiene cada máquina en su propio proceso (ADR 0002).

mod allow;
mod console;
mod control;
mod family;
mod outside;
mod supervisor;
mod worker;

pub use allow::{AllowList, Destination, DestinationError};
pub use console::Console;
pub use control::ControlError;
pub use family::{LimitError, Limits, Place};
pub use outside::{Lookup, Name, Outside, look_up};
pub use supervisor::{Boot, Error, Running, Supervisor};
pub use worker::serve as serve_machine;

use mt_protocol::{AGENT_PORT, READY_PORT};
use mt_vm::VsockPorts;

/// Orden con la que el ejecutable se convierte en el proceso de una máquina.
pub const MACHINE_COMMAND: &str = "machine";

/// Los puertos por los que se habla con el agente.
pub(crate) const AGENT_CHANNEL: VsockPorts = VsockPorts {
    agent: AGENT_PORT,
    ready: READY_PORT,
};
