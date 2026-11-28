// SPDX-License-Identifier: AGPL-3.0-or-later
//! A client's DECODE_ERROR names a tile with a `u8` pair. The pair is wire
//! input, not a grid coordinate: it must never index the metrics grid unless
//! the grid has that tile, and never act on a tile the client did not name.
//!
//! Review 2026-11-25, AV-1.

use super::*;
use crate::tile::CodecState;
use crate::transport::decode_error::{DecodeErrorMsg, ERR_INDEX_OOB, ERR_THIN_UNCACHED_PALETTE};
use tokio::net::UnixStream;

const PALETTE: u8 = 5;

fn bridge() -> (IoBridge, UnixStream) {
    let (ours, peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    (IoBridge::new_with_stream_for_test(ours, server), peer)
}

fn thin_uncached(x: u8, y: u8) -> DecodeErrorMsg {
    DecodeErrorMsg {
        codec: 2,
        tile_x: x,
        tile_y: y,
        error_code: ERR_THIN_UNCACHED_PALETTE,
    }
}

fn tiny_frame_meta() -> frame::FrameMeta {
    frame::FrameMeta {
        width: 64,
        height: 64,
        stride: 64 * 4,
        timestamp_us: 0,
        capture_done_ns: 0,
        unchanged: false,
    }
}

fn finishing_tile(dirty_xy: Vec<(u32, u32)>) -> frame::InFlight {
    frame::InFlight {
        seq: 1,
        epoch: 0,
        meta: tiny_frame_meta(),
        max_dg_size: 1200,
        stage: frame::InFlightStage::FinishingTile {
            dirty_xy,
            max_frag: 1000,
            escalation_candidates: Vec::new(),
            stranded_count: 0,
            frame_palette_set_count: 0,
            trace: Default::default(),
        },
    }
}

/// The grid is empty until the first analysed frame sizes it. A DECODE_ERROR
/// that arrives before then used to index an empty Vec.
#[tokio::test]
async fn decode_error_before_the_first_frame_is_dropped_not_a_panic() {
    let (mut bridge, _peer) = bridge();
    let h = ConnectionHandle(1);
    bridge.last_hello_from = Some(h);
    assert_eq!(bridge.metrics_tracker.cols(), 0, "the grid starts empty");
    bridge.palette_table.delivered.insert(PALETTE);

    // The wire form: type 0x04, codec, tile_x, tile_y, error code 3.
    bridge.dispatch_feedback_bytes(h, &[0x04, 2, 0, 0, 3]);

    assert_eq!(bridge.decode_errors_out_of_grid, 1);
    assert!(
        bridge.palette_table.delivered.contains(PALETTE),
        "an error for a tile that does not exist acts on nothing"
    );
}

/// Oracle sweep over every coordinate the wire can carry. Every in-grid tile
/// has its own palette id, so the sweep sees which tile an error acted on, not
/// only whether one was. A tile inside the grid recovers its own palette and
/// nothing else; a tile outside it is counted and acts on nothing.
/// `(x, 0)` for `x >= 16` has the flat index `x`, which is another in-grid
/// tile: the aliasing case a sample would miss.
#[tokio::test]
async fn decode_error_never_panics_and_never_aliases_for_any_coordinate() {
    const COLS: u32 = 16;
    const ROWS: u32 = 16;
    let (mut bridge, _peer) = bridge();
    bridge.metrics_tracker.resize(COLS, ROWS);
    let id_of = |x: u32, y: u32| (y * COLS + x) as u8;
    for y in 0..ROWS {
        for x in 0..COLS {
            bridge.metrics_tracker.get_mut(x, y).codec_state = CodecState::PalRle {
                palette_id: id_of(x, y),
            };
        }
    }

    let mut recovered = 0u32;
    for y in 0..=255u8 {
        for x in 0..=255u8 {
            for id in 0..=255u8 {
                bridge.palette_table.delivered.insert(id);
            }
            bridge.handle_decode_error(thin_uncached(x, y));
            let cleared: Vec<u8> = (0..=255u8)
                .filter(|id| !bridge.palette_table.delivered.contains(*id))
                .collect();
            if u32::from(x) < COLS && u32::from(y) < ROWS {
                assert_eq!(
                    cleared,
                    vec![id_of(u32::from(x), u32::from(y))],
                    "tile ({x}, {y}) recovers its own palette and no other"
                );
                recovered += 1;
            } else {
                assert!(
                    cleared.is_empty(),
                    "tile ({x}, {y}) is not in the grid, but cleared {cleared:?}"
                );
            }
        }
    }
    assert_eq!(
        recovered,
        COLS * ROWS,
        "the sweep reached every in-grid tile"
    );
    assert_eq!(
        bridge.decode_errors_out_of_grid,
        65536 - u64::from(COLS * ROWS)
    );
}

/// The out-of-grid check is not specific to error code 3: every code is
/// counted, so the counter means the same thing whatever the client sent.
#[tokio::test]
async fn an_out_of_grid_error_is_counted_whatever_its_code() {
    let (mut bridge, _peer) = bridge();
    bridge.metrics_tracker.resize(4, 4);
    bridge.handle_decode_error(DecodeErrorMsg {
        codec: 2,
        tile_x: 4,
        tile_y: 0,
        error_code: ERR_INDEX_OOB,
    });
    assert_eq!(bridge.decode_errors_out_of_grid, 1);
    bridge.handle_decode_error(DecodeErrorMsg {
        codec: 2,
        tile_x: 3,
        tile_y: 3,
        error_code: ERR_INDEX_OOB,
    });
    assert_eq!(bridge.decode_errors_out_of_grid, 1, "tile (3, 3) exists");
}

/// An error for a tile that is in flight waits for the commit. A flood of
/// them is one entry, not one per message, and a session reset drops it: it
/// belongs to the client that sent it.
#[tokio::test]
async fn deferred_decode_errors_are_deduplicated_and_cleared_by_a_session_reset() {
    let (mut bridge, _peer) = bridge();
    let h = ConnectionHandle(1);
    bridge.last_hello_from = Some(h);
    bridge.metrics_tracker.resize(2, 2);
    bridge.metrics_tracker.get_mut(1, 1).codec_state = CodecState::PalRle {
        palette_id: PALETTE,
    };
    bridge.in_flight = Some(finishing_tile(vec![(1, 1)]));

    for _ in 0..1000 {
        bridge.handle_decode_error(thin_uncached(1, 1));
    }
    assert_eq!(
        bridge.deferred_decode_errors.len(),
        1,
        "1000 identical errors are one deferred recovery"
    );
    assert_eq!(bridge.decode_errors_out_of_grid, 0);

    bridge.fire_session_reset(h);
    assert!(
        bridge.deferred_decode_errors.is_empty(),
        "a departed client's error does not replay into the next session"
    );
}

/// Forgetting the live session drops what it deferred, too.
#[tokio::test]
async fn forgetting_the_live_session_clears_its_deferred_decode_errors() {
    let (mut bridge, _peer) = bridge();
    let h = ConnectionHandle(1);
    bridge.last_hello_from = Some(h);
    bridge.metrics_tracker.resize(2, 2);
    bridge.in_flight = Some(finishing_tile(vec![(0, 1)]));
    bridge.handle_decode_error(thin_uncached(0, 1));
    assert_eq!(bridge.deferred_decode_errors.len(), 1);

    bridge.forget_session(h);
    assert!(bridge.deferred_decode_errors.is_empty());
}

/// Another connection's departure does not drop the live session's deferral.
#[tokio::test]
async fn forgetting_another_session_keeps_the_live_sessions_deferred_errors() {
    let (mut bridge, _peer) = bridge();
    let live = ConnectionHandle(1);
    bridge.last_hello_from = Some(live);
    bridge.metrics_tracker.resize(2, 2);
    bridge.in_flight = Some(finishing_tile(vec![(0, 1)]));
    bridge.handle_decode_error(thin_uncached(0, 1));

    bridge.forget_session(ConnectionHandle(2));
    assert_eq!(bridge.deferred_decode_errors.len(), 1);
}

/// The replay checks the grid again. Production replays the moment the frame
/// ends, before another can resize the grid, so this is defence in depth: a
/// replay into a grid without the tile does nothing and is not counted as
/// client nonsense (it was in the grid when the client sent it).
#[tokio::test]
async fn a_deferred_error_replayed_into_a_smaller_grid_acts_on_nothing() {
    let (mut bridge, _peer) = bridge();
    bridge.metrics_tracker.resize(4, 4);
    bridge.metrics_tracker.get_mut(3, 3).codec_state = CodecState::PalRle {
        palette_id: PALETTE,
    };
    bridge.palette_table.delivered.insert(PALETTE);
    bridge.in_flight = Some(finishing_tile(vec![(3, 3)]));
    bridge.handle_decode_error(thin_uncached(3, 3));
    assert_eq!(bridge.deferred_decode_errors.len(), 1);

    // The grid shrinks while the frame is still being finished. Without a
    // grid check on the replay, (3, 3) is flat index 15 of a 4-entry Vec.
    bridge.metrics_tracker.resize(2, 2);
    bridge.in_flight = Some(frame::InFlight {
        stage: frame::InFlightStage::FinishingDiscard,
        ..finishing_tile(Vec::new())
    });
    bridge.on_frame_worker_message(FromWorker::Discarded { seq: 1 });

    assert!(bridge.deferred_decode_errors.is_empty(), "the replay ran");
    assert_eq!(bridge.decode_errors_out_of_grid, 0);
    assert!(
        bridge.palette_table.delivered.contains(PALETTE),
        "the replay acted on no tile"
    );
}
