// SPDX-License-Identifier: MIT OR Apache-2.0
//! Signal handlers in a process that embeds the Go runtime.
//!
//! ghostbridge is a Go `c-archive`: its runtime owns threads of this process
//! and runs goroutines on them, on stacks that start at 2 to 4 KiB. A signal
//! whose handler was registered without `SA_ONSTACK` is delivered on whatever
//! stack the interrupted thread is using, so on a Go thread the kernel's
//! signal frame (about 3.4 KiB with AVX-512 state) is pushed onto a small
//! goroutine stack and overruns it into the neighbouring stack. The Go
//! documentation states the rule: non-Go code that installs a handler must
//! use `SA_ONSTACK`.
//!
//! The Rust libraries that register handlers do not. `signal-hook-registry`,
//! under `tokio::signal`, registers with `SA_RESTART` only. [`ensure_onstack`]
//! adds the flag to a handler that is already installed, leaving the handler
//! itself untouched.

use std::io;
use std::os::raw::c_int;

/// Make sure the handler installed for `signum` runs on the alternate signal
/// stack, adding `SA_ONSTACK` to its flags if it lacks it.
///
/// Returns `Ok(true)` when the flag was added, `Ok(false)` when there was
/// nothing to do: the signal has no handler (default or ignored) or the
/// handler already has the flag. The handler, its mask and its other flags
/// are re-installed exactly as read.
///
/// Call it after the handler is registered (for `tokio::signal`, after
/// `signal(kind)` returns: tokio registers synchronously, once per signal,
/// and keeps that registration for the life of the process). A handler a
/// library registers later, or re-registers, needs another call.
///
/// # Errors
///
/// The OS error if `sigaction` fails, for instance `EINVAL` for `SIGKILL`,
/// `SIGSTOP` or a signal number glibc reserves.
pub fn ensure_onstack(signum: c_int) -> io::Result<bool> {
    // SAFETY: `sigaction` is plain data; an all-zero value is a valid one.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only reads the current one into `action`,
    // which is valid for writes.
    if unsafe { libc::sigaction(signum, std::ptr::null(), &mut action) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if action.sa_sigaction == libc::SIG_DFL
        || action.sa_sigaction == libc::SIG_IGN
        || action.sa_flags & libc::SA_ONSTACK != 0
    {
        return Ok(false);
    }
    action.sa_flags |= libc::SA_ONSTACK;
    // SAFETY: `action` is the handler just read, with one flag added; the
    // old-action pointer may be null.
    if unsafe { libc::sigaction(signum, &action, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(signum: c_int) -> libc::sigaction {
        // SAFETY: plain data, then a read-only `sigaction` into it.
        unsafe {
            let mut a: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(signum, std::ptr::null(), &mut a), 0);
            a
        }
    }

    extern "C" fn handler(_: c_int) {}

    /// Registers `handler` for `signum` with `flags`, and puts back what was
    /// there when dropped.
    struct Installed {
        signum: c_int,
        previous: libc::sigaction,
    }

    impl Installed {
        fn new(signum: c_int, flags: c_int) -> Self {
            // SAFETY: plain data; installing a handler that does nothing.
            unsafe {
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = handler as extern "C" fn(c_int) as usize;
                new.sa_flags = flags;
                libc::sigemptyset(&mut new.sa_mask);
                let mut previous: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(signum, &new, &mut previous), 0);
                Self { signum, previous }
            }
        }
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            // SAFETY: restores the action `new` saved.
            unsafe { libc::sigaction(self.signum, &self.previous, std::ptr::null_mut()) };
        }
    }

    // One signal per test: handlers are process-wide and tests run in
    // parallel. Neither signal is used by the Go runtime in a c-archive.

    #[test]
    fn adds_the_flag_and_keeps_the_handler_and_the_other_flags() {
        let _g = Installed::new(libc::SIGUSR1, libc::SA_RESTART);
        let before = read(libc::SIGUSR1);
        assert_eq!(
            before.sa_flags & libc::SA_ONSTACK,
            0,
            "fixture has the flag"
        );

        assert!(ensure_onstack(libc::SIGUSR1).expect("sigaction"));

        let after = read(libc::SIGUSR1);
        assert_ne!(after.sa_flags & libc::SA_ONSTACK, 0, "flag not added");
        assert_eq!(after.sa_sigaction, before.sa_sigaction, "handler replaced");
        assert_eq!(
            after.sa_flags & !libc::SA_ONSTACK,
            before.sa_flags,
            "another flag changed"
        );
    }

    #[test]
    fn is_idempotent() {
        let _g = Installed::new(libc::SIGUSR2, libc::SA_RESTART);
        assert!(ensure_onstack(libc::SIGUSR2).expect("first"));
        assert!(!ensure_onstack(libc::SIGUSR2).expect("second"));
    }

    #[test]
    fn leaves_a_signal_without_a_handler_alone() {
        // SIGWINCH is not installed by anything in this test binary.
        let before = read(libc::SIGWINCH);
        assert_eq!(before.sa_sigaction, libc::SIG_DFL, "fixture has a handler");
        assert!(!ensure_onstack(libc::SIGWINCH).expect("sigaction"));
        let after = read(libc::SIGWINCH);
        assert_eq!(after.sa_sigaction, libc::SIG_DFL);
        assert_eq!(after.sa_flags, before.sa_flags);
    }

    #[test]
    fn reports_the_os_error_for_a_signal_that_cannot_be_read() {
        assert!(ensure_onstack(0).is_err());
    }
}
