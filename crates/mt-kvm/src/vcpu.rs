use crate::error::{Error, Result};
use crate::ioctl;
use crate::sys::{
    self, CpuidEntry, CpuidHeader, CpuidTable, MsrEntry, MsrsHeader, OneMsr, Regs, RunHeader,
    RunIo, RunMmio, SpecialRegs,
};
use crate::vm::VmShared;
use std::io;
use std::mem::offset_of;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

/// Motivo por el que la vCPU devolvió el control. Los `&mut` son lo que leerá el invitado.
#[derive(Debug)]
pub enum Exit<'a> {
    /// `data` lleva uno o varios accesos seguidos de `size` bytes (`rep outs`).
    PortWrite {
        port: u16,
        size: usize,
        data: &'a [u8],
    },
    PortRead {
        port: u16,
        size: usize,
        data: &'a mut [u8],
    },
    MmioWrite {
        address: u64,
        data: &'a [u8],
    },
    MmioRead {
        address: u64,
        data: &'a mut [u8],
    },
    Halted,
    /// Triple fallo: el invitado se quedó sin forma de atender una excepción.
    Shutdown,
    /// La cortó un [`Kicker`] u otra señal.
    Interrupted,
    FailedEntry {
        reason: u64,
    },
    InternalError {
        suberror: u32,
    },
    Other(u32),
}

#[derive(Debug)]
struct RunArea {
    base: NonNull<u8>,
    len: usize,
    /// Hilo que está dentro de `KVM_RUN`, o 0.
    runner: AtomicI32,
}

// SAFETY: lo único que se toca desde otro hilo es `immediate_exit`, y siempre como atómico.
unsafe impl Send for RunArea {}
// SAFETY: igual que arriba; el resto del área solo se usa a través de `&mut Vcpu`.
unsafe impl Sync for RunArea {}

impl RunArea {
    fn immediate_exit(&self) -> &AtomicU8 {
        // SAFETY: está dentro del mapa, un u8 no exige alineación y todos los accesos son atómicos.
        unsafe {
            AtomicU8::from_ptr(
                self.base
                    .as_ptr()
                    .add(offset_of!(RunHeader, immediate_exit)),
            )
        }
    }

    /// Copia un campo del área.
    fn load<T: Copy>(&self, offset: usize) -> T {
        debug_assert!(offset + size_of::<T>() <= self.len);
        // SAFETY: los usos son desplazamientos constantes de `kvm_run`, menores que RUN_MIN_SIZE,
        // y los tipos leídos admiten cualquier patrón de bits.
        unsafe { ptr::read_unaligned(self.base.as_ptr().add(offset).cast()) }
    }
}

impl Drop for RunArea {
    fn drop(&mut self) {
        // SAFETY: es el mapa creado en `Vcpu::new`.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.len) };
    }
}

/// Saca a una vCPU de la ejecución desde otro hilo.
#[derive(Clone, Debug)]
pub struct Kicker {
    area: Arc<RunArea>,
}

impl Kicker {
    /// La ejecución en curso, o la siguiente si no hay ninguna, acaba con [`Exit::Interrupted`].
    pub fn kick(&self) {
        // El orden cierra la carrera: si la vCPU aún no ha entrado, verá la marca; si ya está
        // dentro, la señal la saca.
        self.area.immediate_exit().store(1, Ordering::SeqCst);
        let thread = self.area.runner.load(Ordering::SeqCst);
        if thread != 0 {
            // SAFETY: señal con manejador vacío a un hilo de este proceso; si ya acabó, da ESRCH.
            unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), thread, libc::SIGRTMIN()) };
        }
    }
}

extern "C" fn ignore_signal(_: libc::c_int) {}

/// Un manejador vacío y sin `SA_RESTART`, para que la señal corte el `ioctl` y nada más.
fn install_kick_handler() -> Result<()> {
    static INSTALLED: OnceLock<std::result::Result<(), i32>> = OnceLock::new();
    let outcome = INSTALLED.get_or_init(|| {
        // SAFETY: `sigaction` a cero es válida y el manejador no hace nada.
        let result = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigaction(libc::SIGRTMIN(), &raw const action, ptr::null_mut())
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
        }
    });
    outcome.map_err(|code| Error::Os {
        operation: "sigaction",
        source: io::Error::from_raw_os_error(code),
    })
}

