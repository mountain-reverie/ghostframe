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

//! Sans-IO QUIC + WebTransport client session wrapping `ClientCore`.
//!
//! There is deliberately no dial API and no socket code in this crate: the
//! embedder supplies the byte pump. In production that pump is ghostbridge's
//! `dial_udp` through tsnet, so a client can never escape the tailnet; in
//! tests it is the netsim.

mod clock;
mod endpoint;
mod event;
mod handshake;
pub mod tls;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use ghostframe_client_core::{ClientConfig, ClientCore, ClientDisplay, PollOutput, TileDelivery};
use quinn_proto::{Dir, StreamId, TransportConfig};
use web_transport_proto::VarInt;

/// Most bytes `pending_repair_status_out` may hold before new chunks are refused.
const MAX_REPAIR_STATUS_QUEUE: usize = 1 << 20;

/// Why a stream write wrote nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteErrorKind {
    /// Flow control: try again later; nothing was consumed.
    Blocked,
    /// The stream is gone; the queue is dropped.
    Failed,
}

/// One still-unsent feedback message, retaining its header and byte offset so
/// a replacement return stream can restart it from offset 0 at a message
/// boundary instead of writing a headerless suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingMessage {
    bytes: Vec<u8>,
    sent: usize,
}

/// Drain whole messages from `queue` without losing or splitting one. A
/// partial write advances only the head message's offset; the caller may
/// reset every offset to 0 when moving the queue to a replacement stream.
fn drain_messages(
    queue: &mut VecDeque<PendingMessage>,
    mut write: impl FnMut(&[u8]) -> Result<usize, WriteErrorKind>,
) -> Result<(), WriteErrorKind> {
    while let Some(message) = queue.front_mut() {
        if message.sent >= message.bytes.len() {
            queue.pop_front();
            continue;
        }
        let slice = &message.bytes[message.sent..];
        match write(slice) {
            Ok(n) if n >= slice.len() => {
                queue.pop_front();
            }
            Ok(n) => {
                message.sent += n;
                return Ok(());
            }
            Err(WriteErrorKind::Blocked) => return Err(WriteErrorKind::Blocked),
            Err(WriteErrorKind::Failed) => return Err(WriteErrorKind::Failed),
        }
    }
    Ok(())
}

/// Restart every queued message from its header on a replacement stream.
fn reset_message_offsets(queue: &mut VecDeque<PendingMessage>) {
    for message in queue {
        message.sent = 0;
    }
}

fn queue_subscription_message(queue: &mut VecDeque<PendingMessage>, bytes: Vec<u8>) {
    let Some(ty) = bytes.first().copied() else {
        return;
    };
    let already_last = queue
        .iter()
        .rev()
        .find(|message| message.bytes.first() == Some(&ty))
        .is_some_and(|message| message.bytes == bytes);
    if !already_last {
        queue.push_back(PendingMessage { bytes, sent: 0 });
    }
}

fn queue_active_subscriptions(
    queue: &mut VecDeque<PendingMessage>,
    stats_subscribed: bool,
    #[cfg(not(target_arch = "wasm32"))] trace_capture: bool,
) {
    let mut stats = Vec::new();
    ghostframe_protocol::stats::StatsSubscribe {
        on: stats_subscribed,
    }
    .encode(&mut stats);
    queue_subscription_message(queue, stats);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut trace = Vec::new();
        ghostframe_protocol::trace::TraceSubscribe { on: trace_capture }.encode(&mut trace);
        queue_subscription_message(queue, trace);
    }
}

/// Read whatever is queued on one stream's return half. Returns `true` when
/// the peer reset or closed that half.
fn read_return_half(conn: &mut quinn_proto::Connection, sid: StreamId, out: &mut Vec<u8>) -> bool {
    let mut reset = false;
    let mut recv = conn.recv_stream(sid);
    match recv.read(true) {
        Ok(mut chunks) => {
            loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => out.extend_from_slice(&chunk.bytes),
                    Ok(None) | Err(quinn_proto::ReadError::Blocked) => break,
                    Err(quinn_proto::ReadError::Reset(_)) => {
                        reset = true;
                        break;
                    }
                }
            }
            let _ = chunks.finalize();
        }
        Err(quinn_proto::ReadableError::ClosedStream) => reset = true,
        Err(_) => {}
    }
    reset
}

/// Write queued chunks to a stream in order without ever losing or
/// reordering a byte: a partial write leaves the unwritten tail at the front
/// of the queue, `Blocked` leaves the chunk whole, and any other failure
/// drops the queue (returning `Failed`).
fn drain_into(
    queue: &mut VecDeque<Vec<u8>>,
    mut write: impl FnMut(&[u8]) -> Result<usize, WriteErrorKind>,
) -> Result<(), WriteErrorKind> {
    while let Some(mut chunk) = queue.pop_front() {
        match write(&chunk) {
            Ok(n) if n >= chunk.len() => {}
            Ok(n) => {
                chunk.drain(..n);
                queue.push_front(chunk);
                return Ok(());
            }
            Err(WriteErrorKind::Blocked) => {
                queue.push_front(chunk);
                return Err(WriteErrorKind::Blocked);
            }
            Err(WriteErrorKind::Failed) => {
                queue.clear();
                return Err(WriteErrorKind::Failed);
            }
        }
    }
    Ok(())
}

/// A write to the repair-status stream failed: drop the stream (the next
/// need opens a fresh one) and owe the new stream its tag, which the core
/// sent once, with the first records, on the stream that just died.
fn repair_status_after_drain(
    result: Result<(), WriteErrorKind>,
    stream: &mut Option<StreamId>,
    tag_owed: &mut bool,
) {
    if result == Err(WriteErrorKind::Failed) {
        *stream = None;
        *tag_owed = true;
    }
}

/// A repair-status stream just opened: put the owed tag in front of whatever
/// is queued (the queue was cleared by the failure, so nothing else has it).
fn repair_status_tag_new_stream(queue: &mut VecDeque<Vec<u8>>, tag_owed: &mut bool) {
    if *tag_owed {
        queue.push_front(vec![ghostframe_protocol::stream::STREAM_KIND_REPAIR_STATUS]);
        *tag_owed = false;
    }
}

use clock::Instant;
use endpoint::ClientEndpoint;
use handshake::{ConnectOutcome, WebTransportHandshake};

pub use event::{ClientNetError, ClientNetEvent, UdpOut};
pub use handshake::CONNECT_TIMEOUT_US;

/// `ConnectionLost` reason when the server finishes the CONNECT stream after
/// accepting the session (WebTransport draft: that closes the session).
const SESSION_STREAM_CLOSED: &str = "session stream closed";

/// `ConnectionLost` reason when the server never answers the CONNECT.
const CONNECT_TIMED_OUT: &str = "WebTransport CONNECT timed out";

/// Application close code a client sends when it leaves on purpose.
pub const CLOSE_CODE_CLIENT_GONE: u32 = 0x6710;

#[derive(Debug, Clone)]
pub struct ClientNetConfig {
    /// SNI name presented in the TLS handshake.
    pub server_name: String,
    /// The certificate this client will accept, by SHA-256 of its DER.
    /// More can be allowed with [`ClientNet::with_extra_cert_pins`].
    pub server_cert_sha256: [u8; 32],
    /// Decodes H.264 and sends its feedback (HELLO `CAP_H264`).
    pub supports_h264: bool,
    /// What this client knows about its own display, if anything. Forwarded
    /// straight to `ClientConfig::display`, which is what makes
    /// `ClientCore::new` queue a `DisplayInfo` Hello payload -- see that
    /// type's doc for why scale (not millimetres) is authoritative.
    pub display: Option<ClientDisplay>,
}

