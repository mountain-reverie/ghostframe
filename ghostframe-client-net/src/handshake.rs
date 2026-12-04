// SPDX-License-Identifier: MIT OR Apache-2.0
//! HTTP/3 SETTINGS + WebTransport CONNECT handshake, driven from the client
//! side.
//!
//! Mirrors the client half of what `ghostframe_lib::transport::webtransport::
//! WebTransportServer` does on the server side: open a uni control stream and
//! write SETTINGS (`enable_webtransport`), open a bidi stream and write the
//! CONNECT request, then read the response back off that same bidi stream.
//!
//! The response is an HTTP/3 HEADERS frame that can arrive split across
//! several QUIC STREAM frames (and therefore several `handle_udp` calls), so
//! [`WebTransportHandshake::on_readable`] accumulates bytes across calls and
//! only reports "not yet" (`ConnectError::UnexpectedEnd`) rather than
//! treating a short read as failure -- see its doc comment for why that
//! matters.

use bytes::BytesMut;
use quinn_proto::{Connection, Dir, StreamId};
use url::Url;
use web_transport_proto::{ConnectError, ConnectRequest, ConnectResponse, Settings};

use crate::event::ClientNetError;

/// Most bytes of CONNECT response the client will buffer. A real response is a
/// few dozen bytes (a HEADERS frame carrying `:status`); a peer that streams
/// header bytes without ever completing the frame must not grow the buffer
/// without bound, and reading returns flow-control credit to quinn, so it
/// could otherwise go on for ever.
pub(crate) const MAX_CONNECT_RESPONSE_BYTES: usize = 16 * 1024;

/// How long the server has to answer the CONNECT, from the moment the QUIC
/// connection is up. quinn's idle timeout is reset by every packet, so a peer
/// that trickles bytes would otherwise hold the client in `Pending` for ever.
pub const CONNECT_TIMEOUT_US: u64 = 10_000_000;

/// How many more bytes of response may be buffered: one past the cap, which
/// is enough to see it exceeded and never more.
/// Most bytes of the server's close notice kept once the session is
/// established: an HTTP/3 DATA frame holding one CLOSE_WEBTRANSPORT_SESSION
/// capsule (a 4-byte code and a reason of at most 1024 bytes, plus a few bytes
/// of headers). Anything past it is read and dropped.
const MAX_CLOSE_NOTICE_BYTES: usize = 2048;

fn notice_room_for(buffered: usize) -> usize {
    MAX_CLOSE_NOTICE_BYTES.saturating_sub(buffered)
}

/// The code and reason of a CLOSE_WEBTRANSPORT_SESSION capsule in an HTTP/3
/// DATA frame at the start of `bytes`, if that is what they are.
fn close_notice(bytes: &[u8]) -> Option<(u32, String)> {
    let mut buf = bytes;
    let (frame, mut payload) = web_transport_proto::Frame::read(&mut buf).ok()?;
    if frame != web_transport_proto::Frame::DATA {
        return None;
    }
    match web_transport_proto::Capsule::decode(&mut payload).ok()? {
        web_transport_proto::Capsule::CloseWebTransportSession { code, reason } => {
            Some((code, reason))
        }
        web_transport_proto::Capsule::Grease { .. }
        | web_transport_proto::Capsule::Unknown { .. } => None,
    }
}

fn room_for(buffered: usize) -> usize {
    (MAX_CONNECT_RESPONSE_BYTES + 1).saturating_sub(buffered)
}

/// Result of attempting to advance the handshake by reading the session
/// stream.
#[derive(Debug)]
pub(crate) enum ConnectOutcome {
    /// Not enough bytes yet to decode a full `ConnectResponse`; call again
    /// once more data has arrived.
    Pending,
    /// The server accepted the session (status 200). `closed`: the stream
    /// also ended in the same read, so the session is already over.
    Accepted { closed: bool },
    /// The server rejected the session, or the response could not be
    /// decoded at all, or answered at unreasonable length or not at all.
    Rejected(String),
    /// The server finished or reset the CONNECT stream after accepting the
    /// session. Under the WebTransport draft that ends the session.
    Closed,
    /// The same, after a CLOSE_WEBTRANSPORT_SESSION capsule: the code and
    /// reason the server closed with. A browser reads exactly this; a server
    /// that sends it closes the QUIC connection a moment later, so this is the
    /// first the client hears of the code.
    ClosedByServer { code: u32, reason: String },
}

