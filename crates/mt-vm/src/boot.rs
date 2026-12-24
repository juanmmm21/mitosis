//! Protocolo de arranque de 64 bits de Linux: tablas, mapa de memoria y registros iniciales.

use crate::elf::{self, LoadedKernel};
use crate::error::{Error, Result};
use crate::mp_table;
use mt_kvm::sys::{CpuidEntry, Regs, Segment};
use mt_kvm::{GuestMemory, PAGE_SIZE, Vcpu};

const GDT: u64 = 0x500;
const ZERO_PAGE: u64 = 0x7000;
pub(crate) const STACK_TOP: u64 = 0x8000;
const PML4: u64 = 0x9000;
const PDPT: u64 = 0xa000;
const PAGE_DIRECTORIES: u64 = 0xb000;
const COMMAND_LINE: u64 = 0x2_0000;
const COMMAND_LINE_MAX: usize = 2048;
/// Fin de la RAM baja que Linux puede usar; por encima, hasta 1 MiB, un PC tiene la BIOS y la pantalla.
const LOW_MEMORY_END: u64 = mp_table::ADDRESS;
pub(crate) const HIGH_MEMORY: u64 = 0x10_0000;

/// Tope de RAM: desde aquí hasta 4 GiB van los dispositivos y los controladores de interrupciones.
pub(crate) const MAX_MEMORY: u64 = 3 << 30;

pub(crate) fn check_memory(size: u64) -> Result<()> {
    if size <= HIGH_MEMORY || size > MAX_MEMORY {
        return Err(Error::Memory {
            size,
            reason: "it must be between 1 MiB and 3 GiB",
        });
    }
    Ok(())
}

const PRESENT_WRITABLE: u64 = 0b11;
const LARGE_PAGE: u64 = 1 << 7;
const IDENTITY_GIB: u64 = 4;

const CODE_SELECTOR: u16 = 0x10;
const DATA_SELECTOR: u16 = 0x18;
const CR0_PROTECTED: u64 = 1;
const CR0_EXTENSION: u64 = 1 << 4;
const CR0_PAGING: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LONG_ENABLE: u64 = 1 << 8;
const EFER_LONG_ACTIVE: u64 = 1 << 10;

const MSR_MTRR_DEFAULT_TYPE: u32 = 0x2ff;
const MTRR_ENABLED_WRITE_BACK: u64 = (1 << 11) | 6;

/// Coloca kernel, initramfs y línea de órdenes, y deja la vCPU lista para saltar al kernel.
pub(crate) fn prepare_linux(
    vcpu: &mut Vcpu,
    memory: &GuestMemory,
    kernel: &[u8],
    initramfs: &[u8],
    command_line: &str,
) -> Result<()> {
    let loaded = elf::load(kernel, memory, HIGH_MEMORY)?;
    let initramfs_address = place_initramfs(memory, &loaded, initramfs)?;

    if command_line.len() >= COMMAND_LINE_MAX || command_line.contains('\0') {
        return Err(Error::CommandLine(COMMAND_LINE_MAX));
    }
    memory.write(COMMAND_LINE, command_line.as_bytes())?;
    memory.write(COMMAND_LINE + command_line.len() as u64, &[0])?;

    memory.write(mp_table::ADDRESS, &mp_table::build())?;
    let page = zero_page(memory.size(), initramfs_address, initramfs.len() as u32);
    memory.write(ZERO_PAGE, &page)?;
    enter_long_mode(vcpu, memory, loaded.entry, ZERO_PAGE)
}

fn place_initramfs(memory: &GuestMemory, kernel: &LoadedKernel, initramfs: &[u8]) -> Result<u64> {
    let too_small = Error::Memory {
        size: memory.size(),
        reason: "the initramfs does not fit after the kernel",
    };
    match memory.size().checked_sub(initramfs.len() as u64) {
        Some(address) if address - address % PAGE_SIZE >= kernel.end => {
            let address = address - address % PAGE_SIZE;
            memory.write(address, initramfs)?;
            Ok(address)
        }
        _ => Err(too_small),
    }
}

/// `struct boot_params`, con los desplazamientos de Documentation/arch/x86/boot.rst.
fn zero_page(memory_size: u64, initramfs: u64, initramfs_size: u32) -> [u8; PAGE_SIZE as usize] {
    const USABLE: u32 = 1;
    let mut page = [0; PAGE_SIZE as usize];
    let mut put =
        |offset: usize, bytes: &[u8]| page[offset..offset + bytes.len()].copy_from_slice(bytes);

    put(0x1fe, &0xaa55u16.to_le_bytes());
    put(0x202, b"HdrS");
    put(0x206, &0x020fu16.to_le_bytes());
    put(0x210, &[0xff]); // cargador sin identificador asignado
    put(0x218, &(initramfs as u32).to_le_bytes());
    put(0x21c, &initramfs_size.to_le_bytes());
    put(0x228, &(COMMAND_LINE as u32).to_le_bytes());
    put(0x238, &(COMMAND_LINE_MAX as u32 - 1).to_le_bytes());

    let regions = [
        (0, LOW_MEMORY_END),
        (HIGH_MEMORY, memory_size - HIGH_MEMORY),
    ];
    put(0x1e8, &[regions.len() as u8]);
    for (index, (start, size)) in regions.into_iter().enumerate() {
        let entry = 0x2d0 + index * 20;
        put(entry, &start.to_le_bytes());
        put(entry + 8, &size.to_le_bytes());
        put(entry + 16, &USABLE.to_le_bytes());
    }
    page
}

