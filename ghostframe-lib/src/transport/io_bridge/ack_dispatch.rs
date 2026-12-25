// SPDX-License-Identifier: AGPL-3.0-or-later
//! Inbound datagram routing and the receive-side handling of ACKs and NACKs.
//!
//! Owns `dispatch_inbound_datagram` (the HELLO gate and the discriminator
//! match that sends a datagram to its handler, including the
//! `non_live_datagram_drops` and `unroutable_inbound_datagrams` counters),
//! `dispatch_ack_datagram` (decoding an ACK batch and applying it to the
//! retransmit cache, transmission ledger, fragment coverage, palette table and
//! the `bwe_samples_buffer`), `dispatch_tile_nack_datagram` (tile NACKs into
//! the reliable emitter). The fields themselves stay on `IoBridge`.
//!
//! Must not: run the per-tick pacing or scheduler logic, or interpret
//! FEEDBACK-stream messages (`dispatch_feedback_bytes` stays in `io_bridge.rs`);
//! it records what the peer acknowledged and hands the samples on.

use super::*;
use crate::transport::reliable_emitter::Content;
use crate::transport::transmission_ledger::Transmission;
use smallvec::SmallVec;

/// One resolved ACK entry: the transmission (which carries its records' content),
/// the client arrival stamp, and whether it was already reported lost (so no
/// timing sample).
type ResolvedAck = (Transmission, u32, bool);

/// How many resolved or lost bundles stay findable for a CONTENT_REJECTED that
/// arrives after the ACK (plan decision 9).
const RECENT_BUNDLES: usize = 4096;

/// One remembered bundle: its ledger records and where its FRAME_INFOs sat.
type RecentBundle = (SmallVec<[(u32, Content); 4]>, SmallVec<[u8; 2]>);

/// The last [`RECENT_BUNDLES`] bundles that left the ledger (acknowledged,
/// acknowledged late, or declared lost), `id -> records`, oldest evicted first.
/// CONTENT_REJECTED looks here once the ledger has dropped the bundle.
#[derive(Debug, Default)]
pub(super) struct RecentBundles {
    map: HashMap<u32, RecentBundle>,
    order: std::collections::VecDeque<u32>,
}

impl RecentBundles {
    pub(super) fn remember(&mut self, id: u32, tx: &Transmission) {
        if self
            .map
            .insert(id, (tx.records.clone(), tx.info_at.clone()))
            .is_none()
        {
            self.order.push_back(id);
        }
        while self.map.len() > RECENT_BUNDLES {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
    }

    #[cfg(test)]
    pub(super) fn get(&self, id: u32) -> Option<&SmallVec<[(u32, Content); 4]>> {
        self.map.get(&id).map(|(r, _)| r)
    }

    /// The record at bundle position `idx` (FRAME_INFO positions count).
    pub(super) fn record_at(&self, id: u32, idx: u8) -> Option<(u32, Content)> {
        let (records, info_at) = self.map.get(&id)?;
        crate::transport::transmission_ledger::record_at(records, info_at, idx)
    }

    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }
}

impl IoBridge {
    /// The test hooks every ACK datagram (0x01) passes first: the
    /// inbound loss injector and the ACK blackout. True when the datagram is
    /// swallowed (or empty).
    fn ack_datagram_filtered(&mut self, data: &[u8]) -> bool {
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some(inj) = self.hooks.loss.inbound_loss.as_mut()
            && inj.should_drop(data)
        {
            return true;
        }
        if data.is_empty() {
            return true;
        }
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some((from, until)) = self.hooks.loss.ack_blackout {
            let now = now_std();
            if data[0] == ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE
                && now >= from
                && now < until
            {
                self.hooks.loss.acks_blacked_out += 1;
                return true;
            }
        }
        false
    }

