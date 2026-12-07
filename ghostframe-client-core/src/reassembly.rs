// SPDX-License-Identifier: MIT OR Apache-2.0
//! Full per-datagram reassembly pipeline.
//!
//! Ports the datagram receive loop (`main.ts` ~1280-1421),
//! `handleSourceTileDatagram` (~1099-1276) and `finishAssembly` (~464-751)
//! from `ghostframe-web-client/src/main.ts`. The order of operations here
//! matches that reference exactly.
//!
//! Safety: nothing in this path may panic on malformed or hostile input.
//! All header decodes are fallible and short-circuit; all indexing goes
//! through `get`/bounds checks; no `unwrap` touches attacker-controlled data.

use ghostframe_protocol::protocol::{
    Codec, DATAGRAM_HEADER_SIZE, FRAME_DIMENSIONS_SENTINEL_X, FRAME_DIMENSIONS_SENTINEL_Y,
    TILE_DATAGRAM_FLAG, TILE_HEADER_SIZE, TileHeader, decode_tile_datagram, is_tile_datagram,
};

use crate::cdf53_coverage::apply_cdf53_arrival;
use crate::cdf53_prevalidate::{prevalidate_cdf53, validate_cdf53};
use crate::event::{Event, PollOutput, TileData};
use crate::pal_rle_decode::prevalidate_pal_rle;
use crate::{ClientCore, MAX_FRAME_DIMENSION};
use ghostframe_protocol::tile::TILE_SIZE;

/// A CDF 5/3 pass that passed validation, in the form it will be emitted.
enum Cdf53Pass {
    Planes {
        bit_planes: Vec<u8>,
        present_passes: Option<u16>,
    },
    Wire {
        streams: Vec<u8>,
        present_passes: Option<u16>,
    },
}

impl Cdf53Pass {
    fn present_passes(&self) -> Option<u16> {
        match self {
            Cdf53Pass::Planes { present_passes, .. } | Cdf53Pass::Wire { present_passes, .. } => {
                *present_passes
            }
        }
    }
}

/// Minimum bytes that carry a full tile header stack.
const TILE_MIN: usize = DATAGRAM_HEADER_SIZE + TILE_HEADER_SIZE; // 24

/// How a source tile datagram came to be in hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provenance {
    /// It came off the wire, just now.
    Received,
    /// It was rebuilt by FEC from the rest of its bundle.
    Rebuilt,
}

impl ClientCore {
    /// Whether tile `(tile_x, tile_y)` lies inside the grid of the last
    /// accepted frame size. With no size yet there is no grid to check
    /// against, so the tile is let through (the coordinate space is still
    /// bounded: `u8`, minus the two sentinel values).
    pub(crate) fn tile_in_grid(&self, tile_x: u8, tile_y: u8) -> bool {
        match self.frame_dims {
            Some((w, h)) => {
                (tile_x as u32) < w.div_ceil(TILE_SIZE) && (tile_y as u32) < h.div_ceil(TILE_SIZE)
            }
            None => true,
        }
    }

    /// Drop everything keyed to tiles that a new grid no longer contains.
    fn purge_outside_grid(&mut self) {
        let dims = self.frame_dims;
        let inside = |x: u8, y: u8| match dims {
            Some((w, h)) => {
                (x as u32) < w.div_ceil(TILE_SIZE) && (y as u32) < h.div_ceil(TILE_SIZE)
            }
            None => true,
        };
        self.cdf53_coverage.retain(|&(x, y), _| inside(x, y));
        self.pending_nacks.retain(|&(_, y, x), _| inside(x, y));
    }

    /// Parse and vet a frame-dimensions payload. Anything outside
    /// `1..=MAX_FRAME_DIMENSION` per axis is dropped: the value is a network
    /// `u32` that renderers turn into texture allocations.
    fn accept_frame_dimensions(&mut self, payload: &[u8], events: &mut Vec<Event>) {
        if payload.len() < 8 {
            return;
        }
        let width = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let height = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        if !(1..=MAX_FRAME_DIMENSION).contains(&width)
            || !(1..=MAX_FRAME_DIMENSION).contains(&height)
        {
            return;
        }
        let changed = self.frame_dims != Some((width, height));
        self.frame_dims = Some((width, height));
        if changed {
            self.repaint_hold.clear();
            self.purge_outside_grid();
        }
        events.push(Event::FrameDimensions { width, height });
    }

