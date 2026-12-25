use crate::error::{Error, Result};
use crate::ioctl;
use crate::memory::GuestMemory;
use crate::sys::{
    self, CpuidEntry, CpuidHeader, CpuidTable, IrqLevel, MemoryRegion, MsrIndexTable, PitConfig,
};
use crate::vcpu::Vcpu;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError};

/// Tres páginas que KVM necesita en Intel, en un hueco del espacio físico sin RAM ni dispositivos.
const TSS_ADDRESS: u64 = 0xfffb_d000;

#[derive(Debug)]
pub struct Kvm {
    device: File,
}

impl Kvm {
    pub fn open() -> Result<Self> {
        let device = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|source| Error::Os {
                operation: "opening /dev/kvm",
                source,
            })?;
        let kvm = Self { device };
        // SAFETY: sin argumento.
        let version = unsafe { ioctl(kvm.fd(), sys::GET_API_VERSION, 0, "KVM_GET_API_VERSION") }?;
        if version != sys::API_VERSION {
            return Err(Error::ApiVersion(version));
        }
        for (capability, name) in [
            (sys::CAP_USER_MEMORY, "user memory regions"),
            (sys::CAP_IRQCHIP, "an in-kernel interrupt controller"),
            (sys::CAP_PIT2, "an in-kernel timer"),
            (sys::CAP_EXT_CPUID, "cpuid configuration"),
            (sys::CAP_IMMEDIATE_EXIT, "immediate exit"),
            (sys::CAP_XSAVE2, "vector state of any size"),
        ] {
            // SAFETY: el argumento es un entero.
            let present = unsafe {
                ioctl(
                    kvm.fd(),
                    sys::CHECK_EXTENSION,
                    capability,
                    "KVM_CHECK_EXTENSION",
                )
            }?;
            if present == 0 {
                return Err(Error::MissingCapability(name));
            }
        }
        Ok(kvm)
    }

    /// Lo que la CPU y KVM pueden ofrecer a un invitado.
    pub fn supported_cpuid(&self) -> Result<Vec<CpuidEntry>> {
        let mut table = Box::new(CpuidTable {
            header: CpuidHeader {
                count: sys::MAX_CPUID_ENTRIES as u32,
                padding: 0,
            },
            entries: [CpuidEntry::default(); sys::MAX_CPUID_ENTRIES],
        });
        let pointer = (&raw mut *table) as u64;
        // SAFETY: la tabla tiene sitio para las entradas que anuncia su cabecera.
        unsafe {
            ioctl(
                self.fd(),
                sys::GET_SUPPORTED_CPUID,
                pointer,
                "KVM_GET_SUPPORTED_CPUID",
            )
        }?;
        let count = table.header.count as usize;
        table
            .entries
            .get(..count)
            .map(<[CpuidEntry]>::to_vec)
            .ok_or(Error::TooManyCpuidEntries(count))
    }

    /// Los MSR que forman el estado de una vCPU, en el orden en que hay que devolverlos.
    fn msr_indices(&self) -> Result<Vec<u32>> {
        let mut table = Box::new(MsrIndexTable {
            count: sys::MAX_MSR_INDICES as u32,
            indices: [0; sys::MAX_MSR_INDICES],
        });
        // SAFETY: la tabla tiene sitio para los índices que anuncia su cabecera.
        unsafe {
            ioctl(
                self.fd(),
                sys::GET_MSR_INDEX_LIST,
                (&raw mut *table) as u64,
                "KVM_GET_MSR_INDEX_LIST",
            )
        }?;
        let mut indices: Vec<u32> = table
            .indices
            .into_iter()
            .take(table.count as usize)
            .collect();
        // El plazo del temporizador se mide con el TSC: tiene que ir cuando ya esté puesto.
        indices.sort_by_key(|&index| index == sys::MSR_TSC_DEADLINE);
        Ok(indices)
    }

    /// Crea una máquina con `memory` a partir de la dirección física 0.
    pub fn create_vm(&self, memory: Arc<GuestMemory>) -> Result<Vm> {
        // SAFETY: tipo de máquina 0, el normal en x86.
        let raw = unsafe { ioctl(self.fd(), sys::CREATE_VM, 0, "KVM_CREATE_VM") }?;
        // SAFETY: descriptor nuevo que nadie más posee.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: sin argumento.
        let run_size = unsafe {
            ioctl(
                self.fd(),
                sys::GET_VCPU_MMAP_SIZE,
                0,
                "KVM_GET_VCPU_MMAP_SIZE",
            )
        }?;
        // SAFETY: el argumento es un entero.
        let xsave_size = unsafe {
            ioctl(
                fd.as_raw_fd(),
                sys::CHECK_EXTENSION,
                sys::CAP_XSAVE2,
                "KVM_CHECK_EXTENSION",
            )
        }? as usize;
        if xsave_size < sys::XSAVE_MIN_SIZE {
            return Err(Error::MissingCapability("vector state of any size"));
        }
        let region = MemoryRegion {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: memory.size(),
            userspace_addr: memory.host_address(),
        };
        let vm = Vm {
            shared: Arc::new(VmShared {
                fd,
                _memory: memory,
                xsave_size,
                msr_indices: self.msr_indices()?,
            }),
            run_size: run_size as usize,
            pulse: Mutex::new(()),
        };
        // SAFETY: la región apunta a un mapa vivo que `VmShared` mantiene mientras exista la máquina.
        unsafe {
            ioctl(
                vm.fd(),
                sys::SET_USER_MEMORY_REGION,
                (&raw const region) as u64,
                "KVM_SET_USER_MEMORY_REGION",
            )
        }?;
        // SAFETY: el argumento es una dirección física del invitado.
        unsafe { ioctl(vm.fd(), sys::SET_TSS_ADDR, TSS_ADDRESS, "KVM_SET_TSS_ADDR") }?;
        Ok(vm)
    }

    fn fd(&self) -> i32 {
        self.device.as_raw_fd()
    }
}

