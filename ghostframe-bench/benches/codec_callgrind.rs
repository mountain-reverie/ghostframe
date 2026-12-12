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

use ghostframe_lib::bench_api::protocol::{Codec, MAX_TILE_PAYLOAD, fragment_frame};
use ghostframe_lib::bench_api::record::{H264Fragment, TileRecord, parse_record};

#[library_benchmark]
fn h264_fragment_record_encode_decode() {
    let payload = [0u8; 64];
    let r = H264Fragment {
        flags: 0x81, // IDR | NO_REF
        slots: 0,
        frame_seq: 1024,
        frag_idx: 3,
        frag_total: 8,
        ref_frame_seq: 0,
        payload: &payload,
    };
    std::hint::black_box(parse_record(&r.encode()).unwrap());
}

#[library_benchmark]
fn tile_record_encode_decode() {
    let payload = [0u8; 64];
    let r = TileRecord {
        codec: Codec::H264,
        repaint: false,
        pass: 0,
        frame_seq: 1024,
        tile_x: 7,
        tile_y: 3,
        generation: 1,
        payload: &payload,
    };
    std::hint::black_box(parse_record(&r.encode()).unwrap());
}

#[library_benchmark]
fn tile_record_max() {
    // A tile is one record: the largest payload the protocol takes.
    let payload = vec![0u8; MAX_TILE_PAYLOAD];
    let r = TileRecord {
        codec: Codec::H264,
        repaint: false,
        pass: 0,
        frame_seq: 0,
        tile_x: 0,
        tile_y: 0,
        generation: 0,
        payload: &payload,
    };
    std::hint::black_box(r.encode());
}

#[library_benchmark]
fn fragment_frame_64kb() {
    let payload = vec![0u8; 65536];
    std::hint::black_box(fragment_frame(0u32, false, &payload, 1186).unwrap());
}

library_benchmark_group!(
    name = protocol;
    benchmarks =
        h264_fragment_record_encode_decode,
        tile_record_encode_decode,
        tile_record_max,
        fragment_frame_64kb,
);

main!(library_benchmark_groups = protocol);
