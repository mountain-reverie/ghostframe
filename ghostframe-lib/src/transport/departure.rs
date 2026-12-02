// SPDX-License-Identifier: AGPL-3.0-or-later
//! F2: the departure tracker. Tells the rest of the transport when each
//! datagram left quinn's send FIFO for the wire.
//!
//! # What quinn guarantees (quinn-proto 0.11.19, the version in `Cargo.lock`)
//!
//! - The queue is strictly FIFO. `Datagrams::send` appends with `push_back`;
//!   `DatagramState::write` takes the head with `pop_front` and, when it does
//!   not fit the packet being built, puts it back with `push_front` and stops,
//!   so a small datagram never overtakes a large one that did not fit.
//! - The queue's accounting is its **memory**, not its payload: since
//!   0.11.19 each queued datagram costs `size_of::<Datagram>()` on top of its
//!   length (`DatagramBuffer::memory_used`), and `send_buffer_space()` also
//!   reserves one more `size_of::<Datagram>()` for the datagram being offered:
//!
//!   ```text
//!   send_buffer_space() = capacity - (payload + n * D) - D        (D = size_of::<Datagram>())
//!   ```
//!
//!   so `capacity - send_buffer_space()` reads `D` on an empty queue, and is
//!   not the queued payload (before 0.11.19 it was). [`fifo_bytes`] undoes the
//!   reserved `D`, which leaves the queue's memory `M = payload + n * D`.
//!   Exact except within `D` bytes of a full buffer: a send is accepted while
//!   `M_before + len + D <= capacity`, so `M` can reach `capacity`, and then
//!   `send_buffer_space()` has saturated at zero and the reading is
//!   `capacity - D`, low by up to `D`. That cannot hurt stamping (a datagram
//!   that has not left is at least `D` past what the reading says has), only
//!   `cum_departed` and the queued-payload reading, by at most `D`; admission
//!   keeps the FIFO far below it, and the 16 MiB default buffer is never near.
//! - `M` falls by a datagram's cost in one place that matters, in the same
//!   call as the `pop_front`, immediately before the frame is encoded into the
//!   packet. That call sits in `populate_packet`'s DATAGRAM section, which
//!   `poll_transmit` calls and then finishes the packet; nothing abandons a
//!   packet between the two. So the datagrams a `poll_transmit` batch wrote
//!   are exactly the ones whose cost left `M` during it.
//! - It rises only in `send`, after the `Blocked` check.
//!
//! So the tracker mirrors the queue in memory units. With `cum_enqueued` the
//! session's cumulative accepted payload count and `n` the datagrams accepted,
//! `departed = cum_enqueued + n * D - M` is the memory that has left, and a
//! datagram whose `cum_end <= departed` has departed.
//!
//! Two places lower the count without a departure:
//!
//! - `send(.., drop = true)` pops the front unsent to make room. This crate
//!   always passes `drop = false` (`WebTransportServer::send_datagram`), so a
//!   full buffer is `Blocked`, and a `Blocked` datagram is never mirrored
//!   because it was never queued.
//! - `drop_oversized` discards queued datagrams longer than `max_size()`
//!   (a datagram of exactly `max_size()` bytes stays; quinn-proto before
//!   0.11.19 dropped it too). Left alone they read as departed, and so would
//!   any behind them up to the dropped memory. quinn runs it on an MTU black
//!   hole, and, since 0.11.19, on a path migration (which `QuicServer` turns
//!   off: `.migration(false)`) and in the public `path_changed` (never called
//!   here). The bridge looks after each quinn call that can detect a black
//!   hole (`check_black_hole`): on a rise of `black_holes_detected` it calls
//!   [`DepartureTracker::discard_oversized`], which removes the same entries
//!   and moves the arithmetic. Their transmissions are handed back to the
//!   caller, who stamps them (the loss machinery still needs them to leave
//!   the ledger) and marks them local.
//!
//! The unit test below runs against a real `Connection` and cross-checks the
//! mirror against quinn's own `frame_tx.datagram` count, which counts frames
//! written into packets and is independent of the queue accounting.
//!
//! # Granularity
//!
//! One poll: every datagram that left during one `drain_outbound` shares that
//! drain's stamp. quinn paces inside a turn, so this is at most about one
//! pacing interval coarse.
//!
//! # Cost
//!
//! Amortised O(1) per datagram. The deque is bounded by the FIFO's depth,
//! which admission bounds; [`TRACKER_CAP`] is a backstop only.

use crate::transport::instruments::LagHistogram;
use std::collections::VecDeque;
use std::time::Instant;

/// Most entries the tracker holds. The FIFO itself is bounded by quinn's send
/// buffer and, far below that, by admission; this is a backstop so a quinn
/// behaviour the module comment does not model cannot grow memory without
/// bound. An entry pushed out by it is handed back to the caller to be
/// treated as departed, never dropped silently.
pub(crate) const TRACKER_CAP: usize = 1 << 18;

