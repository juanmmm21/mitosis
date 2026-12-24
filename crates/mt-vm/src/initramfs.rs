use crate::error::{Error, Result};

const DIRECTORY: u32 = 0o040_755;
const EXECUTABLE: u32 = 0o100_755;
const CHARACTER_DEVICE: u32 = 0o020_600;

/// Archivo cpio «newc», el formato que Linux desempaqueta como primera raíz.
#[derive(Clone, Debug, Default)]
pub struct Initramfs {
    archive: Vec<u8>,
    entries: u32,
}

impl Initramfs {
    /// Raíz con un `/init` y la consola. El kernel abre `/dev/console` antes de que `init` pueda
    /// montar nada, así que sin ese nodo arrancaría sin entrada ni salida.
    pub fn with_init(init: &[u8]) -> Result<Self> {
        let mut root = Self::default();
        root.push("dev", DIRECTORY, (0, 0), &[])?;
        root.push("dev/console", CHARACTER_DEVICE, (5, 1), &[])?;
        for directory in ["proc", "sys"] {
            root.push(directory, DIRECTORY, (0, 0), &[])?;
        }
        root.push("init", EXECUTABLE, (0, 0), init)?;
        Ok(root)
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        self.push("TRAILER!!!", 0, (0, 0), &[])?;
        Ok(self.archive)
    }

    fn push(&mut self, path: &str, mode: u32, device: (u32, u32), data: &[u8]) -> Result<()> {
        let size = u32::try_from(data.len()).map_err(|_| Error::InitramfsFile(data.len()))?;
        self.entries += 1;
        let fields = [
            self.entries,
            mode,
            0,
            0,
            1,
            0,
            size,
            0,
            0,
            device.0,
            device.1,
            path.len() as u32 + 1,
            0,
        ];
        self.archive.extend_from_slice(b"070701");
        for field in fields {
            self.archive
                .extend_from_slice(format!("{field:08x}").as_bytes());
        }
        self.archive.extend_from_slice(path.as_bytes());
        self.archive.push(0);
        self.align();
        self.archive.extend_from_slice(data);
        self.align();
        Ok(())
    }

    fn align(&mut self) {
        self.archive
            .resize(self.archive.len().next_multiple_of(4), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[test]
    fn gnu_cpio_understands_the_archive() {
        let archive = Initramfs::with_init(b"#!odd").unwrap().finish().unwrap();
        assert!(archive.len().is_multiple_of(4));
        let mut cpio = Command::new("cpio")
            .args(["-itv", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        cpio.stdin.take().unwrap().write_all(&archive).unwrap();
        let output = cpio.wait_with_output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        assert!(listing.contains("5,   1"), "{listing}");
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("-rwxr-xr-x") && line.ends_with(" init"))
        );
    }
}
