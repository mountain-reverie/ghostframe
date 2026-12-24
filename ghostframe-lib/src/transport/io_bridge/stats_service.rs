// SPDX-License-Identifier: AGPL-3.0-or-later
//! The connection-stats service: per-session subscription state, the 1 Hz
//! sampler and the frame writes (spec `docs/specs/stats-panel-design.md`
//! section 1.2).
//!
//! It reads counters that already exist and adds no per-datagram or per-tile
//! work: a subscribed session costs one `StatsInputs` read a second. Nothing
//! is sent before a subscribe or after an unsubscribe.

use super::*;

/// What the bridge counts and measures: the transport probe, the instruments, the cumulative
/// emission counters and the latency trackers.
pub(super) struct Telemetry {
    /// Transport measurements (see `transport_probe`). Measurement only.
    pub(super) transport_probe: TransportProbe,
    /// Transport instruments (offered bytes by class, FIFO series,
    /// budget-binding counts, ECN). Measurement only, never read by a decision.
    pub(super) instr: transport_probe::Instruments,
    /// Lifetime counters of datagrams handed to `send_datagram` per codec.
    /// Counted post-fragmentation, regardless of send success — the
    /// `datagram_send_errs` counter above tracks the failure subset. The
    /// purpose is to give us a server-side number directly comparable to
    /// the client's cumulative `rx{r:.. s:.. p:.. c:.. h:..}` stats so we
    /// can tell whether un-rendered tiles are server-side (never emitted),
    /// quinn-side (Blocked → counted in `datagram_send_errs`), or
    /// wire-side (emitted minus errs > client rx).
    pub(super) cumulative_datagrams_emitted: CumulativeEmitCounters,
    /// Last frame seq at which we logged the cumulative-emit counters.
    /// Throttles the periodic `cumulative emit` log to once per
    /// `CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES` frames (≈ 2 s at 30 fps).
    pub(super) last_cumulative_emit_log_frame: u32,
    /// Per-frame unique-color histogram accumulator, gated by
    /// `GHOSTFRAME_DIAGNOSE_COLOR_HIST=1`. Buckets dirty-tile
    /// `unique_colors` values to answer "is the background really
    /// breaking the 16-color PalRle threshold per 32×32 tile, or is the
    /// classifier sending tiles to Cdf53 that should have been PalRle?".
    pub(super) color_histogram_accumulator: UniqueColorHistogram,
    /// Per-frame bump counts, reset on every `cumulative emit` log.
    /// Drives the "did the server keep bumping generations after the
    /// initial burst?" question that the client's
    /// `cdf53-coverage: refined=0/14p` distribution surfaced — repeated
    /// `bump_generation` mid-refinement supersedes the prior
    /// generation's pending passes (`drain_*` queues `retain` Superseded
    /// entries on the next tick), so a tile that keeps getting marked
    /// dirty never finishes any single generation's 14-pass burst.
    /// Counters are total (across all tiles), separated by emission path
    /// so we can correlate with the scheduler-emission-policy site
    /// (`dispatch_dirty_tiles_via_scheduler` line 1007: priority-queue
    /// path, non-cdf53 codecs only; encode step dirty-cdf53 line 2630;
    /// encode step escalation line 2711).
    pub(super) bump_count_accumulator: BumpCountAccumulator,
    /// Cumulative bytes of CDF53 critical-tier (passes 0-3) datagrams
    /// emitted since startup. Counts every successful emit including
    /// retransmits, because the BWE-side rate computation should reflect
    /// actual wire utilization. Reset never; the per-second logger
    /// derives rates from the snapshot delta.
    pub(super) bytes_emitted_critical: u64,
    /// Cumulative bytes of CDF53 refinement-tier (passes 4-13) datagrams
    /// emitted since startup. Same semantics as `bytes_emitted_critical`.
    pub(super) bytes_emitted_refinement: u64,
    /// Wire bytes of H.264 frames (fragments) sent since startup.
    /// Cumulative like the tile counters above, which are tile-only.
    pub(super) bytes_emitted_h264: u64,
    /// Per-tier ACK round-trip latency stats. See `TierLatencyStats`'s doc comment for the exact
    /// latency expression and the drain site in `run()` for where it's
    /// computed.
    pub(super) critical_latency_stats: TierLatencyStats,
    /// Same as `critical_latency_stats`, for `PassTier::Refinement`.
    pub(super) refinement_latency_stats: TierLatencyStats,
    /// `queued_at -> ACK` per-tier latency stats. Same
    /// accumulation site (`run()`'s `bwe_samples_buffer` drain) as
    /// `critical_latency_stats`, but measured from `BweSample::queued_at`
    /// (via `CacheEntry::queued_at`, ultimately `TileWork::queued_at`)
    /// rather than `last_sent_at`. This is the interval scheduler
    /// prioritisation (pass-major drain, and later tier budgeting)
    /// actually shortens: `last_sent_at -> ACK` starts only when a pass
    /// leaves, so it cannot see queueing delay incurred before that.
    pub(super) queued_critical_latency_stats: TierLatencyStats,
    /// Same as `queued_critical_latency_stats`, for `PassTier::Refinement`.
    pub(super) queued_refinement_latency_stats: TierLatencyStats,
    /// Rolling enqueue -> ACK latency window. Statistics only: recorded once
    /// per sample at the same drain site as the `*_latency_stats` fields
    /// above (`ack_latency_us`, before it's routed to a per-tier bucket) and
    /// logged as `rto_ack_latency_p95_us`. It does not set the retransmission
    /// deadline: that is `reliable_emitter.rtt`'s probe timeout, from
    /// departure-based samples. See `ack_latency::AckLatencyTracker`.
    pub(super) ack_latency_tracker: crate::transport::ack_latency::AckLatencyTracker,
    /// Snapshot of (critical, refinement) byte counters at the previous
    /// periodic-log tick, used to derive per-window rates without
    /// polluting the cumulative counters.
    pub(super) bytes_emitted_snapshot: (u64, u64, u64),
}

