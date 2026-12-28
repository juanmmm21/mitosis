//! Lo que se le enseña a un modelo de algo que viene del invitado: con tope y sin caracteres de control.

use std::collections::VecDeque;
use std::io::{self, Write};

const HEAD: usize = 8 << 10;
const TAIL: usize = 22 << 10;
/// Tope de lo que devuelve una herramienta. Claude Code guarda en un fichero lo que pasa de unos 25.000
/// tokens, y aquí nadie podría leerlo.
pub const MAX_TEXT: usize = HEAD + TAIL;

/// Texto del invitado sin nada que altere un terminal. Se quedan el salto de línea y el tabulador.
pub fn readable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

/// Principio y final de una salida que puede no acabarse nunca. El error suele estar al final.
#[derive(Debug, Default)]
pub struct Excerpt {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    left_out: u64,
}

impl Excerpt {
    pub fn push(&mut self, data: &[u8]) {
        let room = (HEAD - self.head.len()).min(data.len());
        let (start, rest) = data.split_at(room);
        self.head.extend_from_slice(start);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(TAIL);
        self.tail.drain(..excess);
        self.left_out += excess as u64;
    }

    pub fn into_text(self) -> String {
        let tail: Vec<u8> = self.tail.into();
        if self.left_out == 0 {
            return readable(&[self.head, tail].concat());
        }
        format!(
            "{}\n[... {} bytes left out ...]\n{}",
            readable(&self.head),
            self.left_out,
            readable(&tail)
        )
    }
}

/// Unas líneas de un fichero. Falla al escribir en cuanto tiene bastante, para no traer el resto.
#[derive(Debug)]
pub struct Window {
    first: u64,
    last: u64,
    line: u64,
    data: Vec<u8>,
    end: End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Se ha leído el fichero entero.
    File,
    /// Quedan líneas.
    Lines,
    /// La línea por la que iba no cabe.
    Room,
}

impl Window {
    /// Desde la línea `first`, que empieza a contar en 1.
    pub fn new(first: u64, count: u64) -> Self {
        let first = first.max(1);
        Self {
            first,
            last: first.saturating_add(count.max(1) - 1),
            line: 1,
            data: Vec::new(),
            end: End::File,
        }
    }

    /// Si el fallo al escribir es que ya no hacía falta más.
    pub fn is_full(&self) -> bool {
        self.end != End::File
    }

    pub fn into_text(mut self) -> Result<String, &'static str> {
        if self.data.contains(&0) {
            return Err("this is a binary file");
        }
        let mut next = self.line;
        let mut cut = false;
        if self.end == End::Room {
            // Mejor acabar en una línea entera; si no hay ninguna, se enseña el trozo.
            match self.data.iter().rposition(|byte| *byte == b'\n') {
                Some(end) => self.data.truncate(end + 1),
                None => {
                    cut = true;
                    next += 1;
                }
            }
        }
        let mut text = readable(&self.data);
        let note = match self.end {
            End::File if self.data.is_empty() && self.line == 1 => "[empty file]".to_owned(),
            End::File if self.data.is_empty() => {
                format!("[nothing there: the file ends before line {}]", self.first)
            }
            End::File => return Ok(text),
            _ if cut => format!("[line cut, it is too long; the next one is offset={next}]"),
            _ => format!("[there is more: continue with offset={next}]"),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(text + &note)
    }
}

