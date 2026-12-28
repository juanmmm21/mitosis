use crate::error::{Error, Result};
use crate::process;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

pub const PAGE_SIZE: u64 = 4096;

// Bits de cada entrada de `/proc/self/pagemap`.
const PAGE_PRESENT: u64 = 1 << 63;
const PAGE_SWAPPED: u64 = 1 << 62;
const PAGE_OF_FILE: u64 = 1 << 61;
const PAGE_ENTRY_SIZE: usize = size_of::<u64>();

/// Ni escribir, ni cambiar de tamaño, ni poner más sellos.
const SEALS: libc::c_int =
    libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;

/// RAM del invitado, en un `memfd` que admite sellos para poder congelarla después (ADR 0002).
///
/// La de una máquina que arranca de cero es suya entera; la de un clon es la de su plantilla más las
/// páginas que haya cambiado. Las dos acaban en una [`SealedMemory`] con [`GuestMemory::seal`].
///
/// Nunca entrega referencias a su contenido: el invitado puede cambiarlo mientras se lee, así que
/// solo se copia hacia dentro o hacia fuera.
#[derive(Debug)]
pub struct GuestMemory {
    base: NonNull<u8>,
    len: usize,
    fd: Arc<OwnedFd>,
    /// En la de un clon, cómo saber qué ha cambiado: lo que escribe no llega a `fd`, que es de su
    /// plantilla.
    changes: Option<PageMap>,
}

/// Qué hay detrás de cada página de este proceso, según el kernel. Se abre aparte porque el proceso de
/// una máquina ya no puede abrir nada cuando le toca congelarse.
#[derive(Clone, Debug)]
pub struct PageMap(Arc<File>);

/// RAM de una plantilla. El kernel impide que nadie la cambie, tampoco este proceso.
#[derive(Clone, Debug)]
pub struct SealedMemory {
    fd: Arc<OwnedFd>,
    len: usize,
}

