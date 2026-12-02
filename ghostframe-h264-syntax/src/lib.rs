// SPDX-License-Identifier: MIT OR Apache-2.0
//! H.264 bit-level syntax shared by the server (`ghostframe-lib`, AGPL) and
//! the native client (`ghostframe-client-h264`): bit I/O, Annex-B framing,
//! emulation prevention, and the SPS and PPS parsers.
//!
//! This crate is the primitives only. It reads and writes what the spec calls
//! syntax and applies no policy: whether a stream is one the caller supports
//! (4:2:0, frame coding, POC type 0 or 2, ...) is the caller's decision, made
//! from the fields [`Sps`] and [`Pps`] carry. The slice-header writer and
//! parser and the decoder model stay in `ghostframe-lib`; the SPS rewrite
//! stays in `ghostframe-client-h264`.
//!
//! Every parser is total: any input returns a [`ParseError`] rather than
//! panicking, and arithmetic on a value read from the stream is checked. The
//! SPS is untrusted on the client.
//!
//! Licence: MIT OR Apache-2.0, because the client links it. The code moved
//! here from the server's `syntax.rs` was AGPL-3.0-or-later and is relicensed
//! with the owner's approval (campaign 2026-11-25, decision D1).

mod bits;
mod nal;
mod sps;

pub use bits::{BitReader, BitWriter, ParseError};
pub use nal::{
    NAL_IDR, NAL_PPS, NAL_SLICE, NAL_SPS, NalSpan, escape_rbsp, nal_spans, split_annexb,
    unescape_nal,
};
pub use sps::{
    BitstreamRestriction, Crop, MAX_SPS_ID, Pps, Sps, parse_pps, parse_sps, parse_sps_rbsp,
};