    /// Feed one received datagram. Returns decode/render events.
    ///
    /// Tiles always come out of the protocol handling as payloads; in
    /// `TileDelivery::Decoded` mode they are then decoded to pixels here,
    /// by the same [`crate::TileDecoder`] a consumer can run elsewhere.
    pub fn handle_datagram(&mut self, bytes: &[u8], now_us: u64) -> Vec<Event> {
        let events = self.handle_framed_datagram(bytes, now_us);
        self.stats.local.counters.rx_bytes = self
            .stats
            .local
            .counters
            .rx_bytes
            .saturating_add(bytes.len() as u64);
        self.tally_events(&events);
        match self.decoder.as_mut() {
            Some(decoder) => events
                .into_iter()
                .filter_map(|e| decoder.decode(e))
                .collect(),
            None => events,
        }
    }

    /// Count what a datagram produced for the stats panel's codec mix.
    /// Runs on the payload events, before the pixel decode turns them into
    /// `TileReady`, so `Decoded` and `Payload` delivery count the same.
    /// Decode errors the pixel decoder produces after this step (`Decoded`
    /// delivery) are not counted, so "Decode errors" undercounts there.
    pub(crate) fn tally_events(&mut self, events: &[Event]) {
        let c = &mut self.stats.local.counters;
        for e in events {
            match e {
                Event::TilePayload { data, .. } => match data {
                    TileData::Solid(_) => c.tiles_solid = c.tiles_solid.saturating_add(1),
                    TileData::PalRle { .. } => c.tiles_palrle = c.tiles_palrle.saturating_add(1),
                    TileData::Cdf53 { .. } | TileData::Cdf53Wire { .. } => {
                        c.passes_cdf53 = c.passes_cdf53.saturating_add(1)
                    }
                },
                Event::NeedsH264 { payload, .. } => {
                    c.frames_h264 = c.frames_h264.saturating_add(1);
                    c.h264_bytes = c.h264_bytes.saturating_add(payload.len() as u64);
                }
                Event::DecodeError { .. } => c.decode_errors = c.decode_errors.saturating_add(1),
                Event::TileReady { .. }
                | Event::FrameDimensions { .. }
                | Event::PaletteUpdated { .. }
                | Event::Evicted { .. } => {}
            }
        }
    }

    /// FEC v2 framing: unbundle through `FecRx`, dispatch each record as a
    /// today-format datagram, then drain what `FecRx` queued.
    fn handle_framed_datagram(&mut self, bytes: &[u8], now_us: u64) -> Vec<Event> {
        let batch = self.fec.on_datagram(bytes, now_us);
        let (records, rebuilt) = (batch.records, batch.rebuilt);
        let mut events = Vec::new();
        // One FEC recovery per rebuilt bundle, not per record.
        let mut counted: Vec<u32> = Vec::new();
        for rec in records {
            if rec.rebuilt && !counted.contains(&rec.bundle_seq) {
                counted.push(rec.bundle_seq);
                self.loss_tracker.on_fec_recovery();
            }
            self.current_record = Some(crate::RecordCtx {
                bundle_seq: rec.bundle_seq,
                record_idx: rec.record_idx,
                rebuilt: rec.rebuilt,
            });
            events.extend(self.handle_datagram_payloads(&rec.bytes, now_us));
            self.current_record = None;
        }
        // After the dispatch loop: a record refused above has queued its
        // CONTENT_REJECTED, which must precede the RECOVERED for its bundle.
        self.fec.recovered(&rebuilt);
        self.drain_fec();
        events
    }

    fn handle_datagram_payloads(&mut self, bytes: &[u8], now_us: u64) -> Vec<Event> {
        let mut events = Vec::new();

        // 1. Empty -> ignore.
        if bytes.is_empty() {
            return events;
        }

        // 2. Shorter than every header below -> ignore.
        if bytes.len() < 20 {
            return events;
        }

        // 3. Not a tile datagram -> H.264 full-frame reassembly path. Its floor
        //    is the frame header, not the tile stack: the last fragment of an
        //    access unit can carry 0 or 1 payload bytes (22 or 23 bytes on the
        //    wire), and dropping it would stall the frame forever.
        if !is_tile_datagram(bytes) {
            if bytes.len() < ghostframe_protocol::protocol::FRAME_HEADER_SIZE {
                return events;
            }
            // Counted on the branch that classifies it, not alongside it, so
            // the count cannot disagree with the path taken.
            self.datagrams_frame = self.datagrams_frame.saturating_add(1);
            self.handle_frame_datagram(bytes, now_us, &mut events);
            return events;
        }

        // Too-short tile (< 24) -> drop.
        if bytes.len() < TILE_MIN {
            return events;
        }

        // 4. Tile datagram.
        self.datagrams_tile = self.datagrams_tile.saturating_add(1);
        self.handle_source_tile(bytes, now_us, Provenance::Received, &mut events);

        events
    }

