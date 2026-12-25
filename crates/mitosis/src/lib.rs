//! Supervisor: guarda las plantillas y tiene cada máquina en su propio proceso (ADR 0002).

mod agent;
mod allow;
mod call;
mod console;
mod control;
mod excerpt;
mod family;
mod mcp;
mod outside;
mod patch;
mod project;
mod supervisor;
mod tools;
mod trial;
mod worker;

pub use agent::{Agent, AgentError, Report};
pub use allow::{AllowList, Destination, DestinationError};
pub use console::Console;
pub use control::ControlError;
pub use family::{LimitError, Limits, Place};
pub use mcp::serve as serve_tools;
pub use outside::{Lookup, Name, Outside, look_up};
pub use patch::Patch;
pub use project::{Ending, PROJECT_DIRECTORY, Prepared, Project, ProjectError, Recipe, try_out};
pub use supervisor::{Boot, Error, Running, Supervisor};
pub use tools::Toolbox;
pub use trial::{Trial, try_patch};
pub use worker::serve as serve_machine;

use mt_protocol::{AGENT_PORT, READY_PORT};
use mt_vm::VsockPorts;

/// Orden con la que el ejecutable se convierte en el proceso de una máquina.
pub const MACHINE_COMMAND: &str = "machine";
/// Orden con la que sirve a un agente las herramientas de una máquina con nombre.
pub const MCP_COMMAND: &str = "mcp";

/// Los puertos por los que se habla con el agente.
pub(crate) const AGENT_CHANNEL: VsockPorts = VsockPorts {
    agent: AGENT_PORT,
    ready: READY_PORT,
};