/// The statistics service: the sessions subscribed to the stats stream and its counters.
pub(super) struct StatsService {
    /// Stats subscriptions, by connection handle. Cleared per handle by
    /// `forget_session`; see `stats_service`.
    pub(super) stats_sessions: HashMap<ConnectionHandle, StatsSession>,
    /// What the stats service has done (cumulative).
    stats_counters: StatsCounters,
    /// The last schema id handed out. Process-wide and monotonic (skipping 0),
    /// so a schema from a new connection never repeats one the client saw.
    stats_schema_seq: u16,
}
use crate::transport::stats_table::{self, StatsInputs};
use crate::transport::webtransport::StatsWrite;
use ghostframe_protocol::stats::StatsSample;

/// The sampling period.
const STATS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// One session's subscription. Keyed by connection handle in
/// `IoBridge::stats_sessions` and removed by `forget_session`: quinn reuses
/// handles, so a leftover entry would alias the next connection.
#[derive(Debug, Default)]
pub(super) struct StatsSession {
    /// The client asked for stats and has not asked to stop.
    pub(super) subscribed: bool,
    /// A schema is owed: set by every `on`, cleared when one is written.
    pub(super) schema_pending: bool,
    /// The id of the last schema written; samples are built against it.
    pub(super) schema_id: Option<u16>,
    /// When the next sample (or schema retry) is due; `None` means now.
    pub(super) next_sample_at: Option<std::time::Instant>,
    /// A malformed subscribe has been logged for this session.
    pub(super) malformed_logged: bool,
    /// A dropped frame has been logged (at INFO) since the last `on`: a stock
    /// deploy logs `ghostframe=info`, and a stream that silently fails (no
    /// stream pinned, permanently blocked, a table that no longer encodes)
    /// must be visible there, once, not only in DEBUG counters.
    pub(super) drop_logged: bool,
}

/// What the service has done, cumulative for the process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatsCounters {
    pub(super) schemas_sent: u64,
    pub(super) samples_sent: u64,
    /// Frames refused because the stream had no room or owed a tail.
    pub(super) frames_blocked: u64,
    /// Frames with nowhere to go: no stream, a gone stream, or no connection.
    pub(super) frames_no_stream: u64,
    /// Frames that could not be built within the wire limits.
    pub(super) encode_failures: u64,
    pub(super) subscribes_malformed: u64,
}

impl IoBridge {
    /// Apply a well-formed `STATS_SUBSCRIBE` from the live session `from`.
    ///
    /// `on` owes a schema (even a repeated `on`: that is how a reopened panel
    /// resynchronises) and makes the first sample due at once. `off` stops
    /// everything and owes nothing.
    pub(super) fn apply_stats_subscribe(
        &mut self,
        from: ConnectionHandle,
        stream: Option<quinn_proto::StreamId>,
        on: bool,
    ) {
        let pinned = self
            .sessions
            .wt_sessions
            .get_mut(&from)
            .is_some_and(|wt| match stream {
                Some(sid) => wt.note_stats_subscribe_on(sid),
                None => wt.note_stats_subscribe(),
            });
        let st = self.stats.stats_sessions.entry(from).or_default();
        st.subscribed = on;
        st.schema_pending = on;
        st.next_sample_at = None;
        st.drop_logged = false;
        tracing::debug!(target: LOG_TARGET, ?from, on, pinned, "stats subscription changed");
        if !on {
            let c = self.stats.stats_counters;
            tracing::debug!(
                target: LOG_TARGET,
                ?from,
                schemas_sent = c.schemas_sent,
                samples_sent = c.samples_sent,
                frames_blocked = c.frames_blocked,
                frames_no_stream = c.frames_no_stream,
                encode_failures = c.encode_failures,
                "stats stream stopped"
            );
        }
    }
}

