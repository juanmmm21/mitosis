use crate::bounded;
use rustix::fs::{FileType, OFlags, fcntl_getfl, fstat};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::ptr;
use std::sync::Arc;

/// Unidad de copia de la capa.
pub const BLOCK_SIZE: u64 = 4096;
/// Lo más que se escribe en la capa sin esperar a que llegue al disco.
///
/// Mientras no llega es memoria que el kernel cobra a la máquina y no puede quitarle: sin este tope crecía hasta
/// llenar el del cgroup, y moría por memoria una máquina que solo escribía deprisa (ADR 0004).
pub const MAX_UNSAVED: u64 = 8 << 20;
/// Las que se aceptan de otro proceso. Cada una trae su fichero, y en un mensaje no caben más.
const MAX_LAYERS: usize = 253;

/// Contenido de un disco que ya no cambia: una imagen base y las capas cerradas encima (ADR 0002).
#[derive(Clone, Debug)]
pub struct Image {
    base: Arc<File>,
    /// De la más vieja a la más nueva.
    layers: Vec<Arc<Layer>>,
    size: u64,
}

/// Lo que hay que saber de una [`Image`], aparte de sus ficheros, para rehacerla en otro proceso.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageState {
    /// Por capa, el mapa de los bloques que tiene.
    #[serde(deserialize_with = "bounded::<_, _, MAX_LAYERS>")]
    layers: Vec<Vec<u64>>,
}

impl ImageState {
    /// Cuántos ficheros van con él.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.layers.len().saturating_add(1)
    }
}

/// Disco de copia al escribir: una imagen que nunca se toca y una capa con lo cambiado.
#[derive(Debug)]
pub struct Overlay {
    image: Image,
    layer: Layer,
    /// Bytes escritos en la capa desde la última vez que se esperó al disco.
    unsaved: u64,
    /// El fichero de la capa sin permiso para escribirlo, para cuando se cierre.
    read_only: File,
}

/// Fichero vacío para la capa de un disco, abierto dos veces: para usarla y para cerrarla. Lo segundo no
/// se puede dejar para luego: el proceso de una máquina no puede abrir nada.
#[derive(Debug)]
pub struct BlankLayer {
    pub writable: File,
    pub read_only: File,
}

impl BlankLayer {
    pub fn new(writable: File) -> io::Result<Self> {
        let read_only = read_only(&writable)?;
        Ok(Self {
            writable,
            read_only,
        })
    }
}

/// Guarda cada bloque en su misma posición, así que es un fichero disperso que solo ocupa lo escrito;
/// el mapa dice qué bloques están en ella.
#[derive(Debug)]
struct Layer {
    file: File,
    written: Vec<u64>,
}

impl Layer {
    fn contains(&self, block: u64) -> bool {
        self.written[(block / 64) as usize] & (1 << (block % 64)) != 0
    }

    fn mark(&mut self, block: u64) {
        self.written[(block / 64) as usize] |= 1 << (block % 64);
    }

    fn is_empty(&self) -> bool {
        self.written.iter().all(|word| *word == 0)
    }
}

impl Image {
    /// `base` basta con que se pueda leer.
    pub fn new(base: File) -> io::Result<Self> {
        let size = regular_size(&base)?.unwrap_or(0);
        if size == 0 || !size.is_multiple_of(BLOCK_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a disk image is a file of whole {BLOCK_SIZE}-byte blocks, not of {size} bytes"
                ),
            ));
        }
        Ok(Self {
            base: Arc::new(base),
            layers: Vec::new(),
            size,
        })
    }

    /// La imagen por partes. Los ficheros van en el orden en que los espera [`Image::import`].
    #[must_use]
    pub fn export(&self) -> (ImageState, Vec<BorrowedFd<'_>>) {
        let layers = self.layers.iter().map(|layer| layer.written.clone());
        let state = ImageState {
            layers: layers.collect(),
        };
        let layers = self.layers.iter().map(|layer| layer.file.as_fd());
        let files = std::iter::once(self.base.as_fd()).chain(layers);
        (state, files.collect())
    }

    /// Rehace una imagen que llega de otro proceso. Solo acepta ficheros normales, abiertos para leer
    /// y del tamaño del disco.
    pub fn import(state: ImageState, files: Vec<OwnedFd>) -> io::Result<Self> {
        let invalid = |reason| Err(io::Error::new(io::ErrorKind::InvalidData, reason));
        if files.len() != state.file_count() {
            return invalid("the disk image comes with the wrong number of files");
        }
        for file in &files {
            if fcntl_getfl(file)? & OFlags::ACCMODE != OFlags::RDONLY {
                return invalid("a file of the disk image could still be written");
            }
        }
        let mut files = files.into_iter().map(File::from);
        let Some(base) = files.next() else {
            return invalid("the disk image has no base");
        };
        let mut image = Self::new(base)?;
        let words = map_words(image.size)?;
        for (file, written) in files.zip(state.layers) {
            if regular_size(&file)? != Some(image.size) || written.len() != words {
                return invalid("a disk layer does not match its base");
            }
            image.layers.push(Arc::new(Layer { file, written }));
        }
        Ok(image)
    }

    /// Fichero con la versión más nueva de un bloque.
    fn source(&self, block: u64) -> &File {
        let newest = self.layers.iter().rev().find(|layer| layer.contains(block));
        newest.map_or(&self.base, |layer| &layer.file)
    }
}

