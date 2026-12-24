// SPDX-License-Identifier: AGPL-3.0-or-later
//! Minimal HTTP/3 + WebTransport handshake, implemented as a sans-IO layer on
//! top of quinn-proto.
//!
//! [`WebTransportServer`] owns no QUIC state; its methods receive a mutable
//! reference to a `quinn_proto::Connection` and advance the handshake by
//! reading/writing HTTP/3 streams.
//!
//! # State machine (per connection)
//!
//! ```text
//! new() ──► [idle]
//!   on_new_connection:  open control stream, write SETTINGS  → [settings_sent]
//!   on_stream_readable (uni, peer control): buffer + decode Settings
//!       → peer_settings_received = true
//!   on_stream_opened   (bi):  accept stream id
//!   on_stream_readable (bi, session candidate): buffer + decode CONNECT, send 200
//!       → connected = true, session_stream = Some(id)
//! ```
//!
//! # Datagram framing (RFC 9297)
//!
//! WebTransport datagrams prepend a "quarter stream ID" VarInt:
//! `quarter_id = session_stream_id / 4`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use quinn_proto::{Connection, Dir, SendDatagramError, StreamId};
use web_transport_proto::{ConnectRequest, ConnectResponse, Settings, VarInt};

use crate::transport::log_limit::{WarnLimiter, info_limited, warn_limited};
use crate::transport::origin::OriginPolicy;
use ghostframe_protocol::stream::StreamKind;
#[cfg(test)]
use ghostframe_protocol::stream::{STREAM_KIND_FEEDBACK, STREAM_KIND_REPAIR_STATUS};

/// VarInt signalling a client-initiated WebTransport bidirectional data stream
/// (draft-ietf-webtrans-http3). Encodes on the wire as the two bytes `40 41`.
const WEBTRANSPORT_BI_STREAM: u64 = 0x41;

// ─── per-stream read buffer ───────────────────────────────────────────────────

/// Accumulated bytes for an in-progress stream that hasn't been fully decoded yet.
#[derive(Default)]
struct StreamBuf(BytesMut);

impl StreamBuf {
    fn extend(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Drop `n` bytes from the front, keeping whatever follows.
    fn advance(&mut self, n: usize) {
        let _ = self.0.split_to(n.min(self.0.len()));
    }
}

/// Bytes the handshake will hold for one stream while waiting for it to
/// become a decodable SETTINGS or CONNECT. Both are a few hundred bytes at
/// most; without a cap a peer can feed an unterminated one without limit
/// before any authorisation exists.
pub(crate) const MAX_HELD_STREAM_BYTES: usize = 16 * 1024;
/// Total bytes held across every undecoded stream of one connection. The
/// per-stream cap alone lets a peer open many streams and park 16 KiB on each.
pub(crate) const MAX_HELD_TOTAL_BYTES: usize = 64 * 1024;
/// Peer-opened bidirectional streams one connection may have pending at once.
/// The handshake needs one (the CONNECT); a few more cover feedback streams.
/// Streams that end are forgotten, so this bounds only live ones.
pub(crate) const MAX_PENDING_BIDI_STREAMS: usize = 16;

// ─── main struct ─────────────────────────────────────────────────────────────

/// What [`WebTransportServer::write_stats_frame`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsWrite {
    /// The frame is on the stream, whole or with its tail held for the next
    /// call.
    Written,
    /// The stream had no room (flow control) or still owes a previous
    /// frame's tail: the frame was not started. Drop it and count it.
    Blocked,
    /// No stream is pinned: the client has not subscribed on one we know.
    NoStream,
    /// The stream is closed or the peer stopped it.
    StreamGone,
}

/// Rate limits for the lines a peer can make the handler write: a stream it
/// opens past the pending limit, a stream it resets, a datagram or a header it
/// gets wrong. Each warns on the first occurrence and every 64th, and logs the
/// rest at debug (`log_limit`).
#[derive(Debug, Default, Clone)]
pub struct ClientWarns {
    too_many_bidi: WarnLimiter,
    stream_readable_error: WarnLimiter,
    stream_read_error: WarnLimiter,
    held_stream_abandoned: WarnLimiter,
    datagram_prefix: WarnLimiter,
    settings_without_wt: WarnLimiter,
    settings_decode: WarnLimiter,
    connect_decode: WarnLimiter,
    connect_write_short: WarnLimiter,
    connect_write_failed: WarnLimiter,
    connect_request: WarnLimiter,
    peer_settings: WarnLimiter,
}

/// The longest reason a CLOSE_WEBTRANSPORT_SESSION capsule may carry
/// (draft-ietf-webtrans-http3: 1024 bytes).
const MAX_CLOSE_REASON_BYTES: usize = 1024;

/// Sans-IO WebTransport handshake state for one QUIC connection.
pub struct WebTransportServer {
    /// Rate limits for the warns a peer can trigger at will.
    warns: ClientWarns,
    /// We have sent our HTTP/3 SETTINGS on our unidirectional control stream.
    settings_sent: bool,
    /// We have received and decoded the peer's HTTP/3 SETTINGS.
    peer_settings_received: bool,
    /// Stream ID of our outgoing unidirectional control stream.
    our_control_stream: Option<StreamId>,
    /// Stream ID of the peer's unidirectional control stream (detected by
    /// seeing it carry a SETTINGS frame).
    peer_control_stream: Option<StreamId>,
    /// Stream ID of the accepted WebTransport CONNECT bidirectional stream.
    session_stream: Option<StreamId>,
    /// Set to `true` once the 200 response has been written and the session is live.
    connected: bool,
    /// Per-stream read buffers for in-progress decodes.
    stream_bufs: HashMap<StreamId, StreamBuf>,
    /// Stream IDs of peer-opened bidirectional streams that have been accepted
    /// but not yet seen in `on_stream_readable`.  We queue them here from
    /// `on_stream_opened` (which doesn't yet have data).
    pending_bidi_streams: Vec<StreamId>,
    /// Data received on non-session bidi streams after the session is established.
    /// Used for the client's feedback-stream messages.
    /// `(stream, is_repair_status, bytes)` per read. The flag is decided when
    /// the bytes are queued, so a stream that ends before the queue is drained
    /// does not lose its classification.
    feedback_queue: Vec<(StreamId, bool, Vec<u8>)>,
    /// Streams abandoned for exceeding [`MAX_HELD_STREAM_BYTES`]. Their later
    /// bytes are read (to keep flow control moving) and discarded, rather than
    /// starting a fresh buffer that would mis-parse as a new message.
    abandoned_streams: std::collections::HashSet<StreamId>,
    /// Which `Origin` a CONNECT may carry. See [`OriginPolicy`].
    origin_policy: Arc<OriginPolicy>,
    /// Bytes quinn's datagram queue has accepted through `send_datagram`,
    /// framing included. Measurement only: with the queue's contents
    /// (`departure::fifo_bytes`) it gives the cumulative bytes that have left
    /// the queue (`DepartureTracker`).
    datagram_bytes_enqueued: u64,
    /// Bidi streams whose WebTransport stream header has already been stripped.
    ///
    /// The header appears exactly once, at the front of the stream, so this is
    /// the only state needed to know whether the bytes now at the front of a
    /// buffer are payload or preamble.
    wt_header_stripped: std::collections::HashSet<StreamId>,
    /// The bidi stream whose bytes were last routed to the feedback queue.
    /// A client has one; a stats subscribe is answered on it.
    last_feedback_stream: Option<StreamId>,
    /// The stream stats frames are written on: the feedback stream as it was
    /// when the client last subscribed.
    stats_stream: Option<StreamId>,
    /// The unwritten end of a stats frame quinn accepted only a prefix of.
    /// Written first on the next call, so a frame is never left torn.
    stats_tail: Vec<u8>,
    /// Whether the held `stats_tail` belongs to an owner-only trace record.
    /// Owner demotion must abort such a tail rather than finish it.
    stats_tail_is_trace: bool,
    /// Streams whose first payload byte (after any WebTransport header) was
    /// the repair-status stream kind: the client-to-server status stream.
    /// The stream-kind byte is consumed; everything after it is status records.
    repair_status_streams: std::collections::HashSet<StreamId>,
    /// Repair-status streams the peer finished or reset since the last
    /// [`Self::drain_ended_status_streams`]: the bridge frees the reader it
    /// keeps for each, or a client could never reopen one.
    ended_status_streams: Vec<StreamId>,
    /// Streams whose first payload byte said "feedback": not looked at again.
    feedback_classified: std::collections::HashSet<StreamId>,
    /// Feedback streams the peer finished or reset since the last
    /// [`Self::drain_ended_feedback_streams`]: the bridge frees the partial
    /// message reader it keeps for that stream, or a replacement stream's
    /// first bytes would be appended to the old prefix.
    ended_feedback_streams: Vec<StreamId>,
    /// Streams whose server-to-client half was reset when a trace tail was
    /// aborted. They stay readable for ordinary client input, but a stray
    /// subscription on one must not pin it as the stats/trace return stream
    /// again.
    retired_return_streams: std::collections::HashSet<StreamId>,
    /// Streams whose stream-kind byte was neither known kind, since the last
    /// [`Self::take_unknown_stream_kinds`]. Each was abandoned: its bytes are
    /// read and discarded.
    unknown_stream_kinds: u64,
}

/// Why a CONNECT is refused (see `WebTransportServer::connect_refusal`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectRefusal {
    Origin,
    /// `claimed` is the raw `gf_epoch` value, `None` when the URL has none.
    Epoch {
        claimed: Option<String>,
    },
}

impl WebTransportServer {
    /// Create a fresh, disconnected session handler.
    pub fn new() -> Self {
        Self {
            warns: ClientWarns::default(),
            settings_sent: false,
            peer_settings_received: false,
            our_control_stream: None,
            peer_control_stream: None,
            session_stream: None,
            connected: false,
            stream_bufs: HashMap::new(),
            pending_bidi_streams: Vec::new(),
            feedback_queue: Vec::new(),
            wt_header_stripped: std::collections::HashSet::new(),
            last_feedback_stream: None,
            stats_stream: None,
            stats_tail: Vec::new(),
            stats_tail_is_trace: false,
            repair_status_streams: std::collections::HashSet::new(),
            ended_status_streams: Vec::new(),
            feedback_classified: std::collections::HashSet::new(),
            ended_feedback_streams: Vec::new(),
            retired_return_streams: std::collections::HashSet::new(),
            unknown_stream_kinds: 0,
            abandoned_streams: std::collections::HashSet::new(),
            origin_policy: Arc::new(OriginPolicy::default()),
            datagram_bytes_enqueued: 0,
        }
    }

    /// This handler's rate limits are `warns`, shared with the other
    /// connections of the bridge: a peer that reconnects at wire speed is
    /// limited like one that does not.
    pub fn with_client_warns(mut self, warns: ClientWarns) -> Self {
        self.warns = warns;
        self
    }