/// What quinn-proto charges its datagram send buffer for each queued datagram
/// on top of the payload (`size_of::<Datagram>()`, a `Bytes`: 32 bytes on a
/// 64-bit target), and reserves once more for the datagram being offered.
pub(crate) const FIFO_DATAGRAM_OVERHEAD: usize = std::mem::size_of::<quinn_proto::Datagram>();

/// The memory quinn's datagram FIFO holds, from the send buffer's `capacity`
/// and `Datagrams::send_buffer_space()`: the payload plus
/// [`FIFO_DATAGRAM_OVERHEAD`] per queued datagram, `0` when empty. Every
/// reading of the FIFO's depth goes through here: `capacity - space` alone
/// reads one overhead on an empty queue (quinn-proto 0.11.19). Low by up to
/// one overhead within that of a full buffer (see the module docs).
pub(crate) fn fifo_bytes(capacity: usize, space: usize) -> usize {
    capacity
        .saturating_sub(space)
        .saturating_sub(FIFO_DATAGRAM_OVERHEAD)
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    /// The session's cumulative accepted memory (payload plus
    /// [`FIFO_DATAGRAM_OVERHEAD`] per datagram) including this datagram.
    cum_end: u64,
    /// The datagram's payload length (0: not known, the first of a session).
    len: u32,
    enqueued_at: Instant,
    /// The transmission this datagram carries, if it is one the ledger
    /// tracks. Datagrams that are not (H.264, control) are mirrored
    /// all the same so the FIFO order is complete, but name no transmission.
    wire_seq: Option<u32>,
}

/// A mirror of quinn's datagram FIFO that stamps each datagram when it
/// leaves it.
#[derive(Debug, Default)]
pub struct DepartureTracker {
    q: VecDeque<Entry>,
    /// Enqueue-to-departure lag of everything stamped.
    pub lag: LagHistogram,
    /// Entries pushed out unstamped because the tracker hit [`TRACKER_CAP`].
    pub overflowed: u64,
    /// The byte count that had departed at the last poll.
    cum_departed: u64,
    /// Datagrams stamped so far.
    stamped_total: u64,
    /// The last `cum_enqueued` given to [`Self::on_enqueue`], in quinn's own
    /// count, to size the next entry.
    last_cum_raw: Option<u64>,
    /// Payload bytes quinn discarded from its queue without sending them
    /// ([`Self::discard_oversized`]); they left the queue and never departed.
    discarded_bytes: u64,
    /// Datagrams accepted and not discarded since the session began: each
    /// costs [`FIFO_DATAGRAM_OVERHEAD`] of the memory the arithmetic counts.
    live_n: u64,
    #[cfg(test)]
    pub(crate) stamped: Vec<(Instant, Instant)>,
}

impl DepartureTracker {
    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// Datagrams stamped so far.
    pub fn stamped_total(&self) -> u64 {
        self.stamped_total
    }

    /// The byte count that had departed at the last [`Self::on_poll`].
    pub fn cum_departed(&self) -> u64 {
        self.cum_departed
    }

    /// A datagram was accepted by quinn; `cum_enqueued` is the session's
    /// cumulative accepted byte count including it.
    ///
    /// Returns the `wire_seq` of an entry the cap pushed out, if it named one.
    /// The caller must treat that transmission as departed (it left, or
    /// quinn's queue has been deeper than the cap for a reason this module
    /// does not model); leaving it unstamped would exempt it from the loss
    /// clock forever.
    #[must_use]
    pub fn on_enqueue(
        &mut self,
        wire_seq: Option<u32>,
        cum_enqueued: u64,
        now: Instant,
    ) -> Option<u32> {
        let len = self.last_cum_raw.map_or(0, |l| {
            u32::try_from(cum_enqueued.saturating_sub(l)).unwrap_or(0)
        });
        self.last_cum_raw = Some(cum_enqueued);
        self.live_n += 1;
        let cum_enqueued = self.mem_cum(cum_enqueued);
        let mut evicted = None;
        if self.q.len() >= TRACKER_CAP {
            evicted = self.q.pop_front().and_then(|e| e.wire_seq);
            self.overflowed += 1;
        }
        self.q.push_back(Entry {
            cum_end: cum_enqueued,
            len,
            enqueued_at: now,
            wire_seq,
        });
        evicted
    }

    /// The session's cumulative accepted memory for a payload count of
    /// `cum_enqueued` (quinn's own count, discards not removed).
    fn mem_cum(&self, cum_enqueued: u64) -> u64 {
        cum_enqueued.saturating_sub(self.discarded_bytes)
            + self.live_n * FIFO_DATAGRAM_OVERHEAD as u64
    }

