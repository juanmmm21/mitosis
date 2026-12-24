use crate::wire::{Contents, Message, ProtocolError, put_bytes, put_list};

/// Programa que hay que ejecutar. Son bytes y no texto porque en Linux una ruta o un argumento puede
/// no ser UTF-8.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// Programa y argumentos. El programa se busca en el `PATH` del invitado.
    pub arguments: Vec<Vec<u8>>,
    /// Variables que se añaden al entorno del agente, como `NOMBRE=valor`.
    pub environment: Vec<Vec<u8>>,
    /// Carpeta de trabajo; vacía, la del usuario.
    pub directory: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToGuest {
    /// Ejecutar. Después van [`ToGuest::Input`] y [`ToGuest::InputEnd`]. Si se corta la conexión, el
    /// agente mata lo que haya lanzado.
    Run(Command),
    Input(Vec<u8>),
    InputEnd,
    /// Leer un fichero: llega en trozos de [`FromGuest::Data`] y acaba con [`FromGuest::Done`].
    ReadFile {
        path: Vec<u8>,
    },
    /// Escribir un fichero con lo que venga en [`ToGuest::Input`] hasta [`ToGuest::InputEnd`].
    WriteFile {
        path: Vec<u8>,
        mode: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    Code(u8),
    Signal(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FromGuest {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited(ExitStatus),
    Data(Vec<u8>),
    Done,
    /// La petición no se pudo cumplir; el texto lo escribe el invitado y no es de fiar.
    Failed(String),
}

impl Message for ToGuest {
    fn encode(&self, out: &mut Vec<u8>) -> u8 {
        match self {
            Self::Run(command) => {
                put_list(out, &command.arguments);
                put_list(out, &command.environment);
                put_bytes(out, &command.directory);
                1
            }
            Self::Input(data) => {
                out.extend_from_slice(data);
                2
            }
            Self::InputEnd => 3,
            Self::ReadFile { path } => {
                put_bytes(out, path);
                4
            }
            Self::WriteFile { path, mode } => {
                put_bytes(out, path);
                out.extend_from_slice(&mode.to_le_bytes());
                5
            }
        }
    }

    fn decode(kind: u8, contents: &mut Contents<'_>) -> Result<Self, ProtocolError> {
        Ok(match kind {
            1 => Self::Run(Command {
                arguments: contents.list()?,
                environment: contents.list()?,
                directory: contents.bytes()?,
            }),
            2 => Self::Input(contents.rest()),
            3 => Self::InputEnd,
            4 => Self::ReadFile {
                path: contents.bytes()?,
            },
            5 => Self::WriteFile {
                path: contents.bytes()?,
                mode: contents.u32()?,
            },
            _ => return Err(ProtocolError::UnknownType(kind)),
        })
    }
}

impl Message for FromGuest {
    fn encode(&self, out: &mut Vec<u8>) -> u8 {
        match self {
            Self::Stdout(data) => {
                out.extend_from_slice(data);
                1
            }
            Self::Stderr(data) => {
                out.extend_from_slice(data);
                2
            }
            Self::Exited(status) => {
                out.extend_from_slice(&match status {
                    ExitStatus::Code(code) => [0, *code],
                    ExitStatus::Signal(signal) => [1, *signal],
                });
                3
            }
            Self::Data(data) => {
                out.extend_from_slice(data);
                4
            }
            Self::Done => 5,
            Self::Failed(reason) => {
                out.extend_from_slice(reason.as_bytes());
                6
            }
        }
    }

    fn decode(kind: u8, contents: &mut Contents<'_>) -> Result<Self, ProtocolError> {
        Ok(match kind {
            1 => Self::Stdout(contents.rest()),
            2 => Self::Stderr(contents.rest()),
            3 => Self::Exited(match contents.rest()[..] {
                [0, code] => ExitStatus::Code(code),
                [1, signal] => ExitStatus::Signal(signal),
                _ => return Err(ProtocolError::Malformed),
            }),
            4 => Self::Data(contents.rest()),
            5 => Self::Done,
            6 => Self::Failed(String::from_utf8_lossy(&contents.rest()).into_owned()),
            _ => return Err(ProtocolError::UnknownType(kind)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{MAX_MESSAGE, read_message, write_message};
    use proptest::prelude::*;

    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(any::<u8>(), 0..40)
    }

    fn list() -> impl Strategy<Value = Vec<Vec<u8>>> {
        prop::collection::vec(bytes(), 0..5)
    }

    fn to_guest() -> impl Strategy<Value = ToGuest> {
        prop_oneof![
            (list(), list(), bytes()).prop_map(|(arguments, environment, directory)| {
                ToGuest::Run(Command {
                    arguments,
                    environment,
                    directory,
                })
            }),
            bytes().prop_map(ToGuest::Input),
            Just(ToGuest::InputEnd),
            bytes().prop_map(|path| ToGuest::ReadFile { path }),
            (bytes(), any::<u32>()).prop_map(|(path, mode)| ToGuest::WriteFile { path, mode }),
        ]
    }

    fn from_guest() -> impl Strategy<Value = FromGuest> {
        prop_oneof![
            bytes().prop_map(FromGuest::Stdout),
            bytes().prop_map(FromGuest::Stderr),
            any::<u8>().prop_map(|code| FromGuest::Exited(ExitStatus::Code(code))),
            any::<u8>().prop_map(|signal| FromGuest::Exited(ExitStatus::Signal(signal))),
            bytes().prop_map(FromGuest::Data),
            Just(FromGuest::Done),
            ".*".prop_map(FromGuest::Failed),
        ]
    }

    #[test]
    fn oversized_messages_are_refused_before_allocating() {
        let mut raw: &[u8] = &[2, 0xff, 0xff, 0xff, 0xff];
        let result = read_message::<ToGuest>(&mut raw);
        assert!(matches!(result, Err(ProtocolError::TooLarge(_))));
        let large = ToGuest::Input(vec![0; MAX_MESSAGE + 1]);
        assert!(write_message(&mut Vec::new(), &large).is_err());
    }

    proptest! {
        #[test]
        fn messages_survive_the_round_trip(
            sent in prop::collection::vec(to_guest(), 0..5),
            answered in prop::collection::vec(from_guest(), 0..5),
        ) {
            let mut raw = Vec::new();
            for message in &sent { write_message(&mut raw, message).unwrap(); }
            let mut input = &raw[..];
            for message in &sent {
                let read = read_message::<ToGuest>(&mut input).unwrap();
                prop_assert_eq!(read.as_ref(), Some(message));
            }
            prop_assert!(read_message::<ToGuest>(&mut input).unwrap().is_none());

            let mut raw = Vec::new();
            for message in &answered { write_message(&mut raw, message).unwrap(); }
            let mut input = &raw[..];
            for message in &answered {
                let read = read_message::<FromGuest>(&mut input).unwrap();
                prop_assert_eq!(read.as_ref(), Some(message));
            }
        }

        #[test]
        fn garbage_is_an_error_and_nothing_else(
            kind in 0u8..8, contents in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut raw = vec![kind];
            raw.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            raw.extend(contents);
            let _ = read_message::<ToGuest>(&mut &raw[..]);
            let _ = read_message::<FromGuest>(&mut &raw[..]);
        }
    }
}
