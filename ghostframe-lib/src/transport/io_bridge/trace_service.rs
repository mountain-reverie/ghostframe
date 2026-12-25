// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server-side diagnostics trace service (T3/T4): a bounded ring of
//! echo records, owner-only per-session subscriptions and the append-only
//! return-stream write path.
//!
//! Off is the default and costs one atomic load on the per-frame path (no
//! clock reads, no allocations). While the runtime gate is capturing, one
//! record per echoed frame is kept in a bounded ring and sent to a subscribed
//! connection whose admission decision was `AllowReason::Owner`. The ring is
//! cleared on disable/clear/TTL expiry and on a new capture generation.

use super::*;

use crate::transport::fec_tx::packer::SealedBundle;
use crate::transport::reliable_emitter::Content;
use ghostframe_diagnostics::trace::{
    SERVER_TRACE_RING_CAPACITY, ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceRing,
};
use ghostframe_protocol::trace::{TRACE_EVENT_MAX_PER_FRAME, TraceEventWire, TraceRecordWire};
use std::collections::{HashSet, VecDeque};

/// Bound on the per-frame FEC block map kept alongside pending/active traces.
const TRACE_BLOCK_MAP_CAPACITY: usize = SERVER_TRACE_RING_CAPACITY * 2;

/// Snapshot of the server trace ring published to `GhostframeServer`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TraceSnapshot {
    /// Capture generation the entries belong to (`None` when off/expired).
    pub generation: Option<u64>,
    /// Newest bounded entries, oldest first.
    pub recent_traces: Vec<ServerTraceEntry>,
    /// Event drops past the per-frame cap in the current capture generation.
    pub recent_trace_events_dropped: u64,
}

/// Trace service counters (cumulative for this bridge).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct TraceCounters {
    pub(super) records_recorded: u64,
    pub(super) records_sent: u64,
    pub(super) records_dropped_blocked: u64,
    pub(super) records_dropped_no_stream: u64,
    pub(super) encode_failures: u64,
    pub(super) subscribes_refused: u64,
    /// Pending traces dropped before finalization (demotion, forget, capture
    /// generation change, bundle drop, pending-table bound).
    pub(super) pending_aborted: u64,
}

/// Which fine record stage a stage mark populates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TraceStageField {
    Analyze,
    Encode,
}

/// A traced frame whose `TRACE_RECORD` is still pending its first bundle offer.
#[derive(Debug, Clone)]
pub(super) struct PendingTrace {
    pub(super) record: ServerTraceRecord,
    pub(super) owner: ConnectionHandle,
    pub(super) generation: u64,
    pub(super) trace_started_us: u32,
    pub(super) encode_done_us: Option<u32>,
    pub(super) sealed_at_us: Option<u32>,
    pub(super) first_bundle_seq: Option<u32>,
    /// Events observed while the record is pending; flushed in order right
    /// after the record when it is finalized.
    pub(super) events: Vec<ServerTraceEvent>,
    /// Unique frame content identifiers still outstanding.
    pub(super) content: HashSet<Content>,
    /// Every identifier ever submitted for this frame (a retransmission of
    /// the same content is not a new identifier).
    pub(super) seen_content: HashSet<Content>,
    pub(super) ack_first_emitted: bool,
    pub(super) ack_complete_emitted: bool,
}

/// Metadata retained for a finalized frame so late events can attach.
#[derive(Debug, Clone)]
pub(super) struct ActiveTrace {
    pub(super) owner: ConnectionHandle,
    pub(super) generation: u64,
    pub(super) trace_started_us: u32,
    pub(super) content: HashSet<Content>,
    pub(super) seen_content: HashSet<Content>,
    pub(super) ack_first_emitted: bool,
    pub(super) ack_complete_emitted: bool,
    /// Whether the frame's `TRACE_RECORD` reached the wire; events must not
    /// precede it, so an unsent record suppresses wire events too.
    pub(super) wire_record: bool,
}

/// Per-bridge trace state: the bounded echo ring, the capture generation it
/// belongs to, the subscribed handles and the cumulative counters.
#[derive(Debug)]
pub(super) struct TraceService {
    /// Bounded ring of trace entries while capturing. Empty and unallocated
    /// until capture is first enabled.
    pub(super) ring: TraceRing<ServerTraceEntry>,
    /// Generation the ring was last synchronized with.
    pub(super) generation: Option<u64>,
    /// Whether the published snapshot is stale.
    pub(super) dirty: bool,
    /// Connections whose live owner asked for trace records.
    pub(super) subscriptions: HashSet<ConnectionHandle>,
    /// Traced frames awaiting their first frame-bundle offer, bounded by
    /// `SERVER_TRACE_RING_CAPACITY`; oldest insertion order in `pending_order`.
    pub(super) pending: HashMap<u32, PendingTrace>,
    pub(super) pending_order: VecDeque<u32>,
    /// Finalized frames kept for late events, bounded alongside the ring;
    /// oldest insertion order in `active_order`.
    pub(super) active: HashMap<u32, ActiveTrace>,
    pub(super) active_order: VecDeque<u32>,
    /// FEC block id to the traced frames its sealed sources carry.
    pub(super) block_frames: HashMap<u16, Vec<u32>>,
    pub(super) block_order: VecDeque<u16>,
    /// Events dropped past the per-frame cap in the current capture generation.
    pub(super) events_dropped: u64,
    pub(super) counters: TraceCounters,
    /// Test-only count of trace-clock reads, so an off-path test can prove
    /// capture-off hooks never call `trace_now_us`/`now_std`.
    #[cfg(test)]
    pub(super) trace_clock_reads: u64,
}

impl TraceService {
    pub(super) fn new() -> Self {
        Self {
            ring: TraceRing::new(SERVER_TRACE_RING_CAPACITY),
            generation: None,
            dirty: false,
            subscriptions: HashSet::new(),
            pending: HashMap::new(),
            pending_order: VecDeque::new(),
            active: HashMap::new(),
            active_order: VecDeque::new(),
            block_frames: HashMap::new(),
            block_order: VecDeque::new(),
            events_dropped: 0,
            counters: TraceCounters::default(),
            #[cfg(test)]
            trace_clock_reads: 0,
        }
    }

    /// Drop everything owned by `handle` and forget its subscription.
    pub(super) fn forget_session(&mut self, handle: ConnectionHandle) {
        self.subscriptions.remove(&handle);
        self.drop_handle(handle);
    }

    /// Drop pending/active trace state owned by `handle`, counting pending
    /// frames abandoned before their record was finalized.
    pub(super) fn drop_handle(&mut self, handle: ConnectionHandle) {
        let dropped: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, p)| p.owner == handle)
            .map(|(&seq, _)| seq)
            .chain(
                self.active
                    .iter()
                    .filter(|(_, a)| a.owner == handle)
                    .map(|(&seq, _)| seq),
            )
            .collect();
        if !dropped.is_empty() {
            let before = self.pending.len();
            self.pending.retain(|_, p| p.owner != handle);
            let removed = (before - self.pending.len()) as u64;
            if removed > 0 {
                self.counters.pending_aborted =
                    self.counters.pending_aborted.saturating_add(removed);
            }
            if !self.pending_order.is_empty() {
                let pending = &self.pending;
                self.pending_order.retain(|seq| pending.contains_key(seq));
            }
            self.active.retain(|_, a| a.owner != handle);
            if !self.active_order.is_empty() {
                let active = &self.active;
                self.active_order.retain(|seq| active.contains_key(seq));
            }
            for seq in dropped {
                self.remove_frame_from_blocks(seq);
            }
        }
    }

    /// Insert a pending trace, keeping the table bounded. Replacing an
    /// existing frame_seq does not consume another slot.
    pub(super) fn insert_pending(&mut self, frame_seq: u32, pending: PendingTrace) {
        if !self.pending.contains_key(&frame_seq) {
            while self.pending.len() >= SERVER_TRACE_RING_CAPACITY {
                let Some(old) = self.pending_order.pop_front() else {
                    break;
                };
                if self.pending.remove(&old).is_some() {
                    self.counters.pending_aborted = self.counters.pending_aborted.saturating_add(1);
                    self.remove_frame_from_blocks(old);
                }
            }
        }
        if self.pending.insert(frame_seq, pending).is_none() {
            self.pending_order.push_back(frame_seq);
        }
    }

    pub(super) fn remove_pending(&mut self, frame_seq: u32) -> Option<PendingTrace> {
        let pending = self.pending.remove(&frame_seq)?;
        self.pending_order.retain(|seq| *seq != frame_seq);
        Some(pending)
    }

    /// Drop all pending traces whose first bundle is `bundle_seq`. Allocation
    /// free so a stale call cannot allocate on the off path.
    pub(super) fn drop_pending_for_bundle(&mut self, bundle_seq: u32) {
        if self.pending.is_empty() {
            return;
        }
        let dropped: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, p)| p.first_bundle_seq == Some(bundle_seq))
            .map(|(&seq, _)| seq)
            .collect();
        let before = self.pending.len();
        self.pending
            .retain(|_, p| p.first_bundle_seq != Some(bundle_seq));
        let removed = before - self.pending.len();
        if removed == 0 {
            return;
        }
        self.counters.pending_aborted =
            self.counters.pending_aborted.saturating_add(removed as u64);
        let pending = &self.pending;
        self.pending_order.retain(|seq| pending.contains_key(seq));
        for seq in dropped {
            self.remove_frame_from_blocks(seq);
        }
    }

    /// Push a finalized record into the bounded ring, dropping any active
    /// metadata for the entry the bounded ring evicts.
    pub(super) fn push_entry(&mut self, entry: ServerTraceEntry) {
        if self.ring.len() == self.ring.capacity()
            && let Some(old) = self.ring.as_slice().first()
        {
            let old_seq = old.record.frame_seq;
            if self.active.remove(&old_seq).is_some() {
                self.active_order.retain(|seq| *seq != old_seq);
            }
            self.remove_frame_from_blocks(old_seq);
        }
        self.ring.push(entry);
        self.dirty = true;
    }

    pub(super) fn activate(&mut self, frame_seq: u32, active: ActiveTrace) {
        if !self.active.contains_key(&frame_seq) {
            while self.active.len() >= SERVER_TRACE_RING_CAPACITY {
                let Some(old) = self.active_order.pop_front() else {
                    break;
                };
                if self.active.remove(&old).is_some() {
                    self.remove_frame_from_blocks(old);
                }
            }
        }
        if self.active.insert(frame_seq, active).is_none() {
            self.active_order.push_back(frame_seq);
        }
    }

    /// Whether `frame_seq` has either a pending or an active trace entry.
    pub(super) fn tracks_frame(&self, frame_seq: u32) -> bool {
        self.pending.contains_key(&frame_seq) || self.active.contains_key(&frame_seq)
    }

    /// Record a unique frame content identifier against the frame's pending
    /// or active entry. Retransmissions of the same content are deduplicated.
    ///
    /// New content submitted after a completion ACK reopens completion: the
    /// completing ACK flag is re-armed so the final acknowledgement of the
    /// updated set emits another `complete` ACK rather than being suppressed
    /// by the earlier, now stale, completion. In the ordinary case (content
    /// all submitted before any acknowledgement) a frame still emits at most
    /// two ACK events: the first acknowledgement and the completion.
    pub(super) fn note_content_submitted(&mut self, frame_seq: u32, content: Content) {
        if matches!(content, Content::Pad(_)) {
            return;
        }
        if let Some(p) = self.pending.get_mut(&frame_seq) {
            if p.seen_content.insert(content) {
                p.content.insert(content);
                p.ack_complete_emitted = false;
            }
        } else if let Some(a) = self.active.get_mut(&frame_seq)
            && a.seen_content.insert(content)
        {
            a.content.insert(content);
            a.ack_complete_emitted = false;
        }
    }

    /// Remove a content identifier that was recovered/rejected/retired without
    /// being acknowledged.
    pub(super) fn release_content(&mut self, frame_seq: u32, content: Content) {
        if matches!(content, Content::Pad(_)) {
            return;
        }
        if let Some(p) = self.pending.get_mut(&frame_seq) {
            p.content.remove(&content);
        } else if let Some(a) = self.active.get_mut(&frame_seq) {
            a.content.remove(&content);
        }
    }

    /// Remove one acknowledged content key and say whether an ACK event is due
    /// and whether it completes the frame `(emit, complete)`.
    ///
    /// A frame normally emits at most two ACK events: the first acknowledgement
    /// (may carry `complete` when the set is already empty) and the completion
    /// when the set empties. If `note_content_submitted` adds new content after
    /// a completion, `ack_complete_emitted` is re-armed and the acknowledged
    /// update emits one more completing ACK; this still counts against the
    /// per-frame [`TRACE_EVENT_MAX_PER_FRAME`] cap like every other event.
    pub(super) fn note_content_acked(
        &mut self,
        frame_seq: u32,
        content: Content,
    ) -> Option<(bool, bool)> {
        if matches!(content, Content::Pad(_)) {
            return None;
        }
        let (content_set, first, complete) = if let Some(p) = self.pending.get_mut(&frame_seq) {
            (
                &mut p.content,
                &mut p.ack_first_emitted,
                &mut p.ack_complete_emitted,
            )
        } else if let Some(a) = self.active.get_mut(&frame_seq) {
            (
                &mut a.content,
                &mut a.ack_first_emitted,
                &mut a.ack_complete_emitted,
            )
        } else {
            return None;
        };
        content_set.remove(&content);
        if !*first {
            *first = true;
            let is_complete = content_set.is_empty();
            if is_complete {
                *complete = true;
            }
            Some((true, is_complete))
        } else if !*complete && content_set.is_empty() {
            *complete = true;
            Some((false, true))
        } else {
            None
        }
    }

    /// Forget a FEC block's frame association when a new block reuses its id.
    pub(super) fn reset_block_frames(&mut self, block_id: u16) {
        if self.block_frames.remove(&block_id).is_some() {
            self.block_order.retain(|id| *id != block_id);
        }
    }

    /// Remember the traced frames carried by a sealed SOURCE bundle's FEC
    /// block, bounded oldest-evicted like the trace ring.
    pub(super) fn register_block_frames(&mut self, block_id: u16, frames: &[u32]) {
        if frames.is_empty() {
            return;
        }
        if !self.block_frames.contains_key(&block_id) {
            while self.block_frames.len() >= TRACE_BLOCK_MAP_CAPACITY {
                let Some(old) = self.block_order.pop_front() else {
                    break;
                };
                self.block_frames.remove(&old);
            }
            self.block_order.push_back(block_id);
        }
        let entry = self.block_frames.entry(block_id).or_default();
        for &frame_seq in frames {
            if !entry.contains(&frame_seq) {
                entry.push(frame_seq);
            }
        }
    }

    /// The traced frames a block's sealed sources carried.
    pub(super) fn frames_for_block(&self, block_id: u16) -> Vec<u32> {
        self.block_frames
            .get(&block_id)
            .cloned()
            .unwrap_or_default()
    }

    fn remove_frame_from_blocks(&mut self, frame_seq: u32) {
        if self.block_frames.is_empty() {
            return;
        }
        for frames in self.block_frames.values_mut() {
            frames.retain(|&seq| seq != frame_seq);
        }
        self.block_frames.retain(|_, frames| !frames.is_empty());
        if !self.block_order.is_empty() {
            let map = &self.block_frames;
            self.block_order.retain(|id| map.contains_key(id));
        }
    }

    /// Append an event to an active frame's ring entry after duplicate/cap
    /// checks. Returns whether the entry changed.
    pub(super) fn append_active_event(&mut self, frame_seq: u32, event: ServerTraceEvent) -> bool {
        let Some(pos) = self
            .ring
            .as_slice()
            .iter()
            .position(|e| e.record.frame_seq == frame_seq)
        else {
            return false;
        };
        let entry = &self.ring.as_slice()[pos];
        if entry.events.iter().any(|e| same_event_key(e, &event)) {
            return false;
        }
        if entry.events.len() >= TRACE_EVENT_MAX_PER_FRAME {
            self.events_dropped = self.events_dropped.saturating_add(1);
            self.dirty = true;
            return false;
        }
        self.ring.as_mut_slice()[pos].events.push(event);
        self.dirty = true;
        true
    }

    /// Append an already capped/coalesced pending event to the ring entry
    /// after its record is finalized.
    pub(super) fn append_ring_event_unchecked(&mut self, frame_seq: u32, event: ServerTraceEvent) {
        let Some(pos) = self
            .ring
            .as_slice()
            .iter()
            .position(|e| e.record.frame_seq == frame_seq)
        else {
            return;
        };
        self.ring.as_mut_slice()[pos].events.push(event);
        self.dirty = true;
    }
}