    /// Handle an ACK datagram (0x01): the entries name bundles
    /// (`bundle_seq`) and go through [`Self::apply_ack_entries`].
    pub(crate) fn dispatch_ack_datagram(&mut self, data: &[u8]) {
        if self.ack_datagram_filtered(data) {
            return;
        }
        match ghostframe_protocol::fec::feedback::BundleAckBatch::decode(data) {
            Ok(batch) => {
                let entries: Vec<(u32, u32)> = batch
                    .entries
                    .iter()
                    .map(|e| (e.bundle_seq, e.arrival_us))
                    .collect();
                tracing::trace!(
                    target: "ghostframe::cdf53",
                    entry_count = entries.len(),
                    "ack_batch_received"
                );
                self.apply_ack_entries(&entries);
            }
            Err(e) => {
                crate::transport::log_limit::warn_limited!(
                    self.inbound_diag.ack_decode_warns,
                    target: "ghostframe::cdf53",
                    len = data.len(),
                    error = %e,
                    "ack_decode_failed"
                );
            }
        }
    }

    /// Apply acknowledged transmissions, `(transmission id, client arrival
    /// stamp, u32 us)` each, to every consumer: the ledger, the BWE sample buffer,
    /// the emitter's caches, the H.264 tracker and fragment coverage.
    fn apply_ack_entries(&mut self, entries: &[(u32, u32)]) {
        // Route every ACKed key into the reliable-tile emitter as
        // well — it owns the retransmit cache and needs to drop the
        // matching CacheEntry so nothing sends the pass again. This runs
        // alongside the scheduler/coverage path below: the coverage record
        // outlives the cache entry in several cases, and `apply_ack_coverage`
        // reads it for exactly those late ACKs (see the
        // `fragment_coverage` module docs).
        //
        // The OWD samples are extracted here, before on_ack removes the
        // cache entries. The send time is the ledger's for the transmission
        // each entry names (`Transmission::emit_us`), not the cache entry's:
        // a retransmission moves the cache entry's `last_sent_at` to its own
        // send, so only the ledger record names the transmission that was
        // acknowledged. The BWE consumer uses relative deltas only, so clock
        // skew is acceptable. Cache misses are silent (already ACKed by an
        // overlapping batch, or retired).
        let now_for_samples = now_std();
        // Entries name transmissions, so the ledger supplies both halves:
        // the content identity every delivery consumer below expects, and
        // the exact send time of *that* transmission, not inferred from a
        // cache entry that a retransmission may have re-stamped since.
        let (ids, resolved) = self.resolve_ack_entries(entries, now_for_samples);
        // Owner-only trace events: attach each acknowledged bundle's frame
        // content to its traced frame's ACK facts.
        if self.trace_active_fast() {
            for (&id, (tx, _, late)) in ids.iter().zip(resolved.iter()) {
                for (_, content) in tx.records() {
                    if let Some(frame_seq) = Self::trace_content_frame(content) {
                        self.note_trace_content_acked(frame_seq, content, id, *late);
                    }
                }
            }
        }
        // Both Live and Late resolutions release their content --
        // that release is the entire point of this phase, since
        // nothing else ever clears a cache entry acknowledged after
        // its transmission was declared lost.
        let emit_keys: Vec<crate::transport::reliable_emitter::EmitKey> = resolved
            .iter()
            .flat_map(|(tx, _, _)| tx.records())
            .filter_map(|(_, c)| c.tile())
            .collect();
        // Samples come from the ledger record, not the cache entry.
        // `Transmission::emit_us` is the stamp *this* datagram
        // carried, so a retransmission does not borrow the send time
        // of whichever transmission the cache happened to hold last —
        // the ambiguity that made a Karn-style filter necessary.
        //
        // `queued_at` and the probe tag still come from the cache,
        // which is content-scoped and may legitimately be gone if the
        // tile was superseded. Absent, the sample is still recorded:
        // its timing is what the estimator came for.
        // [RTO-PROBE] temporary instrumentation: emit -> acknowledgement
        // latency, measured on the same clock the probe timeout uses.
        self.log_ack_probes(entries, &ids, &resolved, now_for_samples);
        self.record_ack_bwe_samples(&ids, &resolved, now_for_samples);
        self.wire.reliable_emitter.on_ack(&emit_keys);
        self.apply_h264_acks(&resolved, now_for_samples);
        self.apply_ack_coverage(&resolved);
        self.refresh_suspension(now_for_samples);
    }