impl IoBridge {
    /// Read the numbers one sample is built from. One place, so the table and
    /// the bridge cannot disagree about a source.
    pub(super) fn stats_inputs(&self, handle: ConnectionHandle) -> StatsInputs {
        let rtt = if self.wire.reliable_emitter.rtt.has_sample() {
            Some(self.wire.reliable_emitter.rtt.srtt())
        } else {
            // Before the first acknowledgement sample: quinn's own path RTT.
            self.live_path_rtt()
        };
        let h264_backend = if self.h264.availability != h264_refs::H264Availability::Available {
            "unavailable"
        } else if self.h264.backend_kind.is_empty() {
            "none"
        } else {
            self.h264.backend_kind
        };
        StatsInputs {
            rtt_ms: rtt.map_or(0.0, |d| d.as_secs_f64() * 1e3),
            // The bridge clock, like `session_started_at` it is measured from.
            uptime_s: self.sessions.session_started_at.map_or(0.0, |t| {
                now_std().saturating_duration_since(t).as_secs_f64()
            }),
            bwe_bps: self.rate.bwe.snapshot().bitrate_bps as f64,
            rate_target_bps: f64::from(self.h264.stats.rate_target_bps),
            sent_bytes: self
                .sessions
                .wt_sessions
                .get(&handle)
                .map_or(0, |wt| wt.datagram_bytes_enqueued()) as f64,
            frame_mode: match self.mode.frame_mode {
                crate::tile::FrameMode::H264 => "h264",
                crate::tile::FrameMode::TileCodec => "tile",
            },
            mode_reason: self.mode.classifier.last_decision_reason(),
            h264_backend,
            loss_path_resends: self.wire.reliable_emitter.stats.loss_path_resends as f64,
            loss_verdicts: self.telemetry.instr.losses_declared as f64,
            nacks_received: (self.wire.reliable_emitter.stats.nack_hit
                + self.wire.reliable_emitter.stats.nack_miss) as f64,
        }
    }

    /// Write one frame, counting what happened. `true` when it is on the
    /// stream.
    pub(super) fn write_stats_counted(&mut self, handle: ConnectionHandle, frame: &[u8]) -> bool {
        #[cfg(test)]
        if let Some(log) = self.hooks.test.stats_capture_for_test.as_mut() {
            log.push((handle, frame.to_vec()));
            return true;
        }
        let stale_trace_tail = self.trace_tail_is_stale();
        let mut aborted_tail = false;
        let outcome = match (
            self.sessions.wt_sessions.get_mut(&handle),
            self.server.connections.get_mut(&handle),
        ) {
            (Some(wt), Some(conn)) => {
                if stale_trace_tail && wt.stats_tail_is_trace() {
                    aborted_tail = wt.abort_trace_tail(conn);
                }
                if aborted_tail {
                    StatsWrite::NoStream
                } else {
                    wt.write_stats_frame(conn, frame)
                }
            }
            _ => StatsWrite::NoStream,
        };
        if aborted_tail {
            self.trace.counters.records_dropped_blocked = self
                .trace
                .counters
                .records_dropped_blocked
                .saturating_add(1);
        }
        match outcome {
            StatsWrite::Written => true,
            StatsWrite::Blocked => {
                self.stats.stats_counters.frames_blocked += 1;
                self.stats.note_stats_drop(handle, "stream blocked");
                false
            }
            StatsWrite::NoStream | StatsWrite::StreamGone => {
                self.stats.stats_counters.frames_no_stream += 1;
                self.stats.note_stats_drop(handle, "no stats stream");
                false
            }
        }
    }

    /// Finish a frame whose write was cut short, for every session that owes
    /// one, subscribed or not: a started frame must reach the client whole or
    /// its reader desyncs, and the next sample may be a second away (after an
    /// `off`, never). One pass over the session map, no allocation, a no-op
    /// when nothing is held.
    fn flush_held_stats_tails(&mut self) {
        #[cfg(test)]
        if self.hooks.test.stats_capture_for_test.is_some() {
            return;
        }
        let diagnostics = self.diagnostics.as_ref();
        let trace = &mut self.trace;
        let connections = &mut self.server.connections;
        for (h, wt) in self.sessions.wt_sessions.iter_mut() {
            if wt.stats_tail_len() == 0 {
                continue;
            }
            if wt.stats_tail_is_trace() {
                // Re-check local capture immediately before flushing an
                // owner-only trace suffix: operator disable/clear or TTL expiry
                // must abort it rather than let a concurrent turn finish it.
                let live_generation = diagnostics
                    .and_then(|d| d.capturing_status())
                    .map(|status| status.generation);
                if live_generation.is_none() || live_generation != trace.generation {
                    if let Some(conn) = connections.get_mut(h)
                        && wt.abort_trace_tail(conn)
                    {
                        trace.counters.records_dropped_blocked =
                            trace.counters.records_dropped_blocked.saturating_add(1);
                    }
                    continue;
                }
            }
            if let Some(conn) = connections.get_mut(h) {
                // A tail dropped because the stream is gone is a frame lost
                // to a missing stream, like any other.
                if wt.flush_stats_tail(conn) == StatsWrite::StreamGone {
                    self.stats.stats_counters.frames_no_stream += 1;
                }
            }
        }
    }

