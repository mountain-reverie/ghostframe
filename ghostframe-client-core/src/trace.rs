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

/// Which codec produced an echoed frame.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceCodec {
    #[default]
    Unknown = 0,
    Tile = 1,
    H264 = 2,
}

impl TraceCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Tile => "tile",
            Self::H264 => "h264",
        }
    }

    #[allow(
        clippy::should_implement_trait,
        reason = "fixed enum wire/JSON names; callers parse optionally and reject unknown names"
    )]
    pub fn from_str(name: &str) -> Option<Self> {
        match name {
            "unknown" => Some(Self::Unknown),
            "tile" => Some(Self::Tile),
            "h264" => Some(Self::H264),
            _ => None,
        }
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::Tile),
            2 => Some(Self::H264),
            _ => None,
        }
    }
}

/// Which client decoder backend handled an echoed frame.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceDecoder {
    #[default]
    Unknown = 0,
    CpuTile = 1,
    GpuTile = 2,
    WebCodecs = 3,
    Ffmpeg = 4,
    Gstreamer = 5,
}

impl TraceDecoder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::CpuTile => "cpu_tile",
            Self::GpuTile => "gpu_tile",
            Self::WebCodecs => "webcodecs",
            Self::Ffmpeg => "ffmpeg",
            Self::Gstreamer => "gstreamer",
        }
    }

    #[allow(
        clippy::should_implement_trait,
        reason = "fixed enum wire/JSON names; callers parse optionally and reject unknown names"
    )]
    pub fn from_str(name: &str) -> Option<Self> {
        match name {
            "unknown" => Some(Self::Unknown),
            "cpu_tile" => Some(Self::CpuTile),
            "gpu_tile" => Some(Self::GpuTile),
            "webcodecs" => Some(Self::WebCodecs),
            "ffmpeg" => Some(Self::Ffmpeg),
            "gstreamer" => Some(Self::Gstreamer),
            _ => None,
        }
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::CpuTile),
            2 => Some(Self::GpuTile),
            3 => Some(Self::WebCodecs),
            4 => Some(Self::Ffmpeg),
            5 => Some(Self::Gstreamer),
            _ => None,
        }
    }
}

/// One client-side trace phase mark, independent of where it was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TracePhase {
    DecodeStart {
        frame_seq: u32,
        decoder: TraceDecoder,
    },
    DecodeEnd {
        frame_seq: u32,
        decoder: TraceDecoder,
    },
    RenderStart {
        frame_seq: u32,
    },
    RenderEnd {
        frame_seq: u32,
    },
    PresentStart {
        frame_seq: u32,
    },
    PresentEnd {
        frame_seq: u32,
    },
    PresentLatch {
        frame_seq: u32,
        latch_us: u32,
    },
}

/// Measured client stages for one echoed input/frame, microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientStages {
    pub receive_us: Option<u32>,
    pub decode_queue_us: Option<u32>,
    pub decode_us: Option<u32>,
    pub render_us: Option<u32>,
    pub present_us: Option<u32>,
    pub present_latch_us: Option<u32>,
    pub codec: TraceCodec,
    pub decoder: TraceDecoder,
}

impl ClientStages {
    /// Number of measured timing fields, used to keep richer samples on merge.
    pub fn richness(&self) -> u8 {
        [
            self.receive_us,
            self.decode_queue_us,
            self.decode_us,
            self.render_us,
            self.present_us,
            self.present_latch_us,
        ]
        .iter()
        .filter(|v| v.is_some())
        .count() as u8
    }

    pub fn has_any_timing(&self) -> bool {
        self.richness() > 0
    }
}

/// How many in-flight frames keep per-frame trace marks while capturing.
pub const FRAME_TRACE_MARKS_CAPACITY: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FrameTraceMark {
    frame_seq: u32,
    first_seen_us: Option<u64>,
    ready_us: Option<u64>,
    decode_start_us: Option<u64>,
    decode_end_us: Option<u64>,
    render_start_us: Option<u64>,
    render_end_us: Option<u64>,
    present_start_us: Option<u64>,
    present_end_us: Option<u64>,
    present_latch_us: Option<u32>,
    codec: TraceCodec,
    decoder: TraceDecoder,
}

