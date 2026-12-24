// SPDX-License-Identifier: MIT OR Apache-2.0
//! Supervision of the three library threads.
//!
//! The net thread acknowledges datagrams on receipt, before anything is
//! decoded, so when the decode or the render thread dies the transport keeps
//! running and the server keeps getting acknowledgements for a picture nobody
//! is painting: a frozen window and no error. Every thread therefore runs under
//! [`spawn_supervised`], and an abnormal exit becomes one host-visible,
//! terminal pair of events -- [`ClientEvent::Error`] then
//! [`ClientEvent::Disconnected`] with `expected: false` -- plus a request to
//! the net thread to close the QUIC connection so the server forgets the
//! session at once.
//!
//! # Exactly one terminal event
//!
//! A session ends once. The transport's `ConnectionLost`, a server eviction,
//! and a thread failure can all happen in the same instant (one dead thread
//! also starves its neighbours: render dies, decode finds the render channel
//! closed, the net thread finds the decode channel closed). [`SessionCtl`]
//! lets exactly one of them push the terminal `Disconnected`, and only the
//! *first* failure is reported: the others are consequences, and the CLI exits
//! on the first `Error` it sees, which must be the cause.
//!
//! # Phases
//!
//! `connect` may still fail after a thread has already failed (the render
//! thread reports its GPU error through `connect`'s return value, not the
//! queue). So a failure recorded while the session is `Starting` is held, not
//! pushed; `go_live` (the last thing a successful `connect` does) pushes it,
//! and a `connect` that fails never goes live, so the host is never told twice.
//! Once shutdown has begun nothing is reported: the threads are expected to
//! see each other go away.

use std::any::Any;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::DiagnosticsHandle;
use crate::event::{ClientEvent, EventQueue};
use crate::wake::WakeFd;

/// Why a library thread ended abnormally.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ThreadFailure {
    /// The thread panicked. The payload's message, if it had one.
    #[error("panicked: {0}")]
    Panic(String),
    /// The net thread could not run its loop (a syscall failed, or the tsnet
    /// socket did).
    #[error("{0}")]
    Net(String),
    /// The decode thread's channel closed under the net thread.
    #[error("the decode thread is gone")]
    DecodeGone,
    /// The render thread's channel closed under the decode thread.
    #[error("the render thread is gone")]
    RenderGone,
    /// The GPU device is lost, so nothing more can be drawn or published.
    #[error("{0}")]
    Gpu(String),
}

impl ThreadFailure {
    /// A consequence of another thread ending, not a cause. Logged quietly.
    fn is_consequence(&self) -> bool {
        matches!(self, Self::DecodeGone | Self::RenderGone)
    }

    /// The thread whose failure this really is: a closed channel names the
    /// neighbour that closed it, anything else is `own`'s.
    pub(crate) fn culprit(&self, own: Role) -> Role {
        match self {
            Self::DecodeGone => Role::Decode,
            Self::RenderGone => Role::Render,
            Self::Panic(_) | Self::Net(_) | Self::Gpu(_) => own,
        }
    }
}

/// Which library thread.
///
/// The declaration order is the order [`ThreadSet`] stops and joins them in:
/// net, decode, render. (Every stop message is sent before the first join, so
/// the order is for determinism, not for protecting the threads from each
/// other: teardown stays quiet because the supervisor is quieted first.)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Role {
    Net,
    Decode,
    Render,
}

impl Role {
    pub(crate) fn thread_name(self) -> &'static str {
        match self {
            Self::Net => "gf-net",
            Self::Decode => "gf-decode",
            Self::Render => "gf-render",
        }
    }

    /// The CONNECTION_CLOSE reason the server logs when this thread's failure
    /// ends the session. Static because quinn's `close` takes `&'static [u8]`.
    fn close_reason(self) -> &'static [u8] {
        match self {
            Self::Net => b"client net failed",
            Self::Decode => b"client decode failed",
            Self::Render => b"client render failed",
        }
    }
}

