// SPDX-License-Identifier: AGPL-3.0-or-later
//! X11 input injection via XTest extension.
//!
//! Implements `ghostframe_lib::transport::input_inject::InputInjector`
//! against the local X server (DISPLAY=:1 by default).
//!
//! **The injector is a handle to a worker thread.** The trait methods are
//! called on the IoBridge's event loop, which must never wait on the X
//! server: the server is not ours (an inactive VT stalls every request, see
//! AGENTS.md), and the old one-round-trip-per-event code let a single wheel
//! message block the loop for 65536 round trips. So a trait call only
//! `try_send`s a [`Cmd`] into a bounded queue. The worker owns a dedicated
//! x11rb connection (separate from the capture + XDamage connections so an
//! `XTestFakeInput` write can't deadlock against a capture-side `GetImage`
//! reply), issues each request without checking its cookie, flushes once per
//! batch, and reads the errors and `MappingNotify` events back afterwards.
//!
//! Spec: docs/superpowers/specs/2026-06-13-input-forwarding-design.md;
//! review 2026-11-25 AV-3, AV-6, AV-7.

use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as XProtoExt;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use ghostframe_lib::transport::input_inject::InputInjector;

/// Commands the trait methods queue for the worker.
#[derive(Debug)]
enum Cmd {
    Move(i16, i16),
    Button {
        x: i16,
        y: i16,
        button: u8,
        down: bool,
    },
    Wheel(i16, i16),
    Key(u32, bool),
    /// Does nothing: wakes an idle worker so it looks at `release_held`'s
    /// request now instead of at its next poll.
    Wake,
    /// Test only: reply once everything queued before it has been issued and
    /// the X server has processed it.
    #[cfg(test)]
    Sync(mpsc::Sender<()>),
}

impl Cmd {
    /// What the command is, for a log line. Never its arguments: a key event's
    /// keysym is what the operator typed.
    fn kind(&self) -> &'static str {
        match self {
            Cmd::Move(..) => "pointer_move",
            Cmd::Button { .. } => "pointer_button",
            Cmd::Wheel(..) => "wheel",
            Cmd::Key(..) => "key",
            Cmd::Wake => "wake",
            #[cfg(test)]
            Cmd::Sync(_) => "sync",
        }
    }
}

/// Queue depth between the event loop and the worker. A pointer move is a
/// few bytes of queue; 4096 is about a second of a fast mouse.
const QUEUE_CAPACITY: usize = 4096;

/// How much of the queue pointer moves may fill. A move is superseded by the
/// next one, so under a stall (every request waits on a stopped X server) a
/// mouse at 1000 Hz would fill the whole queue in four seconds and every key
/// release after that would be dropped, leaving the key held. The rest of the
/// queue is reserved for the commands a person types at human rate.
const MOVE_QUEUE_LIMIT: usize = QUEUE_CAPACITY * 3 / 4;

/// Most commands the worker issues before one `flush()` and one look at the
/// event queue.
const MAX_BATCH: usize = 256;

/// The worker's own wheel cap, per axis. The library clamps to
/// `input_inject::MAX_WHEEL_NOTCHES_PER_EVENT` (16) before it calls us, but
/// that constant is `pub(crate)`, and a backend that trusts its caller for
/// a bound on 65536 round trips is one refactor from the old bug.
const MAX_WHEEL_NOTCHES: u16 = 16;

/// How long `Drop` waits for the worker to drain and finish. Never longer: a
/// wedged X server must not hang the daemon's shutdown.
const DROP_WAIT: Duration = Duration::from_millis(500);

/// How long an idle worker waits for a command before it looks at what the
/// handle parked for it (releases the queue had no room for). Not a busy
/// poll: four wakeups a second on a thread that otherwise sleeps.
const IDLE_POLL: Duration = Duration::from_millis(250);

/// Most releases parked at once. One per distinct key or button is all there
/// can be; the cap is a bound on a client that presses a thousand keys and
/// then stalls the X server. What does not fit is still released when the
/// worker exits.
const MAX_PARKED_RELEASES: usize = 256;

/// How long `release_held` waits for the worker. A stalled X server must not
/// hold the daemon's shutdown past what a service manager will wait.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// A warning that repeats is logged for its first occurrence and every 64th
/// (the house pattern, `io_bridge.rs`): a client can send any of these at
/// wire speed, and a journal flood hides the lines that matter.
fn should_log(n: u64) -> bool {
    n == 1 || n.is_multiple_of(64)
}

/// Counters shared by the handle and the worker.
#[derive(Default)]
struct Counters {
    /// Pointer moves dropped because the queue was full (the next move
    /// supersedes them).
    dropped_moves: AtomicU64,
    /// Any other command dropped because the queue was full. By then the X
    /// server has stopped reading.
    dropped_other: AtomicU64,
    /// `Event::Error`s read back from the X server.
    x11_errors: AtomicU64,
    /// Key events for a keysym no keycode produces.
    unmapped_keysyms: AtomicU64,
    /// Commands in the queue (sent, not yet taken by the worker). Bounds what
    /// pointer moves may occupy (`MOVE_QUEUE_LIMIT`).
    queued: AtomicUsize,
    /// Keys and buttons the worker released on its way out because they were
    /// still held (the AV-4 shutdown release).
    released_at_exit: AtomicU64,
    /// Key-ups skipped because this worker had not pressed that key.
    skipped_unheld_ups: AtomicU64,
    /// Set once the worker is gone, so the disconnect is warned about once.
    worker_gone_warned: AtomicBool,
    /// Key-ups and button-ups the queue had no room for. A dropped release
    /// leaves the key held on the X server, and nothing upstream retries it
    /// (the bridge forgets what it released), so the worker does: it takes
    /// these at its next look, once the queue has moved.
    parked: Mutex<Vec<Owed>>,
    /// Commands successfully queued, `Wake` included. Written by senders
    /// only after `try_send` succeeded.
    sent: AtomicU64,
    /// Parked releases the worker issued.
    retried_releases: AtomicU64,
    /// `release_held` asked the worker to release everything it pressed, once
    /// it has taken `release_all_after` commands.
    release_all_requested: AtomicBool,
    release_all_after: AtomicU64,
    /// Set by the worker as it exits: everything is released by then.
    worker_done: AtomicBool,
    /// `release_held` was called: the daemon is stopping, and a press sent
    /// from now on would be left down by the kill that follows.
    stopping: AtomicBool,
    /// How many such requests the worker has finished, with the condition
    /// variable `release_held` waits on.
    release_all_done: Mutex<u64>,
    release_all_cv: Condvar,
}

/// A release that did not fit the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parked {
    Key(u32),
    Button { button: u8, x: i16, y: i16 },
}

/// A parked release and the number of commands that had been queued when it
/// was dropped: it may be issued once the worker has taken that many, so
/// every command queued ahead of it (a press of the same key, say) has been
/// issued first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owed {
    release: Parked,
    after: u64,
}

impl Parked {
    /// The release `cmd` is, if it is one.
    fn of_release(cmd: &Cmd) -> Option<Self> {
        match *cmd {
            Cmd::Key(keysym, false) => Some(Self::Key(keysym)),
            Cmd::Button {
                x,
                y,
                button,
                down: false,
            } => Some(Self::Button { button, x, y }),
            _ => None,
        }
    }