/// Where the handshake is. An outcome is reported on the way out of
/// `Waiting` and never again: reporting `Accepted` twice would raise a second
/// `Connected` in the embedder, and the response bytes are not kept past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// `start` has not run.
    Idle,
    /// CONNECT sent, no outcome yet; the server must answer by `deadline_us`.
    Waiting { deadline_us: u64 },
    /// Accepted. Anything the server still writes on the stream is read and
    /// dropped, except a FIN, which ends the session.
    Established,
    /// Rejected, closed, timed out or abandoned. Reads are drained and
    /// dropped.
    Finished,
}

/// Sans-IO WebTransport CONNECT handshake, client side.
///
/// Owns no QUIC state of its own beyond the stream ids it opened; every
/// method takes the `&mut Connection` to act on, mirroring
/// `WebTransportServer`'s shape.
pub(crate) struct WebTransportHandshake {
    /// Stream id of the bidi stream carrying the CONNECT request/response.
    /// `None` until `start` has run. Task 8 reads this back out (via
    /// `ClientNet`) to compute the datagram quarter-id prefix.
    session_stream: Option<StreamId>,
    /// Bytes received so far on `session_stream`, accumulated across
    /// possibly-partial reads until `ConnectResponse::decode` succeeds.
    response_buf: BytesMut,
    state: State,
}

impl WebTransportHandshake {
    pub(crate) fn new() -> Self {
        Self {
            session_stream: None,
            response_buf: BytesMut::new(),
            state: State::Idle,
        }
    }

    /// When the CONNECT times out, while it is still waiting for an answer.
    pub(crate) fn deadline_us(&self) -> Option<u64> {
        match self.state {
            State::Waiting { deadline_us } => Some(deadline_us),
            State::Idle | State::Established | State::Finished => None,
        }
    }

    /// The CONNECT got no answer in time (or the connection is gone): stop
    /// waiting, keep nothing.
    pub(crate) fn give_up(&mut self) {
        self.state = State::Finished;
        self.response_buf = BytesMut::new();
    }

    pub(crate) fn session_stream(&self) -> Option<StreamId> {
        self.session_stream
    }

    /// Open the uni SETTINGS stream and the bidi CONNECT stream. Call once,
    /// right after `quinn_proto::Event::Connected` fires.
    pub(crate) fn start(
        &mut self,
        conn: &mut Connection,
        server_name: &str,
        now_us: u64,
    ) -> Result<(), ClientNetError> {
        // Uni stream: `Settings::encode` writes the stream-type varint
        // (0x00, `StreamUni::CONTROL`) itself before the SETTINGS frame, so
        // there is nothing extra to prepend here.
        let uni_sid = conn
            .streams()
            .open(Dir::Uni)
            .ok_or_else(|| ClientNetError::Handshake("stream limit reached (uni)".into()))?;
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut settings_buf = BytesMut::new();
        settings.encode(&mut settings_buf);
        conn.send_stream(uni_sid)
            .write(&settings_buf)
            .map_err(|e| ClientNetError::Handshake(format!("write SETTINGS: {e}")))?;

        // Bidi stream: the WebTransport CONNECT request.
        let bidi_sid = conn
            .streams()
            .open(Dir::Bi)
            .ok_or_else(|| ClientNetError::Handshake("stream limit reached (bidi)".into()))?;
        let url = Url::parse(&format!(
            "https://{server_name}/.well-known/webtransport?{}",
            ghostframe_protocol::epoch_query()
        ))
        .map_err(|e| ClientNetError::Handshake(format!("CONNECT url: {e}")))?;
        let connect = ConnectRequest::new(url);
        let mut connect_buf = BytesMut::new();
        connect
            .encode(&mut connect_buf)
            .map_err(|e| ClientNetError::Handshake(format!("encode CONNECT: {e}")))?;
        conn.send_stream(bidi_sid)
            .write(&connect_buf)
            .map_err(|e| ClientNetError::Handshake(format!("write CONNECT: {e}")))?;

        self.session_stream = Some(bidi_sid);
        self.state = State::Waiting {
            deadline_us: now_us.saturating_add(CONNECT_TIMEOUT_US),
        };
        Ok(())
    }

