// SPDX-License-Identifier: MIT OR Apache-2.0
//! eventfd-backed event queue.
//!
//! The host application owns its own main loop (a Wayland or X11 event
//! loop, a game loop, whatever). It must be able to add **one file
//! descriptor** to its existing `poll`/`epoll` set and be woken when the
//! library has something to report -- the same idiom libinput, Wayland
//! and PipeWire use. Callbacks from library threads would force every
//! GTK/Qt/compositor embedder to marshal back to its main thread.
//!
//! # Thread-safety contract
//!
//! [`EventQueue::push`] may be called concurrently from any number of
//! threads (the net thread and the render thread both push). [`EventQueue::pop`]
//! is intended to be drained by a single thread (the host's main-loop
//! thread), though nothing here makes concurrent `pop` unsound -- it is
//! simply not the expected usage.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::wake::WakeFd;

/// Events handed to the host. Mirrors the C `gf_event` in the capi crate.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    Connected,
    Disconnected {
        reason: String,
        /// True when the server deliberately ended this session
        /// (eviction). False for transport failure, idle timeout, or
        /// server shutdown. A host embedder (e.g. the CLI) exits cleanly
        /// only for the former: displacement is an ordinary hand-off, a
        /// dropped link is not, and a caller must be able to tell them
        /// apart from this field alone, not by parsing `reason`.
        expected: bool,
    },
    Resized {
        width: u32,
        height: u32,
    },
    /// A new frame is published. **Coalesced:** at most one is queued at a
    /// time, always the newest. [`crate::Client::acquire_frame`] returns the
    /// latest published frame whatever id this carries, and a frame the host
    /// did not take is released as soon as the next one is published, so an
    /// older queued `FrameReady` would name a frame that no longer exists. A
    /// host must not count these events as a frame counter: a slow host sees
    /// fewer of them than frames were published.
    FrameReady {
        frame_id: u32,
    },
    /// Something failed. An identical message directly after one still queued is
    /// not queued again.
    Error {
        message: String,
    },
}

/// The most events the queue holds. A host that stops draining it cannot grow
/// it without bound: past this, the oldest event that is not
/// [`ClientEvent::Disconnected`] is dropped to make room (and counted, see
/// [`EventQueue::dropped_events`]). A `Disconnected` is never dropped, so only a
/// queue of more than this many of them (a session ends once) is longer.
pub const MAX_QUEUED_EVENTS: usize = 1024;

/// A thread-safe queue whose eventfd the host can put in its own poll set.
///
/// ## Ordering: why there is no missed-wakeup window
///
/// The invariant we must maintain is: **whenever the queue is non-empty,
/// the eventfd is readable.** There are two operations that touch both
/// the queue and the fd counter, and each is ordered so the fd update
/// happens strictly after the queue mutation that requires it:
///
/// - `push`: the event is inserted into the `VecDeque` (under the mutex)
///   *before* we write to the eventfd. If a concurrent `pop` were to run
///   between the insert and the `write`, it would simply see a non-empty
///   queue and return the event -- the fd write becomes a harmless extra
///   wakeup (the read side tolerates spurious wakeups by design: a woken
///   poller that finds the queue empty just loops). What must never
///   happen is the reverse order (signal the fd, then insert the event),
///   because a poller woken by the fd could then find the queue *empty*
///   and go back to sleep having "consumed" a wakeup that carried no
///   data -- that is the missed-wakeup bug. Insert-then-signal cannot
///   produce that: by the time the fd is readable, the data is already
///   visible to anyone who acquires the mutex.
///
/// - `pop`: we hold the mutex for the whole operation. We pop the front
///   element, and only while still holding the mutex do we check whether
///   the queue is now empty; if so, we drain the eventfd back to zero.
///   Holding the mutex across both steps prevents a race where another
///   thread's `push` (which also takes the mutex to insert, see above)
///   observes a queue it thinks is non-empty while we are mid-drain: the
///   two critical sections are mutually exclusive, so "queue has N>0
///   items" and "the fd's readability" cannot be observed to disagree by
///   another thread taking the same mutex-protected path. Concretely: if
///   `pop` drains the fd, it does so having just observed the queue is
///   empty *under the lock*; any `push` that added something the `pop`
///   didn't see must have happened either fully before (so `pop` would
///   have dequeued it) or fully after (so it takes the lock after `pop`
///   released it, sees the queue empty, inserts, and re-signals the fd
///   itself). There is no interleaving that leaves the queue non-empty
///   with the fd cleared.
///
/// eventfd semantics used here: the write always adds `1` to the kernel
/// counter (coalescing multiple pending pushes into "readable", not into
/// a precise count -- we don't need a count, `VecDeque::is_empty` is the
/// source of truth). The read drains the *entire* counter back to 0 in
/// one syscall because `EFD_SEMAPHORE` is not set; that's what makes
/// "queue empty implies fd not readable" achievable with a single read.
pub struct EventQueue {
    queue: Mutex<VecDeque<ClientEvent>>,
    fd: WakeFd,
    /// Events thrown away to stay within [`MAX_QUEUED_EVENTS`].
    dropped: AtomicU64,
}

