// SPDX-License-Identifier: AGPL-3.0-or-later
//! Session lifecycle for the single live client: HELLO, takeover, eviction and
//! the deadlines that close a connection.
//!
//! Owns the session bookkeeping fields of `IoBridge` (`wt_sessions`,
//! `last_hello_from`, `close_deadlines`, `last_takeover_at`,
//! `last_disconnect_at`, `has_seen_prior_session`, `session_started_at`,
//! `client_caps`, `display_scale_milli` as set by HELLO, and the
//! connected-session count watch), plus the `CloseDeadline` record and the
//! HELLO deadline, eviction grace, QUIC close codes and takeover interval
//! constants. The fields live in `Sessions` and `Access` below. It also sequences the
//! per-session resets (`fire_session_reset`, `forget_session`) that clear
//! state other subsystems keep per connection.
//!
//! Must not: make encode, pacing or bandwidth-estimation decisions; it
//! decides who the live session is and when a connection is closed, and
//! tells the other subsystems to reset, nothing more.

use super::*;

/// Who is connected and the session lifecycle: the live session, its close deadlines,
/// the start bucket, the capability and dimension state, the per-connection
/// buffers.
pub(super) struct Sessions {
    /// Per-connection WebTransport handshake state.
    pub(super) wt_sessions: HashMap<ConnectionHandle, WebTransportServer>,
    /// Which session most recently sent HELLO. `None` until the first one
    /// arrives. Note this does not make `client_caps` per-session — those
    /// remain last-writer-wins; this field only names that writer, which is
    /// which is what tells an incumbent from a newcomer.
    pub(super) last_hello_from: Option<ConnectionHandle>,
    /// Connections that must be closed at a deadline: either a fresh
    /// connection that has not sent HELLO yet ([`HELLO_DEADLINE`]), or an
    /// evicted session given [`EVICT_CLOSE_GRACE`] to flush its notice.
    /// Swept by `sweep_close_deadlines`. Cleared per handle by
    /// `forget_session` (eviction re-inserts its entry afterwards).
    pub(super) close_deadlines: HashMap<ConnectionHandle, CloseDeadline>,
    /// Feedback-stream buffers discarded because the sender had not been
    /// HELLO'd (lifetime count; rate-limited warn).
    pub(super) non_live_feedback_drops: u64,
    /// HELLOs refused as a takeover, and repair-status streams found
    /// malformed (rate-limited warns), and the WebTransport handlers' own
    /// limits, shared by every connection of this bridge.
    pub(super) takeover_refusal_warns: crate::transport::log_limit::WarnLimiter,
    pub(super) client_warns: crate::transport::webtransport::ClientWarns,
    /// Inbound datagrams dropped because the sender was not the live
    /// session (lifetime count; rate-limited warn).
    pub(super) non_live_datagram_drops: u64,
    /// Tracks whether ANY client has previously been the live (HELLO'd)
    /// session on THIS `IoBridge` instance. Initial value `false`. Flips to
    /// `true` permanently at the first HELLO takeover. Consulted to skip the reset body on the
    /// FIRST connect (where dirty_tracker / classifier / scheduler /
    /// etc. are in their initial-startup state and the test suite
    /// implicitly depends on that state surviving session
    /// establishment). Reconnects fire the reset body normally.
    ///
    /// **Lifecycle assumption**: this field is scoped to a single
    /// `IoBridge` instance. The single-server-process model used in
    /// production never recycles an IoBridge — each server boot
    /// constructs a fresh one. If a future API ever exposes an
    /// IoBridge::reset() (e.g. for config reload), this field MUST
    /// be reset to `false` there.
    pub(super) has_seen_prior_session: bool,
    /// When the current session was established, for session-duration
    /// reporting on disconnect. `None` between sessions.
    pub(super) session_started_at: Option<std::time::Instant>,
    /// When the last session ended, so the next connect can report how long
    /// the server was serving nobody. `None` before the first disconnect.
    pub(super) last_disconnect_at: Option<std::time::Instant>,
    /// When a HELLO last displaced a live incumbent; see `TAKEOVER_MIN_INTERVAL`.
    pub(super) last_takeover_at: Option<std::time::Instant>,
    /// Session starts still allowed in this burst; see `StartBucket`.
    pub(super) session_starts: StartBucket,
    /// HELLOs refused by `session_starts`, for the rate-limited warn.
    pub(super) session_start_refusals: u64,
    /// When the refusal was last warned about (the warn is time-limited).
    pub(super) session_start_refusal_warned_at: Option<std::time::Instant>,
    /// Capabilities advertised by the connected client via HELLO. Defaults to
    /// all-disabled until the client sends a HELLO message.
    pub(super) client_caps: crate::transport::client_caps::ClientCapabilities,
    /// Bumped when the live session ends or is reset. A frame in flight
    /// started under an older epoch belongs to a client that is gone, and its
    /// results are discarded.
    pub(super) session_epoch: u64,
    /// Inbound datagrams whose `InboundKind` has no route on this path.
    ///
    /// The routing match does not fall through to `dispatch_ack_datagram`: an
    /// unrecognised, empty, or wrong-direction datagram is counted here instead
    /// of being handed to the ACK parser. A non-zero value means something is
    /// arriving that nothing claims; the ACK parser would otherwise report it
    /// as a malformed ACK.
    pub(super) unroutable_inbound_datagrams: u64,
    /// Last (width, height) the server emitted as a frame-dimensions datagram.
    /// `None` means we've never emitted dimensions (first frame upcoming).
    pub(super) last_emitted_dimensions: Option<(u32, u32)>,
    /// Frames remaining in the current retransmit window for the dimensions
    /// message. Each dimension change resets this to N=10. While > 0, every
    /// frame re-emits the dimensions datagram; loss tolerance is 0.05^10 ≈ 1e-13.
    pub(super) dimensions_retransmits_left: u8,
    /// Count of `wt_sessions` entries whose handshake is currently up,
    /// published to `GhostframeServer` so the capture loop in ghostframe-server can skip
    /// capture work when no consumer exists. Refreshed inside
    /// `compute_max_datagram_size` and in the run loop after handling events.
    ///
    /// A `watch` channel rather than an atomic so a capture loop can *park*
    /// on the 0 → non-zero transition instead of polling it. Polling meant the
    /// gate was only re-read once per poll interval, which put the whole
    /// interval between a client connecting and the first frame being
    /// scraped. `refresh_connected_session_count` notifies only on an actual
    /// change, so the per-frame refresh does not wake parked waiters.
    ///
    /// Dropping this sender (i.e. the `IoBridge` event loop exiting) closes
    /// the channel, which is how `GhostframeServer::wait_for_client` reports
    /// that no client can ever arrive.
    pub(super) connected_session_count: watch::Sender<usize>,
    /// `true` while no `wt_sessions` entry is connected. Flips on transitions
    /// so we can emit a single info-level log on each enter/leave instead of
    /// once per dropped frame. Initial `true` (we start with zero sessions).
    pub(super) was_idle: bool,
    /// Accumulator for partial feedback-stream messages. QUIC stream reads
    /// can split a single browser-side write into multiple chunks; we
    /// buffer them here and only consume complete messages, leaving any
    /// trailing partial in place for the next call. Cleared on garbage
    /// (unknown msg_type or unknown INPUT sub-kind) so a corrupt byte
    /// can't wedge the dispatcher forever.
    ///
    /// Keyed by sender: one connection's partial message must never be
    /// completed by another connection's bytes. Removed in `forget_session`.
    pub(super) feedback_recv_bufs: HashMap<
        (ConnectionHandle, Option<quinn_proto::StreamId>),
        ghostframe_protocol::feedback_stream::FeedbackStreamReader,
    >,
    /// One reader per repair-status stream (FEC v2 rev 6), keyed by the
    /// connection and the stream. Removed in `forget_session`.
    pub(super) status_streams:
        HashMap<(ConnectionHandle, quinn_proto::StreamId), repair_status::StatusStream>,
}

