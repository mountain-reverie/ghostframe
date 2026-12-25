// SPDX-License-Identifier: AGPL-3.0-or-later
//! The feedback-stream codecs live in `ghostframe-protocol` since review
//! These tests pin what `IoBridge` does with them: the
//! bytes a client's encoder writes reach the right handler, and the
//! `error_code` byte is read through the shared `DecodeErrorCode` mapping, not
//! a copy of its numbers.

use super::*;
use crate::tile::CodecState;
use crate::transport::decode_error::DecodeErrorCode;
use ghostframe_protocol::feedback_stream::DecodeErrorMsg;
use tokio::net::UnixStream;

fn bridge() -> (IoBridge, UnixStream) {
    let (ours, peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    (IoBridge::new_with_stream_for_test(ours, server), peer)
}

fn in_flight_tile() -> InFlight {
    InFlight {
        seq: 1,
        epoch: 0,
        meta: frame::FrameMeta {
            width: 64,
            height: 64,
            stride: 64 * 4,
            timestamp_us: 0,
            capture_done_ns: 0,
            capture_start_ns: 0,
            input_echo: None,
            unchanged: false,
        },
        max_dg_size: 1200,
        stage: frame::InFlightStage::FinishingTile {
            solid_colors: HashMap::new(),
            dirty_xy: vec![(1, 1)],
            max_frag: 1000,
            escalation_candidates: Vec::new(),
            stranded_count: 0,
            frame_palette_set_count: 0,
            trace: Default::default(),
        },
    }
}

/// For every possible `error_code` byte, sent as the protocol encoder writes
/// it, exactly the two codes the server recovers from (an uncached palette and
/// an out-of-range index) make it act on the tile. A tile in flight makes the
/// action observable without any codec state: the recovery is deferred.
/// Undefined bytes are counted and ignored, as are the defined log-only codes.
#[tokio::test]
async fn only_the_two_recoverable_codes_act_on_the_tile() {
    let recoverable = [
        DecodeErrorCode::ThinUncachedPalette,
        DecodeErrorCode::IndexOob,
    ];
    let mut acted = 0;
    for error_code in 0..=u8::MAX {
        let (mut bridge, _peer) = bridge();
        let h = ConnectionHandle(1);
        bridge.sessions.last_hello_from = Some(h);
        bridge.tile.metrics_tracker.resize(2, 2);
        bridge.tile.metrics_tracker.get_mut(1, 1).codec_state =
            CodecState::PalRle { palette_id: 5 };
        bridge.frame_path.in_flight = Some(in_flight_tile());

        let mut wire = Vec::new();
        DecodeErrorMsg {
            codec: 2,
            tile_x: 1,
            tile_y: 1,
            error_code,
        }
        .encode(&mut wire);
        bridge.dispatch_feedback_bytes(h, &wire);

        assert_eq!(
            bridge.inbound_diag.decode_errors_received, 1,
            "code {error_code}: every error is counted"
        );
        let expect = DecodeErrorCode::try_from(error_code)
            .map(|c| recoverable.contains(&c))
            .unwrap_or(false);
        assert_eq!(
            bridge.frame_path.deferred_decode_errors.contains(&(1, 1)),
            expect,
            "code {error_code}"
        );
        acted += usize::from(expect);
    }
    assert_eq!(acted, recoverable.len(), "the probe reached both codes");
}
