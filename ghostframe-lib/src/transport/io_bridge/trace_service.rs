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

use ghostframe_diagnostics::trace::{SERVER_TRACE_RING_CAPACITY, ServerTraceRecord, TraceRing};
use ghostframe_protocol::trace::TraceRecordWire;
use std::collections::HashSet;

/// Snapshot of the server trace ring published to `GhostframeServer`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TraceSnapshot {
    /// Capture generation the records belong to (`None` when off/expired).
    pub generation: Option<u64>,
    /// Newest bounded records, oldest first.
    pub recent_traces: Vec<ServerTraceRecord>,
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
}

/// Per-bridge trace state: the bounded echo ring, the capture generation it
/// belongs to, the subscribed handles and the cumulative counters.
#[derive(Debug)]
pub(super) struct TraceService {
    /// Bounded ring of echo records while capturing. Empty and unallocated
    /// until capture is first enabled.
    pub(super) ring: TraceRing<ServerTraceRecord>,
    /// Generation the ring was last synchronized with.
    pub(super) generation: Option<u64>,
    /// Whether the published snapshot is stale.
    pub(super) dirty: bool,
    /// Connections whose live owner asked for trace records.
    pub(super) subscriptions: HashSet<ConnectionHandle>,
    pub(super) counters: TraceCounters,
}

impl TraceService {
    pub(super) fn new() -> Self {
        Self {
            ring: TraceRing::new(SERVER_TRACE_RING_CAPACITY),
            generation: None,
            dirty: false,
            subscriptions: HashSet::new(),
            counters: TraceCounters::default(),
        }
    }

    pub(super) fn forget_session(&mut self, handle: ConnectionHandle) {
        self.subscriptions.remove(&handle);
    }
}

