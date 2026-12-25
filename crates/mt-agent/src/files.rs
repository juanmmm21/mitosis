use crate::server::RequestError;
use mt_protocol::{CHUNK_SIZE, FromGuest, ProtocolError, ToGuest, read_message, write_message};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub fn read(mut stream: impl Write, path: &[u8]) -> Result<(), RequestError> {
    let path = Path::new(OsStr::from_bytes(path));
    let refused = |error: &io::Error| RequestError::refused(&path.display().to_string(), error);
    let mut file = File::open(path).map_err(|error| refused(&error))?;
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(write_message(&mut stream, &FromGuest::Done)?),
            Ok(count) => {
                write_message(&mut stream, &FromGuest::Data(buffer[..count].to_vec()))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(refused(&error)),
        }
    }
}

/// Los de un fichero nuevo si nadie dice otra cosa.
const NEW_FILE_MODE: u32 = 0o644;

/// Escribe en un fichero aparte y lo pone en su sitio al final: un envío cortado no deja medio.
pub fn write(
    mut stream: impl Read + Write,
    path: &[u8],
    mode: Option<u32>,
) -> Result<(), RequestError> {
    let path = Path::new(OsStr::from_bytes(path));
    // Por un enlace se escribe en el fichero al que lleva; si no, se cambiaría el enlace por un fichero.
    let target = fs::canonicalize(path);
    let path = target.as_deref().unwrap_or(path);
    let mode = mode.unwrap_or_else(|| {
        fs::metadata(path).map_or(NEW_FILE_MODE, |metadata| metadata.permissions().mode())
    });
    let refused = |error: &io::Error| RequestError::refused(&path.display().to_string(), error);
    let temporary = temporary_name(path)
        .ok_or_else(|| RequestError::Refused(format!("{}: not a file name", path.display())))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| refused(&error))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| refused(&error))?;
    let result = receive(&mut stream, &mut file, &refused).and_then(|()| {
        file.set_permissions(Permissions::from_mode(mode & 0o7777))
            .and_then(|()| fs::rename(&temporary, path))
            .map_err(|error| refused(&error))
    });
    if let Err(error) = result {
        // El fallo que importa es el primero; si tampoco se deja borrar, no cambia nada.
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(write_message(&mut stream, &FromGuest::Done)?)
}

fn receive(
    stream: &mut impl Read,
    file: &mut File,
    refused: &impl Fn(&io::Error) -> RequestError,
) -> Result<(), RequestError> {
    loop {
        match read_message(stream)? {
            Some(ToGuest::Input(data)) => file.write_all(&data).map_err(|error| refused(&error))?,
            Some(ToGuest::InputEnd) => return Ok(()),
            Some(_) => return Err(RequestError::Refused("expected file contents".to_owned())),
            None => {
                let error = io::Error::from(io::ErrorKind::UnexpectedEof);
                return Err(ProtocolError::Io(error).into());
            }
        }
    }
}

/// Nombre libre en la misma carpeta, para que ponerlo en su sitio sea un simple cambio de nombre.
fn temporary_name(path: &Path) -> Option<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut name = OsString::from(".");
    name.push(path.file_name()?);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}-{unique}", std::process::id()));
    Some(path.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn send(messages: &[ToGuest], path: &Path) -> Result<(), RequestError> {
        send_with(messages, path, Some(0o750))
    }

    fn send_with(messages: &[ToGuest], path: &Path, mode: Option<u32>) -> Result<(), RequestError> {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        for message in messages {
            write_message(&mut theirs, message).unwrap();
        }
        theirs.shutdown(std::net::Shutdown::Write).unwrap();
        write(ours, path.as_os_str().as_bytes(), mode)
    }

    #[test]
    fn a_file_appears_whole_or_not_at_all() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("new/deep/file");
        assert!(send(&[ToGuest::Input(b"half".to_vec())], &path).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 0);

        let whole = [ToGuest::Input(b"whole".to_vec()), ToGuest::InputEnd];
        send(&whole, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"whole");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o750);

        let mut raw = Vec::new();
        read(&mut raw, path.as_os_str().as_bytes()).unwrap();
        let mut input = &raw[..];
        let data = read_message::<FromGuest>(&mut input).unwrap();
        assert_eq!(data, Some(FromGuest::Data(b"whole".to_vec())));
    }

    #[test]
    fn rewriting_keeps_the_permissions_and_the_links() {
        let folder = tempfile::tempdir().unwrap();
        let (script, link) = (folder.path().join("script"), folder.path().join("link"));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let contents = |text: &str| [ToGuest::Input(text.into()), ToGuest::InputEnd];
        send_with(&contents("one"), &script, None).unwrap();
        assert_eq!(mode(&script), NEW_FILE_MODE);
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("script", &link).unwrap();
        send_with(&contents("two"), &link, None).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&script).unwrap(), b"two");
        assert_eq!(mode(&script), 0o755);
    }

    #[test]
    fn impossible_paths_are_refused() {
        for path in ["/", "/proc/nope/file"] {
            let result = send(&[ToGuest::InputEnd], Path::new(path));
            assert!(matches!(result, Err(RequestError::Refused(_))), "{path}");
        }
        let result = read(Vec::new(), b"/does/not/exist");
        assert!(matches!(result, Err(RequestError::Refused(_))));
    }
}
