//! Resiembra del generador aleatorio de Linux. No es de KVM ni lo usa el anfitrión: lo llama el agente
//! dentro de un clon, y está aquí porque pide un `ioctl` y el `unsafe` no sale de este crate (ADR 0001).

use crate::{Result, ioctl, ioctl_set};
use std::fs::File;
use std::os::fd::AsRawFd;

/// Lo que se mezcla de una vez: el doble de la clave del generador.
pub const ENTROPY_SIZE: usize = 64;

const ADD_ENTROPY: u64 = 0x4008_5203;
const RESEED: u64 = 0x5207;

/// `rand_pool_info` de `<linux/random.h>`, con el contenido de tamaño fijo.
#[repr(C)]
struct PoolInput {
    entropy_bits: i32,
    size: i32,
    contents: [u8; ENTROPY_SIZE],
}

/// Mezcla `entropy`, que tiene que ser azar de verdad y secreto, y resiembra ya el generador del
/// kernel. Sin forzarlo, seguiría dando lo mismo que sus clones hasta un minuto. `device` es
/// `/dev/urandom` o `/dev/random`, y hace falta ser root.
pub fn reseed(device: &File, entropy: &[u8; ENTROPY_SIZE]) -> Result<()> {
    let input = PoolInput {
        entropy_bits: (ENTROPY_SIZE * 8) as i32,
        size: ENTROPY_SIZE as i32,
        contents: *entropy,
    };
    // SAFETY: el kernel lee la cabecera y los `size` bytes que la siguen, todos de `input`.
    unsafe { ioctl_set(device.as_raw_fd(), ADD_ENTROPY, &input, "RNDADDENTROPY") }?;
    // SAFETY: no lleva argumento.
    unsafe { ioctl(device.as_raw_fd(), RESEED, 0, "RNDRESEEDCRNG") }?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use std::mem::{offset_of, size_of};

    #[test]
    fn layout_matches_the_kernel_headers() {
        assert_eq!(offset_of!(PoolInput, size), 4);
        assert_eq!(offset_of!(PoolInput, contents), 8);
        assert_eq!(size_of::<PoolInput>(), 8 + ENTROPY_SIZE);
    }

    #[test]
    fn a_file_that_is_not_the_generator_is_an_error() {
        let file = File::open("/dev/null").unwrap();
        let result = reseed(&file, &[0; ENTROPY_SIZE]);
        assert!(matches!(result, Err(Error::Os { .. })));
    }
}
