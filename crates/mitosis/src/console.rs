use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const KEPT: usize = 8 << 10;

/// Consola del invitado: guarda el final para enseñarlo si algo va mal y, si se pide, la va sacando.
#[derive(Clone, Debug, Default)]
pub struct Console {
    tail: Arc<Mutex<VecDeque<u8>>>,
    echo: bool,
}

impl Console {
    pub fn new(echo: bool) -> Self {
        Self {
            echo,
            ..Self::default()
        }
    }

    /// Últimas líneas, sin caracteres que alteren el terminal; vacío si ya se han ido enseñando.
    pub fn tail(&self) -> String {
        if self.echo {
            return String::new();
        }
        let bytes: Vec<u8> = self.lock().iter().copied().collect();
        printable(&String::from_utf8_lossy(&bytes))
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<u8>> {
        self.tail.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Texto que puede venir del invitado, sin nada que altere el terminal.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

impl Write for Console {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.echo {
            io::stderr().write_all(bytes)?;
        }
        let mut tail = self.lock();
        tail.extend(bytes);
        let excess = tail.len().saturating_sub(KEPT);
        tail.drain(..excess);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_end_and_no_control_characters() {
        let mut console = Console::new(false);
        console.write_all(&[b'x'; KEPT]).unwrap();
        console.write_all(b"\x1b[2Jlast\r\n").unwrap();
        let tail = console.tail();
        assert!(tail.ends_with("x[2Jlast\n"));
        assert!(tail.len() < KEPT);
    }
}
