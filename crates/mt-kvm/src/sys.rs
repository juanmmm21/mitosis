//! Estructuras y números de `ioctl` de KVM para x86_64, declarados a mano (ADR 0001).
//! Los tests comparan tamaños y desplazamientos con los de `<linux/kvm.h>`.

use std::mem::size_of;

pub const API_VERSION: i32 = 12;
pub const MAX_CPUID_ENTRIES: usize = 256;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Regs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescriptorTable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpecialRegs {
    pub cs: Segment,
    pub ds: Segment,
    pub es: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ss: Segment,
    pub tr: Segment,
    pub ldt: Segment,
    pub gdt: DescriptorTable,
    pub idt: DescriptorTable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuidEntry {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub padding: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MsrEntry {
    pub index: u32,
    pub reserved: u32,
    pub data: u64,
}

#[repr(C)]
pub(crate) struct CpuidHeader {
    pub count: u32,
    pub padding: u32,
}

#[repr(C)]
pub(crate) struct CpuidTable {
    pub header: CpuidHeader,
    pub entries: [CpuidEntry; MAX_CPUID_ENTRIES],
}

#[repr(C)]
pub(crate) struct MsrsHeader {
    pub count: u32,
    pub padding: u32,
}

#[repr(C)]
pub(crate) struct OneMsr {
    pub header: MsrsHeader,
    pub entry: MsrEntry,
}

#[repr(C)]
pub(crate) struct MemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct PitConfig {
    pub flags: u32,
    pub padding: [u32; 15],
}

#[repr(C)]
pub(crate) struct IrqLevel {
    pub irq: u32,
    pub level: u32,
}

/// Cabecera de `kvm_run`; detrás va la unión con los datos de cada salida.
#[repr(C)]
pub(crate) struct RunHeader {
    pub request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub padding: [u8; 6],
    pub exit_reason: u32,
    pub ready_for_interrupt_injection: u8,
    pub if_flag: u8,
    pub flags: u16,
    pub cr8: u64,
    pub apic_base: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RunIo {
    pub direction: u8,
    pub size: u8,
    pub port: u16,
    pub count: u32,
    pub data_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RunMmio {
    pub address: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
}

pub(crate) const RUN_PAYLOAD_OFFSET: usize = size_of::<RunHeader>();
pub(crate) const RUN_MIN_SIZE: usize = 2352;

pub(crate) const EXIT_IO: u32 = 2;
pub(crate) const EXIT_HLT: u32 = 5;
pub(crate) const EXIT_MMIO: u32 = 6;
pub(crate) const EXIT_SHUTDOWN: u32 = 8;
pub(crate) const EXIT_FAIL_ENTRY: u32 = 9;
pub(crate) const EXIT_INTR: u32 = 10;
pub(crate) const EXIT_INTERNAL_ERROR: u32 = 17;
pub(crate) const EXIT_IO_OUT: u8 = 1;

pub(crate) const CAP_IRQCHIP: u64 = 0;
pub(crate) const CAP_USER_MEMORY: u64 = 3;
pub(crate) const CAP_EXT_CPUID: u64 = 7;
pub(crate) const CAP_PIT2: u64 = 33;
pub(crate) const CAP_IMMEDIATE_EXIT: u64 = 136;

const WRITE: u64 = 1;
const READ: u64 = 2;

const fn request(direction: u64, number: u64, size: usize) -> u64 {
    (direction << 30) | ((size as u64) << 16) | (0xae << 8) | number
}

pub(crate) const GET_API_VERSION: u64 = request(0, 0x00, 0);
pub(crate) const CREATE_VM: u64 = request(0, 0x01, 0);
pub(crate) const CHECK_EXTENSION: u64 = request(0, 0x03, 0);
pub(crate) const GET_VCPU_MMAP_SIZE: u64 = request(0, 0x04, 0);
pub(crate) const GET_SUPPORTED_CPUID: u64 = request(READ | WRITE, 0x05, size_of::<CpuidHeader>());
pub(crate) const CREATE_VCPU: u64 = request(0, 0x41, 0);
pub(crate) const SET_USER_MEMORY_REGION: u64 = request(WRITE, 0x46, size_of::<MemoryRegion>());
pub(crate) const SET_TSS_ADDR: u64 = request(0, 0x47, 0);
pub(crate) const CREATE_IRQCHIP: u64 = request(0, 0x60, 0);
pub(crate) const IRQ_LINE: u64 = request(WRITE, 0x61, size_of::<IrqLevel>());
pub(crate) const CREATE_PIT2: u64 = request(WRITE, 0x77, size_of::<PitConfig>());
pub(crate) const RUN: u64 = request(0, 0x80, 0);
pub(crate) const GET_REGS: u64 = request(READ, 0x81, size_of::<Regs>());
pub(crate) const SET_REGS: u64 = request(WRITE, 0x82, size_of::<Regs>());
pub(crate) const GET_SREGS: u64 = request(READ, 0x83, size_of::<SpecialRegs>());
pub(crate) const SET_SREGS: u64 = request(WRITE, 0x84, size_of::<SpecialRegs>());
pub(crate) const SET_MSRS: u64 = request(WRITE, 0x89, size_of::<MsrsHeader>());
pub(crate) const SET_CPUID2: u64 = request(WRITE, 0x90, size_of::<CpuidHeader>());

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    // Valores sacados de un programa en C contra <linux/kvm.h>.
    #[test]
    fn sizes_match_the_kernel_headers() {
        assert_eq!(size_of::<Regs>(), 144);
        assert_eq!(size_of::<Segment>(), 24);
        assert_eq!(size_of::<DescriptorTable>(), 16);
        assert_eq!(size_of::<SpecialRegs>(), 312);
        assert_eq!(size_of::<CpuidEntry>(), 40);
        assert_eq!(size_of::<CpuidHeader>(), 8);
        assert_eq!(size_of::<MsrEntry>(), 16);
        assert_eq!(size_of::<MsrsHeader>(), 8);
        assert_eq!(size_of::<MemoryRegion>(), 32);
        assert_eq!(size_of::<PitConfig>(), 64);
        assert_eq!(size_of::<IrqLevel>(), 8);
    }

    #[test]
    fn offsets_match_the_kernel_headers() {
        assert_eq!(offset_of!(SpecialRegs, gdt), 192);
        assert_eq!(offset_of!(SpecialRegs, cr0), 224);
        assert_eq!(offset_of!(SpecialRegs, efer), 264);
        assert_eq!(offset_of!(SpecialRegs, interrupt_bitmap), 280);
        assert_eq!(offset_of!(CpuidTable, entries), 8);
        assert_eq!(offset_of!(RunHeader, immediate_exit), 1);
        assert_eq!(offset_of!(RunHeader, exit_reason), 8);
        assert_eq!(offset_of!(RunHeader, cr8), 16);
        assert_eq!(RUN_PAYLOAD_OFFSET, 32);
        assert_eq!(RUN_PAYLOAD_OFFSET + offset_of!(RunIo, data_offset), 40);
        assert_eq!(RUN_PAYLOAD_OFFSET + offset_of!(RunMmio, len), 48);
        assert_eq!(RUN_PAYLOAD_OFFSET + offset_of!(RunMmio, is_write), 52);
    }

    #[test]
    fn request_numbers_match_the_kernel_headers() {
        assert_eq!(GET_API_VERSION, 0xae00);
        assert_eq!(CREATE_VM, 0xae01);
        assert_eq!(CHECK_EXTENSION, 0xae03);
        assert_eq!(GET_VCPU_MMAP_SIZE, 0xae04);
        assert_eq!(GET_SUPPORTED_CPUID, 0xc008_ae05);
        assert_eq!(CREATE_VCPU, 0xae41);
        assert_eq!(SET_USER_MEMORY_REGION, 0x4020_ae46);
        assert_eq!(SET_TSS_ADDR, 0xae47);
        assert_eq!(CREATE_IRQCHIP, 0xae60);
        assert_eq!(IRQ_LINE, 0x4008_ae61);
        assert_eq!(CREATE_PIT2, 0x4040_ae77);
        assert_eq!(RUN, 0xae80);
        assert_eq!(GET_REGS, 0x8090_ae81);
        assert_eq!(SET_REGS, 0x4090_ae82);
        assert_eq!(GET_SREGS, 0x8138_ae83);
        assert_eq!(SET_SREGS, 0x4138_ae84);
        assert_eq!(SET_MSRS, 0x4008_ae89);
        assert_eq!(SET_CPUID2, 0x4008_ae90);
    }
}