/// The access policy: who may connect, the re-checks, the peer lookups in flight.
pub(super) struct Access {
    /// When each connected peer is next checked against the access rule
    /// again (`GHOSTFRAME_ACCESS_RECHECK_SECS`). Pruned to the live
    /// connections by `sweep_rechecks` and cleared per handle by
    /// `forget_session`.
    pub(super) rechecker: SessionRechecker<ConnectionHandle>,
    /// Finished peer identity lookups, sent by the tasks
    /// `spawn_peer_lookups` starts and applied by the `run` loop. Both ends
    /// live here, so the channel never closes.
    pub(super) peer_lookup_tx: mpsc::UnboundedSender<(std::net::IpAddr, u64, PeerLookup)>,
    pub(super) peer_lookup_rx: mpsc::UnboundedReceiver<(std::net::IpAddr, u64, PeerLookup)>,
    /// The access policy and denial log the QUIC gate uses, kept so the
    /// web server can be given the same ones (`GhostframeServer::new`).
    pub(super) peer_access: Option<(Arc<AccessPolicy>, Arc<DenialLog>)>,
    /// Which `Origin` a WebTransport CONNECT may carry; handed to every new
    /// `WebTransportServer`. The default admits no browser origin.
    pub(super) origin_policy: Arc<crate::transport::origin::OriginPolicy>,
    /// Per-connection diagnostics admission: whether the connection's
    /// admission/recheck decision was `AllowReason::Owner`. Cleared by
    /// `forget_session`; updated from every admission and re-check decision.
    pub(super) owner_admitted: HashMap<ConnectionHandle, bool>,
}

/// Scale before any `DisplayInfo` arrives. 1.0 -- the server's current
/// behaviour, so a client that never negotiates sees no change.
pub(super) const DEFAULT_SCALE_MILLI: u16 = 1000;

/// How long a freshly accepted connection may take to send HELLO before the
/// server closes it. Armed at accept time so a half-open handshake is
/// covered too.
///
/// The budget is the WHOLE setup, not just the HELLO: QUIC handshake, HTTP/3
/// SETTINGS, the WebTransport CONNECT and its 200 (the client sends HELLO
/// only after that), then HELLO itself, all of it reliable and therefore
/// retransmitted with PTO backoff. On a 10 % loss link the browserless
/// scene at seed 0xB17E1000 needs 6.06 s from accept to HELLO (the other
/// four seeds need under a second); 5 s killed a legitimate client there.
/// 20 s leaves ~3x headroom over that and still bounds a silent
/// connection's hold on one of the `MAX_CONNECTIONS` slots.
pub(super) const HELLO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// How long an evicted session keeps its QUIC connection open so the
/// eviction notice can leave before CONNECTION_CLOSE.
pub(super) const EVICT_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// QUIC application close codes (ours).
pub(super) const CLOSE_CODE_EVICTED: u32 = 0x6701;

pub(super) const CLOSE_CODE_NO_HELLO: u32 = 0x6702;

pub(super) const CLOSE_CODE_TAKEOVER_RATE_LIMITED: u32 = 0x6703;

/// The peer no longer passes the access rule (see `transport::peer_auth`).
pub(super) const CLOSE_CODE_ACCESS_REVOKED: u32 = 0x6704;

/// A HELLO that would start a session, refused because sessions have been
/// starting too fast (see [`StartBucket`]).
pub(super) const CLOSE_CODE_SESSION_START_RATE_LIMITED: u32 = 0x6705;

/// Between queueing a close capsule (the code a browser reads from its
/// `closed` promise) and closing the connection: quinn-proto drops queued
/// stream data once the connection is closing, so the capsule has to be
/// transmitted first. The next `drain_outbound` hands it to quinn; this is the
/// margin for that turn. Best effort: the capsule is stream data, so a lost
/// packet or a full congestion window can still delay it past the close, and
/// the browser then sees what it saw before ("Connection lost.").
pub(super) const CLOSE_CAPSULE_GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// Minimum time between one HELLO displacing a live session and the next.
/// Each takeover evicts the incumbent and runs the session reset (palette,
/// classifier, scheduler, an all-tiles-dirty burst and an IDR), so two
/// clients alternating HELLOs would keep the server permanently resetting.
/// A refused newcomer is closed; the incumbent is untouched. A reconnect
/// after the incumbent has gone is not a takeover and is never limited.
pub(super) const TAKEOVER_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Session starts the server accepts in a burst. Every start after the first
/// ever runs `fire_session_reset` (palette, classifier, scheduler, an IDR and
/// about 20 frames of full-screen encode), whether or not it displaced
/// anyone, so a connect, HELLO, close loop costs the same as a takeover loop
/// that `TAKEOVER_MIN_INTERVAL` already limits. A few in a row must still
/// work: a person reloading the page is a close followed by a connect.
pub(super) const SESSION_START_BURST: u32 = 4;

/// The warn for refused session starts repeats at most this often.
const SESSION_START_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// One session start is earned back this often.
pub(super) const SESSION_START_REFILL: std::time::Duration = std::time::Duration::from_secs(2);