/// Whether two trace events are the same stored event (offset ignored: a
/// repeated identical event coalesces into the first occurrence).
fn same_event_key(a: &ServerTraceEvent, b: &ServerTraceEvent) -> bool {
    a.kind == b.kind
        && a.bundle_seq == b.bundle_seq
        && a.reason == b.reason
        && a.block_id == b.block_id
        && a.block_k == b.block_k
        && a.block_r == b.block_r
        && a.late == b.late
        && a.complete == b.complete
}

impl IoBridge {
    /// A receiver on the server trace snapshot, mirroring `snapshot_rx`.
    pub(crate) fn trace_snapshot_rx(&self) -> watch::Receiver<TraceSnapshot> {
        self.trace_snapshot_tx.subscribe()
    }

    /// The frame a wire content record belongs to, if it carries frame content.
    pub(super) fn trace_content_frame(content: Content) -> Option<u32> {
        match content {
            Content::Tile(key) => Some(key.frame_seq),
            Content::H264Frag { frame_seq, .. } => Some(frame_seq),
            Content::Pad(_) => None,
        }
    }

    /// Atomic off-path hint: may diagnostics trace work run at all? Never
    /// reads the clock or locks; may be stale, so callers re-check before
    /// publishing.
    pub(super) fn trace_active_fast(&self) -> bool {
        self.diagnostics
            .as_ref()
            .is_some_and(ghostframe_diagnostics::Diagnostics::maybe_capturing)
    }

    /// Bridge-relative microsecond clock for trace stage/event offsets, full
    /// width. Wrapping into the wire's u32 microsecond clock happens at the
    /// single [`Self::trace_now_us`] boundary, like the emitter's
    /// `emit_us64`/`emit_us` split (a 71.6-minute wrap must not saturate).
    fn trace_now_us64(&mut self) -> u64 {
        #[cfg(test)]
        {
            self.trace.trace_clock_reads = self.trace.trace_clock_reads.saturating_add(1);
        }
        crate::narrow::us(now_std().duration_since(self.epoch))
    }

    /// Bridge-relative wrapping u32 microsecond clock for trace timestamps.
    /// Stage/pack/send/offset arithmetic uses wrapping subtraction because
    /// these are wire-clock values that wrap every 2^32 microseconds.
    fn trace_now_us(&mut self) -> u32 {
        self.trace_now_us64() as u32
    }

    /// Whether the active diagnostics capture generation no longer matches
    /// the trace ring's generation. Checked immediately before writing a trace
    /// suffix or frame so a concurrent local stop/expiry cannot leak it.
    pub(super) fn trace_tail_is_stale(&self) -> bool {
        let live_generation = self
            .diagnostics
            .as_ref()
            .and_then(|d| d.capturing_status())
            .map(|s| s.generation);
        live_generation.is_none() || live_generation != self.trace.generation
    }

    /// Reconcile the trace ring with the runtime gate. Reads the monotonic
    /// clock only on the active path (via `Diagnostics::capturing_status`'s
    /// atomic fast path). Returns the active generation, or `None` when
    /// off/expired.
    pub(super) fn sync_trace_capture(&mut self) -> Option<u64> {
        let generation = self
            .diagnostics
            .as_ref()
            .and_then(|d| d.capturing_status())
            .map(|s| s.generation);
        if self.trace.generation != generation {
            self.trace.ring.clear();
            let pending_dropped = self.trace.pending.len() as u64;
            self.trace.pending.clear();
            self.trace.pending_order.clear();
            self.trace.active.clear();
            self.trace.active_order.clear();
            self.trace.block_frames.clear();
            self.trace.block_order.clear();
            self.trace.events_dropped = 0;
            if pending_dropped > 0 {
                self.trace.counters.pending_aborted = self
                    .trace
                    .counters
                    .pending_aborted
                    .saturating_add(pending_dropped);
            }
            self.trace.generation = generation;
            self.trace.dirty = true;
            let aborted = self.abort_all_trace_tails();
            self.trace.counters.records_dropped_blocked = self
                .trace
                .counters
                .records_dropped_blocked
                .saturating_add(aborted);
        }
        generation
    }

    fn abort_all_trace_tails(&mut self) -> u64 {
        let mut aborted = 0u64;
        for (handle, wt) in self.sessions.wt_sessions.iter_mut() {
            if let Some(conn) = self.server.connections.get_mut(handle)
                && wt.abort_trace_tail(conn)
            {
                aborted = aborted.saturating_add(1);
            }
        }
        aborted
    }

    /// Publish the trace snapshot if the ring or generation changed since the
    /// last turn. Off and unchanged paths skip the clone/allocation.
    pub(super) fn publish_trace_snapshot(&mut self) {
        self.sync_trace_capture();
        if !self.trace.dirty {
            return;
        }
        let snapshot = TraceSnapshot {
            generation: self.trace.generation,
            recent_traces: self.trace.ring.as_slice().to_vec(),
            recent_trace_events_dropped: self.trace.events_dropped,
        };
        self.trace_snapshot_tx.send_replace(snapshot);
        self.trace.dirty = false;
    }

    /// Whether `handle`'s admission/recheck decision is the node's owner.
    pub(super) fn is_owner_admitted(&self, handle: ConnectionHandle) -> bool {
        self.access
            .owner_admitted
            .get(&handle)
            .copied()
            .unwrap_or(false)
    }

    /// Record the owner admission flag for `handle` from the existing access
    /// decision, dropping any trace subscription and pending/active trace state
    /// when owner access ends.
    pub(super) fn set_owner_admitted(&mut self, handle: ConnectionHandle, owner: bool) {
        self.access.owner_admitted.insert(handle, owner);
        if !owner {
            self.trace.subscriptions.remove(&handle);
            self.trace.drop_handle(handle);
            self.abort_trace_tail(handle);
        }
    }

    /// Forget all trace state for a connection that is going away, aborting a
    /// partial trace tail while its stream state is still present.
    pub(super) fn forget_trace_session(&mut self, handle: ConnectionHandle) {
        self.abort_trace_tail(handle);
        self.trace.forget_session(handle);
    }

    /// Apply a well-formed `TRACE_SUBSCRIBE` from the live session `from`.
    /// Only an owner-admitted connection may start receiving records; listed
    /// users/tags remain connected but get nothing.
    pub(super) fn apply_trace_subscribe(
        &mut self,
        from: ConnectionHandle,
        stream: Option<quinn_proto::StreamId>,
        on: bool,
    ) {
        if !self.is_owner_admitted(from) {
            self.trace.subscriptions.remove(&from);
            self.trace.counters.subscribes_refused =
                self.trace.counters.subscribes_refused.saturating_add(1);
            return;
        }
        if on {
            let pinned = self
                .sessions
                .wt_sessions
                .get_mut(&from)
                .is_some_and(|wt| match stream {
                    Some(sid) => wt.note_trace_subscribe_on(sid),
                    None => wt.note_trace_subscribe(),
                });
            self.trace.subscriptions.insert(from);
            tracing::debug!(target: LOG_TARGET, ?from, pinned, "trace subscription started");
        } else {
            self.trace.subscriptions.remove(&from);
            tracing::debug!(target: LOG_TARGET, ?from, "trace subscription stopped");
        }
    }