    /// Resolve each ACK entry against the transmission ledger, updating the
    /// loss window. Entries that resolve to nothing are dropped.
    fn resolve_ack_entries(
        &mut self,
        entries: &[(u32, u32)],
        now_for_samples: std::time::Instant,
    ) -> (Vec<u32>, Vec<ResolvedAck>) {
        let min_rtt = self
            .wire
            .reliable_emitter
            .rtt
            .min_rtt()
            .unwrap_or(std::time::Duration::ZERO);
        let (ids, resolved): (Vec<u32>, Vec<ResolvedAck>) = entries
            .iter()
            .filter_map(|&(id, arrival_us_wire)| {
                use crate::transport::transmission_ledger::Resolution;
                // Read before `resolve_at` removes the record or tombstone.
                let rate = self.loss.transmission_ledger.rate_mark(id);
                let r = match self
                    .loss
                    .transmission_ledger
                    .resolve_at(id, Some((now_for_samples, min_rtt)))
                {
                    Some(Resolution::Live(tx)) => {
                        // At dispatch, not when the samples are drained later
                        // in the turn: the probe timeout runs before the
                        // drain and must see this acknowledgement.
                        self.wire.reliable_emitter.note_ack(now_for_samples);
                        if let Some((mark, departed)) = rate {
                            self.loss.delivery_sampler.on_acked(
                                &mark,
                                departed,
                                tx.wire_bytes,
                                now_for_samples,
                            );
                        }
                        // Per record, under the record's own wire_seq.
                        for (record_ws, content) in tx.records() {
                            if let Some(k) = content.tile() {
                                self.wire.reliable_emitter.note_ack_origin(k, record_ws);
                            }
                        }
                        // One loss-window sample per record the transmission carried.
                        self.loss.loss_window.record(
                            tx.emit_us as u32,
                            false,
                            tx.records.len() as u32,
                        );
                        self.wire.recent_bundles.remember(id, &tx);
                        // Whatever the FEC mode: the estimator's loss filter reads it too.
                        if let Some(dep_us) = tx.depart_us {
                            let now_ms = self.bwe_ms(now_for_samples);
                            self.mode.suspension.on_acked_bundle(
                                dep_us,
                                arrival_us_wire,
                                now_ms * 1000,
                            );
                            self.loss
                                .queue_loss
                                .on_ack(id, arrival_us_wire, dep_us, now_ms);
                        }
                        Some((id, (tx, arrival_us_wire, false)))
                    }
                    Some(Resolution::Late { tx }) => {
                        self.wire.reliable_emitter.note_ack(now_for_samples);
                        for (record_ws, content) in tx.records() {
                            if let Some(k) = content.tile() {
                                self.wire.reliable_emitter.note_ack_origin(k, record_ws);
                            }
                        }
                        let was_flushed = self.telemetry.instr.flushed.take(id);
                        // The network did deliver it, only late: its bytes count
                        // as delivered for the rate sample.
                        if let Some((mark, departed)) = rate {
                            self.loss.delivery_sampler.on_acked(
                                &mark,
                                departed,
                                tx.wire_bytes,
                                now_for_samples,
                            );
                        }
                        self.loss
                            .loss_window
                            .retract(tx.emit_us as u32, tx.records.len() as u32);
                        if self.fec.fec_adapt.is_some() {
                            let now_ms = self.bwe_ms(now_for_samples);
                            self.loss.queue_loss.on_late_ack(id, now_ms);
                        }
                        self.wire.recent_bundles.remember(id, &tx);
                        // Observability: was goog_cc already told this was
                        // lost?
                        if was_flushed {
                            self.telemetry.instr.late_acked_after_flush += 1;
                        }
                        // Not lost, so there is nothing for a report to confirm.
                        self.loss.loss_confirm.withdraw(id);
                        // Withdrawn from `pending_losses` once per turn
                        // (see `retract_late_acked_losses`); only worth
                        // noting when something is waiting there.
                        if !self.loss.pending_losses.is_empty() {
                            self.loss.late_acked.insert(id);
                        }
                        if self.diagnostics_config.rto_probe {
                            eprintln!(
                                "RTOPROBE late_ack ws={} age_us={}",
                                id,
                                self.wire
                                    .reliable_emitter
                                    .emit_us(now_for_samples)
                                    .wrapping_sub(tx.emit_us as u32)
                            );
                        }
                        Some((id, (tx, arrival_us_wire, true)))
                    }
                    None => None,
                };
                if r.is_none() && self.diagnostics_config.rto_probe {
                    eprintln!("RTOPROBE resolve_miss ws={}", id);
                }
                r
            })
            .unzip();
        // One rate sample per acknowledgement batch, as the draft has it.
        self.loss.delivery_sampler.end_ack(now_for_samples);
        // Blocks count arrivals, live or late, by bundle_seq.
        self.blocks_on_arrivals(entries);
        (ids, resolved)
    }