    /// A session handler that admits the origins `policy` allows. `new()`
    /// uses the empty policy: no browser origin, only a CONNECT without one.
    pub fn with_origin_policy(origin_policy: Arc<OriginPolicy>) -> Self {
        Self {
            origin_policy,
            ..Self::new()
        }
    }

    /// Why a CONNECT is refused, if it is: its `Origin` is not one this server
    /// serves its client from (403), or its `gf_epoch` is missing or not this
    /// build's [`ghostframe_protocol::WIRE_EPOCH`] (400). The Origin is checked
    /// first.
    fn connect_refusal(&self, req: &ConnectRequest) -> Option<ConnectRefusal> {
        let origins: Vec<&[u8]> = req
            .headers
            .get_all(web_transport_proto::http::header::ORIGIN)
            .iter()
            .map(|v| v.as_bytes())
            .collect();
        if !self.origin_policy.permits(&origins) {
            return Some(ConnectRefusal::Origin);
        }
        let claimed = req
            .url
            .query_pairs()
            .find(|(k, _)| k == ghostframe_protocol::WIRE_EPOCH_QUERY_KEY)
            .map(|(_, v)| v.into_owned());
        match claimed.as_deref().map(str::parse::<u16>) {
            Some(Ok(epoch)) if epoch == ghostframe_protocol::WIRE_EPOCH => None,
            Some(Ok(_)) | Some(Err(_)) | None => Some(ConnectRefusal::Epoch { claimed }),
        }
    }

    /// The response to a decoded CONNECT: 200, 403 for an `Origin` we do not
    /// serve, or 400 for a wire epoch that is not ours.
    fn connect_response(&self, req: &ConnectRequest) -> ConnectResponse {
        match self.connect_refusal(req) {
            None => ConnectResponse::OK,
            Some(ConnectRefusal::Origin) => {
                ConnectResponse::new(web_transport_proto::http::StatusCode::FORBIDDEN)
            }
            Some(ConnectRefusal::Epoch { .. }) => {
                ConnectResponse::new(web_transport_proto::http::StatusCode::BAD_REQUEST)
            }
        }
    }

    /// Test seam: buffer `bytes` on `sid` as if read from a bidi stream and
    /// route them to the feedback queue, as `try_decode_connect` does once
    /// connected. Lets other modules drive the header strip without a quinn
    /// `Connection`.
    #[cfg(test)]
    pub(crate) fn test_feed_feedback_stream(&mut self, sid: StreamId, bytes: &[u8]) {
        self.connected = true;
        self.stream_bufs.entry(sid).or_default().extend(bytes);
        self.route_stream_to_feedback(sid);
    }

    /// Returns `true` once the WebTransport CONNECT handshake has completed.
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Direct internal-state setter for unit tests. Production callers must
    /// NOT use this — `connected` should derive from the actual handshake
    /// state machine via `on_stream_readable` / `on_stream_opened`. This
    /// exists as a minimal seam to unit-test `IoBridge::maybe_fire_session_reset`
    /// If `WebTransportServer`'s internal
    /// state ever splits into multi-field "connected"-derivation, this setter
    /// must be updated to set whichever field(s) cause `is_connected()` to
    /// return `value`.
    #[cfg(test)]
    pub(crate) fn test_set_connected(&mut self, value: bool) {
        self.connected = value;
    }

    /// Return all stream IDs known to this session (for force-read polling).
    pub fn all_known_stream_ids(&self) -> Vec<StreamId> {
        let mut ids: Vec<StreamId> = self.stream_bufs.keys().copied().collect();
        ids.extend(self.pending_bidi_streams.iter().copied());
        if let Some(s) = self.peer_control_stream {
            ids.push(s);
        }
        if let Some(s) = self.session_stream {
            ids.push(s);
        }
        ids
    }

    // ── Called by the I/O bridge ─────────────────────────────────────────────

    /// Called immediately after a new QUIC connection is accepted.
    ///
    /// Opens a unidirectional control stream and writes our HTTP/3 SETTINGS
    /// (ENABLE_CONNECT_PROTOCOL, ENABLE_DATAGRAM, WEBTRANSPORT_MAX_SESSIONS).
    pub fn on_new_connection(&mut self, conn: &mut Connection) {
        if self.settings_sent {
            return;
        }

        // Open a unidirectional stream for our HTTP/3 control stream.
        let sid = match conn.streams().open(Dir::Uni) {
            Some(id) => id,
            None => {
                tracing::warn!("could not open control stream: stream limit reached");
                return;
            }
        };

        // Build SETTINGS payload using web-transport-proto.
        let mut settings = Settings::default();
        settings.enable_webtransport(1);

        let mut buf = BytesMut::new();
        settings.encode(&mut buf);

        match conn.send_stream(sid).write(&buf) {
            Ok(n) if n == buf.len() => {
                tracing::debug!(stream_id = ?sid, bytes = n, "HTTP/3 SETTINGS sent");
            }
            Ok(n) => {
                // Partial write: the stream is flow-controlled but the bytes
                // are queued in quinn-proto's send buffer.  For the control
                // stream this is fine; the rest will be flushed automatically.
                tracing::debug!(stream_id = ?sid, written = n, total = buf.len(),
                    "HTTP/3 SETTINGS partial write");
            }
            Err(e) => {
                tracing::warn!(stream_id = ?sid, error = ?e, "failed to write SETTINGS");
                return;
            }
        }

        self.our_control_stream = Some(sid);
        self.settings_sent = true;
    }

    /// Called when quinn-proto reports `StreamEvent::Opened { dir }`.
    ///
    /// We must drain all newly-opened remote streams via
    /// `conn.streams().accept(dir)` before returning.
    pub fn on_stream_opened(&mut self, conn: &mut Connection, dir: Dir) {
        // Accept *all* newly opened streams in this direction.
        let mut new_streams = Vec::new();
        while let Some(sid) = conn.streams().accept(dir) {
            tracing::debug!(stream_id = ?sid, ?dir, "peer opened stream");
            if dir == Dir::Bi && !self.track_pending_bidi(sid) {
                warn_limited!(
                    self.warns.too_many_bidi,
                    stream_id = ?sid,
                    limit = MAX_PENDING_BIDI_STREAMS,
                    "too many pending bidi streams; refusing this one"
                );
                let _ = conn.recv_stream(sid).stop(quinn_proto::VarInt::from_u32(0));
                continue;
            }
            new_streams.push(sid);
        }
        // Quinn-proto may buffer initial data with the stream-open event
        // without generating a separate Readable event.  Eagerly try to
        // read from every newly-accepted stream so the handshake doesn't
        // stall waiting for an event that will never come.
        for sid in new_streams {
            self.on_stream_readable(conn, sid);
        }
    }

    /// Start tracking a peer-opened bidi stream. `false` when the connection
    /// already has [`MAX_PENDING_BIDI_STREAMS`] pending.
    fn track_pending_bidi(&mut self, sid: StreamId) -> bool {
        if self.pending_bidi_streams.len() >= MAX_PENDING_BIDI_STREAMS {
            return false;
        }
        self.pending_bidi_streams.push(sid);
        true
    }

    /// The peer finished or reset `sid`: drop every per-stream receive record
    /// of it, or a peer that opens and closes streams grows these without
    /// bound. `drop_return` is true for a reset or closed stream; a clean FIN
    /// only ends the peer's sending half, so a subscribed return half and its
    /// held frame suffix stay alive.
    /// The session CONNECT stream and the peer control stream are kept; they
    /// are tracked in their own fields and outlive any read.
    fn stream_ended(&mut self, sid: StreamId, drop_return: bool) {
        self.pending_bidi_streams.retain(|&s| s != sid);
        self.stream_bufs.remove(&sid);
        self.abandoned_streams.remove(&sid);
        self.wt_header_stripped.remove(&sid);
        if self.repair_status_streams.remove(&sid) {
            self.ended_status_streams.push(sid);
        }
        if self.feedback_classified.remove(&sid) {
            self.ended_feedback_streams.push(sid);
        }
        if drop_return {
            self.retired_return_streams.remove(&sid);
            if self.stats_stream == Some(sid) {
                self.stats_stream = None;
                self.stats_tail.clear();
                self.stats_tail_is_trace = false;
            }
            if self.last_feedback_stream == Some(sid) {
                self.last_feedback_stream = None;
            }
        }
    }

    /// The repair-status streams that ended since the last call. Call after
    /// [`Self::drain_feedback_routed`]: bytes read before the end are in that
    /// queue, and the reader must outlive them.
    pub fn drain_ended_status_streams(&mut self) -> Vec<StreamId> {
        std::mem::take(&mut self.ended_status_streams)
    }

    /// The feedback streams that ended since the last call. Call after
    /// [`Self::drain_feedback_routed`]: bytes read before the end must be
    /// dispatched before the bridge drops that stream's partial-message
    /// reader.
    pub fn drain_ended_feedback_streams(&mut self) -> Vec<StreamId> {
        std::mem::take(&mut self.ended_feedback_streams)
    }

    /// Unit tests: the feedback return stream currently pinned for stats/traces.
    #[cfg(test)]
    pub(crate) fn pinned_stats_stream(&self) -> Option<StreamId> {
        self.stats_stream
    }

    /// Unit tests: the peer finished `sid`.
    #[cfg(test)]
    pub(crate) fn test_end_stream(&mut self, sid: StreamId) {
        // A clean peer FIN, not a reset: the return half stays alive.
        self.stream_ended(sid, false);
    }

