//! Guardar una máquina parada y ponerla en marcha en otra de KVM sobre la misma memoria.
//!
//! Se guarda desde el origen de cada interrupción hacia su destino: PIT, controladores, MSR y LAPIC.
//! Un temporizador que salte a mitad aparece entonces dos veces como mucho; al revés se perdería, y
//! un invitado dormido que lo esperase no despertaría nunca.

use crate::error::{Error, Result};
use crate::sys::{
    self, ClockData, CpuidEntry, DebugRegs, ExtendedControlRegs, IrqChip, LapicState, MsrEntry,
    PitState, Regs, SpecialRegs, VcpuEvents,
};
use crate::vcpu::Vcpu;
use crate::vm::Vm;
use crate::{ioctl, ioctl_get, ioctl_set};
use serde::{Deserialize, Serialize};
use serde_big_array::BigArray;

/// Lo que KVM sabe de una máquina parada, sin su memoria. Solo vale en el mismo equipo.
///
/// Puede venir de otro proceso sin más comprobaciones que las de [`Vm::restore`]: los tamaños los mira
/// él y los valores, KVM.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmState {
    vcpu: VcpuState,
    irqchips: [IrqChip; 3],
    pit: PitState,
    clock: ClockData,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VcpuState {
    cpuid: Vec<CpuidEntry>,
    regs: Regs,
    special: SpecialRegs,
    #[serde(with = "BigArray")]
    extended_control: ExtendedControlRegs,
    vector: Vec<u64>,
    debug: DebugRegs,
    msrs: Vec<MsrEntry>,
    #[serde(with = "BigArray")]
    lapic: LapicState,
    activity: u32,
    events: VcpuEvents,
}

impl Vm {
    /// Guarda la máquina. La última ejecución de `vcpu` tiene que haber acabado en
    /// [`Exit::Interrupted`](crate::Exit::Interrupted): cualquier otra deja un acceso a medias.
    pub fn save(&self, vcpu: &Vcpu) -> Result<VmState> {
        self.check_owner(vcpu)?;
        if !vcpu.is_settled() {
            return Err(Error::UnfinishedExit);
        }
        // SAFETY: escribe un `PitState`, que solo tiene enteros.
        let pit = unsafe { ioctl_get(self.fd(), sys::GET_PIT2, "KVM_GET_PIT2") }?;
        let mut irqchips = sys::IRQCHIP_IDS.map(|id| IrqChip {
            id,
            padding: 0,
            state: [0; 64],
        });
        for chip in &mut irqchips {
            // SAFETY: puntero a un `IrqChip` vivo, que KVM lee y rellena.
            unsafe {
                ioctl(
                    self.fd(),
                    sys::GET_IRQCHIP,
                    (&raw mut *chip) as u64,
                    "KVM_GET_IRQCHIP",
                )
            }?;
        }
        let vcpu = vcpu.save()?;
        // SAFETY: escribe un `ClockData`, que solo tiene enteros.
        let clock: ClockData = unsafe { ioctl_get(self.fd(), sys::GET_CLOCK, "KVM_GET_CLOCK") }?;
        Ok(VmState {
            vcpu,
            irqchips,
            pit,
            // Sin la hora del anfitrión, el reloj sigue donde se paró en vez de saltar.
            clock: ClockData {
                clock: clock.clock,
                ..ClockData::default()
            },
        })
    }

    /// Pone una máquina recién creada, con su controlador de interrupciones, en el estado guardado.
    /// Para el invitado no ha pasado el tiempo.
    pub fn restore(&self, vcpu: &mut Vcpu, state: &VmState) -> Result<()> {
        self.check_owner(vcpu)?;
        // Antes que los MSR: uno de ellos hace que KVM escriba en la memoria la hora de arranque,
        // que calcula con este reloj.
        // SAFETY: lee un `ClockData`.
        unsafe { ioctl_set(self.fd(), sys::SET_CLOCK, &state.clock, "KVM_SET_CLOCK") }?;
        vcpu.restore(&state.vcpu)?;
        // Con el LAPIC ya puesto, porque el IOAPIC le entrega al momento lo que tuviera pendiente.
        for chip in &state.irqchips {
            // SAFETY: lee un `IrqChip`.
            unsafe { ioctl_set(self.fd(), sys::SET_IRQCHIP, chip, "KVM_SET_IRQCHIP") }?;
        }
        // SAFETY: lee un `PitState`.
        unsafe { ioctl_set(self.fd(), sys::SET_PIT2, &state.pit, "KVM_SET_PIT2") }?;
        Ok(())
    }

