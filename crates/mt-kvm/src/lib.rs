//! KVM y memoria del invitado tras una interfaz segura. Es el único crate con `unsafe` (ADR 0001).

mod cage;
mod error;
mod memory;
mod process;
pub mod random;
pub mod resolver;
mod state;
pub mod sys;
mod vcpu;
mod vm;

pub use cage::enclose;
pub use error::{Error, Result};
pub use memory::{GuestMemory, PAGE_SIZE, PageMap, SealedMemory};
pub use process::{Child, spawn};
pub use state::{VcpuState, VmState};
pub use vcpu::{Exit, Kicker, Vcpu};
pub use vm::{Kvm, Vm};

use std::io;
use std::mem::MaybeUninit;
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

/// `ioctl` que rellena una estructura.
///
/// # Safety
/// `request` tiene que escribir un `T` entero como mucho, y `T` admitir cualquier patrón de bits.
unsafe fn ioctl_get<T>(fd: RawFd, request: u64, operation: &'static str) -> Result<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    // SAFETY: puntero a memoria viva del tamaño que garantiza quien llama.
    unsafe { ioctl(fd, request, value.as_mut_ptr() as u64, operation) }?;
    // SAFETY: empezó a cero y KVM solo ha escrito bits válidos para `T`.
    Ok(unsafe { value.assume_init() })
}

/// `ioctl` que lee una estructura.
///
/// # Safety
/// `request` tiene que leer un `T` entero como mucho.
unsafe fn ioctl_set<T>(fd: RawFd, request: u64, value: &T, operation: &'static str) -> Result<i32> {
    // SAFETY: puntero a una estructura viva del tamaño que garantiza quien llama.
    unsafe { ioctl(fd, request, std::ptr::from_ref(value) as u64, operation) }
}
