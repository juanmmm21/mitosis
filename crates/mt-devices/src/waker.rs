use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::io::Errno;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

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

    /// Espera un aviso o a que alguna fuente esté lista. Con `now`, solo mira. Los avisos se gastan.
    pub(crate) fn wait<'a>(
        &self,
        sources: impl Iterator<Item = (BorrowedFd<'a>, PollFlags)>,
        now: bool,
    ) -> io::Result<()> {
        let mut fds = vec![PollFd::from_borrowed_fd(self.0.as_fd(), PollFlags::IN)];
        fds.extend(sources.map(|(fd, events)| PollFd::from_borrowed_fd(fd, events)));
        let timeout = now.then(Timespec::default);
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        match rustix::io::read(&*self.0, &mut [0; 8]) {
            Ok(_) | Err(Errno::AGAIN | Errno::INTR) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}