/// A token bucket over session starts: [`SESSION_START_BURST`] at most,
/// refilled at one per [`SESSION_START_REFILL`]. Pure, so it is tested with
/// explicit `Instant`s.
#[derive(Debug)]
pub(super) struct StartBucket {
    tokens: f64,
    at: Option<std::time::Instant>,
}

impl Default for StartBucket {
    fn default() -> Self {
        Self {
            tokens: f64::from(SESSION_START_BURST),
            at: None,
        }
    }
}

impl StartBucket {
    /// A bucket with no tokens. E2E test builds only, through
    /// `GHOSTFRAME_SESSION_START_BUCKET_EMPTY`.
    ///
    /// The e2e test that checks the 0x6705 close code reaches the browser page
    /// needs a refused session start. It cannot reliably drain the normal
    /// bucket by reloading the page: a reload round takes at least the page's
    /// own load time, and on a loaded CI runner that plus the settle is at or
    /// above [`SESSION_START_REFILL`] (2 s), so each start is refunded before
    /// the next one and the bucket stays near full (issue #525). Starting
    /// empty makes the first start the bucket judges fail. `at` is left
    /// `None` on purpose: the first [`take`](Self::take) earns no refill,
    /// however long the test waited before it, so that start is refused
    /// deterministically. Compiled out with the knob it serves (see
    /// `TransportConfig::session_start_bucket_empty`).
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub(super) fn empty() -> Self {
        Self {
            tokens: 0.0,
            at: None,
        }
    }

    /// Refill for the time since the last call, then take one token. `false`
    /// when none is left (nothing is taken).
    pub(super) fn take(&mut self, now: std::time::Instant) -> bool {
        // Time only moves forward here: an earlier `now` neither credits
        // tokens nor moves the reference point back (which would credit the
        // same interval twice on the next call).
        if let Some(at) = self.at {
            let elapsed = now.saturating_duration_since(at);
            self.tokens = (self.tokens
                + elapsed.as_secs_f64() / SESSION_START_REFILL.as_secs_f64())
            .min(f64::from(SESSION_START_BURST));
        }
        self.at = Some(self.at.map_or(now, |at| at.max(now)));
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The reason text of a server-initiated close, on the QUIC CONNECTION_CLOSE
/// and in the WebTransport close capsule.
pub(super) fn close_reason(code: u32) -> &'static str {
    match code {
        CLOSE_CODE_EVICTED => "evicted",
        CLOSE_CODE_NO_HELLO => "no HELLO before deadline",
        CLOSE_CODE_TAKEOVER_RATE_LIMITED => "session takeover rate limit",
        CLOSE_CODE_SESSION_START_RATE_LIMITED => "session start rate limit",
        CLOSE_CODE_ACCESS_REVOKED => "access revoked",
        _ => "closed",
    }
}

/// A pending server-initiated close of one connection.
#[derive(Clone, Copy, Debug)]
pub(super) struct CloseDeadline {
    pub(super) at: std::time::Instant,
    pub(super) code: u32,
}

impl IoBridge {
    /// Refresh the `connected_session_count` channel the capture loop reads
    /// to decide whether to scrape a frame. Counts only WT sessions whose H3
    /// handshake has completed (`wt.is_connected()`). Emits a single
    /// info-level log on each idle↔active transition.
    ///
    /// Called from `compute_max_datagram_size` (so the count is fresh every
    /// frame submission) AND from the run-loop's event drain (so a freshly
    /// established session unblocks ghostframe-server's gate even before the first
    /// frame is submitted — without this hook, no frame ever flows because
    /// the gate stays at 0 until a frame submission updates it, which can't
    /// happen until the gate opens. Classic bootstrap deadlock).
    ///
    /// `send_if_modified` rather than `send`: the per-frame call site would
    /// otherwise mark the value changed ~30 times a second and wake every
    /// parked `wait_for_client` waiter on each one. Notifying only on an
    /// actual change makes a park cost one wakeup per connect, not one per
    /// frame. It also means `send` can never fail here for want of
    /// receivers — `send_if_modified` ignores the receiver count.
    pub(super) fn refresh_connected_session_count(&mut self) {
        // Only the HELLO'd session counts: a connected-but-unidentified
        // connection must not open the capture gate or receive data.
        let connected = usize::from(
            self.sessions
                .last_hello_from
                .and_then(|h| self.sessions.wt_sessions.get(&h))
                .is_some_and(|wt| wt.is_connected()),
        );
        self.sessions
            .connected_session_count
            .send_if_modified(|current| {
                if *current == connected {
                    false
                } else {
                    *current = connected;
                    true
                }
            });
        let now_idle = connected == 0;
        if now_idle != self.sessions.was_idle {
            if now_idle {
                tracing::info!(
                    target: LOG_TARGET,
                    "all clients disconnected; capture loop will sleep until a client returns"
                );
            } else {
                tracing::info!(target: LOG_TARGET, connected, "client connected; resuming frame delivery");
            }
            self.sessions.was_idle = now_idle;
        }
    }

    /// Is `handle` the HELLO'd session? The authorisation predicate: only
    /// the live session may have its feedback honoured or receive data.
    pub(super) fn is_live(&self, handle: ConnectionHandle) -> bool {
        self.sessions.last_hello_from == Some(handle)
    }

    /// The live session's handle iff it can also be sent to: its WebTransport
    /// session is connected and the quinn connection is still present.
    pub(super) fn live_send_handle(&self) -> Option<ConnectionHandle> {
        self.live_connected_handle()
            .filter(|h| self.server.connections.contains_key(h))
    }

    /// The live session's handle iff its WebTransport session is connected.
    pub(super) fn live_connected_handle(&self) -> Option<ConnectionHandle> {
        let h = self.sessions.last_hello_from?;
        self.sessions
            .wt_sessions
            .get(&h)?
            .is_connected()
            .then_some(h)
    }

