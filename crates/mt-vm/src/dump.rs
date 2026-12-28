use mt_kvm::sys::{Regs, SpecialRegs};
use std::fmt;

/// Estado de la CPU cuando algo va mal: una vCPU mal puesta no da ninguna otra pista.
#[derive(Clone, Copy, Debug)]
pub struct RegisterDump {
    pub regs: Regs,
    pub special: SpecialRegs,
}

impl RegisterDump {
    /// En AMD, KVM reinicia la vCPU tras un triple fallo (el procesador deja su estado sin definir):
    /// lo que se lee después es el arranque en frío, no el punto del fallo.
    pub(crate) fn is_power_on_state(&self) -> bool {
        self.regs.rip == 0xfff0 && self.special.cs.base == 0xffff_0000
    }
}

impl fmt::Display for RegisterDump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.regs;
        let s = &self.special;
        writeln!(
            f,
            "rip {:016x}  rsp {:016x}  rflags {:08x}",
            r.rip, r.rsp, r.rflags
        )?;
        writeln!(
            f,
            "rax {:016x}  rbx {:016x}  rcx {:016x}  rdx {:016x}",
            r.rax, r.rbx, r.rcx, r.rdx
        )?;
        writeln!(
            f,
            "rsi {:016x}  rdi {:016x}  rbp {:016x}  r8  {:016x}",
            r.rsi, r.rdi, r.rbp, r.r8
        )?;
        writeln!(
            f,
            "r9  {:016x}  r10 {:016x}  r11 {:016x}  r12 {:016x}",
            r.r9, r.r10, r.r11, r.r12
        )?;
        writeln!(
            f,
            "r13 {:016x}  r14 {:016x}  r15 {:016x}",
            r.r13, r.r14, r.r15
        )?;
        writeln!(
            f,
            "cr0 {:08x}  cr2 {:016x}  cr3 {:08x}  cr4 {:08x}  efer {:x}",
            s.cr0, s.cr2, s.cr3, s.cr4, s.efer
        )?;
        write!(
            f,
            "cs {:04x} (long={})  ss {:04x}  gdt {:x}/{:x}  idt {:x}/{:x}",
            s.cs.selector, s.cs.l, s.ss.selector, s.gdt.base, s.gdt.limit, s.idt.base, s.idt.limit
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cold_start_is_told_from_a_crash() {
        let dump = |rip, base| {
            let mut dump = RegisterDump {
                regs: Regs::default(),
                special: SpecialRegs::default(),
            };
            (dump.regs.rip, dump.special.cs.base) = (rip, base);
            dump
        };
        assert!(dump(0xfff0, 0xffff_0000).is_power_on_state());
        assert!(!dump(0xfff0, 0).is_power_on_state());
        assert!(!dump(0x1000, 0xffff_0000).is_power_on_state());
        let text = dump(0xabcd, 0).to_string();
        assert!(text.starts_with("rip 000000000000abcd"), "{text}");
    }
}
