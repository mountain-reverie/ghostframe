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

//! ## Byte order
//!
//! The wire mixes big- and little-endian, by when each message family was
//! written. The rule for anything new: **little-endian** (the FEC v2
//! convention); the existing big-endian layouts stay, since changing one would
//! be a lockstep wire break (and an epoch bump) for no gain.
//!
//! | Family | Byte order |
//! | --- | --- |
//! | Tile datagram and tile headers (`DatagramHeader`, `TileHeader`), and the frame-dimensions payload | big-endian |
//! | H.264 frame datagram header (`FrameHeader`, including `ref_frame_seq`) | big-endian |
//! | Feedback stream: FEEDBACK (`ReceiverFeedback`), DISPLAY_INFO / DISPLAY_MODE, INPUT | big-endian |
//! | Feedback stream: RESET_REQUEST (`frame_seq`) | little-endian |
//! | Datagram feedback: TILE_NACK, FRAME_ACK | little-endian |
//! | FEC v2: SOURCE / REPAIR / PLAIN frames, ACK v4, LOSS_REPORT, REPAIR_REQUEST, the repair-status stream | little-endian |
//! | Stats stream (`stats`) | little-endian |
//!
//! Messages made only of single-byte fields (HELLO, DECODE_ERROR,
//! STATS_SUBSCRIBE) have no byte order, and the tile codecs' payloads (Solid, PalRle, CDF 5/3) have layouts
//! of their own, documented with each codec.

//! ## Wire epoch
//!
//! [`WIRE_EPOCH`] says which revision of the wire a build speaks. A client
//! sends it in the CONNECT URL (`?gf_epoch=<N>`, see [`epoch_query`]) and the
//! server answers 400 to a different one, so a stale cached browser bundle or
//! an old native client is told apart from a current one before any stream
//! exists, instead of producing a NACK storm. **Bump it on every change to the
//! wire** (a message layout, a type byte, framing, a protocol constant both
//! sides read). It is checked in the CONNECT URL rather than in HELLO because
//! HELLO arrives after QUIC, HTTP/3 and stream setup, when the server can only
//! drop the session, not explain itself; and because the browser's
//! WebTransport API cannot set headers but can set the URL.

pub mod ack;
pub mod codec;
pub mod eviction;
pub mod fec;
pub mod feedback;
pub mod feedback_stream;
pub mod protocol;
pub mod seq;
pub mod stats;
pub mod tile;

/// Any error the wire layers of this crate can return, for a caller that
/// handles them alike (the fuzz harness, a log line) and has no need to match
/// the layers apart. The layers keep their own types: their structured fields
/// feed counters, and a flat enum would give up their exhaustive matches.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// Tile, frame and feedback-stream messages, and fragmentation.
    #[error(transparent)]
    Protocol(#[from] protocol::ProtocolError),
    /// FEC v2 frames (SOURCE / REPAIR / PLAIN).
    #[error(transparent)]
    Frame(#[from] fec::frame::FrameError),
    /// The Reed-Solomon codec.
    #[error(transparent)]
    Fec(#[from] fec::codec::FecError),
    /// Client feedback datagrams (ACK v4, LOSS_REPORT, REPAIR_REQUEST).
    #[error(transparent)]
    Feedback(#[from] fec::feedback::FeedbackError),
    /// The repair-status stream.
    #[error(transparent)]
    Status(#[from] fec::repair_status::StatusError),
    /// The stats stream.
    #[error(transparent)]
    Stats(#[from] stats::StatsWireError),
    /// A Solid tile payload.
    #[error(transparent)]
    Solid(#[from] codec::solid::SolidDecodeError),
    /// A PalRle tile payload.
    #[error(transparent)]
    PalRle(#[from] codec::pal_rle::PalRleDecodeError),
}

/// The wire revision this build speaks; see the module docs. 2 adds the tile
/// header repaint bit (#478).
pub const WIRE_EPOCH: u16 = 2;

/// The CONNECT URL query key that carries the client's [`WIRE_EPOCH`].
pub const WIRE_EPOCH_QUERY_KEY: &str = "gf_epoch";

/// `gf_epoch=<WIRE_EPOCH>`: what a client appends to its CONNECT URL.
pub fn epoch_query() -> String {
    format!("{WIRE_EPOCH_QUERY_KEY}={WIRE_EPOCH}")
}

#[cfg(test)]
mod epoch_tests {
    use super::*;

    #[test]
    fn every_layer_error_converts_into_wire_error() {
        // One value per layer, built with the layer's own constructor of an
        // error, so a layer added without a `From` breaks this at compile time.
        let _: WireError = protocol::ProtocolError::InvalidLength.into();
        let _: WireError = fec::frame::FrameError::Empty.into();
        let _: WireError = stats::StatsWireError::Truncated.into();
        let _: WireError = fec::frame::parse(&[]).unwrap_err().into();
        let _: WireError = codec::solid::decode_solid(&[]).unwrap_err().into();
        let e: WireError = protocol::ProtocolError::UnknownSubKind(9).into();
        assert_eq!(e.to_string(), "unknown input sub-kind 0x09");
    }

    #[test]
    fn the_query_names_this_builds_epoch() {
        assert_eq!(epoch_query(), format!("gf_epoch={WIRE_EPOCH}"));
    }
}