    /// Env-gated ACK instrumentation (ACKORDER and RTOPROBE).
    fn log_ack_probes(
        &self,
        entries: &[(u32, u32)],
        ids: &[u32],
        resolved: &[ResolvedAck],
        now_for_samples: std::time::Instant,
    ) {
        if self.diagnostics_config.ack_order_probe {
            // One line per batch, entries in arrival order. Kept
            // compact: a real session produces thousands. Gated
            // independently of the RTO probe -- these answer different
            // questions and are enabled separately. Each entry is the
            // `bundle_seq`, then (in brackets) the server-internal ids of the
            // records it carried, when the bundle resolved.
            let records_of: HashMap<u32, String> = ids
                .iter()
                .zip(resolved)
                .map(|(id, (tx, _, _))| {
                    let ws: Vec<String> = tx.records().map(|(ws, _)| ws.to_string()).collect();
                    (*id, ws.join("+"))
                })
                .collect();
            let seqs: Vec<String> = entries
                .iter()
                .map(|(id, _)| match records_of.get(id) {
                    Some(r) => format!("{id}[{r}]"),
                    None => id.to_string(),
                })
                .collect();
            tracing::info!(
                target: "ghostframe::ackorder",
                "ACKORDER {}",
                seqs.join(",")
            );
        }
        if self.diagnostics_config.rto_probe {
            let ack_us = self.wire.reliable_emitter.emit_us(now_for_samples) as i64;
            for (tx, _, _) in resolved.iter() {
                for (_, c) in tx.records() {
                    let Some(k) = c.tile() else { continue };
                    let codec = self
                        .wire
                        .reliable_emitter
                        .cache
                        .get(&k)
                        // The TILE record's codec byte.
                        .and_then(|e| ghostframe_protocol::record::peek_tile(&e.datagram))
                        .map(|(c, _)| c)
                        .unwrap_or(255);
                    eprintln!(
                        "RTOPROBE ack codec={} pass={} latency_us={}",
                        codec,
                        k.pass_idx,
                        ack_us.wrapping_sub(tx.emit_us as u32 as i64) as i32 as i64
                    );
                }
            }
        }
    }

    /// `queued_at` and the probe tag of `content`, from whichever cache holds
    /// it: the tile cache, the H.264 probe cache or the pad ring.
    fn cached_queued_at_and_probe(
        &self,
        content: &Content,
    ) -> Option<(
        std::time::Instant,
        Option<crate::transport::reliable_emitter::cache::ProbeTag>,
    )> {
        use crate::transport::reliable_emitter::Content;
        match content {
            Content::Tile(k) => self
                .wire
                .reliable_emitter
                .cache
                .get(k)
                .map(|e| (e.queued_at, e.probe)),
            Content::H264Frag {
                frame_seq,
                frag_idx,
            } => self
                .wire
                .reliable_emitter
                .h264
                .get(*frame_seq, *frag_idx)
                .map(|e| (e.queued_at, e.probe)),
            Content::Pad(ws) => self
                .wire
                .reliable_emitter
                .pads
                .get(*ws)
                .map(|e| (e.queued_at, Some(e.probe))),
        }
    }