pub struct ClientNet {
    config: ClientNetConfig,
    /// Further acceptable certificate hashes (the server's successor cert).
    extra_cert_pins: Vec<[u8; 32]>,
    /// Offer only classical key-exchange groups (see
    /// [`ClientNet::with_classical_key_exchange`]).
    classical_kx: bool,
    connected: bool,
    /// The WebTransport CONNECT was accepted (status 200): datagrams may
    /// now flow both ways. Mirrors `WebTransportServer`'s own `connected`
    /// gate on `recv_datagram`/`send_datagram` (`webtransport.rs:262`,
    /// `:288`) so a datagram arriving (or being generated by `core`) before
    /// the session is live is never mistaken for tile traffic.
    session_ready: bool,
    /// DATAGRAM frames handed to the application (measurement only). The
    /// difference from quinn's `frame_rx.datagram` is what its 64 KiB receive
    /// buffer dropped.
    datagrams_read: u64,
    /// `PollOutput::Stream` payloads (Hello, DecodeError)
    /// drained from `core` before the feedback stream exists to carry them
    /// (i.e. before `SessionReady`, which is when `feedback_stream` is
    /// opened). The Hello queued by `ClientCore::new` is the only payload
    /// that can accumulate here in practice — everything else `core`
    /// produces is itself triggered by post-session traffic — but the
    /// buffer stays generic so any output racing the stream-open is still
    /// carried rather than dropped.
    pending_stream_out: VecDeque<Vec<u8>>,
    /// Primary feedback stream, carrying ordinary `PollOutput::Stream` payloads
    /// (Hello, DecodeError, ...) plus every `send_input` event, after its
    /// stream-kind byte. It is never reset by a stats/trace return-stream
    /// abort, so ordinary remote input keeps its send half and message order.
    feedback_stream: Option<StreamId>,
    /// Subscription control messages (`STATS_SUBSCRIBE` / `TRACE_SUBSCRIBE`)
    /// waiting for `return_stream`. Kept as whole messages with per-message
    /// offsets so a replacement stream restarts at a frame boundary.
    pending_return_out: VecDeque<PendingMessage>,
    /// Copy of the client's initial HELLO message. Every replacement return
    /// stream starts with it before any subscription so QUIC reordering
    /// cannot deliver a subscription to the server before the connection is
    /// live.
    hello_message: Option<Vec<u8>>,
    /// Dedicated feedback stream for subscriptions and the stats/trace return
    /// half. A trace-tail abort resets this stream's wire only, never the
    /// input-bearing `feedback_stream`.
    return_stream: Option<StreamId>,
    /// `open` returned `None` for the return stream; warned already.
    return_open_warned: bool,
    /// Whether the caller asked the core for the ordinary stats stream, so a
    /// replacement return stream can re-send the subscription.
    stats_subscribed: bool,
    /// Whether trace capture is currently requested (native only), for
    /// re-subscribing after a return-stream reset.
    #[cfg(not(target_arch = "wasm32"))]
    trace_capture: bool,
    /// Shared diagnostics epochs for client marks and server trace records
    /// (native only). Each mark/record operation advances the core's
    /// generation from these before recording, so a lazy clear never drops
    /// entries recorded after the clear.
    #[cfg(not(target_arch = "wasm32"))]
    client_trace_epoch: Option<Arc<AtomicU64>>,
    #[cfg(not(target_arch = "wasm32"))]
    server_trace_epoch: Option<Arc<AtomicU64>>,
    /// `PollOutput::RepairStatus` bytes waiting for `repair_status_stream`.
    pending_repair_status_out: VecDeque<Vec<u8>>,
    /// Chunks refused because `pending_repair_status_out` was full.
    repair_status_dropped: u64,
    repair_status_overflow_warned: bool,
    repair_status_write_warned: bool,
    /// The second client-opened bidi stream, opened on first use. Its first
    /// byte is `STREAM_KIND_REPAIR_STATUS`, put there by the core.
    repair_status_stream: Option<StreamId>,
    /// The previous repair-status stream failed: the next one needs the tag
    /// the core only emits once per session.
    repair_status_tag_owed: bool,
    /// `open` returned `None` for the repair-status stream; warned already.
    repair_status_open_warned: bool,
    endpoint: ClientEndpoint,
    handshake: WebTransportHandshake,
    /// Sans-IO tile decode / H.264 frame reassembly state machine. Datagram payloads
    /// (quarter-stream-id prefix already stripped) go in via
    /// `handle_datagram`; `TileReady`/`DecodeError`/... come back out as
    /// `ClientNetEvent::Core`. See `drain_connection_events` for the wiring.
    core: ClientCore,
    events: Vec<ClientNetEvent>,
    /// Wall-clock anchor captured once at construction. Every other piece of
    /// timing in this crate is injected microseconds (`now_us`); this is the
    /// sole `Instant::now()` call, needed only because quinn-proto's API is
    /// expressed in `Instant`, not because the crate tracks real time itself.
    /// See the "Wasm" note on `ClientNet::new` for why this is safe to build
    /// on `wasm32-unknown-unknown`.
    base: Instant,
}

impl ClientNet {
    /// Also accept these certificate hashes, besides `server_cert_sha256`.
    /// The server publishes its current and next cert; pin both.
    /// Every certificate hash this client will accept.
    pub fn cert_pins(&self) -> Vec<[u8; 32]> {
        let mut pins = vec![self.config.server_cert_sha256];
        pins.extend_from_slice(&self.extra_cert_pins);
        pins
    }

    pub fn with_extra_cert_pins(mut self, pins: Vec<[u8; 32]>) -> Self {
        self.extra_cert_pins = pins;
        self
    }

    /// Choose how tiles come out of [`ClientNet::take_events`] (the default
    /// is [`TileDelivery::Decoded`]). `Payload` leaves the pixel decode to
    /// the caller -- typically a [`ghostframe_client_core::TileDecoder`] on
    /// another thread, so this one only does transport and protocol work.
    pub fn with_tile_delivery(mut self, delivery: TileDelivery) -> Self {
        self.core.set_tile_delivery(delivery);
        self
    }

    /// In `Payload` mode, deliver CDF 5/3 passes validated but still
    /// RLE-coded (`TileData::Cdf53Wire`), for a `TileDecoder` on another
    /// thread to expand. See `ClientConfig::cdf53_wire`.
    pub fn with_cdf53_wire(mut self, on: bool) -> Self {
        self.core.set_cdf53_wire(on);
        self
    }

    /// Whether CDF 5/3 passes are delivered as `TileData::Cdf53Wire`
    /// (`Payload` delivery with [`ClientNet::with_cdf53_wire`] on).
    pub fn delivers_cdf53_wire(&self) -> bool {
        self.core.delivers_cdf53_wire()
    }

    /// Offer no hybrid post-quantum group, so the handshake negotiates
    /// classical X25519, as a peer without ML-KEM would. The two handshakes
    /// differ in how many loop iterations they cost the server before the
    /// first feedback, which is what the bandwidth-estimator startup scenes
    /// compare. Never used by the product.
    #[doc(hidden)]
    pub fn with_classical_key_exchange(mut self) -> Self {
        self.classical_kx = true;
        self
    }

    /// `now_us` seeds `ClientCore`'s internal deadlines (tail sweep,
    /// feedback cadence — see `ClientCore::new`); it is
    /// otherwise unused here (there is nothing else to schedule before
    /// `connect`), but is accepted for symmetry with the rest of this
    /// crate's injected-time API and so a future revision can seed other
    /// `base`-relative state without changing the signature.
    ///
    /// Wasm note: bare `std::time::Instant::now()` panics on
    /// `wasm32-unknown-unknown`. `Instant` here is `crate::clock::Instant`,
    /// which is `std::time::Instant` on every target except wasm, where it
    /// is `web_time::Instant` (backed by `Performance.now()` via
    /// `wasm-bindgen`) — the same conditional type quinn-proto itself picks
    /// internally, which is why this crate has to mirror it rather than pick
    /// its own. This is the only place in the crate that calls `::now()`;
    /// every other method takes `now_us: u64` and derives an `Instant` from
    /// `base`, so the wasm/native split is confined to `clock.rs` and this
    /// one call site.
    pub fn new(config: ClientNetConfig, now_us: u64) -> Result<Self, ClientNetError> {
        Self::build(config, now_us, None)
    }

