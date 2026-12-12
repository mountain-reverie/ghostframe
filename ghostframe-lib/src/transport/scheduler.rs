// SPDX-License-Identifier: AGPL-3.0-or-later
//! Round-robin tile-work scheduler with batched-ACK driven retry.
//!
//! This is the single point of dispatch for every tile-codec
//! emission, single-pass and progressive: the `pass_idx`/`total_passes`
//! fields address a pass within a progressive-refinement sequence.
#![cfg_attr(not(test), warn(clippy::cast_possible_truncation))]

use crate::transport::protocol::Codec;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[path = "scheduler/slab.rs"]
pub(crate) mod slab;
pub(crate) use slab::{Handle, Slab};

#[path = "scheduler/slots.rs"]
pub(crate) mod slots;
use slots::PASS_SLOTS;
pub(crate) use slots::SlotMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkState {
    Pending,
    InFlight,
    Acked,
    Superseded,
}

/// Returned by `Scheduler::bump_generation_collecting` when a TileWork is
/// superseded. Carries the bare minimum the IoBridge needs to update
/// palette-table state without retaining payload ownership.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedTileWork {
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub tile_x: u8,
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub tile_y: u8,
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub generation: u16,
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub pass: u8,
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub codec: Codec,
    /// For `Codec::PalRle`, the persistent palette id (payload byte \[1\]).
    /// For other codecs, `None`.
    pub palette_id: Option<u8>,
    /// For `Codec::PalRle`, whether the emission carried the palette inline
    /// (payload flags bit 0). Only a bundled emission raised
    /// `PaletteTable::in_flight_carrying`, so only it may lower it.
    pub palette_bundled: bool,
    /// Whether the resolved work was an ACK (true) or a supersession (false).
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub via_ack: bool,
}

#[derive(Debug, Clone)]
pub struct TileWork {
    pub tile_x: u8,
    pub tile_y: u8,
    pub generation: u16,
    pub pass_idx: u8, // 4 bits effective; 0 for single-pass codecs
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub total_passes: u8,
    pub codec: Codec,
    pub payload: Vec<u8>,
    pub queued_at: Instant,
    pub last_sent_at: Option<Instant>,
    pub state: WorkState,
    /// Part of the exit repaint (the first tile frame after H.264): every
    /// datagram of this work, passes and retransmissions included, carries
    /// the wire's repaint bit so the client can hold the tile until its
    /// generation is complete. Not a property of the tile: the next
    /// generation of the same tile is a plain one.
    pub repaint: bool,
}

impl TileWork {
    /// Test-only constructor that fills timing fields with `Instant::now()`.
    #[cfg(test)]
    pub fn raw_for_test(tile_x: u8, tile_y: u8, generation: u16, payload: Vec<u8>) -> Self {
        Self {
            tile_x,
            tile_y,
            generation,
            pass_idx: 0,
            total_passes: 1,
            codec: Codec::Solid,
            payload,
            queued_at: Instant::now(),
            last_sent_at: None,
            state: WorkState::Pending,
            repaint: false,
        }
    }
}

/// Incremental count of the tiles that have refinement work queued, so
/// `Scheduler::refinement_deficit_tiles` is O(1) instead of a walk over the
/// whole refinement queue (about 114k entries after a 4K full-screen change).
///
/// `per_tile[t]` is the number of `refinement_order` entries for tile `t`
/// whose work is still live, and `tiles` the number of tiles with a non-zero
/// count. The invariant it relies on: an entry is in `refinement_order` from
/// the `enqueue_refinement*` push until the drain removes it, and in that span
/// its state is `Pending` or `Superseded` (the drain pops a handle at the
/// moment it makes it `InFlight`, so `mark_acked` never sees one). Both states
/// counted, so it is exactly "entries in the queue" for tiles inside the grid.
/// A tile outside the grid (only a caller error: a test bridge whose scheduler
/// was never sized) is not counted.
/// Every push goes through `push`, every removal through `pop`, and
/// `resize`/`clear` through `reset`.
#[derive(Default)]
struct RefinementDeficit {
    cols: u32,
    per_tile: Vec<u32>,
    tiles: u32,
}

impl RefinementDeficit {
    fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            per_tile: vec![0; (cols as usize) * (rows as usize)],
            tiles: 0,
        }
    }

    fn reset(&mut self, cols: u32, rows: u32) {
        *self = Self::new(cols, rows);
    }

    fn index(&self, tile_x: u8, tile_y: u8) -> Option<usize> {
        if (tile_x as u32) >= self.cols {
            return None;
        }
        let i = tile_y as usize * self.cols as usize + tile_x as usize;
        (i < self.per_tile.len()).then_some(i)
    }

    fn push(&mut self, tile_x: u8, tile_y: u8) {
        if let Some(i) = self.index(tile_x, tile_y) {
            if self.per_tile[i] == 0 {
                self.tiles += 1;
            }
            self.per_tile[i] += 1;
        }
    }

    fn pop(&mut self, tile_x: u8, tile_y: u8) {
        if let Some(i) = self.index(tile_x, tile_y) {
            debug_assert!(self.per_tile[i] > 0, "refinement deficit underflow");
            if self.per_tile[i] == 0 {
                return;
            }
            self.per_tile[i] -= 1;
            if self.per_tile[i] == 0 {
                self.tiles = self.tiles.saturating_sub(1);
            }
        }
    }
}

/// What one refinement bucket was pushed since the last drain.
///
/// `start` is the bucket's length when the first push happened: everything
/// from there on is new, everything before it is older pending work.
/// `cursor_pushed` says the tile the last drain stopped at was queued again,
/// i.e. the screen was re-enqueued and the bucket needs rotating. Together
/// they let the drain rotate only the new run, and only when there is one.
#[derive(Clone, Copy, Default)]
struct FreshRun {
    start: Option<usize>,
    cursor_pushed: bool,
}

pub struct Scheduler {
    cols: u32,
    rows: u32,
    /// Owns every queued/in-flight `TileWork` payload. The two order queues
    /// below hold only cheap `Handle`s into this slab, and `slots` maps
    /// `(tile, pass)` to its live handle so lookups (`mark_acked`,
    /// `supersede_pending_for_tile`) resolve directly instead of scanning.
    work: Slab<TileWork>,
    /// FIFO of pending/in-flight priority tile work (single-pass codec emissions).
    /// Kept apart from `refinement_order`.
    priority_order: VecDeque<Handle>,
    /// Refinement order bucketed by `pass_idx`, so pass-major drain
    /// (`drain_refinement_pass_major`) is a walk over buckets rather than a
    /// repeated `min()` over the whole queue.
    refinement_order: [VecDeque<Handle>; PASS_SLOTS],
    /// Per bucket, the tile (row-major key) the drain last sent from it.
    /// The next drain starts after it when the bucket has been refilled from
    /// the top; see `rotate_past_cursor`.
    refinement_cursor: [Option<(u8, u8)>; PASS_SLOTS],
    /// Per bucket, what was pushed since the last drain; see `FreshRun`.
    refinement_fresh: [FreshRun; PASS_SLOTS],
    /// Harness-only: every tile that ever had a pass 0 leave the refinement
    /// queue. Shared so a harness can read it after the bridge task is gone.
    #[cfg(any(test, feature = "browserless-harness"))]
    pass0_sent: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(u8, u8)>>>,
    /// Items in `work` whose state is `Pending`, in either queue. Maintained
    /// at every transition into and out of `Pending` so that
    /// `has_pending_work` is O(1); `pending_items_recomputed` is the scan it
    /// replaced, kept as the oracle for the test that walks a random
    /// operation sequence.
    pending_items: usize,
    /// Tiles with queued refinement work; see `RefinementDeficit`.
    refinement_deficit: RefinementDeficit,
    /// How long an `InFlight` priority item waits for its acknowledgement
    /// before `drain_priority_queue` sends it again. See `set_retry_after`.
    retry_after: Duration,
    /// Wire bytes each item costs beyond its payload (datagram and tile
    /// headers, the WebTransport framing). Zero unless the caller sets it,
    /// which makes the tick budget payload bytes; the admission bucket sets
    /// it so the budget is wire bytes, the unit it is billed in. A 4-byte
    /// solid tile is ~30 bytes on the wire, so the difference is not small.
    item_overhead: usize,
    /// Fraction of tick budget allocated to refinement passes (default 0.2).
    /// Adjusted adaptively by `maybe_adjust_refinement_fraction`.
    refinement_bandwidth_fraction: f32,
    /// Refinement budget handed to the last `tick_at`, for diagnostics.
    ///
    /// Without it a `scheduler.tick` line showing a small `drained_bytes`
    /// against a large admission rate is ambiguous: the drain may have
    /// spent its share and stopped, or stopped early with budget to spare.
    /// Those have different causes and different fixes.
    last_refinement_budget: usize,
    /// Positions in the last tick's output that were re-sends of a pass
    /// already in flight (the priority fallback retry). Measurement only.
    last_tick_retries: Vec<usize>,
    /// Count of work items emitted in the current delivery window.
    delivery_window_emitted: u32,
    /// Count of ACKed items in the current delivery window.
    delivery_window_acked: u32,
    /// Consecutive rounds with delivery rate below LOW_DELIVERY threshold.
    low_delivery_rounds: u32,
    /// Consecutive rounds with delivery rate at or above HIGH_DELIVERY threshold.
    high_delivery_rounds: u32,
    /// Dense per-tile generation + ACK-pass-bitmap state, indexed
    /// `tile_y * cols + tile_x`. Bit `i` of a slot's mask set means pass
    /// `i` has been ACKed at least once for the slot's `current_gen`.
    /// Duplicate ACKs (e.g. from the AckBatcher overlap window where each
    /// batch re-sends the last few ACKs) are idempotent: `mask |= 1 << pass`
    /// is a no-op on a set bit. At most one generation per tile is ever
    /// live -- `bump_generation` supersedes the rest -- so a single mask
    /// per tile is sufficient for the *readers*; see `slots.rs` and
    /// `record_cdf53_ack` for why delivery accounting stays separate.
    slots: SlotMap,
    /// The generation of a tile that is part of the exit repaint, when it is
    /// (`mark_repaint_generation`). Every bump of the tile drops its entry, so
    /// a generation is marked only if it was started as one.
    repaint_generation: std::collections::HashMap<(u8, u8), u16>,
    /// Work items examined by `mark_acked`. Test-only observability: the
    /// index exists so this stays flat as the queue grows — `mark_acked`
    /// is a single slot-index lookup, so this increments at most once per
    /// call, and a value that grows with queue depth is a regression back
    /// to an O(n) scan.
    #[cfg(test)]
    pub(crate) mark_acked_comparisons: std::cell::Cell<u64>,
    /// Work items examined by `bump_generation_collecting`; same contract
    /// as `mark_acked_comparisons`.
    #[cfg(test)]
    pub(crate) bump_comparisons: std::cell::Cell<u64>,
}