    /// The probe cluster `content` was tagged for at emit time, if any.
    pub(super) fn probe_tag_of(
        &self,
        content: &Content,
    ) -> Option<crate::transport::reliable_emitter::cache::ProbeTag> {
        self.cached_queued_at_and_probe(content)
            .and_then(|(_, probe)| probe)
    }

    /// Turn resolved ACKs into BWE samples. Must run before `on_ack`, which
    /// removes the cache entries the `queued_at` and probe reads need.
    fn record_ack_bwe_samples(
        &mut self,
        ids: &[u32],
        resolved: &[ResolvedAck],
        now_for_samples: std::time::Instant,
    ) {
        for (&id, (tx, arrival_us_wire, late)) in ids.iter().zip(resolved.iter()) {
            if *late {
                // Declared lost when it expired: either already reported to
                // the estimator (feeding its timing now would report the same
                // bytes twice) or withdrawn from `pending_losses` this turn
                // (see `retract_late_acked_losses`). Its arrival time reflects
                // the stall rather than the path, so it is not fed as delivered.
                // It is still an acknowledgement (the PTO backoff ended at
                // dispatch, in `resolve_ack_entries`), but its round trip is
                // not a sample: it includes the time the verdict beat it by,
                // srtt, rttvar and the latest round trip stay as the
                // live acknowledgements made them.
                continue;
            }
            // `queued_at -> ACK`, one sample per acknowledged
            // record, not per transmission. A bundle carries several records
            // that were queued at different moments, and the statistic is
            // per-tile queueing delay: recording the first record alone
            // would drop the others and make the delay of a bundle's
            // followers invisible. Always >= the emit -> ACK latency of the
            // same record. A record with no cache entry (a retired one) falls
            // back to the departure's emit time. A lone control bundle has no
            // record and so no sample. Records are tile passes, H.264
            // fragments and padding (the last two are recorded as Critical),
            // so this is per-record queueing, not per-tile.
            {
                let now_us = now_for_samples
                    .saturating_duration_since(self.rate.bwe_epoch)
                    .as_micros() as u64;
                let mut queued: SmallVec<[(PassTier, u64); 4]> = SmallVec::new();
                for &(_, content) in tx.records.iter() {
                    let tier = if content
                        .tile()
                        .is_none_or(|k| pass_tier(k.pass_idx) == PassTier::Critical)
                    {
                        PassTier::Critical
                    } else {
                        PassTier::Refinement
                    };
                    let since_us = self
                        .cached_queued_at_and_probe(&content)
                        .map(|(q, _)| {
                            q.saturating_duration_since(self.rate.bwe_epoch).as_micros() as u64
                        })
                        .unwrap_or(tx.emit_us);
                    queued.push((tier, since_us));
                }
                for (tier, since_us) in queued {
                    let latency = now_us.saturating_sub(since_us);
                    match tier {
                        PassTier::Critical => {
                            self.telemetry.queued_critical_latency_stats.record(latency)
                        }
                        PassTier::Refinement => self
                            .telemetry
                            .queued_refinement_latency_stats
                            .record(latency),
                    }
                }
            }
            if self.rate.bwe_samples_buffer.len() >= BWE_SAMPLES_BUFFER_CAPACITY {
                break;
            }
            // One sample per transmission. `tile_key` / `content` read its
            // first record only, though a bundle may carry several; the
            // queueing samples above cover every record, and the tier and the
            // cache read follow the same
            // first-record rule.
            // A lone control bundle (frame dimensions) has no record
            // and no cache entry, but it was sent and it is acknowledged: it
            // is a sample like any other (it is reported lost otherwise, and
            // a delivery that goes unreported against it skews the estimate).
            let first = tx.records.first().map(|&(_, content)| content);
            // The probe tag comes from whichever cache holds the content: the
            // tile cache, or the H.264 probe cache.
            let probe = first.and_then(|content| self.probe_tag_of(&content));
            let server_emit_us = tx.emit_us;
            // A frame fragment is first-send, latency-critical traffic.
            // The most urgent tier among the records (plan decision 6): any
            // non-tile record, or a critical-pass tile, makes it Critical.
            let tier = if tx.records.is_empty()
                || tx.records.iter().any(|(_, c)| {
                    c.tile()
                        .is_none_or(|k| pass_tier(k.pass_idx) == PassTier::Critical)
                }) {
                PassTier::Critical
            } else {
                PassTier::Refinement
            };
            self.rate.bwe_samples_buffer.push(BweSample {
                wire_seq: id,
                tier,
                server_emit_us,
                depart_us: tx.depart_us.unwrap_or(server_emit_us),
                client_arrival_us: *arrival_us_wire,
                size_bytes: tx.wire_bytes as u32,
                probe,
                received_at: now_for_samples,
            });
        }
    }