    /// Core per-source-tile pipeline (`handleSourceTileDatagram`).
    fn handle_source_tile(
        &mut self,
        bytes: &[u8],
        now_us: u64,
        provenance: Provenance,
        events: &mut Vec<Event>,
    ) {
        // The bundle, not the record, is what was rebuilt.
        let provenance = match self.current_record {
            Some(c) if c.rebuilt => Provenance::Rebuilt,
            _ => provenance,
        };
        if bytes.len() < TILE_MIN {
            self.reject_current_record();
            return;
        }
        let (dh, th, payload) = match decode_tile_datagram(bytes) {
            Ok(x) => x,
            Err(_) => {
                self.reject_current_record();
                return;
            }
        };
        let frame_seq = dh.frame_seq & !TILE_DATAGRAM_FLAG;

        let is_frame_dims_sentinel =
            th.tile_x == FRAME_DIMENSIONS_SENTINEL_X && th.tile_y == FRAME_DIMENSIONS_SENTINEL_Y;
        // Eviction notices use their own sentinel coordinates (0xFE, 0xFE),
        // distinct from the frame-dimensions sentinel (0xFF, 0xFF) -- see
        // `ghostframe_protocol::eviction`. Folded into `is_sentinel` so an
        // eviction notice is neither ACKed as tile content (below) nor
        // treated as a `Codec::Skip` tile at (254, 254) that falls through
        // into assembly.
        let is_eviction_sentinel = th.tile_x == ghostframe_protocol::eviction::EVICTION_SENTINEL_X
            && th.tile_y == ghostframe_protocol::eviction::EVICTION_SENTINEL_Y;
        let is_sentinel = is_frame_dims_sentinel || is_eviction_sentinel;

        // Sentinels are sent around the emitter and carry the capture
        // clock in `timestamp_us`, not the emit stamp tile datagrams do, so
        // their spacing means nothing next to a tile datagram's.
        //
        // A datagram rebuilt by FEC carries a real emit stamp but has no
        // arrival to set against it: `now_us` is when the repair turned up,
        // which can be a whole quiet spell after it was sent.
        if is_sentinel || provenance == Provenance::Rebuilt {
            self.loss_tracker.on_datagram(now_us);
        } else {
            self.loss_tracker
                .on_datagram_sent_at(now_us, dh.timestamp_us);
        }

        // Validate what the wire claims before it can size anything. These
        // drop before the ACK on purpose: a tile refused here (for example
        // one from a larger frame whose dimensions datagram has not arrived
        // yet) is then retransmitted rather than counted delivered.
        //
        // A tile pass is one datagram (no payload exceeds `MAX_TILE_PAYLOAD`),
        // so a tile claiming any other fragment count, or any index but the
        // first, is hostile or from a server that no longer exists: refused,
        // never stored.
        if !is_sentinel
            && (dh.frag_total != 1 || dh.frag_idx != 0 || !self.tile_in_grid(th.tile_x, th.tile_y))
        {
            // The bundle is ACKed, so tell the server the record is unusable.
            self.reject_current_record();
            return;
        }

        // `FecRx` ACKs per bundle on arrival; there is no per-record ACK.

        // The newest label the wire has delivered. Only datagrams QUIC
        // authenticated count: a rebuilt one is derived from them and is what
        // this is the yardstick for. See `label_runs_ahead`.
        if !is_sentinel && provenance == Provenance::Received {
            let advance = match self.newest_received_label {
                None => true,
                Some(newest) => crate::cdf53_coverage::frame_seq_is_newer(frame_seq, newest),
            };
            if advance {
                self.newest_received_label = Some(frame_seq);
            }
        }

        // Frame-dimensions sentinel (0xFF, 0xFF) with >= 8-byte payload, and
        // eviction sentinel (0xFE, 0xFE) with a 1-byte payload. Both are
        // always single-datagram and handled inline.
        if is_sentinel {
            if is_frame_dims_sentinel {
                self.accept_frame_dimensions(payload, events);
            } else if is_eviction_sentinel
                && let Some(reason) = ghostframe_protocol::eviction::parse_eviction(bytes)
            {
                events.push(Event::Evicted { reason });
            }
            return;
        }

        // Codec::Skip -> return with no side effects beyond ACK/eviction.
        // main.ts:1224-1226.
        if th.codec == Codec::Skip {
            return;
        }

        self.deliver_tile(frame_seq, &th, payload, now_us, events);
    }

