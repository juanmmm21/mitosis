//! Nombres de Internet y lo que se contesta cuando alguien pregunta por uno.

use std::fmt;
use std::net::Ipv4Addr;

const MAX_LABEL: usize = 63;
/// Sin contar el punto final, que aquí nunca está.
pub(super) const MAX_NAME: usize = 253;

/// Un nombre completo, en minúsculas y sin punto final. Solo letras, cifras, guiones y guiones bajos: con
/// otra cosa no hay ningún sitio al que conectarse, y así vale tal cual para compararlo o escribirlo.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

impl Name {
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let is_label = |label: &str| {
            let mut bytes = label.bytes();
            (1..=MAX_LABEL).contains(&label.len())
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        (text.len() <= MAX_NAME && text.split('.').all(is_label))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Lo que se sabe de un nombre.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Existe. Sin ninguna, es que no tiene direcciones IPv4.
    Addresses(Vec<Ipv4Addr>),
    /// No existe, o no se quiere decir.
    Unknown,
    /// Ahora mismo no se puede saber.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_are_names() {
        let name = Name::new("Crates-1._tcp.IO").unwrap();
        assert_eq!(name.as_str(), "crates-1._tcp.io");
        let long = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "b".repeat(61));
        assert_eq!(long.len(), MAX_NAME);
        assert!(Name::new(&long).is_some());
        for bad in [
            "",
            ".",
            "a.",
            ".a",
            "a..b",
            "a b",
            "a/b",
            "a\0",
            "ñ",
            &"a".repeat(64),
            &format!("{long}b"),
        ] {
            assert_eq!(Name::new(bad), None, "{bad}");
        }
    }
}
