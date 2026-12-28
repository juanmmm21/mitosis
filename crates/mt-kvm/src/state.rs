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

/// Lo que KVM sabe de una máquina parada, sin su memoria ni sus vCPU. Solo vale en el mismo equipo.
///
/// Puede venir de otro proceso sin más comprobaciones que las de [`Vm::restore`]: los tamaños los mira
/// él y los valores, KVM.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmState {
    irqchips: [IrqChip; 3],
    pit: PitState,
    clock: ClockData,
}

/// Lo que KVM sabe de una vCPU parada. Va aparte para que quien lo reciba ponga tope a cuántas acepta.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VcpuState {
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
    /// Guarda la máquina, con `vcpus` en el orden de sus identificadores y sin que falte ninguna. La última
    /// ejecución de cada una tiene que haber acabado en [`Exit::Interrupted`](crate::Exit::Interrupted):
    /// cualquier otra deja un acceso a medias.
    pub fn save(&self, vcpus: &[Vcpu]) -> Result<(VmState, Vec<VcpuState>)> {
        for vcpu in vcpus {
            if !self.owns(vcpu) {
                return Err(Error::IncompatibleState("the vCPU is from another machine"));
            }
            if !vcpu.is_settled() {
                return Err(Error::UnfinishedExit);
            }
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
        let vcpus = vcpus.iter().map(Vcpu::save).collect::<Result<_>>()?;
        // SAFETY: escribe un `ClockData`, que solo tiene enteros.
        let clock: ClockData = unsafe { ioctl_get(self.fd(), sys::GET_CLOCK, "KVM_GET_CLOCK") }?;
        let state = VmState {
            irqchips,
            pit,
            // Sin la hora del anfitrión, el reloj sigue donde se paró en vez de saltar.
            clock: ClockData {
                clock: clock.clock,
                ..ClockData::default()
            },
        };
        Ok((state, vcpus))
    }

    /// Pone una máquina recién creada, con su controlador de interrupciones y sin vCPU, en el estado guardado,
    /// y devuelve las suyas. Para el invitado no ha pasado el tiempo.
    pub fn restore(&self, state: &VmState, vcpus: &[VcpuState]) -> Result<Vec<Vcpu>> {
        // Antes que los MSR: uno de ellos hace que KVM escriba en la memoria la hora de arranque,
        // que calcula con este reloj.
        // SAFETY: lee un `ClockData`.
        unsafe { ioctl_set(self.fd(), sys::SET_CLOCK, &state.clock, "KVM_SET_CLOCK") }?;
        let mut restored = Vec::with_capacity(vcpus.len());
        for (id, state) in (0..=u8::MAX).zip(vcpus) {
            // KVM pone el TSC de una vCPU nueva a la par de las que ya hay. Por eso cada una se crea con el de
            // la primera ya puesto, y ella es la única que lo restaura: escritos por separado se quedarían
            // descompasados si entre uno y otro pasa más de un segundo.
            let mut vcpu = self.create_vcpu(id)?;
            vcpu.restore(state, id == 0)?;
            restored.push(vcpu);
        }
        // Con todos los LAPIC ya puestos, porque el IOAPIC les entrega al momento lo que tuviera pendiente.
        for chip in &state.irqchips {
            // SAFETY: lee un `IrqChip`.
            unsafe { ioctl_set(self.fd(), sys::SET_IRQCHIP, chip, "KVM_SET_IRQCHIP") }?;
        }
        // SAFETY: lee un `PitState`.
        unsafe { ioctl_set(self.fd(), sys::SET_PIT2, &state.pit, "KVM_SET_PIT2") }?;
        Ok(restored)
    }
}