impl Write for Window {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.line > self.last {
                self.end = End::Lines;
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            if self.line >= self.first {
                let room = MAX_TEXT - self.data.len();
                self.data.extend_from_slice(&piece[..piece.len().min(room)]);
                if piece.len() > room {
                    self.end = End::Room;
                    return Err(io::ErrorKind::QuotaExceeded.into());
                }
            }
            if piece.ends_with(b"\n") {
                self.line += 1;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Lo que se junta entero hasta un tope; al pasarlo, falla al escribir.
#[derive(Debug)]
pub struct Bounded {
    pub data: Vec<u8>,
    limit: usize,
    pub overflowed: bool,
}

impl Bounded {
    pub fn new(limit: usize) -> Self {
        Self {
            data: Vec::new(),
            limit,
            overflowed: false,
        }
    }
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = self.limit - self.data.len();
        self.data.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if bytes.len() > room {
            self.overflowed = true;
            return Err(io::ErrorKind::QuotaExceeded.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn a_long_output_keeps_both_ends() {
        let mut excerpt = Excerpt::default();
        excerpt.push(b"first\x1b[2J\n");
        for _ in 0..100_000 {
            excerpt.push(b"noise\n");
        }
        excerpt.push(b"error: last\n");
        let text = excerpt.into_text();
        assert!(text.starts_with("first[2J\nnoise"));
        assert!(text.ends_with("noise\nerror: last\n"));
        assert!(text.contains("bytes left out"));
        assert!(text.len() < MAX_TEXT + 100);
    }

    fn window(contents: &[u8], first: u64, count: u64) -> Result<String, &'static str> {
        let mut window = Window::new(first, count);
        let full = window.write_all(contents).is_err();
        assert_eq!(full, window.is_full());
        window.into_text()
    }

    #[test]
    fn a_window_says_how_to_go_on() {
        let file = b"one\ntwo\nthree";
        assert_eq!(window(file, 1, 100).unwrap(), "one\ntwo\nthree");
        assert_eq!(window(file, 3, 1).unwrap(), "three");
        let start = "one\ntwo\n[there is more: continue with offset=3]";
        assert_eq!(window(file, 1, 2).unwrap(), start);
        assert!(window(file, 9, 1).unwrap().contains("ends before line 9"));
        assert_eq!(window(b"", 1, 10).unwrap(), "[empty file]");
        assert!(window(b"a\0b", 1, 10).is_err());

        let long = [&b"short\n"[..], &[b'x'; MAX_TEXT], b"\nlast\n"].concat();
        assert_eq!(
            window(&long, 1, 10).unwrap(),
            "short\n[there is more: continue with offset=2]"
        );
        let text = window(&long, 2, 10).unwrap();
        assert!(text.ends_with("x\n[line cut, it is too long; the next one is offset=3]"));
        assert_eq!(window(&long, 3, 10).unwrap(), "last\n");
    }

    #[test]
    fn exactly_the_limit_is_not_too_much() {
        let mut bounded = Bounded::new(5);
        bounded.write_all(b"abc").unwrap();
        bounded.write_all(b"de").unwrap();
        assert!(!bounded.overflowed);
        assert!(bounded.write_all(b"f").is_err());
        assert!(bounded.overflowed);
        assert_eq!(bounded.data, b"abcde");

        let line = [&[b'x'; MAX_TEXT - 1][..], b"\n"].concat();
        let text = window(&line, 1, 10).unwrap();
        assert!(text.as_bytes() == line);
    }

    proptest! {
        #[test]
        fn what_the_guest_sends_never_breaks_the_limits(
            chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..20_000), 0..6),
            first in any::<u64>(), count in any::<u64>(),
        ) {
            let mut excerpt = Excerpt::default();
            let mut window = Window::new(first, count);
            for chunk in &chunks {
                excerpt.push(chunk);
                if window.write_all(chunk).is_err() { break; }
            }
            let whole = chunks.concat();
            let text = excerpt.into_text();
            if whole.len() <= MAX_TEXT { prop_assert_eq!(&text, &readable(&whole)); }
            let has_control = |text: &str| text.contains(|c: char| c.is_control() && c != '\n' && c != '\t');
            prop_assert!(!has_control(&text));
            // Cada byte que no es texto pasa a ocupar tres.
            prop_assert!(text.len() <= 3 * MAX_TEXT + 100);
            if let Ok(text) = window.into_text() {
                prop_assert!(!has_control(&text));
                prop_assert!(text.len() <= 3 * MAX_TEXT + 100);
            }
        }
    }
}