    /// Whether a press `cmd` is for the key or button this release is for.
    fn is_pressed_by(&self, cmd: &Cmd) -> bool {
        match (*self, cmd) {
            (Self::Key(k), Cmd::Key(keysym, true)) => k == *keysym,
            (
                Self::Button { button, .. },
                Cmd::Button {
                    button: b,
                    down: true,
                    ..
                },
            ) => button == *b,
            _ => false,
        }
    }
}

impl Counters {
    fn parked(&self) -> std::sync::MutexGuard<'_, Vec<Owed>> {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep `cmd` for the worker to retry if it is a release.
    fn park_release(&self, cmd: &Cmd) {
        let Some(release) = Parked::of_release(cmd) else {
            return;
        };
        let mut parked = self.parked();
        if parked.len() < MAX_PARKED_RELEASES && !parked.iter().any(|o| o.release == release) {
            parked.push(Owed {
                release,
                after: self.sent.load(Ordering::Acquire),
            });
        }
    }

    /// A press of the same key or button supersedes a parked release of it:
    /// retried after the press, it would let the new press go. Returns what
    /// it removed, for [`restore_parked`](Self::restore_parked) if the press
    /// then does not make it into the queue.
    fn cancel_parked_for(&self, cmd: &Cmd) -> Vec<Owed> {
        if !matches!(cmd, Cmd::Key(_, true) | Cmd::Button { down: true, .. }) {
            return Vec::new();
        }
        let mut parked = self.parked();
        let (cancelled, kept): (Vec<_>, Vec<_>) =
            parked.drain(..).partition(|o| o.release.is_pressed_by(cmd));
        *parked = kept;
        cancelled
    }

    /// Put back what a press that was dropped had cancelled: the key is
    /// still down, and its release still owed.
    fn restore_parked(&self, cancelled: Vec<Owed>) {
        let mut parked = self.parked();
        for owed in cancelled {
            if parked.len() < MAX_PARKED_RELEASES
                && !parked.iter().any(|o| o.release == owed.release)
            {
                parked.push(owed);
            }
        }
    }

    /// Whether the worker has anything to do that is not a queued command.
    fn has_handle_requests(&self) -> bool {
        self.release_all_requested.load(Ordering::Acquire) || !self.parked().is_empty()
    }

    /// The releases the worker may issue now that it has taken `received`
    /// commands, removed from the parked set.
    fn take_due(&self, received: u64) -> Vec<Parked> {
        let mut parked = self.parked();
        let (due, later): (Vec<_>, Vec<_>) = parked.drain(..).partition(|o| o.after <= received);
        *parked = later;
        due.into_iter().map(|o| o.release).collect()
    }

    /// The worker finished a `release_held` request (or is gone).
    fn finish_release_all(&self) {
        *self
            .release_all_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        self.release_all_cv.notify_all();
    }
}

pub(crate) struct XTestInjector {
    /// `None` only inside `Drop`, which closes the channel first.
    tx: Option<SyncSender<Cmd>>,
    counters: Arc<Counters>,
    /// The worker sends `()` here after its last flush. `Receiver` is not
    /// `Sync` and the trait promises `Send + Sync`.
    done_rx: Mutex<Receiver<()>>,
}

impl XTestInjector {
    /// Connect to the local X server, confirm the XTEST extension is
    /// present and start the worker. Errors if no DISPLAY or XTEST is
    /// missing -- the caller (`X11Backend::new`) logs and continues with no
    /// injector.
    pub(crate) fn new(display: Option<&str>) -> Result<Self> {
        Self::with_idle_poll(display, IDLE_POLL)
    }

    /// [`new`](Self::new) with the idle worker's poll interval chosen (a test
    /// sets it far out, so that nothing but a command wakes the worker).
    fn with_idle_poll(display: Option<&str>, poll: Duration) -> Result<Self> {
        let display_env = display.unwrap_or("$DISPLAY").to_string();
        let (conn, screen_num) =
            x11rb::connect(display).map_err(|e| anyhow!("x11rb::connect: {e}"))?;
        let root = conn.setup().roots[screen_num].root;

        // Confirm XTEST extension is available.
        let ext = conn
            .query_extension(b"XTEST")
            .context("query_extension(XTEST)")?
            .reply()
            .context("XTEST query_extension reply")?;
        if !ext.present {
            return Err(anyhow!("XTEST extension not present on this Xorg build"));
        }

        let counters = Arc::new(Counters::default());
        let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = Worker {
            conn,
            root,
            keymap: Keymap::default(),
            pressed: HashMap::new(),
            held_keycodes: [false; 256],
            held_buttons: [false; 256],
            counters: Arc::clone(&counters),
            poll,
            received: 0,
            #[cfg(test)]
            syncs: Vec::new(),
        };
        std::thread::Builder::new()
            .name("xtest-inject".into())
            .spawn(move || worker.run(rx, done_tx))
            .context("spawn the xtest-inject worker")?;

        tracing::info!(
            display = %display_env,
            screen = screen_num,
            root = root,
            "XTestInjector connected"
        );

        Ok(Self {
            tx: Some(tx),
            counters,
            done_rx: Mutex::new(done_rx),
        })
    }