impl Vcpu {
    fn save(&self) -> Result<VcpuState> {
        let fd = self.raw();
        // Lo primero: si otra vCPU acababa de encender esta, KVM lo aplica ahora y cambia sus registros.
        // SAFETY: escribe un entero de 32 bits.
        let activity = unsafe { ioctl_get(fd, sys::GET_MP_STATE, "KVM_GET_MP_STATE") }?;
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
                activity,
                events,
            })
        }
    }

    /// El orden importa: el CPUID decide qué registros existen, los especiales dicen dónde está el
    /// LAPIC, el LAPIC tiene que estar en modo de plazo para aceptar el MSR del plazo, y poner los
    /// registros generales borra las excepciones pendientes.
    ///
    /// Sin `sets_time`, se queda con el TSC que KVM le dio al crearla.
    fn restore(&mut self, state: &VcpuState, sets_time: bool) -> Result<()> {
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
        let msrs = state.msrs.iter().copied();
        let msrs: Vec<_> = msrs
            .filter(|entry| sets_time || entry.index != sys::MSR_TSC)
            .collect();
        self.set_msrs(&msrs)?;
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
    use crate::sys::Segment;
    use crate::{Exit, GuestMemory, Kvm};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    const PAUSE: Duration = Duration::from_millis(500);
    const MSR_LSTAR: u32 = 0xc000_0082;

    fn empty_machine(kvm: &Kvm) -> Vm {
        let memory = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let vm = kvm.create_vm(memory).unwrap();
        vm.create_interrupt_controller().unwrap();
        vm
    }

    fn machine(kvm: &Kvm, cpus: u8) -> (Vm, Vec<Vcpu>) {
        let vm = empty_machine(kvm);
        let mut vcpus: Vec<_> = (0..cpus).map(|id| vm.create_vcpu(id).unwrap()).collect();
        let cpuid = kvm.supported_cpuid().unwrap();
        for vcpu in &mut vcpus {
            vcpu.set_cpuid(&cpuid).unwrap();
        }
        (vm, vcpus)
    }

    fn host_ticks() -> u64 {
        // SAFETY: leer el contador no tiene requisitos en x86_64.
        unsafe { std::arch::x86_64::_rdtsc() }
    }

    fn msr(state: &VcpuState, index: u32) -> u64 {
        let found = state.msrs.iter().find(|entry| entry.index == index);
        found.unwrap().data
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn a_restored_machine_saves_the_same_state() {
        let kvm = Kvm::open().unwrap();
        let (vm, mut vcpus) = machine(&kvm, 1);
        let vcpu = &mut vcpus[0];
        let mut regs = vcpu.regs().unwrap();
        // KVM despierta a una vCPU dormida si parece recién reiniciada, y esta no lo está.
        regs.rip = 0x1000;
        regs.r15 = 0x1234_5678_9abc_def0;
        vcpu.set_regs(&regs).unwrap();
        vcpu.set_msr(MSR_LSTAR, 0xffff_8000_0000_1000).unwrap();
        vcpu.set_msr(sys::MSR_TSC, 1 << 50).unwrap();
        // Línea 4 pedida y sin atender, porque el controlador aún no está programado.
        vm.pulse_irq(4).unwrap();
        let (chips, mut saved) = vm.save(&vcpus).unwrap();
        let before = &mut saved[0];
        let paused_at = host_ticks();
        thread::sleep(PAUSE);
        let pause_ticks = host_ticks() - paused_at;
        // Registro xmm3, en la zona heredada del área XSAVE, y su bit de «en uso».
        before.vector[(160 + 3 * 16) / 8] = 0x0102_0304_0506_0708;
        before.vector[512 / 8] |= 0b10;
        before.debug[0] = 0x4000;
        // Valores que una vCPU nueva no trae: LAPIC encendido, dormida y con las NMI enmascaradas.
        before.lapic[0xf0 / 8] = 0x1ff;
        before.activity = 3;
        before.events.nmi[2] = 1;
        // Como si viniera de otro proceso.
        let bytes = postcard::to_stdvec(&(chips, saved)).unwrap();
        let (chips, saved): (VmState, Vec<VcpuState>) = postcard::from_bytes(&bytes).unwrap();

        let other_vm = empty_machine(&kvm);
        let others = other_vm.restore(&chips, &saved).unwrap();
        let (other_chips, after) = other_vm.save(&others).unwrap();
        let ([before], [after]) = (&saved[..], &after[..]) else {
            panic!("{} vCPUs", after.len())
        };

        assert_eq!(after.regs, before.regs);
        assert_eq!(after.special, before.special);
        assert_eq!(after.extended_control, before.extended_control);
        assert_eq!(after.vector, before.vector);
        assert_eq!(after.debug, before.debug);
        assert_eq!(after.lapic, before.lapic);
        assert_eq!(after.activity, before.activity);
        assert_eq!(after.events, before.events);
        assert_eq!(other_chips.irqchips, chips.irqchips);
        assert_eq!(msr(after, MSR_LSTAR), 0xffff_8000_0000_1000);
        let indices = |state: &VcpuState| -> Vec<u32> {
            state.msrs.iter().map(|entry| entry.index).collect()
        };
        assert_eq!(indices(after), indices(before));

        assert_ne!(chips.clock.clock, 0, "the clock starts again from zero");
        assert_ne!(before.events.flags & sys::EVENTS_VALID_NMI_PENDING, 0);
        // La pausa entre guardar y restaurar no cuenta, y ningún reloj va hacia atrás.
        let nanoseconds = other_chips
            .clock
            .clock
            .checked_sub(chips.clock.clock)
            .unwrap();
        assert!(u128::from(nanoseconds) < PAUSE.as_nanos(), "{nanoseconds}");
        let ticks = msr(after, sys::MSR_TSC)
            .checked_sub(msr(before, sys::MSR_TSC))
            .unwrap();
        assert!(ticks < pause_ticks, "{ticks} of {pause_ticks}");
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn every_cpu_comes_back_as_itself_and_with_the_same_time() {
        const CPUS: u8 = 4;
        let kvm = Kvm::open().unwrap();
        let (vm, mut vcpus) = machine(&kvm, CPUS);
        for (id, vcpu) in (0u64..).zip(&mut vcpus) {
            let mut regs = vcpu.regs().unwrap();
            regs.r15 = id;
            vcpu.set_regs(&regs).unwrap();
        }
        let (chips, mut saved) = vm.save(&vcpus).unwrap();
        // Horas de más de un segundo de diferencia: ahí KVM no las iguala por su cuenta.
        for (id, state) in (0..).zip(&mut saved) {
            let mut msrs = state.msrs.iter_mut();
            let time = msrs.find(|entry| entry.index == sys::MSR_TSC).unwrap();
            time.data = (100 + id) << 40;
        }
        let other_vm = empty_machine(&kvm);
        let others = other_vm.restore(&chips, &saved).unwrap();
        let start = host_ticks();
        let (_, after) = other_vm.save(&others).unwrap();
        let elapsed = host_ticks() - start;

        let mut last = 100 << 40;
        for (id, (before, after)) in (0u64..).zip(saved.iter().zip(&after)) {
            assert_eq!((after.regs.r15, after.lapic), (id, before.lapic));
            // La primera es la que arranca la máquina; las demás esperan a que las encienda.
            assert_eq!(after.activity, u32::from(id > 0));
            let time = msr(after, sys::MSR_TSC);
            assert!(time > last, "vCPU {id} is behind");
            if id > 0 {
                assert!(time - last < elapsed, "vCPU {id} is ahead");
            }
            last = time;
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn a_cpu_turned_on_just_before_saving_starts_where_it_was_told() {
        const CODE: u64 = 0x1000;
        const START: u64 = 0x8000;
        const LAPIC: u32 = 0xfee0_0000;
        let kvm = Kvm::open().unwrap();
        let memory = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let mut program = Vec::new();
        for (register, value) in [
            (0xf0, 0x1ffu32), // encender el LAPIC propio
            (0x310, 1 << 24), // destino: la vCPU 1
            (0x300, 0x4500),  // INIT
            (0x300, 0x4608),  // STARTUP en la página 8
        ] {
            program.push(0xbb); // mov ebx, registro
            program.extend((LAPIC + register).to_le_bytes());
            program.extend([0xc7, 0x03]); // mov dword [ebx], valor
            program.extend(value.to_le_bytes());
        }
        program.extend([0xe6, 0x80]); // out 0x80, al
        memory.write(CODE, &program).unwrap();
        let vm = kvm.create_vm(memory).unwrap();
        vm.create_interrupt_controller().unwrap();
        let mut vcpus = [0, 1].map(|id| vm.create_vcpu(id).unwrap());

        // Modo protegido de 32 bits, sin paginación y con toda la memoria a la vista.
        let first = &mut vcpus[0];
        let mut special = first.special_regs().unwrap();
        special.cr0 |= 1;
        let data = Segment {
            limit: u32::MAX,
            selector: 0x10,
            type_: 3,
            present: 1,
            db: 1,
            s: 1,
            g: 1,
            ..Segment::default()
        };
        special.cs = Segment {
            selector: 8,
            type_: 0xb,
            ..data
        };
        (special.ds, special.es, special.ss) = (data, data, data);
        first.set_special_regs(&special).unwrap();
        let mut regs = first.regs().unwrap();
        regs.rip = CODE;
        first.set_regs(&regs).unwrap();
        // La segunda no corre mientras tanto, así que KVM le tiene guardadas las dos órdenes.
        let exit = first.run().unwrap();
        assert!(
            matches!(exit, Exit::PortWrite { port: 0x80, .. }),
            "{exit:?}"
        );
        first.kicker().kick();
        assert!(matches!(first.run().unwrap(), Exit::Interrupted));

        let (chips, saved) = vm.save(&vcpus).unwrap();
        let other_vm = empty_machine(&kvm);
        let others = other_vm.restore(&chips, &saved).unwrap();
        let (_, after) = other_vm.save(&others).unwrap();
        for state in [&saved[1], &after[1]] {
            let start = (state.special.cs.base, state.regs.rip);
            assert_eq!((state.activity, start), (0, (START, 0)));
        }
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn a_machine_is_not_saved_with_the_cpu_of_another() {
        let kvm = Kvm::open().unwrap();
        let (vm, _vcpus) = machine(&kvm, 1);
        let (_other, strangers) = machine(&kvm, 1);
        assert!(matches!(
            vm.save(&strangers),
            Err(Error::IncompatibleState(_))
        ));
    }
}