impl FrameTraceMark {
    fn set_first(slot: &mut Option<u64>, now_us: u64) {
        if slot.is_none() {
            *slot = Some(now_us);
        }
    }

    /// Set a mark that follows the last tile of the frame. A tile that arrives
    /// or decodes after the frame was rendered is not in the picture being
    /// timed, so it does not move the mark. Returns whether the mark moved.
    fn set_last(slot: &mut Option<u64>, now_us: u64, render_end_us: Option<u64>) -> bool {
        if render_end_us.is_some_and(|end| now_us > end) || slot.is_some_and(|at| at >= now_us) {
            return false;
        }
        *slot = Some(now_us);
        true
    }

    fn set_codec(&mut self, codec: TraceCodec) {
        if self.codec == TraceCodec::Unknown && codec != TraceCodec::Unknown {
            self.codec = codec;
        }
    }

    fn set_decoder(&mut self, decoder: TraceDecoder) {
        if self.decoder == TraceDecoder::Unknown && decoder != TraceDecoder::Unknown {
            self.decoder = decoder;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn merge_missing(&mut self, other: &Self) -> bool {
        fn fill(slot: &mut Option<u64>, from: Option<u64>) -> bool {
            if slot.is_none() && from.is_some() {
                *slot = from;
                true
            } else {
                false
            }
        }
        let mut changed = false;
        changed |= fill(&mut self.first_seen_us, other.first_seen_us);
        changed |= fill(&mut self.decode_start_us, other.decode_start_us);
        changed |= fill(&mut self.render_start_us, other.render_start_us);
        changed |= fill(&mut self.render_end_us, other.render_end_us);
        let render_end = self.render_end_us;
        for (slot, from) in [
            (&mut self.ready_us, other.ready_us),
            (&mut self.decode_end_us, other.decode_end_us),
        ] {
            changed |= from.is_some_and(|at| Self::set_last(slot, at, render_end));
        }
        changed |= fill(&mut self.present_start_us, other.present_start_us);
        changed |= fill(&mut self.present_end_us, other.present_end_us);
        if self.present_latch_us.is_none() && other.present_latch_us.is_some() {
            self.present_latch_us = other.present_latch_us;
            changed = true;
        }
        if self.codec == TraceCodec::Unknown && other.codec != TraceCodec::Unknown {
            self.codec = other.codec;
            changed = true;
        }
        if self.decoder == TraceDecoder::Unknown && other.decoder != TraceDecoder::Unknown {
            self.decoder = other.decoder;
            changed = true;
        }
        changed
    }
}

fn duration_us(start: Option<u64>, end: Option<u64>) -> Option<u32> {
    let (start, end) = (start?, end?);
    let delta = end.checked_sub(start)?;
    Some(u32::try_from(delta).unwrap_or(u32::MAX))
}

/// Bounded per-frame marks recorded only while diagnostics capture is active.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameTraceMarks {
    entries: Vec<FrameTraceMark>,
    /// Capture window these entries belong to (native only: the net thread
    /// advances it from the shared diagnostics epoch so a lazy clear drops
    /// old-window marks without dropping marks recorded after the clear).
    #[cfg(not(target_arch = "wasm32"))]
    generation: u64,
}

impl FrameTraceMarks {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Move this table to `generation`, clearing entries from an older
    /// window. A no-op when the generation is unchanged.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_generation(&mut self, generation: u64) {
        if self.generation == generation {
            return;
        }
        self.generation = generation;
        self.entries.clear();
    }