impl Scheduler {
    pub fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            rows,
            work: Slab::new(),
            priority_order: VecDeque::new(),
            refinement_order: std::array::from_fn(|_| VecDeque::new()),
            refinement_cursor: [None; PASS_SLOTS],
            refinement_fresh: [FreshRun::default(); PASS_SLOTS],
            #[cfg(any(test, feature = "browserless-harness"))]
            pass0_sent: Default::default(),
            pending_items: 0,
            refinement_deficit: RefinementDeficit::new(cols, rows),
            retry_after: Duration::from_millis(40),
            item_overhead: 0,
            refinement_bandwidth_fraction: 0.2,
            last_refinement_budget: 0,
            last_tick_retries: Vec::new(),
            delivery_window_emitted: 0,
            delivery_window_acked: 0,
            low_delivery_rounds: 0,
            high_delivery_rounds: 0,
            slots: SlotMap::new(cols, rows),
            repaint_generation: std::collections::HashMap::new(),
            #[cfg(test)]
            mark_acked_comparisons: std::cell::Cell::new(0),
            #[cfg(test)]
            bump_comparisons: std::cell::Cell::new(0),
        }
    }

    pub fn resize(&mut self, cols: u32, rows: u32) {
        self.cols = cols;
        self.rows = rows;
        self.work.clear();
        self.pending_items = 0;
        self.priority_order.clear();
        for q in self.refinement_order.iter_mut() {
            q.clear();
        }
        self.refinement_cursor = [None; PASS_SLOTS];
        self.refinement_fresh = [FreshRun::default(); PASS_SLOTS];
        self.refinement_deficit.reset(cols, rows);
        self.slots.resize(cols, rows);
        self.repaint_generation.clear();
    }

    /// Drain all pending and in-flight work. Generations are preserved so
    /// any late ACKs from the prior session still no-op cleanly (their
    /// matching work is gone). Called on session reconnect to prevent stale
    /// work from polluting the new client's first tick.
    pub fn clear(&mut self) {
        self.work.clear();
        self.pending_items = 0;
        self.priority_order.clear();
        for q in self.refinement_order.iter_mut() {
            q.clear();
        }
        self.refinement_cursor = [None; PASS_SLOTS];
        self.refinement_fresh = [FreshRun::default(); PASS_SLOTS];
        self.refinement_deficit.reset(self.cols, self.rows);
        // Only queued handles are dropped; generations and ACK state are
        // kept: a late ACK on a
        // stale (tile, gen) is a safe no-op, and the mask is harmless
        // until the next bump_generation for that tile clears it.
        self.slots.clear_handles();
    }

    /// Set how long an un-acknowledged priority item waits before it is
    /// sent again.
    ///
    /// The gate is not `2 x RTT`. The
    /// transport's round trip is the wrong clock: an acknowledgement is an
    /// application datagram the client batches for 5 ms and sends when its
    /// event loop gets to it, and on a low-latency path that dwarfs the RTT.
    /// Measured on an e2e session with a 2 x RTT gate: QUIC RTT of a few milliseconds, ACK
    /// latency p95 of 38.6 ms -- longer than the 33 ms frame tick. So the
    /// gate expired by the next tick and every un-acknowledged
    /// tile was sent again on every frame: `drained_count=1128` on each of
    /// the first 60+ ticks, 62,556 Solid datagrams in two seconds for a
    /// screen with 1,128 Solid tiles. The browser, receiving 30,000
    /// datagrams a second, took up to 10.8 s to get an acknowledgement out,
    /// which kept the gate expiring.
    ///
    /// The caller passes the reliable emitter's own first-attempt
    /// deadline, the probe timeout of its RTT estimator
    /// (`pto::pto_for_attempt`). That estimator's samples are application
    /// acknowledgements, so they include the client's batching delay and event
    /// loop, which the transport RTT does not: the deadline sits above a frame
    /// wherever the batching does, without a fitted floor. Until the first
    /// acknowledgement it is RFC 9002's initial value (about 1 s), not a
    /// function of quinn's RTT.
    pub fn set_retry_after(&mut self, retry_after: Duration) {
        self.retry_after = retry_after;
    }

    /// Charge every item `bytes` more than its payload against the tick
    /// budget. See `item_overhead`.
    pub fn set_item_overhead(&mut self, bytes: usize) {
        self.item_overhead = bytes;
    }

    pub fn cols(&self) -> u32 {
        self.cols
    }
    pub fn rows(&self) -> u32 {
        self.rows
    }
    pub fn queue_len(&self) -> usize {
        self.priority_order.len()
    }

    /// Whether the next tick would have something to send that is not a
    /// retry: a priority item still `Pending`, or anything in the refinement
    /// queue. `queue_len` cannot say, because it counts items in flight and
    /// waiting for an acknowledgement. O(1): `pending_items` is kept at every
    /// state transition. (A pending item in the refinement queue is counted
    /// too, which changes nothing: any refinement entry already answers yes.)
    pub fn has_pending_work(&self) -> bool {
        self.refinement_queue_len() > 0 || self.pending_items > 0
    }

    /// The scan `pending_items` replaced: items in the slab in `Pending`.
    #[cfg(test)]
    pub(crate) fn pending_items_recomputed(&self) -> usize {
        self.priority_order
            .iter()
            .chain(self.refinement_order.iter().flatten())
            .filter(|&&h| {
                self.work
                    .get(h)
                    .is_some_and(|w| w.state == WorkState::Pending)
            })
            .count()
    }

    /// Count of unique (tile_x, tile_y) coordinates with outstanding
    /// refinement work -- tiles that have an entry in `refinement_order`.
    /// Logged per frame; nothing in the classifier reads it. O(1): kept
    /// incrementally (see `RefinementDeficit`); this runs once per frame.
    pub fn refinement_deficit_tiles(&self) -> u32 {
        self.refinement_deficit.tiles
    }

    /// The full recomputation `refinement_deficit_tiles` replaced, kept as the
    /// oracle for the property test: unique tiles with a queued entry whose
    /// state is not `Acked`.
    #[cfg(test)]
    pub(crate) fn refinement_deficit_tiles_recomputed(&self) -> u32 {
        let mut seen: std::collections::HashSet<(u8, u8)> = std::collections::HashSet::new();
        for h in self.refinement_order.iter().flatten() {
            if let Some(w) = self.work.get(*h)
                && w.state != WorkState::Acked
            {
                seen.insert((w.tile_x, w.tile_y));
            }
        }
        seen.len() as u32
    }

    /// Total number of entries currently in the refinement order queues,
    /// including ones marked `WorkState::Superseded` that will be
    /// retain-dropped on the next tick. Diagnostic accessor for the
    /// io_bridge cumulative log — pairs with `bump_count_accumulator`
    /// to show "how many bumps just happened" vs "how deep is the
    /// resulting queue".
    pub fn refinement_queue_len(&self) -> usize {
        self.refinement_order.iter().map(|q| q.len()).sum()
    }

    /// The frame identity to stamp a datagram of this tile's current
    /// generation with: the `seq` it was first sent under. See
    /// `SlotMap::label_or_assign`.
    pub fn frame_label(&mut self, tile_x: u8, tile_y: u8, seq: u32) -> u32 {
        self.slots.label_or_assign(tile_x, tile_y, seq)
    }

    pub fn generation_for(&self, tile_x: u8, tile_y: u8) -> u16 {
        self.slots.generation(tile_x, tile_y)
    }

    /// Thin wrapper over `enqueue_at` using the wall clock. Non-harness
    /// callers (and the bulk of this module's own tests) use this; the
    /// browserless harness calls `enqueue_at` directly with tokio's
    /// (possibly paused) clock.
    /// Test-only: every production caller passes an explicit clock via the
    /// `_at` variant, so this wall-clock path is gated out of production and
    /// out of the browserless harness. Under `tokio::time::pause()` a wall
    /// clock does not advance, which would silently freeze the retry gate.
    #[cfg(test)]
    pub fn enqueue(&mut self, work: TileWork) {
        self.enqueue_at(work, Instant::now());
    }

    /// Same as `enqueue`, but takes the caller's `now` instead of reading
    /// `Instant::now()` internally. This is what makes retry timing work
    /// under a paused/virtual tokio clock: the `queued_at` overwrite below
    /// stamps whatever time the caller is actually operating on.
    ///
    /// Note: this overwrites `work.queued_at` with `now`, discarding
    /// whatever the caller set on the `TileWork` — that's pre-existing
    /// behavior, not a bug introduced here.
    pub fn enqueue_at(&mut self, mut work: TileWork, now: Instant) {
        debug_assert!((work.tile_x as u32) < self.cols, "tile_x out of bounds");
        debug_assert!((work.tile_y as u32) < self.rows, "tile_y out of bounds");
        work.queued_at = now;
        work.last_sent_at = None;
        work.state = WorkState::Pending;
        let (tx, ty, pass) = (work.tile_x, work.tile_y, work.pass_idx);
        self.supersede_live_handle(tx, ty, pass);
        let h = self.work.insert(work);
        self.pending_items += 1;
        self.slots.set_handle(tx, ty, pass, Some(h));
        self.priority_order.push_back(h);
    }

    /// Retire any live work already occupying this `(tile, pass)` slot.
    ///
    /// The slot holds one handle, so a second live entry for the same
    /// tile-pass would orphan the first — unreachable by `mark_acked` and by
    /// supersession, so it could never leave the queue. Marking it
    /// `Superseded` keeps it reachable and lets the next drain retain it
    /// out, and matches what supersession already means: newer content for
    /// a tile-pass replaces older.
    ///
    /// Reachable in production: the stranded-tile escalation re-enqueues at
    /// the existing generation without a `bump_generation`, so nothing else
    /// retires the previous entry.
    fn supersede_live_handle(&mut self, tile_x: u8, tile_y: u8, pass_idx: u8) {
        let Some(h) = self.slots.handle(tile_x, tile_y, pass_idx) else {
            return;
        };
        if let Some(w) = self.work.get_mut(h)
            && matches!(w.state, WorkState::Pending | WorkState::InFlight)
        {
            if w.state == WorkState::Pending {
                self.pending_items -= 1;
            }
            w.state = WorkState::Superseded;
        }
    }

    /// Push an already-formed `TileWork` straight into `refinement_queue`,
    /// mirroring `enqueue_at` but targeting the pass-major-drained queue
    /// instead of the FIFO one.
    ///
    /// Exists for callers that already hold a fully-formed `TileWork` (with
    /// its own `pass_idx`/`total_passes` set correctly — e.g. a harness that
    /// pre-encodes a possibly-partial or out-of-order set of CDF53 passes)
    /// and must not have those fields recomputed by position, which is what
    /// `enqueue_refinement_at`/`enqueue_refinement_subset_at` do when they
    /// build `TileWork` from a `Vec<Vec<u8>>` of payloads. Those two remain
    /// the right entry point for the production capture path, which always
    /// hands over a complete, in-order pass vector; this one is for routing
    /// pre-built `TileWork` (e.g. `InjectedFrame::work`) into the same queue
    /// without regrouping or renumbering it.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn enqueue_refinement_work_at(&mut self, mut work: TileWork, now: Instant) {
        debug_assert!((work.tile_x as u32) < self.cols, "tile_x out of bounds");
        debug_assert!((work.tile_y as u32) < self.rows, "tile_y out of bounds");
        work.queued_at = now;
        work.last_sent_at = None;
        work.state = WorkState::Pending;
        let (tx, ty, pass) = (work.tile_x, work.tile_y, work.pass_idx);
        self.supersede_live_handle(tx, ty, pass);
        let h = self.work.insert(work);
        self.pending_items += 1;
        self.slots.set_handle(tx, ty, pass, Some(h));
        self.push_refinement(pass, h, (tx, ty).0, (tx, ty).1);
        self.refinement_deficit.push(tx, ty);
    }

    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn peek_for_test(&self) -> Vec<TileWork> {
        self.priority_order
            .iter()
            .filter_map(|h| self.work.get(*h).cloned())
            .collect()
    }

    /// Same as `peek_for_test`, but for `refinement_order`. Lets a test
    /// distinguish "the work landed in the pass-major-drained queue" from
    /// "the work landed in the FIFO one" directly, rather than inferring it
    /// from drain-order side effects.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn refinement_peek_for_test(&self) -> Vec<TileWork> {
        self.refinement_order
            .iter()
            .flatten()
            .filter_map(|h| self.work.get(*h).cloned())
            .collect()
    }

    #[cfg(test)]
    pub fn cdf53_passes_acked_for_test(&self, tile_x: u8, tile_y: u8, generation: u16) -> u8 {
        self.slots.acked_count(tile_x, tile_y, generation)
    }

    /// Mark every queued entry for `(tile_x, tile_y)` as `Superseded` so the
    /// next tick drops it, without touching the generation counter.
    ///
    /// Newer content for a tile must invalidate older queued content, or the
    /// older version can drain *after* the newer one and be rendered last.
    /// `bump_generation` does this as part of the capture path; the injected
    /// path calls it directly, since it supplies its own generations.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn supersede_pending_for_tile(&mut self, tile_x: u8, tile_y: u8) {
        self.slots.clear_label(tile_x, tile_y);
        for p in 0..crate::narrow::u8_sat(PASS_SLOTS) {
            if let Some(h) = self.slots.handle(tile_x, tile_y, p)
                && let Some(w) = self.work.get_mut(h)
                && matches!(w.state, WorkState::Pending | WorkState::InFlight)
            {
                if w.state == WorkState::Pending {
                    self.pending_items -= 1;
                }
                w.state = WorkState::Superseded;
            }
        }
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn bump_generation(&mut self, tile_x: u8, tile_y: u8) -> u16 {
        // Any queued work for this tile is now stale; mark Superseded so the
        // next tick drops it. Acked entries don't matter (already done).
        self.supersede_pending_for_tile(tile_x, tile_y);
        // Per-tile ACK state is cleared by the bump itself; there is no
        // longer a map to scan.
        self.repaint_generation.remove(&(tile_x, tile_y));
        self.slots.bump_generation(tile_x, tile_y)
    }

    /// Say that `gen`, the generation just started for the tile, is part of
    /// the exit repaint: its passes, those enqueued later (a stranded
    /// re-enqueue) included, carry the repaint bit. The next bump of the tile
    /// ends it.
    pub fn mark_repaint_generation(&mut self, tile_x: u8, tile_y: u8, r#gen: u16) {
        self.repaint_generation.insert((tile_x, tile_y), r#gen);
    }

    #[cfg(test)]
    pub fn queue_states_for_test(&self) -> Vec<(u8, u8, WorkState)> {
        self.priority_order
            .iter()
            .filter_map(|h| self.work.get(*h))
            .map(|w| (w.tile_x, w.tile_y, w.state))
            .collect()
    }

    /// Increment the per-(tile, generation) Cdf53 ACK counter. Called from
    /// the coverage-ACK handler in `IoBridge::dispatch_ack_datagram` for
    /// each `FragmentCoverage` entry whose `codec == Codec::Cdf53`. Drives
    /// the PixelPerfect transition via `tile_fully_acked`.
    ///
    /// Also increments `delivery_window_acked` so the
    /// `maybe_adjust_refinement_fraction` heuristic continues to see
    /// successful Cdf53 delivery and can grow the refinement bandwidth
    /// fraction.
    pub fn record_cdf53_ack(&mut self, tile_x: u8, tile_y: u8, generation: u16, pass_idx: u8) {
        // CDF53_PASS_COUNT is 14; any pass_idx ≥ 16 is corruption (wire
        // bit-flip in the ACK envelope, or an upstream encoder bug). Fail
        // loudly in debug builds; in release the modulo-mask ensures a
        // corrupted ACK aliases onto a real bit rather than overflowing
        // the shift — better than a silent UB, still a bug we'd want to
        // catch.
        debug_assert!(pass_idx < 16, "pass_idx {pass_idx} out of bitmap range");
        // Delivery accounting is generation-agnostic: this pass reached the
        // client, and a later supersession does not un-deliver those bytes.
        // The caller (`IoBridge::dispatch_ack_datagram`) passes the coverage
        // entry's emit-time generation, which may already be stale by the
        // time the ack arrives (ACK latency p50 is 145ms against a 33ms
        // frame) — that must still count toward the AIMD delivery window,
        // or churning screens under-count delivery and the refinement
        // fraction halves more aggressively than intended.
        // Duplicates cannot reach here -- `TransmissionLedger::resolve`
        // removes the record, so a repeated `wire_seq` resolves to nothing
        // and never becomes an ack.
        self.delivery_window_acked = self.delivery_window_acked.saturating_add(1);
        // Content completeness is generation-scoped: only the live
        // generation's mask means anything to the readers (tile_fully_acked,
        // cdf53_unacked_pass_mask, cdf53_unacked_tiles_for_gen), which are
        // all queried with `generation_for`'s current value. An ack naming a
        // superseded generation is silently ignored here — no reader looks up
        // a superseded generation: every reader only looks up the tile's live
        // generation.
        self.slots.record_ack(tile_x, tile_y, generation, pass_idx);
    }

    /// Mark the matching InFlight entry in `priority_queue` as `Acked` so the
    /// next `drain_priority_queue` retain drops it. Must be called from
    /// `IoBridge::dispatch_ack_datagram` for every coverage entry — without
    /// this, `drain_priority_queue` keeps re-emitting InFlight items every
    /// 2×RTT forever. This transition is needed for every codec:
    /// `record_cdf53_ack` covers only the PixelPerfect counter.
    ///
    /// Stale-generation, stale-pass, or already-resolved (Acked/Superseded)
    /// entries are skipped silently — late ACKs after `bump_generation` or
    /// duplicate per-fragment ACKs from a multi-fragment payload would
    /// otherwise log spurious panics.
    ///
    /// Cdf53 refinement work lives in `refinement_queue` and is removed at
    /// emit time by `drain_refinement_pass_major`, so it does not need this
    /// transition — but scanning that queue too is harmless and keeps the
    /// invariant uniform.
    pub fn mark_acked(&mut self, tile_x: u8, tile_y: u8, generation: u16, pass_idx: u8) {
        let Some(h) = self.slots.handle(tile_x, tile_y, pass_idx) else {
            return;
        };
        let Some(work) = self.work.get_mut(h) else {
            return;
        };
        // Counts *work items examined*, not calls. Anything reintroducing a
        // scan here must increment once per item inspected, or
        // `mark_acked_cost_does_not_grow_with_queue_depth` silently stops
        // measuring anything — an increment at the top of the function reads
        // 1 no matter what the body does.
        #[cfg(test)]
        self.mark_acked_comparisons
            .set(self.mark_acked_comparisons.get() + 1);
        // Stale-generation, stale-pass, or already-resolved entries are
        // skipped silently: late ACKs after bump_generation, and duplicate
        // per-fragment ACKs, are both normal.
        if work.generation == generation && work.state == WorkState::InFlight {
            work.state = WorkState::Acked;
        }
    }

    #[cfg(test)]
    pub fn delivery_window_acked_for_test(&self) -> u32 {
        self.delivery_window_acked
    }

    /// Returns true iff every pass named in `present_passes` for the given
    /// (tile, gen) has transitioned to `WorkState::Acked`. O(1) lookup. Used
    /// by `IoBridge` to signal `CodecState::PixelPerfect` once a tile is
    /// fully refined.
    ///
    /// `present_passes` is the tile's own bitmap (bit *i* set ⇒ pass *i* was
    /// actually sent), not a pass *count*: since sparse encoding skips empty
    /// bit-planes, the sent set is not necessarily a contiguous `0..N`
    /// prefix, so a count cannot express it. Pass a literal `0x3FFF` for "all
    /// 14 passes" when the caller isn't tracking a real sparse bitmap.
    pub fn tile_fully_acked(
        &self,
        tile_x: u8,
        tile_y: u8,
        generation: u16,
        present_passes: u16,
    ) -> bool {
        self.slots
            .fully_acked(tile_x, tile_y, generation, present_passes)
    }

    /// Returns the number of **distinct** pass_idxs ACKed for this
    /// (tile, gen). Diagnostic accessor; PixelPerfect transition uses
    /// `tile_fully_acked` instead.
    pub fn cdf53_passes_acked_count(&self, tile_x: u8, tile_y: u8, generation: u16) -> u8 {
        self.slots.acked_count(tile_x, tile_y, generation)
    }

    /// Bitmap of UNACKED passes for `(tile, gen)`. Bit i set means pass
    /// `i` is present but has not been acked. Returns `present_passes` when
    /// no ack entry exists (every present pass is unacked); returns 0 when
    /// every present pass has been acked. Used by `IoBridge`'s stranded-tile
    /// escalation to re-enqueue only the missing passes
    /// at the existing generation (no `bump_generation`, preserving
    /// the client's already-delivered passes for this tile).
    ///
    /// See `tile_fully_acked` for why this takes a bitmap rather than a count.
    pub fn cdf53_unacked_pass_mask(
        &self,
        tile_x: u8,
        tile_y: u8,
        generation: u16,
        present_passes: u16,
    ) -> u16 {
        self.slots
            .unacked_mask(tile_x, tile_y, generation, present_passes)
    }

    /// Filter the caller-provided `(tile, gen, present_passes)` tuples down
    /// to those not yet fully acked. Used by `IoBridge`'s stuck-tile
    /// resweep — the scheduler doesn't know which tiles are still in Cdf53
    /// codec state (that's in `metrics_tracker`), so the caller passes the
    /// candidate set in. Return shape is the bare `(tile_x, tile_y)` pair
    /// since callers re-derive `gen` / `present_passes` from the tile's
    /// metrics row.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn cdf53_unacked_tiles_for_gen(
        &self,
        candidates: &[((u8, u8), u16, u16)],
    ) -> Vec<(u8, u8)> {
        candidates
            .iter()
            .filter_map(|&((tx, ty), r#gen, present_passes)| {
                (!self.slots.fully_acked(tx, ty, r#gen, present_passes)).then_some((tx, ty))
            })
            .collect()
    }

    /// Number of (tile, gen) entries currently in `refinement_queue` whose
    /// (tile_x, tile_y) match the argument and state is not Acked /
    /// Superseded. The resweep skips tiles whose passes are still queued —
    /// they're not stuck, just unsent. O(queue) — cheap because queue is
    /// pruned every drain cycle.
    pub fn refinement_queue_holds_tile(&self, tile_x: u8, tile_y: u8) -> bool {
        (0..crate::narrow::u8_sat(PASS_SLOTS)).any(|p| {
            self.slots
                .handle(tile_x, tile_y, p)
                .and_then(|h| self.work.get(h))
                .is_some_and(|w| {
                    w.tile_x == tile_x
                        && w.tile_y == tile_y
                        && !matches!(w.state, WorkState::Acked | WorkState::Superseded)
                })
        })
    }

    /// Snapshot of (tile_x, tile_y, generation, passes_remaining) for
    /// every Cdf53 tile with outstanding work. Sources:
    ///   - `Pending`/`InFlight` entries in `refinement_queue`.
    ///   - Outstanding `FragmentCoverage` entries with `codec == Cdf53`
    ///     passed in via `coverage_snapshot` (caller-supplied because
    ///     coverage lives on `IoBridge`, not `Scheduler`).
    ///
    /// Used by `e2e_refinement_cancel` to assert old-gen work is fully
    /// dropped after `bump_generation`.
    #[cfg(feature = "cdf53-diag")]
    pub(crate) fn pending_refinement_snapshot(
        &self,
        coverage_snapshot: &[crate::transport::fragment_coverage::FragmentCoverage],
    ) -> Vec<(u8, u8, u16, u8)> {
        use std::collections::HashMap;
        let mut counts: HashMap<(u8, u8, u16), u8> = HashMap::new();
        // Source 1: Pending/InFlight entries still in the refinement order.
        for h in self.refinement_order.iter().flatten() {
            if let Some(w) = self.work.get(*h)
                && matches!(w.state, WorkState::Pending | WorkState::InFlight)
            {
                let c = counts
                    .entry((w.tile_x, w.tile_y, w.generation))
                    .or_insert(0);
                *c = c.saturating_add(1);
            }
        }
        // Source 2: outstanding Cdf53 coverage entries (emitted-but-not-ACKed
        // and not yet evicted). Caller passes these in because they live on
        // IoBridge.fragment_coverage, not on Scheduler.
        for entry in coverage_snapshot {
            if matches!(entry.codec, Codec::Cdf53) {
                let c = counts
                    .entry((entry.tile_x, entry.tile_y, entry.generation))
                    .or_insert(0);
                *c = c.saturating_add(1);
            }
        }
        counts
            .into_iter()
            .map(|((tx, ty, g), n)| (tx, ty, g, n))
            .collect()
    }

    /// Like `bump_generation` but returns the work that was superseded so
    /// callers can update downstream state (e.g. `PaletteTable::in_flight_carrying`).
    ///
    /// Finds the tile's work through its slot, not by walking the queues.
    /// This runs once per dirty tile per frame, and the queues hold a
    /// backlog of roughly one item per tile whenever the link is slower than
    /// the screen, so a queue walk made a full-screen change quadratic in
    /// the number of tiles. Every live item is reachable from its slot:
    /// `enqueue*` files it there and supersedes whatever the slot held.
    ///
    /// The superseded items stay in their queue, marked, until the next
    /// tick drops them -- as with plain `bump_generation`.
    #[must_use = "ResolvedTileWork is needed by IoBridge to update palette delivery state on supersession"]
    pub fn bump_generation_collecting(
        &mut self,
        tile_x: u8,
        tile_y: u8,
    ) -> (u16, Vec<ResolvedTileWork>) {
        let mut resolved: Vec<ResolvedTileWork> = Vec::new();
        for p in 0..crate::narrow::u8_sat(PASS_SLOTS) {
            let Some(h) = self.slots.handle(tile_x, tile_y, p) else {
                continue;
            };
            let Some(entry) = self.work.get_mut(h) else {
                continue;
            };
            #[cfg(test)]
            self.bump_comparisons.set(self.bump_comparisons.get() + 1);
            if !matches!(entry.state, WorkState::Pending | WorkState::InFlight) {
                continue;
            }
            let palette_id = if entry.codec == Codec::PalRle {
                debug_assert!(
                    entry.payload.len() >= 2,
                    "PalRle TileWork has malformed payload: {} bytes",
                    entry.payload.len()
                );
                entry.payload.get(1).copied()
            } else {
                None
            };
            let palette_bundled =
                entry.codec == Codec::PalRle && entry.payload.first().is_some_and(|f| f & 1 != 0);
            resolved.push(ResolvedTileWork {
                tile_x,
                tile_y,
                generation: entry.generation,
                pass: entry.pass_idx,
                codec: entry.codec,
                palette_id,
                palette_bundled,
                via_ack: false,
            });
            if entry.state == WorkState::Pending {
                self.pending_items -= 1;
            }
            entry.state = WorkState::Superseded;
        }
        self.repaint_generation.remove(&(tile_x, tile_y));
        (self.slots.bump_generation(tile_x, tile_y), resolved)
    }

    /// Drain the queues:
    ///
    /// - Drop `Superseded` and `Acked` entries (terminal states) from both queues.
    /// - Partition `budget_bytes` between priority and refinement work using
    ///   `refinement_bandwidth_fraction`. Empty-queue repurposing: if one queue
    ///   is empty the other receives the full budget.
    /// - Priority queue is drained with soft-cap semantics: the
    ///   item that crosses the budget is still returned; the loop stops before
    ///   the next eligible item.
    /// - Refinement queue is drained in pass-major order under a hard budget cap.
    ///
    /// Pass `usize::MAX` to disable budgeting.
    ///
    /// Thin wrapper over `tick_at` using the wall clock; see that method
    /// for the harness-facing variant that takes an explicit `now`.
    /// Test-only: every production caller passes an explicit clock via the
    /// `_at` variant, so this wall-clock path is gated out of production and
    /// out of the browserless harness. Under `tokio::time::pause()` a wall
    /// clock does not advance, which would silently freeze the retry gate.
    #[cfg(test)]
    pub fn tick(&mut self, budget_bytes: usize) -> Vec<TileWork> {
        self.tick_at(budget_bytes, Instant::now())
    }

    /// Same as `tick`, but takes the caller's `now` instead of reading
    /// `Instant::now()` internally, so the 2xRTT retry gate in
    /// `drain_priority_queue` (and the refinement `last_sent_at` stamp in
    /// `drain_refinement_pass_major`) advance on tokio's clock rather than
    /// the wall clock. This is what makes retransmission observable under
    /// `tokio::time::pause()` in the browserless harness.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn tick_at(&mut self, budget_bytes: usize, now: Instant) -> Vec<TileWork> {
        self.tick_at_with(budget_bytes, now, &|_, _, _| false)
    }

    /// `tick_at`, told which in-flight tile-passes something else is already
    /// responsible for re-sending.
    ///
    /// `recovery_owned(tile_x, tile_y, pass_idx)` returns true while another
    /// mechanism holds that pass and will retransmit it -- in production,
    /// the reliable emitter's retransmit cache. Such an item is never
    /// re-sent from here, however long it has been in flight.
    ///
    /// Without this, a priority tile had two retry paths racing one
    /// deadline. The emitter replays its cached datagram on RTO, with
    /// exponential backoff, under the retransmit budget, and sooner if the
    /// client NACKs. This queue re-sent the tile as a *new* emission --
    /// fresh `EmitKey`, fresh cache entry, fresh RTO -- on a fixed interval
    /// with no backoff. So one lost acknowledgement produced two resends,
    /// and each scheduler resend left the previous cache entry behind to
    /// keep retransmitting on its own until it was acknowledged separately.
    ///
    /// The retry here is a fallback:
    /// it fires only for a pass nobody else is holding. That happens when
    /// the cache has lost the entry without the scheduler hearing of an
    /// acknowledgement -- a cache wipe on `ConnectionLost`, a stuck entry
    /// retired by age, a coverage record evicted before its ACK arrived --
    /// and in those cases this is the only thing that would ever send the
    /// tile again on a static screen.
    pub fn tick_at_with(
        &mut self,
        budget_bytes: usize,
        now: Instant,
        recovery_owned: &dyn Fn(u8, u8, u8) -> bool,
    ) -> Vec<TileWork> {
        let fraction = self.refinement_bandwidth_fraction;
        let mut refinement_budget = crate::narrow::f32_usize(budget_bytes as f32 * fraction);
        self.last_refinement_budget = refinement_budget;
        let mut priority_budget = budget_bytes.saturating_sub(refinement_budget);

        // Empty-queue repurposing.
        if self.refinement_order.iter().all(|q| q.is_empty()) {
            priority_budget = budget_bytes;
            refinement_budget = 0;
        } else if self.priority_order.is_empty() {
            refinement_budget = budget_bytes;
            priority_budget = 0;
        }

        let mut emitted = Vec::new();
        let retry_after = self.retry_after;
        self.last_tick_retries.clear();
        Self::drain_priority_queue(
            &mut self.work,
            &mut self.priority_order,
            &mut self.pending_items,
            priority_budget,
            retry_after,
            now,
            recovery_owned,
            self.item_overhead,
            &mut emitted,
            &mut self.last_tick_retries,
        );
        let left_pending = Self::drain_refinement_pass_major(
            &mut self.work,
            &mut self.refinement_order,
            &mut self.refinement_deficit,
            &mut self.refinement_cursor,
            &mut self.refinement_fresh,
            #[cfg(any(test, feature = "browserless-harness"))]
            &self.pass0_sent,
            refinement_budget,
            now,
            self.item_overhead,
            &mut emitted,
        );
        self.pending_items -= left_pending;

        self.delivery_window_emitted = self
            .delivery_window_emitted
            .saturating_add(crate::narrow::u32_sat(emitted.len()));
        self.maybe_adjust_refinement_fraction();

        emitted
    }

    // `retries` is an observability out-parameter; bundling it with `out` would
    // only move the argument count into a type used once.
    #[allow(
        clippy::too_many_arguments,
        reason = "the scheduler's per-pass state (queue, budget, clocks, sinks) threaded through one helper"
    )]
    fn drain_priority_queue(
        work: &mut Slab<TileWork>,
        order: &mut VecDeque<Handle>,
        pending_items: &mut usize,
        budget: usize,
        retry_after: Duration,
        now: Instant,
        recovery_owned: &dyn Fn(u8, u8, u8) -> bool,
        item_overhead: usize,
        out: &mut Vec<TileWork>,
        retries: &mut Vec<usize>,
    ) {
        // Drop terminal-state entries first, freeing their slab slot.
        order.retain(|&h| match work.get(h) {
            Some(w) if matches!(w.state, WorkState::Superseded | WorkState::Acked) => {
                work.remove(h);
                false
            }
            Some(_) => true,
            None => false,
        });

        let mut spent = 0usize;
        for &h in order.iter() {
            let Some(w) = work.get_mut(h) else {
                continue;
            };
            let eligible = match w.state {
                WorkState::Pending => true,
                WorkState::InFlight => {
                    let overdue = w
                        .last_sent_at
                        .map(|t| now.duration_since(t) >= retry_after)
                        .unwrap_or(true);
                    // Checked second: it is a hash lookup per in-flight
                    // item, and almost every item is not overdue.
                    overdue && !recovery_owned(w.tile_x, w.tile_y, w.pass_idx)
                }
                // Terminal states: nothing further to send. Listed rather
                // than caught by `_` so a new WorkState has to declare
                // whether it is eligible instead of silently defaulting to
                // "never send this again".
                WorkState::Acked | WorkState::Superseded => false,
            };
            if !eligible {
                continue;
            }
            if spent >= budget {
                break;
            }
            if w.state == WorkState::InFlight {
                retries.push(out.len());
            } else {
                *pending_items -= 1;
            }
            w.state = WorkState::InFlight;
            w.last_sent_at = Some(now);
            spent = spent.saturating_add(w.payload.len() + item_overhead);
            out.push(w.clone());
        }
    }

    /// Harness-only: the set of tiles that have had a pass 0 sent.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn pass0_sent_handle(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(u8, u8)>>> {
        self.pass0_sent.clone()
    }

    /// File `h` at the back of its pass bucket, noting that the bucket has
    /// new work and whether it is the tile the last drain stopped at.
    fn push_refinement(&mut self, pass: u8, h: Handle, tile_x: u8, tile_y: u8) {
        let b = (pass as usize).min(PASS_SLOTS - 1);
        let fresh = &mut self.refinement_fresh[b];
        fresh.start.get_or_insert(self.refinement_order[b].len());
        fresh.cursor_pushed |= self.refinement_cursor[b] == Some((tile_x, tile_y));
        self.refinement_order[b].push_back(h);
    }

    /// Drop terminal entries from a bucket and, if the screen was queued
    /// again since the last drain, start the new run after the tile the last
    /// drain stopped at.
    ///
    /// A screen that changes faster than the link can carry it supersedes
    /// every queued pass and enqueues the whole screen again, in the same
    /// tile order, behind nothing. A drain that always starts at the front
    /// then spends its budget on the first few hundred tiles of that order,
    /// every change, and the rest of the screen never receives a byte.
    ///
    /// The tile the last drain sent from this bucket is gone from it (a sent
    /// pass leaves the queue) unless the screen changed and queued it again
    /// (`FreshRun::cursor_pushed`). Only then is the bucket rotated, and only
    /// its new run: older pending work (a backlog from an earlier change)
    /// stays at the front in age order, so a region that is re-sent every
    /// frame cannot push it back. Otherwise the bucket is a continuation and
    /// is left alone. No scan happens without a refill.
    ///
    /// If the tile the last drain stopped at has not changed (it is static),
    /// it is not queued again, no rotation happens, and that refill starts at
    /// the top. The cursor moves on with the next send, so this corrects
    /// itself on the following refill.
    ///
    /// Positions come from the queue's own order, not from coordinates, so
    /// this holds for whatever order the enqueuer walks the screen in.
    fn prune_and_rotate(
        work: &mut Slab<TileWork>,
        bucket: &mut VecDeque<Handle>,
        deficit: &mut RefinementDeficit,
        cursor: Option<(u8, u8)>,
        fresh: FreshRun,
    ) {
        let mut idx = 0usize;
        let mut removed_before_fresh = 0usize;
        bucket.retain(|&h| {
            let i = idx;
            idx += 1;
            let keep = match work.get(h) {
                Some(w) if matches!(w.state, WorkState::Superseded | WorkState::Acked) => {
                    deficit.pop(w.tile_x, w.tile_y);
                    work.remove(h);
                    false
                }
                Some(_) => true,
                None => {
                    debug_assert!(false, "orphaned refinement handle: deficit would drift");
                    false
                }
            };
            if !keep && fresh.start.is_some_and(|f| i < f) {
                removed_before_fresh += 1;
            }
            keep
        });
        let (Some(start), true, Some((cx, cy))) = (fresh.start, fresh.cursor_pushed, cursor) else {
            return;
        };
        let run = &mut bucket.make_contiguous()[start - removed_before_fresh..];
        let at = run.iter().position(|h| {
            work.get(*h)
                .is_some_and(|w| w.tile_x == cx && w.tile_y == cy)
        });
        if let Some(i) = at {
            run.rotate_left(i + 1);
        }
    }

    /// Drain refinement work in pass-major order: every tile's pass 0 before
    /// any tile's pass 1. `refinement_order` is already bucketed by
    /// `pass_idx`, so this is a walk over the buckets in order rather than a
    /// repeated `min()` scan over a flat queue.
    // The drain's state arrives as separate borrows of `Scheduler`'s fields;
    // a bundling struct would be used once.
    #[allow(
        clippy::too_many_arguments,
        reason = "the scheduler's per-pass state (queue, budget, clocks, sinks) threaded through one helper"
    )]
    fn drain_refinement_pass_major(
        work: &mut Slab<TileWork>,
        order: &mut [VecDeque<Handle>; PASS_SLOTS],
        deficit: &mut RefinementDeficit,
        cursor: &mut [Option<(u8, u8)>; PASS_SLOTS],
        fresh: &mut [FreshRun; PASS_SLOTS],
        #[cfg(any(test, feature = "browserless-harness"))] pass0_sent: &std::sync::Mutex<
            std::collections::HashSet<(u8, u8)>,
        >,
        budget: usize,
        now: Instant,
        item_overhead: usize,
        out: &mut Vec<TileWork>,
    ) -> usize {
        // Items sent that were `Pending`, for `pending_items`.
        let mut left_pending = 0usize;
        // Drop terminal-state entries first, freeing their slab slot.
        // Mirrors drain_priority_queue. Without this, plain bump_generation
        // (which only marks Superseded without retain) leaves stale
        // Pending->Superseded entries that re-emit on the next tick with
        // old gen values — corrupting the client integrator (which clears
        // its tile state on gen change).
        for ((bucket, cursor), fresh) in order.iter_mut().zip(cursor.iter()).zip(fresh.iter_mut()) {
            Self::prune_and_rotate(work, bucket, deficit, *cursor, *fresh);
            *fresh = FreshRun::default();
        }

        let mut spent = 0usize;
        for (bucket, cursor) in order.iter_mut().zip(cursor.iter_mut()) {
            while let Some(&h) = bucket.front() {
                let cost = match work.get(h) {
                    Some(w) => w.payload.len() + item_overhead,
                    None => {
                        // Orphaned handle (shouldn't happen); drop and move on.
                        debug_assert!(false, "orphaned refinement handle: deficit would drift");
                        bucket.pop_front();
                        continue;
                    }
                };
                // Soft for the first item, like the priority queue: a budget
                // smaller than one item (a share of a share, when the caller
                // admits a few hundred bytes at a time) would otherwise never
                // let this pass go, however many times it was asked.
                if budget == 0 || (spent > 0 && spent + cost > budget) {
                    return left_pending;
                }
                bucket.pop_front();
                if let Some(mut w) = work.remove(h) {
                    deficit.pop(w.tile_x, w.tile_y);
                    if w.state == WorkState::Pending {
                        left_pending += 1;
                    }
                    w.last_sent_at = Some(now);
                    w.state = WorkState::InFlight;
                    spent += cost;
                    *cursor = Some((w.tile_x, w.tile_y));
                    #[cfg(any(test, feature = "browserless-harness"))]
                    if w.pass_idx == 0 {
                        pass0_sent.lock().unwrap().insert((w.tile_x, w.tile_y));
                    }
                    out.push(w);
                }
            }
        }
        left_pending
    }

    fn maybe_adjust_refinement_fraction(&mut self) {
        const ADJUST_AFTER_ROUNDS: u32 = 10;
        const LOW_DELIVERY: f32 = 0.5;
        const HIGH_DELIVERY: f32 = 0.8;
        const MIN_FRACTION: f32 = 0.05;
        const MAX_FRACTION: f32 = 0.2;

        // Empty window = no signal. Don't tick either streak counter and don't
        // reset the window; we may accumulate a partial round if work resumes
        // before the next tick. The window will reset naturally once work flows.
        if self.delivery_window_emitted == 0 {
            return;
        }

        let rate = self.delivery_window_acked as f32 / self.delivery_window_emitted as f32;

        if rate < LOW_DELIVERY {
            self.low_delivery_rounds += 1;
            self.high_delivery_rounds = 0;
            if self.low_delivery_rounds >= ADJUST_AFTER_ROUNDS {
                self.refinement_bandwidth_fraction =
                    (self.refinement_bandwidth_fraction * 0.5).max(MIN_FRACTION);
                self.low_delivery_rounds = 0;
            }
        } else if rate >= HIGH_DELIVERY {
            self.high_delivery_rounds += 1;
            self.low_delivery_rounds = 0;
            if self.high_delivery_rounds >= ADJUST_AFTER_ROUNDS {
                self.refinement_bandwidth_fraction =
                    (self.refinement_bandwidth_fraction * 2.0).min(MAX_FRACTION);
                self.high_delivery_rounds = 0;
            }
        } else {
            self.low_delivery_rounds = self.low_delivery_rounds.saturating_sub(1);
            self.high_delivery_rounds = self.high_delivery_rounds.saturating_sub(1);
        }

        self.delivery_window_emitted = 0;
        self.delivery_window_acked = 0;
    }

    /// Diagnostic accessor: current refinement-bandwidth fraction.
    /// Refinement budget handed to the most recent `tick_at`.
    /// Positions, in the last tick's output, of re-sends of a pass that was
    /// already in flight. Observability only.
    pub fn last_tick_retries(&self) -> &[usize] {
        &self.last_tick_retries
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn last_refinement_budget(&self) -> usize {
        self.last_refinement_budget
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn current_refinement_fraction(&self) -> f32 {
        self.refinement_bandwidth_fraction
    }

    /// Enqueue all passes for a refinement tile. Each pass becomes one
    /// TileWork with pass_idx 0..passes.len()-1 and total_passes = passes.len().
    ///
    /// Thin wrapper over `enqueue_refinement_at` using the wall clock.
    /// Test-only: every production caller passes an explicit clock via the
    /// `_at` variant, so this wall-clock path is gated out of production and
    /// out of the browserless harness. Under `tokio::time::pause()` a wall
    /// clock does not advance, which would silently freeze the retry gate.
    #[cfg(test)]
    pub fn enqueue_refinement(&mut self, tile_x: u8, tile_y: u8, r#gen: u16, passes: Vec<Vec<u8>>) {
        self.enqueue_refinement_at(tile_x, tile_y, r#gen, passes, Instant::now());
    }

    /// Same as `enqueue_refinement`, but takes the caller's `now` instead
    /// of reading `Instant::now()` internally.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn enqueue_refinement_at(
        &mut self,
        tile_x: u8,
        tile_y: u8,
        r#gen: u16,
        passes: Vec<Vec<u8>>,
        now: Instant,
    ) {
        let total = crate::narrow::u8_sat(passes.len());
        for (pass_idx, payload) in passes.into_iter().enumerate() {
            let pass_idx = crate::narrow::u8_sat(pass_idx);
            self.supersede_live_handle(tile_x, tile_y, pass_idx);
            let w = TileWork {
                tile_x,
                tile_y,
                generation: r#gen,
                pass_idx,
                total_passes: total,
                codec: Codec::Cdf53,
                payload,
                queued_at: now,
                last_sent_at: None,
                state: WorkState::Pending,
                repaint: false,
            };
            let h = self.work.insert(w);
            self.pending_items += 1;
            self.slots.set_handle(tile_x, tile_y, pass_idx, Some(h));
            self.push_refinement(pass_idx, h, (tile_x, tile_y).0, (tile_x, tile_y).1);
            self.refinement_deficit.push(tile_x, tile_y);
        }
    }

    /// Stranded-recovery enqueue: take a subset of CDF53 passes
    /// (specified by `pass_mask`, bit `i` set ⇒ payload `i` of the subset)
    /// and enqueue each at its true absolute pass index. `payloads` must
    /// contain exactly `pass_mask.count_ones()` entries, in ascending
    /// bit-position order.
    ///
    /// `total_passes` is set to 14 (the full CDF53 pass count) so the
    /// client's coverage bookkeeping still treats the (tile, gen) as a
    /// 14-pass progressive emission, not as a fresh series of N short
    /// emissions. The caller's mask preserves the partial-bitmap state
    /// the client already built up for this generation.
    ///
    /// Thin wrapper over `enqueue_refinement_subset_at` using the wall clock.
    /// Test-only: every production caller passes an explicit clock via the
    /// `_at` variant, so this wall-clock path is gated out of production and
    /// out of the browserless harness. Under `tokio::time::pause()` a wall
    /// clock does not advance, which would silently freeze the retry gate.
    #[cfg(test)]
    pub fn enqueue_refinement_subset(
        &mut self,
        tile_x: u8,
        tile_y: u8,
        r#gen: u16,
        pass_mask: u16,
        payloads: Vec<Vec<u8>>,
    ) {
        self.enqueue_refinement_subset_at(
            tile_x,
            tile_y,
            r#gen,
            pass_mask,
            payloads,
            Instant::now(),
        );
    }

    /// Same as `enqueue_refinement_subset`, but takes the caller's `now`
    /// instead of reading `Instant::now()` internally.
    #[allow(
        clippy::too_many_arguments,
        reason = "the scheduler's per-pass state (queue, budget, clocks, sinks) threaded through one helper"
    )]
    pub fn enqueue_refinement_subset_at(
        &mut self,
        tile_x: u8,
        tile_y: u8,
        r#gen: u16,
        pass_mask: u16,
        payloads: Vec<Vec<u8>>,
        now: Instant,
    ) {
        debug_assert_eq!(
            pass_mask.count_ones() as usize,
            payloads.len(),
            "pass_mask popcount must match payloads length"
        );
        // Every pass of a generation, a stranded re-enqueue's included, is
        // marked or not as the generation was when it was started.
        let repaint = self.repaint_generation.get(&(tile_x, tile_y)) == Some(&r#gen);
        let mut iter = payloads.into_iter();
        for pass_idx in 0..16u8 {
            if (pass_mask & (1u16 << pass_idx)) == 0 {
                continue;
            }
            let Some(payload) = iter.next() else { break };
            self.supersede_live_handle(tile_x, tile_y, pass_idx);
            let w = TileWork {
                tile_x,
                tile_y,
                generation: r#gen,
                pass_idx,
                total_passes: crate::narrow::u8_sat(crate::encoder::cdf53::CDF53_PASS_COUNT),
                codec: Codec::Cdf53,
                payload,
                queued_at: now,
                last_sent_at: None,
                state: WorkState::Pending,
                repaint,
            };
            let h = self.work.insert(w);
            self.pending_items += 1;
            self.slots.set_handle(tile_x, tile_y, pass_idx, Some(h));
            self.push_refinement(pass_idx, h, (tile_x, tile_y).0, (tile_x, tile_y).1);
            self.refinement_deficit.push(tile_x, tile_y);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_sized_scheduler_has_empty_queue_and_zeroed_generations() {
        let s = Scheduler::new(5, 4);
        assert_eq!(s.queue_len(), 0);
        assert_eq!(s.generation_for(2, 1), 0);
        assert_eq!(s.cols(), 5);
        assert_eq!(s.rows(), 4);
    }

    #[test]
    fn resize_clears_state() {
        let mut s = Scheduler::new(2, 2);
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1, 2, 3]));
        assert_eq!(s.queue_len(), 1);
        s.resize(8, 6);
        assert_eq!(s.queue_len(), 0);
        assert_eq!(s.generation_for(7, 5), 0);
    }

    #[test]
    fn bump_generation_increments_and_wraps_at_16_bits() {
        let mut s = Scheduler::new(4, 4);
        assert_eq!(s.bump_generation(1, 2), 1);
        assert_eq!(s.bump_generation(1, 2), 2);
        for _ in 0..14 {
            s.bump_generation(1, 2);
        }
        assert_eq!(s.generation_for(1, 2), 16, "no wrap at 16");
        for _ in 16..=0xFFFF {
            s.bump_generation(1, 2);
        }
        assert_eq!(s.generation_for(1, 2), 0, "wraps after 65536 bumps");
    }

    #[test]
    fn bump_generation_supersedes_matching_in_flight_work() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(1, 2, 0, vec![1, 2, 3]));
        s.enqueue(TileWork::raw_for_test(3, 0, 0, vec![4, 5, 6]));
        s.bump_generation(1, 2);
        // (1,2) work superseded; (3,0) work untouched.
        let states = s.queue_states_for_test();
        assert!(
            states
                .iter()
                .any(|(x, y, st)| *x == 1 && *y == 2 && *st == WorkState::Superseded)
        );
        assert!(
            states
                .iter()
                .any(|(x, y, st)| *x == 3 && *y == 0 && *st == WorkState::Pending)
        );
    }

    #[test]
    fn bump_generation_supersedes_regardless_of_work_generation() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(1, 2, 3, vec![1]));
        // The queued work is at gen=3; bumping any gen on that tile invalidates it.
        s.bump_generation(1, 2);
        let states = s.queue_states_for_test();
        assert!(
            states
                .iter()
                .any(|(x, y, st)| *x == 1 && *y == 2 && *st == WorkState::Superseded)
        );
    }

    #[test]
    fn enqueue_normalizes_state_to_pending_and_refreshes_queued_at() {
        let mut s = Scheduler::new(4, 4);
        let stale_instant = Instant::now() - Duration::from_secs(10);
        let before_enqueue = Instant::now();
        s.enqueue(TileWork {
            tile_x: 1,
            tile_y: 2,
            generation: 0,
            pass_idx: 0,
            total_passes: 1,
            codec: Codec::Solid,
            payload: vec![1, 2, 3],
            queued_at: stale_instant,
            last_sent_at: Some(stale_instant),
            state: WorkState::Acked, // wrong state — enqueue must normalize
            repaint: false,
        });
        let queued = s.peek_for_test();
        assert_eq!(queued.len(), 1);
        let w = &queued[0];
        assert_eq!(w.state, WorkState::Pending);
        assert!(w.last_sent_at.is_none());
        assert!(
            w.queued_at >= before_enqueue,
            "queued_at must be refreshed by enqueue"
        );
    }

    #[test]
    fn tick_returns_pending_and_promotes_to_inflight() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1, 2, 3]));
        s.enqueue(TileWork::raw_for_test(1, 0, 0, vec![4, 5, 6]));
        let out = s.tick(usize::MAX);
        assert_eq!(out.len(), 2);
        for w in &s.peek_for_test() {
            assert_eq!(w.state, WorkState::InFlight);
            assert!(w.last_sent_at.is_some());
        }
    }

    #[test]
    fn tick_drops_superseded_entries() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1]));
        s.bump_generation(0, 0); // marks the work Superseded
        let out = s.tick(usize::MAX);
        assert!(out.is_empty());
        assert_eq!(s.queue_len(), 0);
    }

    #[test]
    fn tick_retries_inflight_after_2x_rtt() {
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(10));
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1]));
        let first = s.tick(usize::MAX);
        assert_eq!(first.len(), 1);
        assert!(s.last_tick_retries().is_empty(), "a first send is no retry");

        // Immediately ticking again — within 2×RTT, no retry.
        let second = s.tick(usize::MAX);
        assert!(second.is_empty());

        std::thread::sleep(Duration::from_millis(15));
        let third = s.tick(usize::MAX);
        assert_eq!(third.len(), 1, "InFlight work should retry after 2×RTT");
        assert_eq!(s.last_tick_retries(), &[0], "and it is reported as a retry");
    }

    /// The retry gate is the caller's ACK deadline, not a multiple of the
    /// transport RTT, so a frame tick that lands before an acknowledgement
    /// could possibly have returned does not re-send the tile.
    #[test]
    fn an_unacknowledged_tile_is_not_resent_on_the_next_frame_tick() {
        let mut s = Scheduler::new(4, 4);
        // What the bridge passes once it has ACK-latency samples: never
        // below the emitter's 150 ms floor.
        s.set_retry_after(Duration::from_millis(150));
        let t0 = Instant::now();
        s.enqueue_at(TileWork::raw_for_test(0, 0, 0, vec![1]), t0);
        assert_eq!(s.tick_at(usize::MAX, t0).len(), 1);

        // Four frames at 30 fps: the acknowledgement is still in flight.
        for frame in 1..=4u64 {
            let t = t0 + Duration::from_micros(frame * 33_333);
            assert!(
                s.tick_at(usize::MAX, t).is_empty(),
                "frame {frame}: re-sent before its acknowledgement was due"
            );
        }
        // Past the deadline it is still recovered.
        let late = t0 + Duration::from_millis(150);
        assert_eq!(s.tick_at(usize::MAX, late).len(), 1);
    }

    /// While something else holds the pass, this queue leaves it alone --
    /// and takes over the moment nothing does.
    #[test]
    fn an_in_flight_tile_someone_else_will_resend_is_not_resent_here() {
        use std::cell::Cell;
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(150));
        let t0 = Instant::now();
        s.enqueue_at(TileWork::raw_for_test(2, 1, 0, vec![1]), t0);
        s.enqueue_at(TileWork::raw_for_test(3, 3, 0, vec![2]), t0);

        // First send is never gated: nobody holds a pass that has not gone
        // out yet, and a predicate that says otherwise must not block it.
        let asked = Cell::new(0usize);
        let first = s.tick_at_with(usize::MAX, t0, &|_, _, _| {
            asked.set(asked.get() + 1);
            true
        });
        assert_eq!(first.len(), 2);
        assert_eq!(asked.get(), 0, "Pending work is not subject to the check");

        // Well past the deadline. (2,1) is held elsewhere; (3,3) is not.
        let late = t0 + Duration::from_secs(5);
        let resent = s.tick_at_with(usize::MAX, late, &|x, y, p| (x, y, p) == (2, 1, 0));
        assert_eq!(resent.len(), 1, "only the pass nobody else holds");
        assert_eq!((resent[0].tile_x, resent[0].tile_y), (3, 3));

        // The other mechanism lets go without an acknowledgement having
        // reached the scheduler. This is now the only path left, and it
        // takes it at once: the deadline has long since passed.
        let fallback = s.tick_at_with(usize::MAX, late, &|_, _, _| false);
        assert_eq!(fallback.len(), 1);
        assert_eq!((fallback[0].tile_x, fallback[0].tile_y), (2, 1));
    }

    #[test]
    fn inflight_work_becomes_retryable_after_two_rtts_of_injected_time() {
        // Companion to `tick_retries_inflight_after_2x_rtt`, but drives the
        // 2xRTT gate entirely through injected `Instant` values instead of
        // `std::thread::sleep`. Under `tokio::time::pause()` in the
        // browserless harness, no wall-clock time ever passes, so if
        // `tick_at`/`enqueue_at` silently fell back to `Instant::now()`
        // internally, this would fail even though the wall-clock sibling
        // test above keeps passing.
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(100));
        let t0 = Instant::now();
        s.enqueue_at(TileWork::raw_for_test(0, 0, 0, vec![1, 2, 3]), t0);

        // Drain once so the item goes InFlight.
        let first = s.tick_at(usize::MAX, t0);
        assert_eq!(first.len(), 1, "the pending item must drain once");
        assert!(
            s.tick_at(usize::MAX, t0).is_empty(),
            "must not retry immediately"
        );

        // 2 x RTT later it is eligible again, with no wall-clock time having passed.
        let later = t0 + Duration::from_millis(100);
        assert!(
            !s.tick_at(usize::MAX, later).is_empty(),
            "must retry after 2xRTT of injected time"
        );
    }

    #[test]
    fn mark_acked_stops_retry_for_non_cdf53_tile() {
        // Regression for the on_ack deletion: without a queue-state
        // flip on ACK, Solid/PalRle items in priority_queue stay
        // InFlight and retry every 2×RTT forever.
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(10));
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1]));
        let first = s.tick(usize::MAX);
        assert_eq!(first.len(), 1, "first tick emits");

        // ACK arrives, marks the entry Acked.
        s.mark_acked(0, 0, 0, 0);

        std::thread::sleep(Duration::from_millis(15));
        let after_rtt = s.tick(usize::MAX);
        assert!(
            after_rtt.is_empty(),
            "Acked work must NOT retry after 2×RTT (priority_queue retain drops it)"
        );
    }

    #[test]
    fn mark_acked_stale_generation_is_noop() {
        // After bump_generation, an old-gen ACK has nothing to mark; the
        // current-gen InFlight entry must NOT be touched.
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(10));
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1]));
        let _ = s.tick(usize::MAX); // entry now InFlight at gen=0
        let gen1 = s.bump_generation(0, 0);
        assert_eq!(gen1, 1);
        s.enqueue(TileWork::raw_for_test(0, 0, gen1, vec![2]));
        let _ = s.tick(usize::MAX); // gen=1 entry now InFlight too

        // Late ACK for gen=0 — must be silently ignored, not flip gen=1.
        s.mark_acked(0, 0, 0, 0);

        // Wait past retry threshold: gen=1 must still retry because no ACK
        // landed for it.
        std::thread::sleep(Duration::from_millis(15));
        let retried = s.tick(usize::MAX);
        assert_eq!(retried.len(), 1, "gen=1 still InFlight, retries");
        assert_eq!(retried[0].generation, 1);
    }

    #[test]
    fn mark_acked_duplicate_calls_are_noop() {
        // Multi-fragment payloads make the client send N ACKs with the same
        // (tile_x, tile_y, generation, pass_idx) key. The first call marks
        // Acked; subsequent calls find no InFlight entry and must no-op.
        let mut s = Scheduler::new(4, 4);
        s.set_retry_after(Duration::from_millis(10));
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1]));
        let _ = s.tick(usize::MAX);
        s.mark_acked(0, 0, 0, 0);
        s.mark_acked(0, 0, 0, 0); // duplicate
        s.mark_acked(0, 0, 0, 0); // duplicate

        // Enqueue a new gen-0 entry — it must NOT be confused with the
        // already-Acked one; the new entry should be Pending and emitted.
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![2]));
        let out = s.tick(usize::MAX);
        assert_eq!(out.len(), 1, "new Pending entry emits");
    }

    /// `mark_acked` must not scan the queue. It is cheap today only because
    /// refinement work is removed from the queue at emit time; the repair
    /// redesign holds work until it is acknowledged, at which point a linear
    /// scan becomes O(n^2) over the whole session.
    #[test]
    fn mark_acked_cost_does_not_grow_with_queue_depth() {
        fn comparisons_with_queue_depth(depth: u8) -> u64 {
            let mut s = Scheduler::new(16, 16);
            let now = Instant::now();
            for i in 0..depth {
                let mut w = TileWork::raw_for_test(i % 16, i / 16, 0, vec![0u8; 8]);
                w.pass_idx = 0;
                s.enqueue_at(w, now);
            }
            // Acknowledge the tile enqueued *last*. That is the worst case
            // for a scan walking from the front, so a reintroduced scan shows
            // up as a count proportional to depth. Targeting the first-
            // enqueued tile instead would let a front-walking scan match on
            // its first comparison and look O(1).
            let last = depth - 1;
            s.mark_acked_comparisons.set(0);
            s.mark_acked(last % 16, last / 16, 0, 0);
            s.mark_acked_comparisons.get()
        }

        let shallow = comparisons_with_queue_depth(4);
        let deep = comparisons_with_queue_depth(200);
        // Absolute bound as well as depth-invariance: a counter that is
        // stuck at a constant satisfies `deep <= shallow + 2` trivially, so
        // depth-invariance alone cannot distinguish "examines one item" from
        // "is not measuring anything".
        assert!(
            deep <= 2,
            "mark_acked examined {deep} work items for one acknowledgement -- \
             it must resolve through the slot index, not walk the queue"
        );
        assert!(
            deep <= shallow + 2,
            "mark_acked examined {deep} items at depth 200 versus {shallow} at \
             depth 4 -- it is scanning the queue, which is O(n^2) once work is \
             held until acknowledged"
        );
    }

    #[test]
    fn tick_respects_budget_bytes() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![0; 100]));
        s.enqueue(TileWork::raw_for_test(1, 0, 0, vec![0; 100]));
        s.enqueue(TileWork::raw_for_test(2, 0, 0, vec![0; 100]));
        let out = s.tick(150);
        // First (100) fits; second (cumulative 200) crosses 150 but is returned
        // as a whole tile (we allow up to and including the tile that crosses the cap).
        // Third never gets eligibility because the budget check breaks the loop.
        assert_eq!(
            out.len(),
            2,
            "budget allows whole tiles up to and including the one that crosses the cap"
        );
        assert_eq!(
            s.queue_len(),
            3,
            "all three are still queued; tick doesn't drop InFlight until ACK or supersede"
        );
    }

    /// The tick budget is in the unit the caller bills: with an item overhead
    /// set, every item costs its payload plus that overhead, so a 4-byte
    /// solid tile is not mistaken for a 4-byte datagram.
    #[test]
    fn an_item_overhead_is_charged_against_the_budget() {
        let mut s = Scheduler::new(4, 4);
        s.set_item_overhead(26);
        for x in 0..4 {
            s.enqueue(TileWork::raw_for_test(x, 0, 0, vec![0; 4]));
        }
        // 30 B each on the wire: a 70 B budget admits the two that bring the
        // total to 60 and the third that crosses it.
        assert_eq!(s.tick(70).len(), 3);
        let mut plain = Scheduler::new(4, 4);
        for x in 0..4 {
            plain.enqueue(TileWork::raw_for_test(x, 0, 0, vec![0; 4]));
        }
        assert_eq!(plain.tick(70).len(), 4, "payload-only: 4 B each fits all");
    }

    /// A refinement budget smaller than one item still lets one item out, or
    /// a caller admitting a few hundred bytes at a time would never send a
    /// pass larger than that. Zero stays zero.
    #[test]
    fn the_refinement_queue_admits_one_item_whatever_the_budget() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue_refinement(0, 0, 0, vec![vec![0u8; 500], vec![0u8; 500]]);
        assert!(
            s.tick_at(0, Instant::now()).is_empty(),
            "a zero budget sends nothing"
        );
        let out = s.tick_at(100, Instant::now());
        assert_eq!(out.len(), 1, "one item crosses a budget it does not fit");
        assert_eq!(s.refinement_queue_len(), 1);
    }

    /// `pending_items` agrees with a full scan after every operation of a
    /// random sequence over enqueue (both queues), tick, ack, supersede,
    /// bump, clear. Skipping the decrement in any one transition makes this
    /// fail.
    #[test]
    fn the_pending_counter_matches_a_full_scan() {
        let mut s = Scheduler::new(4, 4);
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut fired = [0u32; 8];
        for step in 0..3_000 {
            let r = next();
            let (tx, ty) = ((r >> 8) as u8 % 4, (r >> 16) as u8 % 4);
            let op = (r % 8) as usize;
            fired[op] += 1;
            match op {
                0 => s.enqueue(TileWork::raw_for_test(tx, ty, 0, vec![0; 10])),
                1 => {
                    s.enqueue_refinement(tx, ty, 0, vec![vec![0u8; 10]; 1 + (r >> 24) as usize % 3])
                }
                2 => {
                    s.tick((r >> 24) as usize % 80);
                }
                3 => {
                    let g = s.generation_for(tx, ty);
                    s.mark_acked(tx, ty, g, (r >> 24) as u8 % 3);
                }
                4 => s.supersede_pending_for_tile(tx, ty),
                5 => {
                    let _ = s.bump_generation(tx, ty);
                }
                6 => {
                    let _ = s.bump_generation_collecting(tx, ty);
                }
                _ => {
                    if r >> 40 & 0x7 == 0 {
                        s.clear();
                    }
                }
            }
            assert_eq!(
                s.pending_items,
                s.pending_items_recomputed(),
                "step {step} op {op}"
            );
            assert_eq!(
                s.has_pending_work(),
                s.refinement_queue_len() > 0 || s.pending_items_recomputed() > 0
            );
        }
        assert!(fired.iter().take(7).all(|&n| n > 100), "{fired:?}");
    }

    #[test]
    fn pending_work_is_work_not_yet_sent() {
        let mut s = Scheduler::new(4, 4);
        assert!(!s.has_pending_work());
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![0; 10]));
        assert!(s.has_pending_work());
        s.tick(usize::MAX);
        assert_eq!(s.queue_len(), 1, "sent, awaiting its acknowledgement");
        assert!(!s.has_pending_work(), "in flight is not pending");
        s.enqueue_refinement(1, 1, 0, vec![vec![0u8; 10]]);
        assert!(s.has_pending_work());
    }

    #[test]
    fn clear_drains_queue_but_preserves_generations() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(1, 2); // gen = 1
        s.bump_generation(1, 2); // gen = 2
        s.enqueue(TileWork::raw_for_test(1, 2, 2, vec![1, 2]));
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![3, 4]));
        assert_eq!(s.queue_len(), 2);
        s.clear();
        assert_eq!(s.queue_len(), 0);
        // Generations survive so stale-gen ACKs from prior session are still
        // distinguishable from current-gen work in any new tile we enqueue.
        assert_eq!(s.generation_for(1, 2), 2);
    }

    #[test]
    fn bump_generation_collecting_returns_superseded_palrle_work() {
        use crate::transport::protocol::Codec;
        let mut s = Scheduler::new(2, 2);
        s.enqueue(TileWork {
            tile_x: 1,
            tile_y: 0,
            generation: 0,
            pass_idx: 0,
            total_passes: 1,
            codec: Codec::PalRle,
            payload: vec![0x01u8, 9, 0, 0, 0, 0],
            queued_at: Instant::now(),
            last_sent_at: None,
            state: WorkState::Pending,
            repaint: false,
        });
        let _ = s.tick(usize::MAX);
        let (new_gen, resolved) = s.bump_generation_collecting(1, 0);
        assert_eq!(new_gen, 1); // generation incremented
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].codec, Codec::PalRle);
        assert_eq!(resolved[0].palette_id, Some(9));
        assert!(!resolved[0].via_ack);
    }

    /// `bump_generation_collecting` runs once per dirty tile per frame, and
    /// on a link slower than the screen the queue holds about one item per
    /// tile. Walking the queue there made a full-screen change quadratic in
    /// the number of tiles: 40-70 ms a frame at 1080p, seconds at 4K.
    #[test]
    fn bump_collecting_cost_does_not_grow_with_queue_depth() {
        fn comparisons_with_queue_depth(depth: u16) -> u64 {
            let mut s = Scheduler::new(200, 100);
            let now = Instant::now();
            for i in 0..depth {
                let (x, y) = ((i % 200) as u8, (i / 200) as u8);
                s.enqueue_at(TileWork::raw_for_test(x, y, 0, vec![0u8; 8]), now);
            }
            // The tile enqueued last: worst case for a front-to-back walk.
            let last = depth - 1;
            s.bump_comparisons.set(0);
            let (_, resolved) =
                s.bump_generation_collecting((last % 200) as u8, (last / 200) as u8);
            assert_eq!(resolved.len(), 1, "the tile's own work is reported");
            s.bump_comparisons.get()
        }

        let shallow = comparisons_with_queue_depth(4);
        let deep = comparisons_with_queue_depth(16_000);
        assert_eq!(shallow, 1, "one item is queued for the tile");
        assert_eq!(
            deep, shallow,
            "bump_generation_collecting examined {deep} work items at depth \
             16,000 versus {shallow} at depth 4 -- it is walking the queue"
        );
    }

    /// The bump no longer edits the queues, so the tick has to be what
    /// keeps superseded work off the wire and out of memory -- for both
    /// queues, and for work that was already in flight.
    #[test]
    fn work_superseded_by_a_collecting_bump_is_dropped_by_the_next_tick() {
        let mut s = Scheduler::new(4, 4);
        s.enqueue(TileWork::raw_for_test(0, 0, 0, vec![1; 8])); // will be in flight
        let _ = s.tick(usize::MAX);
        s.enqueue_refinement(1, 0, 0, vec![vec![2; 8], vec![3; 8]]);
        s.enqueue(TileWork::raw_for_test(2, 0, 0, vec![4; 8])); // untouched

        let (_, in_flight) = s.bump_generation_collecting(0, 0);
        let (_, refining) = s.bump_generation_collecting(1, 0);
        assert_eq!(in_flight.len(), 1);
        assert_eq!(refining.len(), 2, "both queued passes are reported");
        assert!(!s.refinement_queue_holds_tile(1, 0));

        let out = s.tick(usize::MAX);
        let sent: Vec<(u8, u8)> = out.iter().map(|w| (w.tile_x, w.tile_y)).collect();
        assert_eq!(sent, vec![(2, 0)], "only the tile nobody bumped is sent");
        assert_eq!(s.queue_len(), 1);
        assert_eq!(s.refinement_queue_len(), 0);

        // A second bump finds nothing left to supersede.
        let (_, again) = s.bump_generation_collecting(0, 0);
        assert!(again.is_empty());
    }

    #[test]
    fn refinement_pass_major_round_robin() {
        let mut sch = Scheduler::new(32, 24);
        // 2 tiles × 4 passes each (4 passes instead of 14 for brevity).
        let passes_a: Vec<Vec<u8>> = (0..4).map(|i| vec![b'A', i as u8]).collect();
        let passes_b: Vec<Vec<u8>> = (0..4).map(|i| vec![b'B', i as u8]).collect();
        sch.enqueue_refinement(0, 0, 0, passes_a);
        sch.enqueue_refinement(1, 0, 0, passes_b);

        // Drain in tick() calls; assert pass-major order:
        //   (0,0,p0), (1,0,p0), (0,0,p1), (1,0,p1), ...
        // Budget=3 with 2-byte payloads: repurposing gives refinement_budget=3;
        // `>` check emits 1 item (spent=2, 2+2=4>3 stops), ensuring one item per tick.
        let mut emitted: Vec<(u8, u8, u8)> = Vec::new();
        for _ in 0..8 {
            let mut got = sch.tick(3);
            assert!(
                !got.is_empty(),
                "tick should emit work while queue is non-empty"
            );
            for w in got.drain(..) {
                emitted.push((w.tile_x, w.tile_y, w.pass_idx));
            }
        }
        assert_eq!(
            emitted,
            vec![
                (0, 0, 0),
                (1, 0, 0),
                (0, 0, 1),
                (1, 0, 1),
                (0, 0, 2),
                (1, 0, 2),
                (0, 0, 3),
                (1, 0, 3),
            ]
        );
    }

    #[test]
    fn refinement_fraction_default_is_20_percent() {
        let sch = Scheduler::new(8, 8);
        assert!((sch.current_refinement_fraction() - 0.2).abs() < 1e-6);
    }

    #[test]
    fn refinement_fraction_halves_on_sustained_low_delivery() {
        // 200 distinct tiles, not 200 copies of the same tile-pass: under
        // supersede-on-collision (every enqueue path retires whatever
        // handle already lives in that tile-pass's slot), 200 enqueues of
        // the *same* tile-pass would leave only the last one live, the
        // queue would drain in a single tick, and the halving below would
        // never fire.
        let mut sch = Scheduler::new(64, 64);
        for i in 0..200u16 {
            sch.enqueue_refinement((i % 64) as u8, (i / 64) as u8, 0, vec![vec![i as u8]; 14]);
        }
        // tick(250) drains ~250 items per call → queue stays non-empty for 10+
        // ticks, so every round has emissions + no acks → rate=0 → halving fires
        // on the 10th low-delivery round.
        for _ in 0..10 {
            let _ = sch.tick(250);
        }
        assert!(
            (sch.current_refinement_fraction() - 0.1).abs() < 1e-6,
            "expected 0.1 after one halving; got {}",
            sch.current_refinement_fraction()
        );
    }

    #[test]
    fn empty_priority_queue_lets_refinement_use_full_budget() {
        let mut sch = Scheduler::new(8, 8);
        for i in 0..5 {
            sch.enqueue_refinement(i, 0, 0, vec![vec![0u8; 100]; 14]);
        }
        let emitted = sch.tick(1000);
        assert!(
            emitted.len() >= 10,
            "expected ≥10 refinement passes when priority empty; got {}",
            emitted.len()
        );
    }

    #[test]
    fn bump_generation_cancels_refinement_work() {
        let mut sch = Scheduler::new(8, 8);
        sch.enqueue_refinement(3, 4, 0, vec![vec![0u8; 50]; 14]);
        assert_eq!(sch.refinement_queue_len(), 14);
        let _new_gen = sch.bump_generation(3, 4);
        let superseded_count = sch
            .refinement_peek_for_test()
            .iter()
            .filter(|w| w.state == WorkState::Superseded)
            .count();
        assert_eq!(
            superseded_count, 14,
            "expected all 14 refinement passes for the tile to be Superseded after bump_generation"
        );
    }

    #[test]
    fn tile_fully_acked_returns_true_after_all_passes_acked() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(2, 3); // make gen 1 the live generation
        assert!(!s.tile_fully_acked(2, 3, 1, 0x3FFF));
        for pass in 0..13u8 {
            s.record_cdf53_ack(2, 3, 1, pass);
            assert!(
                !s.tile_fully_acked(2, 3, 1, 0x3FFF),
                "should not be fully_acked before all 14 acks"
            );
        }
        s.record_cdf53_ack(2, 3, 1, 13);
        assert!(s.tile_fully_acked(2, 3, 1, 0x3FFF));
    }

    #[test]
    fn tile_fully_acked_isolates_per_tile_and_gen() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(0, 0); // make gen 1 the live generation
        for pass in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, pass);
        }
        assert!(s.tile_fully_acked(0, 0, 1, 0x3FFF));
        assert!(!s.tile_fully_acked(1, 0, 1, 0x3FFF));
        assert!(!s.tile_fully_acked(0, 0, 2, 0x3FFF)); // different gen
    }

    #[test]
    fn bump_generation_drops_old_gen_ack_counter() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(0, 0); // make gen 1 the live generation
        for pass in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, pass);
        }
        assert!(s.tile_fully_acked(0, 0, 1, 0x3FFF));
        let _ = s.bump_generation(0, 0);
        assert!(
            !s.tile_fully_acked(0, 0, 1, 0x3FFF),
            "old gen counter should be dropped"
        );
        assert!(
            !s.tile_fully_acked(0, 0, 2, 0x3FFF),
            "new gen has no acks yet"
        );
    }

    #[test]
    fn bump_generation_only_clears_target_tile() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(0, 0); // make gen 1 the live generation for both tiles
        s.bump_generation(1, 1);
        for pass in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, pass);
            s.record_cdf53_ack(1, 1, 1, pass);
        }
        assert!(s.tile_fully_acked(0, 0, 1, 0x3FFF));
        assert!(s.tile_fully_acked(1, 1, 1, 0x3FFF));

        // Bump only (0, 0). Tile (1, 1)'s counter must survive.
        let _ = s.bump_generation(0, 0);
        assert!(!s.tile_fully_acked(0, 0, 1, 0x3FFF), "target tile cleared");
        assert!(
            s.tile_fully_acked(1, 1, 1, 0x3FFF),
            "non-target tile preserved"
        );
    }

    #[test]
    fn record_cdf53_ack_increments_per_tile_gen_counter() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(2, 3); // make gen 1 the live generation
        assert!(!s.tile_fully_acked(2, 3, 1, 0x3FFF));
        for p in 0..14u8 {
            s.record_cdf53_ack(2, 3, 1, p);
        }
        assert!(s.tile_fully_acked(2, 3, 1, 0x3FFF));
    }

    #[test]
    fn record_cdf53_ack_isolates_per_tile_and_gen() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(0, 0); // make gen 1 the live generation
        for p in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, p);
        }
        assert!(s.tile_fully_acked(0, 0, 1, 0x3FFF));
        assert!(!s.tile_fully_acked(1, 0, 1, 0x3FFF), "different tile");
        assert!(!s.tile_fully_acked(0, 0, 2, 0x3FFF), "different gen");
    }

    #[test]
    fn drain_refinement_skips_superseded_after_bump() {
        // Regression: drain_refinement_pass_major used to lack the
        // Superseded/Acked retain that drain_priority_queue has, so plain
        // bump_generation (which marks Superseded without retain) would let
        // stale entries re-emit on the next tick with old gen — corrupting
        // the client integrator. This locks the retain at the top of
        // drain_refinement_pass_major.
        let mut s = Scheduler::new(4, 4);

        // Bump once so generations[(0,0)] = 1 (matching what io_bridge's
        // encode step does before enqueue_refinement). Then enqueue gen=1.
        let gen1 = s.bump_generation(0, 0);
        assert_eq!(gen1, 1);
        let passes: Vec<Vec<u8>> = (0..14).map(|i| vec![i as u8]).collect();
        s.enqueue_refinement(0, 0, gen1, passes.clone());

        // Plain bump_generation again — marks all gen=1 Pending entries as
        // Superseded but does NOT retain them out of the queue.
        let gen2 = s.bump_generation(0, 0);
        assert_eq!(gen2, 2);

        // Enqueue gen=2 passes for the same tile.
        s.enqueue_refinement(0, 0, gen2, passes);

        // Tick: should ONLY emit gen=2 entries, not the Superseded gen=1.
        let resolved = s.tick(usize::MAX);
        let emitted_old_gen: Vec<_> = resolved
            .iter()
            .filter(|w| w.tile_x == 0 && w.tile_y == 0 && w.generation == gen1)
            .collect();
        assert!(
            emitted_old_gen.is_empty(),
            "Superseded gen=1 entries must not re-emit; got {} stale emissions",
            emitted_old_gen.len(),
        );
        let emitted_new_gen: Vec<_> = resolved
            .iter()
            .filter(|w| w.tile_x == 0 && w.tile_y == 0 && w.generation == gen2)
            .collect();
        assert_eq!(emitted_new_gen.len(), 14, "all 14 new-gen passes emit");
    }

    #[test]
    fn record_cdf53_ack_increments_delivery_window_counter() {
        let mut s = Scheduler::new(4, 4);
        for p in 0..5u8 {
            s.record_cdf53_ack(2, 3, 1, p);
        }
        assert_eq!(s.delivery_window_acked_for_test(), 5);
    }

    #[test]
    fn refinement_fraction_restores_on_recovery() {
        let mut sch = Scheduler::new(8, 8);
        sch.refinement_bandwidth_fraction = 0.05;
        // 11 rounds: round 0 sees rate=0 (acks arrive after tick, credited to
        // next round). Rounds 1..=10 each see rate=1.0; after 10 consecutive
        // high-delivery rounds the fraction doubles from 0.05 to 0.1, which
        // is > 0.05.
        //
        // Each round bumps generation for all 5 tiles so that duplicate-pass
        // bitmaps reset and every round's ACKs are counted as new delivery
        // events by the AIMD heuristic (matching the production pattern where
        // refinement restarts after every frame-content change).
        for round in 0..11u8 {
            for i in 0..5u8 {
                let r#gen = sch.bump_generation(i, 0);
                sch.enqueue_refinement(i, 0, r#gen, vec![vec![round, i]; 14]);
            }
            let emitted = sch.tick(100_000);
            for w in &emitted {
                sch.record_cdf53_ack(w.tile_x, w.tile_y, w.generation, w.pass_idx);
            }
        }
        assert!(
            sch.current_refinement_fraction() > 0.05,
            "expected fraction to recover above 0.05 after 11 healthy rounds; got {}",
            sch.current_refinement_fraction()
        );
    }

    #[test]
    fn refinement_deficit_tiles_counts_unique_pending_tiles() {
        let mut s = Scheduler::new(4, 4);
        // Empty refinement queue ⇒ zero deficit.
        assert_eq!(s.refinement_deficit_tiles(), 0);

        // Inject two refinement passes for tile (0,0) and one for (1,2).
        // Both tiles count once each → deficit = 2.
        let now = Instant::now();
        s.enqueue_refinement_at(0, 0, 0, vec![Vec::new(), Vec::new()], now);
        s.enqueue_refinement_at(1, 2, 0, vec![Vec::new()], now);
        assert_eq!(s.refinement_deficit_tiles(), 2);

        // Draining sends (0,0)'s passes and (1,2)'s pass and empties the queue.
        let _ = s.tick_at(usize::MAX, now);
        assert_eq!(s.refinement_deficit_tiles(), 0);
        assert_eq!(s.refinement_deficit_tiles_recomputed(), 0);

        // A superseded pass still counts until the next tick drops it.
        s.enqueue_refinement_at(0, 0, 0, vec![vec![1]], now);
        s.enqueue_refinement_at(1, 2, 0, vec![vec![1]], now);
        let _ = s.bump_generation(0, 0);
        assert_eq!(s.refinement_deficit_tiles(), 2);
        assert_eq!(s.refinement_deficit_tiles_recomputed(), 2);
        // A zero budget still drops terminal entries but sends nothing.
        let _ = s.tick_at(0, now);
        assert_eq!(s.refinement_deficit_tiles(), 1, "only (1,2) is outstanding");
    }

    #[derive(Debug, Clone)]
    enum DeficitOp {
        Refinement { x: u8, y: u8, passes: u8 },
        Subset { x: u8, y: u8, mask: u16 },
        InjectedWork { x: u8, y: u8, pass: u8 },
        Priority { x: u8, y: u8 },
        Bump { x: u8, y: u8 },
        BumpCollecting { x: u8, y: u8 },
        Supersede { x: u8, y: u8 },
        Tick { budget: u16 },
        MarkAcked { x: u8, y: u8, r#gen: u16, pass: u8 },
        Clear,
        Resize { cols: u8, rows: u8 },
    }

    fn deficit_op() -> impl proptest::strategy::Strategy<Value = DeficitOp> {
        use proptest::prelude::*;
        prop_oneof![
            4 => (any::<u8>(), any::<u8>(), 1u8..15).prop_map(|(x, y, passes)| DeficitOp::Refinement { x, y, passes }),
            3 => (any::<u8>(), any::<u8>(), any::<u16>()).prop_map(|(x, y, mask)| DeficitOp::Subset { x, y, mask: mask & 0x3fff }),
            2 => (any::<u8>(), any::<u8>(), 0u8..14).prop_map(|(x, y, pass)| DeficitOp::InjectedWork { x, y, pass }),
            2 => (any::<u8>(), any::<u8>()).prop_map(|(x, y)| DeficitOp::Priority { x, y }),
            3 => (any::<u8>(), any::<u8>()).prop_map(|(x, y)| DeficitOp::Bump { x, y }),
            2 => (any::<u8>(), any::<u8>()).prop_map(|(x, y)| DeficitOp::BumpCollecting { x, y }),
            2 => (any::<u8>(), any::<u8>()).prop_map(|(x, y)| DeficitOp::Supersede { x, y }),
            4 => any::<u16>().prop_map(|budget| DeficitOp::Tick { budget }),
            3 => (any::<u8>(), any::<u8>(), 0u16..16, 0u8..14).prop_map(|(x, y, r#gen, pass)| DeficitOp::MarkAcked { x, y, r#gen, pass }),
            1 => Just(DeficitOp::Clear),
            1 => (1u8..6, 1u8..6).prop_map(|(cols, rows)| DeficitOp::Resize { cols, rows }),
        ]
    }

    proptest::proptest! {
        /// The incremental deficit equals the full recomputation it replaced
        /// after every operation, across every path that adds, drains,
        /// supersedes, acks or clears queued work.
        #[test]
        fn incremental_refinement_deficit_equals_full_recomputation(
            ops in proptest::collection::vec(deficit_op(), 1..80)
        ) {
            let mut s = Scheduler::new(4, 4);
            let now = Instant::now();
            for op in ops {
                let (cols, rows) = (s.cols() as u8, s.rows() as u8);
                match op {
                    DeficitOp::Refinement { x, y, passes } => {
                        let p: Vec<Vec<u8>> = (0..passes).map(|i| vec![i; 4]).collect();
                        s.enqueue_refinement_at(x % cols, y % rows, 0, p, now);
                    }
                    DeficitOp::Subset { x, y, mask } => {
                        let n = mask.count_ones() as usize;
                        s.enqueue_refinement_subset_at(x % cols, y % rows, 0, mask, vec![vec![1u8; 4]; n], now);
                    }
                    DeficitOp::InjectedWork { x, y, pass } => {
                        let mut w = TileWork::raw_for_test(x % cols, y % rows, 0, vec![1u8; 4]);
                        w.pass_idx = pass;
                        s.enqueue_refinement_work_at(w, now);
                    }
                    DeficitOp::Priority { x, y } => {
                        s.enqueue_at(TileWork::raw_for_test(x % cols, y % rows, 0, vec![1u8; 4]), now);
                    }
                    DeficitOp::Bump { x, y } => { let _ = s.bump_generation(x % cols, y % rows); }
                    DeficitOp::BumpCollecting { x, y } => { let _ = s.bump_generation_collecting(x % cols, y % rows); }
                    DeficitOp::Supersede { x, y } => s.supersede_pending_for_tile(x % cols, y % rows),
                    DeficitOp::Tick { budget } => { let _ = s.tick_at(budget as usize, now); }
                    DeficitOp::MarkAcked { x, y, r#gen, pass } => s.mark_acked(x % cols, y % rows, r#gen, pass),
                    DeficitOp::Clear => s.clear(),
                    DeficitOp::Resize { cols, rows } => s.resize(cols as u32, rows as u32),
                }
                proptest::prop_assert_eq!(
                    s.refinement_deficit_tiles(),
                    s.refinement_deficit_tiles_recomputed()
                );
            }
        }
    }

    #[cfg(feature = "cdf53-diag")]
    #[test]
    fn pending_refinement_snapshot_reads_from_queue_and_coverage() {
        let mut s = Scheduler::new(4, 4);
        let passes: Vec<Vec<u8>> = (0..14).map(|i| vec![i as u8]).collect();
        s.enqueue_refinement(2, 3, 1, passes);

        // BEFORE any tick: all 14 are Pending in the refinement queue.
        let snap = s.pending_refinement_snapshot(&[]);
        let our: Vec<_> = snap.iter().filter(|e| e.0 == 2 && e.1 == 3).collect();
        assert_eq!(our.len(), 1);
        assert_eq!(our[0].2, 1);
        assert_eq!(our[0].3, 14, "all 14 still pending in queue");

        // After tick(): drain_refinement removes them from the queue. Without
        // a coverage source, the snapshot is empty.
        let _ = s.tick(usize::MAX);
        let snap = s.pending_refinement_snapshot(&[]);
        let our: Vec<_> = snap.iter().filter(|e| e.0 == 2 && e.1 == 3).collect();
        assert!(our.is_empty(), "queue drained, no coverage source");

        // With a coverage source (simulating 5 outstanding Cdf53 entries for
        // tile (2,3) gen 1, passes 0..5), the snapshot picks them up.
        let coverage: Vec<crate::transport::fragment_coverage::FragmentCoverage> = (0..5)
            .map(
                |pass_idx| crate::transport::fragment_coverage::FragmentCoverage {
                    tile_x: 2,
                    tile_y: 3,
                    generation: 1,
                    pass_idx,
                    codec: Codec::Cdf53,
                    palette_id: None,
                    palette_bundled: false,
                    palette_held: false,
                },
            )
            .collect();
        let snap = s.pending_refinement_snapshot(&coverage);
        let our: Vec<_> = snap.iter().filter(|e| e.0 == 2 && e.1 == 3).collect();
        assert_eq!(our.len(), 1);
        assert_eq!(our[0].3, 5, "5 outstanding coverage entries");
    }

    #[test]
    fn cdf53_unacked_tiles_for_gen_lists_under_target() {
        let mut s = Scheduler::new(4, 4);
        // Make gen 1 the live generation for all three tiles under test.
        s.bump_generation(0, 0);
        s.bump_generation(1, 0);
        s.bump_generation(2, 0);
        // (0,0, gen=1): 3 of 14 acked → unacked.
        for p in 0..3u8 {
            s.record_cdf53_ack(0, 0, 1, p);
        }
        // (1,0, gen=1): all 14 acked → not in result.
        for p in 0..14u8 {
            s.record_cdf53_ack(1, 0, 1, p);
        }
        // (2,0, gen=1): no acks → unacked.
        let _ = s.cdf53_passes_acked_count(2, 0, 1);
        let mut out = s.cdf53_unacked_tiles_for_gen(&[
            ((0u8, 0u8), 1u16, 0x3FFFu16),
            ((1u8, 0u8), 1u16, 0x3FFFu16),
            ((2u8, 0u8), 1u16, 0x3FFFu16),
        ]);
        out.sort();
        assert_eq!(out, vec![(0u8, 0u8), (2u8, 0u8)]);
    }

    #[test]
    fn record_cdf53_ack_is_idempotent_per_pass_idx() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(2, 3); // make gen 1 the live generation
        // ACK pass 3 of (2,3, gen=1) eleven times — should not satisfy
        // tile_fully_acked(.., max_passes=14). Pre-fix this would have
        // counted 11 and remained under threshold, but a 4×PASS dupe
        // (4*4=16) would falsely pass; with the bitmap, no number of
        // dupes of a single pass_idx can fool it.
        for _ in 0..11 {
            s.record_cdf53_ack(2, 3, 1, 3);
        }
        assert!(
            !s.tile_fully_acked(2, 3, 1, 0x3FFF),
            "duplicate ACKs of the same pass_idx must not satisfy tile_fully_acked"
        );
        // Now ACK every distinct pass_idx 0..14 exactly once.
        for p in 0..14u8 {
            s.record_cdf53_ack(2, 3, 1, p);
        }
        assert!(
            s.tile_fully_acked(2, 3, 1, 0x3FFF),
            "all 14 distinct pass_idxs ACKed → tile_fully_acked"
        );
        // Different gen: same tile, no ACKs yet.
        assert!(!s.tile_fully_acked(2, 3, 2, 0x3FFF));
    }

    #[test]
    fn cdf53_passes_acked_count_returns_popcount() {
        let mut s = Scheduler::new(4, 4);
        s.record_cdf53_ack(1, 1, 0, 0);
        s.record_cdf53_ack(1, 1, 0, 5);
        s.record_cdf53_ack(1, 1, 0, 13);
        // Dupes of an already-set bit don't increment.
        s.record_cdf53_ack(1, 1, 0, 0);
        s.record_cdf53_ack(1, 1, 0, 5);
        assert_eq!(s.cdf53_passes_acked_count(1, 1, 0), 3);
    }

    #[test]
    fn cdf53_unacked_pass_mask_with_no_entry_is_all_unacked() {
        let s = Scheduler::new(4, 4);
        // No record_cdf53_ack call → every pass is unacked. For
        // max_passes=14 the mask is 0x3FFF (bits 0..13 set).
        assert_eq!(s.cdf53_unacked_pass_mask(0, 0, 1, 0x3FFF), 0x3FFF);
    }

    #[test]
    fn cdf53_unacked_pass_mask_with_full_acks_returns_zero() {
        let mut s = Scheduler::new(4, 4);
        s.bump_generation(0, 0); // make gen 1 the live generation
        for p in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, p);
        }
        assert_eq!(s.cdf53_unacked_pass_mask(0, 0, 1, 0x3FFF), 0);
    }

    #[test]
    fn cdf53_unacked_pass_mask_partial_acks_returns_complement() {
        let mut s = Scheduler::new(4, 4);
        // ACK passes 0, 4, 7 → unacked = {1,2,3,5,6,8,9,10,11,12,13}.
        s.record_cdf53_ack(2, 3, 0, 0);
        s.record_cdf53_ack(2, 3, 0, 4);
        s.record_cdf53_ack(2, 3, 0, 7);
        let acked_bits = (1u16 << 0) | (1u16 << 4) | (1u16 << 7);
        let full = (1u16 << 14) - 1;
        let expected = full & !acked_bits;
        assert_eq!(s.cdf53_unacked_pass_mask(2, 3, 0, 0x3FFF), expected);
    }

    #[test]
    fn cdf53_unacked_pass_mask_other_gens_dont_leak() {
        let mut s = Scheduler::new(4, 4);
        // ACK every pass for gen=1, query gen=2 — should be all unacked.
        for p in 0..14u8 {
            s.record_cdf53_ack(0, 0, 1, p);
        }
        assert_eq!(s.cdf53_unacked_pass_mask(0, 0, 2, 0x3FFF), 0x3FFF);
    }

    /// Enqueue pass 0 of every tile of a `cols x rows` screen at `gen`, in
    /// row-major order: what a full-screen change hands the scheduler.
    fn enqueue_whole_screen(s: &mut Scheduler, cols: u8, rows: u8, r#gen: u16) {
        for y in 0..rows {
            for x in 0..cols {
                s.enqueue_refinement(x, y, r#gen, vec![vec![0u8; 100]]);
            }
        }
    }

    /// The same screen walked column by column, as the browserless harness
    /// does: the rotation must not depend on the walk being row-major.
    fn enqueue_whole_screen_by_column(s: &mut Scheduler, cols: u8, rows: u8, r#gen: u16) {
        for x in 0..cols {
            for y in 0..rows {
                s.enqueue_refinement(x, y, r#gen, vec![vec![0u8; 100]]);
            }
        }
    }

    /// A screen that changes faster than the link carries it supersedes every
    /// queued pass and enqueues the lot again. Each tick affords ten tiles of
    /// 64: if the drain restarts at the front every time, tiles 10..63 never
    /// receive a pass. The property is reach, not order: every tile gets one.
    #[test]
    fn sustained_supersede_still_reaches_every_tile() {
        for by_column in [false, true] {
            let mut s = Scheduler::new(8, 8);
            let mut reached = std::collections::HashSet::new();
            for round in 0..16u16 {
                if by_column {
                    enqueue_whole_screen_by_column(&mut s, 8, 8, round);
                } else {
                    enqueue_whole_screen(&mut s, 8, 8, round);
                }
                for w in s.tick(10 * 100) {
                    reached.insert((w.tile_x, w.tile_y));
                }
            }
            assert_eq!(
                reached.len(),
                64,
                "by_column={by_column}: only {} of 64 tiles ever received a pass \
                 under sustained supersede",
                reached.len()
            );
        }
    }

    /// The rotation must not disturb a drain that is simply working through
    /// a queue: with no supersede, every tile is sent exactly once, in order.
    #[test]
    fn a_partly_drained_bucket_is_not_rotated() {
        let mut s = Scheduler::new(8, 8);
        enqueue_whole_screen(&mut s, 8, 8, 0);
        let mut order = Vec::new();
        for _ in 0..10 {
            for w in s.tick(10 * 100) {
                order.push((w.tile_y, w.tile_x));
            }
        }
        let mut sorted = order.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(order.len(), 64, "each tile exactly once");
        assert_eq!(order, sorted, "in the order they were queued");
    }

    /// Cursor past the last tile: the sweep wraps and the next one starts at
    /// the top, not nowhere.
    /// A region that is re-enqueued every frame must not push older pending
    /// work behind itself. Row 0 is the region; row 5 is a backlog queued
    /// before the region's latest refill, as a window move leaves. The drain
    /// serves the backlog first, as it did before rotation existed.
    #[test]
    fn rotation_leaves_older_pending_work_ahead_of_the_refilled_run() {
        let mut s = Scheduler::new(8, 8);
        let row = |s: &mut Scheduler, y: u8, r#gen: u16| {
            for x in 0..8u8 {
                s.enqueue_refinement(x, y, r#gen, vec![vec![0u8; 100]]);
            }
        };
        row(&mut s, 0, 0);
        assert_eq!(s.tick(3 * 100).len(), 3, "premise: the cursor is set");
        row(&mut s, 5, 0);
        // A drain that affords nothing: the backlog is now older than the
        // refill that follows.
        assert!(s.tick(0).is_empty());
        row(&mut s, 0, 1);
        let out = s.tick(3 * 100);
        assert_eq!(out.len(), 3, "premise: the budget affords three tiles");
        assert!(
            out.iter().all(|w| w.tile_y == 5),
            "the older backlog must drain before the refilled region: {:?}",
            out.iter().map(|w| (w.tile_x, w.tile_y)).collect::<Vec<_>>()
        );
    }

    /// An off-by-one guard on the wrap, not a test of the fix: a drain that
    /// ignored the cursor passes it too.
    #[test]
    fn the_sweep_wraps_after_the_last_tile() {
        let mut s = Scheduler::new(4, 4);
        enqueue_whole_screen(&mut s, 4, 4, 0);
        assert_eq!(s.tick(usize::MAX).len(), 16);
        enqueue_whole_screen(&mut s, 4, 4, 1);
        let first = s.tick(100);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].tile_y, first[0].tile_x), (0, 0));
    }

    #[test]
    fn enqueue_refinement_subset_assigns_correct_pass_idxs() {
        let mut s = Scheduler::new(4, 4);
        // Subset: passes 2, 5, 9 (3 entries in mask). Caller passes
        // 3 payloads in ascending bit-position order.
        let mask = (1u16 << 2) | (1u16 << 5) | (1u16 << 9);
        s.enqueue_refinement_subset(
            /*tx*/ 3,
            /*ty*/ 1,
            /*gen*/ 4,
            mask,
            vec![vec![0xAA], vec![0xBB], vec![0xCC]],
        );
        // Walk refinement_order (bucketed by pass_idx, so already in
        // ascending pass_idx order) and verify the pass_idx mapping.
        let entries: Vec<_> = s
            .refinement_peek_for_test()
            .iter()
            .map(|w| (w.pass_idx, w.payload.clone(), w.generation, w.total_passes))
            .collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], (2u8, vec![0xAAu8], 4u16, 14u8));
        assert_eq!(entries[1], (5u8, vec![0xBBu8], 4u16, 14u8));
        assert_eq!(entries[2], (9u8, vec![0xCCu8], 4u16, 14u8));
    }

    #[test]
    fn enqueue_refinement_subset_empty_mask_is_noop() {
        let mut s = Scheduler::new(2, 2);
        s.enqueue_refinement_subset(0, 0, 1, 0, vec![]);
        assert_eq!(s.refinement_queue_len(), 0);
    }

    #[test]
    fn enqueue_refinement_subset_single_pass() {
        let mut s = Scheduler::new(2, 2);
        s.enqueue_refinement_subset(1, 1, 2, 1u16 << 7, vec![vec![0xDE, 0xAD]]);
        assert_eq!(s.refinement_queue_len(), 1);
        let entries = s.refinement_peek_for_test();
        let w = &entries[0];
        assert_eq!(w.pass_idx, 7);
        assert_eq!(w.payload, vec![0xDE, 0xAD]);
        assert_eq!(w.total_passes, 14);
    }
}