/// How long a thread that ended because a neighbour did waits for that
/// neighbour's own report before reporting itself.
///
/// A dying thread drops its channel ends while it unwinds, a moment before its
/// supervisor records *why*; the neighbour can see the closed channel and fail
/// first. Reporting that consequence as the cause would send the host
/// ("gf-net failed: the decode thread is gone") away from the real reason.
/// The wait is paid only on a failure path, and ends the moment a cause is
/// recorded or teardown begins.
pub(crate) const CONSEQUENCE_GRACE: Duration = Duration::from_millis(250);

/// The reason sent when the client leaves on purpose.
pub(crate) const CLOSE_REASON_NORMAL: &[u8] = b"client closed";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// `connect` is still running; a failure is held, not pushed.
    Starting,
    Live,
    /// Teardown has begun; nothing is reported.
    ShuttingDown,
}

struct CtlState {
    phase: Phase,
    /// The one `Disconnected` this session may push has been pushed.
    terminal_sent: bool,
    /// The first thread failure, and who failed.
    fatal: Option<(Role, String)>,
}

/// Per-`connect` state shared by the three threads, the `Client` and the
/// render thread's H.264 result sink. A fresh one is made for every `connect`.
pub(crate) struct SessionCtl {
    queue: Arc<EventQueue>,
    /// Optional native baseline ring hook for host-visible failures.
    diagnostics: Option<DiagnosticsHandle>,
    /// Notified when a failure is recorded or shutdown begins, for
    /// [`CONSEQUENCE_GRACE`].
    changed: Condvar,
    /// Wakes the net thread's `epoll_wait`: for a queued `NetCommand`, for
    /// shutdown, and for a fatal failure somewhere else.
    wake: WakeFd,
    state: Mutex<CtlState>,
}

impl SessionCtl {
    #[cfg(test)]
    pub(crate) fn new(queue: Arc<EventQueue>) -> io::Result<Arc<Self>> {
        Self::new_with_diagnostics(queue, None)
    }

