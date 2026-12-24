use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;

/// Unidad de copia de la capa.
pub const BLOCK_SIZE: u64 = 4096;

/// Disco de copia al escribir: una base que nunca se toca y una capa con lo cambiado (ADR 0002).
///
/// La capa guarda cada bloque en su misma posición, así que es un fichero disperso que solo ocupa lo
/// escrito; el mapa dice qué bloques están en ella.
#[derive(Debug)]
pub struct Overlay {
    base: File,
    layer: File,
    size: u64,
    written: Vec<u64>,
}

impl Overlay {
    /// `base` basta con que se pueda leer; `layer` tiene que estar vacío.
    pub fn new(base: File, layer: File) -> io::Result<Self> {
        let size = base.metadata()?.len();
        if size == 0 || !size.is_multiple_of(BLOCK_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("disk image size {size} is not a positive multiple of {BLOCK_SIZE}"),
            ));
        }
        if layer.metadata()?.len() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the layer already has contents",
            ));
        }
        layer.set_len(size)?;
        let words = (size / BLOCK_SIZE).div_ceil(u64::from(u64::BITS));
        let words = usize::try_from(words).map_err(io::Error::other)?;
        Ok(Self {
            base,
            layer,
            size,
            written: vec![0; words],
        })
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let range = self.check(offset, out.len())?;
        let mut position = range.start;
        while position < range.end {
            // Los bloques seguidos que vienen del mismo sitio se leen de una vez.
            let from_layer = self.is_written(position / BLOCK_SIZE);
            let mut end = next_block(position);
            while end < range.end && self.is_written(end / BLOCK_SIZE) == from_layer {
                end = next_block(end);
            }
            let end = end.min(range.end);
            let part = &mut out[(position - offset) as usize..(end - offset) as usize];
            let source = if from_layer { &self.layer } else { &self.base };
            source.read_exact_at(part, position)?;
            position = end;
        }
        Ok(())
    }

    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let range = self.check(offset, data.len())?;
        if range.is_empty() {
            return Ok(());
        }
        // Solo los bloques de los extremos pueden quedar a medias.
        for edge in [range.start, range.end - 1] {
            let block = edge / BLOCK_SIZE;
            let start = block * BLOCK_SIZE;
            let covered = range.start <= start && start + BLOCK_SIZE <= range.end;
            if !covered && !self.is_written(block) {
                let mut contents = [0; BLOCK_SIZE as usize];
                self.base.read_exact_at(&mut contents, start)?;
                self.layer.write_all_at(&contents, start)?;
                self.mark(block);
            }
        }
        self.layer.write_all_at(data, offset)?;
        for block in range.start / BLOCK_SIZE..range.end.div_ceil(BLOCK_SIZE) {
            self.mark(block);
        }
        Ok(())
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<Range<u64>> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.size => Ok(offset..end),
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    fn is_written(&self, block: u64) -> bool {
        self.written[(block / 64) as usize] & (1 << (block % 64)) != 0
    }

    fn mark(&mut self, block: u64) {
        self.written[(block / 64) as usize] |= 1 << (block % 64);
    }
}

fn next_block(position: u64) -> u64 {
    (position / BLOCK_SIZE + 1) * BLOCK_SIZE
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write;

    pub(crate) fn file_with(contents: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(contents).unwrap();
        file
    }

    #[test]
    fn rejects_unusable_files() {
        let empty = || tempfile::tempfile().unwrap();
        assert!(Overlay::new(empty(), empty()).is_err());
        assert!(Overlay::new(file_with(&[0; 5000]), empty()).is_err());
        assert!(Overlay::new(file_with(&[0; 4096]), file_with(b"x")).is_err());
    }

    #[test]
    fn stays_inside_the_disk() {
        let mut disk = Overlay::new(file_with(&[7; 8192]), tempfile::tempfile().unwrap()).unwrap();
        assert!(disk.read_at(8191, &mut [0; 2]).is_err());
        assert!(disk.write_at(8191, &[0; 2]).is_err());
        assert!(disk.write_at(u64::MAX, &[0; 2]).is_err());
        assert!(disk.write_at(8192, &[]).is_ok());
    }

    proptest! {
        /// Se comporta como un vector de bytes, y la base queda como estaba.
        #[test]
        fn behaves_like_plain_bytes(
            writes in prop::collection::vec((0usize..70_000, 1usize..20_000, any::<u8>()), 1..12),
            reads in prop::collection::vec((0usize..70_000, 1usize..20_000), 1..8),
        ) {
            let original: Vec<u8> = (0..17 * 4096u32).map(|n| (n / 7) as u8).collect();
            let base = file_with(&original);
            let mut disk = Overlay::new(base.try_clone().unwrap(), tempfile::tempfile().unwrap()).unwrap();
            let mut model = original.clone();
            for (offset, len, value) in writes {
                let end = (offset + len).min(model.len());
                let start = offset.min(end);
                disk.write_at(start as u64, &vec![value; end - start]).unwrap();
                model[start..end].fill(value);
            }
            for (offset, len) in reads {
                let end = (offset + len).min(model.len());
                let start = offset.min(end);
                let mut out = vec![0; end - start];
                disk.read_at(start as u64, &mut out).unwrap();
                prop_assert_eq!(&out, &model[start..end]);
            }
            let mut untouched = vec![0; original.len()];
            base.read_exact_at(&mut untouched, 0).unwrap();
            prop_assert_eq!(untouched, original);
        }
    }
}
