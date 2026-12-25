//! Las conexiones de una máquina con el exterior. Las abre el supervisor, que decide, y ella solo recibe el
//! socket ya conectado (ADR 0003).

use mt_vm::{Call, Switchboard};
use std::fmt::Debug;
use std::io;
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::AsFd;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// Las que se abren a la vez para una máquina. Las demás esperan su turno.
const MAX_DIALS: usize = 16;
/// Dentro ven un rechazo si se cumple.
const DIAL_LIMIT: Duration = Duration::from_secs(10);

/// Decide a dónde puede conectarse una máquina.
///
/// Es la única barrera entre lo de dentro y la red de este equipo: quien diga que sí a todo le abre también
/// la red local, la VPN y los servicios que solo escuchan aquí.
pub trait Outside: Debug + Send + Sync {
    /// La dirección a la que hay que conectarse cuando se pide `address`, o nada si no se puede.
    fn route(&self, address: SocketAddrV4) -> Option<SocketAddr>;
}

/// Atiende las llamadas de una máquina hasta que acabe.
pub(crate) fn attend(switchboard: Switchboard, outside: Arc<dyn Outside>) -> io::Result<()> {
    // Suelto a propósito: acaba cuando la máquina cierra su lado.
    thread::Builder::new()
        .name("outside".to_owned())
        .spawn(move || {
            let desk = Arc::new(Desk {
                switchboard,
                busy: Mutex::new(0),
                freed: Condvar::new(),
            });
            while let Ok(Some(call)) = desk.switchboard.next_call() {
                if desk.handle(call, &*outside).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

struct Desk {
    switchboard: Switchboard,
    busy: Mutex<usize>,
    freed: Condvar,
}

impl Desk {
    /// Falla si ya no hay a quién contestar.
    fn handle(self: &Arc<Self>, call: Call, outside: &dyn Outside) -> io::Result<()> {
        let Some(address) = outside.route(call.address) else {
            return self.switchboard.answer(&call, None);
        };
        // El turno dura hasta que la respuesta está entregada: una máquina que no las recoja no acumula
        // aquí ni hilos ni sockets.
        let turn = Turn::wait(self);
        let dial = move || {
            let stream = dial(address).ok();
            let stream = stream.as_ref().map(TcpStream::as_fd);
            // Si la máquina ya ha acabado, no hay a quién decírselo.
            let _ = turn.0.switchboard.answer(&call, stream);
        };
        thread::Builder::new().spawn(dial)?;
        Ok(())
    }
}

/// Uno de los [`MAX_DIALS`] sitios.
struct Turn(Arc<Desk>);

impl Turn {
    fn wait(desk: &Arc<Desk>) -> Self {
        let busy = desk.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let busy = desk.freed.wait_while(busy, |busy| *busy >= MAX_DIALS);
        *busy.unwrap_or_else(PoisonError::into_inner) += 1;
        Self(Arc::clone(desk))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0.freed.notify_one();
    }
}

fn dial(address: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&address, DIAL_LIMIT)?;
    // Ya agrupa lo que manda el TCP de dentro. Hay que ponerlo aquí: la jaula no deja.
    stream.set_nodelay(true)?;
    Ok(stream)
}
