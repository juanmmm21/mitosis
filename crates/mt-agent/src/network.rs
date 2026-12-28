//! La red de la máquina, por netlink: las imágenes no traen por qué tener `ip`.

use crate::system::{Context, SetupError};
use mt_protocol::{GATEWAY_ADDRESS, GUEST_ADDRESS, NETWORK_PREFIX};
use rustix::fd::OwnedFd;
use rustix::io::Errno;
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketType, recv, sendto, socket};
use std::fs;
use std::io;
use std::path::Path;

const LOOPBACK_INDEX: u32 = 1;
const CARD_INDEX_FILE: &str = "/sys/class/net/eth0/ifindex";

const NAME_SERVERS: &str = "/etc/resolv.conf";

const HEADER_SIZE: usize = 16;
const KIND_ERROR: u16 = 2;
const KIND_NEW_LINK: u16 = 16;
const KIND_NEW_ADDRESS: u16 = 20;
const KIND_NEW_ROUTE: u16 = 24;
const FLAG_REQUEST: u16 = 1;
const FLAG_ACK: u16 = 4;
const FLAG_CREATE: u16 = 0x400;

const FAMILY_IPV4: u8 = 2;
const LINK_UP: u32 = 1;
const ADDRESS_PEER: u16 = 1;
const ADDRESS_LOCAL: u16 = 2;
const ROUTE_OUTPUT: u16 = 4;
const ROUTE_GATEWAY: u16 = 5;
const ROUTE_TABLE_MAIN: u8 = 254;
const ROUTE_FROM_BOOT: u8 = 3;
const ROUTE_UNICAST: u8 = 1;

/// Activa `lo`, que el kernel deja apagada y muchos tests usan, y configura la tarjeta si la hay. Hace
/// falta `/sys`.
pub fn prepare() -> Result<(), SetupError> {
    let netlink = Netlink::open().context(|| "opening netlink".to_owned())?;
    netlink
        .raise(LOOPBACK_INDEX)
        .context(|| "raising the loopback interface".to_owned())?;
    let index = match fs::read_to_string(CARD_INDEX_FILE) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        read => read
            .and_then(|text| text.trim().parse().map_err(io::Error::other))
            .context(|| format!("reading {CARD_INDEX_FILE}"))?,
    };
    netlink
        .set_address(index)
        .and_then(|()| netlink.raise(index))
        .and_then(|()| netlink.set_gateway(index))
        .context(|| "configuring the network card".to_owned())?;
    set_name_server(Path::new(NAME_SERVERS)).context(|| format!("writing {NAME_SERVERS}"))
}

/// Pregunta los nombres a la puerta de enlace, diga lo que diga la imagen: no hay nadie más. Si traía un
/// enlace, se quita: lo normal es que apunte a algo que aquí no está en marcha.
fn set_name_server(path: &Path) -> io::Result<()> {
    let contents = format!("nameserver {GATEWAY_ADDRESS}\n");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.is_symlink() {
        fs::remove_file(path)?;
    }
    fs::write(path, contents)
}

struct Netlink(OwnedFd);

impl Netlink {
    fn open() -> io::Result<Self> {
        Ok(Self(socket(AddressFamily::NETLINK, SocketType::RAW, None)?))
    }

    fn raise(&self, index: u32) -> io::Result<()> {
        // `ifinfomsg`: familia y tipo, tarjeta, indicadores y cuáles de ellos cambian.
        let body = [0, index, LINK_UP, LINK_UP].map(u32::to_ne_bytes).concat();
        self.request(KIND_NEW_LINK, 0, &body)
    }

    fn set_address(&self, index: u32) -> io::Result<()> {
        // `ifaddrmsg`: familia, prefijo, indicadores, alcance y tarjeta.
        let mut body = vec![FAMILY_IPV4, NETWORK_PREFIX, 0, 0];
        body.extend(index.to_ne_bytes());
        for kind in [ADDRESS_LOCAL, ADDRESS_PEER] {
            body.extend(attribute(kind, GUEST_ADDRESS.octets()));
        }
        self.request(KIND_NEW_ADDRESS, FLAG_CREATE, &body)
    }