    /// Queue `cmd` without ever waiting for the worker. A full queue drops
    /// the command: blocking here would put the event loop back behind the
    /// X server.
    fn send(&self, cmd: Cmd) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let is_move = matches!(cmd, Cmd::Move(..));
        // Stopping: `release_held` is releasing everything, and a press from
        // now on would be left down by the kill that follows it.
        if self.counters.stopping.load(Ordering::Acquire)
            && matches!(cmd, Cmd::Key(_, true) | Cmd::Button { down: true, .. })
        {
            return;
        }
        let cancelled = self.counters.cancel_parked_for(&cmd);
        // Count first, so the worker's decrement cannot run ahead of it.
        let queued = self.counters.queued.fetch_add(1, Ordering::Relaxed);
        if is_move && queued >= MOVE_QUEUE_LIMIT {
            self.counters.queued.fetch_sub(1, Ordering::Relaxed);
            self.note_dropped_move();
            return;
        }
        match tx.try_send(cmd) {
            Ok(()) => {
                self.counters.sent.fetch_add(1, Ordering::Release);
            }
            Err(err) => {
                self.counters.queued.fetch_sub(1, Ordering::Relaxed);
                // A press that did not make it did not supersede anything.
                self.counters.restore_parked(cancelled);
                match err {
                    TrySendError::Full(Cmd::Move(..)) => self.note_dropped_move(),
                    TrySendError::Full(cmd) => {
                        self.counters.park_release(&cmd);
                        let n = self.counters.dropped_other.fetch_add(1, Ordering::Relaxed) + 1;
                        if should_log(n) {
                            tracing::warn!(
                                kind = cmd.kind(),
                                total = n,
                                "xtest-inject queue full; input command dropped"
                            );
                        }
                    }
                    TrySendError::Disconnected(_) => {
                        if !self
                            .counters
                            .worker_gone_warned
                            .swap(true, Ordering::Relaxed)
                        {
                            tracing::warn!(
                                "xtest-inject worker is gone (the X connection broke); input dropped"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A pointer move the queue had no room for. The next move supersedes
    /// it, so this is only worth a line (rate-limited) as the sign that the X
    /// server has stopped reading.
    fn note_dropped_move(&self) {
        let n = self.counters.dropped_moves.fetch_add(1, Ordering::Relaxed) + 1;
        if should_log(n) {
            tracing::warn!(
                total = n,
                "xtest-inject queue backed up; pointer moves dropped"
            );
        }
    }

    /// Test only: what the worker released at shutdown (valid after `Drop`).
    #[cfg(test)]
    fn released_at_exit(counters: &Counters) -> u64 {
        counters.released_at_exit.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn dropped_moves(&self) -> u64 {
        self.counters.dropped_moves.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn dropped_other(&self) -> u64 {
        self.counters.dropped_other.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn x11_errors(&self) -> u64 {
        self.counters.x11_errors.load(Ordering::Relaxed)
    }

    /// Test only: wait until every command queued so far has been processed
    /// by the X server. Returns `false` if the worker did not answer in `wait`.
    #[cfg(test)]
    fn sync(&self, wait: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        // Counted like any command: the worker takes one off the count per
        // command it receives.
        self.counters.queued.fetch_add(1, Ordering::Relaxed);
        self.tx
            .as_ref()
            .expect("not dropped")
            .send(Cmd::Sync(tx))
            .expect("worker alive");
        rx.recv_timeout(wait).is_ok()
    }
}

impl Drop for XTestInjector {
    fn drop(&mut self) {
        // Closing the channel lets the worker drain what is queued and
        // finish. Wait for it so a caller that drops the injector and then
        // looks at the X server sees every event, but never unbounded.
        drop(self.tx.take());
        let waited = self
            .done_rx
            .lock()
            .map(|rx| rx.recv_timeout(DROP_WAIT))
            .unwrap_or(Err(mpsc::RecvTimeoutError::Disconnected));
        if let Err(mpsc::RecvTimeoutError::Timeout) = waited {
            tracing::warn!(
                wait_ms = DROP_WAIT.as_millis() as u64,
                "xtest-inject worker did not finish in time; leaving it"
            );
        }
    }
}

impl InputInjector for XTestInjector {
    fn pointer_move(&self, x: i16, y: i16) {
        self.send(Cmd::Move(x, y));
    }

    fn pointer_button(&self, x: i16, y: i16, button: u8, down: bool) {
        self.send(Cmd::Button { x, y, button, down });
    }

    fn wheel(&self, dx: i16, dy: i16) {
        self.send(Cmd::Wheel(dx, dy));
    }

    fn key(&self, keysym: u32, down: bool) {
        self.send(Cmd::Key(keysym, down));
    }

    /// The daemon was asked to stop: a killed process runs no destructors and
    /// XTest presses outlive the connection, so ask the worker to release
    /// what it pressed and wait (bounded) for it.
    fn release_held(&self) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        self.counters.stopping.store(true, Ordering::Release);
        let before = *self
            .counters
            .release_all_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Served once the worker has taken what is queued now.
        self.counters.release_all_after.store(
            self.counters.sent.load(Ordering::Acquire) + 1,
            Ordering::Release,
        );
        self.counters
            .release_all_requested
            .store(true, Ordering::Release);
        // Wake an idle worker now (the `+ 1` above is this command). A full
        // queue means a busy one, which gets to the request after its batch.
        self.counters.queued.fetch_add(1, Ordering::Relaxed);
        match tx.try_send(Cmd::Wake) {
            Ok(()) => {
                self.counters.sent.fetch_add(1, Ordering::Release);
            }
            Err(err) => {
                self.counters.queued.fetch_sub(1, Ordering::Relaxed);
                if matches!(err, TrySendError::Disconnected(_)) {
                    // The worker is gone: it released what it held on its way out.
                    return;
                }
                // Full: the worker is behind. It takes `after - 1` commands
                // anyway, and the request is served at the batch after that.
                self.counters
                    .release_all_after
                    .fetch_sub(1, Ordering::AcqRel);
            }
        }
        let guard = self
            .counters
            .release_all_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (done, timeout) = self
            .counters
            .release_all_cv
            .wait_timeout_while(guard, RELEASE_WAIT, |done| {
                *done <= before && !self.counters.worker_done.load(Ordering::Acquire)
            })
            .unwrap_or_else(PoisonError::into_inner);
        drop(done);
        if timeout.timed_out() {
            tracing::warn!(
                wait_ms = RELEASE_WAIT.as_millis() as u64,
                "xtest-inject worker did not release held input in time; leaving it"
            );
        }
    }
}

/// The `keysym -> keycode` table of the X server's current keyboard mapping.
///
/// The whole map is fetched at most once per `MappingNotify` epoch, so once
/// it is loaded a keysym that is not in it is absent for good (until the
/// next notify): a client sending KeyDown for unmapped keysyms costs a hash
/// lookup, not a keymap round trip, per event.
#[derive(Default)]
struct Keymap {
    map: HashMap<u32, u8>,
    loaded: bool,
    /// How many times the whole keymap was fetched.
    #[cfg(test)]
    fetches: u32,
}

impl Keymap {
    /// The keycode for `keysym`, fetching the keymap first if this epoch has
    /// not yet. A failed fetch still counts as the epoch's one attempt: the
    /// alternative is a failing round trip per key event.
    fn lookup<C: Connection>(&mut self, conn: &C, keysym: u32) -> Option<u8> {
        if !self.loaded {
            self.loaded = true;
            #[cfg(test)]
            {
                self.fetches += 1;
            }
            self.fetch(conn);
        }
        self.map.get(&keysym).copied()
    }

    fn fetch<C: Connection>(&mut self, conn: &C) {
        let setup = conn.setup();
        let min_keycode = setup.min_keycode;
        let count = (setup.max_keycode - min_keycode) + 1;
        let reply = conn
            .get_keyboard_mapping(min_keycode, count)
            .map_err(|e| e.to_string())
            .and_then(|c| c.reply().map_err(|e| e.to_string()));
        let map = match reply {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(error = %e, "get_keyboard_mapping failed; keys are dropped until the mapping changes");
                return;
            }
        };
        let per = map.keysyms_per_keycode as usize;
        if per == 0 {
            return;
        }
        for (i, syms) in map.keysyms.chunks(per).enumerate() {
            let kc = min_keycode.wrapping_add(i as u8);
            for &sym in syms {
                if sym != 0 {
                    self.map.entry(sym).or_insert(kc);
                }
            }
        }
    }

    /// The server's mapping changed (a layout switch, `setxkbmap`): forget
    /// everything, refetch on the next lookup.
    fn invalidate(&mut self) {
        self.loaded = false;
        self.map.clear();
    }
}

/// Owns the X connection. Runs on the `xtest-inject` thread.
struct Worker {
    conn: RustConnection,
    root: u32,
    keymap: Keymap,
    /// The keycode each keysym was pressed with, until its key-up. A layout
    /// switch between a key-down and its key-up must not send the release to
    /// a different keycode and leave the first one held.
    pressed: HashMap<u32, u8>,
    /// Keycodes this worker has pressed and not released: what is really
    /// down on the X server. `pressed` is keyed by keysym and can be stale
    /// (a client's Shift+a goes down as `A` and comes up as `a`), so a repeat
    /// of a key-down reuses a keycode from it only while this says the
    /// keycode is still held.
    held_keycodes: [bool; 256],
    /// Pointer buttons this worker has pressed and not released (the wheel's
    /// press/release pairs are not tracked: they never stay down).
    held_buttons: [bool; 256],
    counters: Arc<Counters>,
    /// How long an idle worker waits before it looks at the handle's requests.
    poll: Duration,
    /// Commands taken from the queue so far, compared with `Owed::after`.
    received: u64,
    /// Test only: `Cmd::Sync` replies, released once the batch is flushed and
    /// its events are read.
    #[cfg(test)]
    syncs: Vec<mpsc::Sender<()>>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Cmd>, done_tx: mpsc::Sender<()>) {
        // Wait for the first command (or the poll interval: parked releases
        // and a `release_held` request are looked at then), then drain what
        // is already queued so a burst costs one flush, not one per event.
        'batches: loop {
            let first = match rx.recv_timeout(self.poll) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            // An idle wakeup with nothing asked of it does no X round trip.
            if first.is_none() && !self.counters.has_handle_requests() {
                continue;
            }
            // Read what the server sent while we were idle first: a
            // `MappingNotify` that arrived then must invalidate the keymap
            // before this batch looks keysyms up in it.
            self.drain_events();
            let mut issued = 0;
            let mut next = first;
            while let Some(cmd) = next.take() {
                self.counters.queued.fetch_sub(1, Ordering::Relaxed);
                self.received += 1;
                if let Err(e) = self.issue(cmd) {
                    tracing::warn!(error = %e, "xtest-inject: X connection failed; worker exiting");
                    break 'batches;
                }
                issued += 1;
                if issued < MAX_BATCH {
                    next = rx.try_recv().ok();
                }
            }
            // The handle's requests go after the commands that were queued
            // when they were made, never before: a press queued ahead of a
            // parked release must be down for the release to mean anything.
            // (Not after "the queue is empty": under a stream of commands
            // that never is, and a release would wait for ever.)
            match self.service_handle_requests() {
                Ok(n) => issued += n,
                Err(e) => {
                    tracing::warn!(error = %e, "xtest-inject: X connection failed; worker exiting");
                    break 'batches;
                }
            }
            if issued == 0 {
                continue;
            }
            if let Err(e) = self.conn.flush() {
                tracing::warn!(error = %e, "xtest-inject: x11 flush failed; worker exiting");
                break;
            }
            self.drain_events();
            #[cfg(test)]
            self.answer_syncs();
        }
        // The worker is ending: its channel closed (the bridge was dropped or
        // its loop ended) or the X connection failed. No session-end hook will
        // run for what is still down, and XTest presses are not released when
        // this connection closes, so release what this worker pressed. (A
        // daemon stopped by SIGTERM never gets here: `commands::stop` calls
        // `release_held` first.)
        self.release_held();
        // Whatever the exit, one last flush and a round trip -- the server has
        // then processed everything we sent -- and a look at the events, then
        // tell a waiting `Drop`. A wedged server blocks the round trip, and
        // `Drop` gives up on it after `DROP_WAIT`.
        let _ = self.conn.flush();
        let _ = self.conn.get_input_focus().map(|c| c.reply());
        self.drain_events();
        // A `release_held` still waiting has its answer: everything is released.
        self.counters.worker_done.store(true, Ordering::Release);
        self.counters.finish_release_all();
        let _ = done_tx.send(());
    }

    /// What the handle asked for outside the queue: retry the releases it
    /// had no room for, and (`release_held`) release everything held now.
    /// Returns how many X requests it issued.
    fn service_handle_requests(&mut self) -> Result<usize, x11rb::errors::ConnectionError> {
        let mut issued = 0;
        for release in self.counters.take_due(self.received) {
            self.counters
                .retried_releases
                .fetch_add(1, Ordering::Relaxed);
            match release {
                // A key-up for a key this worker does not hold is skipped by
                // `issue`, so a retry that raced the normal path is harmless.
                Parked::Key(keysym) => self.issue(Cmd::Key(keysym, false))?,
                Parked::Button { button, x, y } => {
                    if self.held_buttons[usize::from(button)] {
                        self.issue(Cmd::Button {
                            x,
                            y,
                            button,
                            down: false,
                        })?;
                    }
                }
            }
            issued += 1;
        }
        // The release-all request waits for the commands queued before it, so
        // that a press ahead of it is down, and released, when it runs.
        if self.counters.release_all_requested.load(Ordering::Acquire)
            && self.received >= self.counters.release_all_after.load(Ordering::Acquire)
            && self
                .counters
                .release_all_requested
                .swap(false, Ordering::AcqRel)
        {
            self.release_held();
            // The server has then processed every release, and the waiter
            // may go on to kill the process.
            let _ = self.conn.flush();
            let _ = self.conn.get_input_focus().map(|c| c.reply());
            self.drain_events();
            self.counters.finish_release_all();
        }
        Ok(issued)
    }

    /// Release every keycode and button this worker holds down. Errors are
    /// ignored: this runs on the way out, possibly on a broken connection.
    fn release_held(&mut self) {
        use x11rb::protocol::xproto::{BUTTON_RELEASE_EVENT, KEY_RELEASE_EVENT};
        let mut released = 0u32;
        for kc in 0..=255u8 {
            if std::mem::take(&mut self.held_keycodes[usize::from(kc)]) {
                let _ = self.fake(KEY_RELEASE_EVENT, kc, 0, 0);
                released += 1;
            }
        }
        for button in 0..=255u8 {
            if std::mem::take(&mut self.held_buttons[usize::from(button)]) {
                let _ = self.fake(BUTTON_RELEASE_EVENT, button, 0, 0);
                released += 1;
            }
        }
        self.pressed.clear();
        self.counters
            .released_at_exit
            .fetch_add(u64::from(released), Ordering::Relaxed);
        if released > 0 {
            tracing::info!(
                released,
                "xtest-inject: released input still held at shutdown"
            );
        }
    }

    /// Test only. A reply means the X server has *processed* every request of
    /// the batch (a round trip on this connection), and that any error or
    /// event they caused has been read here.
    #[cfg(test)]
    fn answer_syncs(&mut self) {
        if self.syncs.is_empty() {
            return;
        }
        let _ = self.conn.get_input_focus().map(|c| c.reply());
        self.drain_events();
        for tx in std::mem::take(&mut self.syncs) {
            let _ = tx.send(());
        }
    }

    /// Send one fake-input request. The cookie is dropped unchecked, so an
    /// X error arrives later as an `Event::Error`, read by `drain_events`.
    fn fake(
        &self,
        event: u8,
        detail: u8,
        x: i16,
        y: i16,
    ) -> Result<(), x11rb::errors::ConnectionError> {
        self.conn
            .xtest_fake_input(event, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)
            .map(drop)
    }

    fn issue(&mut self, cmd: Cmd) -> Result<(), x11rb::errors::ConnectionError> {
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
            MOTION_NOTIFY_EVENT,
        };
        // The daemon is stopping: a press that was already queued (or that
        // got past `send`'s check as it began) would be left down by the kill.
        if self.counters.stopping.load(Ordering::Acquire)
            && matches!(cmd, Cmd::Key(_, true) | Cmd::Button { down: true, .. })
        {
            return Ok(());
        }
        match cmd {
            Cmd::Move(x, y) => self.fake(MOTION_NOTIFY_EVENT, 0, x, y),
            Cmd::Button { x, y, button, down } => {
                // Move first so the click lands where the user expects, in
                // case a `pointermove` got coalesced away client-side.
                self.fake(MOTION_NOTIFY_EVENT, 0, x, y)?;
                self.held_buttons[usize::from(button)] = down;
                let event = if down {
                    BUTTON_PRESS_EVENT
                } else {
                    BUTTON_RELEASE_EVENT
                };
                self.fake(event, button, x, y)
            }
            Cmd::Wheel(dx, dy) => {
                // X11 wheel = button 4 (up) / 5 (down) / 6 (left) / 7
                // (right); one press+release pair per notch.
                let pairs =
                    |button: u8, count: u16| -> Result<(), x11rb::errors::ConnectionError> {
                        for _ in 0..count.min(MAX_WHEEL_NOTCHES) {
                            self.fake(BUTTON_PRESS_EVENT, button, 0, 0)?;
                            self.fake(BUTTON_RELEASE_EVENT, button, 0, 0)?;
                        }
                        Ok(())
                    };
                if dy < 0 {
                    pairs(4, dy.unsigned_abs())?;
                } else if dy > 0 {
                    pairs(5, dy as u16)?;
                }
                if dx < 0 {
                    pairs(6, dx.unsigned_abs())?;
                } else if dx > 0 {
                    pairs(7, dx as u16)?;
                }
                Ok(())
            }
            Cmd::Key(keysym, down) => {
                // A release goes to the keycode the press used, whatever the
                // keymap says now.
                let keycode = if down {
                    // An auto-repeat is another key-down for a key already
                    // held: keep its keycode even if the layout switched
                    // since, or the key-up would release only the new one.
                    self.pressed
                        .get(&keysym)
                        .copied()
                        .filter(|&kc| self.held_keycodes[usize::from(kc)])
                        .or_else(|| self.keymap.lookup(&self.conn, keysym))
                } else {
                    self.pressed
                        .get(&keysym)
                        .copied()
                        .or_else(|| self.keymap.lookup(&self.conn, keysym))
                };
                // An up for a keycode this worker has not pressed is not ours
                // to send: nothing of the remote's is down there, and the key
                // may be one the operator is holding. (A shifted key's up can
                // arrive under another keysym, and a client can send a stray
                // up.)
                if let Some(kc) = keycode {
                    if !down && !self.held_keycodes[usize::from(kc)] {
                        self.pressed.remove(&keysym);
                        self.counters
                            .skipped_unheld_ups
                            .fetch_add(1, Ordering::Relaxed);
                        return Ok(());
                    }
                }
                let Some(keycode) = keycode else {
                    let n = self
                        .counters
                        .unmapped_keysyms
                        .fetch_add(1, Ordering::Relaxed)
                        + 1;
                    // Never the keysym at warn: it is what the operator typed
                    // (see the INPUT arm of `dispatch_feedback_bytes`).
                    if should_log(n) {
                        tracing::warn!(total = n, "no keycode for keysym; skipping key event");
                    } else {
                        tracing::debug!(total = n, "no keycode for keysym; skipping key event");
                    }
                    return Ok(());
                };
                let event = if down {
                    self.pressed.insert(keysym, keycode);
                    self.held_keycodes[usize::from(keycode)] = true;
                    KEY_PRESS_EVENT
                } else {
                    self.pressed.remove(&keysym);
                    self.held_keycodes[usize::from(keycode)] = false;
                    KEY_RELEASE_EVENT
                };
                self.fake(event, keycode, 0, 0)
            }
            Cmd::Wake => Ok(()),
            #[cfg(test)]
            Cmd::Sync(tx) => {
                self.syncs.push(tx);
                Ok(())
            }
        }
    }

    /// Read back what the X server sent since the last batch: request errors
    /// (rate-limited warn) and `MappingNotify` (the keymap changed).
    fn drain_events(&mut self) {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::Error(e))) => {
                    let n = self.counters.x11_errors.fetch_add(1, Ordering::Relaxed) + 1;
                    if should_log(n) {
                        // Not `{e:?}`: `bad_value` is the keycode or button, which
                        // is what the operator pressed.
                        tracing::warn!(
                            kind = ?e.error_kind,
                            major = e.major_opcode,
                            minor = e.minor_opcode,
                            total = n,
                            "xtest_fake_input X11 error"
                        );
                    }
                }
                Ok(Some(Event::MappingNotify(_))) => self.keymap.invalidate(),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "xtest-inject: reading X events failed");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::x11::test_support::PrivateXvfb;
    use x11rb::protocol::xproto::{ChangeWindowAttributesAux, EventMask};

    /// The releases parked, without their queue positions.
    fn parked_releases(counters: &Counters) -> Vec<Parked> {
        counters.parked().iter().map(|o| o.release).collect()
    }

    /// Hang bound for the "returns without waiting" test: far above what
    /// try_send needs, far below "forever".
    const BOUND: Duration = Duration::from_secs(5);

    fn xvfb() -> PrivateXvfb {
        PrivateXvfb::spawn(&["-screen", "0", "800x600x24"])
    }

    fn injector(x: &PrivateXvfb) -> XTestInjector {
        XTestInjector::new(Some(x.display())).expect("XTestInjector on a private Xvfb")
    }

    /// A second connection to the same server, the test's eyes.
    fn observer(x: &PrivateXvfb) -> (RustConnection, u32) {
        let (conn, screen) = x11rb::connect(Some(x.display())).expect("observer connect");
        let root = conn.setup().roots[screen].root;
        (conn, root)
    }

    /// Whether keycode `kc` is down, from `query_keymap`.
    fn key_down(conn: &RustConnection, kc: u8) -> bool {
        let keys = conn
            .query_keymap()
            .expect("query_keymap")
            .reply()
            .expect("query_keymap reply")
            .keys;
        keys[(kc / 8) as usize] & (1 << (kc % 8)) != 0
    }

    // ------------------------------------------------------------------
    // AV-3: the trait calls never wait on the X server.
    // ------------------------------------------------------------------

    /// The discriminating properties: with the X server stopped, a flood of
    /// trait calls still returns, and the flood of moves does not crowd out
    /// the key events behind it. With synchronous injection (the old
    /// `cookie.check()` per event, or a blocking `send` into a full queue) the
    /// first call that has to write to a full socket never returns.
    #[test]
    fn injector_calls_return_without_waiting_for_the_x_server() {
        let x = xvfb();
        let inj = injector(&x);
        // Make sure the worker is up and has its extension info before the
        // server stops, so what follows is the stalled-server case.
        assert!(inj.sync(BOUND), "premise: the worker answers a live server");

        let pid = x.pid() as libc::pid_t;
        // SAFETY: `pid` is the Xvfb child this test spawned and still owns.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0, "SIGSTOP Xvfb");

        let inj = Arc::new(inj);
        let flood = {
            let inj = Arc::clone(&inj);
            let (done_tx, done_rx) = mpsc::channel::<(bool, u64)>();
            std::thread::spawn(move || {
                // Move until the worker is provably stalled: a whole round of
                // moves refused, after a pause in which a working worker would
                // have freed slots.
                let mut stalled = false;
                for _ in 0..200 {
                    let before = inj.dropped_moves();
                    for i in 0..5_000u32 {
                        let c = (i % 30_000) as i16;
                        inj.pointer_move(c, c);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    if inj.dropped_moves() - before == 5_000 {
                        stalled = true;
                        break;
                    }
                }
                // Human-rate input now, behind the flood of moves.
                for _ in 0..100 {
                    inj.key(0x61, true);
                    inj.key(0x61, false);
                }
                let dropped_keys = inj.dropped_other();
                // Then enough non-move commands to fill the whole queue: the
                // call that finds it full must drop, not wait.
                for _ in 0..QUEUE_CAPACITY + 1_000 {
                    inj.wheel(0, 1);
                }
                let _ = done_tx.send((stalled, dropped_keys));
            });
            done_rx
        };
        // A wall-clock bound on real threads: virtual time cannot see a
        // thread blocked on a stopped process.
        let returned = flood.recv_timeout(BOUND);

        // SAFETY: as above. Resume before asserting, so a failure does not
        // leave a stopped Xvfb for `PrivateXvfb::drop` to wait on forever.
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let (stalled, dropped_keys) = returned.expect(
            "thousands of moves and a full queue of other commands must return within the bound while the X server is stopped",
        );
        assert!(
            stalled,
            "premise: the worker stalled and the queue filled with moves"
        );
        assert!(inj.dropped_moves() > 0, "premise: moves were refused");
        assert_eq!(
            dropped_keys, 0,
            "pointer moves must leave room for key events: a dropped key-up leaves the key held"
        );
        assert!(
            inj.dropped_other() > 0,
            "premise: the queue really filled with non-move commands, and the overflow was dropped"
        );
    }

    // ------------------------------------------------------------------
    // AV-4 follow-ups: a release the queue had no room for is retried, and
    // `release_held` releases everything for a daemon that is stopping.
    // ------------------------------------------------------------------

    /// With the X server stopped the worker stops reading its queue, the queue
    /// fills, and a key-up is dropped. Nothing upstream retries it (the bridge
    /// forgot the key when it sent the release), so the key stayed down on the
    /// X server until the daemon exited. The injector parks the dropped
    /// release and the worker issues it once the queue moves.
    #[test]
    fn a_release_the_full_queue_dropped_is_retried_once_the_queue_moves() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, b, s) = spare(&obs);
        let s2 = s + 1;
        bind(&obs, a, s);
        bind(&obs, b, s2);

        let inj = injector(&x);
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a), "premise: the key is held");