    /// Tell the server the record being dispatched is unusable.
    pub(crate) fn reject_current_record(&mut self) {
        if let Some(ctx) = self.current_record {
            self.fec.content_rejected(ctx.bundle_seq, ctx.record_idx);
        }
    }

    /// Decode one tile pass and hand it up, dispatching by codec.
    fn deliver_tile(
        &mut self,
        frame_seq: u32,
        th: &TileHeader,
        payload: &[u8],
        now_us: u64,
        events: &mut Vec<Event>,
    ) {
        let tx = th.tile_x;
        let ty = th.tile_y;

        // Every codec stops at its payload here; the pixel decode, if this
        // core does it at all, runs on the result (see `handle_datagram`).
        match th.codec {
            Codec::Solid => {
                let Ok(quad) = <[u8; 4]>::try_from(payload) else {
                    // Wire-derived: a malformed Solid payload must not panic.
                    // main.ts only ever painted Solid when the payload was
                    // exactly 4 bytes; mirror that by dropping the tile
                    // silently rather than crashing.
                    return;
                };
                self.repaint_hold.supersede((tx, ty), frame_seq);
                events.push(Event::TilePayload {
                    frame_seq,
                    tile_x: tx,
                    tile_y: ty,
                    generation: th.generation,
                    data: TileData::Solid(quad),
                });
            }
            Codec::PalRle => {
                match prevalidate_pal_rle(payload, &self.palette_shadow) {
                    Ok(validated) => {
                        // Apply the upsert exactly as decode_pal_rle_tile does.
                        // It is protocol state, and palrle_decode.wgsl decodes
                        // against this table — skipping it leaves the shader on
                        // a stale palette, which shows as wrong colours.
                        if let Some(upsert) = &validated.palette_upsert {
                            let reported: Vec<[u8; 4]> = upsert
                                .chunks_exact(4)
                                .take(validated.count as usize)
                                .map(|c| [c[0], c[1], c[2], c[3]])
                                .collect();
                            self.palette_shadow
                                .put(validated.palette_id, validated.count);
                            events.push(Event::PaletteUpdated {
                                palette_id: validated.palette_id,
                                colors: reported,
                            });
                        }
                        self.repaint_hold.supersede((tx, ty), frame_seq);
                        events.push(Event::TilePayload {
                            frame_seq,
                            tile_x: tx,
                            tile_y: ty,
                            generation: th.generation,
                            data: TileData::PalRle {
                                palette_id: validated.palette_id,
                                count: validated.count,
                                indices: validated.indices,
                                wire_flags: validated.wire_flags,
                            },
                        });
                    }
                    Err(code) => {
                        if let Some(msg) =
                            self.decode_error_batcher
                                .report(Codec::PalRle, tx, ty, code, now_us)
                        {
                            self.outbox.push_back(PollOutput::Stream(msg));
                        }
                        events.push(Event::DecodeError {
                            codec: Codec::PalRle,
                            tile_x: tx,
                            tile_y: ty,
                            code,
                        });
                    }
                }
            }
            Codec::Cdf53 => {
                // A pass from a generation older than the one this tile is
                // already accumulating is stale -- the server superseded that
                // content -- and must not reach the integrator. Integrating it
                // mixes coefficients from two different pictures, which is
                // exactly what left a tile rendering wrong forever in the
                // supersede reproduction: its sequence was
                // `gen0 p0..p13, gen1 p0, gen0 p12, gen1 p1..p13`, and that
                // one late `gen0 p12` corrupted the generation-1 image.
                //
                // Checked here rather than only in `apply_cdf53_arrival`
                // because coverage bookkeeping and rendering are separate
                // consumers; fixing the bookkeeping alone stopped the
                // spurious NACKs and left the pixels wrong.
                //
                // A label implausibly far ahead of everything received off
                // the wire is dropped before it can be believed, and a held
                // entry that has aged out is treated as absent. See
                // `label_runs_ahead` and `label_expired`.
                if crate::cdf53_coverage::label_runs_ahead(frame_seq, self.newest_received_label) {
                    // Withholds the ACK without framing (the server resends).
                    self.reject_current_record();
                    return;
                }
                let prev = self.cdf53_coverage.get(&(tx, ty)).copied().filter(|e| {
                    !crate::cdf53_coverage::label_expired(e.frame_seq, self.newest_received_label)
                });
                if let Some(entry) = prev
                    && crate::cdf53_coverage::arrival_is_stale(
                        entry.generation,
                        entry.frame_seq,
                        th.generation,
                        frame_seq,
                    )
                {
                    return;
                }

                // In wire mode (Payload delivery only) the expansion is left
                // to the consumer: validate, and keep the framed streams.
                let wire = self.delivers_cdf53_wire();
                let result: Result<Cdf53Pass, _> = if wire {
                    validate_cdf53(payload, th.pass).map(|info| Cdf53Pass::Wire {
                        streams: payload[info.streams].to_vec(),
                        present_passes: info.present_passes,
                    })
                } else {
                    prevalidate_cdf53(payload, th.generation, th.pass).map(|pre| {
                        Cdf53Pass::Planes {
                            bit_planes: pre.bit_planes,
                            present_passes: pre.present_passes,
                        }
                    })
                };
                let ok = result.is_ok();
                let present_passes = result.as_ref().ok().and_then(Cdf53Pass::present_passes);
                let outcome = apply_cdf53_arrival(
                    prev,
                    th.generation,
                    th.pass,
                    frame_seq,
                    now_us,
                    ok,
                    present_passes,
                );
                if outcome.committed {
                    self.cdf53_coverage.insert((tx, ty), outcome.entry);
                }

                for p in outcome.nack_passes {
                    // Coverage NACKs are routed through the debounced
                    // pending-NACK queue (main.ts `queuePassNack`,
                    // ~618-629), not straight to the NACK batcher: the
                    // debounce flush re-checks live coverage right before
                    // sending, in case the pass arrived validly in the
                    // meantime. Dispatch itself carries frag_idx = 0
                    // (main.ts:830-838).
                    self.queue_pass_nack(frame_seq, tx, ty, p, now_us);
                }

                match result {
                    Ok(pre) => {
                        // No accumulation here: the pixel decode (CPU
                        // `TileDecoder` or the GPU grid in
                        // shaders/client/cdf53_reconstruct.wgsl) does it.
                        //
                        // `new_generation`: the pixel decode keys its
                        // accumulation on the 4-bit generation alone, so it
                        // cannot see a new generation that reuses the number.
                        let new_generation = outcome.new_generation;
                        let data = match pre {
                            Cdf53Pass::Planes {
                                bit_planes,
                                present_passes,
                            } => TileData::Cdf53 {
                                pass_idx: th.pass,
                                bit_planes,
                                present_passes,
                                new_generation,
                            },
                            Cdf53Pass::Wire {
                                streams,
                                present_passes,
                            } => TileData::Cdf53Wire {
                                pass_idx: th.pass,
                                streams,
                                present_passes,
                                new_generation,
                            },
                        };
                        let ev = Event::TilePayload {
                            frame_seq,
                            tile_x: tx,
                            tile_y: ty,
                            generation: th.generation,
                            data,
                        };
                        // A marked (repaint) generation is held until it is
                        // complete; everything else passes straight through.
                        // After the bookkeeping above, so ACKs, NACKs and the
                        // tail sweep see held passes as received.
                        events.extend(self.repaint_hold.offer(
                            (tx, ty),
                            th.repaint,
                            new_generation,
                            th.pass,
                            present_passes,
                            ev,
                            now_us,
                        ));
                    }
                    Err(code) => {
                        self.reject_current_record();
                        if let Some(msg) =
                            self.decode_error_batcher
                                .report(Codec::Cdf53, tx, ty, code, now_us)
                        {
                            self.outbox.push_back(PollOutput::Stream(msg));
                        }
                        events.push(Event::DecodeError {
                            codec: Codec::Cdf53,
                            tile_x: tx,
                            tile_y: ty,
                            code,
                        });
                    }
                }
            }
            // H264 tile codec + Skip: no per-tile RGBA path here.
            Codec::H264 | Codec::Skip => {}
        }
    }
}