    /// Called when quinn-proto reports `StreamEvent::Readable` for `sid`.
    /// The caller must only invoke this once it has confirmed
    /// `sid == session_stream` (mirrors `ClientNet::drain_connection_events`,
    /// which does that check before calling in).
    ///
    /// Drains whatever bytes are currently available on the stream, appends
    /// them to the running buffer, and retries `ConnectResponse::decode`.
    /// `ConnectError::UnexpectedEnd` means the HEADERS frame is still
    /// incomplete -- treated as "not yet", not as an error. A QUIC STREAM
    /// frame boundary has nothing to do with an HTTP/3 frame boundary, so a
    /// single read handing us only part of the response is the common case,
    /// not an edge case: it happens whenever the underlying UDP path
    /// fragments or reorders delivery of the packets carrying this stream's
    /// data (exactly what the netsim used by later tasks does on purpose).
    /// Deciding "not yet" only on `UnexpectedEnd` -- and treating every
    /// other decode error as a real rejection -- means a response that
    /// trickles in one byte at a time still completes the handshake.
    pub(crate) fn on_readable(&mut self, conn: &mut Connection, sid: StreamId) -> ConnectOutcome {
        // Keep at most one byte past the cap while waiting (enough to see it
        // exceeded) and nothing otherwise; the rest is read and dropped so
        // the flow-control credit still goes back.
        let keep = match self.state {
            State::Waiting { .. } => room_for(self.response_buf.len()),
            State::Established => notice_room_for(self.response_buf.len()),
            State::Idle | State::Finished => 0,
        };
        match drain_stream(conn, sid, keep) {
            Ok((bytes, fin)) => self.feed(&bytes, fin),
            Err(e) => self.on_read_error(&e),
        }
    }

    /// The read itself failed (the peer reset the stream, say). What that
    /// means depends on where the handshake is: no answer yet is a failed
    /// handshake, an accepted session ends, and one already over stays over,
    /// reported once.
    pub(crate) fn on_read_error(&mut self, error: &str) -> ConnectOutcome {
        match self.state {
            State::Waiting { .. } => {
                self.give_up();
                ConnectOutcome::Rejected(format!("stream read: {error}"))
            }
            State::Established => {
                self.give_up();
                ConnectOutcome::Closed
            }
            State::Idle | State::Finished => ConnectOutcome::Pending,
        }
    }

    /// Advance the handshake with bytes read off the session stream (`fin`:
    /// the stream ended with them). Split out from `on_readable` so every
    /// transition is testable without a live `quinn_proto::Connection`.
    pub(crate) fn feed(&mut self, bytes: &[u8], fin: bool) -> ConnectOutcome {
        match self.state {
            // Not started: nothing to attribute these bytes to.
            State::Idle => ConnectOutcome::Pending,
            State::Finished => ConnectOutcome::Pending,
            State::Established => {
                let room = notice_room_for(self.response_buf.len());
                self.response_buf
                    .extend_from_slice(&bytes[..bytes.len().min(room)]);
                if fin {
                    self.state = State::Finished;
                    let notice = close_notice(&self.response_buf);
                    self.response_buf = BytesMut::new();
                    match notice {
                        Some((code, reason)) => ConnectOutcome::ClosedByServer { code, reason },
                        None => ConnectOutcome::Closed,
                    }
                } else {
                    ConnectOutcome::Pending
                }
            }
            State::Waiting { .. } => {
                let room = room_for(self.response_buf.len());
                self.response_buf
                    .extend_from_slice(&bytes[..bytes.len().min(room)]);
                if self.response_buf.len() > MAX_CONNECT_RESPONSE_BYTES {
                    self.give_up();
                    return ConnectOutcome::Rejected(format!(
                        "CONNECT response exceeds {} KiB",
                        MAX_CONNECT_RESPONSE_BYTES / 1024
                    ));
                }
                let outcome = self.try_decode_response();
                match &outcome {
                    ConnectOutcome::Pending if fin => {
                        // The server ended the stream with the response
                        // incomplete: it will never complete.
                        self.give_up();
                        ConnectOutcome::Rejected("CONNECT stream closed before a response".into())
                    }
                    ConnectOutcome::Pending => outcome,
                    ConnectOutcome::Accepted { .. } => {
                        // Over already if the FIN came with the response.
                        self.state = if fin {
                            State::Finished
                        } else {
                            State::Established
                        };
                        self.response_buf = BytesMut::new();
                        ConnectOutcome::Accepted { closed: fin }
                    }
                    ConnectOutcome::Rejected(_)
                    | ConnectOutcome::Closed
                    | ConnectOutcome::ClosedByServer { .. } => {
                        self.give_up();
                        outcome
                    }
                }
            }
        }
    }