    /// Like [`ClientNet::new`], but with the QUIC endpoint's RNG pinned to
    /// `rng_seed`. For deterministic harnesses only: quinn-proto draws
    /// the application-space packet number it deliberately skips (uniform in
    /// `0..64`, RFC 9000 section 21.4 optimistic-ACK defence) from that RNG,
    /// and a skipped number reaches the peer as an extra ACK range. Production keeps the entropy seed.
    pub fn with_rng_seed(
        config: ClientNetConfig,
        now_us: u64,
        rng_seed: [u8; 32],
    ) -> Result<Self, ClientNetError> {
        Self::build(config, now_us, Some(rng_seed))
    }

    fn build(
        config: ClientNetConfig,
        now_us: u64,
        rng_seed: Option<[u8; 32]>,
    ) -> Result<Self, ClientNetError> {
        let core = ClientCore::new(
            ClientConfig {
                supports_h264: config.supports_h264,
                display: config.display,
                ..Default::default()
            },
            now_us,
        );
        Ok(Self {
            config,
            extra_cert_pins: Vec::new(),
            classical_kx: false,
            connected: false,
            session_ready: false,
            datagrams_read: 0,
            pending_stream_out: VecDeque::new(),
            feedback_stream: None,
            pending_return_out: VecDeque::new(),
            hello_message: None,
            return_stream: None,
            return_open_warned: false,
            stats_subscribed: false,
            #[cfg(not(target_arch = "wasm32"))]
            trace_capture: false,
            #[cfg(not(target_arch = "wasm32"))]
            client_trace_epoch: None,
            #[cfg(not(target_arch = "wasm32"))]
            server_trace_epoch: None,
            pending_repair_status_out: VecDeque::new(),
            repair_status_dropped: 0,
            repair_status_overflow_warned: false,
            repair_status_write_warned: false,
            repair_status_stream: None,
            repair_status_tag_owed: false,
            repair_status_open_warned: false,
            endpoint: ClientEndpoint::new(rng_seed),
            handshake: WebTransportHandshake::new(),
            core,
            events: Vec::new(),
            base: Instant::now(),
        })
    }

    fn instant(&self, now_us: u64) -> Instant {
        self.base + Duration::from_micros(now_us)
    }

    /// Name the peer for quinn-proto's state machine and start the QUIC
    /// handshake. This does not open a socket — it only tells quinn-proto
    /// which `SocketAddr` outbound datagrams should be addressed to; the
    /// embedder's byte pump (tsnet's `dial_udp` in production, the netsim in
    /// tests) is what actually moves bytes.
    pub fn connect(&mut self, remote: SocketAddr, now_us: u64) -> Result<(), ClientNetError> {
        let now = self.instant(now_us);

        let verifier = Arc::new(tls::PinnedCertVerifier::with_hashes(self.cert_pins()));
        let provider = Arc::new(if self.classical_kx {
            tls::classical_provider()
        } else {
            tls::pq_provider()
        });
        let mut client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ClientNetError::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![b"h3".to_vec()];

        let quic_client_tls = quinn_proto::crypto::rustls::QuicClientConfig::try_from(client_tls)
            .map_err(|e| ClientNetError::Tls(e.to_string()))?;

        let mut transport = TransportConfig::default();
        transport.datagram_receive_buffer_size(Some(65536));
        transport.datagram_send_buffer_size(65536);

        let mut client_config = quinn_proto::ClientConfig::new(Arc::new(quic_client_tls));
        client_config.transport_config(Arc::new(transport));

        self.endpoint
            .connect(now, client_config, remote, &self.config.server_name)
            .map_err(|e| ClientNetError::Connect(e.to_string()))?;

        // Flush the Initial packet produced by `connect` into the outbound
        // queue so the first call to `poll_transmit` has something to give
        // the byte pump.
        self.endpoint.drive_outgoing(now);
        self.drain_connection_events(now_us);

        Ok(())
    }

    /// Feed one inbound datagram (received by the embedder's byte pump) into
    /// the QUIC state machine.
    pub fn handle_udp(&mut self, data: &[u8], remote: SocketAddr, now_us: u64) {
        #[cfg(not(target_arch = "wasm32"))]
        self.sync_trace_generations();
        let now = self.instant(now_us);
        self.endpoint
            .drive_incoming(now, remote, None, BytesMut::from(data));
        self.endpoint.drive_outgoing(now);
        self.drain_connection_events(now_us);
    }

    /// Earliest deadline (µs) at which `on_timeout` must be called: the min
    /// of the WebTransport CONNECT deadline (while the server has not yet
    /// answered; [`CONNECT_TIMEOUT_US`] after the QUIC connection came up),
    /// `core`'s deadline (ACK/NACK batching, tail sweep, periodic
    /// feedback — see `ClientCore::poll_timeout`) and the QUIC connection's
    /// own timer (loss detection, PTO, keep-alive — see
    /// `ClientEndpoint::next_wakeup`).
    ///
    /// `core`'s half is armed for the lifetime of the struct (its tail-sweep
    /// and feedback deadlines are always scheduled — see `ClientCore::new`),
    /// so this only returns `None` before `connect` has ever produced a
    /// connection to arm the QUIC half — which cannot happen, because `core`
    /// alone already guarantees `Some`. It is still expressed as a proper
    /// min over two `Option`s, rather than unwrapping `core`'s side and
    /// assuming it's always the smaller one, so nothing here relies on
    /// `core`'s "never `None`" contract holding forever.
    pub fn poll_timeout(&self) -> Option<u64> {
        let core_deadline = self.core.poll_timeout();
        let quic_deadline = self
            .endpoint
            .next_wakeup()
            .map(|t| deadline_us(self.base, t));
        let connect_deadline = self.handshake.deadline_us();
        [core_deadline, quic_deadline, connect_deadline]
            .into_iter()
            .flatten()
            .min()
    }

    /// Fire whichever of `core`'s timer and the QUIC connection's own timer
    /// is actually due at `now_us`, then drain whatever either produced.
    ///
    /// The QUIC side goes through `ClientEndpoint::drive_outgoing`, which
    /// itself only calls `Connection::handle_timeout` when its stored
    /// deadline is `<= now` — the same gating `next_wakeup`/`poll_timeout`
    /// expose above — so it is safe to call unconditionally here rather than
    /// re-checking the deadline first. `core`'s side is checked explicitly
    /// against `ClientCore::poll_timeout` before calling `ClientCore::
    /// on_timeout`, to mirror that same "only when due" contract (though
    /// `on_timeout` re-checks each individual batcher/timer deadline
    /// internally, so calling it a little early would be harmless, not
    /// wrong).
    ///
    /// `ClientCore::on_timeout` returns `Vec<Event>`: the repaint hold's
    /// release at its bound (#478) produces tile events there, and they must
    /// be surfaced rather than discarded. `drain_connection_events` at the end
    /// picks up everything either timer queued onto `core`'s outbox (e.g.
    /// repair-status records) and writes it out over the QUIC
    /// connection / feedback stream.
    pub fn on_timeout(&mut self, now_us: u64) {
        #[cfg(not(target_arch = "wasm32"))]
        self.sync_trace_generations();
        let now = self.instant(now_us);
        self.endpoint.drive_outgoing(now);

        if self
            .core
            .poll_timeout()
            .is_some_and(|deadline| now_us >= deadline)
        {
            for e in self.core.on_timeout(now_us) {
                self.events.push(ClientNetEvent::Core(e));
            }
        }

        self.drain_connection_events(now_us);

        // The server never answered the CONNECT. Nothing else bounds this: a
        // peer that keeps sending packets keeps quinn's idle timer reset.
        //
        // After the drain, so that a quinn `ConnectionLost` raised by the
        // `handle_timeout` above (a wake-up past the idle timeout) has
        // already ended the handshake and is the only report.
        if self
            .handshake
            .deadline_us()
            .is_some_and(|deadline| now_us >= deadline)
        {
            self.handshake.give_up();
            self.events.push(ClientNetEvent::ConnectionLost {
                reason: CONNECT_TIMED_OUT.into(),
            });
            self.endpoint.close(now, 0, b"connect timeout");
            self.connected = false;
        }
    }