    /// Called when quinn-proto reports `StreamEvent::Readable { id }`.
    ///
    /// Drains available bytes, then tries to decode the appropriate HTTP/3
    /// message depending on what we know about the stream.
    pub fn on_stream_readable(&mut self, conn: &mut Connection, sid: StreamId) {
        // Drain all available bytes from this stream.
        let (bytes, fin) = match drain_stream(conn, sid) {
            Ok(r) => r,
            Err(DrainError::Readable(ref e)) => {
                // Closed or unknown stream: nothing more will arrive.
                warn_limited!(
                    self.warns.stream_readable_error,
                    stream_id = ?sid,
                    error = ?e,
                    "stream read: readable error"
                );
                self.stream_ended(sid, true);
                return;
            }
            Err(e) => {
                // Reset by the peer.
                warn_limited!(
                    self.warns.stream_read_error,
                    stream_id = ?sid,
                    error = %e,
                    "stream read error"
                );
                self.stream_ended(sid, true);
                return;
            }
        };

        if bytes.is_empty() {
            tracing::trace!(stream_id = ?sid, "stream read: 0 bytes");
            if fin && !self.is_long_lived(sid) {
                self.stream_ended(sid, false);
            }
            return;
        }

        tracing::debug!(stream_id = ?sid, bytes = bytes.len(), "stream data read");

        // Determine what this stream carries.
        let is_known_peer_control = self.peer_control_stream == Some(sid);
        let is_known_session = self.session_stream == Some(sid);
        let is_pending_bidi = self.pending_bidi_streams.contains(&sid);

        if is_known_peer_control {
            // Should not happen in steady state, but handle gracefully.
            tracing::debug!(stream_id = ?sid, "extra bytes on peer control stream (ignored)");
            return;
        }

        if is_known_session {
            // Data on the session bidi stream after CONNECT: ignored, because capsule
            // framing is not implemented.
            tracing::debug!(stream_id = ?sid, bytes = bytes.len(), "data on session stream");
            return;
        }

        if self.abandoned_streams.contains(&sid) {
            return;
        }

        // Accumulate into stream buffer.
        let buf = self.stream_bufs.entry(sid).or_default();
        buf.extend(&bytes);

        // Decide what to try to decode.
        if is_pending_bidi || sid.dir() == Dir::Bi {
            self.try_decode_connect(conn, sid);
        } else {
            // Unidirectional: try to decode as SETTINGS.
            self.try_decode_settings(sid);
        }

        self.bound_held_stream(sid);
        if fin && !self.is_long_lived(sid) {
            self.stream_ended(sid, false);
        }
    }

    /// Streams that stay in use after the peer stops sending on them.
    fn is_long_lived(&self, sid: StreamId) -> bool {
        self.peer_control_stream == Some(sid) || self.session_stream == Some(sid)
    }

    /// Whatever the decoders could not consume is still held for `sid`.
    /// Bound it: past [`MAX_HELD_STREAM_BYTES`] the stream is abandoned.
    fn bound_held_stream(&mut self, sid: StreamId) {
        let total: usize = self.stream_bufs.values().map(|b| b.as_slice().len()).sum();
        if self.stream_bufs.contains_key(&sid)
            && (self
                .stream_bufs
                .get(&sid)
                .is_some_and(|b| b.as_slice().len() > MAX_HELD_STREAM_BYTES)
                || total > MAX_HELD_TOTAL_BYTES)
        {
            warn_limited!(
                self.warns.held_stream_abandoned,
                stream_id = ?sid,
                limit = MAX_HELD_STREAM_BYTES,
                "undecodable handshake stream exceeded its buffer cap; abandoning it"
            );
            self.stream_bufs.remove(&sid);
            self.pending_bidi_streams.retain(|&s| s != sid);
            self.abandoned_streams.insert(sid);
        }
    }

    /// Called when quinn-proto reports `Event::DatagramReceived`.
    ///
    /// Drains one WebTransport datagram from the connection.  Strips the
    /// quarter-stream-id VarInt prefix (RFC 9297) and returns the raw payload,
    /// or `None` if no datagrams are available or the session is not yet live.
    pub fn recv_datagram(&mut self, conn: &mut Connection) -> Option<Vec<u8>> {
        if !self.connected {
            return None;
        }
        let raw = conn.datagrams().recv()?;
        let mut slice: &[u8] = &raw;
        // Strip quarter-stream-id prefix.
        match VarInt::decode(&mut slice) {
            Ok(_quarter_id) => Some(slice.to_vec()),
            Err(e) => {
                warn_limited!(
                    self.warns.datagram_prefix,
                    error = ?e,
                    "datagram VarInt prefix decode failed"
                );
                None
            }
        }
    }

    /// Send a WebTransport datagram.
    ///
    /// Prepends the quarter-stream-id VarInt per RFC 9297, then hands the
    /// buffer to `conn.datagrams().send(...)`.
    pub fn send_datagram(
        &mut self,
        conn: &mut Connection,
        payload: &[u8],
    ) -> Result<(), SendDatagramError> {
        if !self.connected {
            return Err(SendDatagramError::Disabled);
        }
        let session_id = self
            .session_stream
            .expect("connected implies session_stream is Some");
        let quarter_id = u64::from(session_id) / 4;

        let mut buf = BytesMut::new();
        VarInt::from_u64(quarter_id)
            .expect("stream id / 4 always fits in VarInt")
            .encode(&mut buf);
        buf.extend_from_slice(payload);

        // `drop: false` — when the QUIC send buffer is full, return
        // SendDatagramError::Blocked back to the caller instead of
        // silently dropping the OLDEST queued datagram to make room
        // (quinn-proto datagrams.rs `if drop { while … pop_front() }`).
        // Silent drop made server-side packet loss from slow-start cwnd
        // and tile-burst emission invisible — receiver-side `loss_rate`
        // doesn't include datagrams that never left the host. With
        // `false`, the caller (`send_to_all_sessions`) sees Err(Blocked),
        // counts it, and surfaces it via the per-frame
        // `dispatch returned` log.
        let wire_len = buf.len() as u64;
        let sent = conn.datagrams().send(Bytes::from(buf), false);
        if sent.is_ok() {
            self.datagram_bytes_enqueued += wire_len;
        }
        sent
    }

    /// Cumulative bytes (framing included) quinn's datagram queue has
    /// accepted from this session. Measurement only.
    pub fn datagram_bytes_enqueued(&self) -> u64 {
        self.datagram_bytes_enqueued
    }

    /// Bytes `send_datagram` adds in front of a payload: the quarter-stream-id
    /// varint. Zero before the session is connected.
    pub fn datagram_framing_len(&self) -> usize {
        self.session_stream
            .and_then(|s| VarInt::from_u64(u64::from(s) / 4).ok())
            .map_or(0, |v| v.size())
    }

    /// Tell the peer the session is over, in the way a browser reports it: a
    /// CLOSE_WEBTRANSPORT_SESSION capsule (type 0x2843, a 32-bit code and a
    /// UTF-8 reason of at most 1024 bytes) in an HTTP/3 DATA frame on the
    /// CONNECT stream, then the end of that stream.
    ///
    /// Without it a QUIC close alone reaches a browser as a lost connection:
    /// Chromium rejects the `closed` promise with "Connection lost." and the
    /// application code (our 0x6701 to 0x6705) never arrives.
    ///
    /// Sans-IO: this only queues the bytes. A QUIC `close` made in the same
    /// turn discards them unsent (quinn-proto drops queued stream data once
    /// the connection is closing), so the caller closes the connection after
    /// a transmit, ideally on `StreamEvent::Finished` for the CONNECT stream
    /// or after a short timeout. It is best effort: a lost packet still
    /// leaves the browser with "Connection lost.". After a call the caller
    /// sends nothing more on the session.
    ///
    /// Returns `false` when there is no session, or quinn took only part of
    /// the frame (the connection-wide flow-control window is shared with
    /// every other stream, so a backlog elsewhere can cause it). A partial
    /// frame would corrupt the stream, so the stream is reset instead and the
    /// caller closes the connection.
    pub fn close_session(&mut self, conn: &mut Connection, code: u32, reason: &str) -> bool {
        let Some(sid) = self.session_stream else {
            return false;
        };
        let mut end = reason.len().min(MAX_CLOSE_REASON_BYTES);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        let mut capsule = BytesMut::new();
        web_transport_proto::Capsule::CloseWebTransportSession {
            code,
            reason: reason[..end].to_owned(),
        }
        .encode(&mut capsule);
        let mut frame = BytesMut::new();
        web_transport_proto::Frame::DATA.encode(&mut frame);
        VarInt::try_from(capsule.len())
            .expect("a capsule of at most 1 KiB fits a varint")
            .encode(&mut frame);
        frame.extend_from_slice(&capsule);
        match conn.send_stream(sid).write(&frame) {
            Ok(n) if n == frame.len() => conn.send_stream(sid).finish().is_ok(),
            Ok(_) => {
                // Part of a DATA frame is queued: a reset keeps it from being
                // delivered as the start of one.
                let _ = conn
                    .send_stream(sid)
                    .reset(quinn_proto::VarInt::from_u32(0));
                false
            }
            Err(_) => false,
        }
    }

    /// Name `sid` as the session's CONNECT stream, as a handshake would, for a
    /// test that drives `close_session` through the bridge on a real
    /// connection.
    #[cfg(test)]
    pub(crate) fn set_session_stream_for_test(&mut self, sid: StreamId) {
        self.session_stream = Some(sid);
    }

    /// Drain all queued feedback data received on non-session bidi streams.
    pub fn drain_feedback(&mut self) -> Vec<(StreamId, Vec<u8>)> {
        std::mem::take(&mut self.feedback_queue)
            .into_iter()
            .map(|(sid, _, data)| (sid, data))
            .collect()
    }

    /// [`Self::drain_feedback`] with each read's classification: `true` when
    /// it came from a repair-status stream (tag byte already consumed).
    pub fn drain_feedback_routed(&mut self) -> Vec<(StreamId, bool, Vec<u8>)> {
        std::mem::take(&mut self.feedback_queue)
    }

    /// A stats subscribe arrived on `sid`: answer on that stream's return
    /// half. `false` when `sid` was the return half of a stream whose trace
    /// tail was aborted; that stream may still carry client input, but it can
    /// no longer send stats or traces. A different live stream drops any held
    /// tail.
    pub fn note_stats_subscribe_on(&mut self, sid: StreamId) -> bool {
        if self.retired_return_streams.contains(&sid) {
            return false;
        }
        if self.stats_stream != Some(sid) {
            self.stats_stream = Some(sid);
            self.stats_tail.clear();
            self.stats_tail_is_trace = false;
        }
        true
    }

    /// A stats subscribe arrived: answer on the last feedback stream that
    /// carried bytes. Kept for callers that dispatch a stream-less test
    /// buffer; production passes the stream id to
    /// [`Self::note_stats_subscribe_on`].
    pub fn note_stats_subscribe(&mut self) -> bool {
        let Some(sid) = self.last_feedback_stream else {
            return false;
        };
        self.note_stats_subscribe_on(sid)
    }

    /// A trace subscribe arrived on `sid`: share the held-tail writer with
    /// stats, so a trace or stats frame is never torn when both streams carry
    /// frames.
    pub fn note_trace_subscribe_on(&mut self, sid: StreamId) -> bool {
        self.note_stats_subscribe_on(sid)
    }

    /// A trace subscribe arrived without a stream id; see
    /// [`Self::note_trace_subscribe_on`].
    pub fn note_trace_subscribe(&mut self) -> bool {
        self.note_stats_subscribe()
    }

    /// Bytes of a stats frame still owed to the stream (0 normally).
    pub fn stats_tail_len(&self) -> usize {
        self.stats_tail.len()
    }

    /// Whether the held tail belongs to an owner-only trace frame.
    pub fn stats_tail_is_trace(&self) -> bool {
        self.stats_tail_is_trace
    }

