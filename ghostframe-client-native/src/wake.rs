// SPDX-License-Identifier: MIT OR Apache-2.0
//! The one place this crate touches an eventfd.
//!
//! Three users shared six hand-copied `unsafe` writes and reads: the host
//! event queue's readiness fd, and the net thread's wake fd (written by the
//! `Client`, the render thread's H.264 result sink and the supervisor, drained
//! by the net thread). They all want the same two operations -- "make it
//! readable" and "make it not readable" -- so they share one type.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// A non-blocking, close-on-exec eventfd without `EFD_SEMAPHORE`.
///
/// Without the semaphore flag one `read` drains the whole counter to zero, so
/// "signalled N times" and "signalled once" are the same state: readable. That
/// is the property both users rely on (see `EventQueue`'s ordering argument).
pub(crate) struct WakeFd(OwnedFd);

impl WakeFd {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: eventfd(2) with a valid initial value and only documented
        // flags; the return value is checked below.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid, just-created fd that nothing else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    /// Make the fd readable. Never fails visibly: `EAGAIN` means the counter
    /// is at its ceiling, i.e. the fd is already readable, which is the only
    /// property a caller depends on.
    pub(crate) fn signal(&self) {
        let one: u64 = 1;
        // SAFETY: `self.0` is a valid open eventfd; `&one` is 8 valid bytes.
        unsafe {
            let _ = libc::write(
                self.0.as_raw_fd(),
                (&one as *const u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }

    /// Make the fd unreadable again. `EAGAIN` (already zero) is harmless.
    pub(crate) fn drain(&self) {
        let mut buf: u64 = 0;
        // SAFETY: `self.0` is a valid open non-blocking eventfd; `&mut buf`
        // is 8 valid writable bytes.
        unsafe {
            let _ = libc::read(
                self.0.as_raw_fd(),
                (&mut buf as *mut u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

impl AsRawFd for WakeFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readable(fd: RawFd) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: single valid pollfd, zero timeout.
        let n = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert!(n >= 0);
        n == 1 && pfd.revents & libc::POLLIN != 0
    }

    #[test]
    fn signal_makes_readable_drain_clears() {
        let w = WakeFd::new().expect("eventfd");
        assert!(!readable(w.as_raw_fd()), "fresh fd must not be readable");
        w.signal();
        assert!(readable(w.as_raw_fd()));
        // Signalling again does not need two drains.
        w.signal();
        w.signal();
        w.drain();
        assert!(!readable(w.as_raw_fd()), "one drain clears every signal");
        // Draining an empty fd is harmless and non-blocking.
        w.drain();
        assert!(!readable(w.as_raw_fd()));
    }

    #[test]
    fn the_fd_is_close_on_exec_and_non_blocking() {
        let w = WakeFd::new().expect("eventfd");
        let fd = w.as_raw_fd();
        // SAFETY: valid fd owned by `w`.
        let (fd_flags, fl_flags) = unsafe {
            (
                libc::fcntl(fd, libc::F_GETFD),
                libc::fcntl(fd, libc::F_GETFL),
            )
        };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0);
        assert_ne!(fl_flags & libc::O_NONBLOCK, 0);
    }
}