#[derive(Debug)]
pub struct Vcpu {
    fd: OwnedFd,
    area: Arc<RunArea>,
    _vm: Arc<VmShared>,
}

impl Vcpu {
    pub(crate) fn new(fd: OwnedFd, run_size: usize, vm: Arc<VmShared>) -> Result<Self> {
        install_kick_handler()?;
        if run_size < sys::RUN_MIN_SIZE {
            return Err(Error::MalformedExit("kvm_run area is too small"));
        }
        // SAFETY: mapa nuevo del tamaño que dice KVM.
        let address = unsafe {
            libc::mmap(
                ptr::null_mut(),
                run_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(Error::last_os("mmap of kvm_run"));
        }
        let base = NonNull::new(address.cast()).ok_or(Error::MalformedExit("null kvm_run area"))?;
        let area = Arc::new(RunArea {
            base,
            len: run_size,
            runner: AtomicI32::new(0),
        });
        Ok(Self { fd, area, _vm: vm })
    }

    #[must_use]
    pub fn kicker(&self) -> Kicker {
        Kicker {
            area: Arc::clone(&self.area),
        }
    }

    pub fn regs(&self) -> Result<Regs> {
        let mut regs = Regs::default();
        // SAFETY: puntero a una estructura viva del tamaño que escribe KVM.
        unsafe {
            ioctl(
                self.raw(),
                sys::GET_REGS,
                (&raw mut regs) as u64,
                "KVM_GET_REGS",
            )
        }?;
        Ok(regs)
    }

    pub fn set_regs(&mut self, regs: &Regs) -> Result<()> {
        // SAFETY: puntero a una estructura viva del tamaño que lee KVM.
        unsafe {
            ioctl(
                self.raw(),
                sys::SET_REGS,
                ptr::from_ref(regs) as u64,
                "KVM_SET_REGS",
            )
        }?;
        Ok(())
    }

    pub fn special_regs(&self) -> Result<SpecialRegs> {
        let mut regs = SpecialRegs::default();
        // SAFETY: puntero a una estructura viva del tamaño que escribe KVM.
        unsafe {
            ioctl(
                self.raw(),
                sys::GET_SREGS,
                (&raw mut regs) as u64,
                "KVM_GET_SREGS",
            )
        }?;
        Ok(regs)
    }

    pub fn set_special_regs(&mut self, regs: &SpecialRegs) -> Result<()> {
        // SAFETY: puntero a una estructura viva del tamaño que lee KVM.
        unsafe {
            ioctl(
                self.raw(),
                sys::SET_SREGS,
                ptr::from_ref(regs) as u64,
                "KVM_SET_SREGS",
            )
        }?;
        Ok(())
    }

    pub fn set_cpuid(&mut self, entries: &[CpuidEntry]) -> Result<()> {
        let mut table = Box::new(CpuidTable {
            header: CpuidHeader {
                count: 0,
                padding: 0,
            },
            entries: [CpuidEntry::default(); sys::MAX_CPUID_ENTRIES],
        });
        table
            .entries
            .get_mut(..entries.len())
            .ok_or(Error::TooManyCpuidEntries(entries.len()))?
            .copy_from_slice(entries);
        table.header.count = entries.len() as u32;
        // SAFETY: la cabecera anuncia justo las entradas que lleva detrás.
        unsafe {
            ioctl(
                self.raw(),
                sys::SET_CPUID2,
                (&raw const *table) as u64,
                "KVM_SET_CPUID2",
            )
        }?;
        Ok(())
    }

    pub fn set_msr(&mut self, index: u32, data: u64) -> Result<()> {
        let request = OneMsr {
            header: MsrsHeader {
                count: 1,
                padding: 0,
            },
            entry: MsrEntry {
                index,
                reserved: 0,
                data,
            },
        };
        // SAFETY: la cabecera anuncia una entrada, que va detrás.
        let written = unsafe {
            ioctl(
                self.raw(),
                sys::SET_MSRS,
                (&raw const request) as u64,
                "KVM_SET_MSRS",
            )
        }?;
        if written == 1 {
            Ok(())
        } else {
            Err(Error::MsrRejected(index))
        }
    }

    /// Ejecuta el invitado hasta que necesite algo del anfitrión.
    pub fn run(&mut self) -> Result<Exit<'_>> {
        // SAFETY: `gettid` no tiene requisitos.
        self.area
            .runner
            .store(unsafe { libc::gettid() }, Ordering::SeqCst);
        // SAFETY: sin argumento; la memoria del invitado sigue viva por `_vm`.
        let result = unsafe { libc::ioctl(self.raw(), sys::RUN as libc::Ioctl, 0) };
        let failure = (result < 0).then(io::Error::last_os_error);
        self.area.runner.store(0, Ordering::SeqCst);

        if let Some(source) = failure {
            return match source.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN) => {
                    self.area.immediate_exit().store(0, Ordering::SeqCst);
                    Ok(Exit::Interrupted)
                }
                _ => Err(Error::Os {
                    operation: "KVM_RUN",
                    source,
                }),
            };
        }
        self.decode_exit()
    }

    fn decode_exit(&mut self) -> Result<Exit<'_>> {
        let reason: u32 = self.area.load(offset_of!(RunHeader, exit_reason));
        Ok(match reason {
            sys::EXIT_IO => {
                let io: RunIo = self.area.load(sys::RUN_PAYLOAD_OFFSET);
                let size = usize::from(io.size);
                let len = size
                    .checked_mul(io.count as usize)
                    .filter(|len| *len > 0)
                    .ok_or(Error::MalformedExit("port access length"))?;
                let data = self.payload(io.data_offset as usize, len)?;
                if io.direction == sys::EXIT_IO_OUT {
                    Exit::PortWrite {
                        port: io.port,
                        size,
                        data,
                    }
                } else {
                    Exit::PortRead {
                        port: io.port,
                        size,
                        data,
                    }
                }
            }
            sys::EXIT_MMIO => {
                let mmio: RunMmio = self.area.load(sys::RUN_PAYLOAD_OFFSET);
                let len = mmio.len as usize;
                if len > mmio.data.len() {
                    return Err(Error::MalformedExit("mmio access length"));
                }
                let data =
                    self.payload(sys::RUN_PAYLOAD_OFFSET + offset_of!(RunMmio, data), len)?;
                if mmio.is_write != 0 {
                    Exit::MmioWrite {
                        address: mmio.address,
                        data,
                    }
                } else {
                    Exit::MmioRead {
                        address: mmio.address,
                        data,
                    }
                }
            }
            sys::EXIT_HLT => Exit::Halted,
            sys::EXIT_SHUTDOWN => Exit::Shutdown,
            sys::EXIT_INTR => Exit::Interrupted,
            sys::EXIT_FAIL_ENTRY => Exit::FailedEntry {
                reason: self.area.load(sys::RUN_PAYLOAD_OFFSET),
            },
            sys::EXIT_INTERNAL_ERROR => Exit::InternalError {
                suberror: self.area.load(sys::RUN_PAYLOAD_OFFSET),
            },
            other => Exit::Other(other),
        })
    }

    /// Trozo del área con los datos de la salida, separado de la cabecera que tocan otros hilos.
    fn payload(&mut self, offset: usize, len: usize) -> Result<&mut [u8]> {
        let end = offset
            .checked_add(len)
            .ok_or(Error::MalformedExit("payload range"))?;
        if offset < sys::RUN_PAYLOAD_OFFSET || end > self.area.len {
            return Err(Error::MalformedExit("payload range"));
        }
        // SAFETY: rango dentro del mapa; con la vCPU parada solo lo usa quien tiene `&mut self`.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.area.base.as_ptr().add(offset), len) })
    }

    fn raw(&self) -> i32 {
        self.fd.as_raw_fd()
    }
}
