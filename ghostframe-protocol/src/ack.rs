// SPDX-License-Identifier: MIT OR Apache-2.0
//! ACK batching constants shared by the client's ACK batcher. The ACK itself
//! (`crate::fec::feedback::BundleAckBatch`, type 0x01) names bundles; there is
//! one revision of it.

/// Maximum number of *fresh* entries the client packs into one batch
/// before flushing.
pub const MAX_FRESH_ENTRIES_PER_BATCH: usize = 64;
/// Trailing overlap count the client appends to each batch. A single dropped
/// ACK batch therefore needs ACK_OVERLAP_COUNT + 1 consecutive drops to lose
/// any entry.
pub const ACK_OVERLAP_COUNT: usize = 8;