impl EventQueue {
    /// Create a new queue with a fresh eventfd.
    ///
    /// The eventfd is created with `EFD_NONBLOCK | EFD_CLOEXEC` and
    /// **without** `EFD_SEMAPHORE`:
    ///
    /// - `EFD_CLOEXEC`: this library is linked into arbitrary host
    ///   applications. A leaked fd across `exec` is a real bug in that
    ///   setting -- e.g. a host that forks a helper process would
    ///   otherwise hand it a live handle into this queue's wakeup
    ///   channel for no reason.
    /// - `EFD_NONBLOCK`: the host polls this fd; reads and writes must
    ///   never block the calling thread.
    /// - No `EFD_SEMAPHORE`: with it, a single `read` decrements the
    ///   counter by one instead of draining it to zero, so an fd that
    ///   had N events queued stays readable after a `pop` has drained
    ///   the whole `VecDeque`. That desyncs the fd's readability from
    ///   `queue.is_empty()` and makes the host's main loop spin at 100%
    ///   CPU (readable fd, but `pop()` returns `None`).
    pub fn new() -> io::Result<Self> {
        let fd = WakeFd::new()?;
        Ok(Self {
            queue: Mutex::new(VecDeque::new()),
            fd,
            dropped: AtomicU64::new(0),
        })
    }

