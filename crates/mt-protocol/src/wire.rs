use std::io::{self, Read, Write};

/// Tope del contenido de un mensaje: lo que cabe en la línea de órdenes de un proceso y algo más.
pub const MAX_MESSAGE: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("message of {0} bytes is too large")]
    TooLarge(usize),
    #[error("unknown message type {0}")]
    UnknownType(u8),
    #[error("message contents do not match its type")]
    Malformed,
}

/// Mensaje que se sabe escribir y leer.
pub trait Message: Sized {
    fn encode(&self, out: &mut Vec<u8>) -> u8;
    fn decode(kind: u8, contents: &mut Contents<'_>) -> Result<Self, ProtocolError>;
}

pub fn write_message<M: Message>(
    output: &mut impl Write,
    message: &M,
) -> Result<(), ProtocolError> {
    // La cabecera va por delante en el mismo búfer para mandarlo todo de una vez.
    let mut raw = vec![0; 5];
    raw[0] = message.encode(&mut raw);
    let len = raw.len() - 5;
    if len > MAX_MESSAGE {
        return Err(ProtocolError::TooLarge(len));
    }
    raw[1..5].copy_from_slice(&(len as u32).to_le_bytes());
    output.write_all(&raw)?;
    Ok(output.flush()?)
}

/// Lee un mensaje entero. `None` si el otro lado cerró entre mensajes.
pub fn read_message<M: Message>(input: &mut impl Read) -> Result<Option<M>, ProtocolError> {
    let mut kind = [0];
    loop {
        match input.read(&mut kind) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(ProtocolError::TooLarge(len));
    }
    let mut raw = vec![0; len];
    input.read_exact(&mut raw)?;
    let mut contents = Contents(&raw);
    let message = M::decode(kind[0], &mut contents)?;
    if contents.0.is_empty() {
        Ok(Some(message))
    } else {
        Err(ProtocolError::Malformed)
    }
}

/// Lo que queda por leer de un mensaje.
#[derive(Debug)]
pub struct Contents<'a>(&'a [u8]);

impl Contents<'_> {
    pub(crate) fn u32(&mut self) -> Result<u32, ProtocolError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtocolError> {
        let (value, rest) = self.0.split_first_chunk().ok_or(ProtocolError::Malformed)?;
        self.0 = rest;
        Ok(*value)
    }

    pub(crate) fn bytes(&mut self) -> Result<Vec<u8>, ProtocolError> {
        let len = self.u32()? as usize;
        let (value, rest) = self
            .0
            .split_at_checked(len)
            .ok_or(ProtocolError::Malformed)?;
        self.0 = rest;
        Ok(value.to_vec())
    }

    pub(crate) fn text(&mut self) -> Result<String, ProtocolError> {
        String::from_utf8(self.bytes()?).map_err(|_| ProtocolError::Malformed)
    }

    pub(crate) fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0).to_vec()
    }

    pub(crate) fn list(&mut self) -> Result<Vec<Vec<u8>>, ProtocolError> {
        // Sin reservar por adelantado: el número lo dice el otro lado.
        let count = self.u32()?;
        (0..count).map(|_| self.bytes()).collect()
    }
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    // Con más de 4 GiB el mensaje ya se rechaza por tamaño.
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

pub(crate) fn put_list(out: &mut Vec<u8>, items: &[Vec<u8>]) {
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        put_bytes(out, item);
    }
}
