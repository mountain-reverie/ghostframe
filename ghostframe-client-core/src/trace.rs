// SPDX-License-Identifier: MIT OR Apache-2.0
//! Client-anchored trace model and bounded trace rings.
//!
//! The types here are plain data with no runtime or platform dependencies so
//! the browser core and the native diagnostics tool share the same schema.
//! Trace IDs are deterministic hashes of an ephemeral session salt and the
//! echoed input/frame pair; they are never persistent identifiers.

use crate::echo::InputLatency;

/// How many client trace samples are kept while capture is enabled.
pub const TRACE_RING_CAPACITY: usize = 32;

/// How many server trace records the client and server rings keep while
/// capture is enabled (the same bound both sides use for the Phase 1 path).
#[cfg(not(target_arch = "wasm32"))]
pub const SERVER_TRACE_RING_CAPACITY: usize = 64;

#[cfg(not(target_arch = "wasm32"))]
pub use ghostframe_protocol::trace::{
    ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
};

/// One recorded input-to-display echo sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSample {
    pub frame_seq: u32,
    pub input_echo: u32,
    pub echo_source: u8,
    pub total_us: u32,
    pub server_us: u32,
    pub stages: [u32; 2],
    pub captured_at_us: u64,
    pub presented_at_us: u64,
}

impl TraceSample {
    /// Build a sample from an echoed input's presentation latency.
    pub fn from_latency(latency: &InputLatency, presented_at_us: u64) -> Self {
        Self {
            frame_seq: latency.frame_seq,
            input_echo: latency.input_echo,
            echo_source: latency.echo_source,
            total_us: latency.total_us,
            server_us: latency.server_us,
            stages: latency.stages,
            captured_at_us: presented_at_us.saturating_sub(u64::from(latency.total_us)),
            presented_at_us,
        }
    }
}

/// A bounded ring that keeps the newest `capacity` items in insertion order.
/// Allocating storage is deferred until the first push so the disabled path
/// pays nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedRing<T> {
    items: Vec<T>,
    capacity: usize,
}

impl<T> FixedRing<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            items: Vec::new(),
            capacity,
        }
    }

    pub fn push(&mut self, value: T) {
        if self.capacity == 0 {
            return;
        }
        if self.items.len() == self.capacity {
            self.items.remove(0);
        }
        self.items.push(value);
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.items.iter()
    }

    pub fn as_slice(&self) -> &[T] {
        &self.items
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.items
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// The bounded trace ring used by client and server.
pub type TraceRing<T> = FixedRing<T>;

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn load_u64(bytes: [u8; 8]) -> u64 {
    u64::from_le_bytes(bytes)
}

/// A deterministic, nonzero 16-byte trace ID for one echoed input/frame.
pub fn trace_id_for(session_salt: [u8; 16], frame_seq: u32, input_echo: u32) -> [u8; 16] {
    let mut salt0 = [0u8; 8];
    let mut salt1 = [0u8; 8];
    salt0.copy_from_slice(&session_salt[..8]);
    salt1.copy_from_slice(&session_salt[8..]);
    let fs = u64::from(frame_seq);
    let echo = u64::from(input_echo);
    let lo = mix64(load_u64(salt0) ^ mix64(echo.wrapping_mul(0x100_0000_01b3) ^ fs));
    let hi = mix64(load_u64(salt1) ^ mix64(fs.wrapping_mul(0x100_0000_01b3) ^ echo ^ 0x9e37_79b9));
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&lo.to_le_bytes());
    id[8..].copy_from_slice(&hi.to_le_bytes());
    if id == [0u8; 16] {
        id[0] = 1;
    }
    id
}

/// A deterministic, nonzero 8-byte span ID tied to `trace_id` and `stage`.
pub fn span_id_for(trace_id: [u8; 16], stage: u8) -> [u8; 8] {
    let mut a = [0u8; 8];
    let mut b = [0u8; 8];
    a.copy_from_slice(&trace_id[..8]);
    b.copy_from_slice(&trace_id[8..]);
    let mut id = mix64(
        load_u64(a) ^ load_u64(b).rotate_left(17) ^ u64::from(stage).wrapping_mul(0x9e37_79b9),
    )
    .to_le_bytes();
    if id == [0u8; 8] {
        id[0] = 1;
    }
    id
}

/// A fixed-capacity ring of [`TraceSample`]s.
pub type ClientTraceRing = FixedRing<TraceSample>;
