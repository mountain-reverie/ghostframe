// SPDX-License-Identifier: AGPL-3.0-or-later
//! The wire-facing emission tail: turning scheduled tile work into datagrams
//! on every connected session.
//!
//! Owns, as logic over `IoBridge` fields that stay in `io_bridge.rs`:
//! - `send_to_all_sessions`, the single fan-out point to the live WebTransport
//!   sessions, and `drain_reliable_emitter`, which feeds the reliable
//!   emitter's queue into it through the admission gate;
//! - `drain_scheduler_into_quinn` and `dispatch_dirty_tiles_via_scheduler`,
//!   which feed scheduler output through the emitter;
//! - `emit_frame_dimensions` and `compute_max_datagram_size`;
//!
//! (`apply_injected_frame`, the browserless harness' stand-in for capture,
//! lives in `harness.rs`.)
#![cfg_attr(not(test), warn(clippy::cast_possible_truncation))]

use super::*;

/// The tile codec path: the work scheduler, the per-tile metrics, the palette table and fragment coverage.
pub(super) struct TileTx {
    /// Per-tile metrics fed to the classifier each frame.
    pub(super) metrics_tracker: crate::tile::MetricsTracker,
    /// Round-robin tile-work scheduler shared by both CPU and GPU emission paths.
    pub(super) scheduler: crate::transport::scheduler::Scheduler,
    /// Ticks since startup, for `STUCK_SWEEP_EVERY_TICKS`.
    pub(super) stuck_sweep_counter: u32,
    /// Persistent palette table for PalRLE codec emission. Flat server-wide
    /// state, which is sound because a session has a single client.
    pub(super) palette_table: crate::encoder::pal_rle::PaletteTable,
    /// Per-tile-pass coverage map: (frame_seq, tile_x, tile_y, pass_idx) ->
    /// tile metadata for a work item. Populated at emit time; consumed by
    /// dispatch_ack_datagram on incoming ACKs. LRU-bounded by
    /// FRAGMENT_COVERAGE_CAPACITY. Retention is until-ACKed-or-evicted,
    /// which can be longer than the emitter's cache entry for the same key: see
    /// the `fragment_coverage` module doc for the five cases.
    pub(super) fragment_coverage: crate::transport::fragment_coverage::FragmentCoverageMap,
    /// Frame identity from the most recent `drain_scheduler_into_quinn`
    /// call, from any caller. Never cleared once set — it exists purely
    /// so the probe-window-open drain
    /// (see `open_probe_window_for_burst`) has a valid `seq` /
    /// `max_frag` to tag its records with. `None` until
    /// the bridge's first drain; a probe window that opens before then
    /// (e.g. racing session start) has nothing valid to stamp and skips
    /// the immediate drain rather than fabricate a seq — see that
    /// method's doc comment.
    pub(super) last_drain_frame_context: Option<DrainFrameContext>,
}

impl IoBridge {
    /// Put what the reliable emitter has queued on the
    /// wire, through the admission gate: a datagram goes only while quinn's
    /// FIFO holds less than `D_target` and the bucket can afford its wire
    /// bytes. The first one that cannot go is put back at
    /// the head, untouched, and the drain stops; it is sent by a later pass.
    /// No borrow of the emitter is held across a send: the emission is taken
    /// out first and its outcome handed back afterwards.
    ///
    /// Without a live session, or before the first admission pass has set the
    /// gate, nothing is held back: a bridge driven directly sends as it
    /// always did.
    pub(super) fn drain_reliable_emitter(&mut self, now: std::time::Instant) -> pacing::Stop {
        use crate::transport::admission::{Admit, AdmitClass, admit_one};
        use crate::transport::reliable_emitter::emission_queue::Emission;
        // The largest datagram quinn takes now. It is not the size the
        // queued datagrams were built for: it can fall after they were (see
        // `retire_oversize`), and nothing inside a datagram can be refitted.
        let fit_limit = self.live_max_dg().map(|max_dg| self.inner_limit(max_dg));
        #[cfg(test)]
        let fit_limit = self.hooks.test.forced_datagram_limit_for_test.or(fit_limit);
        // A sealed bundle quinn refused stands in front of everything: no
        // record is taken from the queue until it is accepted (nothing is
        // admitted into a full send buffer, and nothing is sent out of order).
        if !self.wire.pending_bundles.is_empty() && !self.drive_pending_bundles() {
            return pacing::Stop::Rejected;
        }
        // Repairs that could not go when their block closed go before any
        // new record.
        let repairs = self.service_pending_repairs();
        if repairs != pacing::Stop::Empty {
            return repairs;
        }
        while let Some(emission) = self.wire.reliable_emitter.next_emission() {
            let Emission::Source(bytes, class, _) = &emission;
            let (bytes, class) = (bytes.clone(), *class);
            if fit_limit.is_some_and(|limit| bytes.len() > limit) {
                self.retire_oversize(&emission, now);
                continue;
            }
            let mut charged = 0usize;
            if let Some(gate) = self.rate.gate
                && let Some(depth) = self.live_fifo_depth()
            {
                let depth = depth + self.unsent_bundle_bytes();
                // A record costs its length prefix here; the frame header
                // and the QUIC framing are charged once per bundle
                // (`note_bundle_enqueued`).
                let wire = bytes.len() + ghostframe_protocol::fec::frame::FEC_RECORD_LEN_PREFIX;
                let admit_class = match class {
                    WireClass::NackRepair => AdmitClass::NackRepair,
                    WireClass::LossRetransmit => AdmitClass::Retransmit,
                    WireClass::Refinement => AdmitClass::Refinement,
                    // First sends and the scheduler's own retry are the
                    // scheduler's critical tier as far as the bucket is
                    // concerned, and so are the H.264 fragments; control
                    // datagrams never come through the emitter.
                    WireClass::Critical
                    | WireClass::SchedulerRetry
                    | WireClass::H264
                    | WireClass::Repair
                    | WireClass::Control => AdmitClass::Critical,
                };
                match admit_one(
                    &mut self.rate.admission,
                    admit_class,
                    wire,
                    depth,
                    gate.d_target,
                ) {
                    Admit::Go => {
                        charged = wire;
                        self.telemetry.instr.admission.charged_bytes += wire as u64;
                    }
                    Admit::Depth => {
                        self.wire.reliable_emitter.hold_emission(emission);
                        return pacing::Stop::Depth;
                    }
                    Admit::Tokens => {
                        self.wire.reliable_emitter.hold_emission(emission);
                        return pacing::Stop::Tokens;
                    }
                }
            }
            let outcome = self.send_counted(&bytes, class, Some(emission.record_id()));
            if matches!(
                outcome,
                crate::transport::reliable_emitter::traits::SendOutcome::Rejected
            ) && charged > 0
            {
                // Refused by quinn: nothing was sent, so nothing is owed.
                self.rate.admission.refund(charged);
                self.telemetry.instr.admission.charged_bytes -= charged as u64;
            }
            if !self
                .wire
                .reliable_emitter
                .settle_emission(emission, outcome)
            {
                return pacing::Stop::Rejected;
            }
            // The record is in a bundle that quinn just refused: stop before
            // offering the next one rather than after.
            if !self.wire.pending_bundles.is_empty() {
                return pacing::Stop::Rejected;
            }
        }
        pacing::Stop::Empty
    }