    /// Poll `quinn_proto::Event`s off the active connection and translate
    /// the ones this crate currently understands into `ClientNetEvent`s.
    ///
    /// `Connected` kicks off the WebTransport handshake (opens the SETTINGS
    /// and CONNECT streams); `Stream(StreamEvent::Readable)` on the session
    /// stream drives it forward until the CONNECT response decodes.
    /// `DatagramReceived` feeds inbound tile datagrams to `ClientCore`; once
    /// every polled event has been handled, any output `core` queued as a
    /// side effect (ACKs, NACKs, ...) is flushed out as WebTransport
    /// datagrams too — see `flush_core_outbox`.
    fn drain_connection_events(&mut self, now_us: u64) {
        // Computed before borrowing the endpoint's connection: `conn` keeps
        // that borrow for the rest of the drain, so methods taking `&self`
        // cannot be called while writing the return stream.
        let replay_hello = self.replay_hello();
        let Some(conn) = self.endpoint.connection() else {
            return;
        };
        // Set when the handshake says the session is over or never began (a
        // rejection, a FIN or reset on the CONNECT stream, a start failure).
        // Reported as `ConnectionLost`, so the connection must actually end:
        // otherwise the client keeps decoding and acknowledging a session its
        // host has been told is gone, and reports the loss a second time when
        // the connection finally times out.
        let mut end_session: Option<String> = None;
        while let Some(event) = conn.poll() {
            match event {
                quinn_proto::Event::Connected => {
                    self.connected = true;
                    self.events.push(ClientNetEvent::Connected);
                    if let Err(e) = self.handshake.start(conn, &self.config.server_name, now_us) {
                        end_session = Some(e.to_string());
                    }
                }
                quinn_proto::Event::Stream(quinn_proto::StreamEvent::Readable { id }) => {
                    if self.handshake.session_stream() == Some(id) {
                        match self.handshake.on_readable(conn, id) {
                            ConnectOutcome::Pending => {}
                            ConnectOutcome::Accepted { closed } => {
                                self.session_ready = true;
                                self.events.push(ClientNetEvent::SessionReady);
                                if closed {
                                    end_session = Some(SESSION_STREAM_CLOSED.into());
                                }
                            }
                            ConnectOutcome::Rejected(reason) => end_session = Some(reason),
                            ConnectOutcome::Closed => {
                                end_session = Some(SESSION_STREAM_CLOSED.into());
                            }
                            // The server's own code, read from the capsule it
                            // sent before closing; reported as quinn reports
                            // an application close, which is what it was
                            // before the server wrote capsules.
                            ConnectOutcome::ClosedByServer { code, reason } => {
                                end_session = Some(
                                    quinn_proto::ConnectionError::ApplicationClosed(
                                        quinn_proto::ApplicationClose {
                                            error_code: quinn_proto::VarInt::from_u32(code),
                                            reason: Bytes::from(reason.into_bytes()),
                                        },
                                    )
                                    .to_string(),
                                );
                            }
                        }
                    }
                }
                quinn_proto::Event::DatagramReceived => {
                    // Mirrors `WebTransportServer::recv_datagram`'s gate:
                    // before the session is accepted, a datagram cannot be
                    // tile traffic (the real server never sends any that
                    // early either — see `send_datagram`'s own `connected`
                    // check), so leave it queued in quinn-proto rather than
                    // guess at how to interpret it.
                    if !self.session_ready {
                        continue;
                    }
                    while let Some(raw) = conn.datagrams().recv() {
                        self.datagrams_read += 1;
                        let mut slice: &[u8] = &raw;
                        // Strip the quarter-stream-id VarInt prefix (RFC
                        // 9297), the same framing `send_datagram` on the
                        // server side prepends (`webtransport.rs:288-305`).
                        match VarInt::decode(&mut slice) {
                            Ok(_quarter_id) => {
                                for e in self.core.handle_datagram(slice, now_us) {
                                    self.events.push(ClientNetEvent::Core(e));
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = ?e,
                                    "datagram VarInt prefix decode failed"
                                );
                            }
                        }
                    }
                }
                quinn_proto::Event::ConnectionLost { reason } => {
                    self.connected = false;
                    self.handshake.give_up();
                    // quinn's own report supersedes ours, in the same drain.
                    end_session = None;
                    self.events.push(ClientNetEvent::ConnectionLost {
                        reason: reason.to_string(),
                    });
                }
                // Deliberately ignored, listed rather than caught by `_`.
                // `quinn_proto::Event` is not `#[non_exhaustive]`, so naming
                // the variants is possible -- and it means a quinn-proto
                // upgrade that adds an event breaks the build here instead of
                // being silently dropped on the transport's hot path.
                //
                // - `HandshakeDataReady`: session readiness is driven by the
                //   WebTransport CONNECT response, not by this event.
                // - `Stream(_)`: stream readiness is polled directly in the
                //   feedback-stream drain below, not event-driven.
                // - `DatagramsUnblocked`: send capacity is re-checked on the
                //   next poll; there is no queued-send backlog to flush.
                quinn_proto::Event::HandshakeDataReady
                | quinn_proto::Event::Stream(_)
                | quinn_proto::Event::DatagramsUnblocked => {}
            }
        }

        if let Some(reason) = end_session {
            // The reason goes to the peer too, cut to what a CONNECTION_CLOSE
            // should carry.
            let wire = Bytes::copy_from_slice(&reason.as_bytes()[..reason.len().min(64)]);
            self.events.push(ClientNetEvent::ConnectionLost { reason });
            conn.close(
                self.base + Duration::from_micros(now_us),
                quinn_proto::VarInt::from_u32(0),
                wire,
            );
            self.handshake.give_up();
            self.connected = false;
            self.session_ready = false;
        }

        // Flush every `PollOutput` `core` queued as a side effect of the
        // events just processed (ACKs, NACKs, ...) back out over the
        // WebTransport session.
        //
        // Only `PollOutput::Datagram` is handled: it is prepended with the
        // quarter-stream-id VarInt prefix (mirroring `send_datagram` on the
        // server, `webtransport.rs:288-305`) and handed to
        // `conn.datagrams().send(.., false)`. The `false` matters and is
        // not quinn-proto's default: it matches the server's non-dropping
        // behaviour, so a full send buffer surfaces as `Blocked` instead of
        // silently discarding the oldest queued datagram (see
        // `webtransport.rs:294-302` for why silent drop is the wrong choice
        // here — it made server-side loss invisible to the receiver's
        // `loss_rate`).
        //
        // `PollOutput::Stream` (Hello, DecodeError) is
        // held in `pending_stream_out` rather than written immediately: it
        // must still be drained here, because leaving it queued in `core`
        // would block every `Datagram` output behind it in the same
        // `VecDeque`, but the feedback stream this crate writes it to may
        // not be open yet (it opens on `SessionReady`, below). `ClientCore::
        // new` queues the Hello (carrying the client's caps) at
        // construction, so dropping outputs here would lose it before a
        // feedback stream ever exists and the server would never learn what
        // this client supports.
        //
        // This is inlined here (rather than split into a `&mut self`
        // helper method) because `conn` already holds a live borrow of
        // `self.endpoint`'s internals: a helper taking `&mut self` would
        // need to reborrow all of `self`, which conflicts with that.
        // `self.handshake` / `self.core` are disjoint fields from
        // `self.endpoint`, so borrowing them individually alongside the
        // already-borrowed `conn` is fine.
        if self.session_ready {
            if let Some(session_stream) = self.handshake.session_stream() {
                let quarter_id = VarInt::from_u64(u64::from(session_stream) / 4)
                    .expect("stream id / 4 always fits in VarInt");

                while let Some(output) = self.core.poll_transmit(now_us) {
                    match output {
                        PollOutput::Datagram(payload) => {
                            let mut buf = BytesMut::new();
                            quarter_id.encode(&mut buf);
                            buf.extend_from_slice(&payload);
                            if let Err(e) = conn.datagrams().send(Bytes::from(buf), false) {
                                tracing::warn!(error = ?e, "outbound datagram send failed");
                            }
                        }
                        PollOutput::Stream(bytes) => {
                            use ghostframe_protocol::feedback_stream::{
                                HELLO_MSG_TYPE, STATS_SUBSCRIBE_MSG_TYPE, TRACE_SUBSCRIBE_MSG_TYPE,
                            };
                            if bytes.first() == Some(&HELLO_MSG_TYPE)
                                && self.hello_message.is_none()
                            {
                                self.hello_message = Some(bytes.clone());
                            }
                            if matches!(
                                bytes.first(),
                                Some(&STATS_SUBSCRIBE_MSG_TYPE) | Some(&TRACE_SUBSCRIBE_MSG_TYPE)
                            ) {
                                self.pending_return_out
                                    .push_back(PendingMessage { bytes, sent: 0 });
                            } else {
                                self.pending_stream_out.push_back(bytes);
                            }
                        }
                        // The repair status (RECOVERED / CONTENT_REJECTED /
                        // DECLINED) goes out on a second client-opened bidi
                        // stream.
                        PollOutput::RepairStatus(bytes) => {
                            let queued: usize =
                                self.pending_repair_status_out.iter().map(Vec::len).sum();
                            // Dropping an old chunk would corrupt the record
                            // framing; refuse the new one instead.
                            if queued + bytes.len() > MAX_REPAIR_STATUS_QUEUE {
                                self.repair_status_dropped += 1;
                                if !self.repair_status_overflow_warned {
                                    self.repair_status_overflow_warned = true;
                                    tracing::warn!(
                                        "repair-status queue over {MAX_REPAIR_STATUS_QUEUE} bytes; \
                                         dropping new status records"
                                    );
                                }
                            } else {
                                self.pending_repair_status_out.push_back(bytes);
                            }
                        }
                    }
                }
            }

            // Open the feedback stream the first time the session is ready
            // (i.e. once, ever, per connection) so the server has something
            // other than the session stream to route non-session bidi data
            // to (see `feedback_stream`'s doc comment). Opening it here,
            // after the `poll_transmit` drain above, means the very first
            // write on it — on the same call that flips `session_ready` —
            // can already include the Hello that's been waiting in
            // `pending_stream_out` since construction.
            if self.feedback_stream.is_none() {
                match conn.streams().open(Dir::Bi) {
                    Some(sid) => {
                        self.feedback_stream = Some(sid);
                        // The stream kind leads the stream, ahead of the HELLO.
                        self.pending_stream_out
                            .push_front(vec![ghostframe_protocol::stream::STREAM_KIND_FEEDBACK]);
                    }
                    None => tracing::warn!(
                        "stream limit reached opening the feedback stream; \
                         Hello/DecodeError will queue until one frees up"
                    ),
                }
            }
            if let Some(sid) = self.feedback_stream {
                let mut stream = conn.send_stream(sid);
                // A failed stream drops the queue inside the helper.
                let _ = drain_into(&mut self.pending_stream_out, |b| match stream.write(b) {
                    Ok(n) => Ok(n),
                    Err(quinn_proto::WriteError::Blocked) => Err(WriteErrorKind::Blocked),
                    Err(e) => {
                        tracing::warn!(error = ?e, "feedback stream write failed");
                        Err(WriteErrorKind::Failed)
                    }
                });
            }

            // Stats/trace subscriptions and their return half live on their
            // own feedback stream, leaving `feedback_stream` free to carry
            // input across a trace-tail reset.
            if !self.pending_return_out.is_empty() {
                if self.return_stream.is_none() {
                    match conn.streams().open(Dir::Bi) {
                        Some(sid) => {
                            self.return_stream = Some(sid);
                            let has_tag = self.pending_return_out.front().is_some_and(|m| {
                                m.bytes.as_slice()
                                    == [ghostframe_protocol::stream::STREAM_KIND_FEEDBACK]
                            });
                            if !has_tag {
                                self.pending_return_out.push_front(PendingMessage {
                                    bytes: vec![ghostframe_protocol::stream::STREAM_KIND_FEEDBACK],
                                    sent: 0,
                                });
                            }
                            if let Some(hello) = replay_hello
                                && self
                                    .pending_return_out
                                    .get(1)
                                    .is_none_or(|m| m.bytes != hello)
                            {
                                self.pending_return_out.insert(
                                    1,
                                    PendingMessage {
                                        bytes: hello,
                                        sent: 0,
                                    },
                                );
                            }
                        }
                        None if !self.return_open_warned => {
                            self.return_open_warned = true;
                            tracing::warn!(
                                "stream limit reached opening the stats/trace return stream; \
                                 subscriptions will queue until one frees up"
                            );
                        }
                        None => {}
                    }
                }
                if let Some(sid) = self.return_stream {
                    let mut stream = conn.send_stream(sid);
                    let result = drain_messages(&mut self.pending_return_out, |b| {
                        match stream.write(b) {
                            Ok(n) => Ok(n),
                            Err(quinn_proto::WriteError::Blocked) => Err(WriteErrorKind::Blocked),
                            Err(e) => {
                                tracing::warn!(
                                    error = ?e,
                                    "stats/trace return stream write failed; reopening at a message boundary"
                                );
                                Err(WriteErrorKind::Failed)
                            }
                        }
                    });
                    if result == Err(WriteErrorKind::Failed) {
                        self.return_stream = None;
                        reset_message_offsets(&mut self.pending_return_out);
                        queue_active_subscriptions(
                            &mut self.pending_return_out,
                            self.stats_subscribed,
                            #[cfg(not(target_arch = "wasm32"))]
                            self.trace_capture,
                        );
                    }
                }
            }

            // The repair-status stream is opened only when there is
            // something to say, so a client without framing never opens it.
            if !self.pending_repair_status_out.is_empty() {
                if self.repair_status_stream.is_none() {
                    match conn.streams().open(Dir::Bi) {
                        Some(sid) => {
                            self.repair_status_stream = Some(sid);
                            repair_status_tag_new_stream(
                                &mut self.pending_repair_status_out,
                                &mut self.repair_status_tag_owed,
                            );
                        }
                        None if !self.repair_status_open_warned => {
                            self.repair_status_open_warned = true;
                            tracing::warn!(
                                "stream limit reached opening the repair-status stream; \
                                 status records will queue until one frees up"
                            );
                        }
                        None => {}
                    }
                }
                if let Some(sid) = self.repair_status_stream {
                    let mut stream = conn.send_stream(sid);
                    let warned = &mut self.repair_status_write_warned;
                    let drained = drain_into(&mut self.pending_repair_status_out, |b| match stream
                        .write(b)
                    {
                        Ok(n) => Ok(n),
                        Err(quinn_proto::WriteError::Blocked) => Err(WriteErrorKind::Blocked),
                        Err(e) => {
                            if !*warned {
                                *warned = true;
                                tracing::warn!(error = ?e, "repair-status stream write failed");
                            }
                            Err(WriteErrorKind::Failed)
                        }
                    });
                    repair_status_after_drain(
                        drained,
                        &mut self.repair_status_stream,
                        &mut self.repair_status_tag_owed,
                    );
                }
            }
        }

        // `conn`'s borrow of `self.endpoint` ends here (its last use was
        // above): re-borrow to turn whatever `core` just queued via
        // `conn.datagrams().send()` into an actual `Transmit` in
        // `self.endpoint`'s outbound queue. Without this second call, a
        // datagram `core` generates as a *side effect* of handling an
        // inbound one (e.g. an ACK) would sit unsent inside quinn-proto
        // until some unrelated later `handle_udp` happened to call
        // `drive_outgoing` again.
        let now = self.instant(now_us);
        self.endpoint.drive_outgoing(now);
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// quinn-proto's TLS handshake data for the active connection, as the
    /// type-erased value `crypto::Session::handshake_data` returns
    /// (`quinn_proto::crypto::rustls::HandshakeData` for rustls). `None` before
    /// TLS has produced it. Exists so tests can read what was negotiated.
    pub fn tls_handshake_data(&mut self) -> Option<Box<dyn std::any::Any>> {
        self.endpoint
            .connection()?
            .crypto_session()
            .handshake_data()
    }

    /// Pre-FEC loss and FEC recovery counters. See
    /// `ClientCore::wire_loss_stats`. Measurement only.
    pub fn wire_loss_stats(&self) -> ghostframe_client_core::WireLossStats {
        self.core.wire_loss_stats()
    }

    /// `ClientCore::record_skip_counts`: records skipped or refused, as
    /// `(reserved, unknown, malformed)`. Measurement only.
    pub fn record_skip_counts(&self) -> (u64, u64, u64) {
        self.core.record_skip_counts()
    }

    /// Allowlisted core stats counters `(accepted, rejected)` for the
    /// native client's diagnostics snapshot. Cheap; no allocation.
    pub fn stats_counts(&self) -> (u64, u64) {
        let stats = self.core.stats();
        (stats.samples_accepted(), stats.samples_rejected())
    }

    /// `ClientCore::block_stats`. Measurement only.
    pub fn block_stats(&self) -> ghostframe_client_core::fec_rx::BlockStats {
        self.core.block_stats()
    }

    /// `(datagram frames quinn received, datagram frames read by the
    /// application)`; the difference is datagrams quinn's receive buffer
    /// dropped silently. `None` without a connection. Measurement only.
    pub fn datagram_rx_counts(&mut self) -> Option<(u64, u64)> {
        let read = self.datagrams_read;
        let conn = self.endpoint.connection()?;
        Some((conn.stats().frame_rx.datagram, read))
    }

    /// Snapshot of `core`'s per-tile CDF 5/3 coverage state, for diagnostics
    /// (e.g. detecting tiles that have permanently given up refining). See
    /// `ClientCore::cdf53_coverage_summary`.
    pub fn cdf53_coverage_summary(
        &self,
    ) -> ghostframe_client_core::cdf53_coverage::Cdf53CoverageSummary {
        self.core.cdf53_coverage_summary()
    }

    /// The first `limit` tiles still missing at least one present pass, most
    /// stalled first. See `ClientCore::cdf53_incomplete_tiles`.
    pub fn cdf53_incomplete_tiles(&self, limit: usize) -> Vec<(u16, u16, u16, u16, u8)> {
        self.core.cdf53_incomplete_tiles(limit)
    }

    /// Drain and return every event accumulated since the last call. Events
    /// can be produced by a timer expiry inside `drive_outgoing` as well as
    /// by an inbound datagram, so this single drain point (rather than a
    /// return value on `handle_udp`) is the only way callers are guaranteed
    /// not to miss one.
    pub fn take_events(&mut self) -> Vec<ClientNetEvent> {
        std::mem::take(&mut self.events)
    }

    /// Close the connection with an application error and queue the
    /// CONNECTION_CLOSE for `poll_transmit`. The caller must send what
    /// `poll_transmit` yields before dropping the socket, or the server only
    /// learns of the departure at its idle timeout.
    pub fn close(&mut self, code: u32, reason: &'static [u8], now_us: u64) {
        let now = self.instant(now_us);
        self.endpoint.close(now, code, reason);
        self.handshake.give_up();
        self.connected = false;
        self.session_ready = false;
    }

    pub fn poll_transmit(&mut self) -> Option<UdpOut> {
        let (transmit, bytes) = self.endpoint.pop_outbound()?;
        Some(UdpOut {
            payload: bytes,
            destination: transmit.destination,
        })
    }

    pub fn server_name(&self) -> &str {
        &self.config.server_name
    }

    /// Queue a raw payload (e.g. an encoded input event) onto the
    /// bidirectional feedback stream and flush immediately.
    ///
    /// `pending_stream_out` already carries the input-bearing
    /// `PollOutput::Stream` messages (Hello, DecodeError, ...) -- see its
    /// doc comment -- and is generic over `Vec<u8>` rather than typed to
    /// `core`'s output, so queuing an independently-encoded input event onto
    /// it needs no new plumbing.
    /// The server's `INPUT_MSG_TYPE = 0x03` routing
    /// (`ghostframe-lib/src/transport/input_inject.rs`) expects exactly
    /// this stream.
    ///
    /// Unlike the writes `drain_connection_events` performs as a side
    /// effect of an incoming datagram or a timer firing, an input event has
    /// no such trigger of its own -- the embedder calls this directly, so
    /// it must drive the flush itself rather than only queuing and waiting
    /// for the next unrelated event. Calling the same
    /// `drain_connection_events` used everywhere else keeps this the only
    /// place that writes to `pending_stream_out` and flushes it.
    ///
    /// Dropped before `SessionReady`. Input cannot wait in
    /// `pending_stream_out` the way a `Hello` waits in `core`'s outbox: it
    /// would be queued first and so written ahead of the `Hello` when the
    /// session opens, and the server discards whatever follows a non-Hello
    /// message from a session that is not live yet -- the `Hello` with it,
    /// leaving a black window until the HELLO deadline closes the
    /// connection. Input from before the session exists has nowhere to go
    /// anyway: the server would refuse it for the same reason.
    pub fn send_input(&mut self, bytes: Vec<u8>, now_us: u64) {
        if !self.session_ready {
            tracing::debug!(
                len = bytes.len(),
                "input before the session is ready; dropped"
            );
            return;
        }
        self.pending_stream_out.push_back(bytes);
        self.drain_connection_events(now_us);
    }

    /// Bytes the server has written on the stats/trace return stream since
    /// the last call (empty before the stream exists or when nothing
    /// arrived). Nothing calls this unless the embedder asks: the stats
    /// stream (`ghostframe_protocol::stats`) is opt-in, and a client that
    /// never subscribes never has anything to read.
    ///
    /// Reading returns flow-control credit to the server, so the call also
    /// flushes the update.
    pub fn read_feedback_return(&mut self, now_us: u64) -> Vec<u8> {
        let primary = self.feedback_stream;
        let return_stream = self.return_stream;
        if primary.is_none() && return_stream.is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut reset = false;
        if let Some(conn) = self.endpoint.connection() {
            // A base server may answer a subscription on whichever feedback
            // stream was last read (see `docs/wire-protocol.md` section 8).
            // Drain the primary return half for that compatibility, but never
            // reset its input-bearing send half if it ends.
            if let Some(sid) = primary {
                let _ = read_return_half(conn, sid, &mut out);
            }
            if let Some(sid) = return_stream
                && read_return_half(conn, sid, &mut out)
            {
                reset = true;
                // The dedicated return stream carries only subscription
                // control; reset its send half so the server drops any
                // partial control-frame parser state.
                let _ = conn
                    .send_stream(sid)
                    .reset(quinn_proto::VarInt::from_u32(0));
            }
        }
        let now = self.instant(now_us);
        self.endpoint.drive_outgoing(now);
        if reset {
            self.recover_feedback_return(now_us);
            Vec::new()
        } else {
            out
        }
    }

    /// The HELLO queued at the head of a return stream (after its tag). It
    /// preserves the original input-echo capability but drops `CAP_H264`
    /// once the sticky `NoDecoder` fallback has fired, so opening diagnostics
    /// cannot re-enable a codec the client already reported it cannot decode.
    fn replay_hello(&self) -> Option<Vec<u8>> {
        use ghostframe_protocol::feedback_stream::{HELLO_MSG_TYPE, HelloMsg};
        let stored = self.hello_message.as_ref()?;
        let mut hello = stored.clone();
        if self.core.no_decoder_fallback()
            && hello.first() == Some(&HELLO_MSG_TYPE)
            && hello.len() >= 3
            && let Ok(mut message) = HelloMsg::decode_body(&hello[3..])
        {
            message.caps.supports_h264 = false;
            hello.clear();
            message.encode(&mut hello);
        }
        Some(hello)
    }

    fn queue_active_subscriptions(&mut self) {
        queue_active_subscriptions(
            &mut self.pending_return_out,
            self.stats_subscribed,
            #[cfg(not(target_arch = "wasm32"))]
            self.trace_capture,
        );
    }

    fn recover_feedback_return(&mut self, now_us: u64) {
        self.return_stream = None;
        reset_message_offsets(&mut self.pending_return_out);
        self.core.reset_server_stream_parser();
        self.queue_active_subscriptions();
        self.drain_connection_events(now_us);
        let now = self.instant(now_us);
        self.endpoint.drive_outgoing(now);
    }

    /// Ask the server to start (`true`) or stop (`false`) sending ordinary
    /// stats samples. The desired state is remembered so a replacement
    /// feedback stream after a server reset is automatically re-subscribed.
    /// Subscriptions travel on the dedicated return stream, so a trace-tail
    /// reset never affects `feedback_stream` and its queued input.
    pub fn set_stats_subscribed(&mut self, on: bool, now_us: u64) {
        self.stats_subscribed = on;
        self.core.set_stats_subscribed(on);
        self.drain_connection_events(now_us);
    }

    /// Enable or disable detailed diagnostics trace capture in the core:
    /// queues the capability-gated `TRACE_SUBSCRIBE` toggle (native only) and
    /// starts/stops accepting server trace records. Off clears them.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_trace_capture(&mut self, on: bool, now_us: u64) {
        self.trace_capture = on;
        self.core.set_trace_capture(on);
        self.sync_trace_generations();
        self.drain_connection_events(now_us);
    }