    /// The payload bytes in a FIFO that holds `fifo_bytes` of memory: the
    /// mirror knows how many datagrams that is. Right while the mirror is
    /// current, which is at every point of a turn but between `poll_transmit`
    /// and [`Self::on_poll`].
    pub fn queued_payload(&self, fifo_bytes: u64) -> u64 {
        fifo_bytes.saturating_sub(self.q.len() as u64 * FIFO_DATAGRAM_OVERHEAD as u64)
    }

    /// After a `poll_transmit` batch: stamp everything that has left.
    /// `fifo_bytes` is quinn's queued memory ([`fifo_bytes`]: payload plus
    /// [`FIFO_DATAGRAM_OVERHEAD`] per queued datagram). `stamp` is called
    /// once per departed datagram, oldest first, with its `wire_seq` (if it
    /// names one) and the instant it was enqueued.
    ///
    /// Returns `cum_departed`, the payload bytes that have left:
    /// `cum_enqueued - discarded - (fifo_bytes - queued * overhead)`.
    pub fn on_poll(
        &mut self,
        cum_enqueued: u64,
        fifo_bytes: u64,
        now: Instant,
        mut stamp: impl FnMut(Option<u32>, Instant),
    ) -> u64 {
        let departed_mem = self.mem_cum(cum_enqueued).saturating_sub(fifo_bytes);
        while let Some(&e) = self.q.front() {
            if e.cum_end > departed_mem {
                break;
            }
            self.q.pop_front();
            self.stamped_total += 1;
            self.lag
                .record(now.saturating_duration_since(e.enqueued_at));
            #[cfg(test)]
            if self.stamped.len() < 4096 {
                self.stamped.push((e.enqueued_at, now));
            }
            stamp(e.wire_seq, e.enqueued_at);
        }
        let departed = cum_enqueued
            .saturating_sub(self.discarded_bytes)
            .saturating_sub(self.queued_payload(fifo_bytes));
        self.cum_departed = departed;
        departed
    }

    /// quinn discarded every queued datagram whose payload is longer than
    /// `max_payload` bytes (`Datagrams::drop_oversized`, after an MTU black
    /// hole or a path migration; one of exactly `max_payload` stays).
    /// Remove those entries so they are not read as departures and the
    /// datagrams behind them are not stamped early; `f` gets each one's
    /// `wire_seq` (if it names one) and the number discarded is returned.
    ///
    /// Call it before anything else is enqueued or polled after the
    /// discard, so every entry still here was queued when it happened. An
    /// entry of unknown length (the first of a session) is kept.
    pub fn discard_oversized(&mut self, max_payload: usize, mut f: impl FnMut(Option<u32>)) -> u64 {
        let mut removed = 0u64;
        let mut shift = 0u64;
        let mut shift_mem = 0u64;
        self.q.retain_mut(|e| {
            if e.len > 0 && e.len as usize > max_payload {
                shift += u64::from(e.len);
                shift_mem += u64::from(e.len) + FIFO_DATAGRAM_OVERHEAD as u64;
                removed += 1;
                f(e.wire_seq);
                false
            } else {
                e.cum_end -= shift_mem;
                true
            }
        });
        self.discarded_bytes += shift;
        self.live_n -= removed;
        removed
    }