    /// A queued datagram is larger than the connection now takes, because the
    /// path MTU fell after it was built (discovery raised it, then quinn's
    /// black-hole detector put it back to the floor). Sending it is refused
    /// as `TooLarge` every time, and a refusal puts it back at the head of
    /// the queue, so one such datagram stops the drain for good and every
    /// resend of a stored one repeats the refusal. It is retired instead:
    /// never offered to quinn, forgotten in the ledger (it never departed, so
    /// no verdict and no loss signal), and its owner told, because what the
    /// datagram carried is not delivered by any other means:
    ///
    /// - a tile pass: the tile's cache entries go and the next capture is
    ///   made whole, so the tile is encoded again at the size that fits;
    /// - an H.264 fragment: the frame cannot complete, nor can the fragments
    ///   cached for the loss path, which are all the old size. Its cache
    ///   entry goes and an IDR cut for the current size is requested
    ///   ([`IdrCause::MtuShrink`]); it supersedes every older frame, queued
    ///   or cached, and replaces the hold on the IDR that cannot complete.
    ///   On an acked-reference session the manager is told instead
    ///   (`h264_refs_oversize`): a recovery from its anchor, or, for the IDR in
    ///   flight, the IDR sent again at the new size;
    /// - probe padding: owes the client nothing, dropped;
    fn retire_oversize(
        &mut self,
        emission: &crate::transport::reliable_emitter::emission_queue::Emission,
        now: std::time::Instant,
    ) {
        use crate::transport::reliable_emitter::Content;
        // The ledger must hold what the emitter has reported before it can
        // forget any of it.
        self.record_emitted_transmissions(now);
        let tx = self.take_undeparted_record(emission.record_id());
        let tracked = tx.is_some();
        // A record evicted by the ledger's cap (or never made) does not make
        // the datagram anonymous: its header says what it is.
        let contents: Vec<Option<Content>> = match tx {
            Some(t) => t.records().map(|(_, c)| Some(c)).collect(),
            None => vec![Self::content_of_untracked(emission)],
        };
        self.retire_oversize_contents(contents, tracked, now);
    }

    /// What retiring an oversize datagram does for each thing it carried: a
    /// tile is re-encoded fresh, an H.264 fragment is removed and its frame
    /// treated as lost (`h264_refs_oversize`), padding is dropped. `tracked`:
    /// the ledger held the transmission, so each H.264 record is counted
    /// `tx_forgotten`. Shared by a datagram retired from the emission queue
    /// and a sealed bundle the path no longer carries.
    pub(super) fn retire_oversize_contents(
        &mut self,
        contents: Vec<Option<crate::transport::reliable_emitter::Content>>,
        tracked: bool,
        now: std::time::Instant,
    ) {
        use crate::transport::reliable_emitter::Content;
        let mut retired_frames: smallvec::SmallVec<[u32; 4]> = smallvec::SmallVec::new();
        for content in contents {
            match content {
                Some(Content::Tile(key)) => {
                    self.h264.stats.oversize_tile += 1;
                    // Pairs the emitter's cache with the CDF 5/3 coverage.
                    self.cancel_in_flight_for_tile(key.tile_x, key.tile_y);
                    self.ensure_baseline_invalidated();
                    // The whole baseline is gone: the repaint is not demand.
                    let now_us = crate::narrow::us(now.duration_since(self.epoch));
                    self.mode.classifier.note_repaint(now_us);
                }
                Some(Content::H264Frag {
                    frame_seq,
                    frag_idx,
                }) => {
                    // The ledger identity counts H.264 fragments only.
                    if tracked {
                        self.h264.stats.tx_forgotten += 1;
                    }
                    self.h264.stats.oversize_h264 += 1;
                    self.wire.reliable_emitter.h264.remove(frame_seq, frag_idx);
                    // The frame is lost as far as the manager is concerned,
                    // and it picks the recovery; once per frame.
                    if self.h264_refs_live() && !retired_frames.contains(&frame_seq) {
                        retired_frames.push(frame_seq);
                        self.h264_refs_oversize(frame_seq, now);
                    }
                }
                Some(Content::Pad(ws)) => {
                    self.h264.stats.oversize_pad += 1;
                    self.wire.reliable_emitter.pads.remove(ws);
                }
                None => self.h264.stats.oversize_untracked += 1,
            }
        }
    }

    /// What a queued datagram with no ledger record carries, read from its
    /// own header: an H.264 frame fragment (or its resend) or probe padding.
    /// `None` for tile passes (their key is not in the datagram) and anything
    /// else.
    fn content_of_untracked(
        emission: &crate::transport::reliable_emitter::emission_queue::Emission,
    ) -> Option<crate::transport::reliable_emitter::Content> {
        use crate::transport::reliable_emitter::emission_queue::Emission;
        let Emission::Source(bytes, class, _) = emission;
        Self::content_of_datagram(bytes, *class, emission.record_id())
    }

    /// [`Self::content_of_untracked`] for a datagram already in hand.
    pub(super) fn content_of_datagram(
        bytes: &[u8],
        class: WireClass,
        record_id: u32,
    ) -> Option<crate::transport::reliable_emitter::Content> {
        use crate::transport::protocol::FRAME_FLAG_PAD;
        use crate::transport::reliable_emitter::Content;
        use ghostframe_protocol::record::{Record, parse_record};
        if !matches!(class, WireClass::H264 | WireClass::LossRetransmit) {
            return None;
        }
        // An H264_FRAGMENT record says what it is; anything else is not named
        // by its bytes (a tile pass carries no key a ledger could use here).
        let Ok(Record::H264Fragment(f)) = parse_record(bytes) else {
            return None;
        };
        if f.flags & FRAME_FLAG_PAD != 0 {
            // The pad's identity is its record id, which the bytes do not hold.
            return Some(Content::Pad(record_id));
        }
        Some(Content::H264Frag {
            frame_seq: f.frame_seq,
            frag_idx: f.frag_idx,
        })
    }

