// SPDX-License-Identifier: MIT OR Apache-2.0
//! ## Catch-all match arms
//!
//! `clippy::wildcard_enum_match_arm` is on for non-test code in this crate.
//! A `_ =>` arm that silently absorbs unknown variants has twice hidden real
//! defects here: a wrong classifier that stood for three months, and inbound
//! routing that fed every non-NACK datagram to the ACK parser. Listing the
//! variants makes adding one a compile error at every site that must decide
//! about it.
//!
//! Wildcards that fail *loudly* (`other => panic!(...)` in a test) are fine,
//! which is why the lint is scoped to `not(test)`. A wildcard that is
//! genuinely required -- a foreign enum we do not control -- takes a local
//! `#[allow]` with a reason, so every exception is a decision on the record.
#![cfg_attr(not(test), warn(clippy::wildcard_enum_match_arm))]

pub mod cdf53_coverage;
pub mod cdf53_prevalidate;
pub mod cdf53_tile_state;
pub mod decode_error_batcher;
pub mod echo;
mod event;
pub mod fec_rx;
mod frame_assembly;
pub mod h264_gate;
pub mod input;
pub mod loss_tracker;
pub mod nack_batcher;
pub mod pal_rle_decode;
pub mod palette_shadow;
mod reassembly;
mod repaint_hold;
pub mod stats;
mod stats_local;
pub mod tile_decoder;
pub mod tile_out;
pub mod trace;
pub mod wire_loss;
pub use cdf53_coverage::CoverageEntry;
pub use event::{DecodeErrorCode, Event, PollOutput, TileData, TileKey};
pub use ghostframe_protocol::feedback_stream::ResetReason;
pub use ghostframe_protocol::stats::{MetricGroup, MetricKind};
pub use h264_gate::{H264Gate, H264Outcome, RefuseCause, ResetCause, Verdict};
pub use repaint_hold::RepaintHoldStats;
pub use stats::{ClientStats, GroupView, RowView, StatsView};
pub use tile_decoder::{BatchStep, TileDecoder};
pub use tile_out::{Decoded, NoSlots, TILE_BYTES, TILE_ROW_BYTES, TileOut, TileSink};
pub use wire_loss::WireLossStats;

use std::collections::{HashMap, VecDeque};

use decode_error_batcher::DecodeErrorBatcher;
use frame_assembly::FrameAssembly;
use nack_batcher::{NackBatcher, NackEntry};
use palette_shadow::PaletteShadow;

/// Coverage-NACK debounce window (main.ts:806, `NACK_DEBOUNCE_MS`).
const NACK_DEBOUNCE_US: u64 = 50_000;

/// Tail-fallback stall threshold (main.ts:807, `TAIL_FALLBACK_MS`).
const TAIL_FALLBACK_US: u64 = 1_500_000;

/// How many tail sweeps a tile gets before the client stops asking.
///
/// Each sweep re-requests every pass the tile is missing. Six of them spans
/// `6 * TAIL_SWEEP_INTERVAL_US` = 3 s of continued silence after the
/// `TAIL_FALLBACK_US` grace period, which is ample for a path that is merely
/// slow. Beyond that the passes are not coming, and continuing to ask costs
/// the server a lookup and a futile retransmission every 500 ms forever.
const MAX_TAIL_SWEEP_ATTEMPTS: u8 = 6;

/// Tail-sweep scan cadence (main.ts:808, `TAIL_SWEEP_INTERVAL_MS`).
const TAIL_SWEEP_INTERVAL_US: u64 = 500_000;

/// Largest frame dimension (either axis, in pixels) the core will pass on.
///
/// A `FrameDimensions` event is a network `u32` that drives texture and
/// buffer allocation in every renderer, so the core refuses anything larger
/// instead of trusting each renderer to. 8192 covers 4K, dual-screen layouts
/// (7680x2160 side by side, 3840x4320 stacked) and 8K, with headroom; it is
/// also the largest 2D texture most GPUs accept. Renderers add their own
/// clamp against this same value as belt and braces.
pub const MAX_FRAME_DIMENSION: u32 = 8192;

pub use ghostframe_protocol::protocol::{MAX_FRAME_FRAGMENTS, MAX_H264_ACCESS_UNIT_BYTES};

/// Snapshot of reassembly occupancy, for diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssemblyStats {
    pub frame_assemblies: usize,
}

/// One coverage NACK awaiting the debounce window (main.ts:815, `PendingNack`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingNack {
    pub frame_seq: u32,
    pub tile_x: u16,
    pub tile_y: u16,
    pub pass_idx: u8,
}

/// Whether the core decodes tiles to pixels, or stops after validation and
/// hands the payload up.
///
/// The browser decodes on the GPU (`ghostframe-render`, WGSL compute
/// shaders), so it wants validated payloads, not RGBA. Native
/// and headless consumers want pixels. One core, two consumers — not two
/// implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TileDelivery {
    /// Decode to RGBA and emit `Event::TileReady`. The default, because it is
    /// what every existing consumer expects.
    #[default]
    Decoded,
    /// Stop after reassembly, prevalidation and generation
    /// checks; emit the undecoded bytes instead.
    Payload,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ClientConfig {
    /// The client decodes H.264 and sends the H.264 feedback (frame acks and
    /// reset requests): advertised as HELLO `CAP_H264` (0x01). One bit covers
    /// both: the server serves a client without it the tile codec. Defaults to
    /// `false`.
    pub supports_h264: bool,
    /// See [`TileDelivery`]. Defaults to `Decoded`.
    pub tile_delivery: TileDelivery,
    /// In `Payload` mode, emit CDF 5/3 passes as `TileData::Cdf53Wire`
    /// (validated, still RLE-coded) instead of `TileData::Cdf53`, leaving the
    /// expansion to the consumer's [`TileDecoder`]. For a client whose
    /// network thread is its bottleneck. Defaults to `false`; ignored in
    /// `Decoded` mode, which expands inline.
    pub cdf53_wire: bool,
    /// What the client knows about its own display. `None` if the client
    /// cannot determine it, in which case no DisplayInfo message is sent.
    pub display: Option<ClientDisplay>,
}

/// What the client knows about its own display. Deliberately NOT named
/// `DisplayInfo` -- that name belongs to the wire message in
/// `ghostframe-lib`, and client-core cannot depend on the server crate, so
/// two same-named types in different crates would read as one type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientDisplay {
    pub max_width: u16,
    pub max_height: u16,
    /// Thousandths: 1000 = 1.0.
    pub scale_milli: u16,
    /// Advisory only -- see the module docs on why scale is authoritative.
    pub mm_width: u16,
    pub mm_height: u16,
}