    /// Drop a held trace tail after owner demotion or local capture stop and
    /// reset the return half of the stream it was written on so the
    /// already-sent prefix can never be completed or followed by a stats
    /// frame that would desynchronise the reader.
    ///
    /// The client-to-server half is deliberately left alive: a native client
    /// sends ordinary remote input on a separate feedback stream, but an
    /// older or concurrent client may still have bytes on this one. Its
    /// partial-message reader is dropped only when that stream actually ends,
    /// and `retired_return_streams` keeps a stray subscribe from pinning the
    /// reset return half again.
    pub fn abort_trace_tail(&mut self, conn: &mut Connection) -> bool {
        if !self.stats_tail_is_trace {
            return false;
        }
        self.stats_tail.clear();
        self.stats_tail_is_trace = false;
        if let Some(sid) = self.stats_stream.take() {
            let _ = conn
                .send_stream(sid)
                .reset(quinn_proto::VarInt::from_u32(0));
            self.retired_return_streams.insert(sid);
            if self.last_feedback_stream == Some(sid) {
                self.last_feedback_stream = None;
            }
        }
        true
    }

    /// Write as much of a held stats tail as the stream takes. `Written` when
    /// nothing is owed any more (including when nothing was), `Blocked` when
    /// part is still owed, `StreamGone` (tail dropped) when the stream is
    /// closed. Cheap when empty: the event loop calls it for every session
    /// each turn so a tail never waits for the next frame.
    pub fn flush_stats_tail(&mut self, conn: &mut Connection) -> StatsWrite {
        if self.stats_tail.is_empty() {
            return StatsWrite::Written;
        }
        let Some(sid) = self.stats_stream else {
            self.stats_tail.clear();
            self.stats_tail_is_trace = false;
            return StatsWrite::NoStream;
        };
        match conn.send_stream(sid).write(&self.stats_tail) {
            Ok(n) => {
                self.stats_tail.drain(..n);
            }
            Err(quinn_proto::WriteError::Blocked) => {}
            Err(quinn_proto::WriteError::Stopped(_) | quinn_proto::WriteError::ClosedStream) => {
                self.stats_tail.clear();
                self.stats_tail_is_trace = false;
                return StatsWrite::StreamGone;
            }
        }
        if self.stats_tail.is_empty() {
            self.stats_tail_is_trace = false;
            StatsWrite::Written
        } else {
            StatsWrite::Blocked
        }
    }

    /// Write one whole stats frame on the pinned stream's return half.
    ///
    /// quinn-proto cannot say in advance how much a write will take, so this
    /// never starts a frame it might not finish *and drop*: if the stream
    /// still owes the tail of a previous frame, that is written first and, if
    /// it does not all fit, `frame` is refused untouched ([`StatsWrite::Blocked`]).
    /// A frame that is started is always completed, a prefix now and the rest
    /// at the head of the next call, so the reader never sees a torn frame.
    pub fn write_stats_frame(&mut self, conn: &mut Connection, frame: &[u8]) -> StatsWrite {
        self.write_stream_frame(conn, frame, false)
    }

    /// Write one whole owner-only trace frame on the pinned return stream.
    /// A partial write marks the held tail as trace so owner demotion can
    /// abort it instead of finishing delivery.
    pub fn write_trace_frame(&mut self, conn: &mut Connection, frame: &[u8]) -> StatsWrite {
        self.write_stream_frame(conn, frame, true)
    }

    fn write_stream_frame(
        &mut self,
        conn: &mut Connection,
        frame: &[u8],
        is_trace: bool,
    ) -> StatsWrite {
        let Some(sid) = self.stats_stream else {
            return StatsWrite::NoStream;
        };
        let flushed = self.flush_stats_tail(conn);
        if flushed != StatsWrite::Written {
            return flushed;
        }
        match conn.send_stream(sid).write(frame) {
            Ok(n) if n == frame.len() => {
                self.stats_tail_is_trace = false;
                StatsWrite::Written
            }
            Ok(n) => {
                self.stats_tail = frame[n..].to_vec();
                self.stats_tail_is_trace = is_trace;
                StatsWrite::Written
            }
            Err(quinn_proto::WriteError::Blocked) => StatsWrite::Blocked,
            Err(quinn_proto::WriteError::Stopped(_) | quinn_proto::WriteError::ClosedStream) => {
                StatsWrite::StreamGone
            }
        }
    }

    // ── Internal helpers ─────────────────────────────────────────────────────

    /// Try to decode a peer SETTINGS frame from the buffered data for `sid`.
    fn try_decode_settings(&mut self, sid: StreamId) {
        let data = match self.stream_bufs.get(&sid) {
            Some(b) => b.as_slice().to_vec(),
            None => return,
        };

        let mut slice: &[u8] = &data;
        match Settings::decode(&mut slice) {
            Ok(settings) => {
                let wt_sessions = settings.supports_webtransport();
                info_limited!(
                    self.warns.peer_settings,
                    stream_id = ?sid,
                    webtransport_sessions = wt_sessions,
                    "received peer HTTP/3 SETTINGS"
                );
                if wt_sessions == 0 {
                    warn_limited!(
                        self.warns.settings_without_wt,
                        "peer SETTINGS do not advertise WebTransport support"
                    );
                }
                self.peer_control_stream = Some(sid);
                self.peer_settings_received = true;
                // Remove the stream buffer; we no longer need it.
                self.stream_bufs.remove(&sid);
            }
            Err(web_transport_proto::SettingsError::UnexpectedEnd) => {
                // Partial data — wait for more bytes.
            }
            Err(web_transport_proto::SettingsError::UnexpectedStreamType(_)) => {
                // Chrome opens QPACK encoder (0x02) and decoder (0x03) streams
                // alongside the HTTP/3 control stream (0x00). We don't need
                // their contents; silently drop the buffer so we stop
                // trying to decode them as SETTINGS.
                tracing::trace!(stream_id = ?sid, "dropping non-control uni stream");
                self.stream_bufs.remove(&sid);
            }
            Err(e) => {
                warn_limited!(
                    self.warns.settings_decode,
                    stream_id = ?sid,
                    error = ?e,
                    "SETTINGS decode error"
                );
                self.stream_bufs.remove(&sid);
            }
        }
    }

    /// Route a non-session bidi stream's bytes to the feedback queue, stripping
    /// the WebTransport stream header first.
    ///
    /// Split out of `try_decode_connect` because it has nothing to do with
    /// decoding a CONNECT request and, unlike that path, needs no `Connection`
    /// -- which is what makes it directly testable.
    fn route_stream_to_feedback(&mut self, sid: StreamId) {
        // Already have a session — this bidi stream is not a CONNECT
        // request, so it carries WebTransport stream data (the feedback
        // stream and friends). Strip the WebTransport stream header before any of
        // it reaches the feedback parser.
        //
        // A client-initiated WT bidi stream opens with two VarInts: the
        // 0x41 WEBTRANSPORT_STREAM signal (2 bytes on the wire, `40 41`)
        // and the session id. The header is stripped here and must not reach the feedback queue:
        // the parser would read 0x40 as a message type, find it unknown, and drop
        // the rest of the buffer. Harmless when the header lands in a read of its own,
        // but a header coalesced with real feedback in one read would take that
        // feedback down with it, silently.
        if !self.wt_header_stripped.contains(&sid) {
            let Some(buf) = self.stream_bufs.get_mut(&sid) else {
                self.pending_bidi_streams.retain(|&s| s != sid);
                return;
            };
            // The native client's streams have no WebTransport header and open
            // with their stream-kind byte (0x01 or 0x02, one-byte VarInts that
            // are not the 0x41 stream signal). Look for it before any VarInt
            // decode so a stream never waits for bytes it will not send.
            if buf
                .as_slice()
                .first()
                .is_some_and(|&b| StreamKind::from_u8(b).is_some())
            {
                self.wt_header_stripped.insert(sid);
                return self.queue_stream_bytes(sid);
            }
            // Decode the stream type ALONE first. A stream that is not a
            // WebTransport data stream (the native client's HELLO is
            // `03 <caps>`) must be passed through at once: waiting for a
            // second varint would read the caps byte as a session id and,
            // once a capability bit reaches 0x40, stall for bytes that
            // never come.
            let mut slice: &[u8] = buf.as_slice();
            let before = slice.len();
            let Ok(kind) = VarInt::decode(&mut slice) else {
                // Stream type split across reads: keep buffering.
                return;
            };
            if u64::from(kind) == WEBTRANSPORT_BI_STREAM {
                let Ok(session) = VarInt::decode(&mut slice) else {
                    // Header split across reads. Keep buffering: returning
                    // without draining is what makes the partial case
                    // safe, and is why this cannot use `remove`.
                    return;
                };
                let consumed = before - slice.len();
                let session_id = u64::from(session);
                let expected = self.session_stream.map(u64::from);
                if expected.is_some_and(|e| e != session_id) {
                    tracing::debug!(
                        stream_id = ?sid,
                        session_id,
                        expected,
                        "WebTransport bidi stream names a different session \
                         than this connection's; accepting anyway"
                    );
                }
                buf.advance(consumed);
                tracing::debug!(
                    stream_id = ?sid,
                    session_id,
                    header_bytes = consumed,
                    "stripped WebTransport bidi stream header"
                );
            } else {
                // Not a WT data stream. Leave the bytes alone and let the
                // feedback parser decide -- it knows its own message types,
                // and guessing here would hide a genuine protocol change.
                // `debug`: the native client sends no header, so every
                // native session takes this branch.
                tracing::debug!(
                    stream_id = ?sid,
                    stream_type = u64::from(kind),
                    "bidi stream has no WebTransport header; \
                     passing bytes through unstripped"
                );
            }
            self.wt_header_stripped.insert(sid);
        }

        self.queue_stream_bytes(sid);
    }

    /// Classify the stream if it is not yet (the first payload byte is its
    /// stream kind: feedback or repair status; anything else abandons the
    /// stream and is counted), then queue what is buffered. A stream with
    /// nothing buffered yet (a header-only read) stays unclassified: the kind
    /// check must see a payload byte, not guess.
    fn queue_stream_bytes(&mut self, sid: StreamId) {
        self.pending_bidi_streams.retain(|&s| s != sid);
        if !self.repair_status_streams.contains(&sid) && !self.feedback_classified.contains(&sid) {
            let Some(buf) = self.stream_bufs.get_mut(&sid) else {
                return;
            };
            let Some(&first) = buf.as_slice().first() else {
                return;
            };
            match StreamKind::from_u8(first) {
                Some(StreamKind::RepairStatus) => {
                    buf.advance(1);
                    self.repair_status_streams.insert(sid);
                }
                Some(StreamKind::Feedback) => {
                    buf.advance(1);
                    self.feedback_classified.insert(sid);
                }
                None => {
                    tracing::debug!(stream_id = ?sid, kind = first, "unknown stream kind; closing the stream");
                    self.unknown_stream_kinds = self.unknown_stream_kinds.saturating_add(1);
                    self.stream_bufs.remove(&sid);
                    self.abandoned_streams.insert(sid);
                    return;
                }
            }
        }
        if let Some(buf) = self.stream_bufs.remove(&sid) {
            let data = buf.as_slice().to_vec();
            if !data.is_empty() {
                let status = self.repair_status_streams.contains(&sid);
                if !status {
                    self.last_feedback_stream = Some(sid);
                }
                self.feedback_queue.push((sid, status, data));
            }
        }
    }

