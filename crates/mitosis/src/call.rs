//! Un trabajo con el agente de una máquina que se puede cortar a medias.

use mt_protocol::{Client, ClientError};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// Un modelo escribe para bash, pero una imagen mínima puede no traerlo.
const SHELL: &str = r#"command -v bash >/dev/null && exec bash -c "$1"; exec sh -c "$1""#;

/// Los argumentos para ejecutar `script` con el mejor shell que haya dentro.
pub fn shell(script: &str) -> Vec<Vec<u8>> {
    ["sh", "-c", SHELL, "sh", script].map(Into::into).to_vec()
}

/// Una llamada en marcha, que se puede cortar desde otro hilo. Al cortar la conexión, el agente de dentro
/// mata lo que hubiera lanzado.
#[derive(Debug, Default)]
pub struct Call {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    stream: Option<UnixStream>,
    stopped: Option<Stop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    TimedOut(Duration),
}

impl Call {
    /// Corta lo que esté haciendo y lo que intente después. Cuenta el primer motivo.
    pub fn stop(&self, reason: Stop) {
        let mut state = self.lock();
        state.stopped.get_or_insert(reason);
        if let Some(stream) = &state.stream {
            // Si ya se había cortado sola, no queda nada que cortar.
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn stopped(&self) -> Option<Stop> {
        self.lock().stopped
    }

    pub fn connected(&self, stream: UnixStream) -> Result<Client, ClientError> {
        let copy = stream.try_clone().map_err(ClientError::Local)?;
        let mut state = self.lock();
        if state.stopped.is_some() {
            return Err(ClientError::Closed);
        }
        state.stream = Some(copy);
        Ok(Client::new(stream))
    }

    /// Hace `work` y lo corta si pasa de `limit`.
    pub fn within<T: Send>(&self, limit: Duration, work: impl FnOnce() -> T) -> T {
        thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            scope.spawn(move || {
                if wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                    self.stop(Stop::TimedOut(limit));
                }
            });
            let result = work();
            drop(done);
            result
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