    /// Point the core's trace generations at the shared diagnostics epochs.
    /// Called once when a native session's shared diagnostics state is wired
    /// to this client.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_trace_epoch_sources(&mut self, client: Arc<AtomicU64>, server: Arc<AtomicU64>) {
        self.client_trace_epoch = Some(client);
        self.server_trace_epoch = Some(server);
        self.sync_trace_generations();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sync_trace_generations(&mut self) {
        if !self.core.is_trace_capturing() {
            return;
        }
        let (Some(client), Some(server)) = (
            self.client_trace_epoch.as_ref(),
            self.server_trace_epoch.as_ref(),
        ) else {
            return;
        };
        let client = client.load(Ordering::Acquire);
        let server = server.load(Ordering::Acquire);
        self.core.set_trace_mark_generation(client);
        self.core.set_server_trace_generation(server);
    }

    /// Server trace entries received for this session, oldest first (native
    /// only; bounded by the core ring).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn server_trace_records(&self) -> &[ghostframe_client_core::trace::ServerTraceEntry] {
        self.core.server_trace_records()
    }

    /// Client stage marks recorded by the core (native only; bounded by the
    /// core's per-frame mark table).
    pub fn trace_marks(&self) -> &ghostframe_client_core::trace::FrameTraceMarks {
        self.core.trace_marks()
    }

    /// Apply one platform/renderer stage mark to the core when capture is on.
    pub fn apply_trace_phase(
        &mut self,
        phase: ghostframe_client_core::trace::TracePhase,
        at_us: u64,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.core.is_trace_capturing() {
            self.sync_trace_generations();
        }
        self.core.apply_trace_phase(phase, at_us);
    }

    /// Align the core's client mark table with a shared capture epoch.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_trace_mark_generation(&mut self, generation: u64) {
        self.core.set_trace_mark_generation(generation);
    }

    /// Align the core's server trace ring with a shared capture epoch.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_server_trace_generation(&mut self, generation: u64) {
        self.core.set_server_trace_generation(generation);
    }

    /// Drop only the core's server trace records without changing capture.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_server_trace_records(&mut self) {
        self.core.clear_server_trace_records();
    }

    /// Feed bytes read from the feedback stream's return half into the
    /// core's server-stream parser (stats samples / trace records). Native
    /// only: the wasm app calls the core parser directly.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn handle_server_stream(&mut self, bytes: &[u8], now_us: u64) {
        if self.core.is_trace_capturing() {
            self.sync_trace_generations();
        }
        self.core.handle_server_stream(bytes, now_us);
    }

    /// Ask the server for a fresh IDR (feedback stream 0x09); see
    /// `ClientCore::request_reset`. Queued in the core's outbox like
    /// `request_display_mode`, so it waits there until the session is ready.
    pub fn request_reset(
        &mut self,
        reason: ghostframe_client_core::ResetReason,
        frame_seq: u32,
        now_us: u64,
    ) {
        self.core.request_reset(reason, frame_seq);
        self.drain_connection_events(now_us);
    }

    /// Report what the decoder did with an H.264 access unit; see
    /// `ClientCore::h264_result`. The frame ack (0x05) and any IDR request
    /// it implies go out now.
    pub fn h264_result(
        &mut self,
        frame_seq: u32,
        outcome: ghostframe_client_core::H264Outcome,
        now_us: u64,
    ) {
        self.core.h264_result(frame_seq, outcome, now_us);
        // Logged once per run, as it crosses the threshold: a decoder that
        // delays its output answers every frame not-output while the stream
        // plays, and every frame is then reported refused.
        let (total, streak) = self.core.h264_not_output_stats();
        if streak == NOT_OUTPUT_WARN_STREAK {
            tracing::warn!(
                frame_seq,
                total,
                streak,
                "the decoder has returned no picture for {NOT_OUTPUT_WARN_STREAK} access \
                 units in a row: output delay? every one is reported refused in the frame ack"
            );
        }
        self.drain_connection_events(now_us);
    }

    /// Tell the server this client wants `width`x`height`.
    ///
    /// Unlike [`Self::send_input`], the encoded message is not pushed onto
    /// `pending_stream_out` directly: `ClientCore::request_display_mode`
    /// queues it in `core`'s own outbox (the same `VecDeque` `DisplayInfo`
    /// and `Hello` go through), so draining `core.poll_transmit` -- which
    /// `drain_connection_events` already does -- is what actually moves it
    /// onto the wire. A no-op before `SessionReady` for the same reason
    /// `send_input` is: the message just waits in the outbox.
    pub fn request_display_mode(&mut self, width: u16, height: u16, now_us: u64) {
        self.core.request_display_mode(width, height);
        self.drain_connection_events(now_us);
    }
}

