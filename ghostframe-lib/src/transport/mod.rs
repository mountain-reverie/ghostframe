// SPDX-License-Identifier: AGPL-3.0-or-later
pub(crate) mod ack_latency;
pub(crate) mod bwe;
pub(crate) mod client_caps;
pub(crate) mod decode_error;
pub(crate) mod delivery_rate;
pub(crate) mod delivery_sampler;
pub(crate) mod departure;
pub(crate) mod display;
pub(crate) use ghostframe_protocol::feedback;
pub(crate) mod fragment_coverage;
pub(crate) mod input_inject;
pub(crate) mod instruments;
pub(crate) mod io_bridge;
pub(crate) mod log_limit;
pub(crate) mod loss_path;
pub(crate) mod loss_window;
pub(crate) mod model_controller;
pub(crate) mod origin;
pub(crate) mod peer_auth;
pub(crate) use ghostframe_protocol::protocol;
pub(crate) mod quic;
#[cfg(test)]
pub(crate) mod quic_pair;
/// The tsnet byte pump lives in its own crate so a client can use it
/// without the server. It is re-exported here so in-crate callers and
/// the C API keep working.
pub(crate) use ghostframe_tsnet as ghostbridge;
pub(crate) mod admission;
pub(crate) mod fec_tx;
pub(crate) mod reliable_emitter;
pub(crate) mod rtt_estimator;
pub(crate) mod scheduler;
pub(crate) mod stats_table;
pub(crate) mod suspension;
pub(crate) mod transmission_ledger;
pub(crate) mod webtransport;

#[cfg(any(test, feature = "test-loss-injection"))]
pub(crate) mod loss_injection;

#[cfg(any(test, feature = "test-loss-injection"))]
pub(crate) mod bandwidth_cap;

#[cfg(any(test, feature = "test-loss-injection"))]
pub(crate) mod drop_plan;