    /// The session ended or changed: hand back every entry still queued, so
    /// the caller can release what hangs off them. They did not necessarily
    /// leave, but nothing will ever stamp them, and a transmission that is
    /// never stamped is never subject to the loss clock.
    pub fn drain_pending(&mut self, mut f: impl FnMut(Option<u32>)) {
        for e in self.q.drain(..) {
            f(e.wire_seq);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use proptest::prelude::*;
    use std::time::Duration;

    use crate::transport::quic_pair::Pair;

    fn t(base: Instant, us: u64) -> Instant {
        base + Duration::from_micros(us)
    }

    /// What quinn's FIFO reads (`fifo_bytes`) with `n` datagrams queued
    /// holding `payload` bytes between them.
    fn mem(payload: u64, n: u64) -> u64 {
        payload + n * FIFO_DATAGRAM_OVERHEAD as u64
    }

    #[test]
    fn stamps_are_monotone_and_the_tracker_drains() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        // Ten 100-byte datagrams accepted 1 ms apart.
        let mut cum = 0u64;
        for i in 0..10u64 {
            cum += 100;
            assert_eq!(m.on_enqueue(Some(i as u32), cum, t(base, i * 1_000)), None);
        }
        assert_eq!(m.len(), 10);
        // Nothing has left: queue still holds all 1000 bytes.
        m.on_poll(cum, mem(1000, 10), t(base, 10_000), |_, _| {
            panic!("nothing left")
        });
        assert_eq!(m.len(), 10);
        // Three leave (queued 700), then a partial 50 bytes more (no whole
        // datagram), then everything.
        let mut seen = Vec::new();
        m.on_poll(cum, mem(700, 7), t(base, 11_000), |ws, _| seen.push(ws));
        assert_eq!(seen, vec![Some(0), Some(1), Some(2)]);
        assert_eq!(m.len(), 7);
        m.on_poll(cum, mem(700, 7) - 50, t(base, 12_000), |_, _| {
            panic!("partial")
        });
        assert_eq!(m.len(), 7, "a datagram leaves only when all of it has");
        m.on_poll(cum, 0, t(base, 13_000), |ws, _| seen.push(ws));
        assert!(m.is_empty(), "the tracker drains when quinn's queue does");
        assert_eq!(seen.len(), 10);
        assert_eq!(m.lag.count(), 10);
        // Stamps in FIFO order never go backwards, and each datagram departs
        // no earlier than it was enqueued.
        let departures: Vec<Instant> = m.stamped.iter().map(|&(_, d)| d).collect();
        assert!(departures.windows(2).all(|w| w[0] <= w[1]));
        assert!(m.stamped.iter().all(|&(e, d)| e <= d));
        let enqueues: Vec<Instant> = m.stamped.iter().map(|&(e, _)| e).collect();
        assert!(enqueues.windows(2).all(|w| w[0] <= w[1]));
        // First datagram: enqueued at 0, left at 11 ms.
        assert_eq!(
            m.stamped[0].1 - m.stamped[0].0,
            Duration::from_micros(11_000)
        );
    }

    #[test]
    fn discarded_datagrams_are_not_departures_and_do_not_pull_later_ones_early() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        // seq 0 is the first of the tracker (its length is not known, so it
        // is never discarded); then 1200, 1200, 100, 1200, 100: seqs 1..=5.
        let sizes = [100u64, 1200, 1200, 100, 1200, 100];
        let mut cum = 0u64;
        for (i, s) in sizes.iter().enumerate() {
            cum += s;
            assert_eq!(m.on_enqueue(Some(i as u32), cum, base), None);
        }
        // A black hole: quinn drops what is longer than 1100 bytes.
        let mut gone = Vec::new();
        assert_eq!(m.discard_oversized(1100, |ws| gone.push(ws)), 3);
        assert_eq!(gone, vec![Some(1), Some(2), Some(4)]);
        assert_eq!(m.len(), 3);
        // quinn's queue is now the three small ones, 300 bytes. Nothing has
        // left: without the fix `departed` would read far past them and
        // stamp all three.
        m.on_poll(cum, mem(300, 3), base, |_, _| {
            panic!("nothing left the wire")
        });
        let mut seen = Vec::new();
        m.on_poll(cum, mem(200, 2), base, |ws, _| seen.push(ws));
        assert_eq!(seen, vec![Some(0)]);
        // A datagram accepted after the black hole is mirrored in the new frame.
        cum += 900;
        assert_eq!(m.on_enqueue(Some(6), cum, base), None);
        m.on_poll(cum, mem(1100, 3), base, |_, _| {
            panic!("200 + 900 are still queued")
        });
        m.on_poll(cum, mem(900, 1), base, |ws, _| seen.push(ws));
        assert_eq!(seen, vec![Some(0), Some(3), Some(5)]);
        m.on_poll(cum, 0, base, |ws, _| seen.push(ws));
        assert_eq!(seen, vec![Some(0), Some(3), Some(5), Some(6)]);
        assert!(m.is_empty());
    }

