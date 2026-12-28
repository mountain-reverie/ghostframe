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

use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::protocol::Codec;
use ghostframe_protocol::record::{Record, RecordError, TileRecord, parse_record};

use crate::cdf53_coverage::apply_cdf53_arrival;
use crate::cdf53_prevalidate::{prevalidate_cdf53, validate_cdf53};
use crate::event::{Event, PollOutput, TileData};
use crate::pal_rle_decode::prevalidate_pal_rle;
use crate::{ClientCore, MAX_FRAME_DIMENSION};
use ghostframe_protocol::tile::TILE_SIZE;

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant as ClockInstant;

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
    /// bounded: `u16`).
    pub(crate) fn tile_in_grid(&self, tile_x: u16, tile_y: u16) -> bool {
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
        let inside = |x: u16, y: u16| match dims {
            Some((w, h)) => {
                (x as u32) < w.div_ceil(TILE_SIZE) && (y as u32) < h.div_ceil(TILE_SIZE)
            }
            None => true,
        };
        self.cdf53_coverage.retain(|&(x, y), _| inside(x, y));
        self.pending_nacks.retain(|&(_, y, x), _| inside(x, y));
    }

    /// Vet a FRAME_DIMENSIONS record's size. Anything outside
    /// `1..=MAX_FRAME_DIMENSION` per axis is dropped: the value is a network
    /// `u32` that renderers turn into texture allocations.
    fn accept_frame_dimensions(&mut self, width: u32, height: u32, events: &mut Vec<Event>) {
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
        self.decode_payload_events(events, now_us)
    }

    /// Decode payload events inline for [`TileDelivery::Decoded`] when
    /// capture is enabled, recording the CPU tile decode stage for the first
    /// payload/ready pair of each frame. Off path is the old filter chain and
    /// reads no clock.
    pub(crate) fn decode_payload_events(&mut self, events: Vec<Event>, now_us: u64) -> Vec<Event> {
        if self.decoder.is_none() {
            return events;
        }
        if !self.trace_capture {
            return match self.decoder.as_mut() {
                Some(decoder) => events
                    .into_iter()
                    .filter_map(|event| decoder.decode(event))
                    .collect(),
                None => events,
            };
        }
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            let payload = if let Event::TilePayload { frame_seq, .. } = &event {
                #[cfg(not(target_arch = "wasm32"))]
                let start = ClockInstant::now();
                #[cfg(target_arch = "wasm32")]
                let start = self.trace_now_us();
                self.trace_marks.note_decode_start(
                    *frame_seq,
                    now_us,
                    crate::trace::TraceDecoder::CpuTile,
                );
                Some((*frame_seq, start))
            } else {
                None
            };
            let decoded = self
                .decoder
                .as_mut()
                .and_then(|decoder| decoder.decode(event));
            if let Some(decoded) = decoded {
                if let Some((frame_seq, start)) = payload
                    && let Event::TileReady {
                        frame_seq: ready_seq,
                        ..
                    } = &decoded
                    && *ready_seq == frame_seq
                {
                    #[cfg(not(target_arch = "wasm32"))]
                    let elapsed_us = Some(
                        u64::try_from(
                            ClockInstant::now()
                                .saturating_duration_since(start)
                                .as_micros(),
                        )
                        .unwrap_or(u64::MAX),
                    );
                    #[cfg(target_arch = "wasm32")]
                    let elapsed_us = start
                        .zip(self.trace_now_us())
                        .map(|(start, end)| end.saturating_sub(start));
                    if let Some(elapsed_us) = elapsed_us {
                        self.trace_marks.note_decode_end(
                            frame_seq,
                            now_us.saturating_add(elapsed_us),
                            crate::trace::TraceDecoder::CpuTile,
                        );
                    }
                }
                out.push(decoded);
            }
        }
        out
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
                | Event::InputEcho(_)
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
        for rec in records {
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

    /// Dispatch one record (the bytes after its `len`) on its kind byte.
    fn handle_datagram_payloads(&mut self, bytes: &[u8], now_us: u64) -> Vec<Event> {
        let mut events = Vec::new();
        let record = match parse_record(bytes) {
            Ok(r) => r,
            // A zero-length record names nothing.
            Err(RecordError::Empty) => return events,
            Err(_) => {
                // The bundle is ACKed, so tell the server the record is unusable.
                self.records_malformed = self.records_malformed.saturating_add(1);
                self.reject_current_record();
                return events;
            }
        };
        match record {
            Record::Tile(t) => {
                self.datagrams_tile = self.datagrams_tile.saturating_add(1);
                self.note_trace_datagram(t.frame_seq, now_us, crate::trace::TraceCodec::Tile);
                self.handle_source_tile(&t, now_us, Provenance::Received, &mut events);
            }
            Record::H264Fragment(f) => {
                // Counted on the branch that classifies it, not alongside it,
                // so the count cannot disagree with the path taken.
                self.datagrams_frame = self.datagrams_frame.saturating_add(1);
                self.note_trace_datagram(f.frame_seq, now_us, crate::trace::TraceCodec::H264);
                self.handle_frame_fragment(&f, now_us, &mut events);
            }
            Record::FrameDimensions {
                width,
                height,
                frame_seq: _,
            } => self.accept_frame_dimensions(width, height, &mut events),
            Record::Eviction { reason } => events.push(Event::Evicted { reason }),
            // Best-effort metadata: a frame without it, or with one that
            // cannot be read, is drawn all the same.
            Record::FrameInfo { frame_seq, body } => match FrameInfo::parse(frame_seq, body) {
                Ok(info) => self.note_frame_info(&info, &mut events),
                Err(_) => {
                    self.records_malformed = self.records_malformed.saturating_add(1);
                }
            },
            // A kind this build skips: counted, nothing drawn, nothing
            // rejected (the sender is newer, not wrong).
            Record::Reserved { .. } => {
                self.records_reserved = self.records_reserved.saturating_add(1);
            }
            Record::Unknown { .. } => {
                self.records_unknown = self.records_unknown.saturating_add(1);
            }
        }
        events
    }

    /// Core per-source-tile pipeline (`handleSourceTileDatagram`).
    fn handle_source_tile(
        &mut self,
        t: &TileRecord<'_>,
        now_us: u64,
        provenance: Provenance,
        events: &mut Vec<Event>,
    ) {
        // The bundle, not the record, is what was rebuilt.
        let provenance = match self.current_record {
            Some(c) if c.rebuilt => Provenance::Rebuilt,
            _ => provenance,
        };
        let frame_seq = t.frame_seq;

        // Validate what the wire claims before it can size anything. These
        // drop before the ACK on purpose: a tile refused here (for example
        // one from a larger frame whose dimensions record has not arrived
        // yet) is then retransmitted rather than counted delivered.
        if !self.tile_in_grid(t.tile_x, t.tile_y) {
            // The bundle is ACKed, so tell the server the record is unusable.
            self.reject_current_record();
            return;
        }

        // `FecRx` ACKs per bundle on arrival; there is no per-record ACK.

        // The newest label the wire has delivered. Only datagrams QUIC
        // authenticated count: a rebuilt one is derived from them and is what
        // this is the yardstick for. See `label_runs_ahead`.
        if provenance == Provenance::Received {
            let advance = match self.newest_received_label {
                None => true,
                Some(newest) => crate::cdf53_coverage::frame_seq_is_newer(frame_seq, newest),
            };
            if advance {
                self.newest_received_label = Some(frame_seq);
            }
        }

        self.deliver_tile(t, now_us, events);
    }

    /// Tell the server the record being dispatched is unusable.
    pub(crate) fn reject_current_record(&mut self) {
        if let Some(ctx) = self.current_record {
            self.fec.content_rejected(ctx.bundle_seq, ctx.record_idx);
        }
    }

    /// Decode one tile pass and hand it up, dispatching by codec.
    fn deliver_tile(&mut self, th: &TileRecord<'_>, now_us: u64, events: &mut Vec<Event>) {
        let (frame_seq, payload) = (th.frame_seq, th.payload);
        let tx = th.tile_x;
        let ty = th.tile_y;
        let generation = th.generation;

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
                self.note_trace_ready(frame_seq, now_us, crate::trace::TraceCodec::Tile);
                self.repaint_hold.supersede((tx, ty), frame_seq);
                events.push(Event::TilePayload {
                    frame_seq,
                    tile_x: tx,
                    tile_y: ty,
                    generation,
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
                        self.note_trace_ready(frame_seq, now_us, crate::trace::TraceCodec::Tile);
                        self.repaint_hold.supersede((tx, ty), frame_seq);
                        events.push(Event::TilePayload {
                            frame_seq,
                            tile_x: tx,
                            tile_y: ty,
                            generation,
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
                        generation,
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
                    prevalidate_cdf53(payload, generation, th.pass).map(|pre| Cdf53Pass::Planes {
                        bit_planes: pre.bit_planes,
                        present_passes: pre.present_passes,
                    })
                };
                let ok = result.is_ok();
                let present_passes = result.as_ref().ok().and_then(Cdf53Pass::present_passes);
                let outcome = apply_cdf53_arrival(
                    prev,
                    generation,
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
                        // accumulation on the 16-bit generation alone, so it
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
                        self.note_trace_ready(frame_seq, now_us, crate::trace::TraceCodec::Tile);
                        let ev = Event::TilePayload {
                            frame_seq,
                            tile_x: tx,
                            tile_y: ty,
                            generation,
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
            // H264 tile codec: no per-tile RGBA path here.
            Codec::H264 => {}
        }
    }
}