// SAFETY: el mapa vive tanto como el valor y solo se accede copiando bytes por puntero.
unsafe impl Send for GuestMemory {}
// SAFETY: igual que arriba; las escrituras concurrentes ya son posibles desde el propio invitado.
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    pub fn new(size: u64) -> Result<Self> {
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(Error::MemorySize(size));
        }
        let len = usize::try_from(size).map_err(|_| Error::MemorySize(size))?;
        let file_len = libc::off_t::try_from(size).map_err(|_| Error::MemorySize(size))?;

        // SAFETY: el nombre es una cadena C constante.
        let raw = unsafe {
            libc::memfd_create(
                c"mitosis-ram".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(Error::last_os("memfd_create"));
        }
        // SAFETY: el descriptor es nuevo y nadie más lo posee.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: descriptor válido.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), file_len) } < 0 {
            return Err(Error::last_os("ftruncate"));
        }
        let base = map(&fd, len, libc::MAP_SHARED)?;
        Ok(Self {
            base,
            len,
            fd: Arc::new(fd),
            changes: None,
        })
    }

    /// Congela el contenido. Solo copia si es la memoria de un clon, que está repartida entre su
    /// plantilla y sus páginas.
    pub fn seal(self) -> Result<SealedMemory> {
        let whole = match &self.changes {
            Some(changes) => self.merge(changes)?,
            None => self,
        };
        let (fd, len) = (Arc::clone(&whole.fd), whole.len);
        // El kernel no sella un fichero mientras quede un mapa que pueda escribirlo.
        drop(whole);
        // SAFETY: descriptor válido y argumento entero.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, SEALS) } < 0 {
            return Err(Error::last_os("sealing guest memory"));
        }
        Ok(SealedMemory { fd, len })
    }

    /// Copia a un fichero nuevo lo que tenga la plantilla y lo que haya cambiado este clon.
    ///
    /// Lo que no está en ninguno de los dos se queda sin copiar y sin mirar: con solo leerlo, el
    /// kernel le reserva sitio en la plantilla, que acabaría ocupando toda la RAM de la máquina y no
    /// la que usa.
    fn merge(&self, changes: &PageMap) -> Result<Self> {
        let copy = Self::new(self.size())?;
        let page = PAGE_SIZE as usize;
        let mut wanted = changes.changed_pages(self)?;
        for range in data_ranges(&self.fd, self.len)? {
            let pages = range.start / page..range.end.div_ceil(page).min(wanted.len());
            wanted[pages].fill(true);
        }
        for (index, _) in wanted.iter().enumerate().filter(|(_, wanted)| **wanted) {
            let offset = index * page;
            // SAFETY: hay una entrada por página, así que la página cae dentro de los dos mapas, que
            // miden lo mismo y son distintos.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.base.as_ptr().add(offset),
                    copy.base.as_ptr().add(offset),
                    page,
                );
            }
        }
        Ok(copy)
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.len as u64
    }

    pub fn write(&self, address: u64, data: &[u8]) -> Result<()> {
        let offset = self.check(address, data.len())?;
        // SAFETY: `check` garantiza que el rango cae dentro del mapa, y `data` es memoria nuestra.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.base.as_ptr().add(offset), data.len())
        };
        Ok(())
    }

    pub fn read(&self, address: u64, out: &mut [u8]) -> Result<()> {
        let offset = self.check(address, out.len())?;
        // SAFETY: igual que en `write`, en sentido contrario.
        unsafe {
            ptr::copy_nonoverlapping(self.base.as_ptr().add(offset), out.as_mut_ptr(), out.len());
        }
        Ok(())
    }

    /// Lectura atómica con orden de adquisición. `address` tiene que ser par.
    pub fn load_u16(&self, address: u64) -> Result<u16> {
        Ok(u16::from_le(self.atomic(address)?.load(Ordering::Acquire)))
    }

    /// Escritura atómica con orden de liberación. `address` tiene que ser par.
    pub fn store_u16(&self, address: u64, value: u16) -> Result<()> {
        self.atomic(address)?
            .store(value.to_le(), Ordering::Release);
        Ok(())
    }

    fn atomic(&self, address: u64) -> Result<&AtomicU16> {
        let offset = self.check(address, 2)?;
        if !offset.is_multiple_of(2) {
            return Err(Error::OutOfBounds { address, len: 2 });
        }
        // SAFETY: rango dentro del mapa y alineado, porque el mapa empieza en una página. La
        // referencia es a un atómico, que admite que el invitado lo cambie a la vez.
        Ok(unsafe { AtomicU16::from_ptr(self.base.as_ptr().add(offset).cast()) })
    }

    pub(crate) fn host_address(&self) -> u64 {
        self.base.as_ptr() as u64
    }

    fn check(&self, address: u64, len: usize) -> Result<usize> {
        let error = Error::OutOfBounds {
            address,
            len: len as u64,
        };
        match usize::try_from(address)
            .ok()
            .and_then(|start| Some((start, start.checked_add(len)?)))
        {
            Some((start, end)) if end <= self.len => Ok(start),
            _ => Err(error),
        }
    }
}

impl PageMap {
    pub fn open() -> Result<Self> {
        let file = File::open("/proc/self/pagemap").map_err(Self::failed)?;
        Ok(Self(Arc::new(file)))
    }

    /// Qué páginas de un mapa privado ya no son las de su fichero.
    ///
    /// Hoy el kernel también reserva en la plantilla las que un clon escribe, así que ya saldrían
    /// entre los datos de ella. Nada promete que siga siendo así, y fallar aquí sería perder memoria
    /// del invitado sin enterarse.
    fn changed_pages(&self, memory: &GuestMemory) -> Result<Vec<bool>> {
        let mut entries = vec![0; memory.len / PAGE_SIZE as usize * PAGE_ENTRY_SIZE];
        let start = memory.host_address() / PAGE_SIZE * PAGE_ENTRY_SIZE as u64;
        self.0
            .read_exact_at(&mut entries, start)
            .map_err(Self::failed)?;
        let (entries, _) = entries.as_chunks::<PAGE_ENTRY_SIZE>();
        Ok(entries
            .iter()
            .map(|entry| {
                let entry = u64::from_ne_bytes(*entry);
                entry & (PAGE_PRESENT | PAGE_SWAPPED) != 0 && entry & PAGE_OF_FILE == 0
            })
            .collect())
    }

