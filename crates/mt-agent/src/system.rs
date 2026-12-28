//! Lo que hace falta para que un sistema corriente funcione: su raíz, `/dev`, `/proc`, identidad y red.

use crate::{identity, network};
use rustix::mount::{MountFlags, mount, mount_move};
use rustix::process::{chdir, chroot};
use std::ffi::CStr;
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;

const ROOT_DEVICE: &str = "/dev/vda";
const NEW_ROOT: &str = "/newroot";
const HOSTS_FILE: &str = "/etc/hosts";
const HOSTS: &str = "127.0.0.1 localhost\n::1 localhost\n";

#[derive(Debug, thiserror::Error)]
#[error("{action}: {source}")]
pub struct SetupError {
    action: String,
    #[source]
    source: io::Error,
}

pub trait Context<T> {
    fn context(self, action: impl FnOnce() -> String) -> Result<T, SetupError>;
}

impl<T, E: Into<io::Error>> Context<T> for Result<T, E> {
    fn context(self, action: impl FnOnce() -> String) -> Result<T, SetupError> {
        self.map_err(|source| SetupError {
            action: action(),
            source: source.into(),
        })
    }
}

/// Monta el sistema y, si hay disco, pasa a tenerlo como raíz. Devuelve si lo había.
pub fn prepare() -> Result<bool, SetupError> {
    mount_at("devtmpfs", "/dev", MountFlags::NOSUID, None)?;
    let has_disk = Path::new(ROOT_DEVICE).exists();
    if has_disk {
        switch_root()?;
        mount_at("devtmpfs", "/dev", MountFlags::NOSUID, None)?;
    }

    let locked = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    let shared = MountFlags::NOSUID | MountFlags::NODEV;
    mount_at("proc", "/proc", locked, None)?;
    mount_at("sysfs", "/sys", locked, None)?;
    mount_at("tmpfs", "/run", shared, Some(c"mode=755"))?;
    mount_at("tmpfs", "/dev/shm", shared, Some(c"mode=1777"))?;
    let terminals = Some(c"ptmxmode=666,mode=620,gid=5");
    mount_at(
        "devpts",
        "/dev/pts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        terminals,
    )?;
    for (name, target) in [
        ("fd", ""),
        ("stdin", "/0"),
        ("stdout", "/1"),
        ("stderr", "/2"),
    ] {
        let link = format!("/dev/{name}");
        symlink(format!("/proc/self/fd{target}"), &link).context(|| format!("creating {link}"))?;
    }

    if has_disk {
        ensure_hosts(Path::new(HOSTS_FILE))?;
    }
    identity::prepare()?;
    network::prepare()?;
    Ok(has_disk)
}

fn mount_at(
    kind: &str,
    target: &str,
    flags: MountFlags,
    options: Option<&CStr>,
) -> Result<(), SetupError> {
    std::fs::create_dir_all(target).context(|| format!("creating {target}"))?;
    mount(kind, target, kind, flags, options).context(|| format!("mounting {target}"))
}

/// Cambia la raíz del initramfs por la del disco. `pivot_root` no sirve: el kernel no deja
/// desmontar el initramfs, así que el disco se monta encima.
fn switch_root() -> Result<(), SetupError> {
    std::fs::create_dir_all(NEW_ROOT).context(|| format!("creating {NEW_ROOT}"))?;
    mount(ROOT_DEVICE, NEW_ROOT, "ext4", MountFlags::NOATIME, None)
        .context(|| format!("mounting {ROOT_DEVICE}"))?;
    chdir(NEW_ROOT)
        .and_then(|()| mount_move(".", "/"))
        .and_then(|()| chroot("."))
        .and_then(|()| chdir("/"))
        .context(|| "switching to the disk's root".to_owned())
}

/// Las imágenes que salen de Docker traen `/etc/hosts` vacío: lo pone Docker al arrancar.
fn ensure_hosts(path: &Path) -> Result<(), SetupError> {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
        return Ok(());
    }
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, HOSTS))
        .context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_filled_in_only_if_there_are_none() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("etc/hosts");
        let read = || std::fs::read_to_string(&path).unwrap();
        ensure_hosts(&path).unwrap();
        assert_eq!(read(), HOSTS, "there was no file");
        std::fs::write(&path, "").unwrap();
        ensure_hosts(&path).unwrap();
        assert_eq!(read(), HOSTS, "it was empty");
        std::fs::write(&path, "10.0.0.1 mine\n").unwrap();
        ensure_hosts(&path).unwrap();
        assert_eq!(read(), "10.0.0.1 mine\n");
    }
}
