// SPDX-License-Identifier: AGPL-3.0-or-later
//! ghostframe-e2e — e2e test harness library and the home of integration
//! tests that exercise the full Tailscale+QUIC+WebTransport+Chromium loop.
//!
//! The `harness` module is the public library API used by both the
//! `tests/` integration tests and the `codec_report` bench binary
//! (this crate's own `src/bin/codec_report`).

pub mod harness;
pub mod netsim;
