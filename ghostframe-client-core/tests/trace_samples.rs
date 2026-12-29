// SPDX-License-Identifier: MIT OR Apache-2.0
//! Core trace sample capture: off by default, preserved echo fields, bounded
//! ring and clear-on-disable.

use ghostframe_client_core::echo::{EchoTracker, FrameEcho, InputLatency};
use ghostframe_client_core::trace::{
    ClientStages, TRACE_RING_CAPACITY, TraceDecoder, TracePhase, TraceSample,
};
use ghostframe_client_core::{ClientConfig, ClientCore};

fn offered_latency() -> InputLatency {
    let mut tracker = EchoTracker::default();
    tracker.note(FrameEcho {
        frame_seq: 17,
        input_echo: 1_000,
        stages: [300, 200],
        echo_source: 1,
    });
    tracker.content_applied(17);
    tracker.presented(25_000).remove(0)
}

#[test]
fn trace_capture_off_records_nothing_and_turning_off_clears() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    let latency = offered_latency();
    core.record_trace_sample(latency, 25_000);
    assert!(core.trace_samples().is_empty(), "off is the default");

    core.set_trace_capture(true);
    core.record_trace_sample(latency, 25_000);
    assert_eq!(
        core.trace_samples(),
        &[TraceSample {
            frame_seq: 17,
            input_echo: 1_000,
            echo_source: 1,
            total_us: 24_000,
            server_us: 500,
            stages: [300, 200],
            captured_at_us: 1_000,
            presented_at_us: 25_000,
            client: ClientStages::default(),
        }]
    );

    core.clear_trace_samples();
    assert!(core.trace_samples().is_empty(), "clear empties the ring");
    core.set_trace_capture(true);
    core.record_trace_sample(latency, 25_000);
    core.set_trace_capture(false);
    assert!(
        core.trace_samples().is_empty(),
        "turning capture off clears the ring"
    );
    core.record_trace_sample(latency, 30_000);
    assert!(core.trace_samples().is_empty(), "and stops recording");
}

#[test]
fn captured_at_subtracts_total_us_from_presentation_clock() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    core.set_trace_capture(true);
    let latency = InputLatency {
        total_us: 4_500,
        server_us: 1_000,
        echo_source: 1,
        frame_seq: 9,
        input_echo: 123,
        stages: [500, 700],
    };
    core.record_trace_sample(latency, 31_000);
    let sample = core.trace_samples()[0];
    assert_eq!(sample.input_echo, 123);
    assert_eq!(sample.captured_at_us, 26_500);
    assert_eq!(sample.presented_at_us, 31_000);
}

#[test]
fn trace_ring_is_bounded_and_keeps_the_newest_samples() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    core.set_trace_capture(true);
    for frame_seq in 0..(TRACE_RING_CAPACITY as u32 + 7) {
        core.record_trace_sample(
            InputLatency {
                total_us: 100 + frame_seq,
                server_us: 20,
                echo_source: 0,
                frame_seq,
                input_echo: 1_000 + frame_seq,
                stages: [10, 10],
            },
            5_000,
        );
    }
    assert_eq!(core.trace_samples().len(), TRACE_RING_CAPACITY);
    assert_eq!(core.trace_samples()[0].frame_seq, 7, "oldest dropped");
    assert_eq!(
        core.trace_samples()[TRACE_RING_CAPACITY - 1].frame_seq,
        TRACE_RING_CAPACITY as u32 + 6,
        "newest kept last"
    );
}

#[test]
fn recorded_sample_carries_stages_taken_from_marks() {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    core.set_trace_capture(true);
    core.apply_trace_phase(
        TracePhase::DecodeStart {
            frame_seq: 17,
            decoder: TraceDecoder::CpuTile,
        },
        10_100,
    );
    core.apply_trace_phase(
        TracePhase::DecodeEnd {
            frame_seq: 17,
            decoder: TraceDecoder::CpuTile,
        },
        10_200,
    );
    let latency = offered_latency();
    core.record_trace_sample(latency, 25_000);
    assert_eq!(core.trace_samples()[0].client.decode_us, Some(100));
    assert_eq!(
        core.trace_samples()[0].client.decoder,
        TraceDecoder::CpuTile
    );
    assert_eq!(
        core.trace_marks().stages_for(17),
        ClientStages::default(),
        "sample takes the mark record so it cannot feed a later sample"
    );

    core.clear_trace_samples();
    assert_eq!(core.trace_marks().len(), 0);
    core.set_trace_capture(true);
    core.apply_trace_phase(TracePhase::RenderStart { frame_seq: 1 }, 1);
    core.set_trace_capture(false);
    assert_eq!(core.trace_marks().len(), 0);
    assert_eq!(core.trace_samples().len(), 0);
}
