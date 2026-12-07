// SPDX-License-Identifier: AGPL-3.0-or-later
//! Throughput of CPU-only pipeline primitives that run on every frame:
//!  * `DirtyTracker::update` (tile diff)
//!  * `protocol::fragment_tile` and `fragment_frame` (MTU split)
//!
//! These have no GPU dependency, so they run on every CI machine.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

use ghostframe_lib::bench_api::protocol::{
    Codec, TileFragmentInputs, fragment_frame, fragment_tile, max_fragment_payload,
};
use ghostframe_lib::bench_api::{BPP, DirtyTracker, TILE_SIZE};

const FRAME_SIZES: &[(u32, u32)] = &[
    (640, 480),   // small
    (1280, 720),  // 720p
    (1920, 1080), // 1080p
];

fn make_frame(w: u32, h: u32) -> Vec<u8> {
    // Cheap deterministic pattern — a packed BGRA frame of size w×h.
    let mut state: u32 = 0xDECAFBAD;
    let mut buf = vec![0u8; (w * h * BPP) as usize];
    for chunk in buf.chunks_exact_mut(4) {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        chunk.copy_from_slice(&state.to_le_bytes());
        chunk[3] = 0xFF;
    }
    buf
}

fn bench_dirty_tracker(c: &mut Criterion) {
    let mut group = c.benchmark_group("dirty_tracker");
    for &(w, h) in FRAME_SIZES {
        let frame = make_frame(w, h);
        group.throughput(Throughput::Bytes(frame.len() as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{w}x{h}")),
            &frame,
            |b, f| {
                let cols = w.div_ceil(TILE_SIZE);
                let rows = h.div_ceil(TILE_SIZE);
                let mut tracker = DirtyTracker::new(cols, rows);
                // Settle the tracker so we measure the steady-state path,
                // not the all-dirty first frame.
                let _ = tracker.update(f, w * BPP, w, h);
                b.iter(|| {
                    black_box(tracker.update(f, w * BPP, w, h));
                });
            },
        );
    }
    group.finish();
}

fn bench_fragment_tile(c: &mut Criterion) {
    let mut group = c.benchmark_group("fragment_tile");
    let payload_sizes = [256usize, 1024, 4096, 16384];
    for &n in &payload_sizes {
        let payload = vec![0u8; n];
        group.throughput(Throughput::Bytes(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &payload, |b, p| {
            let max_payload = max_fragment_payload(1200);
            let inputs = TileFragmentInputs {
                repaint: false,
                frame_seq: 0,
                tile_x: 0,
                tile_y: 0,
                codec: Codec::H264,
                generation: 0,
                pass: 0,
                timestamp_us: 0,
            };
            b.iter(|| {
                black_box(fragment_tile(&inputs, p, max_payload).unwrap());
            });
        });
    }
    group.finish();
}

fn bench_fragment_frame(c: &mut Criterion) {
    let mut group = c.benchmark_group("fragment_frame");
    let payload_sizes = [4096usize, 32768, 131072];
    for &n in &payload_sizes {
        let payload = vec![0u8; n];
        group.throughput(Throughput::Bytes(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &payload, |b, p| {
            b.iter(|| {
                black_box(fragment_frame(0u32, 0u32, false, p, 1186).unwrap());
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_dirty_tracker,
    bench_fragment_tile,
    bench_fragment_frame
);
criterion_main!(benches);