    /// Release fragment coverage, scheduler and palette state for each
    /// acknowledged tile-pass.
    pub(super) fn apply_ack_coverage(&mut self, resolved: &[ResolvedAck]) {
        for (_, content) in resolved.iter().flat_map(|(tx, _, _)| tx.records()) {
            let Some(emit_key) = content.tile() else {
                continue;
            };
            // Key matches how coverage is recorded at emit time:
            // (frame_seq, tile_x, tile_y, pass_idx), recovered from
            // the ledger since the entry named a transmission.
            let e = emit_key;
            let key = (e.frame_seq, e.tile_x, e.tile_y, e.pass_idx);
            let coverage = match self.tile.fragment_coverage.take(key) {
                Some(c) => c,
                None => {
                    tracing::debug!(
                        target: "ghostframe::cdf53",
                        frame_seq = e.frame_seq,
                        tile_x = e.tile_x,
                        tile_y = e.tile_y,
                        pass_idx = e.pass_idx,
                        "ack_miss"
                    );
                    continue;
                }
            };
            for entry in coverage {
                // Mark the matching InFlight entry in
                // `priority_queue`/`refinement_queue` as Acked so
                // `drain_priority_queue` stops retrying it every
                // 2×RTT. This transition is required: without it Solid/Raw/PalRle
                // work stays InFlight forever and the entire grid re-emits every
                // frame.
                self.tile.scheduler.mark_acked(
                    entry.tile_x,
                    entry.tile_y,
                    entry.generation,
                    entry.pass_idx,
                );
                match entry.codec {
                    Codec::Cdf53 => {
                        tracing::debug!(
                            target: "ghostframe::cdf53",
                            tile_x = entry.tile_x,
                            tile_y = entry.tile_y,
                            r#gen = entry.generation,
                            pass_idx = entry.pass_idx,
                            "ack_cdf53_pass"
                        );
                        self.tile.scheduler.record_cdf53_ack(
                            entry.tile_x,
                            entry.tile_y,
                            entry.generation,
                            entry.pass_idx,
                        );
                    }
                    Codec::PalRle => {
                        // PalRle palette bookkeeping, driven by the palette
                        // id the entry carries.
                        if let Some(pid) = entry.palette_id {
                            let pid_usize = pid as usize;
                            // Delivery is about the palette, so it is
                            // recorded for thin emissions too: a thin
                            // one arriving proves the receiver already
                            // had the palette.
                            if !self.tile.palette_table.delivered.contains(pid) {
                                self.tile.palette_table.delivered.insert(pid);
                            }
                            // Two different things were taken at encode time.
                            // The reference (`acquire_or_allocate`) was taken
                            // for every emission, thin or bundled; without
                            // giving it back the slot never returns to
                            // `FreeButCached` and the table fills. The carry
                            // count was raised only for a bundled emission.
                            // Supersession already gave both back and cleared
                            // these flags.
                            if entry.palette_bundled {
                                let cnt = self.tile.palette_table.in_flight_carrying[pid_usize];
                                self.tile.palette_table.in_flight_carrying[pid_usize] =
                                    cnt.saturating_sub(1);
                                if cnt == 0 {
                                    tracing::warn!(
                                        target: "palrle.alloc",
                                        palette_id = pid,
                                        "in_flight_carrying underflow — enqueue/ack pairing bug",
                                    );
                                }
                            }
                            if entry.palette_held
                                && self.tile.palette_table.ref_count[pid_usize] > 0
                            {
                                self.tile.palette_table.release(pid);
                            }
                        }
                    }
                    // mark_acked above is the only scheduler-state
                    // update these need. Listed rather than caught by
                    // `_`: this is the per-codec ACK-side state hook,
                    // and a new codec needing release/refcount work
                    // here would otherwise get none, silently -- the
                    // shape of the PalRle palette-leak bug.
                    //
                    // `Codec::H264` here is a tile-pass codec value, which no
                    // tile pass carries. H.264 frame fragments never reach
                    // this function: `apply_ack_coverage` skips them, and
                    // `apply_h264_acks` releases their probe-cache entries and
                    // feeds the frame tracker.
                    Codec::Solid | Codec::H264 => {}
                }
            }
        }
    }