    /// Streams abandoned for an unknown stream-kind byte since the last call.
    pub fn take_unknown_stream_kinds(&mut self) -> u64 {
        std::mem::take(&mut self.unknown_stream_kinds)
    }

    /// Try to decode a WebTransport CONNECT request from the buffered data for `sid`.
    ///
    /// On success: sends a 200 response and marks the session as connected.
    fn try_decode_connect(&mut self, conn: &mut Connection, sid: StreamId) {
        if self.connected {
            self.route_stream_to_feedback(sid);
            return;
        }

        let data = match self.stream_bufs.get(&sid) {
            Some(b) => b.as_slice().to_vec(),
            None => return,
        };

        let mut slice: &[u8] = &data;
        match ConnectRequest::decode(&mut slice) {
            Ok(req) => {
                info_limited!(
                    self.warns.connect_request,
                    stream_id = ?sid,
                    url = %req.url,
                    "WebTransport CONNECT request received"
                );

                // 200, 403 for an Origin we do not serve the client from, or
                // 400 for a wire epoch that is not ours.
                let refusal = self.connect_refusal(&req);
                let response = self.connect_response(&req);
                let refused = !response.status.is_success();
                // At most one warning per second: a page retrying in a loop
                // must not flood the journal.
                if refused && refusal_log_due() {
                    match &refusal {
                        Some(ConnectRefusal::Epoch { claimed }) => tracing::warn!(
                            stream_id = ?sid,
                            client_epoch = ?claimed,
                            server_epoch = ghostframe_protocol::WIRE_EPOCH,
                            "WebTransport CONNECT refused: wire epoch mismatch (a stale \
                             page or an old client; reload the page or update the client)"
                        ),
                        Some(ConnectRefusal::Origin) | None => tracing::warn!(
                            stream_id = ?sid,
                            origin = ?req.headers.get_all(web_transport_proto::http::header::ORIGIN),
                            allowed = ?self.origin_policy.describe(),
                            "WebTransport CONNECT refused: Origin not allowed"
                        ),
                    }
                }
                let mut resp_buf = BytesMut::new();
                if let Err(e) = response.encode(&mut resp_buf) {
                    tracing::warn!(stream_id = ?sid, error = ?e, "ConnectResponse encode failed");
                    return;
                }

                // ConnectResponse is tiny (~20 bytes) and written on a fresh
                // bidi stream, so a partial write would indicate flow-control
                // exhaustion that points at a deeper problem. Warn rather
                // than silently accept a short write.
                match conn.send_stream(sid).write(&resp_buf) {
                    Ok(n) if n == resp_buf.len() => {
                        tracing::debug!(stream_id = ?sid, bytes = n, "WebTransport 200 response sent");
                    }
                    Ok(n) => {
                        warn_limited!(
                            self.warns.connect_write_short,
                            stream_id = ?sid,
                            written = n,
                            expected = resp_buf.len(),
                            "short write on CONNECT response"
                        );
                        return;
                    }
                    Err(e) => {
                        warn_limited!(
                            self.warns.connect_write_failed,
                            stream_id = ?sid,
                            error = ?e,
                            "failed to write CONNECT response"
                        );
                        return;
                    }
                }

                if refused {
                    // The 403 is out; the session never becomes connected, so
                    // its datagrams are ignored. End our side of the stream.
                    let _ = conn.send_stream(sid).finish();
                    self.pending_bidi_streams.retain(|&s| s != sid);
                    self.stream_bufs.remove(&sid);
                    return;
                }

                self.session_stream = Some(sid);
                self.connected = true;
                // Remove from pending and buffer.
                self.pending_bidi_streams.retain(|&s| s != sid);
                self.stream_bufs.remove(&sid);

                tracing::info!(stream_id = ?sid, "WebTransport session established");
            }
            Err(web_transport_proto::ConnectError::UnexpectedEnd) => {
                // Partial data — wait for more bytes.
            }
            Err(e) => {
                warn_limited!(
                    self.warns.connect_decode,
                    stream_id = ?sid,
                    error = ?e,
                    "CONNECT decode error"
                );
                self.stream_bufs.remove(&sid);
                self.pending_bidi_streams.retain(|&s| s != sid);
            }
        }
    }
}

impl Default for WebTransportServer {
    fn default() -> Self {
        Self::new()
    }
}

// ─── helpers ─────────────────────────────────────────────────────────────────

/// Errors that can occur when draining a recv stream.
#[derive(Debug)]
enum DrainError {
    Readable(quinn_proto::ReadableError),
    Read(quinn_proto::ReadError),
}

impl std::fmt::Display for DrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DrainError::Readable(e) => write!(f, "readable error: {e:?}"),
            DrainError::Read(e) => write!(f, "read error: {e:?}"),
        }
    }
}

/// Drain all currently available bytes from a recv stream into a Vec.
///
/// Returns an empty Vec if there is no data yet (not an error). The flag is
/// true once the peer's FIN has been read.
fn drain_stream(conn: &mut Connection, sid: StreamId) -> Result<(Vec<u8>, bool), DrainError> {
    let mut out = Vec::new();
    let mut fin = false;
    let mut recv = conn.recv_stream(sid);
    let mut chunks = recv.read(true).map_err(DrainError::Readable)?;
    loop {
        match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => {
                out.extend_from_slice(&chunk.bytes);
            }
            Ok(None) => {
                fin = true; // FIN reached
                break;
            }
            Err(quinn_proto::ReadError::Blocked) => break, // no more data yet
            Err(e) => {
                let _ = chunks.finalize();
                return Err(DrainError::Read(e));
            }
        }
    }
    let _ = chunks.finalize();
    Ok((out, fin))
}

// ─── unit tests ──────────────────────────────────────────────────────────────