    /// Push an event onto the queue and signal the eventfd.
    ///
    /// Safe to call concurrently from multiple threads (e.g. the net
    /// thread and the render thread).
    ///
    /// Three rules keep the queue small, all under the one lock so the
    /// ordering argument above is unchanged (the queue is never emptied here,
    /// so "non-empty implies readable" holds throughout):
    ///
    /// - a [`ClientEvent::FrameReady`] replaces any `FrameReady` still queued;
    /// - an [`ClientEvent::Error`] equal to the newest queued event, if that
    ///   is also an `Error`, is dropped;
    /// - at [`MAX_QUEUED_EVENTS`] the oldest event that is not a
    ///   [`ClientEvent::Disconnected`] makes room (and is counted).
    pub fn push(&self, ev: ClientEvent) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            match &ev {
                ClientEvent::FrameReady { .. } => {
                    if let Some(i) = q
                        .iter()
                        .position(|e| matches!(e, ClientEvent::FrameReady { .. }))
                    {
                        q.remove(i);
                    }
                }
                ClientEvent::Error { message } => {
                    if matches!(q.back(), Some(ClientEvent::Error { message: m }) if m == message) {
                        // The queue is non-empty, so the fd is already readable.
                        return;
                    }
                }
                _ => {}
            }
            if q.len() >= MAX_QUEUED_EVENTS {
                let droppable = q
                    .iter()
                    .position(|e| !matches!(e, ClientEvent::Disconnected { .. }));
                match droppable {
                    Some(i) => {
                        q.remove(i);
                    }
                    // Nothing queued may be dropped. The newcomer is dropped
                    // instead, unless it is itself terminal.
                    None if !matches!(ev, ClientEvent::Disconnected { .. }) => {
                        self.note_dropped();
                        return;
                    }
                    None => {}
                }
                if droppable.is_some() {
                    self.note_dropped();
                }
            }
            q.push_back(ev);
        }
        // Signal *after* the event is visible in the queue -- see the
        // ordering argument on the struct doc above.
        self.fd.signal();
    }

    fn note_dropped(&self) {
        let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n.is_multiple_of(MAX_QUEUED_EVENTS as u64) {
            tracing::warn!(
                dropped = n,
                cap = MAX_QUEUED_EVENTS,
                "the host is not draining the event queue; dropping the oldest events"
            );
        }
    }

    /// How many events were dropped to stay within [`MAX_QUEUED_EVENTS`].
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// How many events are queued now.
    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Whether no event is queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pop the oldest event off the queue, if any.
    ///
    /// Intended to be called from a single thread (the host's main
    /// loop). See the struct doc for why this keeps the fd's
    /// readability in sync with `queue.is_empty()`.
    pub fn pop(&self) -> Option<ClientEvent> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let ev = q.pop_front();
        if q.is_empty() {
            // Drain the counter back to 0 while still holding the lock,
            // so no concurrent push can be "lost" from the fd's point
            // of view -- see the ordering argument above.
            self.fd.drain();
        }
        ev
    }

    /// The raw eventfd. The host adds this to its own poll/epoll set
    /// with `POLLIN`/`EPOLLIN`; it is readable exactly while the queue
    /// is non-empty.
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn fd_is_readable(fd: RawFd) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut pfd, 1, 0) > 0 }
    }

    fn frame(id: u32) -> ClientEvent {
        ClientEvent::FrameReady { frame_id: id }
    }

    fn error(m: &str) -> ClientEvent {
        ClientEvent::Error { message: m.into() }
    }

    fn disconnected() -> ClientEvent {
        ClientEvent::Disconnected {
            reason: "bye".into(),
            expected: false,
        }
    }

    #[test]
    fn frame_ready_is_coalesced_to_the_latest() {
        let q = EventQueue::new().unwrap();
        q.push(frame(1));
        q.push(ClientEvent::Resized {
            width: 10,
            height: 10,
        });
        q.push(frame(2));
        q.push(frame(3));
        // Premise: the queue is not simply empty or one long.
        assert_eq!(q.len(), 2, "FR1 and FR2 were replaced by FR3");
        // The newest goes to the back, behind the Resized.
        assert!(matches!(q.pop(), Some(ClientEvent::Resized { .. })));
        assert_eq!(q.pop(), Some(frame(3)));
        assert_eq!(q.pop(), None);
        assert!(!fd_is_readable(q.as_raw_fd()), "drained queue, readable fd");
    }

    #[test]
    fn an_error_repeating_the_newest_queued_event_is_not_queued_again() {
        let q = EventQueue::new().unwrap();
        q.push(error("a"));
        q.push(error("a"));
        q.push(error("b"));
        q.push(error("a"));
        q.push(ClientEvent::Connected);
        q.push(error("a"));
        let popped: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(
            popped,
            vec![
                error("a"),
                error("b"),
                error("a"),
                ClientEvent::Connected,
                error("a")
            ]
        );
    }

    #[test]
    fn a_full_queue_drops_the_oldest_event_and_counts_it() {
        let q = EventQueue::new().unwrap();
        for i in 0..MAX_QUEUED_EVENTS + 10 {
            q.push(error(&format!("e{i}")));
        }
        assert_eq!(q.len(), MAX_QUEUED_EVENTS);
        assert_eq!(q.dropped_events(), 10);
        // The oldest went: the first one left is the eleventh pushed.
        assert_eq!(q.pop(), Some(error("e10")));
    }

    #[test]
    fn a_disconnect_is_kept_when_the_queue_is_full_and_when_it_arrives_last() {
        let q = EventQueue::new().unwrap();
        q.push(disconnected());
        for i in 0..MAX_QUEUED_EVENTS * 2 {
            q.push(error(&format!("e{i}")));
        }
        assert_eq!(q.len(), MAX_QUEUED_EVENTS);
        // The oldest of all, and the only one that must not go.
        assert_eq!(q.pop(), Some(disconnected()));

        // Arriving at a full queue, it still gets in.
        let q = EventQueue::new().unwrap();
        for i in 0..MAX_QUEUED_EVENTS {
            q.push(error(&format!("e{i}")));
        }
        q.push(disconnected());
        assert_eq!(q.len(), MAX_QUEUED_EVENTS);
        let all: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(all.last(), Some(&disconnected()));
    }

    /// The corner the cap cannot resolve: nothing queued may be dropped. The
    /// terminal events are all kept (so the queue is longer than the cap), and
    /// anything else is refused and counted.
    #[test]
    fn a_queue_of_nothing_but_disconnects_keeps_them_and_refuses_the_rest() {
        let q = EventQueue::new().unwrap();
        for _ in 0..MAX_QUEUED_EVENTS + 5 {
            q.push(disconnected());
        }
        assert_eq!(
            q.len(),
            MAX_QUEUED_EVENTS + 5,
            "a Disconnected is never dropped"
        );
        assert_eq!(q.dropped_events(), 0);
        q.push(error("late"));
        q.push(ClientEvent::Connected);
        assert_eq!(
            q.len(),
            MAX_QUEUED_EVENTS + 5,
            "refused: nothing could make room"
        );
        assert_eq!(q.dropped_events(), 2);
        assert!(std::iter::from_fn(|| q.pop()).all(|e| e == disconnected()));
    }

    /// One step of a random run.
    #[derive(Debug, Clone)]
    enum Op {
        Frame(u32),
        /// An error; the number picks the message, so repeats are common.
        Error(u8),
        Resized(u32),
        Disconnected,
        Pop,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => any::<u32>().prop_map(Op::Frame),
            3 => (0u8..4).prop_map(Op::Error),
            6 => any::<u32>().prop_map(Op::Resized),
            1 => Just(Op::Disconnected),
            2 => Just(Op::Pop),
        ]
    }

    fn apply(q: &EventQueue, op: &Op) {
        match op {
            Op::Frame(id) => q.push(frame(*id)),
            Op::Error(n) => q.push(error(&format!("error {n}"))),
            Op::Resized(w) => q.push(ClientEvent::Resized {
                width: *w,
                height: 1,
            }),
            Op::Disconnected => q.push(disconnected()),
            Op::Pop => {
                q.pop();
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// The fd is readable exactly while the queue is non-empty, through
        /// coalescing, deduplication and the cap. The queue starts at its cap,
        /// so the cap's branches are what the random operations run against.
        #[test]
        fn fd_readable_iff_nonempty_after_coalescing(
            ops in proptest::collection::vec(op(), 0..400)
        ) {
            let q = EventQueue::new().unwrap();
            for i in 0..MAX_QUEUED_EVENTS as u32 {
                q.push(ClientEvent::Resized { width: i, height: 1 });
            }
            prop_assert_eq!(q.len(), MAX_QUEUED_EVENTS, "premise: the queue is full");
            for op in &ops {
                apply(&q, op);
                prop_assert_eq!(fd_is_readable(q.as_raw_fd()), !q.is_empty(), "after {:?}", op);
            }
        }

        /// However many events a host leaves undrained, the queue stays within
        /// its cap and the terminal event, once pushed, is still there.
        #[test]
        fn cap_never_drops_disconnected(
            before in 0usize..2500,
            after in 0usize..2500,
            kinds in proptest::collection::vec(0u8..3, 5000),
        ) {
            let q = EventQueue::new().unwrap();
            let push = |i: usize| match kinds[i] {
                0 => q.push(ClientEvent::Resized { width: i as u32, height: 1 }),
                1 => q.push(error(&format!("e{i}"))),
                _ => q.push(frame(i as u32)),
            };
            for i in 0..before {
                push(i);
                prop_assert!(q.len() <= MAX_QUEUED_EVENTS);
            }
            q.push(disconnected());
            for i in before..before + after {
                push(i);
                prop_assert!(q.len() <= MAX_QUEUED_EVENTS);
            }
            let rest: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
            let at = rest.iter().position(|e| e == &disconnected());
            prop_assert!(at.is_some(), "the disconnect was dropped");
            let at = at.unwrap();
            // The survivors are in the order they were pushed: the `Resized`
            // events carry their push index, so it must rise, and the ones
            // before the disconnect are exactly those pushed before it.
            let mut last = None;
            for (pos, e) in rest.iter().enumerate() {
                if let ClientEvent::Resized { width, .. } = e {
                    prop_assert!(last.is_none_or(|l| *width > l), "survivors out of order");
                    last = Some(*width);
                    prop_assert_eq!(pos < at, (*width as usize) < before);
                }
            }
        }
    }
}