    fn failed(source: io::Error) -> Error {
        Error::Os {
            operation: "reading /proc/self/pagemap",
            source,
        }
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: es el mapa creado con el valor y ya no queda quien lo use.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.len) };
    }
}

impl SealedMemory {
    /// La memoria de una plantilla que llega de otro proceso. Sin los sellos no se acepta: quien la
    /// mandó podría cambiarla, o encogerla y tumbar a quien la tenga mapeada.
    pub fn from_fd(fd: OwnedFd) -> Result<Self> {
        // SAFETY: descriptor válido y sin argumento.
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        // Con otra clase de fichero la llamada falla: tampoco está sellado.
        if seals < 0 || seals & SEALS != SEALS {
            return Err(Error::UnsealedMemory);
        }
        let mut file = File::from(fd);
        // Y no con `metadata`, que usa una llamada prohibida en el proceso de una máquina.
        let size = file.seek(SeekFrom::End(0)).map_err(|source| Error::Os {
            operation: "measuring guest memory",
            source,
        })?;
        let len = usize::try_from(size).map_err(|_| Error::MemorySize(size))?;
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(Error::MemorySize(size));
        }
        Ok(Self {
            fd: Arc::new(file.into()),
            len,
        })
    }

    /// La memoria de un clon: empieza igual que esta y solo ocupa lo que cambie.
    pub fn fork(&self, pages: &PageMap) -> Result<GuestMemory> {
        Ok(GuestMemory {
            base: map(&self.fd, self.len, libc::MAP_PRIVATE)?,
            len: self.len,
            fd: Arc::clone(&self.fd),
            changes: Some(pages.clone()),
        })
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.len as u64
    }
}

impl AsFd for SealedMemory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Mapa nuevo de los `len` bytes de `fd`, que tiene que medir eso.
fn map(fd: &OwnedFd, len: usize, sharing: libc::c_int) -> Result<NonNull<u8>> {
    let no_births = process::hold_births();
    // SAFETY: el kernel elige una dirección libre, así que no pisa ningún mapa.
    let address = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            sharing | libc::MAP_NORESERVE,
            fd.as_raw_fd(),
            0,
        )
    };
    if address == libc::MAP_FAILED {
        return Err(Error::last_os("mmap of guest memory"));
    }
    // Un proceso que naciera con el mapa lo tendría hasta ejecutar su programa, y mientras tanto el kernel
    // se niega a sellar.
    // SAFETY: el mapa recién creado, que nadie más conoce.
    if unsafe { libc::madvise(address, len, libc::MADV_DONTFORK) } < 0 {
        let error = Error::last_os("madvise of guest memory");
        // SAFETY: el mismo mapa, del que no queda ninguna referencia.
        unsafe { libc::munmap(address, len) };
        return Err(error);
    }
    drop(no_births);
    NonNull::new(address.cast()).ok_or(Error::MemorySize(len as u64))
}

