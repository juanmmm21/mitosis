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

/// Las que admite el kernel invitado (`CONFIG_NR_CPUS`).
pub const MAX_CPUS: u8 = 16;

pub(crate) fn check_cpus(cpus: u8) -> Result<()> {
    if (1..=MAX_CPUS).contains(&cpus) {
        Ok(())
    } else {
        Err(Error::Cpus(cpus))
    }
}

pub(crate) fn check_memory(size: u64) -> Result<()> {
    if size <= HIGH_MEMORY || size > MAX_MEMORY {
        return Err(Error::Memory {
            size,
            reason: "it must be between 1 MiB and 3 GiB",
        });
    }
    Ok(())
}

/// Linux la lee hasta el primer cero, que también tiene que caber.
fn check_command_line(text: &str) -> Result<()> {
    if text.len() >= COMMAND_LINE_MAX || text.contains('\0') {
        return Err(Error::CommandLine(COMMAND_LINE_MAX));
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
    cpus: u8,
) -> Result<()> {
    let loaded = elf::load(kernel, memory, HIGH_MEMORY)?;
    let initramfs_address = place_initramfs(memory, &loaded, initramfs)?;

    check_command_line(command_line)?;
    memory.write(COMMAND_LINE, command_line.as_bytes())?;
    memory.write(COMMAND_LINE + command_line.len() as u64, &[0])?;

    memory.write(mp_table::ADDRESS, &mp_table::build(cpus))?;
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

    vcpu.set_regs(&Regs {
        rip: entry,
        rsi: boot_params,
        rsp: STACK_TOP,
        rflags: 0x2,
        ..Regs::default()
    })?;
    Ok(())
}

/// Lo que un firmware dejaría puesto en cada vCPU antes de arrancar nada.
pub(crate) fn prepare_cpu(vcpu: &mut Vcpu, cpuid: &[CpuidEntry]) -> Result<()> {
    vcpu.set_cpuid(cpuid)?;
    // Sin un tipo por defecto, Linux trata toda la RAM como no cacheable y desactiva PAT.
    vcpu.set_msr(MSR_MTRR_DEFAULT_TYPE, MTRR_ENABLED_WRITE_BACK)?;
    Ok(())
}

/// KVM describe la CPU del anfitrión; aquí se deja como la vCPU `id` de un procesador con `cpus` núcleos
/// de un hilo, que comparten la caché de tercer nivel. Va sin virtualización: una máquina dentro de otra
/// tendría un estado que no se guarda al congelar.
pub(crate) fn cpuid_for(mut entries: Vec<CpuidEntry>, id: u8, cpus: u8) -> Vec<CpuidEntry> {
    const HYPER_THREADING: u32 = 1 << 28;
    const TSC_DEADLINE: u32 = 1 << 24;
    const HYPERVISOR: u32 = 1 << 31;
    const INTEL_VIRTUALIZATION: u32 = 1 << 5;
    const AMD_VIRTUALIZATION: u32 = 1 << 2;
    const TOPOLOGY: u32 = 0xb;
    const SIGNIFICANT_INDEX: u32 = 1;
    const THREAD_LEVEL: u32 = 1 << 8;
    const CORE_LEVEL: u32 = 2 << 8 | 1;

    let (id, cpus) = (u32::from(id), u32::from(cpus));
    // Bits del identificador que distinguen un núcleo de otro.
    let core_bits = cpus.next_power_of_two().trailing_zeros();
    let last_core = (1 << core_bits) - 1;
    let sharing = |cache: u32| {
        const THIRD_LEVEL: u32 = 3;
        let shared = (cache >> 5) & 0b111 == THIRD_LEVEL;
        (cache & 0x3fff) | if shared { last_core << 14 } else { 0 }
    };

    // La topología va solo en la hoja que entienden Intel y AMD; las demás dirían la del anfitrión.
    entries.retain(|entry| !matches!(entry.function, TOPOLOGY | 0x1f | 0x8000_0026));
    for entry in &mut entries {
        match entry.function {
            1 => {
                entry.ebx = (entry.ebx & 0xffff) | (cpus << 16) | (id << 24);
                entry.ecx |= TSC_DEADLINE | HYPERVISOR;
                entry.ecx &= !INTEL_VIRTUALIZATION;
                entry.edx &= !HYPER_THREADING;
                if cpus > 1 {
                    entry.edx |= HYPER_THREADING;
                }
            }
            4 => entry.eax = sharing(entry.eax) | (last_core << 26),
            0x8000_001d => entry.eax = sharing(entry.eax),
            0x8000_0001 => entry.ecx &= !AMD_VIRTUALIZATION,
            0x8000_0008 => entry.ecx = (cpus - 1) | (core_bits << 12),
            0x8000_001e => (entry.eax, entry.ebx, entry.ecx) = (id, id, 0),
            _ => {}
        }
    }
    let levels = [(0, 1, THREAD_LEVEL), (core_bits, cpus, CORE_LEVEL)];
    entries.extend(
        (0..)
            .zip(levels)
            .map(|(index, (eax, ebx, ecx))| CpuidEntry {
                function: TOPOLOGY,
                index,
                flags: SIGNIFICANT_INDEX,
                eax,
                ebx,
                ecx,
                edx: id,
                ..CpuidEntry::default()
            }),
    );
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
    fn zero_page_says_where_everything_is() {
        let page = zero_page(256 << 20, 0x0f00_0000, 1234);
        let u32_at = |offset: usize| u32::from_le_bytes(*page[offset..].first_chunk().unwrap());
        assert_eq!(page[0x1fe..0x200], [0x55, 0xaa]);
        assert_eq!(page[0x202..0x206], *b"HdrS");
        assert_eq!(u32_at(0x218), 0x0f00_0000);
        assert_eq!(u32_at(0x228), 0x2_0000);
        assert_eq!(u32_at(0x238), 2047);
        assert_eq!((u32_at(0x2e0), u32_at(0x2f4)), (1, 1), "usable");
    }

    #[test]
    fn memory_leaves_room_for_the_devices() {
        const GIB: u64 = 1 << 30;
        for size in [HIGH_MEMORY + PAGE_SIZE, 512 << 20, 3 * GIB] {
            assert!(check_memory(size).is_ok(), "{size}");
        }
        for size in [0, HIGH_MEMORY, 3 * GIB + 1, 3 * GIB + PAGE_SIZE, u64::MAX] {
            assert!(check_memory(size).is_err(), "{size}");
        }
    }

    #[test]
    fn the_command_line_ends_where_it_seems_to() {
        assert!(check_command_line(&"x".repeat(2047)).is_ok());
        assert!(check_command_line(&"x".repeat(2048)).is_err());
        assert!(check_command_line("quiet\0panic=1").is_err());
    }

    #[test]
    fn the_initramfs_goes_last_without_touching_the_kernel() {
        let memory = GuestMemory::new(16 * PAGE_SIZE).unwrap();
        let place = |end: u64, contents: &[u8]| {
            let kernel = LoadedKernel { entry: 0, end };
            place_initramfs(&memory, &kernel, contents).ok()
        };
        let mut contents = vec![7; PAGE_SIZE as usize + 1];
        contents[PAGE_SIZE as usize] = 9;
        // Ocupa dos páginas, aunque de la última solo un byte.
        let start = 14 * PAGE_SIZE;
        assert_eq!(place(start, &contents), Some(start));
        let mut copied = vec![0; contents.len()];
        memory.read(start, &mut copied).unwrap();
        assert!(copied == contents);
        assert_eq!(place(start + 1, &contents), None);
        assert_eq!(place(0, &vec![0; 16 * PAGE_SIZE as usize + 1]), None);
    }

    fn entry(function: u32, value: u32) -> CpuidEntry {
        CpuidEntry {
            function,
            eax: value,
            ebx: value,
            ecx: value,
            edx: value,
            ..CpuidEntry::default()
        }
    }

    fn find(entries: &[CpuidEntry], function: u32, index: u32) -> CpuidEntry {
        let mut matching = entries
            .iter()
            .filter(|entry| (entry.function, entry.index) == (function, index));
        let found = *matching.next().unwrap();
        assert!(matching.next().is_none());
        found
    }

    #[test]
    fn cpuid_reports_one_core_that_cannot_virtualize() {
        let host = [1, 0xb, 0x8000_0001, 0x8000_0008].map(|leaf| entry(leaf, u32::MAX));
        let cpuid = cpuid_for(host.to_vec(), 0, 1);
        let basic = find(&cpuid, 1, 0);
        assert_eq!(basic.ebx >> 16, 1);
        assert_eq!(basic.edx & (1 << 28), 0);
        assert_eq!(basic.ecx & (1 << 5), 0);
        assert_eq!(find(&cpuid, 0x8000_0001, 0).ecx & (1 << 2), 0);
        assert_eq!(find(&cpuid, 0x8000_0008, 0).ecx, 0);
        let cores = find(&cpuid, 0xb, 1);
        assert_eq!((cores.eax, cores.ebx, cores.edx), (0, 1, 0));
    }

    #[test]
    fn cpuid_says_it_is_a_virtual_machine_and_what_is_shared() {
        const THIRD_LEVEL: u32 = 3 << 5;
        let host = [entry(1, 0), entry(0x8000_001d, THIRD_LEVEL)];
        let cpuid = cpuid_for(host.to_vec(), 0, 4);
        // Que hay un hipervisor y que el temporizador admite plazos.
        assert_eq!(find(&cpuid, 1, 0).ecx, 1 << 31 | 1 << 24);
        assert_eq!(find(&cpuid, 0x8000_001d, 0).eax, THIRD_LEVEL | 3 << 14);
        // Nivel y clase: hilos, 1; núcleos, 2.
        assert_eq!(find(&cpuid, 0xb, 0).ecx, 1 << 8);
        assert_eq!(find(&cpuid, 0xb, 1).ecx, 2 << 8 | 1);
    }

    #[test]
    fn cpuid_tells_the_cores_of_one_processor_apart() {
        const SECOND_LEVEL: u32 = 2 << 5;
        const THIRD_LEVEL: u32 = 3 << 5;
        let host = [
            entry(1, 0),
            entry(4, THIRD_LEVEL),
            entry(0x1f, 1),
            entry(0x8000_0008, 0),
            entry(0x8000_001d, SECOND_LEVEL),
            entry(0x8000_001e, 0xff),
            entry(0x8000_0026, 1),
        ];
        // Con seis, el identificador ocupa tres bits.
        let cpuid = cpuid_for(host.to_vec(), 5, 6);
        assert_eq!(find(&cpuid, 1, 0).ebx, 5 << 24 | 6 << 16);
        assert_ne!(find(&cpuid, 1, 0).edx & (1 << 28), 0);
        assert_eq!(find(&cpuid, 4, 0).eax, THIRD_LEVEL | 7 << 14 | 7 << 26);
        assert_eq!(find(&cpuid, 0x8000_001d, 0).eax, SECOND_LEVEL);
        assert_eq!(find(&cpuid, 0x8000_0008, 0).ecx, 5 | 3 << 12);
        let extended = find(&cpuid, 0x8000_001e, 0);
        assert_eq!((extended.eax, extended.ebx, extended.ecx), (5, 5, 0));
        let (threads, cores) = (find(&cpuid, 0xb, 0), find(&cpuid, 0xb, 1));
        assert_eq!((threads.eax, threads.ebx, threads.edx), (0, 1, 5));
        assert_eq!((cores.eax, cores.ebx, cores.edx), (3, 6, 5));
        assert!(
            !cpuid
                .iter()
                .any(|entry| matches!(entry.function, 0x1f | 0x8000_0026))
        );
    }
}
