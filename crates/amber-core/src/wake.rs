//! Waking the vcpu loop out of its idle wait: from another thread through a [`Waker`],
//! or because a host descriptor has data for the guest.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// A wake-up call that is not lost if it comes before the wait. Repeated calls count once.
pub struct Waker {
    rx: UnixStream,
    tx: UnixStream,
    pending: AtomicBool,
}

impl Waker {
    pub fn new() -> std::io::Result<Self> {
        let (rx, tx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        Ok(Self { rx, tx, pending: AtomicBool::new(false) })
    }

    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            let _ = (&self.tx).write(&[1]);
        }
    }

    /// Forget the calls so far. Look for the work they announced after this, not before.
    pub fn clear(&self) {
        if self.pending.load(Ordering::SeqCst) {
            let _ = (&self.rx).read(&mut [0]);
            self.pending.store(false, Ordering::SeqCst);
        }
    }

    pub fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }
}

/// Wait until one of `fds` is readable, for `limit` at most. True if one is.
pub fn wait_readable(fds: &[RawFd], limit: Duration) -> bool {
    let mut set: Vec<_> =
        fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    let ms = limit.as_millis().min(i32::MAX as u128) as i32;
    unsafe { libc::poll(set.as_mut_ptr(), set.len() as libc::nfds_t, ms) > 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn a_call_before_the_wait_ends_it_and_counts_once() {
        let w = Waker::new().unwrap();
        assert!(!wait_readable(&[w.fd()], Duration::ZERO));
        w.wake();
        w.wake();
        assert!(wait_readable(&[w.fd()], LONG));
        w.clear();
        assert!(!wait_readable(&[w.fd()], Duration::ZERO));
        w.wake();
        assert!(wait_readable(&[w.fd()], LONG), "a call after clear is seen");
    }

    #[test]
    fn a_call_from_another_thread_ends_the_wait() {
        let w = Waker::new().unwrap();
        std::thread::scope(|s| {
            s.spawn(|| w.wake());
            assert!(wait_readable(&[w.fd()], LONG));
        });
    }
}
