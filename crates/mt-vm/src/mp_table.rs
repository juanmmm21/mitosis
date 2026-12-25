//! Tabla MP de Intel (especificación 1.4): le dice a Linux qué controladores de interrupciones hay.
//!
//! Sin ella ni ACPI, Linux recibe todo por el PIC, y KVM a veces deja de entregar lo que llega por
//! ahí cuando al anfitrión le falta CPU: la interrupción queda pendiente y el invitado, en vez de
//! dormir, gira para siempre.

use mt_kvm::sys::{IOAPIC_ADDRESS, LAPIC_ADDRESS};

/// Último KiB de la RAM baja: uno de los sitios donde Linux la busca.
pub(crate) const ADDRESS: u64 = 0x9_fc00;

const POINTER_SIZE: usize = 16;
const HEADER_SIZE: usize = 44;
const SPECIFICATION: u8 = 4;

const PROCESSOR: u8 = 0;
const BUS: u8 = 1;
const IO_APIC: u8 = 2;
const IO_INTERRUPT: u8 = 3;
const LOCAL_INTERRUPT: u8 = 4;

const LAPIC_VERSION: u8 = 0x14;
const IO_APIC_VERSION: u8 = 0x11;
const BOOT_PROCESSOR: u8 = 0b10;
const ENABLED: u8 = 1;
const ISA_BUS: u8 = 0;
const VECTORED: u8 = 0;
const NMI: u8 = 1;
const EXTERNAL: u8 = 3;
const EVERY_LAPIC: u8 = 0xff;
/// Une los dos PIC, así que no es de ningún dispositivo.
const CASCADE_LINE: u8 = 2;

/// Puntero y tabla para `cpus` procesadores, numerados desde cero. Van en [`ADDRESS`]. KVM lleva cada línea a
/// la patilla del IOAPIC con su mismo número.
pub(crate) fn build(cpus: u8) -> Vec<u8> {
    // Detrás de los procesadores, para no repetir ninguno de sus números.
    let io_apic_id = cpus;
    let mut entries = Vec::new();
    let mut count = 0u16;
    let mut add = |entry: &[u8]| {
        entries.extend_from_slice(entry);
        count += 1;
    };
    for id in 0..cpus {
        let flags = if id == 0 {
            ENABLED | BOOT_PROCESSOR
        } else {
            ENABLED
        };
        let mut processor = [0; 20];
        processor[..4].copy_from_slice(&[PROCESSOR, id, LAPIC_VERSION, flags]);
        add(&processor);
    }
    add(&[BUS, ISA_BUS, b'I', b'S', b'A', b' ', b' ', b' ']);
    let mut io_apic = [IO_APIC, io_apic_id, IO_APIC_VERSION, ENABLED, 0, 0, 0, 0];
    io_apic[4..].copy_from_slice(&IOAPIC_ADDRESS.to_le_bytes());
    add(&io_apic);
    // Sin indicadores: en un bus ISA significa por flanco y activa en alto, como `Vm::pulse_irq`.
    for line in (0..16).filter(|line| *line != CASCADE_LINE) {
        add(&[
            IO_INTERRUPT,
            VECTORED,
            0,
            0,
            ISA_BUS,
            line,
            io_apic_id,
            line,
        ]);
    }
    for (input, kind) in [(0, EXTERNAL), (1, NMI)] {
        add(&[LOCAL_INTERRUPT, kind, 0, 0, ISA_BUS, 0, EVERY_LAPIC, input]);
    }

    let mut table = vec![0; HEADER_SIZE];
    table[..4].copy_from_slice(b"PCMP");
    table[4..6].copy_from_slice(&((HEADER_SIZE + entries.len()) as u16).to_le_bytes());
    table[6] = SPECIFICATION;
    table[8..16].copy_from_slice(b"MITOSIS ");
    table[16..28].copy_from_slice(b"MITOSIS     ");
    table[34..36].copy_from_slice(&count.to_le_bytes());
    table[36..40].copy_from_slice(&LAPIC_ADDRESS.to_le_bytes());
    table.extend(entries);
    table[7] = checksum(&table);

    let mut bytes = vec![0; POINTER_SIZE];
    bytes[..4].copy_from_slice(b"_MP_");
    bytes[4..8].copy_from_slice(&(ADDRESS as u32 + POINTER_SIZE as u32).to_le_bytes());
    bytes[8] = (POINTER_SIZE / 16) as u8;
    bytes[9] = SPECIFICATION;
    bytes[10] = checksum(&bytes);
    bytes.extend(table);
    bytes
}

/// El byte que hace que todos sumen cero.
fn checksum(bytes: &[u8]) -> u8 {
    bytes
        .iter()
        .fold(0, |sum: u8, byte| sum.wrapping_sub(*byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::MAX_CPUS;

    #[test]
    fn both_parts_add_up_and_the_length_matches_the_entries() {
        for cpus in [1, 2, MAX_CPUS] {
            let bytes = build(cpus);
            let (pointer, table) = bytes.split_at(POINTER_SIZE);
            assert_eq!((checksum(pointer), checksum(table)), (0, 0));
            assert_eq!(
                usize::from(u16::from_le_bytes([table[4], table[5]])),
                table.len()
            );
            assert!(bytes.len() <= 1024);

            let mut rest = &table[HEADER_SIZE..];
            let mut count = 0;
            let mut processors = Vec::new();
            while let Some(kind) = rest.first() {
                if *kind == PROCESSOR {
                    processors.push((rest[1], rest[3]));
                }
                rest = &rest[if *kind == PROCESSOR { 20 } else { 8 }..];
                count += 1;
            }
            assert_eq!(count, u16::from_le_bytes([table[34], table[35]]));
            let expected = (0..cpus).map(|id| (id, if id == 0 { 0b11 } else { 1 }));
            assert!(processors.into_iter().eq(expected));
        }
    }
}