    fn check_owner(&self, vcpu: &Vcpu) -> Result<()> {
        if self.owns(vcpu) {
            Ok(())
        } else {
            Err(Error::IncompatibleState("the vCPU is from another machine"))
        }
    }
}

impl Vcpu {
    fn save(&self) -> Result<VcpuState> {
        let fd = self.raw();
        let msrs = self.msrs(&self.vm().msr_indices)?;
        let mut vector = vec![0u64; self.vm().xsave_size.div_ceil(8)];
        // SAFETY: el búfer tiene los bytes que KVM dijo que escribe para esta máquina.
        unsafe {
            ioctl(
                fd,
                sys::GET_XSAVE2,
                vector.as_mut_ptr() as u64,
                "KVM_GET_XSAVE2",
            )
        }?;
        // SAFETY: cada petición escribe el tipo del campo, y todos son solo enteros.
        unsafe {
            let mut events: VcpuEvents =
                ioctl_get(fd, sys::GET_VCPU_EVENTS, "KVM_GET_VCPU_EVENTS")?;
            // KVM cuenta las NMI pendientes pero no marca el campo, y sin la marca lo ignora luego.
            events.flags |= sys::EVENTS_VALID_NMI_PENDING;
            Ok(VcpuState {
                cpuid: self.cpuid().to_vec(),
                regs: self.regs()?,
                special: self.special_regs()?,
                extended_control: ioctl_get(fd, sys::GET_XCRS, "KVM_GET_XCRS")?,
                vector,
                debug: ioctl_get(fd, sys::GET_DEBUGREGS, "KVM_GET_DEBUGREGS")?,
                msrs,
                lapic: ioctl_get(fd, sys::GET_LAPIC, "KVM_GET_LAPIC")?,
                activity: ioctl_get(fd, sys::GET_MP_STATE, "KVM_GET_MP_STATE")?,
                events,
            })
        }
    }

    /// El orden importa: el CPUID decide qué registros existen, los especiales dicen dónde está el
    /// LAPIC, el LAPIC tiene que estar en modo de plazo para aceptar el MSR del plazo, y poner los
    /// registros generales borra las excepciones pendientes.
    fn restore(&mut self, state: &VcpuState) -> Result<()> {
        if state.vector.len() != self.vm().xsave_size.div_ceil(8) {
            return Err(Error::IncompatibleState("vector state of another size"));
        }
        self.set_cpuid(&state.cpuid)?;
        let fd = self.raw();
        // SAFETY: lee un entero de 32 bits.
        unsafe { ioctl_set(fd, sys::SET_MP_STATE, &state.activity, "KVM_SET_MP_STATE") }?;
        self.set_regs(&state.regs)?;
        self.set_special_regs(&state.special)?;
        // SAFETY: cada petición lee el tipo que recibe, y el búfer vectorial tiene los bytes que KVM
        // dijo que lee para esta máquina.
        unsafe {
            ioctl_set(fd, sys::SET_XCRS, &state.extended_control, "KVM_SET_XCRS")?;
            let vector = state.vector.as_ptr() as u64;
            ioctl(fd, sys::SET_XSAVE, vector, "KVM_SET_XSAVE")?;
            ioctl_set(fd, sys::SET_DEBUGREGS, &state.debug, "KVM_SET_DEBUGREGS")?;
            ioctl_set(fd, sys::SET_LAPIC, &state.lapic, "KVM_SET_LAPIC")?;
        }
        self.set_msrs(&state.msrs)?;
        // SAFETY: lee un `VcpuEvents`.
        unsafe {
            ioctl_set(
                fd,
                sys::SET_VCPU_EVENTS,
                &state.events,
                "KVM_SET_VCPU_EVENTS",
            )
        }?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuestMemory, Kvm};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    const PAUSE: Duration = Duration::from_millis(500);
    const MSR_TSC: u32 = 0x10;
    const MSR_LSTAR: u32 = 0xc000_0082;

    fn machine(kvm: &Kvm) -> (Vm, Vcpu) {
        let memory = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let vm = kvm.create_vm(memory).unwrap();
        vm.create_interrupt_controller().unwrap();
        let vcpu = vm.create_vcpu(0).unwrap();
        (vm, vcpu)
    }

