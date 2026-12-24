//! Máquinas con nombre: cada una es un socket en una carpeta que solo puede abrir su dueño.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum NameError {
    #[error("a machine name is 1 to 32 letters, digits, '-' or '_'")]
    Invalid,
    #[error("XDG_RUNTIME_DIR is not set, so there is no private place for named machines")]
    NoRuntimeDirectory,
    #[error("there is already a machine called {0}")]
    Taken(String),
    #[error("there is no machine called {0}")]
    Unknown(String),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// Carpeta con los sockets de las máquinas del usuario.
#[derive(Clone, Debug)]
pub struct Names {
    directory: PathBuf,
}

/// Nombre en uso; al soltarlo queda libre.
#[derive(Debug)]
pub struct Reservation {
    path: PathBuf,
}

impl Names {
    pub fn of_user() -> Result<Self, NameError> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty());
        let runtime = PathBuf::from(runtime.ok_or(NameError::NoRuntimeDirectory)?);
        Ok(Self::at(&runtime.join("mitosis")))
    }

    fn at(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    pub fn reserve(&self, name: &str) -> Result<(UnixListener, Reservation), NameError> {
        let path = self.path(name)?;
        let io_error = |source| NameError::Io {
            path: path.clone(),
            source,
        };
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)
            .map_err(io_error)?;
        let listener = match UnixListener::bind(&path) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                // Si nadie contesta, es de una máquina que murió sin recoger.
                if UnixStream::connect(&path).is_ok() {
                    return Err(NameError::Taken(name.to_owned()));
                }
                fs::remove_file(&path).map_err(io_error)?;
                UnixListener::bind(&path)
            }
            other => other,
        }
        .map_err(io_error)?;
        Ok((listener, Reservation { path }))
    }

    pub fn connect(&self, name: &str) -> Result<UnixStream, NameError> {
        let path = self.path(name)?;
        UnixStream::connect(&path).map_err(|source| match source.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                NameError::Unknown(name.to_owned())
            }
            _ => NameError::Io { path, source },
        })
    }

    fn path(&self, name: &str) -> Result<PathBuf, NameError> {
        let valid = (1..=32).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if valid {
            Ok(self.directory.join(format!("{name}.sock")))
        } else {
            Err(NameError::Invalid)
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Si queda, el siguiente que pida el nombre verá que no contesta nadie.
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_name_belongs_to_one_machine_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let names = Names::at(&folder.path().join("mitosis"));
        assert!(matches!(names.connect("one"), Err(NameError::Unknown(_))));
        let (listener, reservation) = names.reserve("one").unwrap();
        let mode = fs::metadata(&names.directory).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(names.connect("one").is_ok());
        assert!(matches!(names.reserve("one"), Err(NameError::Taken(_))));

        // Como si el proceso hubiera muerto: el fichero sigue, pero nadie escucha.
        drop(listener);
        std::mem::forget(reservation);
        assert!(matches!(names.connect("one"), Err(NameError::Unknown(_))));
        let (_listener, reservation) = names.reserve("one").unwrap();
        drop(reservation);
        assert_eq!(fs::read_dir(&names.directory).unwrap().count(), 0);
    }

    #[test]
    fn names_cannot_leave_the_directory() {
        let names = Names::at(Path::new("/nowhere"));
        for name in ["", "../x", "a/b", "a b", &"x".repeat(33)] {
            assert!(matches!(names.connect(name), Err(NameError::Invalid)));
        }
    }
}