    pub(crate) fn new_with_diagnostics(
        queue: Arc<EventQueue>,
        diagnostics: impl Into<Option<DiagnosticsHandle>>,
    ) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            queue,
            diagnostics: diagnostics.into(),
            changed: Condvar::new(),
            wake: WakeFd::new()?,
            state: Mutex::new(CtlState {
                phase: Phase::Starting,
                terminal_sent: false,
                fatal: None,
            }),
        }))
    }

    pub(crate) fn wake(&self) -> &WakeFd {
        &self.wake
    }

    /// The host's event queue, for the events that are not terminal.
    pub(crate) fn queue(&self) -> &EventQueue {
        &self.queue
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CtlState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `connect` succeeded: from now on failures are pushed, and one that
    /// happened while it was running is pushed now.
    pub(crate) fn go_live(&self) {
        let mut st = self.lock();
        if st.phase == Phase::ShuttingDown {
            return;
        }
        st.phase = Phase::Live;
        if let Some((role, why)) = st.fatal.clone() {
            self.push_failure(&mut st, role, &why);
        }
    }

    /// Teardown starts. Taken before any stop message is sent, so a thread
    /// that sees its neighbour go away reports nothing. Never reverts.
    pub(crate) fn begin_shutdown(&self) {
        self.lock().phase = Phase::ShuttingDown;
        self.changed.notify_all();
    }

    /// The session ended by the transport or by the server (`ConnectionLost`,
    /// an eviction). Pushes the `Disconnected` unless this session already
    /// ended or is being torn down. Returns whether it was pushed.
    pub(crate) fn end(&self, reason: String, expected: bool) -> bool {
        let mut st = self.lock();
        if st.phase == Phase::ShuttingDown || st.terminal_sent {
            return false;
        }
        st.terminal_sent = true;
        self.queue
            .push(ClientEvent::Disconnected { reason, expected });
        true
    }

    /// A library thread ended abnormally. The first failure of a live session
    /// pushes `Error` then `Disconnected { expected: false }` as one unit and
    /// wakes the net thread so it closes the connection; later ones, and any
    /// during teardown, are only logged.
    pub(crate) fn fail(&self, role: Role, failure: &ThreadFailure) {
        if failure.is_consequence() {
            tracing::debug!(thread = role.thread_name(), %failure, "library thread ended");
        } else {
            tracing::error!(thread = role.thread_name(), %failure, "library thread failed");
        }
        let why = failure.to_string();
        {
            let mut st = self.lock();
            if failure.is_consequence() {
                // Give the cause a moment to be recorded first.
                let deadline = Instant::now() + CONSEQUENCE_GRACE;
                while st.phase != Phase::ShuttingDown && st.fatal.is_none() {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    st = self
                        .changed
                        .wait_timeout(st, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
            if st.phase == Phase::ShuttingDown || st.fatal.is_some() {
                return;
            }
            st.fatal = Some((role, why.clone()));
            if st.phase == Phase::Live {
                self.push_failure(&mut st, role, &why);
            }
            self.changed.notify_all();
        }
        // After the state is recorded: the net thread reads it on waking.
        self.wake.signal();
    }

    /// Push the failure's events, once per session, under the state lock so no
    /// other `Disconnected` can land between the two.
    fn push_failure(&self, st: &mut CtlState, role: Role, why: &str) {
        if st.terminal_sent {
            return;
        }
        st.terminal_sent = true;
        let message = format!("{} thread failed: {why}", role.thread_name());
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.note_error(&message);
        }
        self.queue.push(ClientEvent::Error {
            message: message.clone(),
        });
        self.queue.push(ClientEvent::Disconnected {
            reason: message,
            expected: false,
        });
    }

    /// The failure recorded so far, as the host would be told, if any. Also
    /// held while the session is still `Starting`.
    pub(crate) fn recorded_failure(&self) -> Option<String> {
        let st = self.lock();
        st.fatal
            .as_ref()
            .map(|(role, why)| format!("{} thread failed: {why}", role.thread_name()))
    }

    /// A thread failed and the net thread should leave its loop.
    pub(crate) fn fatal_pending(&self) -> bool {
        let st = self.lock();
        st.phase != Phase::ShuttingDown && st.fatal.is_some()
    }

    /// What the CONNECTION_CLOSE should say: which thread's failure ended the
    /// session, or that the client left on purpose.
    ///
    /// `own_failure` is the role of the calling thread when it is leaving
    /// because *it* failed, before its supervisor has recorded that.
    pub(crate) fn close_reason(&self, own_failure: Option<Role>) -> &'static [u8] {
        let st = self.lock();
        if st.phase == Phase::ShuttingDown {
            return CLOSE_REASON_NORMAL;
        }
        match (&st.fatal, own_failure) {
            (Some((role, _)), _) => role.close_reason(),
            (None, Some(role)) => role.close_reason(),
            (None, None) => CLOSE_REASON_NORMAL,
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Run `f` on a new named thread, and turn a panic or an `Err` into
/// [`SessionCtl::fail`].
///
/// `AssertUnwindSafe` is sound here: nothing the closure owned is used after
/// an unwind (the thread ends), and the state it shares is behind mutexes this
/// crate already reads through `into_inner`.
pub(crate) fn spawn_supervised<F>(
    role: Role,
    ctl: Arc<SessionCtl>,
    f: F,
) -> io::Result<JoinHandle<()>>
where
    F: FnOnce() -> Result<(), ThreadFailure> + Send + 'static,
{
    std::thread::Builder::new()
        .name(role.thread_name().into())
        .spawn(move || {
            let failure = match catch_unwind(AssertUnwindSafe(f)) {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e,
                Err(payload) => ThreadFailure::Panic(panic_message(&*payload)),
            };
            ctl.fail(role, &failure);
        })
}

type Stop = Box<dyn FnOnce() + Send + Sync>;

/// The running threads of one session, and how to stop and join them.
///
/// Shared by `Client::disconnect` and by `connect`'s rollback: a `connect` that
/// fails after the render thread started (a decode or net spawn refused with
/// `EAGAIN`) drops the set, which stops that thread. Without it the render
/// thread blocks in `recv` forever, because it holds a `Sender` into its own
/// channel (the H.264 decoder's notify) and so never sees the channel close.
pub(crate) struct ThreadSet {
    ctl: Arc<SessionCtl>,
    stops: Vec<(Role, Stop)>,
    joins: Vec<(Role, JoinHandle<()>)>,
}

impl ThreadSet {
    pub(crate) fn new(ctl: Arc<SessionCtl>) -> Self {
        Self {
            ctl,
            stops: Vec::new(),
            joins: Vec::new(),
        }
    }

    /// Register how to ask `role` to stop. Run once, at [`ThreadSet::shutdown`].
    pub(crate) fn on_stop(&mut self, role: Role, f: impl FnOnce() + Send + Sync + 'static) {
        self.stops.push((role, Box::new(f)));
    }

    pub(crate) fn add(&mut self, role: Role, handle: JoinHandle<()>) {
        self.joins.push((role, handle));
    }

    /// Wait for `role`'s thread to end (a no-op if it was never added or was
    /// joined). Its supervisor has recorded any failure by the time this
    /// returns. Only for a thread already known to be on its way out.
    pub(crate) fn join_role(&mut self, role: Role) {
        if let Some(i) = self.joins.iter().position(|(r, _)| *r == role) {
            let (_, handle) = self.joins.remove(i);
            let _ = handle.join();
        }
    }

    /// Quiet the supervisor, ask every thread to stop, then join them, in
    /// pipeline order. Idempotent.
    pub(crate) fn shutdown(&mut self) {
        // Before any stop message: see the module doc.
        self.ctl.begin_shutdown();
        self.stops.sort_by_key(|(role, _)| *role);
        for (_, stop) in self.stops.drain(..) {
            stop();
        }
        self.joins.sort_by_key(|(role, _)| *role);
        for (role, handle) in self.joins.drain(..) {
            if handle.join().is_err() {
                // `spawn_supervised` catches the closure's panics, so this is
                // a panic in the wrapper itself.
                tracing::error!(
                    thread = role.thread_name(),
                    "library thread panicked on exit"
                );
            }
        }
    }
}

impl Drop for ThreadSet {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A liveness bound, not a performance one: generous so a loaded host does
    /// not flake, finite so a regression fails instead of hanging.
    const WAIT: Duration = Duration::from_secs(5);

    fn ctl() -> (Arc<EventQueue>, Arc<SessionCtl>) {
        let queue = Arc::new(EventQueue::new().expect("queue"));
        let ctl = SessionCtl::new(Arc::clone(&queue)).expect("ctl");
        (queue, ctl)
    }

    fn drain(queue: &EventQueue) -> Vec<ClientEvent> {
        std::iter::from_fn(|| queue.pop()).collect()
    }

    fn readable(fd: &WakeFd) -> bool {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, zero timeout.
        unsafe { libc::poll(&mut pfd, 1, 0) == 1 }
    }

    /// Run `f` supervised and wait for its thread to end.
    fn run_supervised(
        ctl: &Arc<SessionCtl>,
        f: impl FnOnce() -> Result<(), ThreadFailure> + Send + 'static,
    ) {
        let h = spawn_supervised(Role::Render, Arc::clone(ctl), f).expect("spawn");
        join_within(h);
    }

    /// Join `h`, failing (not hanging) if it does not end within [`WAIT`].
    fn join_within(h: JoinHandle<()>) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(h.join());
        });
        rx.recv_timeout(WAIT)
            .expect("thread did not end")
            .expect("supervised thread must not unwind past the supervisor");
    }

    #[test]
    fn panic_becomes_error_then_one_unexpected_disconnect() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        run_supervised(&ctl, || panic!("kaboom"));
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        match &evs[0] {
            ClientEvent::Error { message } => {
                assert!(
                    message.contains("gf-render") && message.contains("kaboom"),
                    "{message}"
                )
            }
            other => panic!("expected Error first, got {other:?}"),
        }
        match &evs[1] {
            ClientEvent::Disconnected { expected, reason } => {
                assert!(
                    !expected,
                    "a thread failure is never an expected disconnect"
                );
                assert!(reason.contains("kaboom"), "{reason}");
            }
            other => panic!("expected Disconnected second, got {other:?}"),
        }
        assert!(ctl.fatal_pending(), "the net thread must be told to leave");
        assert!(readable(ctl.wake()), "and woken");
        assert_eq!(ctl.close_reason(None), b"client render failed");
    }

    #[test]
    fn a_formatted_panic_message_is_kept() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        let n = 7;
        run_supervised(&ctl, move || panic!("bad value {n}"));
        let evs = drain(&queue);
        assert!(
            matches!(&evs[0], ClientEvent::Error { message } if message.contains("bad value 7")),
            "{evs:?}"
        );
    }

    #[test]
    fn err_return_is_reported_like_a_panic() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        run_supervised(&ctl, || Err(ThreadFailure::Net("epoll_wait failed".into())));
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(
            matches!(&evs[0], ClientEvent::Error { message } if message.contains("epoll_wait"))
        );
        assert!(matches!(
            &evs[1],
            ClientEvent::Disconnected {
                expected: false,
                ..
            }
        ));
    }

    #[test]
    fn a_clean_return_reports_nothing() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        run_supervised(&ctl, || Ok(()));
        assert!(drain(&queue).is_empty());
        assert!(!ctl.fatal_pending());
        assert!(!readable(ctl.wake()));
        assert_eq!(ctl.close_reason(None), CLOSE_REASON_NORMAL);
    }

    #[test]
    fn nothing_is_reported_after_shutdown_was_requested() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        ctl.begin_shutdown();
        run_supervised(&ctl, || panic!("during teardown"));
        run_supervised(&ctl, || Err(ThreadFailure::RenderGone));
        assert!(drain(&queue).is_empty());
        assert!(!ctl.fatal_pending());
        assert_eq!(ctl.close_reason(None), CLOSE_REASON_NORMAL);
    }

    #[test]
    fn only_the_first_failure_is_reported() {
        // Render dies; decode then finds the render channel closed; the net
        // thread finds the decode channel closed.
        let (queue, ctl) = ctl();
        ctl.go_live();
        ctl.fail(Role::Render, &ThreadFailure::Panic("gpu".into()));
        ctl.fail(Role::Decode, &ThreadFailure::RenderGone);
        ctl.fail(Role::Net, &ThreadFailure::DecodeGone);
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(matches!(&evs[0], ClientEvent::Error { message } if message.contains("gf-render")));
        assert_eq!(ctl.close_reason(None), b"client render failed");
    }

    #[test]
    fn a_failure_while_starting_waits_for_go_live() {
        let (queue, ctl) = ctl();
        run_supervised(&ctl, || panic!("early"));
        assert!(drain(&queue).is_empty(), "connect has not returned yet");
        assert!(ctl.fatal_pending(), "but the net thread must still be told");
        ctl.go_live();
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(matches!(&evs[0], ClientEvent::Error { .. }));
        assert!(matches!(
            &evs[1],
            ClientEvent::Disconnected {
                expected: false,
                ..
            }
        ));
    }

    #[test]
    fn a_failure_while_starting_can_be_read_back_for_connects_error() {
        let (_queue, ctl) = ctl();
        assert_eq!(ctl.recorded_failure(), None);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut set = ThreadSet::new(Arc::clone(&ctl));
        let h = spawn_supervised(Role::Render, Arc::clone(&ctl), move || {
            // The reply channel closes first, as it does when `run` unwinds...
            drop(done_tx);
            // ...and the supervisor records the failure a moment later.
            std::thread::sleep(Duration::from_millis(150));
            panic!("no adapter blew up")
        })
        .expect("spawn");
        set.add(Role::Render, h);
        // `connect` sees the channel close, and must not read the failure
        // before the thread has ended: it joins first.
        let _ = done_rx.recv_timeout(WAIT);
        set.join_role(Role::Render);
        let why = ctl.recorded_failure().expect("recorded by join time");
        assert!(
            why.contains("gf-render") && why.contains("no adapter blew up"),
            "{why}"
        );
    }

    #[test]
    fn culprit_names_the_neighbour_for_a_closed_channel() {
        assert_eq!(ThreadFailure::DecodeGone.culprit(Role::Net), Role::Decode);
        assert_eq!(
            ThreadFailure::RenderGone.culprit(Role::Decode),
            Role::Render
        );
        assert_eq!(ThreadFailure::Net("x".into()).culprit(Role::Net), Role::Net);
        assert_eq!(
            ThreadFailure::Panic("x".into()).culprit(Role::Decode),
            Role::Decode
        );
    }

    #[test]
    fn a_failure_while_starting_vanishes_when_connect_fails() {
        // `connect` returns the render thread's error itself; the host must
        // not hear about it a second time through the queue.
        let (queue, ctl) = ctl();
        run_supervised(&ctl, || panic!("early"));
        ctl.begin_shutdown();
        ctl.go_live();
        assert!(drain(&queue).is_empty());
    }

    #[test]
    fn a_consequence_waits_for_the_cause_to_be_recorded() {
        // The render thread drops its channel ends while unwinding, a moment
        // before its supervisor records why; the decode thread can fail first.
        let (queue, ctl) = ctl();
        ctl.go_live();
        let ctl2 = Arc::clone(&ctl);
        let consequence = std::thread::spawn(move || {
            ctl2.fail(Role::Decode, &ThreadFailure::RenderGone);
        });
        std::thread::sleep(Duration::from_millis(50));
        ctl.fail(Role::Render, &ThreadFailure::Panic("the cause".into()));
        consequence.join().unwrap();
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(
            matches!(&evs[0], ClientEvent::Error { message }
                if message.contains("gf-render") && message.contains("the cause")),
            "the consequence must not be reported as the cause: {evs:?}"
        );
        assert_eq!(ctl.close_reason(None), b"client render failed");
    }

    #[test]
    fn a_lone_consequence_is_still_reported_after_the_grace() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        let t = Instant::now();
        ctl.fail(Role::Decode, &ThreadFailure::RenderGone);
        assert!(
            Instant::now().saturating_duration_since(t) >= CONSEQUENCE_GRACE,
            "it must wait for a cause first"
        );
        let evs = drain(&queue);
        assert_eq!(evs.len(), 2, "{evs:?}");
    }

    #[test]
    fn eviction_then_connection_lost_is_one_disconnect() {
        let (queue, ctl) = ctl();
        ctl.go_live();
        assert!(ctl.end("DisplacedByNewSession".into(), true));
        assert!(!ctl.end("closed by peer".into(), false));
        ctl.fail(Role::Net, &ThreadFailure::Net("late".into()));
        let evs = drain(&queue);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert!(matches!(
            &evs[0],
            ClientEvent::Disconnected { expected: true, .. }
        ));
    }

    #[test]
    fn a_transport_loss_before_go_live_is_not_lost() {
        // The net thread is already running while `connect` finishes.
        let (queue, ctl) = ctl();
        assert!(ctl.end("timed out".into(), false));
        ctl.go_live();
        let evs = drain(&queue);
        assert_eq!(evs.len(), 1, "{evs:?}");
    }

    /// However a transport loss, an eviction and a thread failure interleave,
    /// the host sees exactly one `Disconnected`.
    #[test]
    fn at_most_one_terminal_event() {
        for round in 0..100 {
            let (queue, ctl) = ctl();
            ctl.go_live();
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let hs: Vec<_> = (0..3)
                .map(|i| {
                    let (ctl, barrier) = (Arc::clone(&ctl), Arc::clone(&barrier));
                    std::thread::spawn(move || {
                        barrier.wait();
                        match i {
                            0 => {
                                ctl.end("lost".into(), false);
                            }
                            1 => {
                                ctl.end("evicted".into(), true);
                            }
                            _ => ctl.fail(Role::Decode, &ThreadFailure::Panic("x".into())),
                        }
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            let evs = drain(&queue);
            let disconnects = evs
                .iter()
                .filter(|e| matches!(e, ClientEvent::Disconnected { .. }))
                .count();
            assert_eq!(disconnects, 1, "round {round}: {evs:?}");
            // An Error is only ever pushed together with the Disconnected.
            let errors = evs
                .iter()
                .filter(|e| matches!(e, ClientEvent::Error { .. }))
                .count();
            assert!(errors <= 1, "round {round}: {evs:?}");
            if errors == 1 {
                assert_eq!(evs.len(), 2);
                assert!(matches!(evs[0], ClientEvent::Error { .. }), "{evs:?}");
            }
        }
    }

    /// Models the render loop: it holds a `Sender` into its own channel, as the
    /// H.264 decoder's notify does, so only an explicit `Stop` ends it.
    enum Msg {
        Stop,
    }

    /// `exited` is signalled as the thread's last act.
    fn self_feeding_thread(
        ctl: &Arc<SessionCtl>,
        exited: mpsc::Sender<()>,
    ) -> (mpsc::Sender<Msg>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel();
        let keep_alive = tx.clone();
        let h = spawn_supervised(Role::Render, Arc::clone(ctl), move || {
            let _keep_alive = keep_alive;
            // Ends on `Stop`, and only on `Stop`: `rx` never disconnects.
            let Msg::Stop = rx.recv().expect("a sender is alive");
            let _ = exited.send(());
            Ok(())
        })
        .expect("spawn");
        (tx, h)
    }

    #[test]
    fn dropping_the_thread_set_stops_a_self_feeding_thread() {
        let (_queue, ctl) = ctl();
        let (exited_tx, exited_rx) = mpsc::channel();
        let (tx, h) = self_feeding_thread(&ctl, exited_tx);
        let mut set = ThreadSet::new(Arc::clone(&ctl));
        set.add(Role::Render, h);
        set.on_stop(Role::Render, move || {
            let _ = tx.send(Msg::Stop);
        });
        // The drop runs on another thread so that a regression times out
        // here instead of hanging the test.
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(set);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(WAIT)
            .expect("dropping the set must return");
        // And the thread really ended: dropping a `JoinHandle` detaches, so
        // returning proves nothing by itself.
        exited_rx
            .recv_timeout(WAIT)
            .expect("dropping the set must stop the thread");
    }

    #[test]
    fn shutdown_quiets_the_supervisor_before_stopping_anything() {
        // The thread reports a failure the moment it is told to stop, as a
        // render thread seeing its neighbour go away would.
        let (queue, ctl) = ctl();
        ctl.go_live();
        let (tx, rx) = mpsc::channel();
        let h = {
            spawn_supervised(Role::Decode, Arc::clone(&ctl), move || {
                let _ = rx.recv();
                // What a thread does when its neighbour is going away.
                Err(ThreadFailure::Net("neighbour gone".into()))
            })
            .expect("spawn")
        };
        let mut set = ThreadSet::new(Arc::clone(&ctl));
        set.add(Role::Decode, h);
        set.on_stop(Role::Decode, move || {
            let _ = tx.send(());
            // Long enough for the thread to report, if it is allowed to.
            std::thread::sleep(Duration::from_millis(100));
        });
        set.shutdown();
        assert!(drain(&queue).is_empty());
        assert!(!ctl.fatal_pending());
    }

    #[test]
    fn a_stopped_set_is_idempotent() {
        let (_queue, ctl) = ctl();
        let mut set = ThreadSet::new(ctl);
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = Arc::clone(&n);
        set.on_stop(Role::Net, move || {
            n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        set.shutdown();
        set.shutdown();
        drop(set);
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn stops_and_joins_run_in_pipeline_order() {
        let (_queue, ctl) = ctl();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut set = ThreadSet::new(ctl);
        // Registered in the order `connect` starts them: render first.
        for role in [Role::Render, Role::Decode, Role::Net] {
            let order = Arc::clone(&order);
            set.on_stop(role, move || order.lock().unwrap().push(role));
        }
        set.shutdown();
        assert_eq!(
            *order.lock().unwrap(),
            [Role::Net, Role::Decode, Role::Render]
        );
    }
}