    /// Give back what superseded PalRle work was holding on its palette.
    ///
    /// Every superseded item gives back the palette reference palette allocation took.
    /// Only a *bundled* one raised `in_flight_carrying`, so only it lowers it.
    /// The emissions in flight are still acknowledged later, and that
    /// acknowledgement would give the same count and reference back again, so
    /// the tile's PalRle coverage is settled here: a double release drives
    /// the count below the number of bundled emissions really outstanding.
    pub(super) fn settle_superseded_palettes(
        &mut self,
        tile_x: u8,
        tile_y: u8,
        superseded: &[crate::transport::scheduler::ResolvedTileWork],
    ) {
        let mut any_palette = false;
        for s in superseded {
            let Some(pid) = s.palette_id else { continue };
            let pid_usize = pid as usize;
            any_palette = true;
            if s.palette_bundled {
                let cnt = self.tile.palette_table.in_flight_carrying[pid_usize];
                self.tile.palette_table.in_flight_carrying[pid_usize] = cnt.saturating_sub(1);
            }
            // Release the acquire from palette allocation. Supersession means the tile
            // work is dropped without ever being ACKed.
            if self.tile.palette_table.ref_count[pid_usize] > 0 {
                self.tile.palette_table.release(pid);
            }
        }
        if any_palette {
            self.tile
                .fragment_coverage
                .unbundle_palrle_for_tile(tile_x, tile_y);
        }
    }

    /// The live connection's raw QUIC `datagrams().max_size()`, before any
    /// overhead is subtracted. `None` with no live send handle, no such
    /// connection, or datagrams unsupported. Pure lookup: callers keep their
    /// own side effects and arithmetic.
    pub(super) fn live_max_datagram_size_raw(&mut self) -> Option<usize> {
        #[cfg(test)]
        if let Some(raw) = self.hooks.test.forced_raw_datagram_size_for_test {
            return Some(raw);
        }
        let handle = self.live_send_handle()?;
        let conn = self.server.connections.get_mut(&handle)?;
        conn.datagrams().max_size()
    }

    /// Compute the maximum datagram size from the smallest connected session.
    ///
    /// Side effect: calls `refresh_connected_session_count` so the capture
    /// gate's atomic stays current per frame.
    pub(super) fn compute_max_datagram_size(&mut self) -> Option<usize> {
        self.refresh_connected_session_count();
        let min_size = self
            .live_max_datagram_size_raw()
            .map(|sz| self.inner_limit(sz.saturating_sub(Self::WT_VARINT_OVERHEAD)));
        let out = min_size.filter(|&sz| sz > 0);
        // Cached so `tick_budget_floor` can size itself in datagrams from
        // `&self`. Calling `compute_max_datagram_size` there instead would
        // re-run `refresh_connected_session_count` a second time per tick.
        self.wire.last_max_datagram_size = out;
        out
    }

    /// Send a datagram to all connected WebTransport sessions.
    ///
    /// `class` says what the datagram is for; it only labels the bytes in the
    /// offered-load accounting.
    pub(super) fn send_to_all_sessions(
        &mut self,
        dg: &[u8],
        class: WireClass,
    ) -> crate::transport::reliable_emitter::traits::SendOutcome {
        self.send_counted(dg, class, None)
    }

    /// [`Self::send_to_all_sessions`] for a datagram of `class`: a record
    /// goes into the packer, a control datagram leaves as a lone PLAIN frame.
    ///
    /// `wire_seq` names the transmission the datagram carries, when it is one
    /// the ledger tracks; it ties the datagram's departure from quinn's FIFO
    /// to that transmission's departure index in the ledger and the probe
    /// timer's newest departure.
    fn send_counted(
        &mut self,
        dg: &[u8],
        class: WireClass,
        wire_seq: Option<u32>,
    ) -> crate::transport::reliable_emitter::traits::SendOutcome {
        #[cfg(test)]
        {
            self.hooks.test.sent_log_for_test.push(dg.to_vec());
            self.hooks.test.sent_ids_for_test.push(wire_seq);
        }
        // The bandwidth cap models the link, so it runs on sealed bundles
        // (`bundle_tx`); the two hooks below model content loss and stay per
        // record, before packing.
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some(inj) = self.hooks.loss.outbound_loss.as_mut()
            && inj.should_drop(dg)
        {
            self.consumed_before_wire(wire_seq, dg.len());
            return crate::transport::reliable_emitter::traits::SendOutcome::Sent;
            // injected loss: consumed, see above
        }
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some(plan) = self.hooks.loss.drop_plan.as_ref()
            && plan
                .lock()
                .expect("drop_plan mutex poisoned")
                .should_drop(dg)
        {
            self.consumed_before_wire(wire_seq, dg.len());
            return crate::transport::reliable_emitter::traits::SendOutcome::Sent;
            // injected drop: consumed, see above
        }
        self.send_counted_framed(dg, class, wire_seq)
    }

    /// Emit the frame-dimensions datagram on the first frame of each session and
    /// whenever dimensions change, retransmitting `FRAME_DIMENSIONS_RETRANSMITS`
    /// additional times to absorb datagram loss. Called by both
    /// `process_frame_cpu` and `process_frame_gpu`.
    pub(super) fn emit_frame_dimensions(&mut self, seq: u32, width: u32, height: u32) {
        let dims_changed = self.sessions.last_emitted_dimensions != Some((width, height));
        if dims_changed {
            self.sessions.dimensions_retransmits_left = FRAME_DIMENSIONS_RETRANSMITS;
            self.sessions.last_emitted_dimensions = Some((width, height));
        }
        if self.sessions.dimensions_retransmits_left > 0 {
            // Not behind the depth gate, like the eviction notice: ~20 bytes
            // that the client cannot do without (it refuses tiles larger than
            // the dimensions it knows). This runs once per frame, before the
            // admission pass, and in a cwnd-limited steady state the FIFO
            // stands at `D_target` whenever a frame arrives, so a gated send
            // would starve for as long as the link stays saturated while
            // tiles were admitted regardless. It is soft-charged to the
            // bucket (`note_bundle_enqueued`), so the classes that can wait pay.
            let dg = ghostframe_protocol::record::build_frame_dimensions_record(seq, width, height);
            self.send_to_all_sessions(&dg, WireClass::Control);
            self.sessions.dimensions_retransmits_left -= 1;
        }
    }

