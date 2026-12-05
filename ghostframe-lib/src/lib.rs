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
// `unreachable_pub` is exact only when every export is compiled: an item that `harness_api` or
// `bench_api` re-exports is `pub` so that it is reachable with its feature on, and without the
// feature the lint cannot tell. With both features on (what the workspace builds) it is a warning,
// so a new `pub` item that nothing exports is caught there.
#![cfg_attr(
    not(all(feature = "browserless-harness", feature = "bench-api")),
    allow(
        unreachable_pub,
        reason = "reachable only with the harness_api / bench_api features on; checked with both on"
    )
)]
#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "SAFETY burn-down owned by UF; remove when UF-n lands"
)]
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
// `cumulative emit` line has 119 fields and sat just under the default limit of
// 128; it is now written by `stat_line!` (io_bridge/stat_lines.rs), whose own
// expansion is one more level.
#![recursion_limit = "256"]

pub(crate) mod capture;
pub mod config;
pub(crate) mod encoder;
pub(crate) mod feedback;
pub mod ffi;
pub(crate) mod frame_damage;
pub(crate) mod frame_pool;
#[cfg(test)]
pub(crate) mod gpu_test_lock;
pub(crate) mod narrow;
pub(crate) mod server;
pub(crate) mod tile;
#[cfg(test)]
pub(crate) mod tracing_test_support;
pub(crate) mod transport;

// The public API of the crate: what `ghostframe-server` and the client-side dev-dependencies
// (`ghostframe-client-net`) use, and nothing else. Everything below `lib.rs` is `pub(crate)`.
// The browserless harness and the benches get their own feature-gated modules.
pub use feedback::{FeedbackKind, FeedbackSink, FrameFeedback};
pub use frame_damage::{Content, FrameDamage, TileBits};
pub use frame_pool::{FrameBuf, FramePool, FrameStorage, PoolSlot};
pub use ghostframe_protocol::tile::{MAX_SERVED_DIMENSION, TILE_SIZE};
pub use server::{FrameSubmission, GhostframeServer, IoExit, ServerShutDown};
pub use transport::display::{DisplayController, DisplayError};
pub use transport::ghostbridge::{
    GhostbridgeConfig, GhostbridgeError, GhostbridgeHandle, WebServerError,
    LOGIN_URL_MACHINE_AUTH_RC, UP_NEEDS_LOGIN_RC,
};
pub use transport::input_inject::InputInjector;
pub use transport::io_bridge::BridgeError;
pub use transport::peer_auth::{
    AccessPolicy, DenialLog, PeerGate, PeerIdentity, PeerIdentitySource, PeerLookup, WhoIsError,
};
pub use transport::quic::{CertClock, QuicServer};
pub use transport::webtransport::{StatsWrite, WebTransportServer};

#[cfg(feature = "bench-api")]
pub mod bench_api;
#[cfg(feature = "browserless-harness")]
pub mod harness_api;
