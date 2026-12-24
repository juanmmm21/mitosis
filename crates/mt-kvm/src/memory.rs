use crate::error::{Error, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};

pub const PAGE_SIZE: u64 = 4096;

/// RAM del invitado, en un `memfd` que admite sellos para poder congelarla después (ADR 0002).
///
/// Nunca entrega referencias a su contenido: el invitado puede cambiarlo mientras se lee, así que
/// solo se copia hacia dentro o hacia fuera.
#[derive(Debug)]
pub struct GuestMemory {
    base: NonNull<u8>,
    len: usize,
    _fd: OwnedFd,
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
        // SAFETY: mapa nuevo elegido por el kernel, sobre un fichero de ese mismo tamaño.
        let address = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_NORESERVE,
                fd.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(Error::last_os("mmap of guest memory"));
        }
        let base = NonNull::new(address.cast()).ok_or(Error::MemorySize(size))?;
        Ok(Self { base, len, _fd: fd })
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

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: es el mapa creado en `new` y ya no queda quien lo use.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rejects_sizes_that_are_not_whole_pages() {
        assert!(GuestMemory::new(0).is_err());
        assert!(GuestMemory::new(4097).is_err());
    }
}