/// Modo de 64 bits con los primeros 4 GiB mapeados tal cual, en páginas de 2 MiB.
pub(crate) fn enter_long_mode(
    vcpu: &mut Vcpu,
    memory: &GuestMemory,
    entry: u64,
    boot_params: u64,
) -> Result<()> {
    memory.write(PML4, &(PDPT | PRESENT_WRITABLE).to_le_bytes())?;
    for gib in 0..IDENTITY_GIB {
        let directory = PAGE_DIRECTORIES + gib * PAGE_SIZE;
        memory.write(
            PDPT + gib * 8,
            &(directory | PRESENT_WRITABLE).to_le_bytes(),
        )?;
        for index in 0..512 {
            let physical = (gib << 30) | (index << 21);
            let page = physical | PRESENT_WRITABLE | LARGE_PAGE;
            memory.write(directory + index * 8, &page.to_le_bytes())?;
        }
    }

    let gdt: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
    for (index, descriptor) in (0u64..).zip(gdt) {
        memory.write(GDT + index * 8, &descriptor.to_le_bytes())?;
    }

    let flat = Segment {
        limit: u32::MAX,
        present: 1,
        s: 1,
        g: 1,
        ..Segment::default()
    };
    let code = Segment {
        selector: CODE_SELECTOR,
        type_: 0xb,
        l: 1,
        ..flat
    };
    let data = Segment {
        selector: DATA_SELECTOR,
        type_: 0x3,
        db: 1,
        ..flat
    };

    let mut special = vcpu.special_regs()?;
    special.cs = code;
    for segment in [
        &mut special.ds,
        &mut special.es,
        &mut special.fs,
        &mut special.gs,
        &mut special.ss,
    ] {
        *segment = data;
    }
    special.gdt.base = GDT;
    special.gdt.limit = (gdt.len() * 8 - 1) as u16;
    special.idt.base = 0;
    special.idt.limit = 0;
    special.cr0 = CR0_PROTECTED | CR0_EXTENSION | CR0_PAGING;
    special.cr3 = PML4;
    special.cr4 = CR4_PAE;
    special.efer = EFER_LONG_ENABLE | EFER_LONG_ACTIVE;
    vcpu.set_special_regs(&special)?;

    // Sin un tipo por defecto, Linux trata toda la RAM como no cacheable y desactiva PAT.
    vcpu.set_msr(MSR_MTRR_DEFAULT_TYPE, MTRR_ENABLED_WRITE_BACK)?;

    vcpu.set_regs(&Regs {
        rip: entry,
        rsi: boot_params,
        rsp: STACK_TOP,
        rflags: 0x2,
        ..Regs::default()
    })?;
    Ok(())
}

/// KVM describe la CPU del anfitrión; aquí se deja como un procesador de un solo núcleo y sin
/// virtualización: una máquina dentro de otra tendría un estado que no se guarda al congelar.
pub(crate) fn single_cpu(mut entries: Vec<CpuidEntry>) -> Vec<CpuidEntry> {
    const HYPER_THREADING: u32 = 1 << 28;
    const TSC_DEADLINE: u32 = 1 << 24;
    const HYPERVISOR: u32 = 1 << 31;
    const INTEL_VIRTUALIZATION: u32 = 1 << 5;
    const AMD_VIRTUALIZATION: u32 = 1 << 2;

    // Topología extendida: sin estas hojas, Linux usa las clásicas, que ya dicen un núcleo.
    entries.retain(|entry| !matches!(entry.function, 0xb | 0x1f | 0x8000_001e | 0x8000_0026));
    for entry in &mut entries {
        match entry.function {
            1 => {
                entry.ebx = (entry.ebx & 0xffff) | (1 << 16);
                entry.ecx |= TSC_DEADLINE | HYPERVISOR;
                entry.ecx &= !INTEL_VIRTUALIZATION;
                entry.edx &= !HYPER_THREADING;
            }
            4 | 0x8000_001d => entry.eax &= 0x3fff,
            0x8000_0001 => entry.ecx &= !AMD_VIRTUALIZATION,
            0x8000_0008 => entry.ecx = 0,
            _ => {}
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_page_describes_all_the_memory() {
        let page = zero_page(256 << 20, 0x0f00_0000, 1234);
        let u64_at = |offset: usize| u64::from_le_bytes(*page[offset..].first_chunk().unwrap());
        assert_eq!(page[0x1e8], 2);
        assert_eq!((u64_at(0x2d0), u64_at(0x2d8)), (0, LOW_MEMORY_END));
        assert_eq!(
            (u64_at(0x2e4), u64_at(0x2ec)),
            (HIGH_MEMORY, (256 << 20) - HIGH_MEMORY)
        );
        assert_eq!(&page[0x21c..0x220], &1234u32.to_le_bytes());
    }

    #[test]
    fn cpuid_reports_one_core_that_cannot_virtualize() {
        let entry = |function, value| CpuidEntry {
            function,
            eax: value,
            ebx: value,
            ecx: value,
            edx: value,
            ..CpuidEntry::default()
        };
        let cpuid = single_cpu(vec![
            entry(1, u32::MAX),
            entry(0xb, 1),
            entry(0x8000_0008, u32::MAX),
            entry(0x8000_0001, u32::MAX),
        ]);
        assert_eq!(cpuid.len(), 3);
        assert_eq!(cpuid[0].ebx >> 16, 1);
        assert_eq!(cpuid[0].edx & (1 << 28), 0);
        assert_eq!(cpuid[1].ecx, 0);
        assert_eq!((cpuid[0].ecx & (1 << 5), cpuid[2].ecx & (1 << 2)), (0, 0));
    }
}