    /// Reset per-session state on a new WebTransport session. Called by
    /// `apply_hello` when a new session takes over (not for the first-ever
    /// session, where the reset body's RECONNECT-specific side effects --
    /// frame_mode -> H264, scheduler clear, force_dirty_frames=20,
    /// request_keyframe -- are no-ops that would break setups capturing
    /// frames before the client connects).
    /// Preserves cross-session palette bytes (warm cache) and, when the
    /// cfg-gated test hook GHOSTFRAME_SKIP_PALETTE_SESSION_RESET=1 is
    /// active, also preserves `palette_table.delivered`.
    pub(super) fn fire_session_reset(&mut self, handle: ConnectionHandle) {
        // New WebTransport session just became active.
        // Initialize frame_mode to H264 so the first frame
        // emits a single compact IDR (~50 datagrams) instead
        // of an all-tiles raw burst (~8000 datagrams) that
        // QUIC slow-start would mostly drop. The classifier leaves H.264
        // once the estimate is known and the tile codec's first pass fits
        // it (the bandwidth rule in `tile/classifier.rs`).
        // A frame the worker is still on belongs to the session being reset.
        self.sessions.session_epoch += 1;
        self.frame_path.dirty_tracker.reset();
        self.tile.metrics_tracker.reset();
        // An error the previous client sent is not the new client's.
        self.frame_path.deferred_decode_errors.clear();
        self.mode.classifier.reset();
        // The previous client's arrival stamps are on its own clock: a
        // baseline from them would be judged against the new client's.
        self.mode.suspension = Default::default();
        self.mode.adaptation_context.suspended = false;
        // The session starts in H.264 with nothing on the client's screen.
        self.mode.exit_repaint.on_session_reset();
        // The previous client's send rate and held run limit are not the new
        // client's.
        if let Some(a) = self.fec.fec_adapt.as_mut() {
            a.reset_session();
        }
        self.rate.bwe_samples_at_session_reset = self.rate.bwe.snapshot().samples_seen;
        self.mode.adaptation_context.estimate_known = false;
        self.rate.model.capacity.reset();
        self.rate.model.prev_growth_held = 0;
        self.rate.model.congestion_pending = false;
        self.tile.scheduler.clear();
        #[cfg(any(test, feature = "test-loss-injection"))]
        let preserve_delivered = self.hooks.loss.skip_palette_session_reset;
        #[cfg(not(any(test, feature = "test-loss-injection")))]
        let preserve_delivered = false;
        self.tile.palette_table.on_session_reset(preserve_delivered);
        if preserve_delivered {
            tracing::info!(
                target: LOG_TARGET,
                "test-hook: preserving palette_table.delivered across session reset (GHOSTFRAME_SKIP_PALETTE_SESSION_RESET=1)"
            );
        }
        self.mode.frame_mode = crate::tile::FrameMode::H264;
        self.h264.last_h264_frame_seq = None;
        self.h264.last_reset_request_idr_at = None;
        // The previous session's H.264 frames, hold, probe cache and queued
        // fragments are not the new client's.
        self.reset_h264_session();
        // Re-prime the frame-dimensions retransmit counter so
        // the new client receives the sentinel on its first
        // frames even if the screen has been at a stable
        // resolution for >FRAME_DIMENSIONS_RETRANSMITS frames.
        // Without this, the client's per-tile fallback resize
        // (gated on !frameDimensionsKnown) takes over and
        // re-introduces the canvas-resize-clears-tiles bug.
        self.sessions.dimensions_retransmits_left = FRAME_DIMENSIONS_RETRANSMITS;
        // Slow-start cushion: 20 frames of all-tiles-dirty so a tile
        // dropped during QUIC slow-start re-emerges as dirty on the
        // next frame. Each path has its own implementation — CPU's
        // `force_dirty_frames` runs dirty_tracker in no-commit mode;
        // GPU's `invalidate_baseline` drops prev_image and runs the
        // no-snapshot first-frame path for N frames.
        //
        // Both are set unconditionally. Without a frame worker (unit tests
        // only) the backend control is a no-op.
        self.frame_path.force_dirty_frames = 20;
        self.backend_apply(Control::InvalidateBaseline(20));
        // The cushion's all-dirty frames are a repaint, not demand.
        let now_us = now_std().duration_since(self.epoch).as_micros() as u64;
        self.mode.classifier.note_repaint(now_us);
        // The new client's first H.264 frame is an IDR whatever the encoder
        // was doing: the manager's plan epoch (`reset_session`) says so.
        //
        // info, not debug: this is the line that says a reconnecting client is
        // getting a clean slate rather than resuming, and at debug it was
        // invisible in exactly the production logs where that matters.
        tracing::info!(
            target: LOG_TARGET,
            ?handle,
            force_dirty_frames = self.frame_path.force_dirty_frames,
            "session reset: dirty tracker, scheduler and palette cleared; \
             keyframe requested"
        );
    }

    /// The client cannot decode H.264: stop offering it for this session. The
    /// next HELLO sets the capability afresh.
    pub(super) fn mark_h264_unavailable(&mut self) {
        self.sessions.client_caps.supports_h264 = false;
        self.mode.adaptation_context.supports_h264 = false;
        self.mode.adaptation_context.last_update_seq =
            self.mode.adaptation_context.last_update_seq.wrapping_add(1);
        self.mode
            .classifier
            .set_adaptation_context(self.mode.adaptation_context);
    }

    /// Tell the classifier whether any H.264 encoder can serve the stream.
    pub(super) fn set_h264_encoder_unavailable(&mut self, unavailable: bool) {
        self.mode.adaptation_context.h264_encoder_unavailable = unavailable;
        self.mode.adaptation_context.last_update_seq =
            self.mode.adaptation_context.last_update_seq.wrapping_add(1);
        self.mode
            .classifier
            .set_adaptation_context(self.mode.adaptation_context);
    }

    /// Return the capabilities most recently advertised by the client via HELLO.
    /// Returns `ClientCapabilities::default()` until the first HELLO is received.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn current_client_caps(&self) -> crate::transport::client_caps::ClientCapabilities {
        self.sessions.client_caps
    }