        let pid = x.pid() as libc::pid_t;
        // SAFETY: `pid` is the Xvfb child this test spawned and still owns.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0, "SIGSTOP Xvfb");
        // Stall the worker, then fill what is left of the queue with
        // commands that are not moves.
        let mut stalled = false;
        for _ in 0..200 {
            let before = inj.dropped_moves();
            for i in 0..5_000u32 {
                let c = (i % 30_000) as i16;
                inj.pointer_move(c, c);
            }
            std::thread::sleep(Duration::from_millis(10));
            if inj.dropped_moves() - before == 5_000 {
                stalled = true;
                break;
            }
        }
        // A second key goes down while the worker is stalled: queued, not yet
        // issued. Its release will be dropped like the first's, and the retry
        // must not run ahead of the press it undoes.
        inj.key(s2, true);
        for _ in 0..QUEUE_CAPACITY + 1_000 {
            inj.wheel(0, 1);
        }
        let dropped = inj.dropped_other();
        inj.key(s, false);
        inj.key(s2, false);
        let found_full = inj.dropped_other() == dropped + 2;
        let parked = inj.counters.parked().len();
        // A press the full queue also drops supersedes nothing: the release
        // it would have cancelled stays owed.
        inj.key(s, true);
        let parked_after_dropped_press = inj.counters.parked().len();