impl IoBridge {
    /// A receiver on the server trace snapshot, mirroring `snapshot_rx`.
    pub(crate) fn trace_snapshot_rx(&self) -> watch::Receiver<TraceSnapshot> {
        self.trace_snapshot_tx.subscribe()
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
    /// decision, dropping any trace subscription when owner access ends.
    pub(super) fn set_owner_admitted(&mut self, handle: ConnectionHandle, owner: bool) {
        self.access.owner_admitted.insert(handle, owner);
        if !owner {
            self.trace.subscriptions.remove(&handle);
            self.abort_trace_tail(handle);
        }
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

    /// Record one echoed frame's trace while capture is on: push to the
    /// bounded ring and, if the live session is owner-subscribed, write the
    /// append-only `TRACE_RECORD` frame non-blocking on the return stream.
    pub(super) fn note_echo_trace(
        &mut self,
        frame_seq: u32,
        capture_us: u32,
        input_echo: u32,
        stages: [u32; 2],
        echo_source: u8,
    ) {
        // Off path: atomic load only, no clock read, no allocation.
        if self.sync_trace_capture().is_none() {
            return;
        }
        let Some(handle) = self.sessions.last_hello_from else {
            return;
        };
        if !self.is_owner_admitted(handle) {
            return;
        }
        let record = ServerTraceRecord {
            frame_seq,
            input_echo,
            echo_source,
            capture_us,
            stages,
            ..Default::default()
        };
        self.trace.ring.push(record);
        self.trace.dirty = true;
        self.trace.counters.records_recorded =
            self.trace.counters.records_recorded.saturating_add(1);
        self.maybe_send_trace_record(&record);
    }

    fn maybe_send_trace_record(&mut self, record: &ServerTraceRecord) {
        let Some(handle) = self.sessions.last_hello_from else {
            return;
        };
        if !self.trace.subscriptions.contains(&handle) {
            return;
        }
        if !self.is_owner_admitted(handle) {
            self.trace.subscriptions.remove(&handle);
            return;
        }
        let frame = match TraceRecordWire::from_record(record).try_encode_frame() {
            Ok(f) => f,
            Err(_) => {
                self.trace.counters.encode_failures =
                    self.trace.counters.encode_failures.saturating_add(1);
                return;
            }
        };
        self.write_trace_counted(handle, &frame);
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
        let now_us = now_std().duration_since(b.epoch).as_micros() as u64;
        b.host.input_echo.set_enabled(true);
        b.host
            .input_echo
            .on_injected(stamp, now_us.saturating_sub(1000));
        b.frame_path.capture_started_us = now_us.saturating_sub(100).max(1);
        b.queue_frame_info(seq, 0x1122_3344, None);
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
        let record = b.trace.ring.as_slice()[0];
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
        assert_eq!(snap.recent_traces, vec![record]);
    }

    #[tokio::test]
    async fn nothing_is_recorded_or_sent_while_off_or_unsubscribed() {
        // Off gate: no ring write and no return-stream frame.
        let mut off = bridge_with(None);
        let h = ConnectionHandle(1);
        attach_owner(&mut off, h, true);
        subscribe(&mut off, h, true);
        push_echo(&mut off, 1, 10);
        assert!(off.trace.ring.is_empty());
        assert_eq!(off.trace.counters, TraceCounters::default());
        off.publish_trace_snapshot();
        assert!(off.trace_snapshot_rx().borrow().recent_traces.is_empty());

        // Capturing but not subscribed: ring records, no wire send.
        let mut diag_on = bridge_with(Some(capturing()));
        attach_owner(&mut diag_on, h, true);
        push_echo(&mut diag_on, 2, 20);
        assert_eq!(diag_on.trace.ring.len(), 1);
        assert_eq!(diag_on.trace.counters.records_recorded, 1);
        assert_eq!(diag_on.trace.counters.records_sent, 0);
        assert!(take_frames(&mut diag_on).is_empty());

        // Unsubscribe stops sending but the server ring still records.
        subscribe(&mut diag_on, h, true);
        subscribe(&mut diag_on, h, false);
        push_echo(&mut diag_on, 3, 30);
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
        for handle in [listed_login, listed_tag] {
            b.sessions.last_hello_from = Some(handle);
            subscribe(&mut b, handle, true);
            assert!(
                !b.trace.subscriptions.contains(&handle),
                "listed login/tag cannot subscribe to trace records"
            );
        }
        assert_eq!(b.trace.counters.subscribes_refused, 2);
        b.sessions.last_hello_from = Some(h);
        push_echo(&mut b, 4, 40);
        assert_eq!(b.trace.ring.len(), 1, "server ring is session-independent");
        assert_eq!(b.trace.counters.records_sent, 0);
        assert!(take_frames(&mut b).is_empty());

        // A subsequent owner demotion drops an existing subscription and
        // sends nothing after it.
        subscribe(&mut b, h, true);
        assert!(b.trace.subscriptions.contains(&h));
        push_echo(&mut b, 5, 50);
        assert_eq!(b.trace.counters.records_sent, 1);
        let _ = take_frames(&mut b);
        b.set_owner_admitted(h, false);
        assert!(
            b.trace.subscriptions.is_empty(),
            "recheck demotion clears the subscription"
        );
        push_echo(&mut b, 6, 60);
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
        }
        let ring = b.trace.ring.as_slice();
        assert_eq!(ring.len(), SERVER_TRACE_RING_CAPACITY);
        assert_eq!(ring[0].frame_seq, 7, "oldest dropped first");
        assert_eq!(ring[ring.len() - 1].frame_seq, (total - 1) as u32);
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
        assert_eq!(b.trace.ring.len(), 1);
        assert_eq!(b.trace.ring.as_slice()[0].frame_seq, 999);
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

    #[tokio::test]
    async fn a_trace_frame_with_no_stream_is_dropped_counted() {
        let mut b = bridge_with(Some(capturing()));
        let h = ConnectionHandle(15);
        attach_owner(&mut b, h, true);
        subscribe(&mut b, h, true);
        // No capture hook and no quinn connection: write returns NoStream.
        b.hooks.test.stats_capture_for_test = None;
        push_echo(&mut b, 1, 1);
        assert_eq!(b.trace.counters.records_recorded, 1);
        assert_eq!(b.trace.counters.records_sent, 0);
        assert_eq!(b.trace.counters.records_dropped_no_stream, 1);
    }
}
