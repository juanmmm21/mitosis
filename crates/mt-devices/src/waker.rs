use crate::ram::GuestRam;
use crate::virtio::{Queue, QueueError, VirtioDevice};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::io::Errno;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Despierta a un hilo que espera en `poll`.
#[derive(Clone, Debug)]
pub struct Waker(Arc<OwnedFd>);

impl Waker {
    pub fn new() -> io::Result<Self> {
        let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        Ok(Self(Arc::new(fd)))
    }

    pub fn wake(&self) {
        // Solo puede fallar con el contador lleno, y entonces el aviso ya está puesto.
        let _ = rustix::io::write(&*self.0, &1u64.to_ne_bytes());
    }

    /// Si alguien lo ha llamado desde la última vez que se miró.
    #[cfg(test)]
    pub(crate) fn was_called(&self) -> bool {
        rustix::io::read(&*self.0, &mut [0; 8]).is_ok()
    }

    /// Los avisos se gastan. Sin `limit`, espera lo que haga falta.
    fn wait(&self, sources: &[(Source, PollFlags)], limit: Option<Duration>) -> io::Result<()> {
        let mut fds = vec![PollFd::from_borrowed_fd(self.0.as_fd(), PollFlags::IN)];
        let others = sources.iter();
        fds.extend(others.map(|(fd, events)| PollFd::from_borrowed_fd(fd.as_fd(), *events)));
        // Un plazo que no quepa en el tipo del kernel es como no tenerlo.
        let limit = limit.and_then(|limit| Timespec::try_from(limit).ok());
        match poll(&mut fds, limit.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        match rustix::io::read(&*self.0, &mut [0; 8]) {
            Ok(_) | Err(Errno::AGAIN | Errno::INTR) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Algo abierto fuera a lo que se espera.
pub(crate) type Source = Arc<dyn AsFd + Send + Sync>;

/// Qué tiene que pasar para que un dispositivo vuelva a tener trabajo, aparte de que lo llamen.
#[derive(Default)]
pub struct Interest {
    unfinished: bool,
    deadline: Option<Instant>,
    sources: Vec<(Source, PollFlags)>,
}

impl Interest {
    /// Con `unfinished`, no hay nada que esperar: ha quedado trabajo a medias.
    pub(crate) fn now(unfinished: bool) -> Self {
        Self {
            unfinished,
            ..Self::default()
        }
    }

    pub(crate) fn watch(&mut self, source: Source, events: PollFlags) {
        self.sources.push((source, events));
    }

    /// Despierta en `deadline` como muy tarde.
    pub(crate) fn wake_at(&mut self, deadline: Instant) {
        self.deadline = Some(self.deadline.map_or(deadline, |other| other.min(deadline)));
    }

    /// No espera nada: solo despertará si lo llaman.
    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        !self.unfinished && self.deadline.is_none() && self.sources.is_empty()
    }

    /// Si ya ha pasado algo de eso, sin contar los avisos: [`Interest::wait`] volvería en el acto.
    pub fn is_due(&self) -> io::Result<bool> {
        if self.unfinished || self.deadline.is_some_and(|end| end <= Instant::now()) {
            return Ok(true);
        }
        let sources = self.sources.iter();
        let mut fds: Vec<_> = sources
            .map(|(fd, events)| PollFd::from_borrowed_fd(fd.as_fd(), *events))
            .collect();
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Err(Errno::INTR) => {}
                ready => return Ok(ready? > 0),
            }
        }
    }

    /// Espera a que pase algo de eso o a que llegue un aviso.
    pub fn wait(&self, waker: &Waker) -> io::Result<()> {
        let left = |deadline: Instant| deadline.saturating_duration_since(Instant::now());
        let limit = if self.unfinished {
            Some(Duration::ZERO)
        } else {
            self.deadline.map(left)
        };
        waker.wait(&self.sources, limit)
    }
}

/// Un dispositivo que habla con el exterior. El trabajo lo hace quien llame a [`Outward::service`] desde
/// su propio hilo; la vCPU solo le avisa.
pub trait Outward: VirtioDevice {
    const NAME: &str;

    /// Con qué se despierta a ese hilo.
    fn waker(&self) -> Waker;

    /// Mueve todo lo que se pueda mover sin esperar. Devuelve si hay que interrumpir y a qué esperar.
    fn service(
        &mut self,
        queues: &mut [Queue],
        ram: &dyn GuestRam,
    ) -> Result<(bool, Interest), QueueError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    /// Mucho más de lo que puede tardar algo que no espera.
    const LONG: Duration = Duration::from_secs(30);

    fn waits(interest: &Interest, waker: &Waker) -> bool {
        let start = Instant::now();
        interest.wait(waker).unwrap();
        start.elapsed() >= Duration::from_millis(50)
    }

    fn at_most(limit: Duration) -> Interest {
        let mut interest = Interest::default();
        interest.wake_at(Instant::now() + limit);
        interest
    }

    #[test]
    fn a_notice_is_heard_once() {
        let waker = Waker::new().unwrap();
        waker.clone().wake();
        waker.wake();
        assert!(!waits(&at_most(LONG), &waker));
        assert!(waits(&at_most(Duration::from_millis(60)), &waker));
    }

    #[test]
    fn unfinished_work_does_not_wait() {
        let waker = Waker::new().unwrap();
        let interest = Interest::now(true);
        assert!(interest.is_due().unwrap());
        assert!(!waits(&interest, &waker));
        assert!(Interest::now(false).is_idle());
    }

    #[test]
    fn the_nearest_deadline_counts() {
        let mut interest = at_most(LONG);
        assert!(!interest.is_due().unwrap());
        interest.wake_at(Instant::now());
        interest.wake_at(Instant::now() + LONG);
        assert!(interest.is_due().unwrap());
        assert!(!waits(&interest, &Waker::new().unwrap()));
    }

    #[test]
    fn a_source_wakes_when_it_has_something() {
        let waker = Waker::new().unwrap();
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let mut interest = at_most(LONG);
        interest.watch(Arc::new(theirs), PollFlags::IN);
        assert!(!interest.is_due().unwrap());
        ours.write_all(b"x").unwrap();
        assert!(interest.is_due().unwrap());
        assert!(!waits(&interest, &waker));
    }
}
