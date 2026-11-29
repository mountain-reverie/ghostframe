// SPDX-License-Identifier: AGPL-3.0-or-later
//! ghostframe-bench — codec bench fixtures (`ContentClass::tile()`) and
//! the home for criterion / iai-callgrind benches. The M3.5 Layer B
//! `codec_report` binary lives in `ghostframe-e2e`: it needs that crate's
//! harness, and a normal dependency from here would put the harness's test
//! features into every build that selects this crate.
//!
//! Fixtures live here (not under `benches/`) so they can also be
//! consumed by `ghostframe-test-pattern` for the `--tile-pattern` full-
//! frame scenes used by the Layer B bench.

pub mod fixtures;