        // SAFETY: as above. Resume before asserting, so a failure does not
        // leave a stopped Xvfb for `PrivateXvfb::drop` to wait on forever.
        unsafe { libc::kill(pid, libc::SIGCONT) };
        assert!(stalled, "premise: the worker stalled");
        assert!(found_full, "premise: the key-up found the queue full");
        assert_eq!(parked, 2, "the dropped releases were parked");
        assert_eq!(
            parked_after_dropped_press, 2,
            "a press that was itself dropped kept the release owed"
        );

        // The injector is alive throughout: a release on drop would hide the
        // bug (the worker releases what it held on its way out).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while (key_down(&obs, a) || key_down(&obs, b)) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        // Past the queue's backlog: the press of the second key was issued
        // (the worker has seen both keycodes), so a retry that ran first
        // would have left it down.
        let (a_up, b_up) = (!key_down(&obs, a), !key_down(&obs, b));
        let retried = inj.counters.retried_releases.load(Ordering::Relaxed);
        drop(inj);
        assert!(a_up, "the dropped key-up was retried");
        assert!(
            b_up,
            "a key pressed while queued is released after its press"
        );
        assert_eq!(retried, 2);
    }

    /// A press of the same key supersedes a parked release of it: retried
    /// after the press, the release would let the new press go.
    #[test]
    fn a_press_cancels_the_parked_release_of_the_same_key_or_button() {
        let counters = Counters::default();
        let up = |k| Cmd::Key(k, false);
        let down = |k| Cmd::Key(k, true);
        let button = |b, d| Cmd::Button {
            x: 1,
            y: 2,
            button: b,
            down: d,
        };
        counters.park_release(&up(7));
        counters.park_release(&up(7));
        counters.park_release(&up(8));
        counters.park_release(&button(1, false));
        counters.park_release(&Cmd::Move(0, 0));
        counters.park_release(&down(9));
        assert_eq!(counters.parked().len(), 3, "deduplicated; only releases");

        counters.cancel_parked_for(&Cmd::Move(0, 0));
        counters.cancel_parked_for(&up(7));
        assert_eq!(counters.parked().len(), 3, "only a press cancels");
        counters.cancel_parked_for(&down(7));
        assert_eq!(
            parked_releases(&counters).as_slice(),
            &[
                Parked::Key(8),
                Parked::Button {
                    button: 1,
                    x: 1,
                    y: 2
                },
            ]
        );
        counters.cancel_parked_for(&button(1, true));
        assert_eq!(parked_releases(&counters).as_slice(), &[Parked::Key(8)]);

        for k in 0..2 * MAX_PARKED_RELEASES as u32 {
            counters.park_release(&up(1000 + k));
        }
        assert_eq!(counters.parked().len(), MAX_PARKED_RELEASES, "bounded");
    }

    /// The wiring of the above, with the worker's poll set so far out that
    /// only a command wakes it: a press sent through the trait supersedes the
    /// parked release of that key, so the worker's retry (which runs after the
    /// press) does not let the new press go.
    #[test]
    fn a_key_down_through_the_trait_supersedes_the_parked_release() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);
        let inj = XTestInjector::with_idle_poll(Some(x.display()), Duration::from_secs(3600))
            .expect("XTestInjector on a private Xvfb");
        assert!(inj.sync(BOUND));

        inj.counters.park_release(&Cmd::Key(s, false));
        assert_eq!(inj.counters.parked().len(), 1, "premise: parked");
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(
            key_down(&obs, a),
            "the press stands: the stale release did not run"
        );
        assert!(inj.counters.parked().is_empty());
        assert_eq!(inj.counters.retried_releases.load(Ordering::Relaxed), 0);
    }

    /// A press that did not make it into the queue supersedes nothing: the
    /// key it was for is still down, and its release still owed.
    #[test]
    fn a_dropped_press_leaves_the_parked_release_in_place() {
        let counters = Counters::default();
        counters.park_release(&Cmd::Key(7, false));
        let cancelled = counters.cancel_parked_for(&Cmd::Key(7, true));
        assert!(counters.parked().is_empty());
        counters.restore_parked(cancelled);
        assert_eq!(parked_releases(&counters).as_slice(), &[Parked::Key(7)]);
        // Nothing cancelled, nothing restored.
        counters.restore_parked(counters.cancel_parked_for(&Cmd::Key(8, true)));
        assert_eq!(counters.parked().len(), 1);
    }

    /// A parked release is due once the worker has taken every command that
    /// was queued when it was dropped, not before, and not only when the queue
    /// is empty: a queue that never empties must not starve it.
    #[test]
    fn a_parked_release_is_due_once_the_commands_ahead_of_it_were_taken() {
        let counters = Counters::default();
        counters.sent.store(5, Ordering::Release);
        counters.park_release(&Cmd::Key(1, false));
        counters.sent.store(9, Ordering::Release);
        counters.park_release(&Cmd::Key(2, false));
        assert!(
            counters.take_due(4).is_empty(),
            "commands ahead of both are untaken"
        );
        assert_eq!(counters.take_due(5), vec![Parked::Key(1)]);
        assert_eq!(
            counters.take_due(8),
            vec![],
            "the second is still behind its commands"
        );
        assert_eq!(counters.take_due(9), vec![Parked::Key(2)]);
        assert!(counters.parked().is_empty());
    }

    /// A press that is already in the queue when `release_held` starts is not
    /// issued after it: the worker drops presses once the daemon is stopping.
    #[test]
    fn a_press_already_queued_when_the_daemon_stops_is_not_issued() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);
        let inj = XTestInjector::with_idle_poll(Some(x.display()), Duration::from_secs(3600))
            .expect("XTestInjector on a private Xvfb");
        assert!(inj.sync(BOUND));
        inj.release_held();
        // Past `send`'s own check, as a press that raced the stop would be.
        inj.counters.queued.fetch_add(1, Ordering::Relaxed);
        inj.tx
            .as_ref()
            .expect("not dropped")
            .send(Cmd::Key(s, true))
            .expect("worker alive");
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, a), "the press was not issued");
    }

    /// The daemon is stopping: `release_held` releases what the worker
    /// pressed and returns once the X server has processed it, without the
    /// injector being dropped (a process killed by a signal drops nothing).
    #[test]
    fn release_held_releases_a_key_and_a_button_without_dropping_the_injector() {
        use x11rb::protocol::xproto::KeyButMask;
        let x = xvfb();
        let (obs, root) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);
        let button1_down = |obs: &RustConnection| {
            let reply = obs.query_pointer(root).unwrap().reply().unwrap();
            reply.mask.contains(KeyButMask::BUTTON1)
        };

        let inj = injector(&x);
        inj.key(s, true);
        inj.pointer_button(10, 10, 1, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a), "premise: the key is held");
        assert!(button1_down(&obs), "premise: button 1 is held");

        let started = std::time::Instant::now();
        inj.release_held();
        let took = std::time::Instant::now().saturating_duration_since(started);

        // No sync, no drop: the call itself waited for the X server.
        assert!(!key_down(&obs, a), "the key was released");
        assert!(!button1_down(&obs), "button 1 was released");
        assert!(
            took < RELEASE_WAIT,
            "an idle worker answers at once ({took:?})"
        );
        let counters = inj.counters.clone();
        assert_eq!(XTestInjector::released_at_exit(&counters), 2);
        // The daemon is stopping: a press sent now would outlive the kill.
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, a), "no press after release_held");
        // Held state is cleared: dropping releases nothing more.
        drop(inj);
        assert_eq!(XTestInjector::released_at_exit(&counters), 2);
    }

    /// A stalled X server must not hold the daemon's shutdown: the worker
    /// blocks on its round trip, and `release_held` gives up after its bound.
    #[test]
    fn release_held_gives_up_on_a_stalled_x_server() {
        let x = xvfb();
        let inj = injector(&x);
        assert!(inj.sync(BOUND), "premise: the worker answers a live server");
        let pid = x.pid() as libc::pid_t;
        // SAFETY: `pid` is the Xvfb child this test spawned and still owns.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0, "SIGSTOP Xvfb");
        let started = std::time::Instant::now();
        inj.release_held();
        let took = std::time::Instant::now().saturating_duration_since(started);
        // SAFETY: as above.
        unsafe { libc::kill(pid, libc::SIGCONT) };
        assert!(
            took >= RELEASE_WAIT && took < RELEASE_WAIT * 4,
            "returned after the bound, not never ({took:?})"
        );
    }

    /// The wheel is bounded in the worker even if a caller skips the library
    /// clamp: one `i16::MIN` becomes at most 16 clicks, not 32768.
    #[test]
    fn wheel_of_minus_32768_sends_at_most_the_cap() {
        let x = xvfb();
        let (obs, root) = observer(&x);
        obs.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
        )
        .expect("select")
        .check()
        .expect("select BUTTON_PRESS on root");

        let inj = injector(&x);
        inj.wheel(0, i16::MIN);
        drop(inj); // waits for the worker's last flush
        obs.get_input_focus().unwrap().reply().unwrap(); // the server has sent what it will

        let mut presses = 0u32;
        while let Some(ev) = obs.poll_for_event().expect("poll") {
            if let Event::ButtonPress(b) = ev {
                if b.detail == 4 {
                    presses += 1;
                }
            }
        }
        assert!(
            (1..=u32::from(MAX_WHEEL_NOTCHES)).contains(&presses),
            "button 4 pressed {presses} times; want 1..={MAX_WHEEL_NOTCHES}"
        );
    }

    /// An X error from a request whose cookie nobody checks is read back as
    /// an event, counted, and does not stop the worker.
    #[test]
    fn an_x_error_is_counted_and_the_worker_carries_on() {
        let x = xvfb();
        let inj = injector(&x);
        // Button 0 is not a button: XTest answers BadValue.
        inj.pointer_button(1, 1, 0, true);
        // `sync` returns after the server processed the request and the error
        // it caused was read back.
        assert!(inj.sync(BOUND));
        assert_eq!(inj.x11_errors(), 1, "the BadValue was read back");
        // Still alive: a later command is processed.
        inj.pointer_move(3, 3);
        assert!(inj.sync(BOUND), "the worker survived the error");
    }

    // ------------------------------------------------------------------
    // AV-6: the keymap follows MappingNotify and is fetched once per epoch.
    // ------------------------------------------------------------------

    /// Two keycodes with no keysym in the live map, and a keysym nothing
    /// maps. The test rebinds these, so it checks they are really spare.
    fn spare(conn: &RustConnection) -> (u8, u8, u32) {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = conn
            .get_keyboard_mapping(min, max - min + 1)
            .unwrap()
            .reply()
            .unwrap();
        let per = map.keysyms_per_keycode as usize;
        let free: Vec<u8> = map
            .keysyms
            .chunks(per)
            .enumerate()
            .filter(|(_, syms)| syms.iter().all(|&s| s == 0))
            .map(|(i, _)| min + i as u8)
            .collect();
        assert!(free.len() >= 2, "Xvfb has two unused keycodes");
        let keysym = 0x0100_e123; // Unicode private use area: nobody maps it.
        assert!(
            !map.keysyms.contains(&keysym),
            "premise: keysym is unmapped"
        );
        (free[0], free[1], keysym)
    }

    fn bind(conn: &RustConnection, keycode: u8, keysym: u32) {
        conn.change_keyboard_mapping(1, keycode, 1, &[keysym])
            .unwrap()
            .check()
            .unwrap();
        // The round trip guarantees the server has queued MappingNotify to
        // every client before this returns.
        conn.get_input_focus().unwrap().reply().unwrap();
    }

    #[test]
    fn a_remapped_keysym_follows_the_mapping() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        // Twice: the first fake input makes the server announce its new XTest
        // device with a MappingNotify, which empties the worker's keymap. The
        // second round loads it again, so the worker really holds S -> A
        // (a stale table is what the switch below must replace).
        for _ in 0..2 {
            inj.key(s, true);
            assert!(inj.sync(BOUND));
            assert!(key_down(&obs, a), "premise: S is on keycode A");
            inj.key(s, false);
            assert!(inj.sync(BOUND));
            assert!(!key_down(&obs, a));
        }

        // The layout switches: S moves from A to B.
        bind(&obs, a, 0);
        bind(&obs, b, s);

        // `bind` round-tripped, but the server writes each client's pending
        // events in its own flush pass, so the injector may not have the
        // MappingNotify yet. Retry (releasing a stale press) until the new
        // mapping is seen: a worker that never reads it never gets there.
        for _ in 0..100 {
            inj.key(s, true);
            assert!(inj.sync(BOUND));
            if key_down(&obs, b) {
                break;
            }
            inj.key(s, false);
            assert!(inj.sync(BOUND));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(key_down(&obs, b), "S moved to keycode B");
        assert!(!key_down(&obs, a), "and A must not be pressed");
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, b));
    }

    /// XTest presses are not released when the injecting connection closes,
    /// and a channel that closes means no session-end hook will run (the
    /// daemon is exiting): the worker releases what it pressed.
    #[test]
    fn dropping_the_injector_releases_pressed_keys() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a), "premise: the key is held");

        let counters = inj.counters.clone();
        drop(inj); // waits for the worker's final flush

        assert!(!key_down(&obs, a), "the key was released on drop");
        assert_eq!(XTestInjector::released_at_exit(&counters), 1);
    }

    #[test]
    fn dropping_the_injector_releases_a_pressed_button() {
        use x11rb::protocol::xproto::KeyButMask;
        let x = xvfb();
        let (obs, root) = observer(&x);
        let button1_down = |obs: &RustConnection| {
            let reply = obs.query_pointer(root).unwrap().reply().unwrap();
            reply.mask.contains(KeyButMask::BUTTON1)
        };

        let inj = injector(&x);
        inj.pointer_button(10, 10, 1, true);
        assert!(inj.sync(BOUND));
        assert!(button1_down(&obs), "premise: button 1 is held");

        drop(inj);

        assert!(!button1_down(&obs), "button 1 was released on drop");
    }

    /// A key that was released normally is not released again on drop, and a
    /// drop with nothing held sends nothing.
    #[test]
    fn dropping_the_injector_after_a_release_sends_no_spurious_release() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        inj.key(s, true);
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        let counters = inj.counters.clone();
        drop(inj);
        assert_eq!(
            XTestInjector::released_at_exit(&counters),
            0,
            "nothing is held after the key-up, so nothing is released"
        );
    }

    /// A key-up for a key this worker never pressed (a client's stray up, or
    /// the session-end release of a shifted key tracked under its other
    /// keysym) is not sent: nothing of the remote's is down there.
    #[test]
    fn a_key_up_for_a_key_never_pressed_is_not_sent() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, _b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        let skipped = |inj: &XTestInjector| inj.counters.skipped_unheld_ups.load(Ordering::Relaxed);
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        assert_eq!(skipped(&inj), 1, "a stray up is skipped");

        // A press and its release are both sent.
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a));
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, a));
        assert_eq!(skipped(&inj), 1, "a matched up is not skipped");
    }

    /// An auto-repeat is another key-down for a key already held. A layout
    /// switch between the first and the repeat must not move the key to the
    /// new keycode, or its key-up releases only that one and the first
    /// stays held.
    #[test]
    fn a_repeated_key_down_after_a_layout_switch_keeps_the_pressed_keycode() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a), "premise: S is held on keycode A");

        bind(&obs, a, 0);
        bind(&obs, b, s);
        // Let the server deliver the MappingNotify, so the worker holds the
        // new map when the repeat arrives (the mutation this guards needs it).
        std::thread::sleep(Duration::from_millis(100));
        inj.sync(BOUND);

        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, b), "the repeat stays on keycode A");
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, a), "the key-up releases A");
        assert!(!key_down(&obs, b));
    }

    /// A layout switch between a key-down and its key-up must release the
    /// keycode that was pressed, not the one the new mapping names.
    #[test]
    fn a_key_up_after_a_layout_switch_releases_the_pressed_keycode() {
        let x = xvfb();
        let (obs, _) = observer(&x);
        let (a, b, s) = spare(&obs);
        bind(&obs, a, s);

        let inj = injector(&x);
        inj.key(s, true);
        assert!(inj.sync(BOUND));
        assert!(key_down(&obs, a), "premise: S is held on keycode A");

        bind(&obs, a, 0);
        bind(&obs, b, s);
        inj.key(s, false);
        assert!(inj.sync(BOUND));
        assert!(!key_down(&obs, a), "A, the keycode pressed, is released");
        assert!(!key_down(&obs, b), "and B was never pressed");
    }

    #[test]
    fn an_unmapped_keysym_fetches_the_keymap_once() {
        let x = xvfb();
        let (conn, _) = observer(&x);
        let (_, _, unmapped) = spare(&conn);
        let mut km = Keymap::default();
        for _ in 0..100 {
            assert_eq!(km.lookup(&conn, unmapped), None);
        }
        assert_eq!(km.fetches, 1, "100 misses, one fetch");

        // A mapping change re-arms exactly one more.
        km.invalidate();
        assert_eq!(km.lookup(&conn, unmapped), None);
        assert_eq!(km.lookup(&conn, unmapped), None);
        assert_eq!(km.fetches, 2);

        // And a mapped keysym is found (the map really loaded).
        assert!(km.lookup(&conn, 0x61).is_some(), "'a' is on some keycode");
        assert_eq!(km.fetches, 2);
    }
}
