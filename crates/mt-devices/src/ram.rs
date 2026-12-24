/// El invitado dio una dirección que no es suya, o mal alineada.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("guest range {address:#x}+{len:#x} is not usable memory")]
pub struct BadAddress {
    pub address: u64,
    pub len: u64,
}

/// Memoria física del invitado vista desde un dispositivo.
///
/// Solo copia: el invitado puede cambiarla mientras se lee, así que nadie recibe una referencia.
pub trait GuestRam {
    fn size(&self) -> u64;
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), BadAddress>;
    fn write(&self, address: u64, data: &[u8]) -> Result<(), BadAddress>;
    /// Lectura atómica de un índice de cola: lo escrito antes por el invitado ya es visible.
    fn load_index(&self, address: u64) -> Result<u16, BadAddress>;
    /// Escritura atómica de un índice de cola: el invitado que lo vea ve también lo anterior.
    fn store_index(&self, address: u64, value: u16) -> Result<(), BadAddress>;

    fn check(&self, address: u64, len: u64) -> Result<(), BadAddress> {
        match address.checked_add(len) {
            Some(end) if end <= self.size() => Ok(()),
            _ => Err(BadAddress { address, len }),
        }
    }
}
