//! Lo que hace falta para que un sistema corriente funcione: su raíz, `/dev`, `/proc` y red local.

use rustix::io::Errno;
use rustix::mount::{MountFlags, mount, mount_move};
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketType, recv, sendto, socket};
use rustix::process::{chdir, chroot};
use std::ffi::CStr;
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;

const ROOT_DEVICE: &str = "/dev/vda";
const NEW_ROOT: &str = "/newroot";
const HOSTS: &str = "127.0.0.1 localhost\n::1 localhost\n";

#[derive(Debug, thiserror::Error)]
#[error("{action}: {source}")]
pub struct SetupError {
    action: String,
    #[source]
    source: io::Error,
}

trait Context<T> {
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
        ensure_hosts()?;
    }
    rustix::system::sethostname(b"mitosis").context(|| "setting the host name".to_owned())?;
    raise_loopback().context(|| "raising the loopback interface".to_owned())?;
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
fn ensure_hosts() -> Result<(), SetupError> {
    let path = Path::new("/etc/hosts");
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
        return Ok(());
    }
    std::fs::create_dir_all("/etc")
        .and_then(|()| std::fs::write(path, HOSTS))
        .context(|| "writing /etc/hosts".to_owned())
}

/// Activa `lo`. Muchos tests abren puertos en 127.0.0.1, y el kernel la deja apagada.
fn raise_loopback() -> io::Result<()> {
    const NEW_LINK: u16 = 16;
    const ERROR: u16 = 2;
    const REQUEST_WITH_ACK: u16 = 1 | 4;
    const LOOPBACK_INDEX: i32 = 1;
    const UP: u32 = 1;

    // `nlmsghdr` seguida de `ifinfomsg`, en el orden de bytes de la máquina.
    let mut message = Vec::with_capacity(32);
    message.extend_from_slice(&32u32.to_ne_bytes());
    message.extend_from_slice(&NEW_LINK.to_ne_bytes());
    message.extend_from_slice(&REQUEST_WITH_ACK.to_ne_bytes());
    message.extend_from_slice(&[0; 8]); // secuencia y puerto
    message.extend_from_slice(&[0; 4]); // familia y tipo
    message.extend_from_slice(&LOOPBACK_INDEX.to_ne_bytes());
    message.extend_from_slice(&UP.to_ne_bytes());
    message.extend_from_slice(&UP.to_ne_bytes()); // qué bits cambian

    let socket = socket(AddressFamily::NETLINK, SocketType::RAW, None)?;
    let kernel = SocketAddrNetlink::new(0, 0);
    sendto(&socket, &message, SendFlags::empty(), &kernel)?;
    let mut reply = [0u8; 256];
    let (len, _) = recv(&socket, &mut reply[..], RecvFlags::empty())?;

    // La respuesta es otra cabecera de 16 bytes y un código de error, 0 si fue bien.
    let reply = reply.get(..len).unwrap_or_default();
    match (reply.get(4..6), reply.get(16..20)) {
        (Some(&[k0, k1]), Some(&[c0, c1, c2, c3])) if u16::from_ne_bytes([k0, k1]) == ERROR => {
            match i32::from_ne_bytes([c0, c1, c2, c3]) {
                0 => Ok(()),
                code => Err(io::Error::from_raw_os_error(-code)),
            }
        }
        _ => Err(Errno::PROTO.into()),
    }
}