    fn entry_mut(&mut self, frame_seq: u32) -> &mut FrameTraceMark {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.frame_seq == frame_seq)
        {
            return &mut self.entries[index];
        }
        if self.entries.len() == FRAME_TRACE_MARKS_CAPACITY {
            self.entries.remove(0);
        }
        self.entries.push(FrameTraceMark {
            frame_seq,
            ..Default::default()
        });
        let last = self.entries.len() - 1;
        &mut self.entries[last]
    }

    /// Set one timestamp mark field. `slot`: 0 datagram, 1 ready, 2 decode
    /// start, 3 decode end, 4 render start, 5 render end, 6 present start,
    /// 7 present end. The first write wins, except for ready and decode end:
    /// a frame has many tiles, and those two follow its last one
    /// ([`FrameTraceMark::set_last`]).
    #[inline(never)]
    fn note_time(
        &mut self,
        frame_seq: u32,
        now_us: u64,
        slot: u8,
        codec: TraceCodec,
        decoder: TraceDecoder,
    ) {
        let entry = self.entry_mut(frame_seq);
        entry.set_codec(codec);
        // The GPU grid runs after the CPU has decoded the frame's other tiles
        // and is the decode the picture waited for: it takes over the interval.
        if slot == 2 && decoder == TraceDecoder::GpuTile && entry.decoder == TraceDecoder::CpuTile {
            entry.decoder = decoder;
            entry.decode_start_us = None;
            entry.decode_end_us = None;
        }
        entry.set_decoder(decoder);
        let render_end = entry.render_end_us;
        let target = match slot {
            0 => &mut entry.first_seen_us,
            1 => &mut entry.ready_us,
            2 => &mut entry.decode_start_us,
            3 => &mut entry.decode_end_us,
            4 => &mut entry.render_start_us,
            5 => &mut entry.render_end_us,
            6 => &mut entry.present_start_us,
            7 => &mut entry.present_end_us,
            _ => return,
        };
        if matches!(slot, 1 | 3) {
            FrameTraceMark::set_last(target, now_us, render_end);
        } else {
            FrameTraceMark::set_first(target, now_us);
        }
    }

    pub fn note_datagram(&mut self, frame_seq: u32, now_us: u64, codec: TraceCodec) {
        self.note_time(frame_seq, now_us, 0, codec, TraceDecoder::Unknown);
    }

    pub fn note_ready(&mut self, frame_seq: u32, now_us: u64, codec: TraceCodec) {
        self.note_time(frame_seq, now_us, 1, codec, TraceDecoder::Unknown);
    }

    pub fn note_decode_start(&mut self, frame_seq: u32, now_us: u64, decoder: TraceDecoder) {
        self.note_time(frame_seq, now_us, 2, TraceCodec::Unknown, decoder);
    }

    pub fn note_decode_end(&mut self, frame_seq: u32, now_us: u64, decoder: TraceDecoder) {
        self.note_time(frame_seq, now_us, 3, TraceCodec::Unknown, decoder);
    }

    pub fn note_render_start(&mut self, frame_seq: u32, now_us: u64) {
        self.note_time(
            frame_seq,
            now_us,
            4,
            TraceCodec::Unknown,
            TraceDecoder::Unknown,
        );
    }

    pub fn note_render_end(&mut self, frame_seq: u32, now_us: u64) {
        self.note_time(
            frame_seq,
            now_us,
            5,
            TraceCodec::Unknown,
            TraceDecoder::Unknown,
        );
    }

    pub fn note_present_start(&mut self, frame_seq: u32, now_us: u64) {
        self.note_time(
            frame_seq,
            now_us,
            6,
            TraceCodec::Unknown,
            TraceDecoder::Unknown,
        );
    }

    pub fn note_present_end(&mut self, frame_seq: u32, now_us: u64) {
        self.note_time(
            frame_seq,
            now_us,
            7,
            TraceCodec::Unknown,
            TraceDecoder::Unknown,
        );
    }

    pub fn note_present_latch(&mut self, frame_seq: u32, latch_us: Option<u32>) {
        let entry = self.entry_mut(frame_seq);
        if entry.present_latch_us.is_none() {
            entry.present_latch_us = latch_us;
        }
    }

    pub fn apply_phase(&mut self, phase: TracePhase, at_us: u64) {
        match phase {
            TracePhase::DecodeStart { frame_seq, decoder } => {
                self.note_decode_start(frame_seq, at_us, decoder)
            }
            TracePhase::DecodeEnd { frame_seq, decoder } => {
                self.note_decode_end(frame_seq, at_us, decoder)
            }
            TracePhase::RenderStart { frame_seq } => self.note_render_start(frame_seq, at_us),
            TracePhase::RenderEnd { frame_seq } => self.note_render_end(frame_seq, at_us),
            TracePhase::PresentStart { frame_seq } => self.note_present_start(frame_seq, at_us),
            TracePhase::PresentEnd { frame_seq } => self.note_present_end(frame_seq, at_us),
            TracePhase::PresentLatch {
                frame_seq,
                latch_us,
            } => self.note_present_latch(frame_seq, Some(latch_us)),
        }
    }

    /// Merge marks: copy the fields the receiver is missing, and move ready and
    /// decode end to the later of the two.
    /// Incoming entries are computed against the destination before any
    /// capacity eviction, so a destination-only timing field survives when
    /// its frame is evicted by an early incoming entry and reintroduced by a
    /// later one. Returns whether any entry or field changed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn merge_from(&mut self, other: &FrameTraceMarks) -> bool {
        let mut changed = false;
        // Fill matching destination entries first, before any capacity
        // eviction, so destination-only timing survives when its frame is
        // matched by a late incoming entry.
        for incoming in &other.entries {
            if let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.frame_seq == incoming.frame_seq)
            {
                changed |= entry.merge_missing(incoming);
            }
        }
        let new_count = other
            .entries
            .iter()
            .filter(|incoming| {
                !self
                    .entries
                    .iter()
                    .any(|entry| entry.frame_seq == incoming.frame_seq)
            })
            .count();
        if new_count > 0 {
            // Evict only as many destination-only entries as the union needs
            // to fit; never one the incoming table will match or add.
            let mut to_evict =
                (self.entries.len() + new_count).saturating_sub(FRAME_TRACE_MARKS_CAPACITY);
            while to_evict > 0 {
                let Some(index) = self.entries.iter().position(|entry| {
                    !other
                        .entries
                        .iter()
                        .any(|incoming| incoming.frame_seq == entry.frame_seq)
                }) else {
                    break;
                };
                self.entries.remove(index);
                to_evict -= 1;
            }
            for incoming in &other.entries {
                if !self
                    .entries
                    .iter()
                    .any(|entry| entry.frame_seq == incoming.frame_seq)
                {
                    if self.entries.len() == FRAME_TRACE_MARKS_CAPACITY {
                        self.entries.remove(0);
                    }
                    self.entries.push(*incoming);
                    changed = true;
                }
            }
        }
        changed
    }

    /// The stages of `frame_seq`, laid end to end: each starts no earlier than
    /// the one before it ended, so their sum never counts a moment twice.
    /// Tiles decode while later ones are still arriving; that overlap belongs
    /// to `receive_us`, because the picture was waiting for the network.
    pub fn stages_for(&self, frame_seq: u32) -> ClientStages {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.frame_seq == frame_seq)
        else {
            return ClientStages::default();
        };
        // `None < Some(_)`, so a missing earlier mark constrains nothing; a
        // missing `at` stays missing.
        let no_earlier = |at: Option<u64>, than: Option<u64>| at.and_then(|_| at.max(than));
        let decode_start = no_earlier(entry.decode_start_us, entry.ready_us);
        // A decode that ran entirely while tiles were still arriving held
        // nothing up: zero, not missing. One that ends before it began is
        // broken and stays missing.
        let decode_end = if entry.decode_end_us >= entry.decode_start_us {
            no_earlier(entry.decode_end_us, entry.ready_us)
        } else {
            entry.decode_end_us
        };
        let render_start = no_earlier(entry.render_start_us, decode_end.max(entry.ready_us));
        ClientStages {
            receive_us: duration_us(entry.first_seen_us, entry.ready_us),
            decode_queue_us: duration_us(entry.ready_us, decode_start),
            decode_us: duration_us(decode_start, decode_end),
            render_us: duration_us(render_start, entry.render_end_us),
            present_us: duration_us(entry.present_start_us, entry.present_end_us),
            present_latch_us: entry.present_latch_us,
            codec: entry.codec,
            decoder: entry.decoder,
        }
    }

    pub fn take_stages(&mut self, frame_seq: u32) -> ClientStages {
        let stages = self.stages_for(frame_seq);
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.frame_seq == frame_seq)
        {
            self.entries.remove(index);
        }
        stages
    }
}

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
    pub client: ClientStages,
}

