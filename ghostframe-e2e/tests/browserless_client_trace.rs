// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browserless coverage for the client-side trace stages the harness runs:
//! transport receive/reassembly and, for the decoded tile path, the core's
//! inline tile decode marks. Renderer/present stages are covered by the
//! native and browser client tests; the browserless harness has no renderer.

use std::time::Duration;

use ghostframe_client_core::Event as CoreEvent;
use ghostframe_client_core::trace::{TraceCodec, TraceDecoder};
use ghostframe_client_net::ClientNetEvent;
use ghostframe_e2e::harness::browserless::{
    BrowserlessScene, DEFAULT_CADENCE_US, FrameScript, H264Load, LinkOverrides, RunOptions,
    SceneLoad, run_browserless_with_options,
};
use ghostframe_e2e::harness::h264_scene::pcm_load;
use ghostframe_e2e::harness::load_profile::gradient_tile;
use ghostframe_e2e::harness::scene_tiles::TileSpec;
use ghostframe_e2e::netsim::{Bottleneck, CapTimeline, NetProfile};
use ghostframe_lib::harness_api::h264_harness::PcmMode;

async fn run(
    scene: BrowserlessScene,
) -> anyhow::Result<ghostframe_e2e::harness::browserless::BrowserlessResult> {
    run_with_trace(scene, true).await
}

async fn run_with_trace(
    scene: BrowserlessScene,
    trace_client: bool,
) -> anyhow::Result<ghostframe_e2e::harness::browserless::BrowserlessResult> {
    let links = LinkOverrides {
        c2s: Some(scene.net.clone()),
        s2c: Some(scene.net.clone()),
        ..Default::default()
    };
    run_browserless_with_options(
        scene,
        links,
        RunOptions {
            trace_client,
            ..Default::default()
        },
    )
    .await
}

fn tile_scene() -> BrowserlessScene {
    BrowserlessScene {
        seed: 0x7E57_0001,
        datagram_send_buffer_bytes: None,
        tick_budget_floor_bytes: None,
        load: SceneLoad::Script(vec![FrameScript {
            tiles: vec![(
                (0, 0),
                TileSpec::Solid {
                    bgra: [10, 20, 30, 255],
                },
            )],
        }]),
        cadence_us: DEFAULT_CADENCE_US,
        net: NetProfile::perfect(),
        drops: Default::default(),
        duration: Duration::from_secs(2),
        grid_cols: 4,
        grid_rows: 4,
    }
}

fn first_tile_frame(r: &ghostframe_e2e::harness::browserless::BrowserlessResult) -> Option<u32> {
    r.events.iter().find_map(|e| match e {
        ClientNetEvent::Core(CoreEvent::TileReady { frame_seq, .. })
        | ClientNetEvent::Core(CoreEvent::TilePayload { frame_seq, .. }) => Some(*frame_seq),
        _ => None,
    })
}

#[tokio::test(start_paused = true)]
async fn tile_scene_captures_client_receive_and_inline_decode_marks() {
    let scene = tile_scene();
    let result = run(scene).await.expect("tile trace scene");
    let seq = first_tile_frame(&result).expect("premise: tile content reached the client");
    let stages = result.client_trace_marks.stages_for(seq);
    assert_eq!(stages.codec, TraceCodec::Tile);
    assert!(
        stages.receive_us.is_some(),
        "client.receive must be recorded for tile frame {seq}: {stages:?}"
    );
    assert_eq!(stages.decoder, TraceDecoder::CpuTile);
    assert!(
        stages.decode_us.is_some(),
        "the browserless client decodes tiles inline: {stages:?}"
    );
}

/// The stages of a frame of many tiles are non-zero, and receive covers the
/// whole frame: 64 CDF 5/3 tiles over 2 Mbit/s take many milliseconds to
/// arrive, where timing the first tile alone reports none of it.
#[tokio::test(start_paused = true)]
async fn a_many_tile_frame_has_non_zero_receive_and_decode() {
    let mut scene = tile_scene();
    (scene.grid_cols, scene.grid_rows) = (8, 8);
    scene.load = SceneLoad::Script(vec![FrameScript {
        tiles: (0..64u8)
            .map(|i| {
                let (x, y) = (i % 8, i / 8);
                let bgra = gradient_tile(0, x, y);
                ((x, y), TileSpec::Cdf53 { bgra })
            })
            .collect(),
    }]);
    scene.net = NetProfile {
        // Bytes per second.
        cap: CapTimeline::constant(250_000),
        bottleneck: Some(Bottleneck::wifi()),
        ..NetProfile::perfect()
    };
    let result = run(scene).await.expect("many-tile trace scene");
    let seq = first_tile_frame(&result).expect("premise: tile content reached the client");
    let stages = result.client_trace_marks.stages_for(seq);
    assert!(
        stages.receive_us.is_some_and(|us| us > 5_000),
        "receive must run to the frame's last tile: {stages:?}"
    );
    assert!(
        stages.decode_us.is_some_and(|us| us > 0),
        "a CDF 5/3 reconstruction takes time: {stages:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn client_stage_marks_stay_empty_when_capture_is_off() {
    let result = run_with_trace(tile_scene(), false)
        .await
        .expect("tile scene with capture off");
    let seq = first_tile_frame(&result).expect("premise: tile content reached the client");
    let stages = result.client_trace_marks.stages_for(seq);
    assert!(
        stages.receive_us.is_none()
            && stages.decode_queue_us.is_none()
            && stages.decode_us.is_none()
            && stages.render_us.is_none()
            && stages.present_us.is_none()
            && stages.present_latch_us.is_none()
            && stages.codec == TraceCodec::Unknown
            && stages.decoder == TraceDecoder::Unknown,
        "capture off must expose no client stage fields: {stages:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn h264_scene_captures_client_receive_marks_for_the_h264_codec() {
    let mut load: H264Load = pcm_load(PcmMode::RefManager);
    load.pcm_rate_policy = false;
    load.pcm_rate_model = None;
    let scene = BrowserlessScene {
        seed: 0x7E57_0002,
        datagram_send_buffer_bytes: None,
        tick_budget_floor_bytes: None,
        load: SceneLoad::H264(load),
        cadence_us: DEFAULT_CADENCE_US,
        net: NetProfile::perfect(),
        drops: Default::default(),
        duration: Duration::from_secs(2),
        grid_cols: 4,
        grid_rows: 4,
    };
    let result = run(scene).await.expect("h264 trace scene");
    let seq = result
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            ClientNetEvent::Core(CoreEvent::NeedsH264 { frame_seq, .. }) => Some(*frame_seq),
            _ => None,
        })
        .expect("premise: an H.264 access unit completed");
    let stages = result.client_trace_marks.stages_for(seq);
    assert_eq!(stages.codec, TraceCodec::H264);
    assert!(
        stages.receive_us.is_some(),
        "client.receive must be recorded for H.264 frame {seq}: {stages:?}"
    );
    assert_eq!(
        stages.decoder,
        TraceDecoder::Unknown,
        "browserless has no platform decoder; decode/render/present are covered natively/wasm"
    );
}