/// Consecutive not-output frames after which `ClientNet::h264_result` warns.
const NOT_OUTPUT_WARN_STREAK: u64 = 30;

/// A quinn deadline as microseconds since `base`, rounded **up**.
///
/// The embedder's clock is whole microseconds; quinn's is not. Its timers
/// come out of RTT and pacing arithmetic on `Duration`s and carry
/// nanoseconds. Truncating reports a deadline up to a microsecond early,
/// and the embedder cannot recover from that: it calls `on_timeout` at the
/// instant it was given, `drive_outgoing` compares the real deadline
/// against that instant, finds it still a few hundred nanoseconds away and
/// does nothing, and `poll_timeout` reports the same microsecond again. A
/// driver that sleeps until `poll_timeout` then never sleeps, because the
/// deadline it is shown is never in the future.
///
/// Seen as the browserless harness failing a scene with "no virtual-time
/// progress for 5000 consecutive iterations": every one of those iterations
/// was `on_timeout` at `t = 5_672_000` against a quinn deadline that printed
/// as `5_672_000` and was not. It needs the virtual clock to be sitting
/// within a microsecond below the deadline, so it was rare until a change
/// to the server's retransmission pacing made it one run in three.
///
/// Rounding up costs at most a microsecond of lateness and makes the
/// contract hold: `on_timeout` at the returned time is at or after the
/// deadline.
fn deadline_us(base: Instant, deadline: Instant) -> u64 {
    let since = deadline.saturating_duration_since(base);
    let us = since.as_micros() as u64;
    if since.subsec_nanos().is_multiple_of(1_000) {
        us
    } else {
        us + 1
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn a_whole_microsecond_deadline_is_reported_exactly() {
        let base = Instant::now();
        assert_eq!(
            deadline_us(base, base + Duration::from_micros(5_672_000)),
            5_672_000
        );
        assert_eq!(deadline_us(base, base), 0);
    }

    #[test]
    fn a_deadline_before_base_is_zero_not_a_wrap() {
        let base = Instant::now() + Duration::from_secs(1);
        assert_eq!(deadline_us(base, base - Duration::from_millis(5)), 0);
    }

    /// The stall, at the unit level: the deadline is 400 ns past a
    /// microsecond boundary. Reported as that boundary, firing at the
    /// reported time fires nothing.
    #[test]
    fn a_sub_microsecond_deadline_rounds_up_so_firing_at_it_is_not_early() {
        let base = Instant::now();
        let deadline = base + Duration::from_micros(5_672_000) + Duration::from_nanos(400);
        let reported = deadline_us(base, deadline);
        assert_eq!(reported, 5_672_001);
        assert!(
            base + Duration::from_micros(reported) >= deadline,
            "an embedder that calls on_timeout at the reported time must \
             find the timer due"
        );
    }

    #[test]
    fn firing_at_the_reported_time_is_never_early() {
        let base = Instant::now();
        for ns in [
            1u64,
            999,
            1_000,
            1_001,
            33_333_333,
            5_672_000_001,
            9_999_999_999,
        ] {
            let deadline = base + Duration::from_nanos(ns);
            let reported = deadline_us(base, deadline);
            assert!(
                base + Duration::from_micros(reported) >= deadline,
                "ns={ns}"
            );
            assert!(
                base + Duration::from_micros(reported) < deadline + Duration::from_micros(1),
                "ns={ns}: and never more than a microsecond late"
            );
        }
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    #[test]
    fn partial_and_blocked_writes_preserve_every_byte_in_order() {
        let original: Vec<Vec<u8>> = vec![
            (0u8..10).collect(),
            (10..14).collect(),
            vec![],
            (14..30).collect(),
        ];
        let expect: Vec<u8> = original.iter().flatten().copied().collect();
        let mut q: VecDeque<Vec<u8>> = original.into();
        let mut got = Vec::new();
        let mut calls = 0;
        let mut rounds = 0;
        while !q.is_empty() {
            rounds += 1;
            assert!(rounds < 100, "no progress");
            let mut budget = 3usize; // accepts 3 bytes, then Blocked
            let _ = drain_into(&mut q, |b| {
                calls += 1;
                if budget == 0 {
                    return Err(WriteErrorKind::Blocked);
                }
                let n = b.len().min(budget);
                budget -= n;
                got.extend_from_slice(&b[..n]);
                Ok(n)
            });
        }
        assert_eq!(got, expect);
        assert!(rounds > 3 && calls > rounds, "partial path was exercised");
    }

    /// A failed repair-status write drops the stream; the next stream opened
    /// starts with the tag, ahead of the records queued after the failure.
    #[test]
    fn a_failed_repair_status_stream_is_reopened_with_its_tag() {
        use ghostframe_protocol::stream::STREAM_KIND_REPAIR_STATUS as TAG;
        let mut stream = Some(StreamId::new(quinn_proto::Side::Client, Dir::Bi, 0));
        let mut owed = false;
        let mut q: VecDeque<Vec<u8>> = vec![vec![TAG, 1, 2]].into();
        let r = drain_into(&mut q, |_| Err(WriteErrorKind::Failed));
        repair_status_after_drain(r, &mut stream, &mut owed);
        assert!(stream.is_none() && owed && q.is_empty());
        // Records queued later, then the next need opens a stream.
        q.push_back(vec![3, 4]);
        repair_status_tag_new_stream(&mut q, &mut owed);
        assert!(!owed);
        let mut got = Vec::new();
        let r = drain_into(&mut q, |b| {
            got.extend_from_slice(b);
            Ok(b.len())
        });
        assert_eq!(r, Ok(()));
        assert_eq!(got, vec![TAG, 3, 4]);
        // A healthy drain neither drops the stream nor owes a tag.
        let mut stream = Some(StreamId::new(quinn_proto::Side::Client, Dir::Bi, 1));
        repair_status_after_drain(Ok(()), &mut stream, &mut owed);
        repair_status_after_drain(Err(WriteErrorKind::Blocked), &mut stream, &mut owed);
        assert!(stream.is_some() && !owed);
    }

    #[test]
    fn restarting_a_partial_return_message_replays_from_its_header() {
        let mut q: VecDeque<PendingMessage> = VecDeque::from([
            PendingMessage {
                bytes: vec![0x07, 1, 0, 1],
                sent: 0,
            },
            PendingMessage {
                bytes: vec![0x08, 1, 0, 1],
                sent: 0,
            },
        ]);
        let mut old_stream = Vec::new();
        let result = drain_messages(&mut q, |bytes| {
            let n = bytes.len().min(2);
            old_stream.extend_from_slice(&bytes[..n]);
            Ok(n)
        });
        assert_eq!(result, Ok(()));
        assert_eq!(
            q.front().map(|m| m.sent),
            Some(2),
            "the old stream stopped mid-message"
        );

        // The replacement stream starts over at the message header, not at
        // the old stream's unwritten suffix.
        reset_message_offsets(&mut q);
        let mut replacement = Vec::new();
        let result = drain_messages(&mut q, |bytes| {
            replacement.extend_from_slice(bytes);
            Ok(bytes.len())
        });
        assert_eq!(result, Ok(()));
        assert!(q.is_empty());
        assert_eq!(old_stream, vec![0x07, 1]);
        assert_eq!(replacement, vec![0x07, 1, 0, 1, 0x08, 1, 0, 1]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn queued_subscriptions_are_deduped_and_latest_state_appended() {
        let mut q: VecDeque<PendingMessage> = VecDeque::new();
        queue_active_subscriptions(&mut q, true, true);
        assert_eq!(q.len(), 2, "stats on and trace on queued");
        queue_active_subscriptions(&mut q, true, true);
        assert_eq!(
            q.len(),
            2,
            "identical latest subscriptions are not duplicated"
        );
        queue_active_subscriptions(&mut q, false, true);
        assert_eq!(q.len(), 3, "changed stats state is appended");
        let stats: Vec<&[u8]> = q
            .iter()
            .map(|m| m.bytes.as_slice())
            .filter(|b| b.first() == Some(&0x07))
            .collect();
        assert_eq!(stats, vec![&[0x07, 1, 0, 1][..], &[0x07, 1, 0, 0][..]]);
    }

    #[test]
    fn failure_drops_the_queue() {
        let mut q: VecDeque<Vec<u8>> = vec![vec![1], vec![2]].into();
        assert_eq!(
            drain_into(&mut q, |_| Err(WriteErrorKind::Failed)),
            Err(WriteErrorKind::Failed)
        );
        assert!(q.is_empty());
    }
}