    /// Send `tiles` as CDF 5/3: encode them on the GPU in one round
    /// trip and commit each through the same path the
    /// frame's own Cdf53 tiles take. See the caller for which tiles come here.
    ///
    /// Software encoding is not a runtime option. With no GPU processor
    /// (which the GPU policy cannot reach in production) the tiles are left
    /// uncommitted and an error is logged; unit-test builds use the CPU
    /// encoder as scaffolding so the routing can be tested without a GPU.
    ///
    /// An empty `pixels` is a frame whose pixels were left on the GPU
    /// (`PixelSource::Gpu`): the worker encodes the tiles from its own image
    /// of the frame, by coordinate.
    fn commit_cdf53_fallback(
        &mut self,
        tiles: &[(u32, u32)],
        grid: &TileGrid,
        pixels: &[u8],
        stride: u32,
    ) -> Vec<(u32, u32)> {
        // Tiles the frame worker already encoded in the frame's
        // own finish; the rest (a PalRle tile that lost its palette at commit)
        // still need the GPU, which is a round trip to the worker.
        let mut encoded: HashMap<(u32, u32), Cdf53Encoded> = HashMap::new();
        let mut missing: Vec<(u32, u32)> = Vec::new();
        for &xy in tiles {
            match self.frame_path.precomputed_fallback.remove(&xy) {
                Some(e) => {
                    encoded.insert(xy, e);
                }
                None => missing.push(xy),
            }
        }
        let mut failed: Vec<(u32, u32)> = Vec::new();
        if !missing.is_empty() {
            let on_gpu = pixels.is_empty();
            let tile_bgra: Vec<Vec<u8>> = if on_gpu {
                Vec::new()
            } else {
                missing
                    .iter()
                    .map(|&(x, y)| grid.extract_tile(pixels, stride, x, y))
                    .collect()
            };
            let refs: Vec<&[u8]> = tile_bgra.iter().map(|t| t.as_slice()).collect();
            // A round trip to the frame worker, which owns the GPU. The loop
            // waits for it (see `FramePipeline::encode_cdf53_tiles`).
            let encoded_by_gpu = self.frame_path.frame_pipeline.as_ref().map(|p| {
                if on_gpu {
                    p.encode_cdf53_frame_tiles(&missing)
                } else {
                    p.encode_cdf53_tiles(&refs)
                }
            });
            let batch: Option<Vec<Cdf53Encoded>> = match encoded_by_gpu {
                Some(Ok(c)) => Some(c),
                Some(Err(e)) => {
                    tracing::error!(target: LOG_TARGET, error = %e, tiles = missing.len(),
                        "cdf53 fallback encode failed; tiles not sent this frame");
                    // Report the whole GPU baseline as stale so the next frame
                    // marks these tiles dirty again and they are retried.
                    self.backend_apply(Control::InvalidateBaseline(1));
                    let now_us = crate::narrow::us(now_std().duration_since(self.epoch));
                    self.mode.classifier.note_repaint(now_us);
                    None
                }
                #[cfg(test)]
                None if !on_gpu => Some(refs.iter().map(|t| Cdf53Encoded::of_tile(t)).collect()),
                None => {
                    tracing::error!(target: LOG_TARGET, tiles = missing.len(),
                        "cdf53 fallback needs the frame backend; tiles not sent this frame");
                    None
                }
            };
            match batch {
                // One encoding per tile, or the batch failed: a short answer
                // would leave tiles out without a word.
                Some(batch) if batch.len() == missing.len() => {
                    encoded.extend(missing.iter().copied().zip(batch));
                }
                Some(batch) => {
                    tracing::error!(target: LOG_TARGET, tiles = missing.len(), got = batch.len(),
                        "cdf53 fallback encode answered with the wrong number of tiles; tiles not sent this frame");
                    failed = missing;
                }
                None => failed = missing,
            }
        }
        for &(x, y) in tiles {
            let Some(e) = encoded.remove(&(x, y)) else {
                continue;
            };
            // Supersede what the tile had in flight the way the dirty loop
            // does: the plain bump in the Cdf53 commit settles nothing, so a
            // PalRle emission still queued would keep its palette reference
            // and carry count for good, and a full table is what sends tiles
            // here.
            // A tile of a validated grid always fits the wire; one that does not
            // is dropped, never aliased onto another tile.
            let Some(crate::tile::TileCoord { x: wx, y: wy }) = crate::tile::TileCoord::new(x, y)
            else {
                debug_assert!(false, "tile ({x}, {y}) is outside the wire's grid");
                continue;
            };
            self.cancel_in_flight_for_tile(wx, wy);
            let (_, superseded) = self.tile.scheduler.bump_generation_collecting(wx, wy);
            self.settle_superseded_palettes(wx, wy, &superseded);
            self.commit_tile_to_cdf53(
                wx,
                wy,
                e.present_passes,
                e.passes,
                frame::Cdf53Source::Dirty,
            );
        }
        failed
    }

