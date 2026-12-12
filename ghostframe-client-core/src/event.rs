// SPDX-License-Identifier: MIT OR Apache-2.0
use ghostframe_protocol::protocol::Codec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub frame_seq: u32,
    pub tile_x: u16,
    pub tile_y: u16,
    pub pass_idx: u8,
}

/// Why a client could not decode a tile. Defined once, in
/// `ghostframe_protocol::feedback_stream`, with `TryFrom<u8>`.
pub use ghostframe_protocol::feedback_stream::DecodeErrorCode;

/// What a completed tile actually hands the GPU.
///
/// The three codecs produce genuinely different things, so this is an enum
/// rather than a byte slice plus a codec tag the consumer has to interpret.
/// `PalRle` and `Cdf53` arrive prevalidated: `reassembly.rs` computes these
/// products anyway, to drive palette state and pass coverage, and emitting
/// the raw wire bytes instead forced every consumer to redo that work.
#[derive(Debug, Clone, PartialEq)]
pub enum TileData {
    /// One BGRA quad, expanded to the full tile by the shader.
    Solid([u8; 4]),
    /// `indices` is 512 bytes: two 4-bit palette indices per byte, low
    /// nibble first. The palette itself arrives separately as
    /// `Event::PaletteUpdated` — the GPU upload path never reads an upsert
    /// from here.
    PalRle {
        palette_id: u8,
        count: u8,
        indices: Vec<u8>,
        /// The payload's flags byte as the server encoded it (bit 0 =
        /// bundled, bit 1 = indices-raw). Forwarded verbatim so a consumer
        /// can assert on what was on the wire rather than on the client's
        /// re-derivation of it.
        wire_flags: u8,
    },
    /// `bit_planes` is 384 bytes: 3 channels x 128, packed B, G, R.
    Cdf53 {
        pass_idx: u8,
        bit_planes: Vec<u8>,
        /// The tile's `present_passes` bitmap, `Some` only on pass 0 (the
        /// only pass that carries it on the wire).
        ///
        /// Forwarded to the consumer rather than kept internal because the
        /// browser's GPU decoder needs it: without the bitmap it derives its
        /// pass count as `max(pass_idx + 1)`, which treats a *skipped
        /// trailing* bit-plane as "not yet decoded" instead of "known zero"
        /// and adds a midpoint correction that should not be there. Measured
        /// at 16/255 per channel on flat content -- see
        /// `tests/oracle_gpu_sparse.rs`.
        present_passes: Option<u16>,
        /// This pass starts a new generation of the tile: whatever was
        /// accumulated for it must be dropped first. Usually the generation
        /// number says so already, but it is 4 bits and wraps, and only the
        /// core's coverage state (which also tracks `frame_seq`) can tell a
        /// new generation that reuses the held number from the held one.
        new_generation: bool,
    },
    /// A validated but still RLE-coded CDF 5/3 pass, produced instead of
    /// `Cdf53` when [`crate::ClientConfig::cdf53_wire`] is on, so the thread
    /// that validates it need not expand it. Everything but the planes is as
    /// in `Cdf53`; a [`crate::TileDecoder`] turns this into a `Cdf53`
    /// (`crate::cdf53_prevalidate::decode_cdf53_wire`) before anything else
    /// sees it. Never produced by default.
    Cdf53Wire {
        pass_idx: u8,
        /// The three `[u16 LE len][rle]` channel blocks, B, G, R: pass 0's
        /// bitmap prefix and any trailing bytes are cut. Each expands to
        /// exactly 128 bytes, which validation checked.
        streams: Vec<u8>,
        present_passes: Option<u16>,
        new_generation: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Fully decoded 32x32 RGBA tile, RGBA byte order. For
    /// `Codec::Solid`/`PalRle`/`Cdf53` this is always 4096 bytes (32*32*4).
    TileReady {
        frame_seq: u32,
        tile_x: u16,
        tile_y: u16,
        rgba: Vec<u8>,
    },
    FrameDimensions {
        width: u32,
        height: u32,
    },
    /// Complete H.264 access unit — platform decodes (WebCodecs / ffmpeg).
    ///
    /// `timestamp_us` is the frame's capture time on the server's clock
    /// (FRAME_INFO `capture_us`, u32 microseconds, wrapping about every 71.6
    /// minutes), or `frame_seq` when the frame's FRAME_INFO has not arrived:
    /// FRAME_INFO is best effort. It is for measurement and presentation
    /// pacing, never for ordering or for matching a decoder's output to its
    /// input: it wraps, it is not strictly increasing, and it can repeat.
    /// Decoders tag chunks with `frame_seq` for that.
    NeedsH264 {
        frame_seq: u32,
        timestamp_us: u32,
        is_keyframe: bool,
        /// `frame_seq` this frame predicts from; 0 and meaningless when
        /// `flags` has `FRAME_FLAG_NO_REF` (an IDR, or the sender did not say).
        ref_frame_seq: u32,
        /// `FRAME_FLAG_*` bits of the frame header.
        flags: u8,
        /// Long-term slot indices (bits 0-1 mark, bits 2-3 target).
        slots: u8,
        /// The decoder must be reset before it decodes this access unit: it
        /// is an IDR, or the gate was reset since the last frame it fed. The
        /// gate is the only thing that asks for a decoder reset.
        reset_decoder: bool,
        payload: Vec<u8>,
    },
    DecodeError {
        codec: Codec,
        tile_x: u16,
        tile_y: u16,
        code: DecodeErrorCode,
    },
    /// A reassembled, parity-recovered, prevalidated, generation-checked tile
    /// pass — but NOT decoded. Emitted instead of `TileReady` when
    /// `TileDelivery::Payload` is configured, so a GPU decoder can take it.
    TilePayload {
        frame_seq: u32,
        tile_x: u16,
        tile_y: u16,
        /// Tile generation, for superseding. Stays on the event rather than
        /// in `TileData`: superseding is codec-independent.
        generation: u16,
        data: TileData,
    },
    /// A palette slot changed. Only emitted under `TileDelivery::Payload`:
    /// under `Decoded` the core applies the palette itself and the consumer
    /// never needs to see it.
    ///
    /// Colours are BGRA, matching the wire and the palette table.
    PaletteUpdated {
        palette_id: u8,
        colors: Vec<[u8; 4]>,
    },
    /// FRAME_INFO named an input this frame answers (spec 8). Rides ahead of
    /// the frame's content in the stream; a platform feeds it to an
    /// [`crate::echo::EchoTracker`] and reads the latency when the content is
    /// presented.
    InputEcho(crate::echo::FrameEcho),
    /// The server has dropped this session and said why. Terminal: no
    /// further frames will arrive.
    Evicted {
        reason: ghostframe_protocol::eviction::EvictionReason,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum PollOutput {
    /// Send as a QUIC/WebTransport datagram (ACK batches, NACK envelopes).
    Datagram(Vec<u8>),
    /// Send on the bidirectional feedback stream (Hello, DecodeError, ...).
    Stream(Vec<u8>),
    /// Bytes for the second, tagged bidirectional stream (rev 6 repair status:
    /// RECOVERED / CONTENT_REJECTED / DECLINED). The first chunk starts with
    /// `STREAM_KIND_REPAIR_STATUS`.
    RepairStatus(Vec<u8>),
}