    /// Route an inbound TILE_NACK envelope (type `0x04`) into the
    /// reliable-tile emitter's `on_nack`. The wire-level NACK entry carries
    /// `(frame_seq, tile_x, tile_y, pass_idx)`, which is the `EmitKey` of the
    /// cached datagram for one tile-pass (a pass is exactly one datagram). Malformed envelopes are silently dropped
    /// (forward-compatible, mirrors `dispatch_ack_datagram`).
    pub(crate) fn dispatch_tile_nack_datagram(&mut self, data: &[u8]) {
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some(inj) = self.hooks.loss.inbound_loss.as_mut()
            && inj.should_drop(data)
        {
            return;
        }
        #[cfg(any(test, feature = "test-loss-injection"))]
        if self.hooks.loss.ignore_tile_nacks {
            return;
        }
        use crate::transport::protocol::TileNackEnvelope;
        let Ok(env) = TileNackEnvelope::decode(data) else {
            return;
        };
        let mut entries: Vec<crate::transport::reliable_emitter::EmitKey> =
            Vec::with_capacity(env.entries.len());
        for e in env.entries {
            // A tile coordinate over 255 names no tile this server sent.
            match (u8::try_from(e.tile_x), u8::try_from(e.tile_y)) {
                (Ok(x), Ok(y)) => entries.push(crate::transport::reliable_emitter::EmitKey::new(
                    e.frame_seq,
                    x,
                    y,
                    e.pass_idx,
                )),
                _ => {
                    self.inbound_diag.nack_entries_out_of_grid =
                        self.inbound_diag.nack_entries_out_of_grid.saturating_add(1);
                }
            }
        }
        // Split the misses by whether the pass is still waiting in the
        // scheduler (not yet sent: the client asked early) or is simply not
        // owed any more (acknowledged, superseded, retired).
        for k in &entries {
            if self.fec.fec_machinery()
                && self
                    .fec
                    .block_table
                    .tile_protected(k.tile_x, k.tile_y, k.pass_idx)
            {
                self.fec.block_tx.nack_on_protected += 1;
            }
            if !self
                .wire
                .reliable_emitter
                .holds_pass(k.tile_x, k.tile_y, k.pass_idx)
            {
                if self
                    .tile
                    .scheduler
                    .refinement_queue_holds_tile(k.tile_x, k.tile_y)
                {
                    self.telemetry.instr.nack_miss_pending += 1;
                } else {
                    self.telemetry.instr.nack_miss_not_owed += 1;
                }
            }
        }
        self.wire.reliable_emitter.on_nack(&entries, now_std());
    }

