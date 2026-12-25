//! Lo que una máquina pide del exterior. Conecta y busca nombres el supervisor, que decide, y ella solo
//! recibe el socket ya conectado o las direcciones (ADR 0003).

use mt_vm::{Call, Request, ResolveError, Switchboard, resolve};
pub use mt_vm::{Lookup, Name};
use std::fmt::Debug;
use std::io;
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::AsFd;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// Las conexiones y nombres en los que se trabaja a la vez para una máquina. Lo demás espera su turno.
const MAX_TASKS: usize = 16;
/// Dentro ven un rechazo si se cumple.
const DIAL_LIMIT: Duration = Duration::from_secs(10);

/// Decide a dónde puede conectarse una máquina y qué nombres puede buscar.
///
/// Es la única barrera entre lo de dentro y la red de este equipo: quien diga que sí a todo le abre también
/// la red local, la VPN y los servicios que solo escuchan aquí. [`AllowList`](crate::AllowList) es la que
/// va por lista.
pub trait Outside: Debug + Send + Sync {
    /// La dirección a la que hay que conectarse cuando se pide `address`, o nada si no se puede.
    fn route(&self, address: SocketAddrV4) -> Option<SocketAddr>;

    /// Lo que se le dice cuando pregunta por `name`. Se puede tardar en contestar: [`look_up`] lo hace.
    ///
    /// Preguntar ya es salir: el nombre llega a los servidores de su dueño y puede llevar datos dentro. A
    /// quien no deba salir hay que contestarle [`Lookup::Unknown`] sin buscarlo.
    fn resolve(&self, name: &Name) -> Lookup;
}

/// Busca el nombre de verdad, con la configuración de este equipo.
#[must_use]
pub fn look_up(name: &Name) -> Lookup {
    match resolve(name.as_str()) {
        Ok(addresses) => Lookup::Addresses(addresses),
        Err(ResolveError::Unknown) => Lookup::Unknown,
        Err(ResolveError::Failed) => Lookup::Failed,
    }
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
                if desk.handle(call, &outside).is_err() {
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
    fn handle(self: &Arc<Self>, call: Call, outside: &Arc<dyn Outside>) -> io::Result<()> {
        let route = match call.request {
            Request::Connect(address) => match outside.route(address) {
                None => return self.switchboard.connected(&call, None),
                route => route,
            },
            Request::Resolve(_) => None,
        };
        // El turno dura hasta que la respuesta está entregada: una máquina que no las recoja no acumula
        // aquí ni hilos ni sockets.
        let turn = Turn::wait(self);
        let outside = Arc::clone(outside);
        let task = move || {
            let switchboard = &turn.0.switchboard;
            // Si la máquina ya ha acabado, no hay a quién decírselo.
            let _ = match &call.request {
                Request::Connect(_) => {
                    let stream = route.and_then(|address| dial(address).ok());
                    switchboard.connected(&call, stream.as_ref().map(TcpStream::as_fd))
                }
                Request::Resolve(name) => switchboard.resolved(&call, &outside.resolve(name)),
            };
        };
        thread::Builder::new().spawn(task)?;
        Ok(())
    }
}

/// Uno de los [`MAX_TASKS`] sitios.
struct Turn(Arc<Desk>);

impl Turn {
    fn wait(desk: &Arc<Desk>) -> Self {
        let busy = desk.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let busy = desk.freed.wait_while(busy, |busy| *busy >= MAX_TASKS);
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
