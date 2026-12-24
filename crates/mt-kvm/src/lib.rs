//! KVM y memoria del invitado tras una interfaz segura. Es el único crate con `unsafe` (ADR 0001).

mod error;
mod memory;
pub mod sys;
mod vcpu;
mod vm;

pub use error::{Error, Result};
pub use memory::{GuestMemory, PAGE_SIZE};
pub use vcpu::{Exit, Kicker, Vcpu};
pub use vm::{Kvm, Vm};

use std::io;
use std::os::fd::RawFd;

/// `ioctl` que se reintenta si lo corta una señal.
///
/// # Safety
/// `argument` tiene que ser lo que espera `request`: un entero, o un puntero válido durante la
/// llamada a una estructura del tamaño que KVM va a leer o escribir.
unsafe fn ioctl(fd: RawFd, request: u64, argument: u64, operation: &'static str) -> Result<i32> {
    loop {
        // SAFETY: lo garantiza quien llama.
        let result = unsafe { libc::ioctl(fd, request as libc::Ioctl, argument) };
        if result >= 0 {
            return Ok(result);
        }
        let source = io::Error::last_os_error();
        if source.kind() != io::ErrorKind::Interrupted {
            return Err(Error::Os { operation, source });
        }
    }
}