    #[cfg(test)]
    pub(super) fn dispatch_frame_ack_for_test(&mut self, dg: Vec<u8>) {
        self.dispatch_frame_ack_datagram(&dg);
    }

    /// Handle an H.264 frame acknowledgement (datagram 0x05). An
    /// acked-reference session feeds it to the `RefManager`; every session
    /// counts it. A malformed one is dropped.
    fn dispatch_frame_ack_datagram(&mut self, dg: &[u8]) {
        #[cfg(any(test, feature = "test-loss-injection"))]
        if let Some((inj, from, until)) = self.hooks.loss.frame_ack_loss.as_mut() {
            let now = now_std();
            if now >= *from && now < *until && inj.should_drop(dg) {
                self.hooks.loss.frame_acks_dropped += 1;
                return;
            }
        }
        match crate::transport::protocol::FrameAck::decode(dg) {
            Ok(ack) => {
                self.h264.frame_acks_received = self.h264.frame_acks_received.saturating_add(1);
                self.h264_refs_frame_ack(ack.newest_seq, ack.decoded_mask, ack.refused_mask);
                tracing::debug!(
                    target: LOG_TARGET,
                    newest_seq = ack.newest_seq,
                    decoded_mask = format_args!("{:#018x}", ack.decoded_mask),
                    refused_mask = format_args!("{:#018x}", ack.refused_mask),
                    "frame ack received"
                );
            }
            Err(e) => {
                self.h264.frame_acks_malformed = self.h264.frame_acks_malformed.saturating_add(1);
                tracing::debug!(target: LOG_TARGET, error = %e, "malformed frame ack; dropped");
            }
        }
    }

    /// Route one inbound datagram from `from`.
    ///
    /// Only the HELLO'd session's datagrams are honoured: an ACK or NACK
    /// from anyone else would let an unauthenticated peer release the
    /// retransmit cache or trigger retransmissions. Everything from a
    /// non-live sender is dropped and counted.
    pub(crate) fn dispatch_inbound_datagram(&mut self, from: ConnectionHandle, dg: &[u8]) {
        if !self.is_live(from) {
            self.sessions.non_live_datagram_drops =
                self.sessions.non_live_datagram_drops.saturating_add(1);
            if self.sessions.non_live_datagram_drops == 1
                || self.sessions.non_live_datagram_drops.is_multiple_of(64)
            {
                tracing::warn!(
                    target: LOG_TARGET,
                    ?from,
                    total = self.sessions.non_live_datagram_drops,
                    "datagram from a session that has not sent HELLO; dropped (rate-limited)"
                );
            }
            return;
        }
        // Route by discriminator. TileNack (`TILE_NACK_ENVELOPE`) routes into
        // the reliable-tile emitter; ACK goes to `dispatch_ack_datagram`.
        // An unregistered first byte is counted as unroutable.
        //
        // The kinds are listed rather than caught by `_ =>`: a catch-all
        // once fed every non-NACK kind into the ACK parser and hid a stale
        // `classify_inbound` mapping for months. Listing them forces a
        // decision about where a new inbound type goes.
        use crate::transport::protocol::InboundKind as K;
        match crate::transport::protocol::classify_inbound(dg) {
            K::TileNack => self.dispatch_tile_nack_datagram(dg),
            K::FrameAck => self.dispatch_frame_ack_datagram(dg),
            // FEC v2 rev 6 client feedback (docs/specs/fec-v2/fec-v2-rev6.md
            // §6.2): ACK resolves bundles;
            // the report and the repair request are in `repair_status`.
            K::Ack => self.dispatch_ack_datagram(dg),
            K::LossReport => self.dispatch_loss_report_datagram(dg),
            K::RepairRequest => self.dispatch_repair_request_datagram(dg),
            K::Empty | K::Unknown => {
                self.sessions.unroutable_inbound_datagrams =
                    self.sessions.unroutable_inbound_datagrams.saturating_add(1);
            }
        }
    }
}
