// SPDX-License-Identifier: MIT OR Apache-2.0
//! Snapshot payload types.

use serde::{Deserialize, Serialize};

/// One process-local snapshot attached to a diagnostics bundle.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub source: String,
    pub captured_at_ms: u64,
    pub data: serde_json::Value,
}

/// A named snapshot source, for merging multiple processes' snapshots.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SnapshotSource {
    pub name: String,
    pub snapshot: Snapshot,
}
