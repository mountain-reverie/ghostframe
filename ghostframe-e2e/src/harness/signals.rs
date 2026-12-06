// SPDX-License-Identifier: AGPL-3.0-or-later
//! Signal handlers of the test process, which also runs the Go runtime.
//!
//! The harness starts a tsnet node in-process (ghostbridge, a Go
//! `c-archive`), so goroutines run on small stacks on threads of this process.
//! A handler registered without `SA_ONSTACK` runs on whatever stack the
//! signal interrupts: on a Go thread, the kernel's signal frame (3.4 KiB with
//! AVX-512 state) and the handler's own frames are pushed onto a 4 KiB
//! goroutine stack and overrun it into the next one. See
//! `ghostframe_tsnet::signals` and `docs/go-crash-cores.md`.
//!
//! The one handler the harness gets is tokio's SIGCHLD. tokio 1.54 reaps
//! children through a pidfd, but registers SIGCHLD (with `SA_RESTART` only)
//! the first time a child is dropped before it was reaped
//! (`process/unix/orphan.rs`): Chromium killed on drop is one. That happens
//! mid-test, at no predictable moment, and the core of CI run 47608283053
//! caught it: a SIGCHLD for a child killed by SIGKILL, handled by
//! `signal_hook_registry::handler` on the stack of a goroutine running
//! `portmapper`, whose signal frame ran 0xd50 bytes down from the interrupted
//! `rsp` into the stack below and overwrote the parked `chanrecv` frame of a
//! wireguard-go goroutine (`fatal error: G waiting list is corrupted`).
//!
//! [`sigchld_on_alternate_stack`] registers tokio's handler up front and adds
//! the flag. tokio registers each signal once per process and never again, so
//! the flag stays.

use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use tokio::signal::unix::{SignalKind, signal};

/// Whether SIGCHLD's handler has been registered and moved, this process.
static SIGCHLD_ON_ALTERNATE_STACK: Mutex<bool> = Mutex::new(false);

/// Register tokio's SIGCHLD handler now and run it on the alternate signal
/// stack. Call it before the Go runtime runs goroutines (before the tsnet
/// node starts), from inside a tokio runtime with its signal driver (any
/// `#[tokio::test]`). Idempotent; the work is done once per process.
///
/// # Errors
///
/// tokio's registration failing (no signal driver in the current runtime) or
/// `sigaction` failing.
pub fn sigchld_on_alternate_stack() -> Result<()> {
    let mut done = SIGCHLD_ON_ALTERNATE_STACK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if *done {
        return Ok(());
    }
    // The registration outlives this `Signal` and its runtime: tokio keeps
    // the OS handler for the life of the process, and its orphan reaper's
    // later `signal(child)` finds it registered and installs nothing.
    drop(signal(SignalKind::child()).context("registering tokio's SIGCHLD handler")?);
    ghostframe_tsnet::signals::ensure_onstack(libc::SIGCHLD)
        .context("adding SA_ONSTACK to SIGCHLD's handler")?;
    *done = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sigchld_flags() -> (libc::sighandler_t, libc::c_int) {
        // SAFETY: plain data, then a read-only `sigaction` into it.
        unsafe {
            let mut a: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut a), 0);
            (a.sa_sigaction, a.sa_flags)
        }
    }

    #[tokio::test]
    async fn sigchld_handler_runs_on_the_alternate_stack_and_stays_there() {
        let already = *SIGCHLD_ON_ALTERNATE_STACK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !already {
            // The hazard itself: tokio's own registration lacks the flag.
            drop(signal(SignalKind::child()).expect("tokio registers SIGCHLD"));
            let (handler, flags) = sigchld_flags();
            assert_ne!(handler, libc::SIG_DFL, "tokio installed no handler");
            assert_eq!(flags & libc::SA_ONSTACK, 0, "tokio now sets SA_ONSTACK");
        }

        sigchld_on_alternate_stack().expect("hardening SIGCHLD");
        let (handler, flags) = sigchld_flags();
        assert_ne!(handler, libc::SIG_DFL);
        assert_ne!(flags & libc::SA_ONSTACK, 0, "SA_ONSTACK not added");

        // What tokio's orphan reaper does later must not undo it.
        drop(signal(SignalKind::child()).expect("tokio registers SIGCHLD"));
        assert_ne!(
            sigchld_flags().1 & libc::SA_ONSTACK,
            0,
            "re-registration dropped the flag"
        );
    }
}