    /// Update capabilities from a parsed HELLO message.
    pub(crate) fn apply_hello(
        &mut self,
        from: ConnectionHandle,
        msg: crate::transport::client_caps::HelloMsg,
    ) {
        // A handle already forgotten (evicted earlier in the same collected
        // feedback batch) may still have a HELLO queued behind it. It has no
        // session to serve, so it must not become the live session.
        if !self.sessions.wt_sessions.contains_key(&from) {
            return;
        }
        // Already refused and waiting for its close: every further HELLO in
        // its buffer (2 bytes each, so thousands to a read) would otherwise
        // run the checks below, spend nothing, and log. The refusal stands.
        if self
            .sessions
            .close_deadlines
            .get(&from)
            .is_some_and(|d| d.code == CLOSE_CODE_SESSION_START_RATE_LIMITED)
        {
            return;
        }
        // Capture the previous value before overwriting it: the eviction
        // check below needs to know who held the session *before* this
        // HELLO, not `from` itself.
        let incumbent = self.sessions.last_hello_from;
        let now = now_std();
        let takeover = incumbent.is_some_and(|i| i != from);
        if takeover && self.takeover_rate_limited(now) {
            crate::transport::log_limit::warn_limited!(
                self.sessions.takeover_refusal_warns,
                target: LOG_TARGET,
                ?from,
                ?incumbent,
                "HELLO would displace the live session again within {:?}; closing the newcomer",
                TAKEOVER_MIN_INTERVAL
            );
            self.arm_close(from, CLOSE_CODE_TAKEOVER_RATE_LIMITED, now);
            return;
        }
        // Exactly the HELLOs that will run `fire_session_reset` below: a new
        // live session after the first ever. After the takeover check, so a
        // refused takeover spends no token, and before anything changes, so a
        // refused start releases nothing and displaces nobody.
        if incumbent != Some(from)
            && self.sessions.has_seen_prior_session
            && !self.sessions.session_starts.take(now)
        {
            self.sessions.session_start_refusals =
                self.sessions.session_start_refusals.saturating_add(1);
            // A warn the first time and then at most every 10 s, whatever the
            // count: a refusal days after the first must still be visible.
            let warn_due = self
                .sessions
                .session_start_refusal_warned_at
                .is_none_or(|t| now.saturating_duration_since(t) >= SESSION_START_WARN_INTERVAL);
            if warn_due {
                self.sessions.session_start_refusal_warned_at = Some(now);
                tracing::warn!(
                    target: LOG_TARGET,
                    ?from,
                    total = self.sessions.session_start_refusals,
                    "sessions are starting faster than {} per {:?}; closing the newcomer",
                    SESSION_START_BURST,
                    SESSION_START_REFILL * SESSION_START_BURST
                );
            } else {
                tracing::debug!(
                    target: LOG_TARGET,
                    ?from,
                    total = self.sessions.session_start_refusals,
                    "session start refused"
                );
            }
            self.arm_close(from, CLOSE_CODE_SESSION_START_RATE_LIMITED, now);
            return;
        }
        if takeover {
            self.sessions.last_takeover_at = Some(now);
        }
        // The incumbent's session ends here, but `last_hello_from` is about
        // to name the newcomer, so `forget_session` will no longer see the
        // incumbent as live when the eviction below reaches it. Release what
        // the incumbent holds now. After the rate-limit return above: a
        // refused takeover releases nothing.
        if incumbent.is_some_and(|i| i != from) {
            self.release_held_input();
        }
        self.sessions.last_hello_from = Some(from);
        // The HELLO arrived: the never-HELLO deadline no longer applies.
        self.sessions.close_deadlines.remove(&from);

        // A different connection becoming the live session is a takeover
        // (or the first ever). Per-session state of whoever came before
        // must not leak into the new session.
        if incumbent != Some(from) {
            self.reset_session_instruments(from);
            let now = now_std();
            tracing::info!(
                target: LOG_TARGET,
                ?from,
                gap_secs = self
                    .sessions.last_disconnect_at
                    .map(|t| now.saturating_duration_since(t).as_secs_f32()),
                carried_pending_entries = self.wire.reliable_emitter.pending_cache_entries(),
                "session live"
            );
            // One client at a time. A second client identifying itself
            // displaces the incumbent, which is told why.
            //
            // Keyed on HELLO rather than on session accept: a connection that
            // never identifies itself -- a port scan, an abandoned handshake,
            // a client that died mid-negotiation -- must not be able to kill
            // a working session.
            //
            // Evict BEFORE stamping the new session: eviction clears
            // `session_started_at`, which would erase the newcomer's stamp.
            if let Some(incumbent) = incumbent {
                self.evict_session(incumbent, EvictionReason::DisplacedByNewSession);
            }
            self.sessions.session_started_at = Some(now);
            self.host.pending_display_mode = None;
            self.host.display_scale_milli = DEFAULT_SCALE_MILLI;
        }

        // Reset per-session pipeline state for a new live session -- but not
        // for the first one ever (see `fire_session_reset`).
        if incumbent != Some(from) {
            if self.sessions.has_seen_prior_session {
                self.fire_session_reset(from);
            }
            self.sessions.has_seen_prior_session = true;
        }

        self.sessions.client_caps = msg.caps;
        self.host.input_echo.set_enabled(msg.caps.input_echo);
        // Mirror the H.264 capability into the adaptation context so the
        // classifier's hard override sees it on the very next decision —
        // without this push, the classifier would still think the client
        // supports H.264 until the next path-stats / feedback ingest.
        // `CAP_H264` covers decoding and the acked-reference feedback (FRAME_ACK,
        // RESET_REQUEST): the only H.264 path recovers by acked references, so
        // a client without it gets tiles.
        self.mode.adaptation_context.supports_h264 = msg.caps.supports_h264;
        self.mode.adaptation_context.last_update_seq =
            self.mode.adaptation_context.last_update_seq.wrapping_add(1);
        self.mode
            .classifier
            .set_adaptation_context(self.mode.adaptation_context);
        tracing::info!(
            target: LOG_TARGET,
            ?from,
            supports_h264 = msg.caps.supports_h264,
            input_echo = msg.caps.input_echo,
            "HELLO received, client capabilities updated"
        );
    }

    /// Which session most recently sent HELLO. `None` until the first HELLO
    /// arrives. Eviction (`apply_hello`) reads the `last_hello_from` field
    /// directly rather than through this accessor, which exists for tests.
    #[cfg(test)]
    pub(crate) fn last_hello_from(&self) -> Option<ConnectionHandle> {
        self.sessions.last_hello_from
    }

    /// Cleanup for a connection that is gone, whether quinn reported
    /// `ConnectionLost` or `QuicServer::handle_timeout` reaped it silently.
    ///
    /// Only the live session's loss touches server-wide state: a stale or
    /// never-HELLO'd connection dying (a scanner timing out, an evicted
    /// session finishing its close) must not wipe the live session's
    /// retransmit cache or reset its clocks.
    pub(super) fn on_connection_gone(&mut self, handle: ConnectionHandle, reason: &str) {
        // Must be read before forget_session clears it.
        let was_live = self.sessions.last_hello_from == Some(handle);
        // Everything needed to reconstruct the gap later: how long this
        // session lasted, and how much undelivered state died with it.
        // clear_cache() below would otherwise discard all of it silently.
        let discarded = self.wire.reliable_emitter.pending_cache_entries();
        let discarded_bytes = self.wire.reliable_emitter.bytes_in_flight();
        let now = now_std();
        tracing::info!(
            target: LOG_TARGET,
            ?handle,
            reason,
            was_live,
            session_secs = self
                .sessions.session_started_at
                .map(|t| now.saturating_duration_since(t).as_secs_f32()),
            discarded_pending_entries = if was_live { discarded } else { 0 },
            discarded_bytes = if was_live { discarded_bytes } else { 0 },
            "connection lost"
        );
        self.forget_session(handle);
        if was_live {
            self.sessions.session_epoch += 1;
            self.sessions.session_started_at = None;
            self.sessions.last_disconnect_at = Some(now);
            // Delivery-guarantee invariant: when the session ends,
            // un-ACKed tile-passes are no longer deliverable and must not
            // occupy memory or fire spurious retransmits for the next
            // client. ReliableTileEmitter is shared across sessions; the
            // design has one live client at a time.
            self.wire.reliable_emitter.clear_cache();
        }
    }