impl TraceSample {
    /// Build a sample from an echoed input's presentation latency.
    pub fn from_latency(latency: &InputLatency, presented_at_us: u64) -> Self {
        Self::from_latency_with_client(latency, presented_at_us, ClientStages::default())
    }

    /// Build a sample with measured client stage timings.
    pub fn from_latency_with_client(
        latency: &InputLatency,
        presented_at_us: u64,
        client: ClientStages,
    ) -> Self {
        Self {
            frame_seq: latency.frame_seq,
            input_echo: latency.input_echo,
            echo_source: latency.echo_source,
            total_us: latency.total_us,
            server_us: latency.server_us,
            stages: latency.stages,
            captured_at_us: presented_at_us.saturating_sub(u64::from(latency.total_us)),
            presented_at_us,
            client,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::echo::InputLatency;

    #[test]
    fn mark_durations_use_first_marks_and_omit_missing_or_backwards() {
        let mut m = FrameTraceMarks::default();
        m.note_datagram(7, 100, TraceCodec::Tile);
        m.note_datagram(7, 120, TraceCodec::Tile);

        assert_eq!(
            m.stages_for(7),
            ClientStages {
                codec: TraceCodec::Tile,
                ..Default::default()
            }
        );
        m.note_ready(7, 160, TraceCodec::Tile);
        m.note_decode_start(7, 200, TraceDecoder::CpuTile);
        m.note_decode_end(7, 260, TraceDecoder::CpuTile);
        m.note_render_start(7, 300);
        m.note_render_end(7, 345);
        m.note_present_start(7, 360);
        m.note_present_end(7, 400);
        m.note_present_latch(7, Some(7));
        let s = m.stages_for(7);
        assert_eq!(s.receive_us, Some(60));
        assert_eq!(s.decode_queue_us, Some(40));
        assert_eq!(s.decode_us, Some(60));
        assert_eq!(s.render_us, Some(45));
        assert_eq!(s.present_us, Some(40));
        assert_eq!(s.present_latch_us, Some(7));
        assert_eq!(s.codec, TraceCodec::Tile);
        assert_eq!(s.decoder, TraceDecoder::CpuTile);

        // Render timing that starts during decode counts only the
        // non-overlapping tail, so sequential accounting never double-counts.
        let mut overlap = FrameTraceMarks::default();
        overlap.note_decode_start(1, 100, TraceDecoder::CpuTile);
        overlap.note_decode_end(1, 160, TraceDecoder::CpuTile);
        overlap.note_render_start(1, 120);
        overlap.note_render_end(1, 200);
        let o = overlap.stages_for(1);
        assert_eq!(o.decode_us, Some(60));
        assert_eq!(o.render_us, Some(40));

        let mut bad = FrameTraceMarks::default();
        bad.note_datagram(1, 500, TraceCodec::H264);
        bad.note_ready(1, 450, TraceCodec::H264);
        assert_eq!(
            bad.stages_for(1).receive_us,
            None,
            "backwards marks omit a stage"
        );
        assert_eq!(
            bad.stages_for(99),
            ClientStages::default(),
            "unknown frame is empty"
        );
    }

    #[test]
    fn a_many_tile_frame_is_timed_to_its_last_tile() {
        let mut m = FrameTraceMarks::default();
        // Three tiles, 100 us apart, each decoded 10 us after it arrived.
        for at in [100, 200, 300] {
            m.note_datagram(1, at, TraceCodec::Tile);
            m.note_ready(1, at + 5, TraceCodec::Tile);
            m.note_decode_start(1, at + 10, TraceDecoder::CpuTile);
            m.note_decode_end(1, at + 40, TraceDecoder::CpuTile);
        }
        m.note_render_start(1, 120);
        m.note_render_end(1, 400);
        let s = m.stages_for(1);
        assert_eq!(s.receive_us, Some(205), "to the last tile, not the first");
        assert_eq!(s.decode_queue_us, Some(0), "decoding began before the end");
        assert_eq!(s.decode_us, Some(35), "what decoding added after arrival");
        assert_eq!(s.render_us, Some(60));
        let sum = 205 + 35 + 60;
        assert_eq!(sum, 400 - 100, "the stages tile the interval exactly");

        // A tile that comes after the render is not in the timed picture.
        m.note_ready(1, 900, TraceCodec::Tile);
        m.note_decode_end(1, 950, TraceDecoder::CpuTile);
        let mut late = FrameTraceMarks::default();
        late.note_ready(1, 990, TraceCodec::Tile);
        assert!(!m.merge_from(&late));
        assert_eq!(m.stages_for(1), s);
    }

    #[test]
    fn a_decode_finished_before_the_last_arrival_is_zero_not_missing() {
        let mut m = FrameTraceMarks::default();
        m.note_datagram(1, 100, TraceCodec::Tile);
        m.note_decode_start(1, 110, TraceDecoder::CpuTile);
        m.note_decode_end(1, 120, TraceDecoder::CpuTile);
        m.note_ready(1, 300, TraceCodec::Tile);
        assert_eq!(m.stages_for(1).decode_us, Some(0));
        let mut broken = FrameTraceMarks::default();
        broken.note_ready(1, 300, TraceCodec::Tile);
        broken.note_decode_start(1, 120, TraceDecoder::CpuTile);
        broken.note_decode_end(1, 110, TraceDecoder::CpuTile);
        assert_eq!(broken.stages_for(1).decode_us, None);
    }

    #[test]
    fn a_gpu_tile_decode_takes_over_the_frames_cpu_decode() {
        let mut m = FrameTraceMarks::default();
        m.note_ready(1, 100, TraceCodec::Tile);
        m.note_decode_start(1, 110, TraceDecoder::CpuTile);
        m.note_decode_end(1, 120, TraceDecoder::CpuTile);
        m.note_decode_start(1, 500, TraceDecoder::GpuTile);
        m.note_decode_end(1, 570, TraceDecoder::GpuTile);
        let s = m.stages_for(1);
        assert_eq!(s.decoder, TraceDecoder::GpuTile);
        assert_eq!(s.decode_queue_us, Some(400));
        assert_eq!(s.decode_us, Some(70), "not the wait before the flush");
    }

    #[test]
    fn frame_trace_marks_are_bounded_clearable_and_merge_first_wins() {
        let mut m = FrameTraceMarks::default();
        for seq in 0..(FRAME_TRACE_MARKS_CAPACITY as u32 + 5) {
            m.note_datagram(seq, u64::from(seq), TraceCodec::Tile);
        }
        assert_eq!(m.len(), FRAME_TRACE_MARKS_CAPACITY);
        assert_eq!(m.stages_for(0), ClientStages::default());
        let mut a = FrameTraceMarks::default();
        a.note_ready(3, 200, TraceCodec::Tile);
        a.apply_phase(
            TracePhase::DecodeStart {
                frame_seq: 3,
                decoder: TraceDecoder::GpuTile,
            },
            220,
        );
        let mut b = FrameTraceMarks::default();
        b.note_ready(3, 210, TraceCodec::Tile);
        b.apply_phase(
            TracePhase::DecodeEnd {
                frame_seq: 3,
                decoder: TraceDecoder::GpuTile,
            },
            250,
        );
        a.merge_from(&b);
        assert_eq!(
            a.stages_for(3).decode_queue_us,
            Some(10),
            "the last tile's ready wins"
        );
        assert_eq!(a.stages_for(3).decode_us, Some(30));
        assert!(a.take_stages(3).has_any_timing());
        assert_eq!(
            a.stages_for(3),
            ClientStages::default(),
            "take removes the frame"
        );
        a.clear();
        assert!(a.is_empty());
    }

    #[test]
    fn frame_trace_marks_merge_preserves_destination_fields_across_eviction() {
        let mut dst = FrameTraceMarks::default();
        for seq in 1..=(FRAME_TRACE_MARKS_CAPACITY as u32) {
            dst.note_datagram(seq, u64::from(seq), TraceCodec::Tile);
        }
        dst.note_decode_start(1, 100, TraceDecoder::CpuTile);
        dst.note_decode_end(1, 150, TraceDecoder::CpuTile);

        let mut src = FrameTraceMarks::default();
        src.note_ready(
            FRAME_TRACE_MARKS_CAPACITY as u32 + 68,
            1_000,
            TraceCodec::Tile,
        );
        src.note_ready(1, 50, TraceCodec::Tile);
        assert!(dst.merge_from(&src));
        assert_eq!(dst.len(), FRAME_TRACE_MARKS_CAPACITY);
        assert_eq!(
            dst.stages_for(1).decode_us,
            Some(50),
            "destination timing for the reintroduced frame must survive eviction"
        );
    }

    #[test]
    fn frame_trace_marks_merge_reports_whether_anything_changed() {
        let mut dst = FrameTraceMarks::default();
        let mut src = FrameTraceMarks::default();
        src.note_ready(7, 50, TraceCodec::Tile);
        src.apply_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        assert!(dst.merge_from(&src), "a new frame changes the destination");
        assert!(
            !dst.merge_from(&src),
            "merging the same marks again changes nothing"
        );
        assert!(
            !dst.merge_from(&FrameTraceMarks::default()),
            "merging an empty table changes nothing"
        );

        let mut room = FrameTraceMarks::default();
        room.note_datagram(1, 10, TraceCodec::Tile);
        let mut incoming = FrameTraceMarks::default();
        incoming.note_ready(2, 20, TraceCodec::Tile);
        assert!(room.merge_from(&incoming));
        assert_eq!(room.len(), 2, "space available must not evict frame 1");
        assert_eq!(room.stages_for(1).codec, TraceCodec::Tile);

        let mut later = FrameTraceMarks::default();
        later.note_ready(7, 60, TraceCodec::Tile);
        later.apply_phase(
            TracePhase::DecodeEnd {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            180,
        );
        assert!(
            dst.merge_from(&later),
            "filling a previously missing mark counts as a change"
        );
        assert_eq!(dst.stages_for(7).decode_queue_us, Some(40));
        assert_eq!(dst.stages_for(7).decode_us, Some(80));
        assert!(
            !dst.merge_from(&later),
            "nothing left to fill after the first merge"
        );
    }

    #[test]
    fn trace_sample_carries_client_stages_and_enums_round_trip_names() {
        let latency = InputLatency {
            total_us: 1_000,
            server_us: 300,
            echo_source: 1,
            frame_seq: 7,
            input_echo: 900,
            stages: [100, 200],
        };
        let stages = ClientStages {
            receive_us: Some(12),
            decode_queue_us: Some(13),
            decode_us: Some(14),
            render_us: Some(15),
            present_us: Some(16),
            present_latch_us: Some(5),
            codec: TraceCodec::H264,
            decoder: TraceDecoder::WebCodecs,
        };
        let sample = TraceSample::from_latency_with_client(&latency, 2_000, stages);
        assert_eq!(sample.client, stages);
        assert_eq!(
            TraceSample::from_latency(&latency, 2_000).client,
            ClientStages::default()
        );
        for (codec, name) in [(TraceCodec::Tile, "tile"), (TraceCodec::H264, "h264")] {
            assert_eq!(codec.as_str(), name);
            assert_eq!(TraceCodec::from_str(name), Some(codec));
            assert_eq!(TraceCodec::from_u8(codec as u8), Some(codec));
        }
        for (decoder, name) in [
            (TraceDecoder::CpuTile, "cpu_tile"),
            (TraceDecoder::GpuTile, "gpu_tile"),
            (TraceDecoder::WebCodecs, "webcodecs"),
            (TraceDecoder::Ffmpeg, "ffmpeg"),
            (TraceDecoder::Gstreamer, "gstreamer"),
        ] {
            assert_eq!(decoder.as_str(), name);
            assert_eq!(TraceDecoder::from_str(name), Some(decoder));
            assert_eq!(TraceDecoder::from_u8(decoder as u8), Some(decoder));
        }
    }
}