    /// Send what is due to every subscribed session: the schema it is owed,
    /// then a sample, at most once per [`STATS_INTERVAL`]. A frame that cannot
    /// be written is dropped and counted; a schema that could not be written
    /// stays owed and is retried at the next interval (a sample is never sent
    /// against a schema the client has not received).
    ///
    /// Cheap on every loop turn (turns follow datagram batches, work is due
    /// at most once a second): when no subscribed session is due it returns
    /// after two passes over the (tiny) session maps (`wt_sessions` for held
    /// tails, then `stats_sessions` for due work), with no allocation. The
    /// handle list below is built only when something is due.
    pub(super) fn service_stats(&mut self, now: std::time::Instant) {
        // Reconcile capture before flushing held tails: disabling, clearing or
        // expiring capture must abort a pending trace tail rather than let the
        // ordinary stats writer finish transmitting it.
        self.sync_trace_capture();
        self.flush_held_stats_tails();
        let any_due = self
            .stats
            .stats_sessions
            .values()
            .any(|s| s.subscribed && s.next_sample_at.is_none_or(|t| now >= t));
        if !any_due {
            return;
        }
        let mut handles: Vec<ConnectionHandle> = self
            .stats
            .stats_sessions
            .iter()
            .filter(|(_, s)| s.subscribed)
            .map(|(h, _)| *h)
            .collect();
        handles.sort_by_key(|h| h.0);
        for h in handles {
            let Some(st) = self.stats.stats_sessions.get_mut(&h) else {
                continue;
            };
            if st.next_sample_at.is_some_and(|t| now < t) {
                continue;
            }
            st.next_sample_at = Some(now + STATS_INTERVAL);
            let schema_pending = st.schema_pending;
            let mut schema_id = st.schema_id;

            if schema_pending {
                let id = self.stats.next_stats_schema_id();
                let Ok(frame) = stats_table::schema(id).try_encode_frame() else {
                    self.stats.stats_counters.encode_failures += 1;
                    self.stats.note_stats_drop(h, "schema does not encode");
                    continue;
                };
                if !self.write_stats_counted(h, &frame) {
                    continue;
                }
                self.stats.stats_counters.schemas_sent += 1;
                schema_id = Some(id);
                if let Some(st) = self.stats.stats_sessions.get_mut(&h) {
                    st.schema_pending = false;
                    st.schema_id = schema_id;
                }
            }
            let Some(schema_id) = schema_id else {
                continue;
            };

            let sample = StatsSample {
                schema_id,
                timestamp_us: now.saturating_duration_since(self.epoch).as_micros() as u64,
                values: self.stats_inputs(h).values(),
            };
            let Ok(frame) = sample.try_encode_frame() else {
                self.stats.stats_counters.encode_failures += 1;
                self.stats.note_stats_drop(h, "sample does not encode");
                continue;
            };
            if self.write_stats_counted(h, &frame) {
                self.stats.stats_counters.samples_sent += 1;
            }
        }
    }
}
impl StatsService {
    /// A service with no subscriptions, zeroed counters and no schema id handed out.
    pub(super) fn new() -> Self {
        Self {
            stats_sessions: HashMap::new(),
            stats_counters: StatsCounters::default(),
            stats_schema_seq: 0,
        }
    }

    /// Drop a closed connection's subscription.
    pub(super) fn forget_session(&mut self, handle: ConnectionHandle) {
        self.stats_sessions.remove(&handle);
    }

    /// A `STATS_SUBSCRIBE` that did not decode: counted always, logged once
    /// per session. The message is fixed-length, so the caller still skips it.
    pub(super) fn note_malformed_stats_subscribe(&mut self, from: ConnectionHandle) {
        self.stats_counters.subscribes_malformed += 1;
        let st = self.stats_sessions.entry(from).or_default();
        if !st.malformed_logged {
            st.malformed_logged = true;
            tracing::warn!(
                target: LOG_TARGET,
                ?from,
                "malformed stats subscribe; ignored (logged once per session)"
            );
        }
    }

    /// The next schema id: process-wide, monotonic, never 0.
    fn next_stats_schema_id(&mut self) -> u16 {
        self.stats_schema_seq = self.stats_schema_seq.wrapping_add(1);
        if self.stats_schema_seq == 0 {
            self.stats_schema_seq = 1;
        }
        self.stats_schema_seq
    }