    /// Start a pending trace for one echoed frame. Creates the pending entry
    /// only when capture is active and the live session is owner-admitted; it
    /// does not send or finalize `TRACE_RECORD` until the frame's first bundle
    /// is offered.
    #[allow(
        clippy::too_many_arguments,
        reason = "the trace record fields plus the capture-start anchor, input timing and producer capture interval"
    )]
    pub(super) fn begin_echo_trace(
        &mut self,
        frame_seq: u32,
        capture_us: u32,
        input_echo: u32,
        stages: [u32; 2],
        echo_source: u8,
        input_us: Option<u32>,
        trace_started_us: u32,
        capture_done_us: Option<u32>,
    ) {
        // Off path: atomic gate load only, no clock read, no allocation.
        let Some(generation) = self.sync_trace_capture() else {
            return;
        };
        let Some(owner) = self.sessions.last_hello_from else {
            return;
        };
        if !self.is_owner_admitted(owner) {
            return;
        }
        let record = ServerTraceRecord {
            frame_seq,
            input_echo,
            echo_source,
            capture_us,
            stages,
            input_us,
            capture_done_us,
            ..Default::default()
        };
        self.trace.insert_pending(
            frame_seq,
            PendingTrace {
                record,
                owner,
                generation,
                trace_started_us,
                encode_done_us: None,
                sealed_at_us: None,
                first_bundle_seq: None,
                events: Vec::new(),
                content: HashSet::new(),
                seen_content: HashSet::new(),
                ack_first_emitted: false,
                ack_complete_emitted: false,
            },
        );
    }

    /// Mark the first sealed bundle carrying any of this frame's records, note
    /// its content and FEC block association, and measure the seal time. The
    /// seal time is the bridge clock, and `pack_us` is encode-done to seal
    /// when the encode-done mark exists. A stale pending trace from a disabled
    /// capture generation is left to `sync_trace_capture` cleanup: the off path
    /// reads only the atomic hint and never clocks, allocates or mutates.
    pub(super) fn note_trace_frame_bundle_sealed(&mut self, b: &SealedBundle) {
        if !self.trace_active_fast() {
            return;
        }
        if self.trace.pending.is_empty() && self.trace.active.is_empty() {
            return;
        }
        // Track unique frame content for ACK completion; retransmissions of
        // the same content dedupe in the entry's set.
        for r in &b.records {
            if let Some(seq) = Self::trace_content_frame(r.content)
                && self.trace.tracks_frame(seq)
            {
                self.note_trace_content_submitted(seq, r.content);
            }
        }
        if let Some((block_id, source_idx)) = b.block {
            if source_idx == 0 {
                // A new block reuses this id even if none of its sources are
                // traced; drop the old block's association first.
                self.trace.reset_block_frames(block_id);
            }
            let mut frames: Vec<u32> = Vec::new();
            for r in &b.records {
                if let Some(seq) = Self::trace_content_frame(r.content)
                    && self.trace.tracks_frame(seq)
                    && !frames.contains(&seq)
                {
                    frames.push(seq);
                }
            }
            if !frames.is_empty() {
                self.trace.register_block_frames(block_id, &frames);
            }
        }
        if self.trace.pending.is_empty() {
            return;
        }
        let matches = b.records.iter().any(|r| {
            Self::trace_content_frame(r.content).is_some_and(|seq| {
                self.trace
                    .pending
                    .get(&seq)
                    .is_some_and(|p| p.first_bundle_seq.is_none())
            })
        });
        if !matches {
            return;
        }
        let sealed_us = self.trace_now_us();
        for r in &b.records {
            let Some(seq) = Self::trace_content_frame(r.content) else {
                continue;
            };
            let Some(p) = self.trace.pending.get_mut(&seq) else {
                continue;
            };
            if p.first_bundle_seq.is_some() {
                continue;
            }
            p.first_bundle_seq = Some(b.bundle_seq);
            p.sealed_at_us = Some(sealed_us);
            if let Some(encode_done_us) = p.encode_done_us {
                p.record.pack_us = Some(sealed_us.wrapping_sub(encode_done_us));
            }
        }
    }

    /// The first frame bundle was accepted by quinn at `bundle_seq`:
    /// finalize each pending frame it carries (fill `send_us`/`bundle_seq`),
    /// push its entry into the ring and send `TRACE_RECORD` if the owner is
    /// still live, admitted and subscribed.
    pub(super) fn note_trace_frame_bundle_offered(&mut self, bundle_seq: u32) {
        if self.trace.pending.is_empty() {
            return;
        }
        if !self
            .trace
            .pending
            .values()
            .any(|p| p.first_bundle_seq == Some(bundle_seq))
        {
            return;
        }
        let Some(generation) = self.sync_trace_capture() else {
            return;
        };
        if !self
            .trace
            .pending
            .values()
            .any(|p| p.first_bundle_seq == Some(bundle_seq))
        {
            return;
        }
        let offer_us = self.trace_now_us();
        let seqs: Vec<u32> = self
            .trace
            .pending
            .iter()
            .filter(|(_, p)| p.first_bundle_seq == Some(bundle_seq))
            .map(|(seq, _)| *seq)
            .collect();
        for seq in seqs {
            let Some(p) = self.trace.remove_pending(seq) else {
                continue;
            };
            if p.generation != generation
                || self.sessions.last_hello_from != Some(p.owner)
                || !self.is_owner_admitted(p.owner)
            {
                self.trace.counters.pending_aborted =
                    self.trace.counters.pending_aborted.saturating_add(1);
                continue;
            }
            let Some(sealed_at_us) = p.sealed_at_us else {
                self.trace.counters.pending_aborted =
                    self.trace.counters.pending_aborted.saturating_add(1);
                continue;
            };
            let mut record = p.record;
            record.bundle_seq = Some(bundle_seq);
            record.send_us = Some(offer_us.wrapping_sub(sealed_at_us));
            if record.pack_us.is_none()
                && let Some(encode_done_us) = p.encode_done_us
            {
                record.pack_us = Some(sealed_at_us.wrapping_sub(encode_done_us));
            }
            self.trace.push_entry(ServerTraceEntry::new(record));
            self.trace.counters.records_recorded =
                self.trace.counters.records_recorded.saturating_add(1);
            let wire_record = self.maybe_send_trace_record(&record);
            for event in p.events {
                self.trace.append_ring_event_unchecked(seq, event);
                if wire_record {
                    self.maybe_send_trace_event(p.owner, seq, &event);
                }
            }
            self.trace.activate(
                seq,
                ActiveTrace {
                    owner: p.owner,
                    generation: p.generation,
                    trace_started_us: p.trace_started_us,
                    content: p.content,
                    seen_content: p.seen_content,
                    ack_first_emitted: p.ack_first_emitted,
                    ack_complete_emitted: p.ack_complete_emitted,
                    wire_record,
                },
            );
        }
    }

    /// Drop pending frames whose first frame bundle was consumed without ever
    /// being offered (no session, path reject, bandwidth cap). Leaves stale
    /// pending state for `sync_trace_capture` when the gate is off, with only
    /// the atomic hint read and no allocation or mutation.
    pub(super) fn note_trace_frame_bundle_dropped(&mut self, bundle_seq: u32) {
        if self.trace.pending.is_empty() || !self.trace_active_fast() {
            return;
        }
        self.trace.drop_pending_for_bundle(bundle_seq);
    }

    /// Set one fine record stage on a pending trace (only when pending exists;
    /// an unmeasured stage stays `None`).
    pub(super) fn note_trace_stage(&mut self, frame_seq: u32, field: TraceStageField, us: u32) {
        if !self.trace_active_fast() {
            return;
        }
        let Some(p) = self.trace.pending.get_mut(&frame_seq) else {
            return;
        };
        match field {
            TraceStageField::Analyze => p.record.analyze_us = Some(us),
            TraceStageField::Encode => p.record.encode_us = Some(us),
        }
    }

    /// Saturating-add to one fine record stage on a pending trace; used for
    /// multi-part stages.
    pub(super) fn add_trace_stage(&mut self, frame_seq: u32, field: TraceStageField, us: u32) {
        if !self.trace_active_fast() {
            return;
        }
        let Some(p) = self.trace.pending.get_mut(&frame_seq) else {
            return;
        };
        let slot = match field {
            TraceStageField::Analyze => &mut p.record.analyze_us,
            TraceStageField::Encode => &mut p.record.encode_us,
        };
        *slot = Some(slot.unwrap_or(0).saturating_add(us));
    }

    /// Record the bridge clock at which encoding finished, so the first seal
    /// measures `pack_us`. Only reads the clock when trace is active and the
    /// frame is pending.
    pub(super) fn mark_trace_encode_done(&mut self, frame_seq: u32) {
        if !self.trace_active_fast() || !self.trace.pending.contains_key(&frame_seq) {
            return;
        }
        let now_us = self.trace_now_us();
        if let Some(p) = self.trace.pending.get_mut(&frame_seq) {
            p.encode_done_us = Some(now_us);
        }
    }

    fn maybe_send_trace_record(&mut self, record: &ServerTraceRecord) -> bool {
        let Some(handle) = self.sessions.last_hello_from else {
            return false;
        };
        if !self.trace.subscriptions.contains(&handle) {
            return false;
        }
        if !self.is_owner_admitted(handle) {
            self.trace.subscriptions.remove(&handle);
            return false;
        }
        let frame = match TraceRecordWire::from_record(record).try_encode_frame() {
            Ok(f) => f,
            Err(_) => {
                self.trace.counters.encode_failures =
                    self.trace.counters.encode_failures.saturating_add(1);
                return false;
            }
        };
        self.write_trace_counted(handle, &frame)
    }

    /// Write one `TRACE_EVENT` to the owner-subscribed wire stream if the
    /// owner is still live and admitted. Callers ensure the frame's record was
    /// sent first and the event is stored in the ring.
    fn maybe_send_trace_event(
        &mut self,
        handle: ConnectionHandle,
        frame_seq: u32,
        event: &ServerTraceEvent,
    ) {
        if self.sessions.last_hello_from != Some(handle)
            || !self.is_owner_admitted(handle)
            || !self.trace.subscriptions.contains(&handle)
        {
            return;
        }
        let frame = match TraceEventWire::from_event(frame_seq, event).try_encode_frame() {
            Ok(f) => f,
            Err(_) => {
                self.trace.counters.encode_failures =
                    self.trace.counters.encode_failures.saturating_add(1);
                return;
            }
        };
        self.write_trace_counted(handle, &frame);
    }

    /// Store a trace event on a pending or active entry, coalescing exact
    /// duplicates and capping unique events per frame. Pending events queue
    /// until the record is finalized; active events update the ring and go
    /// straight to the wire for a subscribed owner.
    pub(super) fn push_trace_event(&mut self, frame_seq: u32, at_us: u32, event: ServerTraceEvent) {
        if !self.trace_active_fast() {
            return;
        }
        let Some(generation) = self.sync_trace_capture() else {
            return;
        };
        if let Some(p) = self.trace.pending.get(&frame_seq) {
            let (owner, pending_generation, trace_started_us) =
                (p.owner, p.generation, p.trace_started_us);
            if pending_generation != generation
                || self.sessions.last_hello_from != Some(owner)
                || !self.is_owner_admitted(owner)
            {
                return;
            }
            let mut event = event;
            event.offset_us = at_us.wrapping_sub(trace_started_us);
            let Some(p) = self.trace.pending.get_mut(&frame_seq) else {
                return;
            };
            if p.events.iter().any(|e| same_event_key(e, &event)) {
                return;
            }
            if p.events.len() >= TRACE_EVENT_MAX_PER_FRAME {
                self.trace.events_dropped = self.trace.events_dropped.saturating_add(1);
                self.trace.dirty = true;
                return;
            }
            p.events.push(event);
            return;
        }
        let Some(a) = self.trace.active.get(&frame_seq) else {
            return;
        };
        let (owner, active_generation, trace_started_us, wire_record) =
            (a.owner, a.generation, a.trace_started_us, a.wire_record);
        if active_generation != generation
            || self.sessions.last_hello_from != Some(owner)
            || !self.is_owner_admitted(owner)
        {
            return;
        }
        let mut event = event;
        event.offset_us = at_us.wrapping_sub(trace_started_us);
        if self.trace.append_active_event(frame_seq, event) && wire_record {
            self.maybe_send_trace_event(owner, frame_seq, &event);
        }
    }

    /// Queue a loss verdict event for a traced frame.
    pub(super) fn note_trace_loss(&mut self, frame_seq: u32, bundle_seq: u32, reason: u8) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::Loss,
                bundle_seq: Some(bundle_seq),
                reason: Some(reason),
                ..Default::default()
            },
        );
    }

    /// Queue a queued-retransmission event for a traced frame.
    pub(super) fn note_trace_retransmit(
        &mut self,
        frame_seq: u32,
        bundle_seq: Option<u32>,
        cause: u8,
    ) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::Retransmit,
                bundle_seq,
                reason: Some(cause),
                ..Default::default()
            },
        );
    }

    /// Queue a FEC repair-row event for a traced frame.
    pub(super) fn note_trace_fec_repair(
        &mut self,
        frame_seq: u32,
        block_id: u16,
        k: u8,
        r: u8,
        reason: u8,
    ) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::FecRepair,
                reason: Some(reason),
                block_id: Some(block_id),
                block_k: Some(k),
                block_r: Some(r),
                ..Default::default()
            },
        );
    }

    /// Queue a FEC-recovered event for a traced frame.
    pub(super) fn note_trace_fec_recovered(&mut self, frame_seq: u32, bundle_seq: u32) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::FecRecovered,
                bundle_seq: Some(bundle_seq),
                ..Default::default()
            },
        );
    }

    /// Queue a FEC-declined event for a traced frame.
    pub(super) fn note_trace_fec_declined(&mut self, frame_seq: u32, block_id: u16, k: u8) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::FecDeclined,
                block_id: Some(block_id),
                block_k: Some(k),
                ..Default::default()
            },
        );
    }

    /// Queue a content-rejected event for a traced frame.
    pub(super) fn note_trace_content_rejected(&mut self, frame_seq: u32, bundle_seq: u32) {
        if !self.trace_active_fast() {
            return;
        }
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::ContentRejected,
                bundle_seq: Some(bundle_seq),
                ..Default::default()
            },
        );
    }

    /// Track a unique frame content identifier while the trace is active.
    pub(super) fn note_trace_content_submitted(&mut self, frame_seq: u32, content: Content) {
        if !self.trace_active_fast() || matches!(content, Content::Pad(_)) {
            return;
        }
        if self.trace.generation.is_some()
            && (self
                .trace
                .pending
                .get(&frame_seq)
                .is_some_and(|p| self.trace.generation == Some(p.generation))
                || self
                    .trace
                    .active
                    .get(&frame_seq)
                    .is_some_and(|a| self.trace.generation == Some(a.generation)))
        {
            self.trace.note_content_submitted(frame_seq, content);
        }
    }

    /// Remove content recovered or rejected without an ACK event.
    pub(super) fn note_trace_content_released(&mut self, frame_seq: u32, content: Content) {
        if !self.trace_active_fast() || matches!(content, Content::Pad(_)) {
            return;
        }
        self.trace.release_content(frame_seq, content);
    }

    /// Record an acknowledgement of one frame content identifier, emitting
    /// the first and completion `ACK` events at most once each.
    pub(super) fn note_trace_content_acked(
        &mut self,
        frame_seq: u32,
        content: Content,
        bundle_seq: u32,
        late: bool,
    ) {
        if !self.trace_active_fast() || matches!(content, Content::Pad(_)) {
            return;
        }
        // Only a live, owner-held entry in the current capture generation may
        // record an ACK fact.
        let live_owner = match self.trace.pending.get(&frame_seq) {
            Some(p) => {
                self.trace.generation == Some(p.generation)
                    && self.sessions.last_hello_from == Some(p.owner)
                    && self.is_owner_admitted(p.owner)
            }
            None => match self.trace.active.get(&frame_seq) {
                Some(a) => {
                    self.trace.generation == Some(a.generation)
                        && self.sessions.last_hello_from == Some(a.owner)
                        && self.is_owner_admitted(a.owner)
                }
                None => false,
            },
        };
        if !live_owner {
            return;
        }
        let Some((_first, complete)) = self.trace.note_content_acked(frame_seq, content) else {
            return;
        };
        let at = self.trace_now_us();
        self.push_trace_event(
            frame_seq,
            at,
            ServerTraceEvent {
                kind: ghostframe_protocol::trace::TraceEventKind::Ack,
                bundle_seq: Some(bundle_seq),
                late,
                complete,
                ..Default::default()
            },
        );
    }

    /// Write one trace frame on the session's pinned feedback return stream,
    /// sharing the held-tail writer with stats so a frame is never torn.
    fn write_trace_counted(&mut self, handle: ConnectionHandle, frame: &[u8]) -> bool {
        #[cfg(test)]
        if let Some(log) = self.hooks.test.stats_capture_for_test.as_mut() {
            log.push((handle, frame.to_vec()));
            self.trace.counters.records_sent = self.trace.counters.records_sent.saturating_add(1);
            return true;
        }
        let stale = self.trace_tail_is_stale();
        let mut aborted_tail = false;
        let outcome = match (
            self.sessions.wt_sessions.get_mut(&handle),
            self.server.connections.get_mut(&handle),
        ) {
            (Some(wt), Some(conn)) if stale => {
                if wt.stats_tail_is_trace() {
                    aborted_tail = wt.abort_trace_tail(conn);
                }
                crate::transport::webtransport::StatsWrite::NoStream
            }
            (Some(wt), Some(conn)) => wt.write_trace_frame(conn, frame),
            _ => crate::transport::webtransport::StatsWrite::NoStream,
        };
        if aborted_tail {
            self.trace.counters.records_dropped_blocked = self
                .trace
                .counters
                .records_dropped_blocked
                .saturating_add(1);
        }
        match outcome {
            crate::transport::webtransport::StatsWrite::Written => {
                self.trace.counters.records_sent =
                    self.trace.counters.records_sent.saturating_add(1);
                true
            }
            crate::transport::webtransport::StatsWrite::Blocked => {
                self.trace.counters.records_dropped_blocked = self
                    .trace
                    .counters
                    .records_dropped_blocked
                    .saturating_add(1);
                false
            }
            crate::transport::webtransport::StatsWrite::NoStream
            | crate::transport::webtransport::StatsWrite::StreamGone => {
                self.trace.counters.records_dropped_no_stream = self
                    .trace
                    .counters
                    .records_dropped_no_stream
                    .saturating_add(1);
                false
            }
        }
    }

    /// Drop any partially written trace frame for a connection whose owner
    /// admission ended, resetting the shared return stream so the retained
    /// suffix can never be sent and ordinary stats framing is not corrupted.
    fn abort_trace_tail(&mut self, handle: ConnectionHandle) {
        let aborted = match (
            self.sessions.wt_sessions.get_mut(&handle),
            self.server.connections.get_mut(&handle),
        ) {
            (Some(wt), Some(conn)) => wt.abort_trace_tail(conn),
            _ => false,
        };
        if aborted {
            self.trace.counters.records_dropped_blocked = self
                .trace
                .counters
                .records_dropped_blocked
                .saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AccessConfig, LibConfig};
    use crate::transport::client_caps::{ClientCapabilities, HelloMsg as BridgeHello};
    use crate::transport::peer_auth::{
        AccessPolicy, DenialLog, PeerGate, PeerIdentity, PeerIdentitySource, PeerLookup,
        StaticIdentities,
    };
    use crate::transport::quic_pair::Pair;
    use ghostframe_diagnostics::Diagnostics;
    use ghostframe_protocol::stats::ServerFrameReader;
    use std::sync::Mutex as StdMutex;

    fn bridge_with(diag: Option<Diagnostics>) -> IoBridge {
        let (ours, _peer) = tokio::net::UnixStream::pair().expect("pair");
        let server = QuicServer::new().expect("QuicServer::new");
        let cfg = LibConfig {
            diagnostics: diag,
            ..Default::default()
        };
        let mut b = IoBridge::new_with_lib_config_for_test(ours, server, cfg);
        b.hooks.test.stats_capture_for_test = Some(Vec::new());
        b
    }

    fn capturing() -> Diagnostics {
        let diag = Diagnostics::new(0);
        diag.enable(crate::diagnostics::wall_now_ms(), Some(60_000));
        diag
    }

    fn attach_owner(b: &mut IoBridge, h: ConnectionHandle, owner: bool) -> usize {
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.sessions.last_hello_from = Some(h);
        b.set_owner_admitted(h, owner);
        b.sessions.wt_sessions.len()
    }

    fn push_echo(b: &mut IoBridge, seq: u32, stamp: u32) {
        push_echo_with_input_us(b, seq, stamp, None);
    }

    fn push_echo_with_input_us(b: &mut IoBridge, seq: u32, stamp: u32, input_us: Option<u32>) {
        let now_us = now_std().duration_since(b.epoch).as_micros() as u64;
        b.host.input_echo.set_enabled(true);
        b.host
            .input_echo
            .on_injected(stamp, now_us.saturating_sub(1000), input_us);
        b.frame_path.capture_started_us = now_us.saturating_sub(100).max(1);
        b.queue_frame_info(seq, 0x1122_3344, None, None);
    }

    fn finalize_echo(b: &mut IoBridge, seq: u32) {
        b.mark_trace_encode_done(seq);
        let bundle = fake_sealed_bundle_for(seq, 1);
        b.note_trace_frame_bundle_sealed(&bundle);
        b.note_trace_frame_bundle_offered(1);
    }

    fn take_frames(b: &mut IoBridge) -> Vec<(ConnectionHandle, (u8, Vec<u8>))> {
        let raw = std::mem::take(
            b.hooks
                .test
                .stats_capture_for_test
                .as_mut()
                .expect("capture on"),
        );
        let mut out = Vec::new();
        for (handle, bytes) in raw {
            let mut r = ServerFrameReader::default();
            r.push(&bytes);
            while let Some(frame) = r.next_frame() {
                out.push((handle, frame.expect("whole frame")));
            }
        }
        out
    }

    fn subscribe(b: &mut IoBridge, h: ConnectionHandle, on: bool) {
        let msg = ghostframe_protocol::trace::TraceSubscribe { on };
        let mut bytes = Vec::new();
        msg.encode(&mut bytes);
        b.dispatch_feedback_bytes(h, &bytes);
    }

    fn fake_sealed_bundle_for(frame_seq: u32, bundle_seq: u32) -> SealedBundle {
        use crate::transport::fec_tx::packer::{BundleKind, RecordMeta, SealedBundle};
        use crate::transport::reliable_emitter::Content;
        use crate::transport::reliable_emitter::emission_queue::WireClass;
        SealedBundle {
            bundle_seq,
            bytes: vec![0; 8],
            records: smallvec::smallvec![RecordMeta {
                wire_seq: 1,
                content: Content::Tile(crate::transport::reliable_emitter::EmitKey::new(
                    frame_seq, 0, 0, 0,
                )),
                emit_us: 0,
                class: WireClass::Critical,
                is_pad: false,
                is_probe: false,
                len: 8,
                protect: true,
            }],
            info_at: Default::default(),
            emit_us: 0,
            kind: BundleKind::Plain,
            block: None,
        }
    }

    fn owner_identity() -> PeerIdentity {
        PeerIdentity {
            user_id: 100,
            login_name: "owner@example.com".into(),
            node_name: "server".into(),
            tags: Vec::new(),
        }
    }

    fn listed_identity() -> PeerIdentity {
        PeerIdentity {
            user_id: 8,
            login_name: "guest@example.com".into(),
            node_name: "guest-laptop".into(),
            tags: Vec::new(),
        }
    }

    fn test_policy() -> AccessPolicy {
        AccessPolicy::new(
            &owner_identity(),
            &AccessConfig {
                allowed_logins: vec!["guest@example.com".into()],
                rejected: Vec::new(),
                ..Default::default()
            },
        )
    }

    fn static_gate(identity: PeerIdentity) -> PeerGate {
        PeerGate::new(
            Arc::new(test_policy()),
            Arc::new(StaticIdentities {
                by_ip: HashMap::new(),
                fallback: Some(identity),
            }),
            Arc::new(DenialLog::new()),
        )
    }

    struct SwitchIdentity(StdMutex<PeerLookup>);
    impl PeerIdentitySource for SwitchIdentity {
        fn lookup(&self, _: std::net::IpAddr) -> PeerLookup {
            self.0.lock().unwrap().clone()
        }
        fn is_immediate(&self) -> bool {
            true
        }
    }

    fn switch_gate(identity: PeerIdentity) -> (PeerGate, Arc<SwitchIdentity>) {
        let switch = Arc::new(SwitchIdentity(StdMutex::new(Ok(identity))));
        (
            PeerGate::new(
                Arc::new(test_policy()),
                switch.clone(),
                Arc::new(DenialLog::new()),
            ),
            switch,
        )
    }

    /// A real handshaked QUIC connection admitted through the production
    /// `QuicServer` gate, handed to a bridge through the real accept queue:
    /// `take_accepted_with_owner` -> `sweep_close_deadlines` ->
    /// `on_connection_established`, then HELLO makes it the live session.
    async fn bridge_with_real_connection(pair: Pair) -> (IoBridge, ConnectionHandle) {
        let h = pair.server_handle;
        let (ours, _peer) = tokio::net::UnixStream::pair().expect("pair");
        let cfg = LibConfig {
            diagnostics: Some(capturing()),
            ..Default::default()
        };
        let server = QuicServer::new().expect("QuicServer::new");
        let mut b = IoBridge::new_with_lib_config_for_test(ours, server, cfg);
        let mut pair = pair;
        std::mem::swap(&mut b.server, &mut pair.server);
        b.hooks.test.stats_capture_for_test = Some(Vec::new());
        let now = now_std();
        b.sweep_close_deadlines(now);
        b.on_connection_established(h);
        b.apply_hello(
            h,
            BridgeHello {
                caps: ClientCapabilities {
                    supports_h264: true,
                    input_echo: true,
                },
            },
        );
        (b, h)
    }

    #[tokio::test]
    async fn real_owner_accept_survives_to_connection_established_and_delivers() {
        let pair = Pair::new_with_gate(100_000, static_gate(owner_identity()));
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(
            b.is_owner_admitted(h),
            "the owner bit from QuicServer::admit must survive sweep_close_deadlines and on_connection_established"
        );
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        push_echo(&mut b, 21, 0xABCD);
        finalize_echo(&mut b, 21);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, h);
        assert_eq!(
            frames[0].1.0,
            ghostframe_protocol::trace::SERVER_MSG_TRACE_RECORD
        );
        let record = TraceRecordWire::decode_payload(&frames[0].1.1)
            .expect("trace payload decodes")
            .into_record();
        assert_eq!(record.frame_seq, 21);
        assert_eq!(record.input_echo, 0xABCD);
        assert_eq!(b.trace.counters.records_sent, 1);
    }

    #[tokio::test]
    async fn real_listed_accept_stays_connected_but_gets_no_trace_records() {
        let pair = Pair::new_with_gate(100_000, static_gate(listed_identity()));
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(!b.is_owner_admitted(h));
        assert_eq!(
            b.access.owner_admitted.get(&h),
            Some(&false),
            "the real admit decision is recorded as listed, not owner"
        );
        subscribe(&mut b, h, true);
        assert!(!b.trace.subscriptions.contains(&h));
        assert_eq!(b.trace.counters.subscribes_refused, 1);
        push_echo(&mut b, 22, 0xBEEF);
        assert!(
            b.trace.pending.is_empty(),
            "listed sessions create no pending trace"
        );
        finalize_echo(&mut b, 22);
        assert_eq!(
            b.trace.ring.len(),
            0,
            "listed sessions cannot add records to the owner-only trace ring"
        );
        assert_eq!(b.trace.counters.records_recorded, 0);
        assert!(take_frames(&mut b).is_empty());
        assert!(
            !b.sessions.close_deadlines.contains_key(&h),
            "listed admission stays connected normally"
        );
    }

    #[tokio::test]
    async fn real_recheck_demotion_drops_owner_flag_and_subscription() {
        let (gate, switch) = switch_gate(owner_identity());
        let pair = Pair::new_with_gate(100_000, gate);
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(b.is_owner_admitted(h));
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        push_echo(&mut b, 30, 1);
        finalize_echo(&mut b, 30);
        let _ = take_frames(&mut b);
        assert_eq!(b.trace.counters.records_sent, 1);

        *switch.0.lock().unwrap() = Ok(listed_identity());
        let due = b
            .access
            .rechecker
            .next_due()
            .expect("the accepted connection is tracked for recheck");
        b.sweep_rechecks(due);
        assert!(!b.is_owner_admitted(h));
        assert_eq!(b.access.owner_admitted.get(&h), Some(&false));
        assert!(
            !b.trace.subscriptions.contains(&h),
            "recheck demotion must drop the trace subscription"
        );
        assert!(
            !b.sessions.close_deadlines.contains_key(&h),
            "a listed user stays connected"
        );
        push_echo(&mut b, 31, 2);
        assert!(
            b.trace.pending.is_empty(),
            "demoted sessions create no pending trace"
        );
        finalize_echo(&mut b, 31);
        assert_eq!(b.trace.counters.records_sent, 1);
        assert!(take_frames(&mut b).is_empty());
    }

    #[tokio::test]
    async fn real_lookup_demotion_drops_owner_flag_and_subscription() {
        let pair = Pair::new_with_gate(100_000, static_gate(owner_identity()));
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(b.is_owner_admitted(h));
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));

        let ip = b
            .server
            .connections
            .get(&h)
            .expect("the real connection exists")
            .remote_address()
            .ip();
        b.apply_peer_lookup(ip, 0, Ok(listed_identity()))
            .await
            .expect("lookup applies");
        assert!(!b.is_owner_admitted(h));
        assert_eq!(b.access.owner_admitted.get(&h), Some(&false));
        assert!(!b.trace.subscriptions.contains(&h));
        push_echo(&mut b, 40, 4);
        assert!(
            b.trace.pending.is_empty(),
            "demoted sessions create no pending trace"
        );
        finalize_echo(&mut b, 40);
        assert!(take_frames(&mut b).is_empty());
    }

    #[tokio::test]
    async fn real_recheck_lookup_failure_drops_owner_flag_and_subscription() {
        let (gate, switch) = switch_gate(owner_identity());
        let pair = Pair::new_with_gate(100_000, gate);
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(b.is_owner_admitted(h));
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));

        *switch.0.lock().unwrap() = Err(WhoIsError::Failed("whois timeout".into()));
        let due = b
            .access
            .rechecker
            .next_due()
            .expect("the accepted connection is tracked for recheck");
        b.sweep_rechecks(due);
        assert!(!b.is_owner_admitted(h));
        assert_eq!(b.access.owner_admitted.get(&h), Some(&false));
        assert!(
            !b.trace.subscriptions.contains(&h),
            "a failed owner revalidation drops diagnostics access"
        );
        assert!(
            !b.sessions.close_deadlines.contains_key(&h),
            "the first lookup failure keeps the ordinary session in its retry grace"
        );
    }

    #[tokio::test]
    async fn async_lookup_failure_drops_owner_flag_and_subscription() {
        let pair = Pair::new_with_gate(100_000, static_gate(owner_identity()));
        let (mut b, h) = bridge_with_real_connection(pair).await;
        assert!(b.is_owner_admitted(h));
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        let ip = b
            .server
            .connections
            .get(&h)
            .expect("the real connection exists")
            .remote_address()
            .ip();
        b.apply_peer_lookup(ip, 0, Err(WhoIsError::Failed("whois timeout".into())))
            .await
            .expect("lookup failure applies");
        assert!(!b.is_owner_admitted(h));
        assert_eq!(b.access.owner_admitted.get(&h), Some(&false));
        assert!(!b.trace.subscriptions.contains(&h));
    }

    #[tokio::test]
    async fn subscribed_owner_records_and_receives_the_trace_record() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));

        push_echo(&mut b, 42, 0x5566_7788);
        finalize_echo(&mut b, 42);
        let record = b.trace.ring.as_slice()[0].record;
        assert_eq!(record.frame_seq, 42);
        assert_eq!(record.input_echo, 0x5566_7788);
        assert_eq!(record.echo_source, 0);
        assert_eq!(record.capture_us, 0x1122_3344);
        assert!(
            record.stages[0] > 0 && record.stages[1] > 0,
            "both echo stage durations present: {:?}",
            record.stages
        );
        assert_eq!(
            record.capture_done_us, None,
            "phase 1 leaves finer stages None"
        );
        assert_eq!(b.trace.counters.records_recorded, 1);
        assert_eq!(b.trace.counters.records_sent, 1);

        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, h);
        assert_eq!(
            frames[0].1.0,
            ghostframe_protocol::trace::SERVER_MSG_TRACE_RECORD
        );
        let decoded = TraceRecordWire::decode_payload(&frames[0].1.1)
            .expect("trace payload decodes")
            .into_record();
        assert_eq!(decoded, record);

        b.publish_trace_snapshot();
        let snap = b.trace_snapshot_rx().borrow().clone();
        assert_eq!(snap.generation, Some(1));
        assert_eq!(snap.recent_traces, vec![ServerTraceEntry::new(record)]);
    }

    #[tokio::test]
    async fn nothing_is_recorded_or_sent_while_off_or_unsubscribed() {
        // Off gate: no ring write and no return-stream frame.
        let mut off = bridge_with(None);
        let h = ConnectionHandle(1);
        attach_owner(&mut off, h, true);
        subscribe(&mut off, h, true);
        push_echo(&mut off, 1, 10);
        finalize_echo(&mut off, 1);
        assert!(off.trace.ring.is_empty());
        assert_eq!(off.trace.counters, TraceCounters::default());
        off.publish_trace_snapshot();
        assert!(off.trace_snapshot_rx().borrow().recent_traces.is_empty());

        // Capturing but not subscribed: ring records, no wire send.
        let mut diag_on = bridge_with(Some(capturing()));
        attach_owner(&mut diag_on, h, true);
        push_echo(&mut diag_on, 2, 20);
        finalize_echo(&mut diag_on, 2);
        assert_eq!(diag_on.trace.ring.len(), 1);
        assert_eq!(diag_on.trace.counters.records_recorded, 1);
        assert_eq!(diag_on.trace.counters.records_sent, 0);
        assert!(take_frames(&mut diag_on).is_empty());

        // Unsubscribe stops sending but the server ring still records.
        subscribe(&mut diag_on, h, true);
        subscribe(&mut diag_on, h, false);
        push_echo(&mut diag_on, 3, 30);
        finalize_echo(&mut diag_on, 3);
        assert_eq!(diag_on.trace.ring.len(), 2);
        assert_eq!(diag_on.trace.counters.records_sent, 0);
        assert!(take_frames(&mut diag_on).is_empty());
    }

    #[tokio::test]
    async fn listed_and_tagged_sessions_connect_but_get_no_trace_records() {
        use crate::config::AccessConfig;
        use crate::transport::peer_auth::{
            AccessPolicy, DenialLog, PeerGate, PeerIdentity, StaticIdentities,
        };
        // The real admission rule decides owner vs a `GHOSTFRAME_ALLOWED_USERS`
        // login/tag; its owner bool is what the bridge stores per connection.
        let owner = PeerIdentity {
            user_id: 100,
            login_name: "owner@example.com".into(),
            node_name: "server".into(),
            tags: Vec::new(),
        };
        let access = AccessConfig {
            allowed_logins: vec!["guest@example.com".into()],
            allowed_tags: vec!["tag:ops".into()],
            rejected: Vec::new(),
            ..Default::default()
        };
        let policy = Arc::new(AccessPolicy::new(&owner, &access));
        let ip: std::net::IpAddr = "100.64.0.2".parse().unwrap();
        let admits_as_owner = |peer: PeerIdentity| -> bool {
            let mut gate = PeerGate::new(
                policy.clone(),
                Arc::new(StaticIdentities {
                    by_ip: HashMap::new(),
                    fallback: Some(peer),
                }),
                Arc::new(DenialLog::new()),
            );
            let (check, owner) = gate.check_detailed(ip, now_std(), true);
            assert_eq!(check, crate::transport::peer_auth::GateCheck::Allow);
            owner
        };
        let owner_ok = admits_as_owner(owner.clone());
        let listed_login_ok = admits_as_owner(PeerIdentity {
            user_id: 8,
            login_name: "guest@example.com".into(),
            node_name: "guest-laptop".into(),
            tags: Vec::new(),
        });
        let listed_tag_ok = admits_as_owner(PeerIdentity {
            user_id: 9,
            login_name: "tagged-devices".into(),
            node_name: "ci-box".into(),
            tags: vec!["tag:ops".into()],
        });
        assert!(owner_ok);
        assert!(!listed_login_ok);
        assert!(!listed_tag_ok);

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(3);
        let listed_login = ConnectionHandle(4);
        let listed_tag = ConnectionHandle(5);
        attach_owner(&mut b, h, owner_ok);
        attach_owner(&mut b, listed_login, listed_login_ok);
        attach_owner(&mut b, listed_tag, listed_tag_ok);
        for (i, handle) in [listed_login, listed_tag].into_iter().enumerate() {
            b.sessions.last_hello_from = Some(handle);
            subscribe(&mut b, handle, true);
            assert!(
                !b.trace.subscriptions.contains(&handle),
                "listed login/tag cannot subscribe to trace records"
            );
            let seq = 100 + i as u32;
            push_echo(&mut b, seq, 40 + i as u32);
            assert!(
                b.trace.pending.is_empty(),
                "listed login/tag cannot create pending trace state"
            );
            finalize_echo(&mut b, seq);
            assert_eq!(b.trace.ring.len(), 0, "no trace record for a listed peer");
            assert_eq!(b.trace.counters.records_recorded, 0);
            assert_eq!(b.trace.counters.records_sent, 0);
            assert!(b.trace.active.is_empty());
            assert!(take_frames(&mut b).is_empty());
        }
        assert_eq!(b.trace.counters.subscribes_refused, 2);
        b.sessions.last_hello_from = Some(h);
        push_echo(&mut b, 4, 40);
        finalize_echo(&mut b, 4);
        assert_eq!(b.trace.ring.len(), 1, "server ring is session-independent");
        assert_eq!(b.trace.counters.records_sent, 0);
        assert!(take_frames(&mut b).is_empty());

        // A subsequent owner demotion drops an existing subscription and
        // sends nothing after it.
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        push_echo(&mut b, 5, 50);
        finalize_echo(&mut b, 5);
        assert_eq!(b.trace.counters.records_sent, 1);
        let _ = take_frames(&mut b);
        b.set_owner_admitted(h, false);
        assert!(
            b.trace.subscriptions.is_empty(),
            "recheck demotion clears the subscription"
        );
        push_echo(&mut b, 6, 60);
        assert!(
            b.trace.pending.is_empty(),
            "demoted owner creates no pending trace"
        );
        finalize_echo(&mut b, 6);
        assert_eq!(b.trace.counters.records_sent, 1);
        assert!(take_frames(&mut b).is_empty());
        assert_eq!(b.access.owner_admitted.get(&h), Some(&false));
    }

    #[tokio::test]
    async fn forget_session_clears_subscription_and_owner_flag() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(9);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        b.forget_session(h);
        assert!(b.trace.subscriptions.is_empty());
        assert!(!b.access.owner_admitted.contains_key(&h));
        // A reused handle must not inherit the old subscription.
        attach_owner(&mut b, h, true);
        push_echo(&mut b, 7, 70);
        finalize_echo(&mut b, 7);
        assert_eq!(b.trace.counters.records_sent, 0);
        assert!(take_frames(&mut b).is_empty());
    }

    #[tokio::test]
    async fn ring_is_bounded_and_disable_generation_change_clears_it() {
        let diag = capturing();
        let mut b = bridge_with(Some(diag.clone()));
        let h = ConnectionHandle(11);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        let total = SERVER_TRACE_RING_CAPACITY + 7;
        for i in 0..total {
            push_echo(&mut b, i as u32, 100 + i as u32);
            finalize_echo(&mut b, i as u32);
        }
        let ring = b.trace.ring.as_slice();
        assert_eq!(ring.len(), SERVER_TRACE_RING_CAPACITY);
        assert_eq!(ring[0].record.frame_seq, 7, "oldest dropped first");
        assert_eq!(ring[ring.len() - 1].record.frame_seq, (total - 1) as u32);
        b.publish_trace_snapshot();
        assert_eq!(
            b.trace_snapshot_rx().borrow().recent_traces.len(),
            SERVER_TRACE_RING_CAPACITY
        );

        diag.disable(crate::diagnostics::wall_now_ms());
        b.publish_trace_snapshot();
        let snap = b.trace_snapshot_rx().borrow().clone();
        assert!(snap.recent_traces.is_empty(), "disable clears the ring");
        assert_eq!(snap.generation, None);
        assert!(b.trace.ring.is_empty());

        // New capture generation starts empty and does not resurrect old data.
        diag.enable(crate::diagnostics::wall_now_ms(), Some(60_000));
        b.publish_trace_snapshot();
        let snap = b.trace_snapshot_rx().borrow().clone();
        assert_eq!(snap.generation, Some(3));
        assert!(snap.recent_traces.is_empty());
        push_echo(&mut b, 999, 999);
        finalize_echo(&mut b, 999);
        assert_eq!(b.trace.ring.len(), 1);
        assert_eq!(b.trace.ring.as_slice()[0].record.frame_seq, 999);
    }

    #[tokio::test]
    async fn expired_gate_records_nothing_and_clears_old_records() {
        let ticks = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tick = Arc::clone(&ticks);
        let diag = Diagnostics::with_monotonic_clock(move || {
            tick.load(std::sync::atomic::Ordering::Relaxed)
        });
        diag.enable(1, Some(1000));
        ticks.store(1000, std::sync::atomic::Ordering::Relaxed);
        let mut b = bridge_with(Some(diag));
        let h = ConnectionHandle(13);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 1, 1);
        assert!(b.trace.pending.is_empty());
        finalize_echo(&mut b, 1);
        assert!(b.trace.ring.is_empty());
        assert_eq!(b.trace.counters.records_recorded, 0);
        assert!(take_frames(&mut b).is_empty());
    }

    fn step_with_bridge(b: &mut IoBridge, pair: &mut Pair, dt: std::time::Duration) {
        std::mem::swap(&mut b.server, &mut pair.server);
        pair.step_all(dt);
        std::mem::swap(&mut b.server, &mut pair.server);
    }

    fn owner_trace_stream(diag: Diagnostics) -> (IoBridge, Pair, ConnectionHandle) {
        use std::time::Duration;

        let mut pair = Pair::new(65536);
        let h = pair.server_handle;
        let mut b = bridge_with(Some(diag));
        b.hooks.test.stats_capture_for_test = None;
        b.sessions.wt_sessions.clear();
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.sessions.last_hello_from = Some(h);
        b.set_owner_admitted(h, true);
        std::mem::swap(&mut b.server, &mut pair.server);

        let sid = pair
            .client
            .streams()
            .open(quinn_proto::Dir::Bi)
            .expect("open");
        pair.client
            .send_stream(sid)
            .write(&[0x01, 0x07, 1, 0, 1, 0x08, 1, 0, 1])
            .expect("stats and trace subscribe");
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(2));
        let accepted = b
            .server
            .connections
            .get_mut(&h)
            .expect("server connection")
            .streams()
            .accept(quinn_proto::Dir::Bi);
        assert_eq!(accepted, Some(sid));
        b.sessions
            .wt_sessions
            .get_mut(&h)
            .unwrap()
            .test_feed_feedback_stream(sid, &[0x01, 0x07, 1, 0, 1, 0x08, 1, 0, 1]);
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1, 0x08, 1, 0, 1]);
        assert!(b.trace.subscriptions.contains(&h));
        assert!(b.sync_trace_capture().is_some());
        (b, pair, h)
    }

    fn fill_partial_trace_tail(b: &mut IoBridge, h: ConnectionHandle) {
        let record = ServerTraceRecord {
            frame_seq: 1,
            input_echo: 2,
            echo_source: 1,
            capture_us: 3,
            stages: [4, 5],
            ..Default::default()
        };
        let frame = TraceRecordWire::from_record(&record).encode_frame();
        for i in 0..200_000usize {
            assert!(i < 199_999, "premise: the stream window fills");
            assert!(
                b.write_trace_counted(h, &frame),
                "trace frame refused before any tail held (frame {i})"
            );
            if b.sessions.wt_sessions[&h].stats_tail_len() > 0 {
                break;
            }
        }
        assert!(b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert!(b.sessions.wt_sessions[&h].stats_tail_len() > 0);
    }

    #[tokio::test]
    async fn owner_demotion_aborts_partial_trace_tail_and_resets_stream() {
        use ghostframe_protocol::stats::{MetricValue, StatsSample};
        use std::time::Duration;

        let (mut b, mut pair, h) = owner_trace_stream(capturing());
        // Simulate the stats schema having already been delivered.
        b.stats
            .stats_sessions
            .get_mut(&h)
            .expect("both subscriptions active")
            .schema_pending = false;
        fill_partial_trace_tail(&mut b, h);

        // Owner recheck demotes the connection: the retained suffix must be
        // discarded and the shared stream reset, not completed later.
        b.set_owner_admitted(h, false);
        assert_eq!(b.sessions.wt_sessions[&h].stats_tail_len(), 0);
        assert!(!b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert_eq!(b.trace.counters.records_dropped_blocked, 1);

        b.service_stats(pair.now);
        assert_eq!(
            b.sessions.wt_sessions[&h].stats_tail_len(),
            0,
            "service_stats must not flush a revoked trace tail"
        );
        let stats_frame = StatsSample {
            schema_id: 1,
            timestamp_us: 7,
            values: vec![MetricValue::Text("x".repeat(200))],
        }
        .encode_frame();
        {
            let wt = b.sessions.wt_sessions.get_mut(&h).unwrap();
            let conn = b.server.connections.get_mut(&h).unwrap();
            assert_eq!(
                wt.write_stats_frame(conn, &stats_frame),
                crate::transport::webtransport::StatsWrite::NoStream,
                "ordinary stats are refused on the reset stream instead of desynchronising it"
            );
        }

        // A later owner admission recovers on a fresh feedback stream and
        // re-owes the ordinary stats schema.
        b.set_owner_admitted(h, true);
        let sid2 = pair
            .client
            .streams()
            .open(quinn_proto::Dir::Bi)
            .expect("replacement stream");
        pair.client
            .send_stream(sid2)
            .write(&[0x01, 0x07, 1, 0, 1, 0x08, 1, 0, 1])
            .expect("resubscribe");
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(2));
        let accepted2 = b
            .server
            .connections
            .get_mut(&h)
            .unwrap()
            .streams()
            .accept(quinn_proto::Dir::Bi);
        assert_eq!(accepted2, Some(sid2));
        b.sessions
            .wt_sessions
            .get_mut(&h)
            .unwrap()
            .test_feed_feedback_stream(sid2, &[0x01, 0x07, 1, 0, 1, 0x08, 1, 0, 1]);
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1, 0x08, 1, 0, 1]);
        assert!(b.trace.subscriptions.contains(&h));
        let st = b.stats.stats_sessions.get(&h).expect("stats session");
        assert!(st.subscribed && st.schema_pending);
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
    }

    #[tokio::test]
    async fn stopping_capture_aborts_partial_trace_tail_before_stats_flush() {
        use std::time::Duration;

        let diag = capturing();
        let (mut b, mut pair, h) = owner_trace_stream(diag.clone());
        fill_partial_trace_tail(&mut b, h);

        // Local operator disable while the connection remains owner-admitted.
        diag.disable(crate::diagnostics::wall_now_ms());
        // service_stats reconciles the generation before flushing held tails.
        b.service_stats(pair.now);
        assert_eq!(b.sessions.wt_sessions[&h].stats_tail_len(), 0);
        assert!(!b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert_eq!(b.trace.counters.records_dropped_blocked, 1);
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
    }

    #[tokio::test]
    async fn an_ordinary_writer_aborts_a_stale_trace_tail_before_flushing() {
        use ghostframe_protocol::stats::{MetricValue, StatsSample};
        use std::time::Duration;

        let diag = capturing();
        let (mut b, mut pair, h) = owner_trace_stream(diag.clone());
        fill_partial_trace_tail(&mut b, h);

        // Disable after the last reconcile: the next frame writer must not
        // flush the already-accepted trace suffix through the ordinary path.
        diag.disable(crate::diagnostics::wall_now_ms());
        let stats_frame = StatsSample {
            schema_id: 1,
            timestamp_us: 7,
            values: vec![MetricValue::Text("x".repeat(200))],
        }
        .encode_frame();
        assert!(!b.write_stats_counted(h, &stats_frame));
        assert_eq!(b.sessions.wt_sessions[&h].stats_tail_len(), 0);
        assert!(!b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert_eq!(b.trace.counters.records_dropped_blocked, 1);
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
    }

    #[tokio::test]
    async fn ttl_expiry_aborts_partial_trace_tail() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;

        let ticks = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&ticks);
        let diag = Diagnostics::with_monotonic_clock(move || tick.load(Ordering::Relaxed));
        diag.enable(1, Some(1_000));
        let (mut b, mut pair, h) = owner_trace_stream(diag);
        fill_partial_trace_tail(&mut b, h);
        ticks.store(1_000, Ordering::Relaxed);
        b.service_stats(pair.now);
        assert_eq!(b.sessions.wt_sessions[&h].stats_tail_len(), 0);
        assert!(!b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert_eq!(b.trace.counters.records_dropped_blocked, 1);
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
    }

    #[tokio::test(start_paused = true)]
    async fn record_is_held_until_first_frame_bundle_is_offered() {
        use std::time::Duration;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 42, 0x5566_7788);
        assert!(b.trace.ring.is_empty(), "pending only, no record yet");
        assert!(take_frames(&mut b).is_empty());
        // A measured encode stage and a controlled clock advance prove pack
        // and send are the actual encode-done->seal and seal->offer windows.
        b.note_trace_stage(42, TraceStageField::Encode, 600);
        b.mark_trace_encode_done(42);
        tokio::time::advance(Duration::from_micros(5_000)).await;
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(42, 1));
        assert!(b.trace.ring.is_empty(), "sealed but not offered yet");
        assert!(take_frames(&mut b).is_empty());
        tokio::time::advance(Duration::from_micros(3_000)).await;
        b.note_trace_frame_bundle_offered(1);
        assert_eq!(b.trace.ring.len(), 1);
        let entry = &b.trace.ring.as_slice()[0];
        assert_eq!(entry.record.frame_seq, 42);
        assert_eq!(entry.record.bundle_seq, Some(1));
        assert_eq!(entry.record.input_echo, 0x5566_7788);
        assert_eq!(entry.record.capture_us, 0x1122_3344);
        assert_eq!(entry.record.encode_us, Some(600));
        assert_eq!(
            entry.record.pack_us,
            Some(5_000),
            "pack_us is encode-mark to seal on the bridge clock"
        );
        assert_eq!(
            entry.record.send_us,
            Some(3_000),
            "send_us is seal to first offer on the bridge clock"
        );
        assert!(entry.events.is_empty());
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, h);
        assert_eq!(
            frames[0].1.0,
            ghostframe_protocol::trace::SERVER_MSG_TRACE_RECORD
        );
        let decoded = TraceRecordWire::decode_payload(&frames[0].1.1)
            .expect("trace payload decodes")
            .into_record();
        assert_eq!(decoded.frame_seq, 42);
        assert_eq!(decoded.bundle_seq, Some(1));
        assert_eq!(decoded.input_echo, 0x5566_7788);
        assert_eq!(decoded.echo_source, 0);
        assert_eq!(decoded.pack_us, Some(5_000));
        assert_eq!(decoded.send_us, Some(3_000));
        assert_eq!(decoded.capture_done_us, None);
        assert_eq!(decoded.analyze_us, None);
        assert_eq!(decoded.encode_us, Some(600));
        assert_eq!(decoded.input_us, None);
    }

    #[tokio::test]
    async fn bundle_tx_hooks_seal_and_offer_a_pending_trace() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
        push_echo(&mut b, 42, 0x1234);
        assert_eq!(b.trace.pending.len(), 1);

        b.queue_bundles(smallvec::smallvec![fake_sealed_bundle_for(42, 1)]);
        assert!(
            b.trace.ring.is_empty(),
            "queue_bundles records the seal but does not finalize"
        );
        assert_eq!(b.trace.pending.get(&42).unwrap().first_bundle_seq, Some(1));
        assert!(b.drive_pending_bundles());
        assert_eq!(b.trace.ring.len(), 1);
        let decoded = TraceRecordWire::decode_payload(&{
            let frames = take_frames(&mut b);
            assert_eq!(frames.len(), 1);
            frames[0].1.1.clone()
        })
        .expect("trace payload decodes")
        .into_record();
        assert_eq!(decoded.frame_seq, 42);
        assert_eq!(decoded.bundle_seq, Some(1));
        assert!(decoded.send_us.is_some());
    }

    #[tokio::test]
    async fn off_path_bundle_hooks_leave_stale_pending_untouched_for_sync() {
        let diag = capturing();
        let mut b = bridge_with(Some(diag.clone()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 42, 0x55);
        push_echo(&mut b, 43, 0x66);
        // Pretend frame 43 already sealed bundle 9 while capture was active,
        // so the drop hook has a matching pending entry to preserve.
        b.trace.pending.get_mut(&43).unwrap().first_bundle_seq = Some(9);
        let before_record = b.trace.pending.get(&42).unwrap().record;
        let before_counters = b.trace.counters;

        diag.disable(crate::diagnostics::wall_now_ms());
        assert!(!b.trace_active_fast(), "gate is off");

        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(42, 1));
        let p42 = b.trace.pending.get(&42).expect("pending left to sync");
        assert_eq!(p42.first_bundle_seq, None, "off seal hook mutates nothing");
        assert_eq!(p42.sealed_at_us, None, "off seal hook reads no clock");
        assert_eq!(p42.record.pack_us, None);
        assert_eq!(p42.record, before_record);

        b.note_trace_frame_bundle_dropped(9);
        let p43 = b.trace.pending.get(&43).expect("pending left to sync");
        assert_eq!(p43.first_bundle_seq, Some(9));
        assert_eq!(b.trace.pending.len(), 2);
        assert_eq!(b.trace.counters, before_counters);
        assert!(b.trace.active.is_empty());
        assert!(b.trace.ring.is_empty());
        assert!(take_frames(&mut b).is_empty());

        // The next generation sync clears the stale pending state and counts
        // the aborted pending traces; nothing is finalized or sent.
        b.publish_trace_snapshot();
        assert!(b.trace.pending.is_empty());
        assert!(b.trace.pending_order.is_empty());
        assert!(b.trace.active.is_empty());
        assert!(b.trace.ring.is_empty());
        assert_eq!(b.trace.counters.pending_aborted, 2);
        assert_eq!(b.trace.counters.records_recorded, 0);
        assert_eq!(b.trace.counters.records_sent, 0);
        assert_eq!(b.trace_snapshot_rx().borrow().generation, None);
        assert!(take_frames(&mut b).is_empty());
    }

    #[tokio::test]
    async fn pending_trace_is_dropped_when_owner_is_demoted_or_capture_ends() {
        let diag = capturing();
        let mut b = bridge_with(Some(diag.clone()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 1, 11);
        assert_eq!(b.trace.pending.len(), 1);

        b.set_owner_admitted(h, false);
        assert!(
            b.trace.pending.is_empty(),
            "demotion drops the pending trace"
        );
        assert!(
            b.trace.counters.pending_aborted >= 1,
            "dropped pending trace is counted"
        );
        assert!(b.trace.ring.is_empty());
        assert!(take_frames(&mut b).is_empty());
        b.note_trace_frame_bundle_offered(1);
        assert!(
            b.trace.ring.is_empty(),
            "nothing is finalized after demotion"
        );
        assert!(take_frames(&mut b).is_empty());

        b.set_owner_admitted(h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 2, 12);
        assert_eq!(b.trace.pending.len(), 1);
        diag.disable(crate::diagnostics::wall_now_ms());
        b.publish_trace_snapshot();
        assert!(
            b.trace.pending.is_empty(),
            "generation change clears pending"
        );
        assert!(b.trace.ring.is_empty());
        assert_eq!(b.trace_snapshot_rx().borrow().generation, None);
        b.note_trace_frame_bundle_offered(1);
        assert!(b.trace.ring.is_empty());
        assert!(take_frames(&mut b).is_empty());
    }

    #[tokio::test]
    async fn input_us_is_present_only_when_measured() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo_with_input_us(&mut b, 42, 0x1111, Some(25));
        finalize_echo(&mut b, 42);
        let entry = &b.trace.ring.as_slice()[0];
        assert_eq!(entry.record.frame_seq, 42);
        assert_eq!(entry.record.input_us, Some(25));

        push_echo_with_input_us(&mut b, 43, 0x2222, None);
        finalize_echo(&mut b, 43);
        let entry = &b.trace.ring.as_slice()[1];
        assert_eq!(entry.record.frame_seq, 43);
        assert_eq!(
            entry.record.input_us, None,
            "an unmeasured input_us is omitted, never zero-filled"
        );
    }

    struct NoopInjector;
    impl crate::transport::input_inject::InputInjector for NoopInjector {
        fn pointer_move(&self, _: i16, _: i16) {}
        fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
        fn wheel(&self, _: i16, _: i16) {}
        fn key(&self, _: u32, _: bool) {}
    }

    #[tokio::test]
    async fn input_branch_measures_input_us_while_trace_is_active() {
        use crate::transport::io_bridge::test_input;
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.host.input_injector = Some(Arc::new(NoopInjector));
        b.host.input_echo.set_enabled(true);
        b.dispatch_feedback_bytes(
            h,
            &test_input::input_bytes_at(test_input::InputEvent::KeyDown { keysym: 0x61 }, 0x7777),
        );
        b.queue_frame_info(55, 0x99, None, None);
        assert_eq!(
            b.trace
                .pending
                .get(&55)
                .expect("echoed frame has a pending trace")
                .record
                .input_echo,
            0x7777
        );
        assert!(
            b.trace.pending.get(&55).unwrap().record.input_us.is_some(),
            "INPUT handling duration is measured while trace is active"
        );
    }

    #[tokio::test]
    async fn a_trace_frame_with_no_stream_is_dropped_counted() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(15);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        // No capture hook and no quinn connection: write returns NoStream.
        b.hooks.test.stats_capture_for_test = None;
        push_echo(&mut b, 1, 1);
        finalize_echo(&mut b, 1);
        assert_eq!(b.trace.counters.records_recorded, 1);
        assert_eq!(b.trace.counters.records_sent, 0);
        assert_eq!(b.trace.counters.records_dropped_no_stream, 1);
    }

    struct NoopTraceBackend;

    impl FrameBackend for NoopTraceBackend {
        fn apply(&mut self, _control: Control) {}
        fn analyse(
            &mut self,
            _frame: &FrameSubmission,
            _escalation: &[u32],
            _want_diag: bool,
        ) -> Result<Analysed, AnalyseError> {
            // Give the worker stage a measurable cost for analyze_us.
            std::thread::sleep(std::time::Duration::from_millis(1));
            Ok(Analysed {
                dirty_tiles: vec![0],
                dirty_analysis: vec![None],
                ..Default::default()
            })
        }
        fn finish_tile(&mut self, _frame: &FrameSubmission, _req: &TileRequest<'_>) -> TileOut {
            TileOut {
                pixels: Ok(PixelSource::Frame),
                palrle: OwnedPalRle::default(),
                cdf53_dirty: Vec::new(),
                cdf53_escalation: Vec::new(),
                cdf53_fallback: Vec::new(),
                timings: TileTimings::default(),
            }
        }
        fn finish_discard(&mut self) {}
        fn encode_cdf53_tiles(&mut self, tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String> {
            std::thread::sleep(std::time::Duration::from_millis(2));
            Ok(tiles.iter().map(|t| Cdf53Encoded::of_tile(t)).collect())
        }
    }

    fn send_pending_bundles(b: &mut IoBridge) {
        b.drain_reliable_emitter(now_std());
        assert!(b.flush_bundles(), "premise: the test wire accepts");
    }

    /// Tile stages travel through the real frame hooks: `on_analysed` marks
    /// analyze, `on_tile_done`/`emit_tile_codec_frame` mark encode before
    /// dispatch, and the bundle seal/offer hooks fill pack/send/bundle_seq on
    /// the one finalized record. Echo stages are unchanged.
    #[tokio::test]
    async fn tile_stage_marks_populate_analyze_encode_pack_send() {
        use crate::tile::CodecState;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.set_frame_backend(Box::new(NoopTraceBackend));
        b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
        b.hooks.test.forced_raw_datagram_size_for_test = Some(1200);
        b.hooks.test.test_commit_dg_size = Some(1200);

        let seq = 42;
        let now_us = now_std().duration_since(b.epoch).as_micros() as u64;
        b.host.input_echo.set_enabled(true);
        b.host
            .input_echo
            .on_injected(0x1234_5678, now_us.saturating_sub(1000), Some(3));
        let frame = FrameSubmission {
            width: 128,
            height: 128,
            stride: 128 * 4,
            pixels: Vec::new().into(),
            dmabuf_fd: None,
            timestamp_us: 0x1122_3344,
            content: crate::frame_damage::Content::Pixels,
            damage: crate::frame_damage::FrameDamage::Unknown,
            capture_done_ns: 1_600_000,
            capture_start_ns: 1_000_000,
            input_echo: None,
        };
        b.start_analysis(frame, seq, 1200, Vec::new(), 100);
        let msg = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            b.frame_path
                .frame_pipeline
                .as_mut()
                .expect("worker pipeline")
                .rx
                .recv(),
        )
        .await
        .expect("worker answered")
        .expect("analysed reply");
        assert!(matches!(msg, FromWorker::Analysed { .. }));
        b.on_frame_worker_message(msg);
        assert!(
            b.trace.pending.is_empty(),
            "production order: FRAME_INFO (and the pending trace) starts at commit"
        );
        let inflight = b
            .frame_path
            .in_flight
            .take()
            .expect("on_analysed staged FinishingTile");

        b.tile.scheduler.resize(4, 4);
        b.tile.metrics_tracker.resize(4, 4);
        b.tile.metrics_tracker.get_mut(0, 0).codec_state = CodecState::H264 { frames_in_h264: 9 };
        // Continue from the real `FinishingTile` stage so the carried
        // StageTrace (gpu_us + classify_us) reaches the commit.
        assert!(matches!(
            inflight.stage,
            frame::InFlightStage::FinishingTile { .. }
        ));
        let out = TileOut {
            pixels: Ok(PixelSource::Frame),
            palrle: OwnedPalRle::default(),
            cdf53_dirty: Vec::new(),
            cdf53_escalation: Vec::new(),
            cdf53_fallback: vec![(
                (0, 0),
                Cdf53Encoded {
                    present_passes: 1,
                    passes: vec![(0, vec![7u8; 8])],
                },
            )],
            timings: TileTimings::default(),
        };
        b.on_tile_done(inflight, out, vec![0x40; 128 * 128 * 4].into(), 9_000);
        send_pending_bundles(&mut b);

        assert_eq!(b.trace.ring.len(), 1, "one finalized trace record");
        let r = &b.trace.ring.as_slice()[0].record;
        assert_eq!(r.frame_seq, seq);
        assert!(
            r.stages[0] > 0 && r.stages[1] > 0,
            "echo stages are present: {:?}",
            r.stages
        );
        assert_eq!(
            r.capture_done_us,
            Some(600),
            "capture interval rides from FrameMeta into the record"
        );
        let analyze_us = r.analyze_us.expect("analyze stage marked");
        assert!(
            analyze_us >= 1_000,
            "analyze_us carries the worker's GPU time across FRAME_INFO: {analyze_us}"
        );
        assert!(
            r.encode_us.expect("encode stage marked") >= 9_000,
            "encode includes the worker finish time"
        );
        assert!(r.pack_us.is_some(), "pack measured at the first seal");
        assert!(r.send_us.is_some(), "send measured at the first offer");
        assert!(r.bundle_seq.is_some(), "bundle_seq names the first bundle");
    }

    #[tokio::test]
    async fn fallback_encoding_is_timed_into_encode_before_encode_done() {
        use crate::tile::CodecState;
        use crate::transport::io_bridge::TileDispatchFrame;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.set_frame_backend(Box::new(NoopTraceBackend));
        b.tile.scheduler.resize(4, 4);
        b.tile.metrics_tracker.resize(4, 4);
        b.tile.metrics_tracker.get_mut(0, 0).codec_state = CodecState::PalRle { palette_id: 1 };
        push_echo(&mut b, 42, 0x42);
        let pixels = vec![0x40u8; 128 * 128 * 4];
        let grid = TileGrid::new(128, 128);
        let _ = b.dispatch_dirty_tiles_via_scheduler(
            &[(0, 0)],
            &grid,
            TileDispatchFrame {
                pixels: &pixels,
                stride: 128 * 4,
                seq: 42,
                trace_encode_frame: Some(42),
            },
            1200,
            SchedulerEmissionPolicy::GpuClassifierDriven,
            None,
        );
        let pending = b
            .trace
            .pending
            .get(&42)
            .expect("pending trace from the frame's FRAME_INFO");
        assert!(
            pending.record.encode_us.expect("fallback encode marked") >= 1_000,
            "fallback CDF 5/3 round trip belongs to encode_us: {:?}",
            pending.record.encode_us
        );
        assert_eq!(
            pending.record.pack_us, None,
            "pack is measured at the first bundle seal after encode-done"
        );
        assert!(pending.encode_done_us.is_some());
    }

    /// H.264 marks `encode_us` from the backend's `au.meta.encode_us` (not
    /// the worker total) and the pack/send window from controlled bridge
    /// clock advances between encode-done, seal and first offer.
    #[tokio::test(start_paused = true)]
    async fn h264_stage_marks_use_encoder_time_and_pack_send_window() {
        use crate::encoder::h264::backend::{AuMeta, EncodedAu};
        use crate::encoder::h264::refs::{FramePlan, Intent};
        use crate::encoder::h264::tracker::PicKind;
        use crate::transport::io_bridge::frame_backend::{CodedAu, H264Reply};
        use std::time::Duration;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.hooks.test.test_commit_dg_size = Some(1200);

        let seq = 42;
        push_echo(&mut b, seq, 0x5566_7788);
        let stages = b.trace.pending.get(&seq).unwrap().record.stages;
        let inflight = InFlight {
            seq,
            epoch: b.sessions.session_epoch,
            meta: frame::FrameMeta {
                width: 64,
                height: 64,
                stride: 64 * 4,
                timestamp_us: 0x1122_3344,
                capture_done_ns: 0,
                capture_start_ns: 0,
                input_echo: None,
                unchanged: false,
            },
            max_dg_size: 1200,
            stage: frame::InFlightStage::FinishingH264Planned {
                trace: frame::StageTrace {
                    pre_us: 100,
                    gpu_us: 7_000,
                    classify_us: 500,
                },
                plan: Box::new(FramePlan {
                    epoch: 0,
                    frame_seq: seq,
                    kind: PicKind::Idr,
                    idr_cause: None,
                    nal_ref_idc: 3,
                    frame_num: 0,
                    poc: 0,
                    target: None,
                    intent: Intent::Executed,
                    mark: None,
                    mark_target: false,
                    mmco: Vec::new(),
                    rplm: Vec::new(),
                }),
            },
        };
        let au = EncodedAu {
            payload: vec![7; 100],
            meta: AuMeta {
                idr: true,
                header: None,
                ref_seq: None,
                params: None,
                encode_us: 1_234,
            },
        };
        b.on_h264_planned_done(inflight, H264Reply::Coded(CodedAu(au, "test")), 9_000);

        let pending = b.trace.pending.get(&seq).expect("held until first offer");
        assert_eq!(
            pending.record.encode_us,
            Some(1_234),
            "H.264 encode stage is the backend encoder call, not worker_us"
        );
        assert_eq!(
            pending.record.analyze_us,
            Some(7_500),
            "analyze_us carries gpu+classify across FRAME_INFO"
        );

        tokio::time::advance(Duration::from_micros(2_500)).await;
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(seq, 1));
        tokio::time::advance(Duration::from_micros(400)).await;
        b.note_trace_frame_bundle_offered(1);

        assert_eq!(b.trace.ring.len(), 1);
        let r = &b.trace.ring.as_slice()[0].record;
        assert_eq!(r.encode_us, Some(1_234));
        assert_eq!(r.pack_us, Some(2_500));
        assert_eq!(r.send_us, Some(400));
        assert_eq!(r.bundle_seq, Some(1));
        assert_eq!(r.stages, stages, "echo stages are unchanged");
        assert_eq!(r.analyze_us, Some(7_500));
    }

    /// `capture_done_us` is only produced from a known positive producer
    /// interval, and a release with no measured analyze/encode marks leaves
    /// those fields absent rather than zero-filled.
    #[tokio::test(start_paused = true)]
    async fn capture_done_omitted_without_capture_start_and_fine_stages_absent_when_unmeasured() {
        use crate::transport::io_bridge::frame::frame_capture_done_us;

        let base = frame::FrameMeta {
            width: 64,
            height: 64,
            stride: 64 * 4,
            timestamp_us: 0,
            capture_done_ns: 2_000_000,
            capture_start_ns: 0,
            input_echo: None,
            unchanged: false,
        };
        assert_eq!(
            frame_capture_done_us(&base),
            None,
            "no producer capture start: capture_done_us is omitted"
        );
        let done_only = frame::FrameMeta {
            capture_start_ns: 1_000_000,
            capture_done_ns: 0,
            ..base
        };
        assert_eq!(frame_capture_done_us(&done_only), None);
        let inverted = frame::FrameMeta {
            capture_start_ns: 3_000_000,
            capture_done_ns: 2_000_000,
            ..base
        };
        assert_eq!(
            frame_capture_done_us(&inverted),
            None,
            "done before start is not a duration"
        );
        let measured = frame::FrameMeta {
            capture_start_ns: 1_000_000,
            capture_done_ns: 2_500_000,
            ..base
        };
        assert_eq!(frame_capture_done_us(&measured), Some(1_500));
        let huge = frame::FrameMeta {
            capture_start_ns: 0,
            capture_done_ns: 0,
            ..base
        };
        assert_eq!(frame_capture_done_us(&huge), None);
        // Saturates to u32::MAX rather than truncating a huge interval.
        let saturated = frame::FrameMeta {
            capture_start_ns: 1,
            capture_done_ns: 1 + u64::from(u32::MAX) * 1_000 + 2 * 1_000,
            ..base
        };
        assert_eq!(frame_capture_done_us(&saturated), Some(u32::MAX));

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        // `queue_frame_info` carries the measured capture_done_us into the
        // pending record, and finalizing without analyze/encode marks keeps
        // those fields None.
        b.host.input_echo.set_enabled(true);
        let now_us = now_std().duration_since(b.epoch).as_micros() as u64;
        b.host
            .input_echo
            .on_injected(0x2222, now_us.saturating_sub(1000), None);
        b.frame_path.capture_started_us = now_us.saturating_sub(100).max(1);
        b.queue_frame_info(77, 0x1122_3344, None, Some(50));
        assert_eq!(
            b.trace.pending.get(&77).unwrap().record.capture_done_us,
            Some(50)
        );
        b.mark_trace_encode_done(77);
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(77, 1));
        b.note_trace_frame_bundle_offered(1);

        let r = &b.trace.ring.as_slice()[0].record;
        assert_eq!(r.capture_done_us, Some(50));
        assert!(r.pack_us.is_some());
        assert!(r.send_us.is_some());
        assert_eq!(r.analyze_us, None);
        assert_eq!(r.encode_us, None);
        assert_eq!(r.input_us, None);
    }

    /// Diagnostics off: the trace hooks and the real frame/input/loss/FEC
    /// hooks they sit in create no pending/ring/event state, increment no
    /// counters, allocate no trace events/retry vectors, and read neither the
    /// trace clock nor the diagnostics monotonic clock. The test-only clock
    /// seams fail this test if an unguarded trace clock or `now_std` read is
    /// added to a trace hook.
    #[tokio::test(start_paused = true)]
    async fn trace_off_adds_no_stage_hooks_or_clock_reads() {
        use crate::transport::io_bridge::test_input::{InputEvent, input_bytes};
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use crate::transport::transmission_ledger::Transmission;
        use ghostframe_protocol::fec::repair_status::{DeclineReason, StatusRecord};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;

        let ticks = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&ticks);
        let diag = Diagnostics::with_monotonic_clock(move || tick.load(Ordering::Relaxed));
        let mut b = bridge_with(Some(diag));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);

        push_echo(&mut b, 42, 0x1234);
        assert!(b.trace.pending.is_empty(), "off: no pending trace");
        assert!(!b.trace_active_fast());

        // Every trace hook, and the clock seams around them: no clock read,
        // no trace clock seam read, no state.
        let before = ticks.load(Ordering::Relaxed);
        let before_std = now_std_read_count();
        b.note_trace_stage(42, TraceStageField::Analyze, 7_000);
        b.add_trace_stage(42, TraceStageField::Encode, 9_000);
        b.mark_trace_encode_done(42);
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(42, 1));
        b.note_trace_frame_bundle_dropped(1);
        b.note_trace_frame_bundle_offered(1);
        b.note_trace_loss(42, 1, 0);
        b.note_trace_retransmit(42, Some(1), 0);
        b.note_trace_fec_repair(42, 1, 4, 2, 0);
        b.note_trace_fec_recovered(42, 1);
        b.note_trace_fec_declined(42, 1, 4);
        b.note_trace_content_rejected(42, 1);
        b.note_trace_content_submitted(42, Content::Tile(EmitKey::new(42, 0, 0, 0)));
        b.note_trace_content_released(42, Content::Tile(EmitKey::new(42, 0, 0, 0)));
        b.note_trace_content_acked(42, Content::Tile(EmitKey::new(42, 0, 0, 0)), 1, false);
        assert_eq!(
            now_std_read_count(),
            before_std,
            "off-path trace hooks read no `now_std` clock"
        );

        // Real input hook: dispatch an INPUT event on the live connection.
        let c0 = now_std_read_count();
        b.dispatch_feedback_bytes(h, &input_bytes(InputEvent::PointerMove { x: 1, y: 2 }));
        let c1 = now_std_read_count();

        // Real frame hook: queue another frame's FRAME_INFO off path.
        b.queue_frame_info(43, 0x55, None, None);
        let c2 = now_std_read_count();

        // Real loss hook: a lost transmission whose content maps to a frame.
        let t0 = now_std();
        b.wire
            .reliable_emitter
            .rtt
            .on_sample(Duration::from_millis(40));
        let keys = [EmitKey::new(42, 0, 0, 0), EmitKey::new(42, 1, 0, 0)];
        for key in keys {
            b.wire.reliable_emitter.submit_one(
                key,
                bytes::Bytes::from(vec![0u8; 20]),
                t0,
                None,
                t0,
            );
        }
        let ems = b.wire.reliable_emitter.take_transmissions();
        let mut wses = Vec::new();
        for em in ems {
            b.loss.transmission_ledger.record(
                em.wire_seq,
                t0,
                Transmission {
                    emit_us: 0,
                    wire_bytes: em.wire_bytes,
                    records: smallvec::smallvec![(em.wire_seq, em.content)],
                    depart_us: None,
                    dep_idx: None,
                    info_at: Default::default(),
                },
            );
            b.loss.transmission_ledger.mark_departed(em.wire_seq, t0, 0);
            b.wire.reliable_emitter.on_departed(em.wire_seq, t0);
            wses.push(em.wire_seq);
        }
        let lost_at = t0 + Duration::from_millis(60);
        assert!(
            b.loss
                .transmission_ledger
                .resolve_at(wses[1], Some((lost_at, Duration::from_millis(40))))
                .is_some()
        );
        b.expire_transmissions(lost_at);
        let c3 = now_std_read_count();

        // Real FEC hooks: declined, recovered and content-rejected records.
        b.handle_status_record(StatusRecord::Declined {
            block_id: 5,
            reason: DeclineReason::Pruned,
            k: 4,
            missing: vec![],
        });
        b.handle_status_record(StatusRecord::Recovered(vec![wses[0]]));
        b.handle_status_record(StatusRecord::ContentRejected(vec![(wses[0], 0)]));
        let c4 = now_std_read_count();
        assert_eq!(
            c1 - c0,
            0,
            "off-path INPUT dispatch adds no clock read to its existing path"
        );
        assert_eq!(
            c2 - c1,
            1,
            "FRAME_INFO keeps only its existing single build clock read"
        );
        assert_eq!(
            c3 - c2,
            4,
            "loss path keeps only its existing clock reads, adding no trace clock read"
        );
        assert_eq!(
            c4 - c3,
            4,
            "FEC status hooks keep only their existing clock reads, adding no trace clock read"
        );

        tokio::time::advance(Duration::from_millis(1)).await;

        assert_eq!(
            ticks.load(Ordering::Relaxed),
            before,
            "off-path hooks read no diagnostics monotonic clock"
        );
        assert_eq!(
            b.trace.trace_clock_reads, 0,
            "off-path hooks read no trace clock"
        );
        assert!(b.trace.pending.is_empty());
        assert!(b.trace.active.is_empty());
        assert!(b.trace.ring.is_empty());
        assert!(b.trace.block_frames.is_empty());
        assert_eq!(b.trace.events_dropped, 0);
        assert_eq!(b.trace.counters, TraceCounters::default());
        assert!(take_frames(&mut b).is_empty());
    }

    fn decode_trace_event(frame: &(u8, Vec<u8>)) -> ServerTraceEvent {
        use ghostframe_protocol::trace::TraceEventWire;
        assert_eq!(frame.0, ghostframe_protocol::trace::SERVER_MSG_TRACE_EVENT);
        TraceEventWire::decode_payload(&frame.1)
            .expect("trace event payload decodes")
            .into_event()
            .expect("trace event has a kind")
    }

    #[tokio::test]
    async fn owner_receives_record_then_ack_loss_retransmit_and_fec_events_with_bounds() {
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use ghostframe_protocol::trace::{
            TRACE_FEC_TIME, TRACE_LOSS_TIME, TRACE_RETX_LOSS, TraceEventKind,
        };

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 42, 0x1234);
        finalize_echo(&mut b, 42);

        b.note_trace_content_acked(42, Content::Tile(EmitKey::new(42, 0, 0, 0)), 1, false);
        b.note_trace_loss(42, 5, TRACE_LOSS_TIME);
        b.note_trace_retransmit(42, Some(5), TRACE_RETX_LOSS);
        b.note_trace_fec_repair(42, 7, 4, 2, TRACE_FEC_TIME);
        b.note_trace_fec_recovered(42, 3);

        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 6, "record then five events");
        assert_eq!(
            frames[0].1.0,
            ghostframe_protocol::trace::SERVER_MSG_TRACE_RECORD
        );
        let kinds: Vec<TraceEventKind> = frames[1..]
            .iter()
            .map(|f| decode_trace_event(&f.1).kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                TraceEventKind::Ack,
                TraceEventKind::Loss,
                TraceEventKind::Retransmit,
                TraceEventKind::FecRepair,
                TraceEventKind::FecRecovered,
            ]
        );
        let ack = decode_trace_event(&frames[1].1);
        assert!(ack.complete && !ack.late);
        assert_eq!(ack.bundle_seq, Some(1));
        let loss = decode_trace_event(&frames[2].1);
        assert_eq!(loss.bundle_seq, Some(5));
        assert_eq!(loss.reason, Some(TRACE_LOSS_TIME));
        assert!(loss.offset_us > 0, "offset is from the frame anchor");
        let retx = decode_trace_event(&frames[3].1);
        assert_eq!(retx.bundle_seq, Some(5));
        assert_eq!(retx.reason, Some(TRACE_RETX_LOSS));
        let repair = decode_trace_event(&frames[4].1);
        assert_eq!(repair.block_id, Some(7));
        assert_eq!(repair.block_k, Some(4));
        assert_eq!(repair.block_r, Some(2));
        assert_eq!(repair.reason, Some(TRACE_FEC_TIME));
        let recov = decode_trace_event(&frames[5].1);
        assert_eq!(recov.bundle_seq, Some(3));
        let entry = &b.trace.ring.as_slice()[0];
        assert_eq!(entry.events.len(), 5);
        assert_eq!(entry.events[0].kind, TraceEventKind::Ack);

        // Bound another traced frame at 16 unique events and count the drop.
        push_echo(&mut b, 43, 0x2345);
        finalize_echo(&mut b, 43);
        let _ = take_frames(&mut b);
        for i in 0..20u32 {
            b.note_trace_loss(43, 100 + i, 0);
        }
        let entry43 = b
            .trace
            .ring
            .as_slice()
            .iter()
            .find(|e| e.record.frame_seq == 43)
            .expect("frame 43 recorded");
        assert_eq!(entry43.events.len(), 16);
        assert_eq!(b.trace.events_dropped, 4);
        b.publish_trace_snapshot();
        assert_eq!(
            b.trace_snapshot_rx().borrow().recent_trace_events_dropped,
            4
        );
    }

    #[tokio::test]
    async fn events_observed_while_record_pending_flush_after_record_in_order() {
        use ghostframe_protocol::trace::{TRACE_LOSS_PACKET, TraceEventKind};

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 44, 0x55);
        b.note_trace_loss(44, 9, TRACE_LOSS_PACKET);
        b.note_trace_fec_recovered(44, 8);
        assert_eq!(
            b.trace.pending.get(&44).unwrap().events.len(),
            2,
            "pending events are queued on the entry"
        );
        assert!(b.trace.ring.is_empty(), "no record pushed yet");
        assert!(take_frames(&mut b).is_empty(), "nothing on the wire yet");

        b.mark_trace_encode_done(44);
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(44, 1));
        b.note_trace_frame_bundle_offered(1);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 3);
        assert_eq!(
            frames[0].1.0,
            ghostframe_protocol::trace::SERVER_MSG_TRACE_RECORD
        );
        let e0 = decode_trace_event(&frames[1].1);
        let e1 = decode_trace_event(&frames[2].1);
        assert_eq!(e0.kind, TraceEventKind::Loss);
        assert_eq!(e0.bundle_seq, Some(9));
        assert_eq!(e0.reason, Some(TRACE_LOSS_PACKET));
        assert_eq!(e1.kind, TraceEventKind::FecRecovered);
        assert_eq!(e1.bundle_seq, Some(8));
        assert!(e0.offset_us > 0 && e1.offset_us >= e0.offset_us);
        let entry = &b.trace.ring.as_slice()[0];
        assert_eq!(
            entry.events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            vec![TraceEventKind::Loss, TraceEventKind::FecRecovered]
        );
    }

    #[tokio::test]
    async fn non_owner_or_demoted_connection_gets_no_events_and_tails_abort() {
        use ghostframe_protocol::trace::{TRACE_LOSS_PACKET, TraceEventKind};

        // Listed/tag/no-owner: no pending, active, ring or event wire frame.
        let mut listed = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut listed, h, false);
        push_echo(&mut listed, 50, 1);
        assert!(listed.trace.pending.is_empty());
        listed.note_trace_loss(50, 1, TRACE_LOSS_PACKET);
        listed.note_trace_fec_recovered(50, 1);
        assert!(listed.trace.active.is_empty());
        assert!(listed.trace.ring.is_empty());
        assert!(take_frames(&mut listed).is_empty());

        // A pending event and a partially written trace tail abort on demotion.
        let (mut b, _pair, h) = owner_trace_stream(capturing());
        push_echo(&mut b, 51, 0x77);
        b.note_trace_loss(51, 1, TRACE_LOSS_PACKET);
        assert_eq!(b.trace.pending.get(&51).unwrap().events.len(), 1);
        let event = TraceEventWire::from_event(
            51,
            &ServerTraceEvent {
                kind: TraceEventKind::Loss,
                bundle_seq: Some(1),
                reason: Some(TRACE_LOSS_PACKET),
                ..Default::default()
            },
        )
        .encode_frame();
        for i in 0..200_000usize {
            assert!(i < 199_999, "premise: the stream window fills");
            assert!(b.write_trace_counted(h, &event));
            if b.sessions.wt_sessions[&h].stats_tail_len() > 0 {
                break;
            }
        }
        assert!(b.sessions.wt_sessions[&h].stats_tail_is_trace());
        let dropped_before = b.trace.counters.records_dropped_blocked;
        b.set_owner_admitted(h, false);
        assert!(b.trace.pending.is_empty(), "pending/events dropped");
        assert!(b.trace.active.is_empty());
        assert_eq!(b.sessions.wt_sessions[&h].stats_tail_len(), 0);
        assert!(!b.sessions.wt_sessions[&h].stats_tail_is_trace());
        assert_eq!(b.trace.counters.records_dropped_blocked, dropped_before + 1);
        b.note_trace_loss(51, 2, TRACE_LOSS_PACKET);
        b.note_trace_fec_recovered(51, 2);
        assert!(b.trace.ring.is_empty());
        assert_eq!(
            b.sessions.wt_sessions[&h].stats_tail_len(),
            0,
            "no trace event may be written after demotion"
        );

        // A reused handle cannot inherit old trace event state.
        let mut reuse = bridge_with(Some(capturing()));
        let hr = ConnectionHandle(15);
        attach_owner(&mut reuse, hr, true);
        subscribe(&mut reuse, hr, true);
        push_echo(&mut reuse, 60, 3);
        reuse.note_trace_loss(60, 4, TRACE_LOSS_PACKET);
        reuse.forget_session(hr);
        assert!(reuse.trace.pending.is_empty());
        attach_owner(&mut reuse, hr, true);
        assert!(reuse.trace.pending.is_empty() && reuse.trace.active.is_empty());
        reuse.note_trace_loss(60, 4, TRACE_LOSS_PACKET);
        assert!(reuse.trace.ring.is_empty());
        assert!(take_frames(&mut reuse).is_empty());
    }

    #[tokio::test]
    async fn frame_ack_tracks_unique_content_and_emits_first_and_complete_events() {
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use ghostframe_protocol::trace::TraceEventKind;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 60, 0x10);
        finalize_echo(&mut b, 60);
        let _ = take_frames(&mut b);
        let c0 = Content::Tile(EmitKey::new(60, 0, 0, 0));
        let c1 = Content::Tile(EmitKey::new(60, 1, 0, 0));
        b.note_trace_content_submitted(60, c0);
        b.note_trace_content_submitted(60, c0);
        b.note_trace_content_submitted(60, c1);
        assert_eq!(
            b.trace.active.get(&60).unwrap().content.len(),
            2,
            "duplicate submits do not add keys"
        );
        b.note_trace_content_acked(60, c0, 1, false);
        b.note_trace_content_acked(60, c0, 1, false);
        b.note_trace_content_acked(60, c1, 2, true);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 2);
        let first = decode_trace_event(&frames[0].1);
        assert_eq!(first.kind, TraceEventKind::Ack);
        assert_eq!(first.bundle_seq, Some(1));
        assert!(!first.complete && !first.late);
        // A retransmission of an already acknowledged identifier is not new.
        b.note_trace_content_submitted(60, c0);
        assert_eq!(b.trace.active.get(&60).unwrap().content.len(), 0);
        let second = decode_trace_event(&frames[1].1);
        assert_eq!(second.kind, TraceEventKind::Ack);
        assert_eq!(second.bundle_seq, Some(2));
        assert!(second.complete && second.late);

        // One content acked in one step merges first and complete flags.
        push_echo(&mut b, 61, 0x11);
        finalize_echo(&mut b, 61);
        let _ = take_frames(&mut b);
        b.note_trace_content_acked(61, Content::Tile(EmitKey::new(61, 0, 0, 0)), 1, false);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        let merged = decode_trace_event(&frames[0].1);
        assert!(merged.complete && !merged.late);

        // Exact duplicate events coalesce; a different reason is a new event.
        b.note_trace_loss(61, 9, 0);
        b.note_trace_loss(61, 9, 0);
        b.note_trace_loss(61, 9, 1);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 2, "duplicate loss coalesced");
        assert_eq!(decode_trace_event(&frames[0].1).reason, Some(0));
        assert_eq!(decode_trace_event(&frames[1].1).reason, Some(1));
    }

    #[tokio::test]
    async fn reused_fec_block_id_drops_the_old_frame_association() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 76, 0x76);
        let mut source = fake_sealed_bundle_for(76, 1);
        source.block = Some((5, 0));
        b.note_trace_frame_bundle_sealed(&source);
        assert_eq!(b.trace.frames_for_block(5), vec![76]);

        // A new untraced block reuses block id 5: its source has no traced
        // frame, but the old association must still be cleared.
        let mut untraced = fake_sealed_bundle_for(999, 2);
        untraced.block = Some((5, 0));
        b.note_trace_frame_bundle_sealed(&untraced);
        assert!(
            b.trace.frames_for_block(5).is_empty(),
            "reused block id must not inherit the old frame association"
        );

        // A later traced source in the same reused block adds its frame.
        let mut traced = fake_sealed_bundle_for(76, 3);
        traced.block = Some((5, 1));
        b.note_trace_frame_bundle_sealed(&traced);
        assert_eq!(b.trace.frames_for_block(5), vec![76]);
    }

    #[tokio::test]
    async fn fec_repair_and_recovered_and_content_rejected_map_block_and_bundle_to_frame() {
        use crate::transport::reliable_emitter::EmitKey;
        use ghostframe_protocol::fec::repair_status::{DeclineReason, StatusRecord};
        use ghostframe_protocol::trace::{TRACE_FEC_KMAX, TraceEventKind};

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 75, 0x75);
        let mut source = fake_sealed_bundle_for(75, 1);
        source.block = Some((5, 0));
        b.note_trace_frame_bundle_sealed(&source);
        assert_eq!(b.trace.frames_for_block(5), vec![75]);
        b.mark_trace_encode_done(75);
        b.note_trace_frame_bundle_offered(1);
        let _ = take_frames(&mut b);

        b.note_trace_fec_repair(75, 5, 4, 2, TRACE_FEC_KMAX);
        b.note_trace_fec_recovered(75, 1);
        b.note_trace_content_rejected(75, 1);
        b.note_trace_fec_declined(75, 5, 4);
        let frames = take_frames(&mut b);
        let events: Vec<ServerTraceEvent> =
            frames.iter().map(|f| decode_trace_event(&f.1)).collect();
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            vec![
                TraceEventKind::FecRepair,
                TraceEventKind::FecRecovered,
                TraceEventKind::ContentRejected,
                TraceEventKind::FecDeclined,
            ]
        );
        assert_eq!(events[0].block_id, Some(5));
        assert_eq!(events[0].block_k, Some(4));
        assert_eq!(events[0].block_r, Some(2));
        assert_eq!(events[0].reason, Some(TRACE_FEC_KMAX));
        assert_eq!(events[1].bundle_seq, Some(1));
        assert_eq!(events[2].bundle_seq, Some(1));
        assert_eq!(events[3].block_id, Some(5));
        assert_eq!(events[3].block_k, Some(4));

        // RECOVERED and CONTENT_REJECTED hooks map ledger bundle contents to
        // the frame; DECLINED maps the block id to the traced frame.
        b.seed_transmission_for_test(91, EmitKey::new(75, 1, 0, 0));
        b.handle_status_record(StatusRecord::Recovered(vec![91]));
        b.seed_transmission_for_test(92, EmitKey::new(75, 2, 0, 0));
        b.handle_status_record(StatusRecord::ContentRejected(vec![(92, 0)]));
        let mut other_block = fake_sealed_bundle_for(75, 2);
        other_block.block = Some((6, 0));
        b.note_trace_frame_bundle_sealed(&other_block);
        b.handle_status_record(StatusRecord::Declined {
            block_id: 6,
            reason: DeclineReason::Pruned,
            k: 4,
            missing: vec![],
        });
        let frames = take_frames(&mut b);
        let kinds: Vec<TraceEventKind> = frames
            .iter()
            .map(|f| decode_trace_event(&f.1).kind)
            .collect();
        assert!(kinds.contains(&TraceEventKind::FecRecovered), "{kinds:?}");
        assert!(
            kinds.contains(&TraceEventKind::ContentRejected),
            "{kinds:?}"
        );
        assert!(kinds.contains(&TraceEventKind::FecDeclined), "{kinds:?}");
    }

    #[tokio::test]
    async fn hook_paths_attach_ack_loss_retransmit_and_fec_repair_events() {
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use crate::transport::transmission_ledger::Transmission;
        use ghostframe_protocol::fec::feedback::{BundleAck, BundleAckBatch};
        use ghostframe_protocol::trace::{TRACE_LOSS_TIME, TRACE_RETX_LOSS, TraceEventKind};

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
        b.hooks.test.forced_raw_datagram_size_for_test = Some(1200);
        b.set_fec_blocks_for_test(Some(crate::config::FecBlockParams {
            k_max: 4,
            t_ms: 5,
            r: 2,
        }));

        // Real ACK dispatch resolves seeded transmissions whose content maps
        // to the traced frame. Seal the first bundle with two tile records so
        // the content-submission wiring is exercised: the first ACK leaves the
        // second tile outstanding and only the second completes the frame.
        push_echo(&mut b, 80, 0x80);
        let mut source = fake_sealed_bundle_for(80, 1);
        let mut second = source.records[0].clone();
        second.wire_seq = 2;
        second.content = Content::Tile(EmitKey::new(80, 1, 0, 0));
        source.records.push(second);
        b.note_trace_frame_bundle_sealed(&source);
        b.note_trace_frame_bundle_offered(1);
        let _ = take_frames(&mut b);
        assert_eq!(
            b.trace.active.get(&80).unwrap().content.len(),
            2,
            "unit: sealing the bundle submitted both frame tiles"
        );
        b.seed_transmission_for_test(1, EmitKey::new(80, 0, 0, 0));
        b.seed_transmission_for_test(2, EmitKey::new(80, 1, 0, 0));
        let dg = BundleAckBatch {
            entries: vec![BundleAck {
                bundle_seq: 1,
                arrival_us: 1_000,
            }],
        }
        .encode();
        b.dispatch_inbound_datagram(h, &dg);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1, "first ack event");
        let ack = decode_trace_event(&frames[0].1);
        assert_eq!(ack.kind, TraceEventKind::Ack);
        assert!(!ack.complete, "second tile still outstanding");
        assert_eq!(ack.bundle_seq, Some(1));
        let dg = BundleAckBatch {
            entries: vec![BundleAck {
                bundle_seq: 2,
                arrival_us: 1_001,
            }],
        }
        .encode();
        b.dispatch_inbound_datagram(h, &dg);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1, "completing ack event");
        let ack = decode_trace_event(&frames[0].1);
        assert_eq!(ack.kind, TraceEventKind::Ack);
        assert!(ack.complete);
        assert_eq!(ack.bundle_seq, Some(2));

        // Loss verdict + queued retransmit emitted from the loss path hooks.
        push_echo(&mut b, 81, 0x81);
        finalize_echo(&mut b, 81);
        let _ = take_frames(&mut b);
        b.note_trace_content_submitted(81, Content::Tile(EmitKey::new(81, 1, 0, 0)));
        let t0 = now_std();
        b.wire
            .reliable_emitter
            .rtt
            .on_sample(std::time::Duration::from_millis(40));
        let keys = [EmitKey::new(81, 0, 0, 0), EmitKey::new(81, 1, 0, 0)];
        for key in keys {
            b.wire.reliable_emitter.submit_one(
                key,
                bytes::Bytes::from(vec![0u8; 20]),
                t0,
                None,
                t0,
            );
        }
        let ems = b.wire.reliable_emitter.take_transmissions();
        let mut wses = Vec::new();
        for em in ems {
            b.loss.transmission_ledger.record(
                em.wire_seq,
                t0,
                Transmission {
                    emit_us: 0,
                    wire_bytes: em.wire_bytes,
                    records: smallvec::smallvec![(em.wire_seq, em.content)],
                    depart_us: None,
                    dep_idx: None,
                    info_at: Default::default(),
                },
            );
            b.loss.transmission_ledger.mark_departed(em.wire_seq, t0, 0);
            b.wire.reliable_emitter.on_departed(em.wire_seq, t0);
            wses.push(em.wire_seq);
        }
        assert_eq!(wses.len(), 2);
        let at = t0 + std::time::Duration::from_millis(60);
        assert!(
            b.loss
                .transmission_ledger
                .resolve_at(wses[1], Some((at, std::time::Duration::from_millis(40))))
                .is_some()
        );
        b.expire_transmissions(at);
        let frames = take_frames(&mut b);
        let events: Vec<ServerTraceEvent> =
            frames.iter().map(|f| decode_trace_event(&f.1)).collect();
        let loss = events
            .iter()
            .find(|e| e.kind == TraceEventKind::Loss)
            .expect("loss event");
        assert_eq!(loss.bundle_seq, Some(wses[0]));
        assert_eq!(loss.reason, Some(TRACE_LOSS_TIME));
        let retx = events
            .iter()
            .find(|e| e.kind == TraceEventKind::Retransmit)
            .expect("retransmit event");
        assert_eq!(retx.bundle_seq, Some(wses[0]));
        assert_eq!(retx.reason, Some(TRACE_RETX_LOSS));

        // A real closed block with queued repairs emits FEC_REPAIR mapped
        // through the source bundle's block id.
        push_echo(&mut b, 90, 0x90);
        let rec = TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass: 0,
            frame_seq: 90,
            tile_x: 1,
            tile_y: 2,
            generation: 0,
            payload: &[0u8; 8],
        }
        .encode();
        let now = now_std();
        b.wire.reliable_emitter.submit_one(
            EmitKey::new(90, 1, 2, 0),
            bytes::Bytes::from(rec),
            now,
            None,
            now,
        );
        b.drain_reliable_emitter(now);
        b.close_block_on_empty();
        b.service_pending_repairs();
        let frames = take_frames(&mut b);
        let events: Vec<ServerTraceEvent> = frames
            .iter()
            .filter(|f| f.1.0 == ghostframe_protocol::trace::SERVER_MSG_TRACE_EVENT)
            .map(|f| decode_trace_event(&f.1))
            .collect();
        let kinds: Vec<TraceEventKind> = events.iter().map(|e| e.kind).collect();
        assert!(
            kinds.contains(&TraceEventKind::FecRepair),
            "closed block repairs emit FEC_REPAIR: {kinds:?}"
        );
        let repair = events
            .iter()
            .find(|e| e.kind == TraceEventKind::FecRepair)
            .expect("repair event");
        assert_eq!(repair.block_r, Some(2));
    }

    #[tokio::test]
    async fn ack_completion_rearms_when_new_content_is_submitted_after_completion() {
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use ghostframe_protocol::trace::TraceEventKind;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);

        // Content added after a first non-complete ACK waits for the updated
        // set to empty: first ack (c0->c1 left), add c2, ack c1, ack c2.
        push_echo(&mut b, 62, 0x62);
        finalize_echo(&mut b, 62);
        let _ = take_frames(&mut b);
        let c0 = Content::Tile(EmitKey::new(62, 0, 0, 0));
        let c1 = Content::Tile(EmitKey::new(62, 1, 0, 0));
        let c2 = Content::Tile(EmitKey::new(62, 2, 0, 0));
        b.note_trace_content_submitted(62, c0);
        b.note_trace_content_submitted(62, c1);
        b.note_trace_content_acked(62, c0, 1, false);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        let first = decode_trace_event(&frames[0].1);
        assert_eq!(first.kind, TraceEventKind::Ack);
        assert!(!first.complete);
        b.note_trace_content_submitted(62, c2);
        b.note_trace_content_acked(62, c1, 2, false);
        assert!(
            take_frames(&mut b).is_empty(),
            "completion waits while newly added content is outstanding"
        );
        b.note_trace_content_acked(62, c2, 3, false);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1, "final completion event");
        let last = decode_trace_event(&frames[0].1);
        assert_eq!(last.kind, TraceEventKind::Ack);
        assert!(last.complete);
        assert_eq!(last.bundle_seq, Some(3));
        assert_eq!(
            b.trace
                .ring
                .as_slice()
                .iter()
                .find(|e| e.record.frame_seq == 62)
                .unwrap()
                .events
                .len(),
            2,
            "first plus final completion"
        );

        // Content added after a merged complete ACK re-arms completion rather
        // than being suppressed by ack_complete_emitted.
        push_echo(&mut b, 63, 0x63);
        finalize_echo(&mut b, 63);
        let _ = take_frames(&mut b);
        let d0 = Content::Tile(EmitKey::new(63, 0, 0, 0));
        let d1 = Content::Tile(EmitKey::new(63, 1, 0, 0));
        b.note_trace_content_submitted(63, d0);
        b.note_trace_content_acked(63, d0, 1, false);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1);
        assert!(decode_trace_event(&frames[0].1).complete);
        b.note_trace_content_submitted(63, d1);
        assert_eq!(
            b.trace.active.get(&63).unwrap().content.len(),
            1,
            "new content after a completion reopens the outstanding set"
        );
        b.note_trace_content_acked(63, d1, 2, false);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1, "final completion emitted, not suppressed");
        let final_ack = decode_trace_event(&frames[0].1);
        assert_eq!(final_ack.kind, TraceEventKind::Ack);
        assert!(final_ack.complete);
        assert_eq!(final_ack.bundle_seq, Some(2));

        // A retransmission of already-completed content neither reopens the
        // set nor emits another ACK.
        b.note_trace_content_submitted(63, d0);
        assert!(b.trace.active.get(&63).unwrap().content.is_empty());
        b.note_trace_content_acked(63, d0, 3, false);
        assert!(take_frames(&mut b).is_empty());
        assert_eq!(
            b.trace
                .ring
                .as_slice()
                .iter()
                .find(|e| e.record.frame_seq == 63)
                .unwrap()
                .events
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn fec_handoff_retransmit_event_maps_content_to_frame() {
        use crate::transport::fec_tx::block_table::Action;
        use crate::transport::reliable_emitter::{Content, EmitKey};
        use ghostframe_protocol::trace::{TRACE_RETX_HANDOFF, TraceEventKind};

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        push_echo(&mut b, 82, 0x82);
        finalize_echo(&mut b, 82);
        let _ = take_frames(&mut b);
        let key = EmitKey::new(82, 3, 4, 0);
        let now = now_std();
        b.wire
            .reliable_emitter
            .submit_one(key, bytes::Bytes::from(vec![0u8; 20]), now, None, now);
        let ws = b
            .wire
            .reliable_emitter
            .take_transmissions()
            .first()
            .expect("submitted transmission")
            .wire_seq;
        let source_bundle = 77;
        assert_ne!(source_bundle, ws, "record id differs from source bundle id");
        b.execute_block_actions(vec![Action::HandOffTile {
            block_id: 3,
            records: vec![(ws, Content::Tile(key))],
            bundle_seqs: vec![source_bundle],
        }]);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 1, "handoff retransmit event");
        let ev = decode_trace_event(&frames[0].1);
        assert_eq!(ev.kind, TraceEventKind::Retransmit);
        assert_eq!(
            ev.bundle_seq,
            Some(source_bundle),
            "handoff exports the source bundle id, not the record wire_seq"
        );
        assert_eq!(ev.reason, Some(TRACE_RETX_HANDOFF));
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_clock_wrap_does_not_saturate_pack_send_or_event_offsets() {
        use std::time::Duration;

        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(7);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        // Put the bridge clock 1 ms below the u32 microsecond wrap, so every
        // measured interval below crosses 2^32 us.
        let near_wrap = u64::from(u32::MAX) - 1_000;
        let now = now_std();
        b.epoch = now
            .checked_sub(Duration::from_micros(near_wrap))
            .expect("instant can represent the bridge epoch");
        push_echo(&mut b, 42, 0x1234);
        b.mark_trace_encode_done(42);
        tokio::time::advance(Duration::from_micros(2_000)).await;
        b.note_trace_frame_bundle_sealed(&fake_sealed_bundle_for(42, 1));
        tokio::time::advance(Duration::from_micros(500)).await;
        b.note_trace_frame_bundle_offered(1);
        b.note_trace_loss(42, 9, 0);
        let frames = take_frames(&mut b);
        assert_eq!(frames.len(), 2, "record then event");
        let record = TraceRecordWire::decode_payload(&frames[0].1.1)
            .expect("trace payload decodes")
            .into_record();
        assert_eq!(record.pack_us, Some(2_000), "pack spans the u32 wrap");
        assert_eq!(record.send_us, Some(500), "send is measured after the wrap");
        let event = decode_trace_event(&frames[1].1);
        assert_eq!(event.kind, ghostframe_protocol::trace::TraceEventKind::Loss);
        assert_eq!(
            event.offset_us, 2_600,
            "event offset is wrapping elapsed time since capture start"
        );
    }
}