impl Overlay {
    pub fn new(image: Image, layer: BlankLayer) -> io::Result<Self> {
        let BlankLayer {
            writable,
            read_only,
        } = layer;
        if regular_size(&writable)? != Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the layer already has contents",
            ));
        }
        writable.set_len(image.size)?;
        let words = map_words(image.size)?;
        Ok(Self {
            image,
            layer: Layer {
                file: writable,
                written: vec![0; words],
            },
            unsaved: 0,
            read_only,
        })
    }

    /// Cierra la capa: el disco queda como imagen para otros. Si nadie escribió, no añade ninguna.
    pub fn freeze(self) -> io::Result<Image> {
        let Self {
            mut image,
            layer,
            read_only,
            ..
        } = self;
        if !layer.is_empty() {
            image.layers.push(Arc::new(Layer {
                file: read_only,
                written: layer.written,
            }));
        }
        Ok(image)
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.image.size
    }

    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let range = self.check(offset, out.len())?;
        let mut position = range.start;
        while position < range.end {
            // Los bloques seguidos que vienen del mismo sitio se leen de una vez.
            let source = self.source(position / BLOCK_SIZE);
            let mut end = next_block(position);
            while end < range.end && ptr::eq(self.source(end / BLOCK_SIZE), source) {
                end = next_block(end);
            }
            let end = end.min(range.end);
            let part = &mut out[(position - offset) as usize..(end - offset) as usize];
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
            if !covered && !self.layer.contains(block) {
                let mut contents = [0; BLOCK_SIZE as usize];
                let source = self.image.source(block);
                source.read_exact_at(&mut contents, start)?;
                self.layer.file.write_all_at(&contents, start)?;
                self.layer.mark(block);
            }
        }
        self.layer.file.write_all_at(data, offset)?;
        let blocks = range.start / BLOCK_SIZE..range.end.div_ceil(BLOCK_SIZE);
        // Aunque se escriba un byte, lo que queda pendiente es el bloque.
        let touched = (blocks.end - blocks.start) * BLOCK_SIZE;
        for block in blocks {
            self.layer.mark(block);
        }
        self.unsaved = self.unsaved.saturating_add(touched);
        if self.unsaved >= MAX_UNSAVED {
            self.layer.file.sync_data()?;
            self.unsaved = 0;
        }
        Ok(())
    }

    fn source(&self, block: u64) -> &File {
        if self.layer.contains(block) {
            &self.layer.file
        } else {
            self.image.source(block)
        }
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<Range<u64>> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.image.size => Ok(offset..end),
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

/// Cuánto mide un fichero normal; `None` si es otra cosa. No usa `metadata`, que por debajo acepta también
/// rutas y por eso está prohibida en el proceso de una máquina.
fn regular_size(file: &File) -> io::Result<Option<u64>> {
    let status = fstat(file)?;
    let is_regular = FileType::from_raw_mode(status.st_mode) == FileType::RegularFile;
    Ok(is_regular.then_some(status.st_size as u64))
}

/// Palabras del mapa de bloques de un disco.
fn map_words(size: u64) -> io::Result<usize> {
    let words = (size / BLOCK_SIZE).div_ceil(u64::from(u64::BITS));
    usize::try_from(words).map_err(io::Error::other)
}

/// El mismo fichero, abierto otra vez sin permiso para escribirlo. Va por `/proc` porque la capa no
/// tiene nombre.
fn read_only(file: &File) -> io::Result<File> {
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn next_block(position: u64) -> u64 {
    (position / BLOCK_SIZE + 1) * BLOCK_SIZE
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write;

    fn file_with(contents: &[u8]) -> File {
        let mut file = empty();
        file.write_all(contents).unwrap();
        file
    }

    fn empty() -> File {
        tempfile::tempfile().unwrap()
    }

    fn blank() -> BlankLayer {
        BlankLayer::new(empty()).unwrap()
    }

    fn disk_with(contents: &[u8]) -> Overlay {
        Overlay::new(Image::new(file_with(contents)).unwrap(), blank()).unwrap()
    }

    fn contents(disk: &Overlay) -> Vec<u8> {
        let mut out = vec![0; disk.size() as usize];
        disk.read_at(0, &mut out).unwrap();
        out
    }

    #[test]
    fn rejects_unusable_files() {
        assert!(Image::new(empty()).is_err());
        assert!(Image::new(file_with(&[0; 5000])).is_err());
        let image = Image::new(file_with(&[0; 4096])).unwrap();
        assert!(Overlay::new(image, BlankLayer::new(file_with(b"x")).unwrap()).is_err());
    }

    #[test]
    fn stays_inside_the_disk() {
        let mut disk = disk_with(&[7; 8192]);
        assert!(disk.read_at(8191, &mut [0; 2]).is_err());
        assert!(disk.write_at(8191, &[0; 2]).is_err());
        assert!(disk.write_at(u64::MAX, &[0; 2]).is_err());
        // Bloques enteros, que no hace falta leer antes: nada más los pararía.
        assert!(disk.write_at(8192, &[0; 4096]).is_err());
        assert!(disk.write_at(4096, &[0; 8192]).is_err());
        assert!(disk.write_at(8192, &[]).is_ok());
    }

    #[test]
    fn what_is_waiting_for_the_disk_has_a_limit() {
        const BLOCK: usize = BLOCK_SIZE as usize;
        let half = MAX_UNSAVED as usize / 2;
        let mut disk = disk_with(&vec![7; 2 * MAX_UNSAVED as usize]);
        disk.write_at(0, &vec![1; half]).unwrap();
        assert_eq!(disk.unsaved, MAX_UNSAVED / 2);
        // Un byte a cada lado de una frontera: son dos bloques.
        disk.write_at(BLOCK_SIZE - 1, &[2; 2]).unwrap();
        assert_eq!(disk.unsaved, MAX_UNSAVED / 2 + 2 * BLOCK_SIZE);
        disk.write_at(0, &vec![3; half - 3 * BLOCK]).unwrap();
        assert_eq!(disk.unsaved, MAX_UNSAVED - BLOCK_SIZE);
        disk.write_at(0, &[4; BLOCK]).unwrap();
        assert_eq!(disk.unsaved, 0);
    }

    #[test]
    fn a_partial_write_keeps_the_rest_of_its_block() {
        for offset in [0, BLOCK_SIZE, 2 * BLOCK_SIZE] {
            for (inside, len) in [(0, 1), (100, 1), (BLOCK_SIZE - 1, 1), (1, 4095)] {
                let mut expected = vec![7; 3 * BLOCK_SIZE as usize];
                let mut disk = disk_with(&expected);
                let start = offset + inside;
                disk.write_at(start, &vec![1; len]).unwrap();
                expected[start as usize..][..len].fill(1);
                assert!(contents(&disk) == expected, "{len} bytes at {start}");
                assert_eq!(disk.unsaved, BLOCK_SIZE);
            }
        }
    }

    #[test]
    fn a_layer_without_changes_is_not_kept() {
        let mut disk = disk_with(&[7; 8192]);
        for _ in 0..3 {
            disk = Overlay::new(disk.freeze().unwrap(), blank()).unwrap();
        }
        assert!(disk.image.layers.is_empty());
        disk.write_at(0, b"x").unwrap();
        assert_eq!(disk.freeze().unwrap().layers.len(), 1);
    }

    /// Lo que hace un envío a otro proceso.
    fn sent(image: &Image) -> (ImageState, Vec<OwnedFd>) {
        let (state, files) = image.export();
        let state = postcard::from_bytes(&postcard::to_stdvec(&state).unwrap()).unwrap();
        let files = files.iter().map(|file| file.try_clone_to_owned().unwrap());
        (state, files.collect())
    }

    #[test]
    fn frozen_layers_cannot_be_written() {
        let mut disk = disk_with(&[7; 8192]);
        disk.write_at(0, b"x").unwrap();
        let image = disk.freeze().unwrap();
        assert!(image.layers[0].file.write_at(b"y", 0).is_err());
    }

    #[test]
    fn an_image_that_does_not_add_up_is_refused() {
        let base = read_only(&file_with(&[7; 8192])).unwrap();
        let mut disk = Overlay::new(Image::new(base).unwrap(), blank()).unwrap();
        disk.write_at(0, b"x").unwrap();
        let image = disk.freeze().unwrap();
        let (state, files) = sent(&image);
        assert!(Image::import(state, files).is_ok());

        let refused = |change: &dyn Fn(&mut ImageState, &mut Vec<OwnedFd>)| {
            let (mut state, mut files) = sent(&image);
            change(&mut state, &mut files);
            Image::import(state, files).is_err()
        };
        assert!(refused(&|_, files| files.clear()));
        assert!(refused(&|_, files| files.truncate(1)));
        assert!(refused(&|state, _| state.layers.clear()));
        assert!(refused(&|state, _| state.layers[0].clear()));
        assert!(refused(&|state, _| state.layers[0].push(0)));
        // Escribible, de otro tamaño y algo que no es un fichero.
        assert!(refused(&|_, files| files[1] = file_with(&[0; 8192]).into()));
        assert!(refused(&|_, files| {
            files[1] = read_only(&file_with(&[0; 4096])).unwrap().into();
        }));
        assert!(refused(&|_, files| {
            files[0] = File::open("/dev/zero").unwrap().into();
        }));
    }

    #[derive(Clone, Debug)]
    enum Step {
        Write(usize, usize, u8),
        Read(usize, usize),
        /// Congela el disco y saca dos clones, que siguen junto a los demás.
        Fork,
    }

    fn steps() -> impl Strategy<Value = Vec<(prop::sample::Index, Step)>> {
        let range = || (0usize..70_000, 1usize..20_000);
        let step = prop_oneof![
            4 => (range(), any::<u8>()).prop_map(|((offset, len), value)| Step::Write(offset, len, value)),
            2 => range().prop_map(|(offset, len)| Step::Read(offset, len)),
            1 => Just(Step::Fork),
        ];
        prop::collection::vec((any::<prop::sample::Index>(), step), 1..24)
    }

    #[test]
    fn a_state_cannot_bring_layers_without_end() {
        let read = |count: usize| {
            let state = ImageState {
                layers: vec![Vec::new(); count],
            };
            let bytes = postcard::to_stdvec(&state).unwrap();
            postcard::from_bytes::<ImageState>(&bytes).map(|state| state.layers.len())
        };
        assert_eq!(read(MAX_LAYERS), Ok(MAX_LAYERS));
        assert!(read(MAX_LAYERS + 1).is_err());
    }

    proptest! {
        /// Cada disco se comporta como su propio vector de bytes, y la base queda como estaba.
        #[test]
        fn every_clone_behaves_like_its_own_bytes(steps in steps()) {
            let original: Vec<u8> = (0..17 * 4096u32).map(|n| (n / 7) as u8).collect();
            let base = file_with(&original);
            let image = Image::new(read_only(&base).unwrap()).unwrap();
            let mut disks = vec![(Overlay::new(image, blank()).unwrap(), original.clone())];
            for (which, step) in steps {
                let which = which.index(disks.len());
                let limit = |offset: usize, len: usize| {
                    let end = (offset + len).min(original.len());
                    offset.min(end)..end
                };
                let (disk, model) = &mut disks[which];
                match step {
                    Step::Write(offset, len, value) => {
                        let range = limit(offset, len);
                        disk.write_at(range.start as u64, &vec![value; range.len()]).unwrap();
                        model[range].fill(value);
                    }
                    Step::Read(offset, len) => {
                        let range = limit(offset, len);
                        let mut out = vec![0; range.len()];
                        disk.read_at(range.start as u64, &mut out).unwrap();
                        prop_assert_eq!(&out, &model[range]);
                    }
                    Step::Fork => {
                        let (disk, model) = disks.swap_remove(which);
                        // Pasa por otro proceso antes de clonarse.
                        let (state, files) = sent(&disk.freeze().unwrap());
                        let image = Image::import(state, files).unwrap();
                        for _ in 0..2 {
                            let clone = Overlay::new(image.clone(), blank()).unwrap();
                            disks.push((clone, model.clone()));
                        }
                    }
                }
            }
            for (disk, model) in &disks {
                prop_assert_eq!(&contents(disk), model);
            }
            let mut untouched = vec![0; original.len()];
            base.read_exact_at(&mut untouched, 0).unwrap();
            prop_assert_eq!(untouched, original);
        }
    }
}
