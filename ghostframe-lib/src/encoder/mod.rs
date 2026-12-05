// SPDX-License-Identifier: AGPL-3.0-or-later
//! Tile encoding: converts raw BGRA tile data into compressed payloads.

pub(crate) mod h264;
// The PCM-patch source of the browserless harness (design T3).
#[cfg(feature = "browserless-harness")]
pub use h264::harness as h264_harness;

pub(crate) use ghostframe_protocol::codec::cdf53;
pub(crate) use ghostframe_protocol::codec::pal_rle;
#[cfg(test)]
pub(crate) use ghostframe_protocol::codec::solid;