    /// Attempt to decode a `ConnectResponse` from whatever has accumulated so
    /// far. Split out from `on_readable` so the fragmentation behaviour is
    /// testable without fabricating a live `quinn_proto::Connection` — see
    /// `response_split_across_arbitrary_chunks_still_decodes`.
    pub(crate) fn try_decode_response(&mut self) -> ConnectOutcome {
        let mut slice: &[u8] = &self.response_buf;
        match ConnectResponse::decode(&mut slice) {
            Ok(resp) => {
                // Compare the numeric code directly rather than importing
                // `http::StatusCode` ourselves: `web-transport-proto`
                // already depends on `http` (and re-exports it), but this
                // crate has no other use for it, so pulling in the whole
                // crate just to spell `StatusCode::OK` isn't worth it.
                if resp.status.as_u16() == 200 {
                    ConnectOutcome::Accepted { closed: false }
                } else {
                    ConnectOutcome::Rejected(format!(
                        "CONNECT rejected: status {}",
                        resp.status.as_u16()
                    ))
                }
            }
            Err(ConnectError::UnexpectedEnd) => ConnectOutcome::Pending,
            Err(e) => ConnectOutcome::Rejected(format!("CONNECT response decode: {e}")),
        }
    }
}

/// Drain all currently available bytes from a recv stream, keeping at most
/// `keep` of them, and say whether the stream ended (FIN).
///
/// Everything is read, kept or not: reading is what returns flow-control
/// credit, and a stream left unread would stall the connection. Returns an
/// empty `Vec` if there is no data yet (not an error). Same shape as the
/// private `drain_stream` in `ghostframe_lib::transport::webtransport` (that
/// one isn't reachable from here: it's a free function, not part of the
/// crate's public surface).
fn drain_stream(
    conn: &mut Connection,
    sid: StreamId,
    keep: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut out = Vec::new();
    let mut fin = false;
    let mut recv = conn.recv_stream(sid);
    let mut chunks = recv
        .read(true)
        .map_err(|e| format!("readable error: {e:?}"))?;
    loop {
        match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => {
                let room = keep.saturating_sub(out.len());
                out.extend_from_slice(&chunk.bytes[..chunk.bytes.len().min(room)]);
            }
            Ok(None) => {
                fin = true; // FIN reached
                break;
            }
            Err(quinn_proto::ReadError::Blocked) => break, // no more data yet
            Err(e) => {
                let _ = chunks.finalize();
                return Err(format!("read error: {e:?}"));
            }
        }
    }
    let _ = chunks.finalize();
    Ok((out, fin))
}

#[cfg(test)]
mod tests {
    use super::*;
    use web_transport_proto::ConnectResponse;

    /// The response must survive arriving in arbitrarily small pieces.
    ///
    /// A QUIC STREAM frame boundary has nothing to do with an HTTP/3 frame
    /// boundary, so a single read handing over only part of the response is
    /// the normal case once the netsim starts fragmenting and delaying
    /// delivery on purpose. Feeding the encoded bytes one at a time is the
    /// worst case: every prefix but the last must report `Pending`, and the
    /// final byte must flip it to `Accepted`.
    #[test]
    fn response_split_across_arbitrary_chunks_still_decodes() {
        let mut encoded = BytesMut::new();
        ConnectResponse::OK.encode(&mut encoded).expect("encode");
        assert!(
            encoded.len() > 1,
            "a one-byte response would not test anything"
        );

        let mut hs = WebTransportHandshake::new();
        for (i, byte) in encoded.iter().enumerate() {
            hs.response_buf.extend_from_slice(&[*byte]);
            let outcome = hs.try_decode_response();
            if i + 1 < encoded.len() {
                assert!(
                    matches!(outcome, ConnectOutcome::Pending),
                    "byte {} of {}: a partial response must be Pending, got {:?}",
                    i + 1,
                    encoded.len(),
                    outcome
                );
            } else {
                assert!(
                    matches!(outcome, ConnectOutcome::Accepted { .. }),
                    "the final byte must complete the handshake, got {outcome:?}"
                );
            }
        }
    }

