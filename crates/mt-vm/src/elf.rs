//! Lector mínimo de ELF64: lo justo para colocar un `vmlinux` en memoria.

use crate::error::{Error, Result};
use mt_kvm::GuestMemory;

const HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
const LITTLE_ENDIAN_64: [u8; 2] = [2, 1];
const EXECUTABLE: u16 = 2;
const MACHINE_X86_64: u16 = 62;
const SEGMENT_LOAD: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoadedKernel {
    pub entry: u64,
    /// Primera dirección física libre tras el kernel, contando su `.bss`.
    pub end: u64,
}

/// Copia los segmentos a su dirección física. Exige memoria recién creada: no pone a cero el `.bss`.
pub(crate) fn load(image: &[u8], memory: &GuestMemory, lowest: u64) -> Result<LoadedKernel> {
    if image.get(..4) != Some(b"\x7fELF".as_slice()) {
        return Err(Error::Kernel(
            "no ELF header (a bzImage will not do, use vmlinux)",
        ));
    }
    if image.get(4..6) != Some(LITTLE_ENDIAN_64.as_slice()) || image.len() < HEADER_SIZE {
        return Err(Error::Kernel("not a little-endian 64-bit ELF"));
    }
    if u16_at(image, 16)? != EXECUTABLE || u16_at(image, 18)? != MACHINE_X86_64 {
        return Err(Error::Kernel("not an x86_64 executable"));
    }
    let entry = u64_at(image, 24)?;
    let table = to_usize(u64_at(image, 32)?)?;
    if usize::from(u16_at(image, 54)?) != PROGRAM_HEADER_SIZE {
        return Err(Error::Kernel("unexpected program header size"));
    }

    let mut end = 0;
    let mut entry_is_loaded = false;
    for index in 0..usize::from(u16_at(image, 56)?) {
        let header = table
            .checked_add(index * PROGRAM_HEADER_SIZE)
            .ok_or(Error::Kernel("program header out of range"))?;
        if u32_at(image, header)? != SEGMENT_LOAD {
            continue;
        }
        let offset = to_usize(u64_at(image, field(header, 8)?)?)?;
        let address = u64_at(image, field(header, 24)?)?;
        let file_size = u64_at(image, field(header, 32)?)?;
        let memory_size = u64_at(image, field(header, 40)?)?;
        let segment_end = address
            .checked_add(memory_size)
            .filter(|end| *end <= memory.size() && file_size <= memory_size)
            .ok_or(Error::Kernel("a segment does not fit in guest memory"))?;
        if address < lowest {
            return Err(Error::Kernel("a segment overlaps the boot area"));
        }
        let data = offset
            .checked_add(to_usize(file_size)?)
            .and_then(|data_end| image.get(offset..data_end))
            .ok_or(Error::Kernel("truncated segment"))?;
        memory.write(address, data)?;
        entry_is_loaded |= (address..segment_end).contains(&entry);
        end = end.max(segment_end);
    }
    if !entry_is_loaded {
        return Err(Error::Kernel("entry point is outside every segment"));
    }
    Ok(LoadedKernel { entry, end })
}

fn field(header: usize, offset: usize) -> Result<usize> {
    header
        .checked_add(offset)
        .ok_or(Error::Kernel("program header out of range"))
}

fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::Kernel("value out of range"))
}

fn bytes<const N: usize>(image: &[u8], offset: usize) -> Result<[u8; N]> {
    image
        .get(offset..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or(Error::Kernel("truncated header"))
}

fn u16_at(image: &[u8], offset: usize) -> Result<u16> {
    bytes(image, offset).map(u16::from_le_bytes)
}

fn u32_at(image: &[u8], offset: usize) -> Result<u32> {
    bytes(image, offset).map(u32::from_le_bytes)
}

fn u64_at(image: &[u8], offset: usize) -> Result<u64> {
    bytes(image, offset).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn image(address: u64, entry: u64, file_size: u64, memory_size: u64) -> Vec<u8> {
        let mut image = vec![0; HEADER_SIZE + PROGRAM_HEADER_SIZE];
        image[..6].copy_from_slice(b"\x7fELF\x02\x01");
        image[16..18].copy_from_slice(&EXECUTABLE.to_le_bytes());
        image[18..20].copy_from_slice(&MACHINE_X86_64.to_le_bytes());
        image[24..32].copy_from_slice(&entry.to_le_bytes());
        image[32..40].copy_from_slice(&(HEADER_SIZE as u64).to_le_bytes());
        image[54..56].copy_from_slice(&(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
        image[56..58].copy_from_slice(&1u16.to_le_bytes());
        let header = HEADER_SIZE;
        image[header..header + 4].copy_from_slice(&SEGMENT_LOAD.to_le_bytes());
        image[header + 8..header + 16].copy_from_slice(&120u64.to_le_bytes());
        image[header + 24..header + 32].copy_from_slice(&address.to_le_bytes());
        image[header + 32..header + 40].copy_from_slice(&file_size.to_le_bytes());
        image[header + 40..header + 48].copy_from_slice(&memory_size.to_le_bytes());
        image.extend_from_slice(b"code");
        image
    }

    #[test]
    fn places_segments_at_their_physical_address() {
        let memory = GuestMemory::new(0x10000).unwrap();
        let loaded = load(&image(0x2000, 0x2001, 4, 0x100), &memory, 0x1000).unwrap();
        assert_eq!(
            loaded,
            LoadedKernel {
                entry: 0x2001,
                end: 0x2100
            }
        );
        let mut code = [0; 4];
        memory.read(0x2000, &mut code).unwrap();
        assert_eq!(&code, b"code");
    }

    #[test]
    fn rejects_what_is_for_another_machine() {
        let memory = GuestMemory::new(0x10000).unwrap();
        // De 32 bits, al revés, sin ser un programa, de otro procesador y con otras cabeceras.
        for (position, value) in [(4, 1), (5, 2), (16, 1), (18, 3), (54, 32)] {
            let mut bad = image(0x2000, 0x2000, 4, 0x100);
            bad[position] = value;
            assert!(load(&bad, &memory, 0x1000).is_err(), "{position}");
        }
    }

    #[test]
    fn rejects_segments_that_do_not_fit() {
        let memory = GuestMemory::new(0x10000).unwrap();
        for bad in [
            image(0x2000, 0x2000, 5, 0x100),
            image(0x2000, 0x2000, 4, 2),
            image(0xf000, 0xf000, 4, 0x1001),
            image(u64::MAX, u64::MAX, 4, 4),
            image(0x0, 0x0, 4, 4),
            image(0x2000, 0x9000, 4, 4),
        ] {
            assert!(load(&bad, &memory, 0x1000).is_err());
        }
    }

    proptest! {
        #[test]
        fn corrupt_images_never_panic(position in 0usize..124, value in any::<u8>(), cut in 0usize..=124) {
            let memory = GuestMemory::new(0x10000).unwrap();
            let mut bytes = image(0x2000, 0x2000, 4, 0x100);
            bytes[position] = value;
            let _ = load(&bytes[..cut], &memory, 0x1000);
        }
    }
}
