// SPDX-License-Identifier: MIT OR Apache-2.0
//! Core client stage capture from received datagrams and inline tile decode.

use ghostframe_client_core::trace::{ClientStages, TraceCodec, TraceDecoder, TracePhase};
use ghostframe_client_core::{ClientConfig, ClientCore, Event, TileDelivery, frame_one};
use ghostframe_protocol::protocol::{Codec, FRAME_FLAG_IDR};
use ghostframe_protocol::record::{H264Fragment, TileRecord};

#[test]
fn tile_frame_marks_receive_and_ready_only_when_capturing() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    let tile = TileRecord {
        codec: Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: 5,
        tile_x: 0,
        tile_y: 0,
        generation: 1,
        payload: &[1, 2, 3, 4],
    };
    let datagram = frame_one(tile.encode());
    core.handle_datagram(&datagram, 100);
    assert_eq!(core.trace_marks().len(), 0, "off records no marks");

    core.set_trace_capture(true);
    let events = core.handle_datagram(&datagram, 200);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, Event::TileReady { frame_seq: 5, .. }))
    );
    let s = core.trace_marks().stages_for(5);
    assert_eq!(s.codec, TraceCodec::Tile);
    assert_eq!(
        s.receive_us,
        Some(0),
        "a single-datagram tile frame readies immediately"
    );
}

#[test]
fn h264_assembly_completion_marks_ready_with_a_measured_receive_span() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    core.set_trace_capture(true);
    let first = H264Fragment {
        flags: FRAME_FLAG_IDR,
        slots: 0,
        frame_seq: 9,
        frag_idx: 0,
        frag_total: 2,
        ref_frame_seq: 0,
        payload: &[0x11],
    };
    let second = H264Fragment {
        flags: FRAME_FLAG_IDR,
        slots: 0,
        frame_seq: 9,
        frag_idx: 1,
        frag_total: 2,
        ref_frame_seq: 0,
        payload: &[0x22],
    };
    core.handle_datagram(&frame_one(first.encode()), 500);
    assert_eq!(
        core.trace_marks().stages_for(9).receive_us,
        None,
        "incomplete fragment assembly has no ready mark"
    );
    let events = core.handle_datagram(&frame_one(second.encode()), 540);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, Event::NeedsH264 { frame_seq: 9, .. }))
    );
    let s = core.trace_marks().stages_for(9);
    assert_eq!(s.codec, TraceCodec::H264);
    assert_eq!(s.receive_us, Some(40));
}

#[test]
fn inline_tile_decode_marks_cpu_decode_for_valid_solid_tile() {
    let mut core = ClientCore::new(
        ClientConfig {
            tile_delivery: TileDelivery::Decoded,
            ..Default::default()
        },
        0,
    );
    core.set_trace_capture(true);
    let tile = TileRecord {
        codec: Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: 6,
        tile_x: 0,
        tile_y: 0,
        generation: 1,
        payload: &[1, 2, 3, 4],
    };
    let events = core.handle_datagram(&frame_one(tile.encode()), 700);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, Event::TileReady { frame_seq: 6, .. }))
    );
    let s = core.trace_marks().stages_for(6);
    assert_eq!(s.decoder, TraceDecoder::CpuTile);
    assert!(
        s.decode_us.is_some(),
        "inline decode must record a measured decode interval"
    );
}

#[test]
fn capture_marks_span_the_32_bit_microsecond_boundary() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    core.set_trace_capture(true);
    let first = H264Fragment {
        flags: FRAME_FLAG_IDR,
        slots: 0,
        frame_seq: 12,
        frag_idx: 0,
        frag_total: 2,
        ref_frame_seq: 0,
        payload: &[0x11],
    };
    let second = H264Fragment {
        flags: FRAME_FLAG_IDR,
        slots: 0,
        frame_seq: 12,
        frag_idx: 1,
        frag_total: 2,
        ref_frame_seq: 0,
        payload: &[0x22],
    };
    let start = u64::from(u32::MAX) - 10;
    core.handle_datagram(&frame_one(first.encode()), start);
    core.handle_datagram(&frame_one(second.encode()), start + 20);
    assert_eq!(core.trace_marks().stages_for(12).receive_us, Some(20));
}

#[test]
fn apply_trace_phase_is_ignored_while_capture_is_off() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    core.apply_trace_phase(
        TracePhase::DecodeStart {
            frame_seq: 1,
            decoder: TraceDecoder::CpuTile,
        },
        10,
    );
    assert!(core.trace_marks().is_empty());
    assert_eq!(core.trace_marks().stages_for(1), ClientStages::default());

    core.set_trace_capture(true);
    core.apply_trace_phase(
        TracePhase::DecodeEnd {
            frame_seq: 1,
            decoder: TraceDecoder::CpuTile,
        },
        20,
    );
    let s = core.trace_marks().stages_for(1);
    assert_eq!(s.decoder, TraceDecoder::CpuTile);
    assert_eq!(
        s.decode_us, None,
        "missing start is omitted, not zero-filled"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn trace_generation_catches_disable_and_reenable_between_checks() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    let start = core.trace_generation();
    core.set_trace_capture(true);
    let on = core.trace_generation();
    assert_ne!(on, start);
    core.set_trace_capture(false);
    core.set_trace_capture(true);
    assert_ne!(core.trace_generation(), on, "off/on is a new window");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn trace_mark_generation_follows_the_shared_epoch_on_each_write() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    let epoch = Arc::new(AtomicU64::new(0));
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    core.set_trace_capture(true);
    core.set_trace_mark_epoch_source(Arc::clone(&epoch));
    core.apply_trace_phase(
        TracePhase::DecodeStart {
            frame_seq: 1,
            decoder: TraceDecoder::CpuTile,
        },
        100,
    );
    // A clear lands while the marker is holding old-window state. The next
    // write sees the new generation, drops the old start, and its own mark
    // survives in the new window.
    epoch.store(1, Ordering::Release);
    core.apply_trace_phase(
        TracePhase::DecodeEnd {
            frame_seq: 1,
            decoder: TraceDecoder::CpuTile,
        },
        150,
    );
    assert_eq!(
        core.trace_marks().stages_for(1).decode_us,
        None,
        "an old-window start must not pair with a new-window end"
    );
    core.apply_trace_phase(
        TracePhase::DecodeStart {
            frame_seq: 2,
            decoder: TraceDecoder::CpuTile,
        },
        200,
    );
    core.apply_trace_phase(
        TracePhase::DecodeEnd {
            frame_seq: 2,
            decoder: TraceDecoder::CpuTile,
        },
        260,
    );
    assert_eq!(core.trace_marks().stages_for(2).decode_us, Some(60));
    assert_eq!(
        core.trace_marks().len(),
        2,
        "frame 1 keeps its new-window end mark and frame 2 is retained"
    );
    assert_eq!(core.trace_marks().stages_for(1).decode_us, None);
}