    fn host_ticks() -> u64 {
        // SAFETY: leer el contador no tiene requisitos en x86_64.
        unsafe { std::arch::x86_64::_rdtsc() }
    }

    fn msr(state: &VmState, index: u32) -> u64 {
        let found = state.vcpu.msrs.iter().find(|entry| entry.index == index);
        found.unwrap().data
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn a_restored_machine_saves_the_same_state() {
        let kvm = Kvm::open().unwrap();
        let (vm, mut vcpu) = machine(&kvm);
        vcpu.set_cpuid(&kvm.supported_cpuid().unwrap()).unwrap();
        let mut regs = vcpu.regs().unwrap();
        // KVM despierta a una vCPU dormida si parece recién reiniciada, y esta no lo está.
        regs.rip = 0x1000;
        regs.r15 = 0x1234_5678_9abc_def0;
        vcpu.set_regs(&regs).unwrap();
        vcpu.set_msr(MSR_LSTAR, 0xffff_8000_0000_1000).unwrap();
        vcpu.set_msr(MSR_TSC, 1 << 50).unwrap();
        // Línea 4 pedida y sin atender, porque el controlador aún no está programado.
        vm.pulse_irq(4).unwrap();
        let mut before = vm.save(&vcpu).unwrap();
        let paused_at = host_ticks();
        thread::sleep(PAUSE);
        let pause_ticks = host_ticks() - paused_at;
        // Registro xmm3, en la zona heredada del área XSAVE, y su bit de «en uso».
        before.vcpu.vector[(160 + 3 * 16) / 8] = 0x0102_0304_0506_0708;
        before.vcpu.vector[512 / 8] |= 0b10;
        before.vcpu.debug[0] = 0x4000;
        // Valores que una vCPU nueva no trae: LAPIC encendido, dormida y con las NMI enmascaradas.
        before.vcpu.lapic[0xf0 / 8] = 0x1ff;
        before.vcpu.activity = 3;
        before.vcpu.events.nmi[2] = 1;
        // Como si viniera de otro proceso.
        let bytes = postcard::to_stdvec(&before).unwrap();
        let before: VmState = postcard::from_bytes(&bytes).unwrap();

        let (other_vm, mut other) = machine(&kvm);
        other_vm.restore(&mut other, &before).unwrap();
        let after = other_vm.save(&other).unwrap();

        assert_eq!(after.vcpu.regs, before.vcpu.regs);
        assert_eq!(after.vcpu.special, before.vcpu.special);
        assert_eq!(after.vcpu.extended_control, before.vcpu.extended_control);
        assert_eq!(after.vcpu.vector, before.vcpu.vector);
        assert_eq!(after.vcpu.debug, before.vcpu.debug);
        assert_eq!(after.vcpu.lapic, before.vcpu.lapic);
        assert_eq!(after.vcpu.activity, before.vcpu.activity);
        assert_eq!(after.vcpu.events, before.vcpu.events);
        assert_eq!(after.irqchips, before.irqchips);
        assert_eq!(msr(&after, MSR_LSTAR), 0xffff_8000_0000_1000);
        let indices = |state: &VmState| -> Vec<u32> {
            state.vcpu.msrs.iter().map(|entry| entry.index).collect()
        };
        assert_eq!(indices(&after), indices(&before));

        // La pausa entre guardar y restaurar no cuenta, y ningún reloj va hacia atrás.
        let nanoseconds = after.clock.clock.checked_sub(before.clock.clock).unwrap();
        assert!(u128::from(nanoseconds) < PAUSE.as_nanos(), "{nanoseconds}");
        let ticks = msr(&after, MSR_TSC)
            .checked_sub(msr(&before, MSR_TSC))
            .unwrap();
        assert!(ticks < pause_ticks, "{ticks} of {pause_ticks}");
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn state_only_goes_to_the_machine_that_owns_the_vcpu() {
        let kvm = Kvm::open().unwrap();
        let (vm, vcpu) = machine(&kvm);
        let (_, mut stranger) = machine(&kvm);
        let state = vm.save(&vcpu).unwrap();
        assert!(matches!(
            vm.restore(&mut stranger, &state),
            Err(Error::IncompatibleState(_))
        ));
    }
}