    /// Release every key and button the live session still holds down
    /// through the input injector, once per session end. Never logs which
    /// (the keysyms are what the operator typed: see the INPUT arm of
    /// `dispatch_feedback_bytes`).
    pub(super) fn release_held_input(&mut self) {
        if self.host.held_input.is_empty() {
            return;
        }
        let Some(injector) = self.host.input_injector.as_ref() else {
            return;
        };
        let released = self.host.held_input.release_all(injector.as_ref());
        tracing::info!(
            target: LOG_TARGET,
            released,
            "session ended with input held; released it"
        );
    }

    /// Forget everything keyed by a connection handle. Every site that drops
    /// a session must go through here: quinn reuses handles from a slab, so
    /// a forgotten entry can alias a future connection.
    pub(super) fn forget_session(&mut self, handle: ConnectionHandle) {
        if self.sessions.last_hello_from == Some(handle) {
            // The live session is going: what it holds down is released.
            self.release_held_input();
            // The live session is going; a frame in flight is its.
            self.sessions.session_epoch += 1;
            // So is an error it left waiting for that frame.
            self.frame_path.deferred_decode_errors.clear();
        }
        // The session-scoped instruments describe this connection; quinn
        // reuses handles, so a stale mirror would alias the next one.
        if self.sessions.last_hello_from == Some(handle)
            || self.loss.departures_handle == Some(handle)
        {
            self.telemetry.instr.reset_session_scope(0);
            self.release_departures();
            // The H.264 frame tracker, IDR hold, rate limit and queued
            // fragments are session state too, and the handle may be reused.
            self.reset_h264_session();
        }
        // Abort any held trace tail / clear pending trace state while the
        // session's stream state is still present.
        self.forget_trace_session(handle);
        self.sessions.wt_sessions.remove(&handle);
        self.sessions
            .feedback_recv_bufs
            .retain(|(h, _), _| *h != handle);
        self.sessions
            .status_streams
            .retain(|(h, _), _| *h != handle);
        self.sessions.close_deadlines.remove(&handle);
        self.access.rechecker.forget(&handle);
        self.access.owner_admitted.remove(&handle);
        self.stats.forget_session(handle);
        if self.sessions.last_hello_from == Some(handle) {
            self.sessions.last_hello_from = None;
        }
    }

    /// A new QUIC connection has fully established — start its H3
    /// handshake.
    ///
    /// No stale-session prune here. Dropping every other session on a new QUIC
    /// connection would displace an incumbent before it could be told why, and
    /// let a connection that never identified itself kill a working session.
    /// Eviction is keyed on HELLO instead (see `apply_hello`). The page-reload
    /// flood is still covered: the reloaded client's HELLO arrives within a
    /// round-trip of `Connected` and evicts the stale session then -- see
    /// `reconnect_ends_with_one_session_and_a_cleared_emitter_cache`, which
    /// asserts exactly that. Only a connection that never identifies itself
    /// waits for quinn's idle timeout, and such a connection is not the one
    /// flooding you. If stale sessions ever *do* flood, the fix is to close
    /// the QUIC connection on eviction, not to prune on connect.
    ///
    /// Extracted to its own method (rather than inlined in the
    /// `Event::Connected` arm) so a unit test can call it directly and
    /// prove that property: reintroducing the deleted prune here makes
    /// `establishing_a_second_connection_does_not_disturb_an_existing_session`
    /// fail -- verified by hand, then reverted.
    pub(super) fn on_connection_established(&mut self, handle: ConnectionHandle) {
        // Closes the loop opened by the `connection lost` line: together the
        // two bound the interval during which the server was serving nobody.
        // Without `gap_secs` that interval could only be inferred from
        // timestamps, which is exactly the arithmetic you do not want to be
        // doing while reading a field report.
        let now = now_std();
        tracing::info!(
            target: LOG_TARGET,
            ?handle,
            gap_secs = self
                .sessions.last_disconnect_at
                .map(|t| now.saturating_duration_since(t).as_secs_f32()),
            carried_pending_entries = self.wire.reliable_emitter.pending_cache_entries(),
            "connection established"
        );
        // Backstop against a reused slab key: quinn recycles handles, so any
        // state a previous holder left behind must not alias this
        // connection. Keep the never-HELLO deadline armed at accept time.
        let armed = self
            .sessions
            .close_deadlines
            .remove(&handle)
            .filter(|d| d.code == CLOSE_CODE_NO_HELLO);
        // Ownership was recorded from the admission decision when the handle
        // was accepted; the cleanup above must not drop it for the live
        // connection that is only now surfacing `Event::Connected`.
        let owner = self.access.owner_admitted.get(&handle).copied();
        self.forget_session(handle);
        if let Some(d) = armed {
            self.sessions.close_deadlines.insert(handle, d);
        }
        if let Some(owner) = owner {
            self.access.owner_admitted.insert(handle, owner);
        }
        // `forget_session` also dropped the connection's re-check clock that
        // `sweep_close_deadlines` started at accept; start it again.
        self.track_recheck(handle, now_std());
        let origin_policy = self.access.origin_policy.clone();
        let client_warns = self.sessions.client_warns.clone();
        let wt = self.sessions.wt_sessions.entry(handle).or_insert_with(|| {
            WebTransportServer::with_origin_policy(origin_policy).with_client_warns(client_warns)
        });
        if let Some(conn) = self.server.connections.get_mut(&handle) {
            wt.on_new_connection(conn);
        }
    }