/// Los tramos de un fichero disperso que ocupan sitio; el resto son ceros.
fn data_ranges(fd: &OwnedFd, len: usize) -> Result<Vec<Range<usize>>> {
    let seek = |from: usize, whence| {
        // SAFETY: descriptor válido; nadie usa la posición que mueve.
        let found = unsafe { libc::lseek(fd.as_raw_fd(), from as libc::off_t, whence) };
        match usize::try_from(found) {
            Ok(found) => Ok(found.min(len)),
            Err(_) => match io::Error::last_os_error() {
                // No queda nada de lo que se busca.
                error if error.raw_os_error() == Some(libc::ENXIO) => Ok(len),
                source => Err(Error::Os {
                    operation: "finding used guest memory",
                    source,
                }),
            },
        }
    };
    let mut ranges = Vec::new();
    let mut end = 0;
    while end < len {
        let start = seek(end, libc::SEEK_DATA)?;
        if start == len {
            break;
        }
        end = seek(start, libc::SEEK_HOLE)?;
        ranges.push(start..end);
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn pages() -> PageMap {
        PageMap::open().unwrap()
    }

    fn read(memory: &GuestMemory, address: u64) -> [u8; 4] {
        let mut out = [0; 4];
        memory.read(address, &mut out).unwrap();
        out
    }

    fn used_bytes(memory: &SealedMemory) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let file = File::from(memory.fd.try_clone().unwrap());
        file.metadata().unwrap().blocks() * 512
    }

    #[test]
    fn clones_start_equal_and_never_see_each_other() {
        let memory = GuestMemory::new(MIB).unwrap();
        memory.write(0, b"same").unwrap();
        let template = memory.seal().unwrap();
        let (one, two) = (
            template.fork(&pages()).unwrap(),
            template.fork(&pages()).unwrap(),
        );
        one.write(0, b"one!").unwrap();
        one.store_u16(8192, 7).unwrap();
        assert_eq!((read(&one, 0), read(&two, 0)), (*b"one!", *b"same"));
        two.write(0, b"two!").unwrap();
        assert_eq!((read(&one, 0), read(&two, 0)), (*b"one!", *b"two!"));
        assert_eq!(two.load_u16(8192).unwrap(), 0);
        assert_eq!(read(&template.fork(&pages()).unwrap(), 0), *b"same");
    }

    #[test]
    fn a_template_cannot_be_written_by_any_means() {
        let template = GuestMemory::new(MIB).unwrap().seal().unwrap();
        assert!(map(&template.fd, template.len, libc::MAP_SHARED).is_err());
        let file = File::from(template.fd.try_clone().unwrap());
        assert!(file.write_at(b"x", 0).is_err());
        assert!(file.set_len(0).is_err());
        assert!(file.set_len(2 * MIB).is_err());
    }

    #[test]
    fn only_sealed_memory_is_accepted_from_others() {
        let memory = GuestMemory::new(MIB).unwrap();
        memory.write(4096, b"same").unwrap();
        let unsealed = memory.fd.try_clone().unwrap();
        assert!(matches!(
            SealedMemory::from_fd(unsealed),
            Err(Error::UnsealedMemory)
        ));
        let sealed = memory.seal().unwrap();
        let received = SealedMemory::from_fd(sealed.as_fd().try_clone_to_owned().unwrap()).unwrap();
        assert_eq!(received.size(), MIB);
        assert_eq!(read(&received.fork(&pages()).unwrap(), 4096), *b"same");
        let other = File::open("/dev/null").unwrap();
        assert!(matches!(
            SealedMemory::from_fd(other.into()),
            Err(Error::UnsealedMemory)
        ));
    }

    #[test]
    fn sealed_memory_of_an_impossible_size_is_refused() {
        for size in [0, 1, PAGE_SIZE + 1] {
            // SAFETY: el nombre es una cadena C constante.
            let raw = unsafe { libc::memfd_create(c"odd".as_ptr(), libc::MFD_ALLOW_SEALING) };
            assert!(raw >= 0);
            // SAFETY: el descriptor es nuevo y nadie más lo posee.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let file = File::from(fd);
            file.set_len(size).unwrap();
            // SAFETY: descriptor válido y argumento entero.
            let sealed = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, SEALS) };
            assert_eq!(sealed, 0);
            let result = SealedMemory::from_fd(file.into());
            assert!(matches!(result, Err(Error::MemorySize(found)) if found == size));
        }
    }

    #[test]
    fn sealing_a_clone_keeps_its_changes_and_leaves_its_template_alone() {
        let memory = GuestMemory::new(64 * MIB).unwrap();
        memory.write(0, b"zero").unwrap();
        memory.write(5 * MIB, b"five").unwrap();
        let first = memory.seal().unwrap();
        let clone = first.fork(&pages()).unwrap();
        clone.write(5 * MIB, b"FIVE").unwrap();
        // Donde la plantilla no tenía nada, y al final del todo.
        clone.write(9 * MIB + 4094, b"nine").unwrap();
        clone.write(64 * MIB - 4, b"last").unwrap();
        // Una página de la plantilla que el clon solo ha leído.
        assert_eq!(read(&clone, 0), *b"zero");
        let before = used_bytes(&first);
        let second = clone.seal().unwrap();
        assert_eq!(used_bytes(&first), before, "copying filled the template");
        assert!(used_bytes(&second) < 32 * MIB, "it copied empty memory");

        let again = second.fork(&pages()).unwrap();
        for (address, expected) in [
            (0, b"zero"),
            (5 * MIB, b"FIVE"),
            (9 * MIB + 4094, b"nine"),
            (64 * MIB - 4, b"last"),
            (30 * MIB, b"\0\0\0\0"),
        ] {
            assert_eq!(read(&again, address), *expected, "{address:#x}");
        }
        let original = first.fork(&pages()).unwrap();
        assert_eq!(read(&original, 5 * MIB), *b"five");
        assert_eq!(read(&original, 9 * MIB + 4094), [0; 4]);
    }

    #[test]
    fn pages_sent_to_swap_are_not_lost() {
        let memory = GuestMemory::new(4 * MIB).unwrap();
        memory.write(0, &[1; MIB as usize]).unwrap();
        let clone = memory.seal().unwrap().fork(&pages()).unwrap();
        clone.write(MIB / 2, &[2; 2 * MIB as usize]).unwrap();
        // Es una petición: sin swap, las páginas se quedan donde están y la prueba vale igual.
        // SAFETY: el mapa entero es de `clone`, y sacarlo a disco no cambia lo que se lee en él.
        let result =
            unsafe { libc::madvise(clone.base.as_ptr().cast(), clone.len, libc::MADV_PAGEOUT) };
        assert_eq!(result, 0);
        let changed = pages().changed_pages(&clone).unwrap();
        let first = (MIB / 2 / PAGE_SIZE) as usize;
        let count = (2 * MIB / PAGE_SIZE) as usize;
        let expected: Vec<bool> = (0..changed.len())
            .map(|page| (first..first + count).contains(&page))
            .collect();
        assert_eq!(changed, expected);
        let copy = clone.seal().unwrap().fork(&pages()).unwrap();
        let mut contents = vec![0; 4 * MIB as usize];
        copy.read(0, &mut contents).unwrap();
        let expected = |index: usize| match index as u64 {
            0..0x8_0000 => 1,
            0x8_0000..0x28_0000 => 2,
            _ => 0,
        };
        let wrong = (0..contents.len()).find(|&index| contents[index] != expected(index));
        assert_eq!(wrong, None);
    }

    #[test]
    fn a_clone_outlives_its_template() {
        let memory = GuestMemory::new(MIB).unwrap();
        memory.write(0, b"same").unwrap();
        let clone = memory.seal().unwrap().fork(&pages()).unwrap();
        clone.write(4096, b"mine").unwrap();
        let sealed = clone.seal().unwrap().fork(&pages()).unwrap();
        assert_eq!(
            (read(&sealed, 0), read(&sealed, 4096)),
            (*b"same", *b"mine")
        );
    }

    #[test]
    fn reads_back_what_was_written() {
        let memory = GuestMemory::new(8192).unwrap();
        memory.write(4094, b"fork").unwrap();
        let mut out = [0; 6];
        memory.read(4093, &mut out).unwrap();
        assert_eq!(&out, b"\0fork\0");
    }

    #[test]
    fn rejects_ranges_outside_memory() {
        let memory = GuestMemory::new(4096).unwrap();
        assert!(memory.write(4096, b"").is_ok());
        assert!(memory.write(4095, b"ab").is_err());
        assert!(memory.write(u64::MAX, b"a").is_err());
        assert!(memory.read(u64::MAX - 1, &mut [0; 4]).is_err());
    }

    #[test]
    fn atomic_accesses_need_an_even_address_inside() {
        let memory = GuestMemory::new(4096).unwrap();
        memory.store_u16(4094, 0x1234).unwrap();
        assert_eq!(memory.load_u16(4094).unwrap(), 0x1234);
        assert!(memory.load_u16(4095).is_err());
        assert!(memory.load_u16(1).is_err());
        assert!(memory.store_u16(4096, 0).is_err());
    }

    #[test]
    fn rejects_sizes_that_are_not_whole_pages() {
        assert!(GuestMemory::new(0).is_err());
        assert!(GuestMemory::new(4097).is_err());
    }
}
