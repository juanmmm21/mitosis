//! Buscar un nombre en Internet con lo que use este equipo. No es de KVM: está aquí porque la biblioteca
//! estándar no distingue «no existe» de «ahora no lo sé» y el `unsafe` no sale de este crate (ADR 0001).

use std::ffi::CString;
use std::mem::MaybeUninit;
use std::net::Ipv4Addr;
use std::ptr;

/// Por qué no hay direcciones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("the name does not exist")]
    Unknown,
    #[error("the name could not be looked up")]
    Failed,
}

/// Las direcciones IPv4 de `name`, o ninguna si existe pero no tiene. Puede tardar muchos segundos.
///
/// Se busca tal cual, sin probar a añadirle los dominios de búsqueda de este equipo.
pub fn resolve(name: &str) -> Result<Vec<Ipv4Addr>, ResolveError> {
    let absolute = CString::new(format!("{name}.")).map_err(|_| ResolveError::Unknown)?;
    // SAFETY: a cero es como se pide que vayan los campos que no se usan: enteros y punteros nulos.
    let mut hints: libc::addrinfo = unsafe { MaybeUninit::zeroed().assume_init() };
    hints.ai_family = libc::AF_INET;
    // Sin decirlo, cada dirección saldría una vez por protocolo.
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut list = ptr::null_mut();
    // SAFETY: cadena acabada en cero, estructura viva y sitio para un puntero.
    let code = unsafe { libc::getaddrinfo(absolute.as_ptr(), ptr::null(), &hints, &mut list) };
    if code != 0 {
        return explain(code);
    }
    let mut addresses = Vec::new();
    let mut next = list;
    // SAFETY: cada nodo es nulo o válido hasta que se libere la lista, más abajo.
    while let Some(entry) = unsafe { next.as_ref() } {
        if entry.ai_family == libc::AF_INET && !entry.ai_addr.is_null() {
            // SAFETY: con esa familia, la dirección es un `sockaddr_in`.
            let address = unsafe { ptr::read_unaligned(entry.ai_addr.cast::<libc::sockaddr_in>()) };
            addresses.push(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()));
        }
        next = entry.ai_next;
    }
    // SAFETY: la lista que ha dado `getaddrinfo`, entera y una sola vez.
    unsafe { libc::freeaddrinfo(list) };
    Ok(addresses)
}

fn explain(code: libc::c_int) -> Result<Vec<Ipv4Addr>, ResolveError> {
    match code {
        libc::EAI_NODATA => Ok(Vec::new()),
        libc::EAI_NONAME => Err(ResolveError::Unknown),
        _ => Err(ResolveError::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_cannot_exist_has_no_addresses() {
        assert_eq!(resolve("a\0b"), Err(ResolveError::Unknown));
        // Reservado para no existir nunca. Sin red no se puede saber, y también vale.
        assert!(resolve("mitosis.invalid").is_err());
    }

    #[test]
    fn the_reasons_are_told_apart() {
        assert_eq!(explain(libc::EAI_NODATA), Ok(vec![]));
        assert_eq!(explain(libc::EAI_NONAME), Err(ResolveError::Unknown));
        assert_eq!(explain(libc::EAI_AGAIN), Err(ResolveError::Failed));
    }
}