    /// Tell `handle` it has been displaced, then drop it.
    ///
    /// Best-effort: the notice is a datagram, so it can be lost, and the
    /// client then falls back to a generic disconnect. Sent three times
    /// because a single loss should not swallow it.
    ///
    /// **Three is a guess, not a measurement, and it buys less than it
    /// looks like.** The three copies are queued back-to-back, and quinn
    /// packs queued DATAGRAM frames into one packet while space remains
    /// (`connection/mod.rs`, the DATAGRAM loop) -- at ~15 bytes each they
    /// normally share a single UDP packet and are lost together. They help
    /// only when other traffic splits them across packets. Real loss
    /// resistance needs a reliable stream, not a larger
    /// number.
    ///
    /// No grace-period sleep before dropping the session: `forget_session`
    /// only removes our own bookkeeping (`wt_sessions`, etc.) -- it does not
    /// touch `self.server.connections`, so the underlying QUIC connection
    /// stays open and keeps being driven by the normal `poll_transmit`
    /// loop. The eviction datagrams queued below are flushed on that
    /// schedule same as any other datagram; the connection itself is only
    /// reclaimed later, by quinn's idle timeout via `Event::ConnectionLost`.
    ///
    /// **The send below has zero unit-test coverage.** `self.server
    /// .connections.get_mut(&handle)` never yields `Some` in a unit-test
    /// bridge -- the test helpers attach a `wt_sessions` entry without ever
    /// running a real `quinn_proto` handshake, so the send is always
    /// skipped and `EVICTION_REPEATS` could be set to 0 without a single
    /// test failing. Driving it honestly needs a real `Connection`, which
    /// is what the end-to-end connection test exercises; that
    /// is the coverage for this half of the method, not anything here.
    pub(super) fn evict_session(&mut self, handle: ConnectionHandle, reason: EvictionReason) {
        // A guess, not a measurement -- see this method's doc comment.
        const EVICTION_REPEATS: usize = 3;
        self.sessions.session_epoch += 1;

        let datagram = build_eviction_record(reason);
        let mut notices_sent = 0usize;
        // Rev 6 framing: what the live session's packer still holds goes out
        // before the notice, and the notice is a lone PLAIN frame (framed by
        // a throwaway packer when `handle` is no longer the live session).
        let framed_live = self.sessions.last_hello_from == Some(handle);
        if framed_live {
            self.flush_bundles();
        }
        if let Some(conn) = self.server.connections.get_mut(&handle)
            && let Some(wt) = self.sessions.wt_sessions.get_mut(&handle)
        {
            for _ in 0..EVICTION_REPEATS {
                let Some(max_dg) = conn
                    .datagrams()
                    .max_size()
                    .map(|raw| raw.saturating_sub(wt.datagram_framing_len()))
                    .filter(|&m| m > 0)
                else {
                    break;
                };
                let now_us = self.wire.reliable_emitter.emit_us64(now_std());
                let mut scratch;
                let packer = if framed_live {
                    &mut self.wire.packer
                } else {
                    scratch = crate::transport::fec_tx::packer::Packer::new();
                    &mut scratch
                };
                let bundles = packer.lone(&datagram, max_dg, now_us);
                let Some(b) = bundles.into_iter().next_back() else {
                    break;
                };
                let frame = b.bytes;
                // Deliberately discarded: `Disabled` means the session
                // is already gone (the outcome we are driving towards)
                // and `Blocked` means quinn's send buffer is full,
                // which retrying in this loop cannot drain. Count what
                // left so the log says whether the client could have
                // learned the reason -- eviction fires exactly when a
                // session is loaded, so a full send buffer here is the
                // likely state, not the exotic one (see the
                // `datagram_send_errs` field note: these failures are
                // overwhelmingly `Blocked`).
                if wt.send_datagram(conn, &frame).is_ok() {
                    notices_sent += 1;
                    // Not put in the departure tracker, though it is in
                    // quinn's FIFO: this session is forgotten just below,
                    // which discards the tracker with it, and the byte
                    // arithmetic reads the session's own counter, which
                    // counts it.
                    // Only the live session's sends are billed: the
                    // notice usually goes to a session that is no longer it.
                    if self.sessions.last_hello_from == Some(handle) {
                        let framing = wt.datagram_framing_len();
                        self.telemetry
                            .instr
                            .offered
                            .bill(WireClass::Control, frame.len(), framing);
                        // Billed to the bucket after the fact, like every
                        // datagram that does not wait in a queue.
                        self.rate.admission.charge(frame.len() + framing);
                        self.telemetry.instr.admission.soft_charged_bytes +=
                            (frame.len() + framing) as u64;
                    }
                }
            }
            // After the notices, on the same session: a browser's `closed`
            // resolves with the eviction code. The 1 s `EVICT_CLOSE_GRACE`
            // below lets it leave before the QUIC close.
            wt.close_session(conn, CLOSE_CODE_EVICTED, close_reason(CLOSE_CODE_EVICTED));
        }
        // Same shape as the `connection lost` line, because an eviction is the
        // other way a session ends and a reader should not have to know which
        // happened to find the same facts. session_secs/discarded_* are read
        // BEFORE clear_cache() below, which is what destroys them.
        let now = now_std();
        tracing::info!(
            target: LOG_TARGET,
            ?handle,
            ?reason,
            notices_sent,
            session_secs = self
                .sessions.session_started_at
                .map(|t| now.saturating_duration_since(t).as_secs_f32()),
            discarded_pending_entries = self.wire.reliable_emitter.pending_cache_entries(),
            discarded_bytes = self.wire.reliable_emitter.bytes_in_flight(),
            "evicting session"
        );
        self.sessions.session_started_at = None;
        self.sessions.last_disconnect_at = Some(now);
        // The displaced session's pending entries are un-ACKable, and left in place they
        // flood the link until RTO. `clear_cache()` is server-global, not
        // scoped to `handle` -- clearing it here is correct only because
        // of the one-client-at-a-time invariant this method enforces; a
        // future multi-client design would need a per-session cache.
        self.wire.reliable_emitter.clear_cache();
        self.forget_session(handle);
        // Close the QUIC connection once the notice has had time to leave.
        // Inserted AFTER forget_session, which clears the handle's entry;
        // the sweep closes by handle and does not need `wt_sessions`.
        self.sessions.close_deadlines.insert(
            handle,
            CloseDeadline {
                at: now_std() + EVICT_CLOSE_GRACE,
                code: CLOSE_CODE_EVICTED,
            },
        );
    }

    fn takeover_rate_limited(&self, now: std::time::Instant) -> bool {
        self.sessions
            .last_takeover_at
            .is_some_and(|t| now.saturating_duration_since(t) < TAKEOVER_MIN_INTERVAL)
    }