/// Descriptor de la máquina junto a su memoria: ninguna vCPU puede sobrevivir a la RAM que usa.
#[derive(Debug)]
pub(crate) struct VmShared {
    fd: OwnedFd,
    _memory: Arc<GuestMemory>,
    /// Bytes que KVM lee y escribe al mover el estado vectorial de una vCPU.
    pub xsave_size: usize,
    pub msr_indices: Vec<u32>,
}

#[derive(Debug)]
pub struct Vm {
    shared: Arc<VmShared>,
    run_size: usize,
    pulse: Mutex<()>,
}

impl Vm {
    /// PIC, IOAPIC, LAPIC y PIT emulados por el kernel. Va antes de crear la primera vCPU.
    pub fn create_interrupt_controller(&self) -> Result<()> {
        // SAFETY: sin argumento.
        unsafe { ioctl(self.fd(), sys::CREATE_IRQCHIP, 0, "KVM_CREATE_IRQCHIP") }?;
        let config = PitConfig::default();
        let pointer = (&raw const config) as u64;
        // SAFETY: puntero a una estructura viva del tamaño que lee KVM.
        unsafe { ioctl(self.fd(), sys::CREATE_PIT2, pointer, "KVM_CREATE_PIT2") }?;
        Ok(())
    }

    /// Interrupción por flanco: sube y baja la línea.
    pub fn pulse_irq(&self, irq: u32) -> Result<()> {
        // De uno en uno: subir una línea que otro hilo aún no ha bajado no es un flanco, y el aviso se
        // perdería.
        let _turn = self.pulse.lock().unwrap_or_else(PoisonError::into_inner);
        for level in [1, 0] {
            let line = IrqLevel { irq, level };
            // SAFETY: puntero a una estructura viva del tamaño que lee KVM.
            unsafe {
                ioctl(
                    self.fd(),
                    sys::IRQ_LINE,
                    (&raw const line) as u64,
                    "KVM_IRQ_LINE",
                )
            }?;
        }
        Ok(())
    }

    pub fn create_vcpu(&self, id: u8) -> Result<Vcpu> {
        // SAFETY: el argumento es un entero.
        let raw = unsafe {
            ioctl(
                self.fd(),
                sys::CREATE_VCPU,
                u64::from(id),
                "KVM_CREATE_VCPU",
            )
        }?;
        // SAFETY: descriptor nuevo que nadie más posee.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Vcpu::new(fd, self.run_size, Arc::clone(&self.shared))
    }

    pub(crate) fn owns(&self, vcpu: &Vcpu) -> bool {
        Arc::ptr_eq(&self.shared, vcpu.vm())
    }

    pub(crate) fn fd(&self) -> i32 {
        self.shared.fd.as_raw_fd()
    }
}