    /// Shared scheduler dispatch: grid-sync → RTT update → bump+encode+enqueue
    /// per dirty tile → tick → fragment+send. Called by both `process_frame_cpu`
    /// and `process_frame_gpu`'s `FrameMode::TileCodec` branch.
    ///
    /// Returns a `FrameSendStats` accumulating wire bytes and codec counts for
    /// all tiles sent this invocation. The caller uses this to emit
    /// `frame.last_send` after the final datagram is handed to QUIC.
    pub(crate) fn dispatch_dirty_tiles_via_scheduler(
        &mut self,
        dirty: &[(u32, u32)],
        grid: &TileGrid,
        frame: TileDispatchFrame<'_>,
        max_frag: usize,
        policy: SchedulerEmissionPolicy,
        mut palrle_payloads: Option<&mut HashMap<(u32, u32), Vec<u8>>>,
    ) -> FrameSendStats {
        let TileDispatchFrame {
            pixels,
            stride,
            seq,
            trace_encode_frame,
        } = frame;
        // Grid sync — keep scheduler in lockstep with the dirty-detection grid.
        if self.tile.scheduler.cols() != grid.cols || self.tile.scheduler.rows() != grid.rows {
            self.tile.scheduler.resize(grid.cols, grid.rows);
        }

        use crate::transport::scheduler::{TileWork, WorkState};

        // A dirty tile the tile encoders cannot carry goes out as CDF 5/3
        // (lossless once every pass lands). The CPU policy has no tile
        // encoders at all: every dirty tile is such a tile. On the GPU policy
        // it is every tile whose state has no tile-local encoder (Skip,
        // H264, PixelPerfect) and a PalRle tile whose payload never got made
        // (palette table full, frame-palette overflow). The frame's own
        // compact pass lists only dirty tiles with more than 16 colours, so
        // these tiles have no coefficients yet: one extra GPU forward for
        // exactly this set, and nothing when the set is empty. Committing
        // sets each tile's state to Cdf53, so the loop below skips it like
        // any other Cdf53 tile.
        let mut failed_fallback: Vec<(u32, u32)> = Vec::new();
        let fallback_trace_active = self.trace_active_fast();
        let mut fallback_lap = frame::Lap::new(fallback_trace_active);
        {
            use crate::tile::CodecState;
            let has_payload = |palrle: &Option<&mut HashMap<(u32, u32), Vec<u8>>>,
                               xy: (u32, u32)| {
                palrle.as_ref().is_some_and(|m| m.contains_key(&xy))
            };
            let fallback: Vec<(u32, u32)> = match policy {
                #[cfg(test)]
                SchedulerEmissionPolicy::TestCdf53All => dirty.to_vec(),
                SchedulerEmissionPolicy::GpuClassifierDriven => dirty
                    .iter()
                    .copied()
                    .filter(
                        |&(x, y)| match self.tile.metrics_tracker.get(x, y).codec_state {
                            CodecState::Cdf53 { .. } => false,
                            // Its colour is the frame's own pixel, or what
                            // the analysis named for a frame with no pixels
                            // on the CPU. The analysis names every colour
                            // (#512), so a tile with neither had no analysis
                            // entry; it has no encoder left but this one.
                            CodecState::Solid => {
                                pixels.is_empty()
                                    && !self.frame_path.solid_colors.contains_key(&(x, y))
                            }
                            CodecState::PalRle { .. } => !has_payload(&palrle_payloads, (x, y)),
                            CodecState::H264 { .. }
                            | CodecState::PixelPerfect
                            | CodecState::Skip => true,
                        },
                    )
                    .collect(),
            };
            if !fallback.is_empty() {
                failed_fallback = self.commit_cdf53_fallback(&fallback, grid, pixels, stride);
            }
        }
        if fallback_trace_active {
            let fallback_us = fallback_lap.lap();
            if fallback_us > 0 {
                self.add_trace_stage(
                    seq,
                    trace_service::TraceStageField::Encode,
                    u32::try_from(fallback_us).unwrap_or(u32::MAX),
                );
            }
        }
        // Encoding (including any fallback round trip above) is complete;
        // scheduler submission below is pack.
        if let Some(trace_seq) = trace_encode_frame {
            self.mark_trace_encode_done(trace_seq);
        }

        for &(tile_x, tile_y) in dirty {
            // A fallback tile whose forward failed is retried next frame
            // (the baseline was invalidated); nothing else can carry it.
            if failed_fallback.contains(&(tile_x, tile_y)) {
                continue;
            }
            // The CPU policy sent every dirty tile through the fallback above.
            if policy.is_test_route() {
                continue;
            }
            // For GpuClassifierDriven, check whether this tile is handled by
            // Path B (Cdf53 refinement queue, enqueued above by encode step) BEFORE
            // calling bump_generation_collecting. bump_generation supersedes all
            // queued work for the tile — so calling it on a Cdf53 tile would
            // invalidate the refinement passes encode step just enqueued.
            if matches!(policy, SchedulerEmissionPolicy::GpuClassifierDriven) {
                use crate::tile::CodecState;
                let codec_state = self.tile.metrics_tracker.get(tile_x, tile_y).codec_state;
                if matches!(codec_state, CodecState::Cdf53 { .. }) {
                    // Cdf53 state → encode step handles emission via
                    // the refinement queue (generation already bumped by encode step).
                    // Skip entirely: do NOT bump generation (would supersede the passes
                    // the encode step enqueued), do NOT enqueue to priority_queue.
                    continue;
                }
            }

            // Drop retransmit/cache state in the reliable emitter in lock-step
            // with scheduler supersession. Paired with every bump_generation*
            // call. It is done here, through `self`, rather than by a cancel
            // callback: a callback holding a raw pointer to
            // `self.wire.reliable_emitter` would dangle once the bridge moves.
            let Some(crate::tile::TileCoord { x: wx, y: wy }) =
                crate::tile::TileCoord::new(tile_x, tile_y)
            else {
                debug_assert!(
                    false,
                    "tile ({tile_x}, {tile_y}) is outside the wire's grid"
                );
                continue;
            };
            self.cancel_in_flight_for_tile(wx, wy);
            let (r#gen, superseded) = self.tile.scheduler.bump_generation_collecting(wx, wy);
            self.telemetry.bump_count_accumulator.priority_path = self
                .telemetry
                .bump_count_accumulator
                .priority_path
                .saturating_add(1);
            // New generation: tile is eligible for re-escalation.
            // Guard with a bounds check to stay safe when metrics_tracker has
            // not yet been sized (e.g. a unit-test bridge).
            if tile_x < self.tile.metrics_tracker.cols()
                && tile_y < self.tile.metrics_tracker.rows()
            {
                self.tile
                    .metrics_tracker
                    .get_mut(tile_x, tile_y)
                    .already_escalated_this_gen = false;
            }
            self.settle_superseded_palettes(wx, wy, &superseded);
            // Only a Solid tile (one pixel) or a PalRle tile (already
            // encoded) is sent here. Everything else went through the CDF 5/3
            // fallback above, so reaching this point with another state means
            // the pre-pass and this match disagree.
            use crate::tile::CodecState;
            let codec_state = self.tile.metrics_tracker.get(tile_x, tile_y).codec_state;
            let (codec, payload) = match codec_state {
                CodecState::Solid => {
                    // The frame's own pixel where the frame has pixels on the
                    // CPU; the same four bytes from the GPU's tile analysis
                    // where it has none (see `solid_color`).
                    let from_analysis =
                        self.frame_path.solid_colors.get(&(tile_x, tile_y)).copied();
                    let solid = if pixels.is_empty() {
                        from_analysis
                    } else {
                        let px = grid.first_pixel(pixels, stride, tile_x, tile_y);
                        debug_assert!(
                            from_analysis.is_none_or(|c| c == px),
                            "tile ({tile_x}, {tile_y}): the analysis says {from_analysis:?}, \
                             the pixel is {px:?}"
                        );
                        Some(px)
                    };
                    let Some(solid) = solid else {
                        debug_assert!(false, "Solid tile without a colour was not sent as CDF 5/3");
                        continue;
                    };
                    (Codec::Solid, solid.to_vec())
                }
                CodecState::PalRle { .. } => {
                    match palrle_payloads
                        .as_mut()
                        .and_then(|m| m.remove(&(tile_x, tile_y)))
                    {
                        Some(p) => (Codec::PalRle, p),
                        None => {
                            debug_assert!(
                                false,
                                "PalRle tile without payload was not sent as CDF 5/3"
                            );
                            continue;
                        }
                    }
                }
                CodecState::H264 { .. }
                | CodecState::Cdf53 { .. }
                | CodecState::PixelPerfect
                | CodecState::Skip => {
                    debug_assert!(false, "{codec_state:?} tile was not sent as CDF 5/3");
                    continue;
                }
            };

            let now = now_std();
            self.tile.scheduler.enqueue_at(
                TileWork {
                    tile_x: wx,
                    tile_y: wy,
                    generation: r#gen,
                    pass_idx: 0,
                    total_passes: 1,
                    codec,
                    payload,
                    queued_at: now,
                    last_sent_at: None,
                    state: WorkState::Pending,
                    repaint: self.frame_path.emitting_repaint,
                },
                now,
            );
        }

        // ---- Admission ----
        //
        // Per-tick rate = measured QUIC bandwidth (bytes/us from path stats)
        // x headroom, billed by elapsed time into the one bucket every byte
        // class draws on, and held behind the depth gate on quinn's FIFO. The
        // scheduler retains what is not admitted, so a 14 MB first-frame
        // burst spreads over as many turns as the rate needs rather than
        // being dumped on quinn in one go. See `pump_admission`.
        //
        // The test route bypasses this with `usize::MAX` so unit fixtures
        // that pre-seed tiles still drain in one tick.
        let (stats, _drained_bytes, _drained_count) = match policy {
            #[cfg(test)]
            SchedulerEmissionPolicy::TestCdf53All => {
                self.drain_scheduler_into_quinn(seq, max_frag, usize::MAX)
            }
            SchedulerEmissionPolicy::GpuClassifierDriven => self.emit_via_scheduler(seq, max_frag),
        };

        stats
    }

    /// Drain the scheduler up to `budget_bytes`, fragment+send each
    /// returned `TileWork`, and return the per-codec / wire-byte stats
    /// alongside the total bytes drained and the number of TileWork
    /// items emitted. Shared between the per-frame dispatch entry point
    /// (`dispatch_dirty_tiles_via_scheduler`) and the admission pass that
    /// runs after every `drain_outbound` (`refill_after_drain`) — both want
    /// the same pull-from-scheduler / fragment / record-coverage / send
    /// loop, the only difference being the budget they pass in.
    ///
    /// `seq` tags the outbound records with the
    /// *current* logical frame's identity; refinement work queued under
    /// an earlier frame still gets tagged with the current `seq` (which
    /// is what the client expects from a continuous stream).
    pub(super) fn drain_scheduler_into_quinn(
        &mut self,
        seq: u32,
        max_frag: usize,
        budget_bytes: usize,
    ) -> (FrameSendStats, usize, usize) {
        // Record this call's frame identity unconditionally, before any of
        // the budget/queue-dependent logic below, so a later probe-window
        // open always has the most recent valid `seq` to reuse — see
        // `DrainFrameContext` and `open_probe_window_for_burst`.
        self.tile.last_drain_frame_context = Some(DrainFrameContext { seq, max_frag });
        let now = now_std();
        // The emitter owns recovery for whatever it still has cached; the
        // scheduler re-sends only what the emitter has let go of. See
        // `Scheduler::tick_at_with`.
        let emitter = &self.wire.reliable_emitter;
        let drained = self
            .tile
            .scheduler
            .tick_at_with(budget_bytes, now, &|x, y, p| emitter.holds_pass(x, y, p));
        let drained_count = drained.len();
        // Which of `drained` are scheduler re-sends (offered-load label only).
        let retry_positions: Vec<usize> = self.tile.scheduler.last_tick_retries().to_vec();
        let mut stats = FrameSendStats::default();
        let mut total_wire_bytes_sent: usize = 0;
        // Build per-fragment (EmitKey, Bytes) items for the reliable
        // emitter. The emitter allocates the record id, caches
        // for retransmit.
        // The actual wire write happens in `drain_reliable_emitter(now)`
        // below.
        let mut items: Vec<(
            crate::transport::reliable_emitter::EmitKey,
            bytes::Bytes,
            std::time::Instant,
            Option<crate::transport::reliable_emitter::cache::ProbeTag>,
        )> = Vec::with_capacity(drained.len());
        let mut retry_flags: Vec<bool> = Vec::with_capacity(drained.len());
        let mut next_retry = 0usize;
        // First-pass calibration for the classifier: (wire bytes, tiles) of
        // first emissions, per Solid, PalRle, Cdf53 critical pass.
        let mut fp_obs = [(0u64, 0u32); 3];
        for (pos, work) in drained.into_iter().enumerate() {
            let is_retry = retry_positions.get(next_retry) == Some(&pos);
            if is_retry {
                next_retry += 1;
            }
            // The identity this tile's generation was first sent under, not
            // this frame's: see `SlotMap::label_or_assign`.
            let frame_seq = self
                .tile
                .scheduler
                .frame_label(work.tile_x, work.tile_y, seq);
            // A tile pass is one record: no payload exceeds `MAX_TILE_PAYLOAD`
            // and frame dispatch refuses a path too small for that, so this
            // check is a backstop for a caller that skipped it.
            let max_frag = max_frag.min(MAX_TILE_PAYLOAD);
            if work.payload.len() > max_frag {
                tracing::error!(
                    target: LOG_TARGET,
                    payload = work.payload.len(),
                    max_frag,
                    tile_x = work.tile_x,
                    tile_y = work.tile_y,
                    "tile payload does not fit one datagram; tile not sent"
                );
                continue;
            }
            let datagrams = vec![
                TileRecord {
                    codec: work.codec,
                    repaint: work.repaint,
                    pass: work.pass_idx,
                    frame_seq,
                    tile_x: u16::from(work.tile_x),
                    tile_y: u16::from(work.tile_y),
                    generation: work.generation,
                    payload: &work.payload,
                }
                .encode(),
            ];
            let tile_wire_bytes_total =
                self.record_tile_emission(&work, frame_seq, &datagrams, &mut stats);
            total_wire_bytes_sent =
                total_wire_bytes_sent.saturating_add(tile_wire_bytes_total as usize);
            if !is_retry {
                let slot = match work.codec {
                    Codec::Solid => Some(0),
                    Codec::PalRle => Some(1),
                    Codec::Cdf53 if matches!(pass_tier(work.pass_idx), PassTier::Critical) => {
                        Some(2)
                    }
                    Codec::Cdf53 | Codec::H264 => None,
                };
                if let Some(i) = slot {
                    // The model's priors count the record's `len` prefix, which
                    // is on the wire, so the observation counts it too.
                    fp_obs[i].0 += u64::from(tile_wire_bytes_total)
                        + (datagrams.len() * ghostframe_protocol::fec::frame::FEC_RECORD_LEN_PREFIX)
                            as u64;
                    if work.pass_idx == 0 {
                        fp_obs[i].1 += 1;
                    }
                }
            }
            // Cumulative per-codec emit counter — bumped once per
            // datagram fragment so the cadence matches the client's
            // per-datagram `rx{...}` accounting. Counted before send so
            // the "emitted - send_errs" subtraction reflects actual
            // wire-attempts; loss between emit and client is then
            // `(emitted - send_errs) - client.rx`.
            let n_dg = datagrams.len() as u64;
            self.count_emitted_datagrams(&work, n_dg, tile_wire_bytes_total);
            // Hand every fragment to the reliable emitter under the
            // same EmitKey (the per-tile-pass identity used by ACK/NACK).
            // Use the label itself, so the cache key matches the `frame_seq`
            // in the TILE record: that is what the client names in every
            // NACK entry, and what `fragment_coverage` already uses one line
            // up.  Indexing the cache by raw `seq` made
            // every ACK lookup miss, so every entry sat in the cache
            // until RTO fired MAX_RETRANSMITS times and the entry
            // retired, which presents as PixelPerfect-never-fires on
            // an otherwise idle gradient.
            let key = crate::transport::reliable_emitter::EmitKey::new(
                frame_seq,
                work.tile_x,
                work.tile_y,
                work.pass_idx,
            );
            self.queue_tile_datagrams(
                &work,
                key,
                datagrams,
                is_retry,
                &mut items,
                &mut retry_flags,
            );
        }
        self.submit_drained_tiles(fp_obs, items, &retry_flags, now);
        (stats, total_wire_bytes_sent, drained_count)
    }

    /// Record one drained tile pass: its fragment coverage, the per-frame codec
    /// histogram and wire bytes. Returns the wire bytes of its datagrams.
    fn record_tile_emission(
        &mut self,
        work: &crate::transport::scheduler::TileWork,
        frame_seq: u32,
        datagrams: &[Vec<u8>],
        stats: &mut FrameSendStats,
    ) -> u32 {
        // Record fragment coverage: one record per tile-pass (not per
        // fragment), keyed (frame_seq, tile, pass). It is kept
        // alongside the retransmit cache on purpose, not as a
        // leftover: it outlives the cache entry after supersession,
        // `retire_stuck` and `clear_cache`, and late ACKs read it
        // (see the `fragment_coverage` module docs).
        let n = datagrams.len();
        // Declared outside the `if n > 0` block so that it can be returned
        // to the caller, which hands it to the per-tier byte counters.
        let mut tile_wire_bytes_total: u32 = 0;
        if n > 0 {
            let palette_id = if work.codec == Codec::PalRle {
                // PalRle payload byte 1 is the persistent palette slot id
                // (byte 0 is the bundled-flag); guarded against malformed
                // payloads via .get().
                work.payload.get(1).copied()
            } else {
                None
            };
            // Byte 0 bit 0 is the bundled flag (see `pal_rle::decode`).
            // Recorded so the acknowledgement path decrements
            // `in_flight_carrying` only for the emissions that
            // incremented it.
            let palette_bundled =
                work.codec == Codec::PalRle && work.payload.first().is_some_and(|f| f & 0x01 != 0);
            let coverage: crate::transport::fragment_coverage::CoverageList =
                smallvec![crate::transport::fragment_coverage::FragmentCoverage {
                    tile_x: work.tile_x,
                    tile_y: work.tile_y,
                    generation: work.generation,
                    pass_idx: work.pass_idx,
                    codec: work.codec,
                    palette_id,
                    palette_bundled,
                    // `acquire_or_allocate` took a reference for this
                    // emission whether or not it carries the palette.
                    palette_held: palette_id.is_some(),
                }];
            let key = (frame_seq, work.tile_x, work.tile_y, work.pass_idx);
            self.tile.fragment_coverage.record(key, coverage);
            if work.pass_idx == 0 {
                stats.tile_count = stats.tile_count.saturating_add(1);
                match work.codec {
                    Codec::Solid => {
                        stats.codec_histogram.solid = stats.codec_histogram.solid.saturating_add(1);
                    }
                    Codec::PalRle => {
                        stats.codec_histogram.palrle =
                            stats.codec_histogram.palrle.saturating_add(1);
                    }
                    Codec::Cdf53 => {
                        stats.codec_histogram.cdf53 = stats.codec_histogram.cdf53.saturating_add(1);
                    }
                    // No histogram bucket: H264 is counted on the
                    // whole-frame path, Skip emits no datagram. Listed so
                    // a new codec cannot go uncounted without someone
                    // deciding that it should.
                    Codec::H264 => {}
                }
            }
            let tile_wire_bytes: u32 = datagrams
                .iter()
                .map(|dg| crate::narrow::u32_sat(dg.len()))
                .sum();
            tile_wire_bytes_total = tile_wire_bytes;
            stats.total_wire_bytes = stats.total_wire_bytes.saturating_add(tile_wire_bytes);
        }
        tile_wire_bytes_total
    }

    /// Bump the cumulative per-codec datagram counters and the per-tier byte counters
    /// for one drained tile pass.
    fn count_emitted_datagrams(
        &mut self,
        work: &crate::transport::scheduler::TileWork,
        n_dg: u64,
        tile_wire_bytes_total: u32,
    ) {
        match work.codec {
            Codec::Solid => {
                self.telemetry.cumulative_datagrams_emitted.solid = self
                    .telemetry
                    .cumulative_datagrams_emitted
                    .solid
                    .saturating_add(n_dg);
            }
            Codec::PalRle => {
                self.telemetry.cumulative_datagrams_emitted.palrle = self
                    .telemetry
                    .cumulative_datagrams_emitted
                    .palrle
                    .saturating_add(n_dg);
            }
            Codec::Cdf53 => {
                self.telemetry.cumulative_datagrams_emitted.cdf53 = self
                    .telemetry
                    .cumulative_datagrams_emitted
                    .cdf53
                    .saturating_add(n_dg);
                // Per-tier byte attribution. Uses the
                // real total wire bytes summed from each datagram fragment
                // (headers included), passed in as `tile_wire_bytes_total`.
                // Counts every successful emit including retransmits so the
                // BWE consumer's rate computation reflects actual wire
                // utilization, not initial-emit accounting.
                let bytes_this_tile = tile_wire_bytes_total as u64;
                match pass_tier(work.pass_idx) {
                    PassTier::Critical => {
                        self.telemetry.bytes_emitted_critical = self
                            .telemetry
                            .bytes_emitted_critical
                            .saturating_add(bytes_this_tile);
                    }
                    PassTier::Refinement => {
                        self.telemetry.bytes_emitted_refinement = self
                            .telemetry
                            .bytes_emitted_refinement
                            .saturating_add(bytes_this_tile);
                    }
                }
            }
            // Same reasoning as the histogram in `record_tile_emission`: no per-codec
            // datagram counter for these, stated rather than defaulted.
            Codec::H264 => {}
        }
    }

    /// Tag each datagram of a drained tile pass for the active probe window and queue it
    /// for the reliable emitter.
    fn queue_tile_datagrams(
        &mut self,
        work: &crate::transport::scheduler::TileWork,
        key: crate::transport::reliable_emitter::EmitKey,
        datagrams: Vec<Vec<u8>>,
        is_retry: bool,
        items: &mut Vec<(
            crate::transport::reliable_emitter::EmitKey,
            bytes::Bytes,
            std::time::Instant,
            Option<crate::transport::reliable_emitter::cache::ProbeTag>,
        )>,
        retry_flags: &mut Vec<bool>,
    ) {
        for dg in datagrams {
            // Tag this datagram for the active probe window, if any --
            // mirrors `queued_at`'s treatment in `drain_scheduler_into_quinn`:
            // the tag travels with the pass from here through
            // `CacheEntry` to the ACK path. `bytes_sent_before` is the
            // cluster's running total *before* this datagram (goog_cc's
            // `probe_cluster_bytes_sent` semantics), so it must be read
            // before `bytes_sent` is advanced by this datagram's size.
            let dg_len = crate::transport::fec_tx::packer::Packer::lone_bundle_len(
                dg.len(),
                self.fec.probe_bundle_kind(),
            ) as i64;
            let probe_tag = self.rate.active_probe.as_mut().map(|p| {
                let tag = crate::transport::reliable_emitter::cache::ProbeTag {
                    id: p.id,
                    min_probes: p.min_probes,
                    min_bytes: p.min_bytes,
                    bytes_sent_before: p.bytes_sent,
                };
                p.bytes_sent = p.bytes_sent.saturating_add(dg_len);
                p.packets_sent = p.packets_sent.saturating_add(1);
                tag
            });
            items.push((key, bytes::Bytes::from(dg), work.queued_at, probe_tag));
            retry_flags.push(is_retry);
        }
    }

    /// Feed the first-pass calibration to the classifier and submit the drained batch to the
    /// reliable emitter.
    fn submit_drained_tiles(
        &mut self,
        fp_obs: [(u64, u32); 3],
        items: Vec<(
            crate::transport::reliable_emitter::EmitKey,
            bytes::Bytes,
            std::time::Instant,
            Option<crate::transport::reliable_emitter::cache::ProbeTag>,
        )>,
        retry_flags: &[bool],
        now: std::time::Instant,
    ) {
        {
            use crate::tile::first_pass::FirstPassKind as K;
            for (i, kind) in [K::Solid, K::PalRle, K::Cdf53].into_iter().enumerate() {
                let (bytes, tiles) = fp_obs[i];
                self.mode.classifier.observe_first_pass(kind, bytes, tiles);
            }
        }
        // Submit the batch (stamps wire_seq, caches).
        self.wire
            .reliable_emitter
            .submit_batch_marking_retries(items, retry_flags, now);
        self.drain_reliable_emitter(now);
    }

    /// The transport's half of superseding a tile: forget what the retransmit
    /// cache still holds for it and the Cdf53 coverage of passes in flight.
    ///
    /// Every place that replaces a tile's content pairs this with a scheduler
    /// bump (or, in the browserless harness, a plain supersede), so that no
    /// pass of an older generation is retransmitted after a newer one exists.
    /// A client discards such a pass without acknowledging it, so a
    /// retransmit of it can never be settled and repeats until the cache
    /// retires it. The two calls live together so a caller cannot take one
    /// and forget the other, which is how the harness drifted from production.
    ///
    /// Cdf53 coverage is dropped (not PalRle's): the bump marked the matching
    /// refinement-queue work `Superseded`, and coverage of the cancelled
    /// passes must go in lockstep or `pending_refinement_snapshot` keeps
    /// reporting them as pending until LRU eviction. See
    /// `FragmentCoverageMap::drop_cdf53_for_tile`.
    pub(super) fn cancel_in_flight_for_tile(&mut self, tile_x: u8, tile_y: u8) {
        self.wire.reliable_emitter.cancel_for_tile(tile_x, tile_y);
        self.tile
            .fragment_coverage
            .drop_cdf53_for_tile(tile_x, tile_y);
    }

    /// Re-encode a tile fresh: cancel what is in flight for it and invalidate
    /// the baseline, so the next frame sends it whole. A CONTENT_REJECTED tile
    /// and a PalRle index error take it; the oversize path
    /// (`retire_oversize_contents`) does the same three steps inline.
    ///
    /// The whole baseline is gone, so the repaint is not demand (as on the
    /// oversize path, `retire_oversize_contents`). The invalidation is queued
    /// at most once per frame however many tiles ask.
    pub(super) fn reencode_tile_fresh(&mut self, tile_x: u8, tile_y: u8) {
        self.cancel_in_flight_for_tile(tile_x, tile_y);
        self.ensure_baseline_invalidated();
        let now_us = crate::narrow::us(now_std().duration_since(self.epoch));
        self.mode.classifier.note_repaint(now_us);
    }
}
