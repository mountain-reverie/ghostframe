// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stopping on SIGTERM and SIGINT.
//!
//! `systemctl --user stop` sends SIGTERM, and the default action runs no
//! destructor. Input the remote client still held down (a key, a mouse
//! button) stays down on the operator's X server, because XTest presses are
//! not undone when the injecting connection closes. So the daemon catches the
//! signal, has the input injector release what it pressed, and then dies by
//! the same signal with its default action, so its exit status still says
//! "killed by SIGTERM", which a service manager counts as a clean stop. A
//! second signal during the release (up to a second on a stalled X server)
//! is caught too, and changes nothing: the process is already on its way out.

use std::future::Future;
use std::sync::Arc;

use ghostframe_lib::transport::input_inject::InputInjector;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// SIGTERM and SIGINT, caught. Installing is separate from waiting so that a
/// signal arriving between the two is kept, not lost to its default action.
pub(crate) struct StopSignals {
    term: Signal,
    int: Signal,
}

impl StopSignals {
    pub(crate) fn install() -> std::io::Result<Self> {
        let sigs = Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        };
        // The Go runtime inside this process runs goroutines on small stacks
        // of its own threads, and tokio registers these handlers without
        // `SA_ONSTACK`: a signal landing on such a thread would push its
        // frame onto a goroutine stack and overrun it. Hardening: see
        // `ghostframe_tsnet::signals`.
        for signo in [libc::SIGTERM, libc::SIGINT] {
            ghostframe_tsnet::signals::ensure_onstack(signo)?;
        }
        Ok(sigs)
    }

    /// The number of the first stop signal to arrive.
    pub(crate) async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.term.recv() => libc::SIGTERM,
            _ = self.int.recv() => libc::SIGINT,
        }
    }
}

/// Wait for `signal`, have `injector` release what it holds, then call
/// `then` with the signal's number. The release blocks (it waits, bounded, for
/// the X server), so it runs on the blocking pool.
pub(crate) async fn release_then(
    signal: impl Future<Output = i32>,
    injector: Option<Arc<dyn InputInjector>>,
    then: impl FnOnce(i32),
) {
    let signo = signal.await;
    tracing::info!(signo, "stop signal received; releasing held input");
    if let Some(injector) = injector
        && let Err(e) = tokio::task::spawn_blocking(move || injector.release_held()).await
    {
        tracing::warn!(error = %e, "releasing held input failed");
    }
    then(signo);
}

/// Die by `signo` with its default action.
pub(crate) fn die_by(signo: i32) {
    // SAFETY: `signal` with SIG_DFL and `raise` of a standard signal have no
    // preconditions; the first undoes this process's own handler.
    unsafe {
        libc::signal(signo, libc::SIG_DFL);
        libc::raise(signo);
    }
    // A signal the process survives (blocked in this thread): the shell's
    // convention for "terminated by signo".
    std::process::exit(128 + signo);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::time::Duration;

    struct Recorder(AtomicBool);
    impl InputInjector for Recorder {
        fn pointer_move(&self, _: i16, _: i16) {}
        fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
        fn wheel(&self, _: i16, _: i16) {}
        fn key(&self, _: u32, _: bool) {}
        fn release_held(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// The injector is told to release before the process is allowed to die.
    #[tokio::test]
    async fn held_input_is_released_before_the_process_acts_on_the_signal() {
        let injector = Arc::new(Recorder(AtomicBool::new(false)));
        let released_when_told = Arc::new(AtomicBool::new(false));
        let signo = Arc::new(AtomicI32::new(0));
        release_then(
            async { libc::SIGTERM },
            Some(Arc::clone(&injector) as Arc<dyn InputInjector>),
            {
                let (injector, released_when_told, signo) = (
                    Arc::clone(&injector),
                    Arc::clone(&released_when_told),
                    Arc::clone(&signo),
                );
                move |n| {
                    released_when_told.store(injector.0.load(Ordering::SeqCst), Ordering::SeqCst);
                    signo.store(n, Ordering::SeqCst);
                }
            },
        )
        .await;
        assert_eq!(signo.load(Ordering::SeqCst), libc::SIGTERM);
        assert!(
            released_when_told.load(Ordering::SeqCst),
            "release_held ran before `then`"
        );
    }

    #[tokio::test]
    async fn no_injector_still_ends_in_the_action() {
        let signo = Arc::new(AtomicI32::new(0));
        let s = Arc::clone(&signo);
        release_then(async { libc::SIGINT }, None, move |n| {
            s.store(n, Ordering::SeqCst)
        })
        .await;
        assert_eq!(signo.load(Ordering::SeqCst), libc::SIGINT);
    }

    /// The handlers run on the alternate signal stack: the Go runtime in this
    /// process runs goroutines on small stacks, and a signal frame pushed onto
    /// one overruns it. tokio registers its handlers without `SA_ONSTACK`, so
    /// `install` has to add it.
    #[tokio::test]
    async fn the_stop_handlers_use_the_alternate_stack() {
        let _sigs = StopSignals::install().expect("install");
        for signo in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: plain data, then a read-only `sigaction` into it.
            let action = unsafe {
                let mut a: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(signo, std::ptr::null(), &mut a), 0);
                a
            };
            assert_ne!(
                action.sa_sigaction,
                libc::SIG_DFL,
                "signal {signo} has no handler"
            );
            assert_ne!(
                action.sa_flags & libc::SA_ONSTACK,
                0,
                "signal {signo}'s handler lacks SA_ONSTACK"
            );
        }
    }

    /// The real signals reach the future: once installed, a SIGTERM or SIGINT
    /// to this very process is delivered to `recv` instead of killing it.
    #[tokio::test]
    async fn the_real_stop_signals_are_caught() {
        let mut sigs = StopSignals::install().expect("install");
        for want in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: raising a signal this process has a handler for.
            assert_eq!(unsafe { libc::raise(want) }, 0);
            let got = tokio::time::timeout(Duration::from_secs(5), sigs.recv())
                .await
                .expect("the signal arrived");
            assert_eq!(got, want);
        }
    }

    /// Run for real only by the test below, in a child process invoked with
    /// `--ignored --exact` and this test's name: `die_by` ends the process.
    /// Anywhere else (a plain run, `--include-ignored`, `--ignored` alone) it
    /// returns at once, so it can never take a test run down.
    #[test]
    #[ignore = "run by die_by_ends_the_process_with_the_signal, in a child process"]
    fn child_dies_by_sigterm() {
        let args: Vec<String> = std::env::args().collect();
        let asked = [
            "--ignored",
            "--exact",
            "commands::stop::tests::child_dies_by_sigterm",
        ]
        .iter()
        .all(|a| args.iter().any(|x| x == a))
            && !args.iter().any(|x| x == "--include-ignored");
        if !asked {
            return;
        }
        die_by(libc::SIGTERM);
        unreachable!("die_by does not return");
    }

    #[test]
    fn die_by_ends_the_process_with_the_signal() {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--ignored",
                "--exact",
                "commands::stop::tests::child_dies_by_sigterm",
                "--test-threads=1",
            ])
            .status()
            .expect("spawn the test binary");
        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "killed by the signal, not exited with a code: {status:?}"
        );
    }
}