/// Where the record being dispatched came from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RecordCtx {
    pub(crate) bundle_seq: u32,
    pub(crate) record_idx: u8,
    pub(crate) rebuilt: bool,
}

/// Test support: one rev 6 PLAIN frame carrying `records` as `bundle_seq`.
/// Every datagram a `ClientCore` accepts is a frame, so a test that feeds the
/// core a bare record wraps it with this.
#[doc(hidden)]
pub fn frame_plain(bundle_seq: u32, records: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for r in records {
        ghostframe_protocol::fec::frame::push_record(&mut body, r);
    }
    ghostframe_protocol::fec::frame::PlainFrame {
        bundle_seq,
        records: &body,
    }
    .encode()
}

/// Test support: [`frame_plain`] with one record and a `bundle_seq` taken from
/// a per-thread counter, for tests that feed the core one bare record at a
/// time and do not care which bundle it travelled in.
#[doc(hidden)]
pub fn frame_one(record: impl AsRef<[u8]>) -> Vec<u8> {
    thread_local! {
        static NEXT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let seq = NEXT.with(|n| {
        let v = n.get();
        n.set(v.wrapping_add(1));
        v
    });
    frame_plain(seq, &[record.as_ref()])
}

pub struct ClientCore {
    /// FEC v2 framing state: every incoming datagram is an FEC frame.
    pub(crate) fec: fec_rx::FecRx,
    /// The record `handle_datagram_payloads` is currently handling.
    pub(crate) current_record: Option<RecordCtx>,
    pub(crate) outbox: VecDeque<PollOutput>,
    /// Frame size last accepted from the server, if any. Tile coordinates
    /// are validated against the grid it implies.
    pub(crate) frame_dims: Option<(u32, u32)>,
    pub(crate) nack_batcher: NackBatcher,
    pub(crate) decode_error_batcher: DecodeErrorBatcher,
    pub(crate) palette_shadow: PaletteShadow,
    pub(crate) cdf53_coverage: HashMap<(u16, u16), CoverageEntry>,
    /// Marked (repaint) CDF 5/3 generations waiting to be complete.
    pub(crate) repaint_hold: repaint_hold::RepaintHold,
    /// Newest `frame_seq` label on a tile datagram that came off the wire
    /// (not one rebuilt by FEC). The yardstick for judging a label
    /// plausible; see `cdf53_coverage::label_runs_ahead`.
    pub(crate) newest_received_label: Option<u32>,
    /// H.264 frame-level reassembly state (keyed by `frame_seq`).
    pub(crate) frame_assemblies: HashMap<u32, FrameAssembly>,
    /// FRAME_INFO capture times not yet used, `(frame_seq, capture_us)`, oldest
    /// first: a bounded memory of metadata that may arrive before, with or
    /// after the frame it describes (FRAME_INFO).
    pub(crate) frame_captures: VecDeque<(u32, u32)>,
    /// Newest H.264 `frame_seq` accepted into assembly; `None` until the first
    /// one. The server's counter is process-wide, so the first number of a
    /// session can be anywhere in the 32-bit space and must not be measured
    /// against a 0 (see `ghostframe_protocol::seq`).
    pub(crate) latest_full_frame_seq: Option<u32>,
    /// Decides which completed access units reach the decoder.
    pub(crate) h264_gate: H264Gate,
    /// Outcome of the newest handled H.264 frames, reported in frame acks.
    pub(crate) frame_acks: h264_gate::FrameAckWindow,
    /// Whether frame acks (0x05) are sent: the client said so in HELLO.
    pub(crate) send_frame_acks: bool,
    /// The decoder failed (or does not exist) and no frame has been fed with
    /// `reset_decoder` since: everything it reports is untrustworthy.
    pub(crate) decoder_broken: bool,
    /// `frame_seq` of the newest frame fed with `reset_decoder`; results for
    /// older frames came from before the reset.
    pub(crate) decoder_epoch_start: Option<u32>,
    pub(crate) h264_not_output_total: u64,
    pub(crate) h264_not_output_streak: u64,
    /// Coverage NACKs awaiting the debounce window before being handed to
    /// `nack_batcher` (main.ts `pendingNacks` / `queuePassNack`).
    /// Keyed `(pass_idx, tile_y, tile_x)`, so iteration order IS send order:
    /// pass-major, then by position. See `flush_pending_nacks`.
    pub(crate) pending_nacks: std::collections::BTreeMap<(u8, u16, u16), PendingNack>,
    pub(crate) pending_nack_deadline_us: Option<u64>,
    /// Next `now_us` at which the tail sweep runs (always armed).
    pub(crate) next_tail_sweep_us: u64,
    /// The pixel decode for [`TileDelivery::Decoded`], applied to the
    /// payload events every tile produces; `None` in `Payload` mode. See
    /// [`TileDecoder`].
    pub(crate) decoder: Option<TileDecoder>,
    /// Emit CDF 5/3 passes unexpanded; see [`ClientConfig::cdf53_wire`].
    pub(crate) cdf53_wire: bool,
    /// Records accepted by `handle_datagram`, split the same way its dispatch
    /// splits them: TILE records and H264_FRAGMENT records.
    ///
    /// Counted here rather than in the browser because the browser cannot
    /// classify them without duplicating that dispatch, and a second copy of
    /// a discriminator is exactly how one drifts. NACK envelopes
    /// are in neither count -- see [`ClientCore::datagram_counts`].
    pub(crate) datagrams_tile: u64,
    pub(crate) datagrams_frame: u64,
    /// Records skipped by kind: registered but reserved (0x06-0x08), and kinds
    /// this build does not know. Both draw nothing and reject nothing.
    pub(crate) records_reserved: u64,
    pub(crate) records_unknown: u64,
    /// Records shorter than their kind's header, or naming a codec or pass the
    /// wire does not define: refused (CONTENT_REJECTED) and counted. A
    /// FRAME_INFO that cannot be read is counted here too, but only dropped:
    /// it is metadata, so nothing is rejected.
    pub(crate) records_malformed: u64,
    /// Connection statistics for the stats panel; see [`stats`].
    pub(crate) stats: ClientStats,
    /// Whether detailed trace samples are being captured.
    trace_capture: bool,
    /// Monotonic capture-window generation, bumped whenever the core's
    /// capture window is reset (toggle, clear, session reset).
    trace_generation: u64,
    /// Bounded per-frame stage marks collected only while capturing.
    trace_marks: trace::FrameTraceMarks,
    /// Shared capture epoch for native mark writes; read before each mark so
    /// a clear during an event drain drops old-window marks only and keeps
    /// marks recorded after the clear.
    #[cfg(not(target_arch = "wasm32"))]
    trace_mark_epoch: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// When the current `handle_datagram`/`on_timeout` call began, while
    /// capturing: marks inside the call are its `now_us` plus the time since.
    #[cfg(not(target_arch = "wasm32"))]
    trace_call_start: Option<std::time::Instant>,
    /// Browser-side microsecond clock for inline decode timing; the wasm core
    /// has no std `Instant`, so the app installs its `performance.now` clock.
    #[cfg(target_arch = "wasm32")]
    trace_clock: Option<fn() -> u64>,
    /// Bounded ring of presented input trace samples while capturing.
    pub(crate) trace_samples: Vec<trace::TraceSample>,
}

impl ClientCore {
    pub fn new(config: ClientConfig, now_us: u64) -> Self {
        let mut core = ClientCore {
            fec: fec_rx::FecRx::new(),
            current_record: None,
            outbox: VecDeque::new(),
            frame_dims: None,
            nack_batcher: NackBatcher::new(),
            decode_error_batcher: DecodeErrorBatcher::new(),
            palette_shadow: PaletteShadow::new(),
            cdf53_coverage: HashMap::new(),
            repaint_hold: repaint_hold::RepaintHold::new(),
            newest_received_label: None,
            frame_assemblies: HashMap::new(),
            frame_captures: VecDeque::new(),
            latest_full_frame_seq: None,
            h264_gate: H264Gate::new(),
            frame_acks: h264_gate::FrameAckWindow::new(),
            send_frame_acks: config.supports_h264,
            decoder_broken: false,
            decoder_epoch_start: None,
            h264_not_output_total: 0,
            h264_not_output_streak: 0,
            pending_nacks: std::collections::BTreeMap::new(),
            pending_nack_deadline_us: None,
            next_tail_sweep_us: now_us + TAIL_SWEEP_INTERVAL_US,
            decoder: None,
            cdf53_wire: false,
            datagrams_tile: 0,
            datagrams_frame: 0,
            records_reserved: 0,
            records_unknown: 0,
            records_malformed: 0,
            stats: ClientStats::new(now_us),
            trace_capture: false,
            trace_generation: 0,
            trace_marks: trace::FrameTraceMarks::default(),
            #[cfg(not(target_arch = "wasm32"))]
            trace_mark_epoch: None,
            #[cfg(not(target_arch = "wasm32"))]
            trace_call_start: None,
            #[cfg(target_arch = "wasm32")]
            trace_clock: None,
            trace_samples: Vec::new(),
        };

        // The HELLO: CAP_H264 from `supports_h264`; CAP_INPUT_ECHO always (the
        // core turns an echo into an `Event::InputEcho`, and a platform that
        // does not read it loses nothing).
        core.outbox
            .push_back(PollOutput::Stream(loss_tracker::encode_hello(
                config.supports_h264,
                true,
            )));

        if let Some(display) = config.display {
            core.outbox
                .push_back(PollOutput::Stream(loss_tracker::encode_display_info(
                    display.max_width,
                    display.max_height,
                    display.scale_milli,
                    display.mm_width,
                    display.mm_height,
                )));
        }

        core.set_tile_delivery(config.tile_delivery);
        core.set_cdf53_wire(config.cdf53_wire);
        core
    }

    /// Whether CDF 5/3 passes come out as `TileData::Cdf53Wire`: the flag is
    /// on and the delivery is `Payload` (the only mode it applies to).
    pub fn delivers_cdf53_wire(&self) -> bool {
        self.cdf53_wire && self.decoder.is_none()
    }

    /// See [`ClientConfig::cdf53_wire`]. Only has an effect in
    /// [`TileDelivery::Payload`] mode.
    pub fn set_cdf53_wire(&mut self, on: bool) {
        self.cdf53_wire = on;
    }

    /// Switch between [`TileDelivery`] modes. Meant for before the first
    /// datagram: switching mid-session starts the pixel decode from empty
    /// state (no palettes, no accumulated CDF 5/3 passes).
    pub fn set_tile_delivery(&mut self, delivery: TileDelivery) {
        self.decoder = match delivery {
            TileDelivery::Decoded => Some(TileDecoder::new()),
            TileDelivery::Payload => None,
        };
    }

    /// Queue a fresh DISPLAY_INFO after the display facts changed mid-session
    /// (for example a browser DPR/monitor change). The server accepts repeated
    /// display-info messages and carries the latest scale into later modes.
    pub fn update_display_info(&mut self, display: ClientDisplay) {
        self.outbox
            .push_back(PollOutput::Stream(loss_tracker::encode_display_info(
                display.max_width,
                display.max_height,
                display.scale_milli,
                display.mm_width,
                display.mm_height,
            )));
    }

    /// Queue a display-mode request. The server clamps it and reports what
    /// it actually set through the existing frame-dimensions message --
    /// callers must render what arrives, not what they asked for.
    pub fn request_display_mode(&mut self, width: u16, height: u16) {
        self.outbox
            .push_back(PollOutput::Stream(loss_tracker::encode_display_mode(
                width, height,
            )));
    }

    /// Ask the server for a fresh IDR (feedback stream type 0x06). `frame_seq` is
    /// the frame the client was handling when it gave up. The server
    /// rate-limits these, so repeating one is harmless but wasteful.
    pub fn request_reset(&mut self, reason: ResetReason, frame_seq: u32) {
        self.outbox
            .push_back(PollOutput::Stream(loss_tracker::encode_reset_request(
                reason, frame_seq,
            )));
    }

    /// Report what the decoder did with a frame a `NeedsH264` event handed it:
    /// decoded means a picture with the frame's pts came out of
    /// the call that consumed it. The frame joins the ack window; the frame ack
    /// (datagram 0x05) leaves with the next ack batch (see [`Self::on_timeout`]).
    ///
    /// `NotOutput` is reported refused but evicts nothing: the decoder still
    /// holds the frame. A decode error resets the gate and asks the server for
    /// an IDR (paced); until a frame fed with `reset_decoder` arrives, every
    /// frame still in the pipeline is reported refused, since it was decoded
    /// (or concealed) on a broken decoder. `NoDecoder` is sticky: it is sent
    /// once.
    pub fn h264_result(&mut self, frame_seq: u32, outcome: H264Outcome, now_us: u64) {
        let before_boundary = self.decoder_broken
            || self
                .decoder_epoch_start
                .is_some_and(|e| ghostframe_protocol::seq::is_newer(e, frame_seq));
        match outcome {
            H264Outcome::Decoded if !before_boundary => {
                self.h264_not_output_streak = 0;
                self.frame_acks.record(frame_seq, true, now_us);
            }
            H264Outcome::Decoded | H264Outcome::NotOutput => {
                self.h264_not_output_total += 1;
                self.h264_not_output_streak += 1;
                self.frame_acks.record(frame_seq, false, now_us);
            }
            H264Outcome::DecodeError => {
                self.decoder_broken = true;
                self.h264_gate
                    .reset(ResetCause::DecoderFailure, frame_seq, now_us);
                self.frame_acks.record(frame_seq, false, now_us);
            }
            H264Outcome::NoDecoder => {
                self.decoder_broken = true;
                self.h264_gate
                    .reset(ResetCause::NoDecoder, frame_seq, now_us);
                self.frame_acks.record(frame_seq, false, now_us);
            }
        }
        self.after_gate();
    }

    /// Whether the sticky `NoDecoder` fallback has fired this session.
    pub fn no_decoder_fallback(&self) -> bool {
        self.h264_gate.no_decoder()
    }

    /// Frames the decoder consumed without a same-call picture: the total, and
    /// the run since the last frame that did produce one. A long run while the
    /// decoder keeps producing older pictures is a decoder with output delay,
    /// which the zero-delay assumption of the frame ack does not
    /// cover: every frame is reported refused although the stream plays.
    pub fn h264_not_output_stats(&self) -> (u64, u64) {
        (self.h264_not_output_total, self.h264_not_output_streak)
    }

    /// Queue the reset request the gate wants sent.
    pub(crate) fn after_gate(&mut self) {
        if let Some((reason, frame_seq)) = self.h264_gate.take_request() {
            self.request_reset(reason, frame_seq);
        }
    }

    /// Queue the frame ack after the ack batch just queued, so both leave in
    /// one drain and share a QUIC packet. A frame ack of its own would be an
    /// extra ack-eliciting packet that carries quinn's pending ACK frame to the
    /// server early, which changes the server's bandwidth loop (it reads
    /// deliveries sooner); riding the batch changes nothing it can see.
    fn push_frame_ack(&mut self, ack: ghostframe_protocol::protocol::FrameAck) {
        let mut buf = Vec::with_capacity(ghostframe_protocol::protocol::FRAME_ACK_SIZE);
        ack.encode(&mut buf);
        self.outbox.push_back(PollOutput::Datagram(buf));
    }

    /// Drain one pending outbound message; call until None.
    pub fn poll_transmit(&mut self, _now_us: u64) -> Option<PollOutput> {
        let out = self.outbox.pop_front()?;
        // Counted where every NACK passes on its way out, so the tally cannot
        // miss one of the three places that queue them.
        if let PollOutput::Datagram(d) = &out
            && d.len() >= 2
            && d[0] == ghostframe_protocol::protocol::TILE_NACK_ENVELOPE
        {
            self.stats.local.counters.nacks_sent = self
                .stats
                .local
                .counters
                .nacks_sent
                .saturating_add(u64::from(d[1]));
        }
        Some(out)
    }

    /// Enable or disable detailed input-to-display trace sampling. Turning it
    /// off clears the captured ring; off is the default and records nothing.
    /// On native builds this also tells the server to start/stop sending
    /// trace records; the browser build has no server trace path.
    pub fn set_trace_capture(&mut self, on: bool) {
        let changed = self.trace_capture != on;
        self.trace_capture = on;
        if changed {
            self.trace_generation = self.trace_generation.wrapping_add(1);
        }
        if !on {
            self.trace_marks.clear();
            self.trace_samples.clear();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.stats.set_trace_capture(on);
            if changed {
                let mut msg = Vec::new();
                ghostframe_protocol::trace::TraceSubscribe { on }.encode(&mut msg);
                self.outbox.push_back(PollOutput::Stream(msg));
            }
        }
    }

    /// Whether detailed client diagnostics capture is enabled.
    pub fn is_trace_capturing(&self) -> bool {
        self.trace_capture
    }

    /// The current capture-window generation.
    pub fn trace_generation(&self) -> u64 {
        self.trace_generation
    }

    /// The bounded per-frame client stage marks, oldest first.
    pub fn trace_marks(&self) -> &trace::FrameTraceMarks {
        &self.trace_marks
    }

    /// Apply one platform/renderer stage mark when capture is enabled.
    pub fn apply_trace_phase(&mut self, phase: trace::TracePhase, at_us: u64) {
        if !self.trace_capture {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.sync_live_mark_generation();
        self.trace_marks.apply_phase(phase, at_us);
    }

    #[cfg(target_arch = "wasm32")]
    pub fn set_trace_clock(&mut self, clock: fn() -> u64) {
        self.trace_clock = Some(clock);
    }

    /// Note the start of a call whose marks [`Self::trace_at`] will time.
    /// Reads no clock while capture is off.
    fn begin_trace_call(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.trace_capture {
            self.trace_call_start = Some(std::time::Instant::now());
        }
    }

    /// The time now on the caller's clock, inside a call that was given
    /// `now_us`. Only while capturing.
    fn trace_at(&self, now_us: u64) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let spent = self.trace_call_start.map_or(0, |start| {
                std::time::Instant::now()
                    .saturating_duration_since(start)
                    .as_micros() as u64
            });
            now_us.saturating_add(spent)
        }
        #[cfg(target_arch = "wasm32")]
        self.trace_clock.map_or(now_us, |clock| clock().max(now_us))
    }

    /// Set the capture-window generation of the client mark table. Changing
    /// it clears marks from the old window; marks recorded afterwards belong
    /// to the new generation.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_trace_mark_generation(&mut self, generation: u64) {
        self.trace_marks.set_generation(generation);
    }

    /// Follow the shared diagnostics epoch before each mark so a clear that
    /// lands during a datagram drain cannot discard marks recorded after it.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_trace_mark_epoch_source(
        &mut self,
        source: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) {
        self.trace_mark_epoch = Some(source);
        self.sync_live_mark_generation();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sync_live_mark_generation(&mut self) {
        if let Some(source) = &self.trace_mark_epoch {
            let generation = source.load(std::sync::atomic::Ordering::Acquire);
            self.trace_marks.set_generation(generation);
        }
    }

    /// Set the capture-window generation of the server trace ring. Changing
    /// it clears records from the old window, including any partially
    /// buffered trace frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_server_trace_generation(&mut self, generation: u64) {
        self.stats.set_trace_generation(generation);
    }

    /// Drop in-flight client stage marks without changing the capture flag.
    pub fn clear_trace_marks(&mut self) {
        self.trace_marks.clear();
        self.trace_generation = self.trace_generation.wrapping_add(1);
    }

    pub(crate) fn note_trace_datagram(
        &mut self,
        frame_seq: u32,
        now_us: u64,
        codec: trace::TraceCodec,
    ) {
        if self.trace_capture {
            #[cfg(not(target_arch = "wasm32"))]
            self.sync_live_mark_generation();
            self.trace_marks.note_datagram(frame_seq, now_us, codec);
        }
    }

    pub(crate) fn note_trace_ready(
        &mut self,
        frame_seq: u32,
        now_us: u64,
        codec: trace::TraceCodec,
    ) {
        if self.trace_capture {
            #[cfg(not(target_arch = "wasm32"))]
            self.sync_live_mark_generation();
            let at_us = self.trace_at(now_us);
            self.trace_marks.note_ready(frame_seq, at_us, codec);
        }
    }

    /// The bounded ring of server trace entries received for this session,
    /// oldest first. Native only: the browser build compiles it out.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn server_trace_records(&self) -> &[trace::ServerTraceEntry] {
        self.stats.server_trace_records()
    }

    /// Drop captured server trace records without changing the capture flag.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_server_trace_records(&mut self) {
        self.stats.clear_server_trace_records();
    }

    /// Reset the server return-stream parser after transport reset, before a
    /// replacement feedback stream carries a fresh schema.
    pub fn reset_server_stream_parser(&mut self) {
        self.stats.reset_server_stream_parser();
    }

    /// Record one presented echoed input while trace capture is on. Off is a
    /// no-op: no allocation, no ring write, and no clock read (the caller
    /// passes the presentation timestamp).
    pub fn record_trace_sample(&mut self, latency: echo::InputLatency, presented_at_us: u64) {
        if !self.trace_capture {
            return;
        }
        if self.trace_samples.len() == trace::TRACE_RING_CAPACITY {
            self.trace_samples.remove(0);
        }
        let client = self.trace_marks.take_stages(latency.frame_seq);
        self.trace_samples
            .push(trace::TraceSample::from_latency_with_client(
                &latency,
                presented_at_us,
                client,
            ));
    }

    /// The bounded ring of presented trace samples, oldest first.
    pub fn trace_samples(&self) -> &[trace::TraceSample] {
        &self.trace_samples
    }

    /// Drop the captured trace samples and in-flight marks (without changing
    /// the capture flag).
    pub fn clear_trace_samples(&mut self) {
        self.trace_samples.clear();
        self.trace_marks.clear();
        self.trace_generation = self.trace_generation.wrapping_add(1);
    }

    /// Ask the server to start (`true`) or stop (`false`) sending stats
    /// samples. Queued like any other feedback-stream message; the server
    /// answers every request with a fresh schema.
    pub fn set_stats_subscribed(&mut self, on: bool) {
        let mut msg = Vec::new();
        ghostframe_protocol::stats::StatsSubscribe { on }.encode(&mut msg);
        self.outbox.push_back(PollOutput::Stream(msg));
    }

    /// Feed bytes read from the feedback stream's return half, in whatever
    /// chunks the transport produced. Never panics on malformed input: bad
    /// frames are counted in [`stats::ClientStats::samples_rejected`].
    pub fn handle_server_stream(&mut self, bytes: &[u8], now_us: u64) {
        self.stats.handle_stream_bytes(bytes, now_us);
    }

    /// The connection statistics: server metrics from the stats stream and
    /// the client's own measurements.
    pub fn stats(&self) -> &ClientStats {
        &self.stats
    }

    /// Note `n` frames painted. Pushed by the host, which owns the renderer
    /// until it moves into Rust.
    pub fn record_paints(&mut self, n: u32) {
        self.stats.local.counters.paints = self
            .stats
            .local
            .counters
            .paints
            .saturating_add(u64::from(n));
    }

    /// The build this client came from, shown beside the server's in the
    /// stats panel. Defaults to `unknown`.
    pub fn set_client_version(&mut self, version: impl Into<String>) {
        self.stats.set_client_version(version);
    }

    /// Earliest deadline (µs) at which `on_timeout` must be called.
    ///
    /// = min(FEC receiver (ACK flush, blocks, report), nack batcher, coverage-NACK debounce, next
    /// tail sweep, next local stats sample). The tail sweep deadline is always
    /// armed (mirroring main.ts's always-running rAF loop), so this is never
    /// `None` once the core has been constructed.
    pub fn poll_timeout(&self) -> Option<u64> {
        let mut deadline = self.next_tail_sweep_us;
        if let Some(n) = self.nack_batcher.poll_timeout() {
            deadline = deadline.min(n);
        }
        if let Some(f) = self.fec.poll_timeout() {
            deadline = deadline.min(f);
        }
        if let Some(d) = self.pending_nack_deadline_us {
            deadline = deadline.min(d);
        }
        if let Some(d) = self
            .frame_acks
            .poll_timeout()
            .filter(|_| self.send_frame_acks)
        {
            deadline = deadline.min(d);
        }
        if let Some(d) = self.repaint_hold.deadline() {
            deadline = deadline.min(d);
        }
        deadline = deadline.min(self.stats.next_local_sample_us());
        Some(deadline)
    }

    /// Pre-FEC loss and loss-run lengths measured from `bundle_seq` gaps (the
    /// loss reporter's cumulative statistics). Measurement only.
    pub fn wire_loss_stats(&self) -> WireLossStats {
        self.fec.wire_loss_stats()
    }

    /// The FEC block store's counters (`requests`, `late_rows`, declines by
    /// cause). Measurement only.
    pub fn block_stats(&self) -> fec_rx::BlockStats {
        self.fec.stats()
    }

    /// Reassembly occupancy, for diagnostics and tests.
    pub fn assembly_stats(&self) -> AssemblyStats {
        AssemblyStats {
            frame_assemblies: self.frame_assemblies.len(),
        }
    }

    /// Queue a coverage NACK for debounced dispatch (`queuePassNack`,
    /// main.ts:842-849). Deduplicated by (tile_x, tile_y, pass_idx); the
    /// debounce deadline is armed only when the queue transitions from
    /// empty to non-empty (matches `nackFlushTimer === null` guard).
    pub(crate) fn queue_pass_nack(
        &mut self,
        frame_seq: u32,
        tile_x: u16,
        tile_y: u16,
        pass_idx: u8,
        now_us: u64,
    ) {
        let key = (pass_idx, tile_y, tile_x);
        if self.pending_nacks.contains_key(&key) {
            return;
        }
        self.pending_nacks.insert(
            key,
            PendingNack {
                frame_seq,
                tile_x,
                tile_y,
                pass_idx,
            },
        );
        if self.pending_nack_deadline_us.is_none() {
            self.pending_nack_deadline_us = Some(now_us + NACK_DEBOUNCE_US);
        }
    }

    /// Flush the pending coverage-NACK queue (`flushPendingNacks`,
    /// main.ts:818-841): re-check the live coverage bitmap for each
    /// pending pass right before sending — a pass that arrived validly
    /// during the debounce window is dropped silently.
    fn flush_pending_nacks(&mut self, now_us: u64) {
        self.pending_nack_deadline_us = None;
        if self.pending_nacks.is_empty() {
            return;
        }
        // Pass-major: every pass 0 goes before any pass 1, and so on. The
        // server queues NACKs FIFO and drains them under its retransmit
        // budget, so the order sent here is the order recovered. Position
        // order (tile_y, tile_x, pass) would spend the budget on every pass
        // of the top-left tiles before pass 0 of the lower rows, the inverse
        // of the pass-major order refinement is emitted in. A `BTreeMap`
        // also makes the order independent of hashing, which decides which
        // NACKs share a datagram and so would make wire traffic unreproducible.
        let pending: Vec<PendingNack> = std::mem::take(&mut self.pending_nacks)
            .into_values()
            .collect();
        let mut queued = false;
        for p in pending {
            if let Some(cov) = self.cdf53_coverage.get(&(p.tile_x, p.tile_y))
                && cov.pass_mask & (1u16 << p.pass_idx) != 0
            {
                continue; // arrived validly during the debounce window.
            }
            let entry = NackEntry {
                frame_seq: p.frame_seq,
                tile_x: p.tile_x,
                tile_y: p.tile_y,
                pass_idx: p.pass_idx,
            };
            if let Some(dg) = self.nack_batcher.add(entry, now_us) {
                self.outbox.push_back(PollOutput::Datagram(dg));
            } else {
                queued = true;
            }
        }
        // The debounce window has already elapsed, so any entries the
        // batcher merely queued (didn't hit its own entry cap) must be
        // flushed immediately rather than waiting on its separate 5ms
        // flush timer — the debounce already provided the delay.
        if queued && let Some(dg) = self.nack_batcher.flush() {
            self.outbox.push_back(PollOutput::Datagram(dg));
        }
    }

    /// Tail-fallback sweep (main.ts:855-901): every `TAIL_SWEEP_INTERVAL_US`,
    /// any coverage entry that hasn't gained a new pass in
    /// `TAIL_FALLBACK_US` gets its missing passes re-queued for a
    /// (debounced) NACK, and those bits are cleared from `nacked_mask` so
    /// gap-detection can fire again if arrivals resume. `last_change_us`
    /// is reset on every sweep of a stalled tile, so it isn't re-swept on
    /// the very next tick.
    /// Snapshot of per-tile Cdf53 coverage, for diagnostics.
    ///
    /// Exposed because the browser can no longer derive this: the TypeScript
    /// decode path that maintained `window.__cdf53Coverage` was deleted at
    /// the wasm cutover, leaving the client's `cdf53-coverage` log line
    /// reporting zeros on sessions that had decoded thousands of tiles.
    ///
    /// `partial` is the stranding signal: tiles still owed a pass. `gave_up`
    /// counts tiles that exhausted `MAX_TAIL_SWEEP_ATTEMPTS` on a gap that was
    /// known (a higher pass arrived) and never repaired. A tile whose final
    /// pass was lost has no gap evidence, so it never asks and never counts as
    /// `gave_up`; only `partial` shows it.
    pub fn cdf53_coverage_summary(&self) -> cdf53_coverage::Cdf53CoverageSummary {
        let mut summary =
            cdf53_coverage::summarize(self.cdf53_coverage.values(), MAX_TAIL_SWEEP_ATTEMPTS);
        summary.repaint = self.repaint_hold.stats();
        summary
    }

    /// What the repaint hold has done: holds started, released complete,
    /// released at the bound, superseded.
    pub fn repaint_hold_stats(&self) -> RepaintHoldStats {
        self.repaint_hold.stats()
    }

    /// Protocol records accepted so far as `(tile, frame)`. With FEC framing
    /// on a count is of records, not wire datagrams: one bundle can carry
    /// several, and a record rebuilt from repair symbols counts too.
    ///
    /// The split is the one `handle_datagram` actually dispatches on, so the
    /// counts cannot disagree with the path a datagram took. Deliberately
    /// excluded: datagrams too short to carry a header, and NACK envelopes.
    ///
    /// This exists because `window.__ghostframeStats` was fed by the
    /// TypeScript receive loop that the wasm cutover deleted. `main.ts` kept
    /// `const stats = diag.stats` and never touched it again, so
    /// `tileDatagrams`/`frameDatagrams` read 0 on sessions moving thousands
    /// of datagrams, and the five e2e tests asserting on them could not pass.
    pub fn datagram_counts(&self) -> (u64, u64) {
        (self.datagrams_tile, self.datagrams_frame)
    }

    /// Records the receiver skipped or refused by kind, as `(reserved,
    /// unknown, malformed)`: a reserved kind (0x06-0x08), a kind this build
    /// does not know, and a record too short for its kind (or naming an
    /// undefined codec or pass).
    pub fn record_skip_counts(&self) -> (u64, u64, u64) {
        (
            self.records_reserved,
            self.records_unknown,
            self.records_malformed,
        )
    }

    /// Coordinates of tiles still missing at least one present pass, with
    /// their received and expected masks, capped at `limit` so a fully
    /// stalled screen cannot produce a 2040-entry log line.
    pub fn cdf53_incomplete_tiles(&self, limit: usize) -> Vec<(u16, u16, u16, u16, u8)> {
        let mut out: Vec<(u16, u16, u16, u16, u8)> = self
            .cdf53_coverage
            .iter()
            .filter_map(|((x, y), e)| {
                let present = e.present_passes?;
                (e.pass_mask & present != present).then_some((
                    *x,
                    *y,
                    e.pass_mask,
                    present,
                    e.sweep_attempts,
                ))
            })
            .collect();
        // Most-stalled first, then by position so the list is stable.
        out.sort_by_key(|(x, y, mask, present, sweeps)| {
            (
                std::cmp::Reverse(*sweeps),
                (present & !mask).count_ones(),
                *y,
                *x,
            )
        });
        out.truncate(limit);
        out
    }

    fn tail_sweep(&mut self, now_us: u64) {
        if now_us < self.next_tail_sweep_us {
            return;
        }
        self.next_tail_sweep_us = now_us + TAIL_SWEEP_INTERVAL_US;

        // No sort: `queue_pass_nack` inserts into a BTreeMap keyed
        // (pass, y, x), which fixes the order the NACKs go out in.
        let keys: Vec<(u16, u16)> = self.cdf53_coverage.keys().copied().collect();
        for key in keys {
            let (frame_seq, missing) = {
                let entry = match self.cdf53_coverage.get(&key) {
                    Some(e) => e,
                    None => continue,
                };
                // Completeness is judged against the tile's OWN bitmap, not
                // a hardcoded "all 14" mask: sparse encoding means a tile's
                // real pass set is a subset of 14, sent as a bitmap in pass
                // 0's payload.
                //   - known (`present_passes` learned from pass 0): complete
                //     once `pass_mask == present_passes`; the missing set is
                //     `present_passes & !pass_mask`.
                //   - unknown (pass 0 hasn't arrived yet): the tile can't be
                //     complete, and the only pass worth re-asking for is
                //     pass 0 itself -- there's no way to know which of
                //     1..13 to expect without it.
                let missing = match entry.present_passes {
                    Some(present) => {
                        if entry.pass_mask == present {
                            continue; // complete
                        }
                        present & !entry.pass_mask
                    }
                    None => 1u16, // pass 0 unknown; ask only for pass 0.
                };
                if now_us.saturating_sub(entry.last_change_us) < TAIL_FALLBACK_US {
                    continue;
                }
                // Gap evidence (RC5): only a pass that a higher pass of this
                // generation has overtaken is known to be lost. Silence on
                // its own is not -- the server may not have sent it yet
                // (refinement queued behind bandwidth) -- and NACKing it
                // made every such pass a miss on the server, indistinguishable
                // from a real cache miss. The 1.5 s grace above stays as a
                // floor on how long a gap is left to the cheaper repair paths.
                //
                // Content superseded by a later frame needs no rule here:
                // a newer `frame_seq` replaces the whole entry (see
                // `classify_arrival`), so an older frame's gaps are dropped
                // with it and never asked for.
                let missing = entry.gap_evidence_mask(missing);
                if missing == 0 {
                    continue;
                }
                // Give up on a tile that has stopped making progress. The
                // sweep clears `nacked_mask` below so a request can repeat,
                // which on its own never terminates: a pass that will never
                // arrive is asked for every TAIL_SWEEP_INTERVAL_US for the
                // life of the session, and each request costs the server a
                // cache lookup and -- when it hits -- a retransmission of
                // something that is not going to help.
                //
                // Measured in production on a static screen with nothing to
                // send: 106,847 NACKs from the client against 94,834 server
                // retransmissions and 53,761 acknowledgements. Reproduced as
                // growth exactly linear in session duration.
                //
                // `sweep_attempts` resets whenever a pass lands, so a tile
                // still receiving data keeps its full budget; only a stalled
                // one runs out.
                if entry.sweep_attempts >= MAX_TAIL_SWEEP_ATTEMPTS {
                    continue;
                }
                (entry.frame_seq, missing)
            };
            for p in 0..14u8 {
                if missing & (1u16 << p) != 0 {
                    self.queue_pass_nack(frame_seq, key.0, key.1, p, now_us);
                }
            }
            if let Some(entry) = self.cdf53_coverage.get_mut(&key) {
                entry.nacked_mask &= !missing;
                entry.last_change_us = now_us;
                entry.sweep_attempts = entry.sweep_attempts.saturating_add(1);
            }
        }
    }

    /// Fire any batcher/timer deadlines that `now_us` has reached; flushed
    /// datagrams and feedback messages are queued to the outbox. Multiple
    /// deadlines may be due in a single call. Returns the render events of repaint holds that
    /// reached their bound (otherwise `handle_datagram` is the source of `Event`s).
    pub fn on_timeout(&mut self, now_us: u64) -> Vec<Event> {
        self.begin_trace_call();
        // `FecRx` flushes the ACK batch (and the reports and repair
        // requests) first: a frame ack goes out right behind a batch that left
        // now, sharing its packet, and on its own once overdue.
        let ack_flushed = self.fec.on_timeout(now_us);
        self.drain_fec();
        if self.send_frame_acks {
            let ack = if ack_flushed {
                self.frame_acks.take_due(now_us)
            } else {
                self.frame_acks.take_overdue(now_us)
            };
            if let Some(ack) = ack {
                self.push_frame_ack(ack);
            }
        }
        if let Some(dg) = self.nack_batcher.on_timeout(now_us) {
            self.outbox.push_back(PollOutput::Datagram(dg));
        }
        if let Some(deadline) = self.pending_nack_deadline_us
            && now_us >= deadline
        {
            self.flush_pending_nacks(now_us);
        }
        self.tail_sweep(now_us);
        if now_us >= self.stats.next_local_sample_us() {
            self.stats.sample_local(now_us, self.fec.wire_loss_stats());
        }
        // Repaint holds that reached their bound are drawn as they stand.
        // These are payload events like `handle_datagram`'s, so they take the
        // same path: counted, then pixel-decoded if this core decodes.
        let released = self.repaint_hold.on_timeout(now_us);
        self.tally_events(&released);
        self.decode_payload_events(released, now_us)
    }

    /// Move what `FecRx` queued (ACK, reports, repair requests, repair-status
    /// bytes) into the outbox.
    pub(crate) fn drain_fec(&mut self) {
        while let Some(d) = self.fec.take_datagram() {
            self.outbox.push_back(PollOutput::Datagram(d));
        }
        while let Some(b) = self.fec.take_status_bytes() {
            self.outbox.push_back(PollOutput::RepairStatus(b));
        }
    }
}

