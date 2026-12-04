// SPDX-License-Identifier: AGPL-3.0-or-later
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
#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "SAFETY burn-down owned by UF; remove when UF-n lands"
)]
#![allow(unreachable_pub, reason = "pub(crate) pass owned by LD")]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests build their own time bases with Instant::now(); ghostframe-lib/clippy.toml disallows it to keep bridge state on tokio's clock, and tests hold no bridge state of their own"
    )
)]
#![allow(
    unsafe_op_in_unsafe_fn,
    reason = "remaining hits: capture/gpu_pipeline/* (#369, LD-B) and capture/pipeline_builder.rs (LD-B), ffi.rs (the server C API, planned to move to its own crate); wrapping an unsafe fn body re-indents it"
)]
// `tracing::info!` expands its field list by recursion, one level per field. The
// `cumulative emit` line has 121 fields and sat just under the default limit of
// 128; it is now written by `stat_line!` (io_bridge/stat_lines.rs), whose own
// expansion is one more level.
#![recursion_limit = "256"]

pub mod capture;
pub mod config;
pub mod encoder;
pub mod feedback;
pub mod ffi;
pub mod frame_damage;
pub mod frame_pool;
#[cfg(test)]
pub(crate) mod gpu_test_lock;
pub(crate) mod narrow;
pub mod server;
pub mod tile;
#[cfg(test)]
pub(crate) mod tracing_test_support;
pub mod transport;

pub use feedback::{FeedbackKind, FeedbackSink, FrameFeedback};
pub use frame_damage::{Content, FrameDamage, TileBits};
pub use frame_pool::{FrameBuf, FramePool, FrameStorage, PoolSlot};
pub use server::{FrameSubmission, GhostframeServer, IoExit, ServerShutDown};
pub use transport::ghostbridge::{GhostbridgeConfig, GhostbridgeError, WebServerError};
pub use transport::io_bridge::{BridgeError, IoBridge};

/// Framing primitives re-exported for the E2E test harness.
///
/// These encode/decode the length-prefixed frame format used on the
/// ghostbridge socketpair fd so the integration test can forward UDP
/// packets between a loopback socket and the tsnet `UdpPacketConn`
/// without duplicating the wire-format implementation.
pub mod framing {
    pub use crate::transport::ghostbridge::{encode_frame, parse_frame_rest, UdpPacket};
}