    /// A well-formed non-200 response is a rejection, not a stall.
    #[test]
    fn non_200_response_is_rejected_not_pending() {
        let mut encoded = BytesMut::new();
        ConnectResponse::new(web_transport_proto::http::StatusCode::FORBIDDEN)
            .encode(&mut encoded)
            .expect("encode");

        let mut hs = WebTransportHandshake::new();
        hs.response_buf.extend_from_slice(&encoded);
        assert!(matches!(
            hs.try_decode_response(),
            ConnectOutcome::Rejected(_)
        ));
    }

    fn waiting() -> WebTransportHandshake {
        let mut hs = WebTransportHandshake::new();
        hs.state = State::Waiting { deadline_us: 10 };
        hs
    }

    fn ok_response() -> Vec<u8> {
        let mut encoded = BytesMut::new();
        ConnectResponse::OK.encode(&mut encoded).expect("encode");
        encoded.to_vec()
    }

    /// A HEADERS frame that claims to be longer than the cap and never ends:
    /// frame type 0x01, then a 4-byte varint length (2^30 - 1), then filler.
    fn endless_headers_prefix() -> Vec<u8> {
        let mut v = vec![0x01, 0xBF, 0xFF, 0xFF, 0xFF];
        v.resize(MAX_CONNECT_RESPONSE_BYTES * 2, 0x00);
        v
    }

    /// Without a cap, a server could make the client buffer whatever it
    /// pleased by never finishing the frame. Fed one byte at a time, the
    /// handshake must stay `Pending` right up to the cap, reject on the first
    /// byte past it, and never hold more than the cap plus that byte.
    #[test]
    fn response_over_cap_is_rejected() {
        let junk = endless_headers_prefix();
        let mut hs = waiting();
        let mut rejected_at = None;
        for (i, b) in junk.iter().enumerate() {
            let outcome = hs.feed(&[*b], false);
            assert!(
                hs.response_buf.len() <= MAX_CONNECT_RESPONSE_BYTES + 1,
                "buffer grew to {} at byte {}",
                hs.response_buf.len(),
                i + 1
            );
            match outcome {
                ConnectOutcome::Pending => {}
                ConnectOutcome::Rejected(why) => {
                    assert!(why.contains("exceeds"), "{why}");
                    rejected_at = Some(i + 1);
                    break;
                }
                other => panic!("byte {}: {other:?}", i + 1),
            }
        }
        // Non-vacuous: it did stay Pending for the whole cap, and then fired.
        assert_eq!(rejected_at, Some(MAX_CONNECT_RESPONSE_BYTES + 1));
        assert_eq!(hs.deadline_us(), None, "no longer waiting");
        assert!(hs.response_buf.is_empty(), "nothing kept after the verdict");
    }

    /// One read handing over far more than the cap is rejected too.
    #[test]
    fn a_single_oversized_read_is_rejected() {
        let mut hs = waiting();
        let outcome = hs.feed(&endless_headers_prefix(), false);
        assert!(
            matches!(outcome, ConnectOutcome::Rejected(_)),
            "{outcome:?}"
        );
    }

    /// A response exactly at the cap is not rejected for size.
    #[test]
    fn response_at_the_cap_is_still_pending() {
        let mut hs = waiting();
        let junk = endless_headers_prefix();
        let outcome = hs.feed(&junk[..MAX_CONNECT_RESPONSE_BYTES], false);
        assert!(matches!(outcome, ConnectOutcome::Pending), "{outcome:?}");
    }