#[cfg(test)]
mod nack_order_tests {
    use super::*;

    /// Entries of every NACK datagram in the outbox, in send order.
    fn sent_nacks(core: &mut ClientCore) -> Vec<(u8, u16, u16)> {
        let mut out = Vec::new();
        while let Some(o) = core.poll_transmit(0) {
            if let PollOutput::Datagram(d) = o {
                if d.first() != Some(&0x04) {
                    continue;
                }
                for e in d[2..].chunks_exact(ghostframe_protocol::protocol::TILE_NACK_ENTRY_SIZE) {
                    // (pass_idx, tile_y, tile_x); the test tiles fit a byte.
                    out.push((e[8], e[6].into(), e[4].into()));
                }
            }
        }
        out
    }

    /// The server drains NACKs FIFO under a retransmit budget. With a budget
    /// smaller than the set, whatever is sent first is what gets recovered,
    /// so every pass-0 NACK must precede any pass-1 NACK however the NACKs
    /// were queued, and the order must not depend on insertion order.
    #[test]
    fn nacks_go_out_pass_major_so_a_small_budget_recovers_pass_zero_first() {
        let mut core = ClientCore::new(ClientConfig::default(), 0);
        while core.poll_transmit(0).is_some() {}
        // 4x3 tiles, 3 passes each, queued in an order that is neither
        // pass-major nor position order.
        let mut all = Vec::new();
        for y in 0..3u16 {
            for x in 0..4u16 {
                for p in 0..3u8 {
                    all.push((x, y, p));
                }
            }
        }
        all.reverse();
        all.rotate_left(5);
        for (x, y, p) in all {
            core.queue_pass_nack(1, x, y, p, 0);
        }
        core.on_timeout(NACK_DEBOUNCE_US);
        let sent = sent_nacks(&mut core);
        assert_eq!(sent.len(), 36, "premise: every queued NACK was sent");
        let first_pass1 = sent.iter().position(|e| e.0 == 1).expect("a pass-1 NACK");
        let last_pass0 = sent.iter().rposition(|e| e.0 == 0).expect("a pass-0 NACK");
        assert!(
            last_pass0 < first_pass1,
            "a pass-1 NACK was sent before the last pass-0 NACK: {sent:?}"
        );
        // A budget smaller than the set (12 pass-0 NACKs of 36) recovers all
        // of pass 0 and nothing of pass 1 or 2.
        let budgeted = &sent[..12];
        assert!(budgeted.iter().all(|e| e.0 == 0), "{budgeted:?}");
        // The whole order is the sorted one: deterministic, pass-major.
        let mut sorted = sent.clone();
        sorted.sort_unstable();
        assert_eq!(sent, sorted);
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    fn row_rate(core: &ClientCore, now_us: u64, label: &str) -> Option<f64> {
        core.stats()
            .view(now_us)
            .groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .find(|r| r.label == label)
            .unwrap_or_else(|| panic!("no row {label}"))
            .current
    }

    /// NACKs are counted as they leave through `poll_transmit`, whichever of
    /// the three queuing sites produced the datagram.
    #[test]
    fn nacks_sent_counts_entries_as_they_leave() {
        let mut core = ClientCore::new(ClientConfig::default(), 0);
        while core.poll_transmit(0).is_some() {}
        core.on_timeout(1_000_000); // local baseline
        for x in 0..3u16 {
            core.queue_pass_nack(1, x, 0, 0, 1_100_000);
        }
        core.on_timeout(1_100_000 + NACK_DEBOUNCE_US);
        let mut nack_datagrams = 0;
        while let Some(out) = core.poll_transmit(0) {
            if let PollOutput::Datagram(d) = out
                && d.first() == Some(&ghostframe_protocol::protocol::TILE_NACK_ENVELOPE)
            {
                nack_datagrams += 1;
            }
        }
        assert_eq!(nack_datagrams, 1, "premise: one NACK datagram went out");
        core.on_timeout(2_000_000);
        assert_eq!(row_rate(&core, 2_000_000, "NACKs sent"), Some(3.0));
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use ghostframe_protocol::feedback_stream::{
        DISPLAY_INFO_MSG_TYPE, DISPLAY_MODE_MSG_TYPE, DisplayInfoMsg, DisplayModeMsg,
        HELLO_MSG_TYPE,
    };

    fn drain_streams(core: &mut ClientCore) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(PollOutput::Stream(b)) = core.poll_transmit(0) {
            out.push(b);
        }
        out
    }

    #[test]
    fn initial_display_info_and_mode_follow_hello() {
        let display = ClientDisplay {
            max_width: 2560,
            max_height: 1440,
            scale_milli: 1500,
            mm_width: 597,
            mm_height: 336,
        };
        let mut core = ClientCore::new(
            ClientConfig {
                display: Some(display),
                ..Default::default()
            },
            0,
        );
        core.request_display_mode(1280, 800);
        let streams = drain_streams(&mut core);
        let kinds: Vec<u8> = streams.iter().map(|m| m[0]).collect();
        assert_eq!(
            kinds,
            vec![HELLO_MSG_TYPE, DISPLAY_INFO_MSG_TYPE, DISPLAY_MODE_MSG_TYPE]
        );
        let info = DisplayInfoMsg::decode_body(&streams[1][3..]).unwrap();
        assert_eq!(
            (
                info.max_width,
                info.max_height,
                info.scale_milli,
                info.mm_width,
                info.mm_height
            ),
            (2560, 1440, 1500, 597, 336)
        );
        let mode = DisplayModeMsg::decode_body(&streams[2][3..]).unwrap();
        assert_eq!((mode.width, mode.height), (1280, 800));
    }

    #[test]
    fn updated_display_info_is_queued_before_the_next_mode() {
        let mut core = ClientCore::new(ClientConfig::default(), 0);
        drain_streams(&mut core); // HELLO
        core.update_display_info(ClientDisplay {
            max_width: 3840,
            max_height: 2160,
            scale_milli: 2000,
            mm_width: 508,
            mm_height: 286,
        });
        core.request_display_mode(1600, 900);
        let streams = drain_streams(&mut core);
        let kinds: Vec<u8> = streams.iter().map(|m| m[0]).collect();
        assert_eq!(kinds, vec![DISPLAY_INFO_MSG_TYPE, DISPLAY_MODE_MSG_TYPE]);
        let info = DisplayInfoMsg::decode_body(&streams[0][3..]).unwrap();
        assert_eq!(info.scale_milli, 2000);
        assert_eq!(info.max_width, 3840);
    }
}