    fn set_gateway(&self, index: u32) -> io::Result<()> {
        // `rtmsg`: familia, prefijos de destino y origen, TOS, tabla, quién la pone, alcance, tipo e
        // indicadores. Con prefijo cero vale para cualquier destino.
        let mut body = vec![FAMILY_IPV4, 0, 0, 0];
        body.extend([ROUTE_TABLE_MAIN, ROUTE_FROM_BOOT, 0, ROUTE_UNICAST]);
        body.extend([0; 4]);
        body.extend(attribute(ROUTE_GATEWAY, GATEWAY_ADDRESS.octets()));
        body.extend(attribute(ROUTE_OUTPUT, index.to_ne_bytes()));
        self.request(KIND_NEW_ROUTE, FLAG_CREATE, &body)
    }

    /// Manda una petición y espera a que el kernel diga cómo ha ido.
    fn request(&self, kind: u16, flags: u16, body: &[u8]) -> io::Result<()> {
        let kernel = SocketAddrNetlink::new(0, 0);
        sendto(
            &self.0,
            &message(kind, flags, body),
            SendFlags::empty(),
            &kernel,
        )?;
        let mut reply = [0u8; 256];
        let (len, _) = recv(&self.0, &mut reply[..], RecvFlags::empty())?;
        outcome(reply.get(..len).unwrap_or_default())
    }
}

/// `nlmsghdr` y su contenido, en el orden de bytes de la máquina.
fn message(kind: u16, flags: u16, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(HEADER_SIZE + body.len());
    message.extend(((HEADER_SIZE + body.len()) as u32).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend((FLAG_REQUEST | FLAG_ACK | flags).to_ne_bytes());
    message.extend([0; 8]); // secuencia y puerto
    message.extend(body);
    message
}

/// `rtattr` con un valor de cuatro bytes, que no necesita relleno.
fn attribute(kind: u16, value: [u8; 4]) -> [u8; 8] {
    let [l0, l1] = 8u16.to_ne_bytes();
    let [k0, k1] = kind.to_ne_bytes();
    let [v0, v1, v2, v3] = value;
    [l0, l1, k0, k1, v0, v1, v2, v3]
}

/// Lee la confirmación: otra cabecera y un código de error, 0 si fue bien.
fn outcome(reply: &[u8]) -> io::Result<()> {
    match (reply.get(4..6), reply.get(HEADER_SIZE..HEADER_SIZE + 4)) {
        (Some(&[k0, k1]), Some(&[c0, c1, c2, c3]))
            if u16::from_ne_bytes([k0, k1]) == KIND_ERROR =>
        {
            match i32::from_ne_bytes([c0, c1, c2, c3]) {
                0 => Ok(()),
                code => Err(io::Error::from_raw_os_error(code.saturating_neg())),
            }
        }
        _ => Err(Errno::PROTO.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatever_the_image_brought_the_gateway_is_asked() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("etc/resolv.conf");
        let elsewhere = folder.path().join("stub");
        let check = || {
            set_name_server(&path).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "nameserver 10.0.2.1\n");
            assert!(!path.is_symlink());
        };
        check();
        fs::write(
            &path,
            "nameserver 9.9.9.9\noptions timeout:30\nsearch lan\n",
        )
        .unwrap();
        check();
        fs::remove_file(&path).unwrap();
        fs::write(&elsewhere, "kept").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        check();
        assert_eq!(fs::read(&elsewhere).unwrap(), b"kept");
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn requests_have_the_shape_of_the_kernel() {
        // Largo, clase, indicadores (petición, con respuesta y lo añadido), secuencia, puerto y contenido.
        let expected = [19, 0, 0, 0, 20, 0, 5, 4, 0, 0, 0, 0, 0, 0, 0, 0, 7, 8, 9];
        assert_eq!(message(KIND_NEW_ADDRESS, FLAG_CREATE, &[7, 8, 9]), expected);
        assert_eq!(attribute(5, [10, 0, 2, 1]), [8, 0, 5, 0, 10, 0, 2, 1]);
    }

    #[test]
    fn the_answer_of_the_kernel_is_understood() {
        let reply = |kind: u16, code: i32| {
            let mut reply = message(kind, 0, &code.to_ne_bytes());
            reply.extend([0; 16]);
            outcome(&reply).map_err(|error| error.raw_os_error())
        };
        assert_eq!(reply(KIND_ERROR, 0), Ok(()));
        assert_eq!(reply(KIND_ERROR, -17), Err(Some(17)));
        assert!(reply(KIND_NEW_LINK, 0).is_err());
        assert!(outcome(&[]).is_err());
    }
}
