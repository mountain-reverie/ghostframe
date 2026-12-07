// SPDX-License-Identifier: AGPL-3.0-or-later
//! Deterministic instruction-count tracking for protocol primitives.
//!
//! gungraun runs each function under valgrind --tool=callgrind and
//! reports instruction counts that don't vary between runs — perfect for
//! catching regressions in CI without flakiness.
//!
//! Codecs with non-deterministic codepaths (VA-API, GPU compute) are NOT
//! benchmarked here — they go in `codec_latency.rs` under Criterion.
//!
//! Note: the fragment/FEC benches allocate output Vecs inside the measured
//! body. This is intentional — the goal is to detect regressions in the
//! full call cost including allocator pressure. If a future change wants
//! to isolate the serialization kernel from allocation cost, switch to
//! `#[bench::name(setup_fn())]` per the gungraun setup-fn pattern.

use gungraun::{library_benchmark, library_benchmark_group, main};

use ghostframe_lib::bench_api::protocol::{
    Codec, DATAGRAM_HEADER_SIZE, DatagramHeader, FRAME_HEADER_SIZE, FrameHeader, MAX_TILE_PAYLOAD,
    TILE_HEADER_SIZE, TileFragmentInputs, TileHeader, fragment_frame, fragment_tile,
    max_fragment_payload,
};

#[library_benchmark]
fn datagram_header_encode_decode() {
    let h = DatagramHeader {
        frame_seq: 1024,
        frag_idx: 3,
        frag_total: 8,
        wire_seq: 0,
        timestamp_us: 16_666,
    };
    let mut buf = Vec::with_capacity(DATAGRAM_HEADER_SIZE);
    h.encode(&mut buf);
    std::hint::black_box(DatagramHeader::decode(&buf).unwrap());
}

#[library_benchmark]
fn frame_header_encode_decode() {
    let h = FrameHeader {
        frame_seq: 1024,
        frag_idx: 3,
        frag_total: 8,
        wire_seq: u32::MAX,
        timestamp_us: 16_666,
        flags: 1,
        slots: 0,
        ref_frame_seq: u32::MAX,
    };
    let mut buf = Vec::with_capacity(FRAME_HEADER_SIZE);
    h.encode(&mut buf);
    std::hint::black_box(FrameHeader::decode(&buf).unwrap());
}

#[library_benchmark]
fn tile_header_encode_decode() {
    let h = TileHeader {
        tile_x: 7,
        tile_y: 3,
        codec: Codec::H264,
        lz4: false,
        generation: 1,
        pass: 0,
        payload_len: 1024,
        repaint: false,
    };
    let mut buf = Vec::with_capacity(TILE_HEADER_SIZE);
    h.encode(&mut buf);
    std::hint::black_box(TileHeader::decode(&buf).unwrap());
}

#[library_benchmark]
fn fragment_tile_max() {
    // A tile is one datagram: `fragment_tile` refuses more than
    // MAX_TILE_PAYLOAD (a 4 KiB payload used to be accepted and now panics the
    // bench), so measure the largest payload it takes.
    let payload = vec![0u8; MAX_TILE_PAYLOAD];
    let max = max_fragment_payload(1200);
    let inputs = TileFragmentInputs {
        frame_seq: 0,
        tile_x: 0,
        tile_y: 0,
        codec: Codec::H264,
        generation: 0,
        pass: 0,
        timestamp_us: 0,
        repaint: false,
    };
    std::hint::black_box(fragment_tile(&inputs, &payload, max).unwrap());
}

#[library_benchmark]
fn fragment_frame_64kb() {
    let payload = vec![0u8; 65536];
    std::hint::black_box(fragment_frame(0u32, 0u32, false, &payload, 1186).unwrap());
}

library_benchmark_group!(
    name = protocol;
    benchmarks =
        datagram_header_encode_decode,
        frame_header_encode_decode,
        tile_header_encode_decode,
        fragment_tile_max,
        fragment_frame_64kb,
);

main!(library_benchmark_groups = protocol);