/// True at most once per second, process-wide (rate limit for the refused-
/// Origin warning).
fn refusal_log_due() -> bool {
    static LAST_SECS: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    LAST_SECS.swap(now, Ordering::Relaxed) != now
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use web_transport_proto::{Settings, VarInt};

    // ── Rate-limited warns ───────────────────────────────────────────────────

    /// A peer that opens more bidi streams than are pending-tracked is warned
    /// about on the first refusal and every 64th, and logged at debug otherwise.
    #[test]
    fn a_peer_opening_too_many_bidi_streams_is_warned_about_rarely() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let mut wt = WebTransportServer::new();
        let mut opened = 0usize;
        while let Some(id) = pair.client.streams().open(Dir::Bi) {
            // One byte makes the server see the stream at all.
            pair.client.send_stream(id).write(&[0u8]).expect("room");
            opened += 1;
        }
        assert!(
            opened > MAX_PENDING_BIDI_STREAMS + 64,
            "premise: the client opened {opened} streams"
        );
        pair.step_all(std::time::Duration::from_millis(5));
        let line = "too many pending bidi streams; refusing this one";

        let lines = crate::tracing_test_support::captured(
            "ghostframe_lib::transport::webtransport=debug",
            || wt.on_stream_opened(pair.server_conn(), Dir::Bi),
        );

        let refused = opened - MAX_PENDING_BIDI_STREAMS;
        let at = |level: &str| -> Vec<u64> {
            lines
                .iter()
                .filter(|l| l.message == line && l.level == level)
                .map(|l| l.total.expect("a total"))
                .collect()
        };
        let due: Vec<u64> = std::iter::once(1)
            .chain((1..).map(|k| 64 * k).take_while(|&t| t <= refused as u64))
            .collect();
        assert_eq!(at("WARN"), due);
        assert_eq!(
            at("DEBUG").len(),
            refused - due.len(),
            "the rest are at debug"
        );
    }

    /// Handlers that share a `ClientWarns` share the counts: a peer that
    /// reconnects is limited like one that stays.
    #[test]
    fn handlers_sharing_client_warns_share_the_counts() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let shared = ClientWarns::default();
        let mut handlers = [
            WebTransportServer::new().with_client_warns(shared.clone()),
            WebTransportServer::new().with_client_warns(shared),
        ];
        for h in &mut handlers {
            h.connected = true;
        }
        let line = "datagram VarInt prefix decode failed";

        let lines = crate::tracing_test_support::captured(
            "ghostframe_lib::transport::webtransport=debug",
            || {
                for i in 0..100 {
                    pair.client
                        .datagrams()
                        .send(Bytes::new(), false)
                        .expect("the client can send");
                    pair.step_all(std::time::Duration::from_millis(2));
                    assert!(handlers[i % 2].recv_datagram(pair.server_conn()).is_none());
                }
            },
        );

        let warns: Vec<u64> = lines
            .iter()
            .filter(|l| l.message == line && l.level == "WARN")
            .map(|l| l.total.expect("a total"))
            .collect();
        assert_eq!(
            warns,
            [1, 64],
            "100 hits over two handlers: the first and the 64th"
        );
    }

    /// A peer that sends datagrams without a valid prefix is warned about on
    /// the first and every 64th, and logged at debug otherwise
    /// (`log_limit`). Real quinn on both ends: the datagrams are empty, so the
    /// prefix is missing.
    #[test]
    fn a_peer_sending_datagrams_without_a_prefix_is_warned_about_rarely() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let mut wt = WebTransportServer::new();
        wt.connected = true;
        let line = "datagram VarInt prefix decode failed";

        let lines = crate::tracing_test_support::captured(
            "ghostframe_lib::transport::webtransport=debug",
            || {
                for _ in 0..200 {
                    pair.client
                        .datagrams()
                        .send(Bytes::new(), false)
                        .expect("the client can send");
                    pair.step_all(std::time::Duration::from_millis(2));
                    assert!(wt.recv_datagram(pair.server_conn()).is_none());
                }
            },
        );

        let at = |level: &str| -> Vec<u64> {
            lines
                .iter()
                .filter(|l| l.message == line && l.level == level)
                .map(|l| l.total.expect("a total"))
                .collect()
        };
        assert_eq!(at("WARN"), [1, 64, 128, 192]);
        assert_eq!(at("DEBUG").len(), 196, "the rest are at debug");
    }

    // ── Pre-handshake buffer cap ─────────────────────────────────────────────

    #[test]
    fn a_stats_subscribe_pins_the_stream_that_carried_feedback() {
        let mut wt = WebTransportServer::new();
        assert!(
            !wt.note_stats_subscribe(),
            "no feedback stream has been seen: nowhere to answer"
        );
        let s = sid(0);
        wt.test_feed_feedback_stream(s, &wt_bidi_header(0));
        wt.test_feed_feedback_stream(s, &[STREAM_KIND_FEEDBACK, 0x07, 1, 0, 1]);
        assert!(wt.note_stats_subscribe());
        assert_eq!(wt.stats_stream, Some(s));
        assert!(wt.stats_tail.is_empty());
    }

    #[test]
    fn a_feedback_send_half_fin_keeps_the_pinned_return_stream_and_tail() {
        let mut wt = WebTransportServer::new();
        let s = sid(4);
        wt.test_feed_feedback_stream(s, &[STREAM_KIND_FEEDBACK, 0x07, 1, 0, 1]);
        assert!(wt.note_stats_subscribe());
        wt.stats_tail = vec![9, 8, 7];
        wt.test_end_stream(s);
        assert_eq!(
            wt.stats_stream,
            Some(s),
            "FIN on the peer's send half does not close our return half"
        );
        assert_eq!(
            wt.stats_tail,
            vec![9, 8, 7],
            "a clean FIN must not truncate a held frame"
        );
        assert_eq!(
            wt.drain_ended_feedback_streams(),
            vec![s],
            "the bridge still drops the abandoned receive-side parser"
        );
    }

    fn sid(n: u64) -> StreamId {
        StreamId::from(quinn_proto::VarInt::from_u64(n).unwrap())
    }

    #[test]
    fn held_stream_over_the_cap_is_abandoned_and_stays_abandoned() {
        let mut wt = WebTransportServer::new();
        let s = sid(0); // client-initiated bidi
        wt.pending_bidi_streams.push(s);
        wt.stream_bufs
            .entry(s)
            .or_default()
            .extend(&vec![0xAA; MAX_HELD_STREAM_BYTES + 1]);
        wt.bound_held_stream(s);
        assert!(!wt.stream_bufs.contains_key(&s), "buffer must be dropped");
        assert!(wt.pending_bidi_streams.is_empty());
        assert!(wt.abandoned_streams.contains(&s));
    }

    #[test]
    fn many_streams_each_under_the_per_stream_cap_hit_the_connection_budget() {
        let mut wt = WebTransportServer::new();
        let per = MAX_HELD_STREAM_BYTES; // each stream legal on its own
        let n = MAX_HELD_TOTAL_BYTES / per + 1;
        for i in 0..n {
            let s = sid(4 * i as u64);
            wt.stream_bufs.entry(s).or_default().extend(&vec![1; per]);
            wt.bound_held_stream(s);
        }
        let held: usize = wt.stream_bufs.values().map(|b| b.as_slice().len()).sum();
        assert!(held <= MAX_HELD_TOTAL_BYTES, "held {held}");
        assert!(!wt.abandoned_streams.is_empty());
    }

    #[test]
    fn held_stream_at_the_cap_is_kept() {
        let mut wt = WebTransportServer::new();
        let s = sid(4);
        wt.stream_bufs
            .entry(s)
            .or_default()
            .extend(&vec![0xAA; MAX_HELD_STREAM_BYTES]);
        wt.bound_held_stream(s);
        assert!(wt.stream_bufs.contains_key(&s));
        assert!(wt.abandoned_streams.is_empty());
    }

    #[test]
    fn opened_then_ended_streams_leave_nothing_behind() {
        let mut wt = WebTransportServer::new();
        for i in 0..1000u64 {
            let s = sid(4 * i);
            assert!(wt.track_pending_bidi(s));
            wt.stream_bufs.entry(s).or_default().extend(&[1, 2, 3]);
            wt.abandoned_streams.insert(s);
            wt.stream_ended(s, false);
        }
        assert!(wt.pending_bidi_streams.is_empty());
        assert!(wt.stream_bufs.is_empty());
        assert!(wt.abandoned_streams.is_empty());
    }

    #[test]
    fn pending_bidi_streams_are_capped() {
        let mut wt = WebTransportServer::new();
        for i in 0..MAX_PENDING_BIDI_STREAMS as u64 {
            assert!(wt.track_pending_bidi(sid(4 * i)));
        }
        assert!(!wt.track_pending_bidi(sid(4 * 99)));
        assert_eq!(wt.pending_bidi_streams.len(), MAX_PENDING_BIDI_STREAMS);
        // Ending one frees a slot.
        wt.stream_ended(sid(0), false);
        assert!(wt.track_pending_bidi(sid(4 * 99)));
    }

    // ── Construction ─────────────────────────────────────────────────────────

    #[test]
    fn new_is_disconnected() {
        let wt = WebTransportServer::new();
        assert!(!wt.is_connected());
        assert!(!wt.settings_sent);
        assert!(!wt.peer_settings_received);
        assert!(wt.our_control_stream.is_none());
        assert!(wt.peer_control_stream.is_none());
        assert!(wt.session_stream.is_none());
    }

    #[test]
    fn default_is_same_as_new() {
        let a = WebTransportServer::new();
        let b = WebTransportServer::default();
        assert_eq!(a.is_connected(), b.is_connected());
    }

    // ── WebTransport stream header stripping ─────────────────────────────────

    /// Every queued read's bytes, stream ids dropped.
    fn payloads(wt: &mut WebTransportServer) -> Vec<Vec<u8>> {
        wt.drain_feedback().into_iter().map(|(_, d)| d).collect()
    }

    /// The 3-byte preamble a client-initiated WT bidi stream opens with:
    /// VarInt(0x41) encodes as `40 41`, then the session id VarInt.
    fn wt_bidi_header(session_id: u64) -> Vec<u8> {
        let mut v = BytesMut::new();
        VarInt::from_u64(WEBTRANSPORT_BI_STREAM)
            .unwrap()
            .encode(&mut v);
        VarInt::from_u64(session_id).unwrap().encode(&mut v);
        v.to_vec()
    }

    /// A connected server with `bytes` buffered on `sid`, routed once.
    fn route(bytes: &[u8]) -> (WebTransportServer, Vec<Vec<u8>>) {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.connected = true;
        wt.stream_bufs.entry(sid).or_default().extend(bytes);
        wt.route_stream_to_feedback(sid);
        let q = payloads(&mut wt);
        (wt, q)
    }

    #[test]
    fn the_stream_header_never_reaches_the_feedback_queue() {
        // The observed bug: the header arrived in a read of its own and was
        // queued verbatim, so the parser read 0x40 as a message type.
        let (_wt, q) = route(&wt_bidi_header(0));
        assert!(
            q.is_empty(),
            "a header-only read must queue nothing, got {q:?}"
        );
    }

    #[test]
    fn a_header_coalesced_with_feedback_keeps_the_feedback() {
        // The latent bug, and the reason this is worth fixing rather than
        // silencing: "dropping rest of buffer" would have discarded this
        // payload entirely.
        // The stream-kind byte (0x01, feedback) is consumed after the header.
        let payload = [0xAAu8, 0xBB];
        let mut wire = wt_bidi_header(0);
        wire.push(STREAM_KIND_FEEDBACK);
        wire.extend_from_slice(&payload);
        let (_wt, q) = route(&wire);
        assert_eq!(q, vec![payload.to_vec()], "payload must survive the strip");
    }

    #[test]
    fn a_header_split_across_reads_is_not_lost() {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let full = wt_bidi_header(0);
        let mut wt = WebTransportServer::new();
        wt.connected = true;

        // First read: one byte of a two-byte VarInt. Nothing decodable yet.
        wt.stream_bufs.entry(sid).or_default().extend(&full[..1]);
        wt.route_stream_to_feedback(sid);
        assert!(
            payloads(&mut wt).is_empty(),
            "a partial header must not be queued"
        );

        // Rest of the header plus payload.
        let payload = [0x02u8];
        let mut rest = full[1..].to_vec();
        rest.push(STREAM_KIND_FEEDBACK);
        rest.extend_from_slice(&payload);
        wt.stream_bufs.entry(sid).or_default().extend(&rest);
        wt.route_stream_to_feedback(sid);
        assert_eq!(
            payloads(&mut wt),
            vec![payload.to_vec()],
            "the buffer must be retained across reads, not dropped"
        );
    }

    #[test]
    fn the_header_is_stripped_once_not_per_read() {
        // Later reads on the same stream are pure payload. Stripping again
        // would eat the first two VarInts of real feedback.
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.connected = true;
        let mut first = wt_bidi_header(0);
        first.push(STREAM_KIND_FEEDBACK);
        wt.stream_bufs.entry(sid).or_default().extend(&first);
        wt.route_stream_to_feedback(sid);
        assert!(
            payloads(&mut wt).is_empty(),
            "header and kind only: no payload"
        );

        // Deliberately starts with the header's own bytes. A payload starting
        // with anything else is NOT a test: VarInt::decode would read a
        // different stream type, the code would take the pass-through branch,
        // and a "strip every read" regression would survive. Verified by
        // mutation -- with [0x01, ...] here, removing the once-only guard
        // still passed.
        let second = [0x40u8, 0x41, 0x00, 0x07, 0x08];
        wt.stream_bufs.entry(sid).or_default().extend(&second);
        wt.route_stream_to_feedback(sid);
        assert_eq!(
            payloads(&mut wt),
            vec![second.to_vec()],
            "a second read must pass through untouched"
        );
    }

    #[test]
    fn header_alone_then_feedback_delivers_the_feedback_whole() {
        // Chrome may write the header and the stream kind plus HELLO as
        // separate reads. The HELLO bytes (type 0x01) must arrive untouched.
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &wt_bidi_header(0));
        assert!(payloads(&mut wt).is_empty());
        wt.test_feed_feedback_stream(sid, &[STREAM_KIND_FEEDBACK, 0x01, 0x01, 0x00, 0x01]);
        assert_eq!(payloads(&mut wt), vec![vec![0x01, 0x01, 0x00, 0x01]]);
    }

    #[test]
    fn native_stream_without_a_header_is_delivered_whole() {
        // The native client opens its stream with the stream kind and HELLO.
        // The kind is consumed; neither the first read nor the next may lose
        // another byte.
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &[STREAM_KIND_FEEDBACK, 0x01, 0x01, 0x00, 0x01]);
        assert_eq!(payloads(&mut wt), vec![vec![0x01, 0x01, 0x00, 0x01]]);
        wt.test_feed_feedback_stream(sid, &[0x01, 0x02, 0x03]);
        assert_eq!(payloads(&mut wt), vec![vec![0x01, 0x02, 0x03]]);
    }

    #[test]
    fn stripping_is_tracked_per_stream() {
        // Stream A has been stripped; a new stream B must still get its own
        // header stripped, and A's later bytes must not be re-stripped.
        let a = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let b = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 2);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(a, &wt_bidi_header(0));
        let mut wire_b = wt_bidi_header(0);
        wire_b.extend_from_slice(&[STREAM_KIND_FEEDBACK, 0x03, 0x01]);
        wt.test_feed_feedback_stream(b, &wire_b);
        assert_eq!(payloads(&mut wt), vec![vec![0x03, 0x01]]);
        // A's first payload byte is its kind; then its bytes are the header's
        // own, which must not be stripped again.
        let again = wt_bidi_header(0);
        let mut a_wire = vec![STREAM_KIND_FEEDBACK];
        a_wire.extend_from_slice(&again);
        wt.test_feed_feedback_stream(a, &a_wire);
        assert_eq!(payloads(&mut wt), vec![again]);
    }

    #[test]
    fn an_ended_stream_leaves_no_strip_record() {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &wt_bidi_header(0));
        assert!(wt.wt_header_stripped.contains(&sid), "premise: recorded");
        wt.stream_ended(sid, false);
        assert!(wt.wt_header_stripped.is_empty());
    }

    #[test]
    fn native_hello_with_a_high_caps_byte_is_not_held_for_a_session_id() {
        // `01 | 01 01 00 <caps>`: the stream kind, then HELLO. No byte after
        // the kind may be read as a session-id varint: 0x40 / 0x80 would
        // announce 1 / 3 more bytes that never come, stalling the native
        // session.
        for caps in [0x01u8, 0x3F, 0x40, 0x80, 0xC0] {
            let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
            let mut wt = WebTransportServer::new();
            wt.test_feed_feedback_stream(sid, &[STREAM_KIND_FEEDBACK, 0x01, 0x01, 0x00, caps]);
            assert_eq!(
                payloads(&mut wt),
                vec![vec![0x01, 0x01, 0x00, caps]],
                "caps={caps:#x}"
            );
        }
    }

    #[test]
    fn header_is_stripped_for_every_session_id_size_fed_a_byte_at_a_time() {
        // Session ids 0 / 64 / 2^14 / 2^30 encode as 1 / 2 / 4 / 8 bytes.
        // Also a non-minimal 0x41 (`80 00 00 41`, 4-byte encoding).
        let mut cases: Vec<Vec<u8>> = [0u64, 64, 1 << 14, 1 << 30]
            .iter()
            .map(|&id| wt_bidi_header(id))
            .collect();
        cases.push(vec![0x80, 0x00, 0x00, 0x41, 0x00]);
        for header in cases {
            let payload = [STREAM_KIND_FEEDBACK, 0x40];
            let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
            let mut wt = WebTransportServer::new();
            for b in header.iter().chain(payload.iter()) {
                wt.test_feed_feedback_stream(sid, &[*b]);
            }
            let got: Vec<u8> = payloads(&mut wt).concat();
            assert_eq!(got, [0x40], "header {header:02x?}: the kind is consumed");
        }
    }

    #[test]
    fn a_stream_with_neither_header_nor_known_kind_is_closed_and_counted() {
        // Guards the direction that would be worse than the bug: feeding
        // bytes from a stream whose framing we do not recognise to the
        // feedback parser. An unknown first byte is an unknown stream kind:
        // the stream is abandoned (its bytes discarded) and counted.
        let mut wire = BytesMut::new();
        VarInt::from_u64(0x21).unwrap().encode(&mut wire); // not 0x41, not a kind
        VarInt::from_u64(0).unwrap().encode(&mut wire);
        wire.extend_from_slice(&[0x01, 0x02]);
        let (mut wt, q) = route(&wire);
        assert!(q.is_empty(), "nothing reaches the feedback queue");
        assert_eq!(wt.take_unknown_stream_kinds(), 1);
        assert_eq!(wt.take_unknown_stream_kinds(), 0, "taken");
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        assert!(wt.abandoned_streams.contains(&sid));
    }

    // ── VarInt quarter-stream-id encoding ────────────────────────────────────

    /// Encode a u64 as a QUIC VarInt and return the bytes.
    fn encode_varint(v: u64) -> Vec<u8> {
        let mut buf = BytesMut::new();
        VarInt::from_u64(v).unwrap().encode(&mut buf);
        buf.to_vec()
    }

    /// Decode a VarInt from the front of a byte slice; return (value, remaining).
    fn decode_varint(data: &[u8]) -> (u64, &[u8]) {
        let mut slice = data;
        let v = VarInt::decode(&mut slice).unwrap();
        (v.into_inner(), slice)
    }

    #[test]
    fn varint_roundtrip_small() {
        for v in [0u64, 1, 62, 63, 64, 127, 255] {
            let encoded = encode_varint(v);
            let (decoded, rest) = decode_varint(&encoded);
            assert_eq!(decoded, v, "roundtrip failed for {v}");
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn varint_roundtrip_medium() {
        // Values in 2^14 - 1 range (2-byte VarInt).
        for v in [256u64, 1000, 16383] {
            let encoded = encode_varint(v);
            assert_eq!(encoded.len(), 2, "expected 2-byte encoding for {v}");
            let (decoded, rest) = decode_varint(&encoded);
            assert_eq!(decoded, v);
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn varint_roundtrip_large() {
        // 4-byte range.
        for v in [16384u64, 1_000_000, 1_073_741_823] {
            let encoded = encode_varint(v);
            assert_eq!(encoded.len(), 4, "expected 4-byte encoding for {v}");
            let (decoded, rest) = decode_varint(&encoded);
            assert_eq!(decoded, v);
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn quarter_stream_id_encoding() {
        // For a bidi stream id = 4 (0th server bidi stream in quinn-proto), quarter = 1.
        let stream_id_raw: u64 = 4;
        let quarter_id = stream_id_raw / 4;
        let encoded = encode_varint(quarter_id);
        let (decoded, _) = decode_varint(&encoded);
        assert_eq!(decoded, 1);
    }

    // ── SETTINGS frame byte-level golden test ─────────────────────────────────

    #[test]
    fn settings_encode_contains_required_fields() {
        let mut settings = Settings::default();
        settings.enable_webtransport(1);

        let mut buf = BytesMut::new();
        settings.encode(&mut buf);
        let wire = buf.to_vec();

        // The wire bytes must start with the CONTROL stream type (0x00).
        assert_eq!(
            wire[0], 0x00,
            "first byte should be CONTROL stream type 0x00"
        );

        // Must be decodable back.
        let mut slice: &[u8] = &wire;
        let decoded = Settings::decode(&mut slice).unwrap();
        assert!(
            decoded.supports_webtransport() >= 1,
            "decoded settings must report WebTransport support"
        );
    }

    #[test]
    fn settings_encode_roundtrip() {
        let mut settings = Settings::default();
        settings.enable_webtransport(1);

        let mut buf = BytesMut::new();
        settings.encode(&mut buf);

        let mut slice: &[u8] = &buf;
        let decoded = Settings::decode(&mut slice).unwrap();
        assert_eq!(decoded.supports_webtransport(), 1);
    }

    // ── partial-data robustness ───────────────────────────────────────────────

    #[test]
    fn settings_partial_decode_returns_unexpected_end() {
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut buf = BytesMut::new();
        settings.encode(&mut buf);
        let full = buf.to_vec();

        // Try every prefix shorter than the full encoding.
        for prefix_len in 1..full.len() {
            let partial = &full[..prefix_len];
            let mut slice: &[u8] = partial;
            let result = Settings::decode(&mut slice);
            assert!(
                matches!(
                    result,
                    Err(web_transport_proto::SettingsError::UnexpectedEnd
                        | web_transport_proto::SettingsError::InvalidSize)
                ),
                "expected UnexpectedEnd or InvalidSize for prefix_len={prefix_len}, got {result:?}"
            );
        }
    }

    // ── stream kinds ─────────────────────────────────────────────────────────

    fn routed(wt: &mut WebTransportServer) -> Vec<(StreamId, bool, Vec<u8>)> {
        wt.drain_feedback_routed()
    }

    #[test]
    fn a_native_status_stream_starting_with_its_kind_is_marked_and_the_kind_consumed() {
        // No WebTransport header: the first byte is the kind, 0x02, a one-byte
        // VarInt that is not the 0x41 stream signal.
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &[STREAM_KIND_REPAIR_STATUS]);
        assert!(routed(&mut wt).is_empty(), "the kind alone is no payload");
        wt.test_feed_feedback_stream(sid, &[0x01, 0x04, 0x00, 1, 0, 0, 0]);
        assert_eq!(
            routed(&mut wt),
            vec![(sid, true, vec![0x01, 0x04, 0x00, 1, 0, 0, 0])],
            "records arrive flagged, without the kind, after a kind-only read"
        );
        // Later reads stay status.
        wt.test_feed_feedback_stream(sid, &[0x02]);
        assert_eq!(routed(&mut wt), vec![(sid, true, vec![0x02])]);
    }

    #[test]
    fn a_kind_and_records_in_one_native_read_are_split_correctly() {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &[0x02, 0x01, 0x04, 0x00, 9, 0, 0, 0]);
        assert_eq!(
            routed(&mut wt),
            vec![(sid, true, vec![0x01, 0x04, 0x00, 9, 0, 0, 0])]
        );
    }

    #[test]
    fn a_wt_header_then_the_kind_in_separate_reads_is_classified_on_the_kind() {
        // Header alone: no payload byte yet, so the stream is not decided (the
        // kind check must wait for one), then the kind, then a record.
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &wt_bidi_header(0));
        assert!(routed(&mut wt).is_empty());
        assert!(!wt.repair_status_streams.contains(&sid));
        assert!(!wt.feedback_classified.contains(&sid), "still undecided");
        wt.test_feed_feedback_stream(sid, &[STREAM_KIND_REPAIR_STATUS]);
        assert!(routed(&mut wt).is_empty());
        assert!(wt.repair_status_streams.contains(&sid));
        wt.test_feed_feedback_stream(sid, &[0x03, 0x05, 0x00]);
        assert_eq!(routed(&mut wt), vec![(sid, true, vec![0x03, 0x05, 0x00])]);
    }

    #[test]
    fn a_wt_header_with_the_kind_and_record_in_one_read() {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        let mut wire = wt_bidi_header(0);
        wire.extend_from_slice(&[0x02, 0x02, 0x05, 0x00, 1, 0, 0, 0, 2]);
        wt.test_feed_feedback_stream(sid, &wire);
        assert_eq!(
            routed(&mut wt),
            vec![(sid, true, vec![0x02, 0x05, 0x00, 1, 0, 0, 0, 2])]
        );
    }

    #[test]
    fn a_feedback_stream_next_to_a_status_stream_is_unaffected() {
        let status = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let fb = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 2);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(status, &[0x02, 0x01, 0x04, 0x00, 1, 0, 0, 0]);
        let mut wire = wt_bidi_header(0);
        wire.extend_from_slice(&[STREAM_KIND_FEEDBACK, 0x01, 0x01, 0x00, 0x01]);
        wt.test_feed_feedback_stream(fb, &wire);
        wt.test_feed_feedback_stream(fb, &[0x03, 0x01]);
        let got = routed(&mut wt);
        assert_eq!(
            got,
            vec![
                (status, true, vec![0x01, 0x04, 0x00, 1, 0, 0, 0]),
                (fb, false, vec![0x01, 0x01, 0x00, 0x01]),
                (fb, false, vec![0x03, 0x01]),
            ]
        );
        // The plain drain still hands everything over, flags dropped.
        wt.test_feed_feedback_stream(fb, &[0x07]);
        assert_eq!(wt.drain_feedback(), vec![(fb, vec![0x07])]);
    }

    #[test]
    fn an_ended_status_stream_leaves_no_record_and_queued_bytes_keep_their_flag() {
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1);
        let mut wt = WebTransportServer::new();
        wt.test_feed_feedback_stream(sid, &[0x02, 0x01, 0x04, 0x00, 1, 0, 0, 0]);
        assert!(wt.repair_status_streams.contains(&sid), "premise");
        wt.stream_ended(sid, false);
        assert!(wt.repair_status_streams.is_empty());
        assert!(wt.feedback_classified.is_empty());
        let got = routed(&mut wt);
        assert_eq!(got.len(), 1);
        assert!(
            got[0].1,
            "classified when queued, so the end does not undo it"
        );
    }

    // ── Wire epoch in the CONNECT URL ────────────────────────────────────────

    fn connect_status(url: &str) -> u16 {
        let req = ConnectRequest::new(url::Url::parse(url).expect("a valid url"));
        WebTransportServer::new()
            .connect_response(&req)
            .status
            .as_u16()
    }

    #[test]
    fn a_connect_is_admitted_only_with_this_builds_wire_epoch() {
        let epoch = ghostframe_protocol::WIRE_EPOCH;
        let base = "https://box.example/.well-known/webtransport";
        // No query, the wrong epoch, an unparsable one and an empty one are
        // refused with 400; this build's epoch is admitted; other query keys
        // do not matter.
        assert_eq!(connect_status(base), 400, "no epoch");
        assert_eq!(connect_status(&format!("{base}?gf_epoch=0")), 400);
        assert_eq!(
            connect_status(&format!("{base}?gf_epoch={}", epoch + 1)),
            400
        );
        assert_eq!(connect_status(&format!("{base}?gf_epoch=x")), 400);
        assert_eq!(connect_status(&format!("{base}?gf_epoch=")), 400);
        assert_eq!(connect_status(&format!("{base}?gf_epoch=99999999")), 400);
        assert_eq!(connect_status(&format!("{base}?gf_epoch={epoch}")), 200);
        assert_eq!(
            connect_status(&format!("{base}?a=b&gf_epoch={epoch}&c=d")),
            200
        );
        assert_eq!(
            connect_status(&format!(
                "https://box.example/?{}",
                ghostframe_protocol::epoch_query()
            )),
            200,
            "the browser's URL (path `/`) is admitted too"
        );
    }

    #[test]
    fn a_refused_origin_stays_403_whatever_the_epoch() {
        use web_transport_proto::http::{HeaderValue, header::ORIGIN};
        let url = format!(
            "https://box.example/?{}",
            ghostframe_protocol::epoch_query()
        );
        let req = ConnectRequest::new(url::Url::parse(&url).unwrap())
            .with_header(ORIGIN, HeaderValue::from_static("https://evil.example"));
        let policy = Arc::new(OriginPolicy::new("box.example", &[]).0);
        let wt = WebTransportServer::with_origin_policy(policy);
        assert_eq!(wt.connect_response(&req).status.as_u16(), 403);
    }

    // ── The session close a browser can read ────────────────────────────────

    /// A client-opened bidi stream the server connection has accepted, as the
    /// CONNECT stream is in production (`on_stream_opened` accepts it before
    /// `session_stream` is set).
    ///
    /// The accept is not optional. quinn-proto counts the send half of a
    /// remotely opened bidi stream in `send_streams` only at `accept()`, and
    /// decrements it when the stream's last byte is acknowledged. Writing to
    /// a stream nobody accepted makes that acknowledgement underflow the
    /// counter (`attempt to subtract with overflow` in `stream_freed`),
    /// whenever the client's ACK happens to arrive inside the test's clock
    /// steps: about 2 % of runs, which is how this flaked.
    fn open_connect_stream(pair: &mut crate::transport::quic_pair::Pair) -> StreamId {
        let sid = pair.client.streams().open(Dir::Bi).expect("a stream");
        pair.client.send_stream(sid).write(&[0u8]).expect("room");
        pair.step_all(std::time::Duration::from_millis(5));
        assert_eq!(
            pair.server_conn().streams().accept(Dir::Bi),
            Some(sid),
            "premise: the server has seen the stream, and it is the one opened"
        );
        sid
    }

    /// What the client sees on the CONNECT stream after the server's
    /// `close_session`: every byte it read, and whether the stream ended.
    fn read_connect_stream(
        pair: &mut crate::transport::quic_pair::Pair,
        sid: StreamId,
    ) -> (Vec<u8>, bool) {
        let mut rs = pair.client.recv_stream(sid);
        let mut chunks = rs.read(true).expect("a readable stream");
        let (mut bytes, mut fin) = (Vec::new(), false);
        loop {
            match chunks.next(usize::MAX) {
                Ok(Some(c)) => bytes.extend_from_slice(&c.bytes),
                Ok(None) => {
                    fin = true;
                    break;
                }
                Err(_) => break,
            }
        }
        let _ = chunks.finalize();
        (bytes, fin)
    }

    /// The capsule inside the one HTTP/3 DATA frame of `bytes`.
    fn capsule_of(bytes: &[u8]) -> web_transport_proto::Capsule {
        let mut buf = bytes;
        let (frame, mut payload) =
            web_transport_proto::Frame::read(&mut buf).expect("one complete frame");
        assert_eq!(frame, web_transport_proto::Frame::DATA);
        let capsule = web_transport_proto::Capsule::decode(&mut payload).expect("a capsule");
        assert!(buf.is_empty(), "nothing after the frame");
        capsule
    }

    /// A browser reports a QUIC close alone as a lost connection (Chromium
    /// rejects `closed` with "Connection lost."), so the server's own codes
    /// (0x6701 to 0x6705) only reach the page in this capsule.
    #[test]
    fn close_session_sends_the_code_in_a_capsule_and_ends_the_connect_stream() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let sid = open_connect_stream(&mut pair);
        let mut wt = WebTransportServer::new();

        assert!(
            !wt.close_session(pair.server_conn(), 0x6705, "x"),
            "no session, nothing to close"
        );

        wt.session_stream = Some(sid);
        assert!(wt.close_session(pair.server_conn(), 0x6705, "session start rate limit"));
        pair.step_all(std::time::Duration::from_millis(5));

        let (bytes, fin) = read_connect_stream(&mut pair, sid);
        assert!(fin, "the CONNECT stream ends after the capsule");
        assert_eq!(
            capsule_of(&bytes),
            web_transport_proto::Capsule::CloseWebTransportSession {
                code: 0x6705,
                reason: "session start rate limit".into(),
            }
        );
    }

    #[test]
    fn close_session_cuts_a_long_reason_at_a_character_boundary() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let sid = open_connect_stream(&mut pair);
        let mut wt = WebTransportServer::new();
        wt.session_stream = Some(sid);
        // 1023 ASCII bytes then a 2-byte character: the limit (1024) falls in
        // the middle of it.
        let reason = format!("{}\u{e9}", "a".repeat(1023));
        assert!(wt.close_session(pair.server_conn(), 0x6704, &reason));
        pair.step_all(std::time::Duration::from_millis(5));
        let (bytes, _) = read_connect_stream(&mut pair, sid);
        match capsule_of(&bytes) {
            web_transport_proto::Capsule::CloseWebTransportSession { code, reason } => {
                assert_eq!(code, 0x6704);
                assert_eq!(reason, "a".repeat(1023));
            }
            other => panic!("not a close capsule: {other:?}"),
        }
    }

    /// The limit is 1024 bytes, not 1023: an all-ASCII reason one past it
    /// comes back at exactly 1024.
    #[test]
    fn close_session_keeps_exactly_1024_bytes_of_the_reason() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let sid = open_connect_stream(&mut pair);
        let mut wt = WebTransportServer::new();
        wt.session_stream = Some(sid);
        assert!(wt.close_session(pair.server_conn(), 1, &"b".repeat(1025)));
        pair.step_all(std::time::Duration::from_millis(5));
        let (bytes, _) = read_connect_stream(&mut pair, sid);
        match capsule_of(&bytes) {
            web_transport_proto::Capsule::CloseWebTransportSession { reason, .. } => {
                assert_eq!(reason.len(), 1024)
            }
            other => panic!("not a close capsule: {other:?}"),
        }
    }

    /// The acknowledgement of the capsule's last byte is what ends the
    /// server's send half. Wait long enough that the client's (delayed) ACK
    /// is certain to arrive, instead of leaving it to chance as the other
    /// tests do, and check the server saw the stream finish: `Finished` is
    /// raised from the very code (`received_ack_of`) that underflowed when
    /// the stream had not been accepted.
    #[test]
    fn close_session_stream_is_finished_once_the_client_acknowledges_it() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let sid = open_connect_stream(&mut pair);
        let mut wt = WebTransportServer::new();
        wt.session_stream = Some(sid);
        assert!(wt.close_session(pair.server_conn(), 0x6705, "session start rate limit"));
        let mut finished = false;
        for _ in 0..10 {
            pair.step_all(std::time::Duration::from_millis(100));
            while let Some(ev) = pair.server_conn().poll() {
                finished |= matches!(
                    ev,
                    quinn_proto::Event::Stream(quinn_proto::StreamEvent::Finished { id }) if id == sid
                );
            }
        }
        assert!(finished, "the client acknowledged the capsule and its end");
    }

    /// A client that stopped reading the CONNECT stream: nothing is queued,
    /// and the caller is told to close the connection the old way.
    #[test]
    fn close_session_reports_a_stream_the_peer_stopped() {
        use crate::transport::quic_pair::Pair;
        let mut pair = Pair::new(100_000);
        let sid = open_connect_stream(&mut pair);
        let _ = pair
            .client
            .recv_stream(sid)
            .stop(quinn_proto::VarInt::from_u32(0));
        pair.step_all(std::time::Duration::from_millis(5));
        let mut wt = WebTransportServer::new();
        wt.session_stream = Some(sid);
        assert!(!wt.close_session(pair.server_conn(), 0x6704, "access revoked"));
    }
}