    /// Note that a frame could not be sent. The counters say how often; this
    /// puts one INFO line in a stock journal the first time per subscription
    /// (see `StatsSession::drop_logged`). `true` when it logged.
    fn note_stats_drop(&mut self, handle: ConnectionHandle, why: &str) -> bool {
        let c = self.stats_counters;
        let st = self.stats_sessions.entry(handle).or_default();
        if st.drop_logged {
            return false;
        }
        st.drop_logged = true;
        tracing::info!(
            target: LOG_TARGET,
            ?handle,
            why,
            frames_blocked = c.frames_blocked,
            frames_no_stream = c.frames_no_stream,
            encode_failures = c.encode_failures,
            "stats frame dropped (logged once per subscription; the counters keep running)"
        );
        true
    }

    /// When the service next has something to do, for the event loop's timer.
    pub(super) fn stats_next_due(&self) -> Option<std::time::Instant> {
        self.stats_sessions
            .values()
            .filter(|s| s.subscribed)
            .map(|s| s.next_sample_at.unwrap_or_else(now_std))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge with one live session, `h`, and the stats writes captured
    /// instead of sent (a unit test has no quinn connection).
    async fn bridge() -> (IoBridge, ConnectionHandle) {
        let (our_end, _peer) = tokio::net::UnixStream::pair().expect("pair");
        let server = QuicServer::new().expect("QuicServer::new");
        let mut b = IoBridge::new_with_stream_for_test(our_end, server);
        let h = ConnectionHandle(0);
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.sessions.last_hello_from = Some(h);
        b.hooks.test.stats_capture_for_test = Some(Vec::new());
        (b, h)
    }

    #[tokio::test]
    async fn a_subscribe_message_turns_the_subscription_on_and_off() {
        let (mut b, h) = bridge().await;
        assert!(
            b.stats.stats_sessions.is_empty(),
            "no state before a subscribe"
        );
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        assert!(b.stats.stats_sessions.get(&h).is_some_and(|s| s.subscribed));
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 0]);
        assert!(
            b.stats
                .stats_sessions
                .get(&h)
                .is_some_and(|s| !s.subscribed)
        );
    }

    #[tokio::test]
    async fn a_subscribe_from_a_session_that_never_said_hello_is_ignored() {
        let (mut b, _h) = bridge().await;
        let stranger = ConnectionHandle(5);
        b.sessions
            .wt_sessions
            .insert(stranger, WebTransportServer::default());
        b.dispatch_feedback_bytes(stranger, &[0x07, 1, 0, 1]);
        assert!(
            b.stats.stats_sessions.is_empty(),
            "only the live session may switch the stream on: the existing HELLO gate"
        );
    }

    #[tokio::test]
    async fn a_malformed_subscribe_is_ignored_counted_and_keeps_the_stream_in_step() {
        let (mut b, h) = bridge().await;
        // `on` = 7 is malformed; the message is fixed-length, so the valid
        // subscribe behind it in the same read must still be applied.
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 7, 0x07, 1, 0, 1]);
        assert!(b.stats.stats_sessions.get(&h).is_some_and(|s| s.subscribed));
        assert_eq!(b.stats.stats_counters.subscribes_malformed, 1);
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 9]);
        assert_eq!(b.stats.stats_counters.subscribes_malformed, 2);
        assert!(
            b.stats
                .stats_sessions
                .get(&h)
                .is_some_and(|s| s.malformed_logged),
            "the log line is once per session; the count is not"
        );
    }

    #[tokio::test]
    async fn a_subscribe_split_across_reads_is_applied_when_whole() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1]);
        assert!(
            b.stats.stats_sessions.is_empty(),
            "half a message does nothing"
        );
        b.dispatch_feedback_bytes(h, &[0, 1]);
        assert!(b.stats.stats_sessions.get(&h).is_some_and(|s| s.subscribed));
    }

    #[tokio::test]
    async fn forgetting_a_session_clears_its_subscription() {
        // quinn reuses connection handles: a stale subscription would leak
        // into whichever connection gets this handle next.
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        assert!(b.stats.stats_sessions.contains_key(&h));
        b.forget_session(h);
        assert!(
            !b.stats.stats_sessions.contains_key(&h),
            "forget_session must clear the stats subscription"
        );
    }

    use ghostframe_protocol::stats::{
        MetricValue, SERVER_MSG_STATS_SAMPLE, SERVER_MSG_STATS_SCHEMA, ServerFrameReader,
        StatsSample, StatsSchema,
    };

    /// Everything captured since the last call, decoded as `(type, payload)`.
    fn captured(b: &mut IoBridge) -> Vec<(u8, Vec<u8>)> {
        let raw = std::mem::take(
            b.hooks
                .test
                .stats_capture_for_test
                .as_mut()
                .expect("capture is on"),
        );
        let mut r = ServerFrameReader::default();
        for (_, f) in raw {
            r.push(&f);
        }
        let mut out = Vec::new();
        while let Some(f) = r.next_frame() {
            out.push(f.expect("the server only writes whole frames"));
        }
        out
    }

    fn decode_schema(f: &(u8, Vec<u8>)) -> StatsSchema {
        assert_eq!(f.0, SERVER_MSG_STATS_SCHEMA);
        StatsSchema::decode_payload(&f.1).expect("schema decodes")
    }

    fn decode_sample(f: &(u8, Vec<u8>), schema: &StatsSchema) -> StatsSample {
        assert_eq!(f.0, SERVER_MSG_STATS_SAMPLE);
        StatsSample::decode_payload(&f.1, schema).expect("sample decodes against its schema")
    }

    fn num(schema: &StatsSchema, s: &StatsSample, name: &str) -> f64 {
        let i = schema
            .metrics
            .iter()
            .position(|m| m.name == name)
            .expect(name);
        match &s.values[i] {
            MetricValue::Num(x) => *x,
            MetricValue::Text(t) => panic!("{name} is text {t:?}"),
        }
    }

    fn text(schema: &StatsSchema, s: &StatsSample, name: &str) -> String {
        let i = schema
            .metrics
            .iter()
            .position(|m| m.name == name)
            .expect(name);
        match &s.values[i] {
            MetricValue::Text(t) => t.clone(),
            MetricValue::Num(x) => panic!("{name} is number {x}"),
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_before_a_subscribe() {
        let (mut b, _h) = bridge().await;
        let now = now_std();
        b.service_stats(now);
        b.service_stats(now + std::time::Duration::from_secs(5));
        assert!(captured(&mut b).is_empty());
        assert_eq!(b.stats.stats_counters, StatsCounters::default());
    }

    #[tokio::test]
    async fn a_subscribe_is_answered_with_a_schema_and_a_first_sample_in_one_turn() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        b.service_stats(now_std());
        let frames = captured(&mut b);
        assert_eq!(frames.len(), 2, "schema then sample: {frames:?}");
        let schema = decode_schema(&frames[0]);
        assert_ne!(schema.schema_id, 0);
        assert_eq!(schema.metrics.len(), stats_table::Stat::ALL.len());
        assert_eq!(schema.server_version, stats_table::SERVER_VERSION);
        let sample = decode_sample(&frames[1], &schema);
        assert_eq!(sample.schema_id, schema.schema_id);
        assert_eq!(sample.values.len(), schema.metrics.len());
        assert_eq!(b.stats.stats_counters.schemas_sent, 1);
        assert_eq!(b.stats.stats_counters.samples_sent, 1);
    }

    #[tokio::test]
    async fn samples_follow_once_a_second_and_never_faster() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        let t0 = now_std();
        b.service_stats(t0);
        let _ = captured(&mut b);

        b.service_stats(t0 + std::time::Duration::from_millis(400));
        b.service_stats(t0 + std::time::Duration::from_millis(999));
        assert!(captured(&mut b).is_empty(), "not due yet");

        b.service_stats(t0 + std::time::Duration::from_millis(1000));
        let frames = captured(&mut b);
        assert_eq!(frames.len(), 1, "one sample, no schema: {frames:?}");
        assert_eq!(frames[0].0, SERVER_MSG_STATS_SAMPLE);

        // Called twice at the same instant: still one.
        b.service_stats(t0 + std::time::Duration::from_millis(1000));
        assert!(captured(&mut b).is_empty());
    }

    #[tokio::test]
    async fn an_unsubscribe_stops_everything() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        let t0 = now_std();
        b.service_stats(t0);
        let _ = captured(&mut b);
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 0]);
        for s in 1..=5 {
            b.service_stats(t0 + std::time::Duration::from_secs(s));
        }
        assert!(
            captured(&mut b).is_empty(),
            "off means off, and no schema either"
        );
    }

    #[tokio::test]
    async fn a_repeated_subscribe_resends_the_schema_with_a_new_id() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        let t0 = now_std();
        b.service_stats(t0);
        let first = decode_schema(&captured(&mut b)[0]);

        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        b.service_stats(t0 + std::time::Duration::from_millis(10));
        let frames = captured(&mut b);
        assert_eq!(frames.len(), 2, "schema and a sample at once: {frames:?}");
        let second = decode_schema(&frames[0]);
        assert_ne!(
            second.schema_id, first.schema_id,
            "the client clears its rings on a new id"
        );
        assert_eq!(
            decode_sample(&frames[1], &second).schema_id,
            second.schema_id
        );
    }

    #[tokio::test]
    async fn a_forgotten_handle_that_quinn_reuses_gets_no_stats() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        b.forget_session(h);
        // The same handle, a different connection, which never subscribed.
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.sessions.last_hello_from = Some(h);
        b.service_stats(now_std() + std::time::Duration::from_secs(5));
        assert!(
            captured(&mut b).is_empty(),
            "the old subscription must not alias the new connection"
        );
    }

    #[tokio::test]
    async fn a_sample_reads_the_live_counters() {
        let (mut b, h) = bridge().await;
        // Distinct non-zero values, so a swapped source cannot pass.
        b.wire.reliable_emitter.stats.loss_path_resends = 5;
        b.wire.reliable_emitter.stats.nack_hit = 2;
        b.wire.reliable_emitter.stats.nack_miss = 3;
        b.telemetry.instr.losses_declared = 9;
        b.wire
            .reliable_emitter
            .rtt
            .on_sample(std::time::Duration::from_millis(40));
        b.sessions.session_started_at =
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(5));
        b.mode.frame_mode = crate::tile::FrameMode::TileCodec;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        b.service_stats(now_std());
        let frames = captured(&mut b);
        let schema = decode_schema(&frames[0]);
        let s = decode_sample(&frames[1], &schema);

        assert_eq!(num(&schema, &s, "ghostframe.loss.path_resends"), 5.0);
        assert_eq!(
            num(&schema, &s, "ghostframe.loss.nacks_received"),
            5.0,
            "hit + miss"
        );
        assert_eq!(num(&schema, &s, "ghostframe.loss.verdicts"), 9.0);
        let rtt = num(&schema, &s, "ghostframe.rtt.smoothed");
        assert!(
            (rtt - 40.0).abs() < 0.5,
            "the first sample initialises srtt: {rtt}"
        );
        assert!(num(&schema, &s, "ghostframe.session.uptime") >= 5.0);
        assert_eq!(
            num(&schema, &s, "ghostframe.bwe.estimate"),
            b.rate.bwe.snapshot().bitrate_bps as f64,
            "the estimate is the bridge's own, not a copy that can drift"
        );
        assert!(
            num(&schema, &s, "ghostframe.bwe.estimate") > 0.0,
            "a zero estimate is a dead probe"
        );
        assert_eq!(text(&schema, &s, "ghostframe.frame.mode"), "tile");
        assert_eq!(text(&schema, &s, "ghostframe.frame.mode_reason"), "none");
        assert_eq!(text(&schema, &s, "ghostframe.h264.backend"), "none");
    }

    #[tokio::test]
    async fn the_event_loop_wakes_for_the_next_sample() {
        let (mut b, h) = bridge().await;
        assert!(
            b.next_wake_deadline().is_none(),
            "premise: nothing else is pending"
        );
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        let t0 = now_std();
        b.service_stats(t0);
        let due = b
            .next_wake_deadline()
            .expect("a subscribed session needs a wake");
        // `>=` a whole interval, not `> t0`: without the `next_sample_at`
        // stamp the deadline falls back to "now", which is just after `t0`.
        assert!(
            due >= t0 + STATS_INTERVAL
                && due <= t0 + STATS_INTERVAL + std::time::Duration::from_millis(50),
            "{due:?}"
        );
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 0]);
        assert!(
            b.next_wake_deadline().is_none(),
            "an unsubscribed session needs none"
        );
    }

    #[tokio::test]
    async fn a_dropped_frame_is_logged_once_per_subscription() {
        let (mut b, h) = bridge().await;
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        assert!(!b.stats.stats_sessions[&h].drop_logged);
        assert!(
            b.stats.note_stats_drop(h, "stream blocked"),
            "the first drop is the one that logs"
        );
        assert!(
            !b.stats.note_stats_drop(h, "stream blocked"),
            "later drops stay quiet"
        );
        assert!(b.stats.stats_sessions[&h].drop_logged);
        // A reopened panel is a new subscription and may log again.
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        assert!(b.stats.note_stats_drop(h, "stream blocked"));
    }

    #[tokio::test]
    async fn an_unsubscribed_session_gets_nothing_while_another_is_served() {
        let (mut b, h) = bridge().await;
        let other = ConnectionHandle(1);
        b.sessions
            .wt_sessions
            .insert(other, WebTransportServer::default());
        // A session that unsubscribed after being sent a schema.
        b.stats.stats_sessions.insert(
            other,
            StatsSession {
                subscribed: false,
                schema_id: Some(9),
                ..StatsSession::default()
            },
        );
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        b.service_stats(now_std());
        let raw = b
            .hooks
            .test
            .stats_capture_for_test
            .as_ref()
            .expect("capture is on");
        assert!(
            !raw.is_empty(),
            "premise: the subscribed session was served"
        );
        assert!(
            raw.iter().all(|(w, _)| *w == h),
            "only the subscribed session: {:?}",
            raw.iter().map(|(w, _)| w).collect::<Vec<_>>()
        );
    }

    /// Run one step of the back-to-back pair with the bridge's own server
    /// (the pair's `step_all` drives `pair.server`, so the two trade places
    /// for the step).
    fn step_with_bridge(
        b: &mut IoBridge,
        pair: &mut crate::transport::quic_pair::Pair,
        dt: std::time::Duration,
    ) {
        std::mem::swap(&mut b.server, &mut pair.server);
        pair.step_all(dt);
        std::mem::swap(&mut b.server, &mut pair.server);
    }

    /// The per-turn flush in `service_stats`, end to end over a real quinn
    /// connection: a frame cut short by a full stream window must finish by
    /// itself once the client drains, with no further frame due and the
    /// subscription already off. Deleting the `flush_held_stats_tails` call
    /// from `service_stats` leaves the tail owed forever.
    #[tokio::test]
    async fn service_stats_finishes_a_held_tail_without_another_frame() {
        use crate::transport::quic_pair::Pair;
        use std::time::Duration;

        let mut pair = Pair::new(65536);
        let h = pair.server_handle;
        let (mut b, _) = bridge().await;
        b.hooks.test.stats_capture_for_test = None;
        b.sessions.wt_sessions.clear();
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.sessions.last_hello_from = Some(h);
        // The bridge owns the pair's server from here on.
        std::mem::swap(&mut b.server, &mut pair.server);

        // The client opens its feedback stream and subscribes on it. It has
        // no WebTransport header, as the native client's has none.
        let sid = pair
            .client
            .streams()
            .open(quinn_proto::Dir::Bi)
            .expect("open");
        pair.client
            .send_stream(sid)
            .write(&[0x01, 0x07, 1, 0, 1])
            .expect("subscribe");
        step_with_bridge(&mut b, &mut pair, Duration::from_millis(2));
        let accepted = b
            .server
            .connections
            .get_mut(&h)
            .expect("server connection")
            .streams()
            .accept(quinn_proto::Dir::Bi);
        assert_eq!(accepted, Some(sid), "premise: the server sees the stream");
        b.sessions
            .wt_sessions
            .get_mut(&h)
            .unwrap()
            .test_feed_feedback_stream(sid, &[0x01, 0x07, 1, 0, 1]);
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 1]);
        assert!(b.stats.stats_sessions.get(&h).is_some_and(|s| s.subscribed));

        // The client does not read: write frames until the window is full.
        let frame = StatsSample {
            schema_id: 1,
            timestamp_us: 7,
            values: vec![MetricValue::Text("x".repeat(200))],
        }
        .encode_frame();
        let mut written = 0usize;
        for i in 0..200_000usize {
            assert!(i < 199_999, "premise: the window fills");
            if !b.write_stats_counted(h, &frame) {
                panic!("a frame was refused before any tail was held (frame {i})");
            }
            written += 1;
            if b.sessions.wt_sessions[&h].stats_tail_len() > 0 {
                break;
            }
        }
        let owed = b.sessions.wt_sessions[&h].stats_tail_len();
        assert!(owed > 0, "premise: a partial write left a tail");

        // The panel switches off: nothing is due, no frame will be written.
        b.dispatch_feedback_bytes(h, &[0x07, 1, 0, 0]);
        assert!(
            b.stats
                .stats_sessions
                .get(&h)
                .is_some_and(|s| !s.subscribed)
        );

        // Only the loop turn's `service_stats` runs while the client drains.
        let mut reader = ServerFrameReader::default();
        let mut frames = 0usize;
        for _ in 0..400 {
            step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
            {
                let mut rs = pair.client.recv_stream(sid);
                let mut chunks = rs.read(true).expect("client reads its stream");
                while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
                    reader.push(&chunk.bytes);
                }
                let _ = chunks.finalize();
            }
            while let Some(f) = reader.next_frame() {
                f.expect("the client received only whole frames");
                frames += 1;
            }
            b.service_stats(pair.now);
            if b.sessions.wt_sessions[&h].stats_tail_len() == 0 {
                break;
            }
        }
        assert_eq!(
            b.sessions.wt_sessions[&h].stats_tail_len(),
            0,
            "service_stats must flush the held tail by itself"
        );
        for _ in 0..20 {
            step_with_bridge(&mut b, &mut pair, Duration::from_millis(5));
            let mut rs = pair.client.recv_stream(sid);
            let mut chunks = rs.read(true).expect("client reads its stream");
            while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
                reader.push(&chunk.bytes);
            }
            let _ = chunks.finalize();
            while let Some(f) = reader.next_frame() {
                f.expect("the client received only whole frames");
                frames += 1;
            }
        }
        assert_eq!(reader.buffered(), 0, "no half frame is left in the reader");
        assert_eq!(
            frames, written,
            "every frame reported written arrived whole"
        );
    }
}