    /// Re-check connected peers that are due, and close those that no longer
    /// pass. The lookup is the gate's: immediate sources answer inline, real
    /// ones are queued for `spawn_peer_lookups` (a blocking WhoIs on a worker
    /// thread, never on this loop) and answered through `apply_peer_lookup`.
    pub(super) fn sweep_rechecks(&mut self, now: std::time::Instant) {
        // Sessions are added when accepted and dropped by `forget_session`;
        // the full reconciliation below catches any that left without one
        // (a drained connection reaped by the server) and is only worth its
        // cost, a map over every connection, when something is due.
        if self.access.rechecker.next_due().is_none_or(|due| due > now) {
            return;
        }
        self.access.rechecker.sync(
            self.server
                .connections
                .iter()
                // A connection already closing (revoked, evicted) is not a
                // session to keep checking.
                .filter(|(_, c)| !c.is_closed())
                .map(|(h, c)| (*h, c.remote_address().ip())),
            now,
        );
        let (close, outcomes) = self
            .access
            .rechecker
            .run_due_observed(self.server.peer_gate_mut(), now);
        for (handle, outcome) in outcomes {
            match outcome {
                Recheck::Allowed => self.set_owner_admitted(handle, true),
                Recheck::AllowedListed | Recheck::LookupFailed => {
                    self.set_owner_admitted(handle, false)
                }
                Recheck::Revoked | Recheck::Pending => {}
            }
        }
        for handle in close {
            self.revoke_session(handle, now);
        }
    }

    /// Start the re-check clock of a live connection (a no-op for one that
    /// is gone or already tracked at the same address).
    fn track_recheck(&mut self, handle: ConnectionHandle, now: std::time::Instant) {
        if let Some(c) = self.server.connections.get(&handle) {
            self.access
                .rechecker
                .track(handle, c.remote_address().ip(), now);
        }
    }

    /// Close a connected session whose peer no longer passes the access rule.
    pub(super) fn revoke_session(&mut self, handle: ConnectionHandle, now: std::time::Instant) {
        tracing::warn!(
            target: LOG_TARGET,
            ?handle,
            "peer no longer passes the access rule; closing its session"
        );
        // The capsule first: `on_connection_gone` drops the session it is
        // written on.
        let capsule = self.queue_close_capsule(handle, CLOSE_CODE_ACCESS_REVOKED);
        // Server-wide cleanup for the live session, then the close itself.
        // Inserted AFTER forget_session, which clears the handle's entry.
        self.on_connection_gone(handle, "access revoked");
        let at = if capsule {
            now + CLOSE_CAPSULE_GRACE
        } else {
            now
        };
        self.sessions.close_deadlines.insert(
            handle,
            CloseDeadline {
                at,
                code: CLOSE_CODE_ACCESS_REVOKED,
            },
        );
    }

    /// Queue the WebTransport CLOSE_WEBTRANSPORT_SESSION capsule for `handle`,
    /// so a browser's `closed` promise resolves with `code` and the reason
    /// instead of rejecting on a bare QUIC close ("Connection lost."). `false`
    /// when the handle has no live session or the capsule did not fit.
    fn queue_close_capsule(&mut self, handle: ConnectionHandle, code: u32) -> bool {
        match (
            self.server.connections.get_mut(&handle),
            self.sessions.wt_sessions.get_mut(&handle),
        ) {
            (Some(conn), Some(wt)) => wt.close_session(conn, code, close_reason(code)),
            _ => false,
        }
    }

    /// Close `handle` with `code` at `at`: write the close capsule now, and,
    /// when it was queued, push the QUIC close back by [`CLOSE_CAPSULE_GRACE`]
    /// so the capsule leaves first.
    fn arm_close(&mut self, handle: ConnectionHandle, code: u32, at: std::time::Instant) {
        // The same close already pending (a repeat HELLO from a connection
        // refused with 0x6703): its capsule is written and its stream
        // finished, so a second write would fail, be taken for "no capsule",
        // and pull the QUIC close forward over the first.
        if self
            .sessions
            .close_deadlines
            .get(&handle)
            .is_some_and(|d| d.code == code)
        {
            return;
        }
        let at = if self.queue_close_capsule(handle, code) {
            at.max(now_std() + CLOSE_CAPSULE_GRACE)
        } else {
            at
        };
        self.sessions
            .close_deadlines
            .insert(handle, CloseDeadline { at, code });
    }

    /// `arm_close` for a test that has no session to refuse a HELLO on.
    #[cfg(test)]
    pub(super) fn arm_close_for_test(
        &mut self,
        handle: ConnectionHandle,
        code: u32,
        at: std::time::Instant,
    ) {
        self.arm_close(handle, code, at);
    }

    /// Arm the never-HELLO deadline for a freshly accepted connection.
    pub(super) fn arm_hello_deadline(&mut self, handle: ConnectionHandle, now: std::time::Instant) {
        self.sessions.close_deadlines.insert(
            handle,
            CloseDeadline {
                at: now + HELLO_DEADLINE,
                code: CLOSE_CODE_NO_HELLO,
            },
        );
    }

    /// Arm deadlines for newly accepted connections, then close every
    /// connection whose deadline has passed. Run before the first
    /// `drain_outbound` of a turn so CONNECTION_CLOSE is transmitted.
    ///
    /// A local close emits no `ConnectionLost`, so the sweep does the
    /// per-handle cleanup itself; the drained connection is later reaped by
    /// `QuicServer::handle_timeout`, which runs `on_connection_gone` (a no-op
    /// for server-wide state, the handle no longer being live).
    pub(super) fn sweep_close_deadlines(&mut self, now: std::time::Instant) {
        for (handle, owner) in self.server.take_accepted_with_owner() {
            self.arm_hello_deadline(handle, now);
            // Its re-check clock starts here, so `sweep_rechecks` need not
            // rescan every connection on every turn to find new ones.
            self.track_recheck(handle, now);
            self.set_owner_admitted(handle, owner);
        }
        let due: Vec<(ConnectionHandle, CloseDeadline)> = self
            .sessions
            .close_deadlines
            .iter()
            .filter(|(_, d)| d.at <= now)
            .map(|(h, d)| (*h, *d))
            .collect();
        for (handle, d) in due {
            self.sessions.close_deadlines.remove(&handle);
            if let Some(conn) = self.server.connections.get_mut(&handle) {
                let reason = close_reason(d.code).as_bytes();
                tracing::info!(target: LOG_TARGET, ?handle, code = d.code, "closing connection at deadline");
                conn.close(
                    now,
                    quinn_proto::VarInt::from_u32(d.code),
                    bytes::Bytes::from_static(reason),
                );
            }
            self.forget_session(handle);
        }
    }
}