    /// The outcome is reported once. After `Accepted`, later bytes on the
    /// CONNECT stream must not re-decode the old response and report it
    /// again (a second `Connected` in the embedder), and must not be kept past the close-notice bound.
    #[test]
    fn accept_is_reported_once() {
        let mut hs = waiting();
        let mut accepted = 0;
        let resp = ok_response();
        for chunk in resp.chunks(1) {
            if matches!(hs.feed(chunk, false), ConnectOutcome::Accepted { .. }) {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 1, "the response itself");
        for _ in 0..100 {
            let outcome = hs.feed(&[0x7F], false);
            assert!(
                !matches!(outcome, ConnectOutcome::Accepted { .. }),
                "Accepted reported again"
            );
        }
        // What follows the accepting response is kept, up to the size of a
        // close notice (see `MAX_CLOSE_NOTICE_BYTES`), and never re-decoded
        // as a response.
        assert!(
            hs.response_buf.len() <= MAX_CLOSE_NOTICE_BYTES,
            "bytes after accept are bounded"
        );
        assert_eq!(hs.deadline_us(), None);
    }

    /// Same for a rejection: reported once, then silent.
    #[test]
    fn rejection_is_reported_once() {
        let mut encoded = BytesMut::new();
        ConnectResponse::new(web_transport_proto::http::StatusCode::FORBIDDEN)
            .encode(&mut encoded)
            .expect("encode");
        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&encoded, false),
            ConnectOutcome::Rejected(_)
        ));
        assert!(matches!(hs.feed(&encoded, false), ConnectOutcome::Pending));
    }

    /// A FIN after the session was accepted ends it, once.
    #[test]
    fn fin_after_accept_closes_the_session_once() {
        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&ok_response(), false),
            ConnectOutcome::Accepted { closed: false }
        ));
        assert!(matches!(hs.feed(&[], true), ConnectOutcome::Closed));
        assert!(matches!(hs.feed(&[], true), ConnectOutcome::Pending));
        assert_eq!(hs.deadline_us(), None);
    }

    /// The bytes a server's `close_session` writes on the CONNECT stream: one
    /// HTTP/3 DATA frame holding a CLOSE_WEBTRANSPORT_SESSION capsule.
    fn close_notice_bytes(code: u32, reason: &str) -> Vec<u8> {
        let mut capsule = BytesMut::new();
        web_transport_proto::Capsule::CloseWebTransportSession {
            code,
            reason: reason.to_owned(),
        }
        .encode(&mut capsule);
        let mut frame = BytesMut::new();
        web_transport_proto::Frame::DATA.encode(&mut frame);
        web_transport_proto::VarInt::try_from(capsule.len())
            .expect("a small capsule")
            .encode(&mut frame);
        frame.extend_from_slice(&capsule);
        frame.to_vec()
    }

    fn established() -> WebTransportHandshake {
        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&ok_response(), false),
            ConnectOutcome::Accepted { closed: false }
        ));
        hs
    }

    /// A browser reads the server's close code from the capsule, and so does
    /// this client: the QUIC close that follows comes after the stream's FIN,
    /// and the FIN alone used to be reported as "session stream closed".
    #[test]
    fn a_close_capsule_with_the_fin_reports_the_servers_code() {
        let mut hs = established();
        let out = hs.feed(&close_notice_bytes(0x6704, "access revoked"), true);
        match out {
            ConnectOutcome::ClosedByServer { code, reason } => {
                assert_eq!((code, reason.as_str()), (0x6704, "access revoked"));
            }
            other => panic!("expected the server's code, got {other:?}"),
        }
        assert!(
            matches!(hs.feed(&[], true), ConnectOutcome::Pending),
            "once"
        );
    }

    /// The capsule can arrive in pieces, and the FIN after them.
    #[test]
    fn a_close_capsule_split_across_reads_is_assembled() {
        let bytes = close_notice_bytes(0x6705, "session start rate limit");
        let (a, b) = bytes.split_at(5);
        let mut hs = established();
        assert!(matches!(hs.feed(a, false), ConnectOutcome::Pending));
        assert!(matches!(hs.feed(b, false), ConnectOutcome::Pending));
        assert!(matches!(
            hs.feed(&[], true),
            ConnectOutcome::ClosedByServer { code: 0x6705, .. }
        ));
    }

    /// Anything else on the stream before the FIN (not a DATA frame, not a
    /// close capsule, cut off) is still just a closed session.
    #[test]
    fn a_stream_that_ends_without_a_close_capsule_is_closed_without_a_code() {
        for junk in [
            &b""[..],
            &b"\x01\x02\x03"[..],
            &close_notice_bytes(1, "x")[..4],
        ] {
            let mut hs = established();
            assert!(
                matches!(hs.feed(junk, true), ConnectOutcome::Closed),
                "{junk:?}"
            );
        }
    }

    /// What is kept is bounded: a server that writes a lot after accepting
    /// does not grow the buffer, and the notice read from the front is still
    /// the capsule.
    #[test]
    fn the_close_notice_buffer_is_bounded() {
        let mut hs = established();
        let mut bytes = close_notice_bytes(0x6701, "evicted");
        bytes.resize(MAX_CLOSE_NOTICE_BYTES * 8, 0xAA);
        assert!(matches!(
            hs.feed(&bytes, true),
            ConnectOutcome::ClosedByServer { code: 0x6701, .. }
        ));
        let mut hs = established();
        assert!(matches!(hs.feed(&bytes, false), ConnectOutcome::Pending));
        assert!(hs.response_buf.len() <= MAX_CLOSE_NOTICE_BYTES);
    }

    /// A FIN in the same read as the accepting response is not lost: nothing
    /// guarantees another readable event for a stream that already ended.
    #[test]
    fn fin_with_the_accepting_response_is_reported_with_it() {
        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&ok_response(), true),
            ConnectOutcome::Accepted { closed: true }
        ));
        // Over: nothing more is reported, by a later read or a read error.
        assert!(matches!(hs.feed(&[], true), ConnectOutcome::Pending));
        assert!(matches!(hs.on_read_error("reset"), ConnectOutcome::Pending));
    }

    /// A read error means different things at different points, and is
    /// reported at most once.
    #[test]
    fn a_read_error_is_a_rejection_then_a_close_then_nothing() {
        let mut hs = waiting();
        assert!(matches!(
            hs.on_read_error("reset"),
            ConnectOutcome::Rejected(_)
        ));
        assert!(matches!(hs.on_read_error("reset"), ConnectOutcome::Pending));

        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&ok_response(), false),
            ConnectOutcome::Accepted { closed: false }
        ));
        assert!(matches!(hs.on_read_error("reset"), ConnectOutcome::Closed));
        assert!(matches!(hs.on_read_error("reset"), ConnectOutcome::Pending));

        // A 403 already reported, then the peer resets the stream.
        let mut encoded = BytesMut::new();
        ConnectResponse::new(web_transport_proto::http::StatusCode::FORBIDDEN)
            .encode(&mut encoded)
            .expect("encode");
        let mut hs = waiting();
        assert!(matches!(
            hs.feed(&encoded, false),
            ConnectOutcome::Rejected(_)
        ));
        assert!(matches!(hs.on_read_error("reset"), ConnectOutcome::Pending));
    }

    /// The buffering budget is one byte past the cap, whatever is buffered.
    #[test]
    fn room_for_never_exceeds_one_past_the_cap() {
        assert_eq!(room_for(0), MAX_CONNECT_RESPONSE_BYTES + 1);
        assert_eq!(room_for(MAX_CONNECT_RESPONSE_BYTES), 1);
        assert_eq!(room_for(MAX_CONNECT_RESPONSE_BYTES + 1), 0);
        assert_eq!(room_for(usize::MAX), 0);
    }

    /// A FIN with the response incomplete will never be completed.
    #[test]
    fn fin_before_a_complete_response_is_a_rejection() {
        let mut hs = waiting();
        let resp = ok_response();
        let outcome = hs.feed(&resp[..resp.len() - 1], true);
        assert!(
            matches!(outcome, ConnectOutcome::Rejected(_)),
            "{outcome:?}"
        );
    }

    /// The deadline exists only while waiting.
    #[test]
    fn deadline_is_armed_while_waiting_and_cleared_after() {
        let mut hs = waiting();
        assert_eq!(hs.deadline_us(), Some(10));
        hs.give_up();
        assert_eq!(hs.deadline_us(), None);
        assert_eq!(WebTransportHandshake::new().deadline_us(), None);
    }
}
