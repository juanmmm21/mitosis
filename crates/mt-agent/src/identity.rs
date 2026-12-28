//! Lo que distingue a esta máquina de sus clones: nombre, identificadores, azar y hora.
//!
//! Los identificadores son ficheros de `/run` montados encima de los de verdad. Así un clon los cambia
//! sin escribir en su disco, y también el del arranque, que el kernel no deja cambiar.

use crate::system::{Context, SetupError};
use mt_kvm::random::reseed;
use mt_protocol::Renewal;
use rustix::mount::mount_bind;
use rustix::system::sethostname;
use rustix::time::{ClockId, Timespec, clock_settime};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const FOLDER: &str = "/run/mitosis";
/// El de la instalación: 32 cifras hexadecimales.
const MACHINE_ID: &str = "/run/mitosis/machine-id";
const PUBLIC_MACHINE_ID: &str = "/etc/machine-id";
/// El del arranque, con forma de UUID.
const BOOT_ID: &str = "/run/mitosis/boot-id";
const PUBLIC_BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
/// Un UUID nuevo cada vez que se lee.
const NEW_UUID: &str = "/proc/sys/kernel/random/uuid";

/// Da identidad a una máquina que arranca. Hacen falta `/proc` y `/run`.
pub fn prepare() -> Result<(), SetupError> {
    fs::create_dir_all(FOLDER).context(|| format!("creating {FOLDER}"))?;
    let boot_id = read(PUBLIC_BOOT_ID)?;
    overwrite(BOOT_ID, &boot_id)?;
    overwrite(MACHINE_ID, &new_machine_id()?)?;
    ensure_file(Path::new(PUBLIC_MACHINE_ID))
        .context(|| format!("creating {PUBLIC_MACHINE_ID}"))?;
    for (source, target) in [(BOOT_ID, PUBLIC_BOOT_ID), (MACHINE_ID, PUBLIC_MACHINE_ID)] {
        fs::set_permissions(source, Permissions::from_mode(0o444))
            .context(|| format!("protecting {source}"))?;
        mount_bind(source, target).context(|| format!("mounting {target}"))?;
    }
    set_host_name("mitosis")
}

/// Separa a un clon de los demás. El azar va primero: de él salen los identificadores.
pub fn renew(renewal: &Renewal) -> Result<(), SetupError> {
    File::open("/dev/urandom")
        .and_then(|device| reseed(&device, &renewal.entropy).map_err(io::Error::other))
        .context(|| "reseeding the random generator".to_owned())?;

    let now = i64::try_from(renewal.time.as_secs())
        .map_err(io::Error::other)
        .context(|| "reading the time".to_owned())?;
    let now = Timespec {
        tv_sec: now,
        tv_nsec: renewal.time.subsec_nanos().into(),
    };
    clock_settime(ClockId::Realtime, now).context(|| "setting the time".to_owned())?;

    let machine_id = new_machine_id()?;
    overwrite(MACHINE_ID, &machine_id)?;
    overwrite(BOOT_ID, &read(NEW_UUID)?)?;
    let short: String = machine_id.chars().take(8).collect();
    set_host_name(&format!("mitosis-{short}"))
}

fn new_machine_id() -> Result<String, SetupError> {
    Ok(read(NEW_UUID)?.replace('-', ""))
}

fn read(path: &str) -> Result<String, SetupError> {
    fs::read_to_string(path).context(|| format!("reading {path}"))
}

/// Sin vaciar el fichero antes: siempre mide lo mismo, y quien lo lea a la vez no lo ve vacío. Tampoco
/// vale sustituirlo por otro, porque lo montado seguiría siendo el viejo.
fn overwrite(path: &str, contents: &str) -> Result<(), SetupError> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .context(|| format!("writing {path}"))
}

/// Deja en `path` un fichero normal sobre el que montar. Las imágenes pueden no traerlo, o traer un
/// enlace a algo que no existe.
fn ensure_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => return Ok(()),
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    File::create_new(path).map(drop)
}

fn set_host_name(name: &str) -> Result<(), SetupError> {
    sethostname(name.as_bytes()).context(|| "setting the host name".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn an_identifier_changes_without_changing_its_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("id");
        let path = path.to_str().unwrap();
        overwrite(path, "one").unwrap();
        // Lo montado sigue siendo este fichero, no el que haya ahora con su nombre.
        let mut mounted = File::open(path).unwrap();
        overwrite(path, "two").unwrap();
        assert_eq!(io::read_to_string(&mut mounted).unwrap(), "two");
        assert_eq!(read(path).unwrap(), "two");
    }

    #[test]
    fn every_machine_gets_another_identifier() {
        let [one, other] = [(); 2].map(|()| new_machine_id().unwrap());
        assert_ne!(one, other);
        let digits = one.trim_end();
        assert_eq!(digits.len(), 32);
        assert!(digits.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn there_is_always_a_file_to_mount_on() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("etc/machine-id");
        ensure_file(&path).unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().is_file());

        fs::write(&path, "kept").unwrap();
        ensure_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"kept");

        fs::remove_file(&path).unwrap();
        symlink("/no/such/file", &path).unwrap();
        ensure_file(&path).unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
    }
}
