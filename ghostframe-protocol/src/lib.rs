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

/// The wire revision this build speaks; see the module docs. Starts at 1.
pub const WIRE_EPOCH: u16 = 1;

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
    fn the_query_names_this_builds_epoch() {
        assert_eq!(epoch_query(), format!("gf_epoch={WIRE_EPOCH}"));
    }
}