    #[test]
    fn a_datagram_of_exactly_the_limit_is_not_discarded() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        // seq 0 is the first (length unknown); then 1000, 1001, 1000.
        let mut cum = 0u64;
        for (i, s) in [50u64, 1000, 1001, 1000].iter().enumerate() {
            cum += s;
            assert_eq!(m.on_enqueue(Some(i as u32), cum, base), None);
        }
        let mut gone = Vec::new();
        // quinn-proto 0.11.19 keeps `len <= max_payload`.
        assert_eq!(m.discard_oversized(1000, |ws| gone.push(ws)), 1);
        assert_eq!(gone, vec![Some(2)]);
        // Three datagrams are left, 2050 bytes, and none has departed.
        m.on_poll(cum, mem(2050, 3), base, |_, _| panic!("none has left"));
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn the_per_datagram_overhead_is_part_of_what_leaves() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        let mut cum = 0u64;
        for i in 0..4u64 {
            cum += 100;
            assert_eq!(m.on_enqueue(Some(i as u32), cum, base), None);
        }
        // Two left: the queue holds two datagrams and 200 payload bytes, and
        // quinn reads that as 200 + 2 overheads. The tracker must read the
        // overhead as part of the queue: without `live_n * D` in `mem_cum` this
        // test stamps one datagram, not two.
        let mut seen = Vec::new();
        let departed = m.on_poll(cum, mem(200, 2), base, |ws, _| seen.push(ws));
        assert_eq!(seen, vec![Some(0), Some(1)]);
        assert_eq!(departed, 200, "payload bytes departed");
        assert_eq!(m.queued_payload(mem(200, 2)), 200);
    }

    #[test]
    fn the_cap_hands_back_what_it_pushes_out() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        let mut pushed = Vec::new();
        for i in 0..(TRACKER_CAP as u64 + 10) {
            if let Some(ws) = m.on_enqueue(Some(i as u32), i + 1, base) {
                pushed.push(ws);
            }
        }
        assert_eq!(m.len(), TRACKER_CAP);
        assert_eq!(m.overflowed, 10);
        assert_eq!(pushed, (0..10).collect::<Vec<u32>>());
    }

    #[test]
    fn drain_pending_returns_every_queued_entry_once() {
        let base = Instant::now();
        let mut m = DepartureTracker::default();
        for i in 0..5u64 {
            let _ = m.on_enqueue((i % 2 == 0).then_some(i as u32), (i + 1) * 10, base);
        }
        let mut got = Vec::new();
        m.drain_pending(|ws| got.push(ws));
        assert_eq!(got, vec![Some(0), None, Some(2), None, Some(4)]);
        assert!(m.is_empty());
    }

    // -----------------------------------------------------------------------
    // Against a real quinn Connection
    // -----------------------------------------------------------------------

    #[derive(Debug, Clone)]
    enum Op {
        /// Offer a datagram of this many bytes to quinn.
        Send(usize),
        /// One `drain_outbound`; the packets are lost.
        DrainLose,
        /// One `drain_outbound`; the packets arrive and are acknowledged
        /// after the clock moves by this many ms.
        DrainDeliver(u8),
        /// Time passes with no I/O.
        Idle(u8),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            6 => (1usize..=1000).prop_map(Op::Send),
            2 => Just(Op::DrainLose),
            3 => (1u8..=40).prop_map(Op::DrainDeliver),
            1 => (1u8..=30).prop_map(Op::Idle),
        ]
    }

    /// The state the property is checked against: only what the test itself
    /// observed, never the tracker's own bookkeeping.
    #[derive(Default)]
    struct Oracle {
        /// Datagram ids accepted by quinn, in order, with their length.
        accepted: Vec<usize>,
        cum_enqueued: u64,
        /// How many times each id was stamped, and when.
        stamps: Vec<Vec<Instant>>,
        /// Ids in the order they were stamped.
        order: Vec<usize>,
    }

    fn poll_and_check(pair: &mut Pair, tr: &mut DepartureTracker, o: &mut Oracle) {
        let now = pair.now;
        let queued = pair.queued();
        let before = tr.stamped_total();
        let cd = tr.on_poll(o.cum_enqueued, queued, now, |ws, _| {
            let id = ws.expect("every mirrored datagram here names an id") as usize;
            o.stamps[id].push(now);
            o.order.push(id);
        });
        // Independent oracle 1: quinn counts every DATAGRAM frame it writes
        // into a packet; the queue is what was accepted and not written.
        let frames = pair.server_conn().stats().frame_tx.datagram;
        let left_in_queue = &o.accepted[frames as usize..];
        let left_payload: u64 = left_in_queue.iter().map(|&l| l as u64).sum();
        let held: u64 = left_in_queue.iter().map(|&l| mem(l as u64, 1)).sum();
        // quinn's reading saturates within one overhead of a full buffer
        // (`fifo_bytes`), reading `cap - D` there.
        let near_full = held >= (pair.cap - FIFO_DATAGRAM_OVERHEAD) as u64;
        assert_eq!(
            queued,
            held.min((pair.cap - FIFO_DATAGRAM_OVERHEAD) as u64),
            "quinn's FIFO reading is payload plus the overhead of each queued datagram"
        );
        let expected_departed = o.cum_enqueued - left_payload;
        if near_full {
            assert!(
                cd >= expected_departed && cd - expected_departed <= FIFO_DATAGRAM_OVERHEAD as u64,
                "cum_departed is off by at most one overhead near a full buffer"
            );
        } else {
            assert_eq!(
                cd, expected_departed,
                "cum_departed must equal the payload that left"
            );
        }
        assert!(tr.stamped_total() >= before);
        assert_eq!(
            tr.stamped_total(),
            frames,
            "stamped datagrams vs DATAGRAM frames quinn wrote"
        );
        // Independent oracle 2: the stamped prefix, in bytes, is exactly what
        // left quinn's queue.
        let stamped_bytes: u64 = o.order.iter().map(|&i| o.accepted[i] as u64).sum();
        assert_eq!(
            stamped_bytes, expected_departed,
            "stamped bytes vs bytes that left"
        );
        // The stamped ids are exactly the oldest ones, in order.
        assert!(
            o.order.iter().copied().eq(0..o.order.len()),
            "FIFO order broken: {:?}",
            &o.order[..o.order.len().min(20)]
        );
        assert_eq!(tr.len(), o.accepted.len() - o.order.len());
    }

    fn run_ops(cap: usize, ops: Vec<Op>) {
        let mut pair = Pair::new(cap);
        let mut tr = DepartureTracker::default();
        let mut o = Oracle::default();
        let mut blocked = 0u32;
        for op in ops {
            match op {
                Op::Send(len) => {
                    let id = o.accepted.len();
                    let mut v = vec![0u8; len];
                    v[..8.min(len)].fill(0xAB);
                    let r = pair.server_conn().datagrams().send(Bytes::from(v), false);
                    match r {
                        Ok(()) => {
                            o.cum_enqueued += len as u64;
                            o.accepted.push(len);
                            o.stamps.push(Vec::new());
                            let ev = tr.on_enqueue(Some(id as u32), o.cum_enqueued, pair.now);
                            assert_eq!(ev, None);
                        }
                        Err(_) => blocked += 1,
                    }
                }
                Op::DrainLose => {
                    let _ = pair.drain_server();
                    poll_and_check(&mut pair, &mut tr, &mut o);
                }
                Op::DrainDeliver(ms) => {
                    let pkts = pair.drain_server();
                    poll_and_check(&mut pair, &mut tr, &mut o);
                    pair.now += Duration::from_millis(ms as u64);
                    pair.deliver_to_client(pkts);
                    pair.step_all(Duration::from_millis(1));
                }
                Op::Idle(ms) => {
                    pair.step_all(Duration::from_millis(ms as u64));
                }
            }
        }
        // Let the connection finish sending whatever is left, delivering
        // everything, then require that every accepted datagram was stamped
        // exactly once.
        for _ in 0..4000 {
            if pair.queued() == 0 {
                break;
            }
            let pkts = pair.drain_server();
            poll_and_check(&mut pair, &mut tr, &mut o);
            pair.now += Duration::from_millis(20);
            pair.deliver_to_client(pkts);
            pair.step_all(Duration::from_millis(5));
        }
        poll_and_check(&mut pair, &mut tr, &mut o);
        assert_eq!(
            pair.queued(),
            0,
            "the FIFO should empty with a healthy path"
        );
        assert!(tr.is_empty(), "tracker holds {} entries", tr.len());
        for (id, s) in o.stamps.iter().enumerate() {
            assert_eq!(s.len(), 1, "datagram {id} stamped {} times", s.len());
        }
        // Stamps never go backwards in enqueue order.
        let times: Vec<Instant> = o.stamps.iter().map(|s| s[0]).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]));
        let _ = blocked;
    }

    /// A buffer filled to within one overhead of its capacity: quinn's
    /// `send_buffer_space()` has saturated at zero, so the reading is low by
    /// up to one overhead. The mirror must not stamp anything that has not
    /// left, and must stamp everything once it drains.
    #[test]
    fn a_buffer_filled_to_within_one_overhead_of_full_is_read_low_but_stamps_right() {
        let mut pair = Pair::new(3_000);
        let mut tr = DepartureTracker::default();
        let mut o = Oracle::default();
        for (id, len) in [1_200usize, 1_200, 490].into_iter().enumerate() {
            pair.server_conn()
                .datagrams()
                .send(Bytes::from(vec![9u8; len]), false)
                .expect("room");
            o.cum_enqueued += len as u64;
            o.accepted.push(len);
            o.stamps.push(Vec::new());
            assert_eq!(
                tr.on_enqueue(Some(id as u32), o.cum_enqueued, pair.now),
                None
            );
        }
        let held = 2 * mem(1_200, 1) + mem(490, 1);
        assert!(
            held > 3_000 - FIFO_DATAGRAM_OVERHEAD as u64,
            "premise: near full"
        );
        assert_eq!(
            pair.queued(),
            3_000 - FIFO_DATAGRAM_OVERHEAD as u64,
            "quinn's space saturated at zero, so the reading is capacity less one overhead"
        );
        // Nothing has left; the oracle checks nothing was stamped.
        poll_and_check(&mut pair, &mut tr, &mut o);
        assert_eq!(tr.stamped_total(), 0);
        for _ in 0..50 {
            let pkts = pair.drain_server();
            poll_and_check(&mut pair, &mut tr, &mut o);
            pair.now += Duration::from_millis(20);
            pair.deliver_to_client(pkts);
            pair.step_all(Duration::from_millis(5));
            if pair.queued() == 0 {
                break;
            }
        }
        poll_and_check(&mut pair, &mut tr, &mut o);
        assert_eq!(tr.stamped_total(), 3);
        assert!(tr.is_empty());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

        /// Random interleavings of `send(len)` and `poll_transmit`-driven
        /// drains against a real quinn `Connection` pair: every enqueued
        /// datagram is stamped exactly once, stamps are non-decreasing in
        /// enqueue order, and `cum_departed` is the payload that left (by quinn's
        /// own frame count) at every step. A small buffer makes `Blocked` part of the mix.
        #[test]
        fn every_datagram_is_stamped_exactly_once_and_in_order(
            cap in 3_000usize..=40_000,
            ops in proptest::collection::vec(op(), 1..120),
        ) {
            run_ops(cap, ops);
        }
    }

    /// The premise the property rests on: the generated mix really does
    /// leave datagrams in the FIFO across a drain (quinn's window or pacer
    /// held some back), and really does fill the buffer. A test that never
    /// reached these would pass on any tracker.
    #[test]
    fn the_scenario_does_hold_datagrams_back_and_does_block() {
        let mut pair = Pair::new(8_000);
        let mut tr = DepartureTracker::default();
        let mut o = Oracle::default();
        let mut blocked = 0;
        let mut left_behind = false;
        for round in 0..30 {
            for _ in 0..12 {
                let id = o.accepted.len();
                match pair
                    .server_conn()
                    .datagrams()
                    .send(Bytes::from(vec![1u8; 1000]), false)
                {
                    Ok(()) => {
                        o.cum_enqueued += 1000;
                        o.accepted.push(1000);
                        o.stamps.push(Vec::new());
                        let _ = tr.on_enqueue(Some(id as u32), o.cum_enqueued, pair.now);
                    }
                    Err(_) => blocked += 1,
                }
            }
            let _ = pair.drain_server();
            poll_and_check(&mut pair, &mut tr, &mut o);
            left_behind |= pair.queued() > 0;
            pair.now += Duration::from_millis(round);
        }
        assert!(blocked > 0, "the buffer never filled");
        assert!(left_behind, "quinn never left a datagram in the FIFO");
        assert!(tr.stamped_total() > 0, "nothing ever departed");
    }

    /// The model the tracker rests on, against the real `quinn-proto`: the
    /// FIFO reading is the payload plus [`FIFO_DATAGRAM_OVERHEAD`] per queued
    /// datagram and zero when empty. Fails on a quinn bump that moves the
    /// accounting again (the pins are `=`, so a bump re-runs it).
    #[test]
    fn quinn_reads_payload_plus_one_overhead_per_queued_datagram() {
        let mut pair = Pair::new(100_000);
        assert_eq!(pair.queued(), 0, "an empty FIFO reads zero");
        let mut payload = 0u64;
        for (n, len) in [1usize, 700, 1000, 33].into_iter().enumerate() {
            pair.server_conn()
                .datagrams()
                .send(Bytes::from(vec![0u8; len]), false)
                .expect("room");
            payload += len as u64;
            assert_eq!(pair.queued(), mem(payload, n as u64 + 1));
        }
        // Drained to the last byte: back to zero.
        for _ in 0..200 {
            let pkts = pair.drain_server();
            pair.now += Duration::from_millis(20);
            pair.deliver_to_client(pkts);
            pair.step_all(Duration::from_millis(5));
            if pair.queued() == 0 {
                break;
            }
        }
        assert_eq!(pair.queued(), 0);
    }

    /// quinn's `drop_oversized` (here through the public `path_changed`, the
    /// same code the black-hole detector and a migration run) against the
    /// tracker's `discard_oversized`: the same datagrams go, one of exactly
    /// `max_size()` bytes stays, and the tracker's arithmetic keeps agreeing
    /// with quinn's own count afterwards.
    #[test]
    fn the_tracker_discards_what_quinn_discards() {
        let mut pair = Pair::new(100_000);
        // The limit the path falls back to (the initial MTU's), read off a
        // second connection that has been reset; this one has completed MTU
        // discovery, so datagrams above it fit now and will not after.
        let floor = {
            let mut other = Pair::new(100_000);
            let now = other.now;
            other.server_conn().path_changed(now);
            other.server_conn().datagrams().max_size().expect("max")
        };
        let mut tr = DepartureTracker::default();
        let mut cum = 0u64;
        let max_before = pair.server_conn().datagrams().max_size().expect("max");
        assert!(
            max_before > floor,
            "the path never grew past its initial MTU"
        );
        // A first datagram so the tracker knows lengths from then on, then
        // sizes around the limit the path will fall back to.
        let sizes = [60usize, max_before, 1000, floor, floor + 1, 60, 700];
        for (id, &len) in sizes.iter().enumerate() {
            pair.server_conn()
                .datagrams()
                .send(Bytes::from(vec![0u8; len]), false)
                .expect("room");
            cum += len as u64;
            assert_eq!(tr.on_enqueue(Some(id as u32), cum, pair.now), None);
        }
        let queued_before = pair.queued();
        let now = pair.now;
        pair.server_conn().path_changed(now);
        let max_after = pair.server_conn().datagrams().max_size().expect("max");
        assert!(
            sizes.iter().any(|&l| l > max_after) && sizes.contains(&max_after),
            "the scene must drop something and keep something at the limit (max after = {max_after})"
        );
        let kept_by_quinn: Vec<usize> = sizes.iter().copied().filter(|&l| l <= max_after).collect();
        assert_eq!(
            pair.queued(),
            kept_by_quinn.iter().map(|&l| mem(l as u64, 1)).sum::<u64>(),
            "quinn kept exactly the datagrams up to the limit (queued before: {queued_before})"
        );
        let mut gone = Vec::new();
        let n = tr.discard_oversized(max_after, |ws| gone.extend(ws));
        assert_eq!(n as usize, sizes.len() - kept_by_quinn.len());
        // Nothing has left: the tracker must agree.
        tr.on_poll(cum, pair.queued(), pair.now, |_, _| {
            panic!("nothing left the wire")
        });
        assert_eq!(tr.len(), kept_by_quinn.len());
        // Let quinn send what it kept: the tracker stamps exactly those, in
        // order, when quinn's frame count says they left, and no earlier.
        let kept_ids: Vec<u32> = sizes
            .iter()
            .enumerate()
            .filter(|&(_, &l)| l <= max_after)
            .map(|(i, _)| i as u32)
            .collect();
        let mut seen = Vec::new();
        for _ in 0..50 {
            let pkts = pair.drain_server();
            let before = seen.len();
            tr.on_poll(cum, pair.queued(), pair.now, |ws, _| seen.extend(ws));
            assert_eq!(
                seen.len() as u64,
                pair.server_conn().stats().frame_tx.datagram,
                "stamped vs DATAGRAM frames quinn wrote (stamped {} before)",
                before
            );
            pair.now += Duration::from_millis(20);
            pair.deliver_to_client(pkts);
            pair.step_all(Duration::from_millis(5));
            if pair.queued() == 0 {
                break;
            }
        }
        assert_eq!(seen, kept_ids);
        assert!(tr.is_empty());
    }

    // -----------------------------------------------------------------------
    // The endpoint must forget a connection once the server has dropped it
    // -----------------------------------------------------------------------

    /// Run the clock past every closing timer, polling the application events
    /// the way the bridge does (a loss removes the connection there).
    fn run_out_the_clock(pair: &mut Pair) -> bool {
        let mut lost = false;
        for _ in 0..400 {
            pair.step_all(Duration::from_millis(50));
            while let Some((_, ev)) = pair.server.poll_events() {
                lost |= matches!(ev, quinn_proto::Event::ConnectionLost { .. });
            }
        }
        lost
    }

    /// The peer closes: the server learns it as `ConnectionLost`, which removes
    /// the connection from the table. quinn-proto's endpoint keeps a slab entry
    /// and the connection-ID index entries until it is told `Drained`, and the
    /// connection the server just dropped can no longer say so.
    #[test]
    fn a_connection_lost_to_the_peers_close_is_forgotten_by_the_endpoint() {
        let mut pair = Pair::new(65536);
        assert_eq!(pair.server.endpoint.open_connections(), 1, "precondition");
        let now = pair.now;
        pair.client.close(
            now,
            quinn_proto::VarInt::from_u32(7),
            Bytes::from_static(b"bye"),
        );
        assert!(
            run_out_the_clock(&mut pair),
            "precondition: the loss surfaced"
        );
        assert!(pair.server.connections.is_empty());
        assert_eq!(
            pair.server.endpoint.open_connections(),
            0,
            "the endpoint still holds the dropped connection"
        );
    }

    /// The server closes (a missed HELLO deadline, an eviction, a revoked
    /// peer): the closed connection is reaped by `handle_timeout` once its
    /// drain timer fires, and that reaping must reach the endpoint too.
    #[test]
    fn a_connection_the_server_closed_is_forgotten_by_the_endpoint() {
        let mut pair = Pair::new(65536);
        assert_eq!(pair.server.endpoint.open_connections(), 1, "precondition");
        let now = pair.now;
        pair.server_conn().close(
            now,
            quinn_proto::VarInt::from_u32(9),
            Bytes::from_static(b"no HELLO"),
        );
        run_out_the_clock(&mut pair);
        assert!(pair.server.connections.is_empty(), "precondition: reaped");
        assert_eq!(
            pair.server.endpoint.open_connections(),
            0,
            "the endpoint still holds the reaped connection"
        );
    }
}
