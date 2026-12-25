// SPDX-License-Identifier: AGPL-3.0-or-later
//! A client's DECODE_ERROR names a tile with a `u8` pair. The pair is wire
//! input, not a grid coordinate: it must never index the metrics grid unless
//! the grid has that tile, and never act on a tile the client did not name.
//!

use super::*;
use crate::tile::CodecState;
use crate::transport::decode_error::{DecodeErrorCode, DecodeErrorMsg};
use crate::transport::reliable_emitter::EmitKey;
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
        tile_x: u16::from(x),
        tile_y: u16::from(y),
        error_code: DecodeErrorCode::ThinUncachedPalette as u8,
    }
}

fn tiny_frame_meta() -> frame::FrameMeta {
    frame::FrameMeta {
        width: 64,
        height: 64,
        stride: 64 * 4,
        timestamp_us: 0,
        capture_done_ns: 0,
        capture_start_ns: 0,
        input_echo: None,
        unchanged: false,
    }
}

fn finishing_tile(dirty_xy: Vec<(u32, u32)>) -> InFlight {
    InFlight {
        seq: 1,
        epoch: 0,
        meta: tiny_frame_meta(),
        max_dg_size: 1200,
        stage: frame::InFlightStage::FinishingTile {
            solid_colors: HashMap::new(),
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
    bridge.sessions.last_hello_from = Some(h);
    assert_eq!(
        bridge.tile.metrics_tracker.cols(),
        0,
        "the grid starts empty"
    );
    bridge.tile.palette_table.delivered.insert(PALETTE);

    // The wire form: type 0x02, len 6, codec, tile_x u16, tile_y u16, error code 3.
    bridge.dispatch_feedback_bytes(h, &[0x02, 6, 0, 2, 0, 0, 0, 0, 0, 3]);

    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 1);
    assert!(
        bridge.tile.palette_table.delivered.contains(PALETTE),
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
    bridge.tile.metrics_tracker.resize(COLS, ROWS);
    let id_of = |x: u32, y: u32| (y * COLS + x) as u8;
    for y in 0..ROWS {
        for x in 0..COLS {
            bridge.tile.metrics_tracker.get_mut(x, y).codec_state = CodecState::PalRle {
                palette_id: id_of(x, y),
            };
        }
    }

    let mut recovered = 0u32;
    for y in 0..=255u8 {
        for x in 0..=255u8 {
            for id in 0..=255u8 {
                bridge.tile.palette_table.delivered.insert(id);
            }
            bridge.handle_decode_error(thin_uncached(x, y));
            let cleared: Vec<u8> = (0..=255u8)
                .filter(|id| !bridge.tile.palette_table.delivered.contains(*id))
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
        bridge.inbound_diag.decode_errors_out_of_grid,
        65536 - u64::from(COLS * ROWS)
    );
}

/// The out-of-grid check is not specific to error code 3: every code is
/// counted, so the counter means the same thing whatever the client sent.
#[tokio::test]
async fn an_out_of_grid_error_is_counted_whatever_its_code() {
    let (mut bridge, _peer) = bridge();
    bridge.tile.metrics_tracker.resize(4, 4);
    bridge.handle_decode_error(DecodeErrorMsg {
        codec: 2,
        tile_x: 4,
        tile_y: 0,
        error_code: DecodeErrorCode::IndexOob as u8,
    });
    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 1);
    bridge.handle_decode_error(DecodeErrorMsg {
        codec: 2,
        tile_x: 3,
        tile_y: 3,
        error_code: DecodeErrorCode::IndexOob as u8,
    });
    assert_eq!(
        bridge.inbound_diag.decode_errors_out_of_grid, 1,
        "tile (3, 3) exists"
    );
}

/// An error for a tile that is in flight waits for the commit. A flood of
/// them is one entry, not one per message, and a session reset drops it: it
/// belongs to the client that sent it.
#[tokio::test]
async fn deferred_decode_errors_are_deduplicated_and_cleared_by_a_session_reset() {
    let (mut bridge, _peer) = bridge();
    let h = ConnectionHandle(1);
    bridge.sessions.last_hello_from = Some(h);
    bridge.tile.metrics_tracker.resize(2, 2);
    bridge.tile.metrics_tracker.get_mut(1, 1).codec_state = CodecState::PalRle {
        palette_id: PALETTE,
    };
    bridge.frame_path.in_flight = Some(finishing_tile(vec![(1, 1)]));

    for _ in 0..1000 {
        bridge.handle_decode_error(thin_uncached(1, 1));
    }
    assert_eq!(
        bridge.frame_path.deferred_decode_errors.len(),
        1,
        "1000 identical errors are one deferred recovery"
    );
    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 0);

    bridge.fire_session_reset(h);
    assert!(
        bridge.frame_path.deferred_decode_errors.is_empty(),
        "a departed client's error does not replay into the next session"
    );
}

/// Forgetting the live session drops what it deferred, too.
#[tokio::test]
async fn forgetting_the_live_session_clears_its_deferred_decode_errors() {
    let (mut bridge, _peer) = bridge();
    let h = ConnectionHandle(1);
    bridge.sessions.last_hello_from = Some(h);
    bridge.tile.metrics_tracker.resize(2, 2);
    bridge.frame_path.in_flight = Some(finishing_tile(vec![(0, 1)]));
    bridge.handle_decode_error(thin_uncached(0, 1));
    assert_eq!(bridge.frame_path.deferred_decode_errors.len(), 1);

    bridge.forget_session(h);
    assert!(bridge.frame_path.deferred_decode_errors.is_empty());
}

/// Another connection's departure does not drop the live session's deferral.
#[tokio::test]
async fn forgetting_another_session_keeps_the_live_sessions_deferred_errors() {
    let (mut bridge, _peer) = bridge();
    let live = ConnectionHandle(1);
    bridge.sessions.last_hello_from = Some(live);
    bridge.tile.metrics_tracker.resize(2, 2);
    bridge.frame_path.in_flight = Some(finishing_tile(vec![(0, 1)]));
    bridge.handle_decode_error(thin_uncached(0, 1));

    bridge.forget_session(ConnectionHandle(2));
    assert_eq!(bridge.frame_path.deferred_decode_errors.len(), 1);
}

/// The replay checks the grid again. Production replays the moment the frame
/// ends, before another can resize the grid, so this is defence in depth: a
/// replay into a grid without the tile does nothing and is not counted as
/// client nonsense (it was in the grid when the client sent it).
#[tokio::test]
async fn a_deferred_error_replayed_into_a_smaller_grid_acts_on_nothing() {
    let (mut bridge, _peer) = bridge();
    bridge.tile.metrics_tracker.resize(4, 4);
    bridge.tile.metrics_tracker.get_mut(3, 3).codec_state = CodecState::PalRle {
        palette_id: PALETTE,
    };
    bridge.tile.palette_table.delivered.insert(PALETTE);
    bridge.frame_path.in_flight = Some(finishing_tile(vec![(3, 3)]));
    bridge.handle_decode_error(thin_uncached(3, 3));
    assert_eq!(bridge.frame_path.deferred_decode_errors.len(), 1);

    // The grid shrinks while the frame is still being finished. Without a
    // grid check on the replay, (3, 3) is flat index 15 of a 4-entry Vec.
    bridge.tile.metrics_tracker.resize(2, 2);
    bridge.frame_path.in_flight = Some(InFlight {
        stage: frame::InFlightStage::FinishingDiscard,
        ..finishing_tile(Vec::new())
    });
    bridge.on_frame_worker_message(FromWorker::Discarded { seq: 1 });

    assert!(
        bridge.frame_path.deferred_decode_errors.is_empty(),
        "the replay ran"
    );
    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 0);
    assert!(
        bridge.tile.palette_table.delivered.contains(PALETTE),
        "the replay acted on no tile"
    );
}

// --- code 5 (ERR_INDEX_OOB): the client dropped the tile -------------------
//
// The client's prevalidation rejects a PalRle index at or past the palette
// count. A correct server reaches it when the client's palette shadow is
// stale, and the tile then keeps its old pixels. The server must rebundle
// the palette AND send the tile again.

fn index_oob(x: u8, y: u8) -> DecodeErrorMsg {
    DecodeErrorMsg {
        codec: 2,
        tile_x: u16::from(x),
        tile_y: u16::from(y),
        error_code: DecodeErrorCode::IndexOob as u8,
    }
}

/// A frame backend that never runs: it lets the bridge own a frame pipeline
/// so the controls it queues for the worker can be read from
/// `pending_controls`. Nothing here sends the worker a frame.
struct IdleBackend;

impl FrameBackend for IdleBackend {
    fn apply(&mut self, _control: Control) {}
    fn analyse(
        &mut self,
        _frame: &FrameSubmission,
        _escalation: &[u32],
        _want_diag: bool,
    ) -> Result<Analysed, AnalyseError> {
        unreachable!("no frame is sent")
    }
    fn finish_tile(&mut self, _frame: &FrameSubmission, _req: &TileRequest<'_>) -> TileOut {
        unreachable!("no frame is sent")
    }
    fn finish_discard(&mut self) {}
    fn encode_cdf53_tiles(&mut self, _tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String> {
        unreachable!("no frame is sent")
    }
}

/// A bridge with a 4x4 grid whose tile (1, 2) is a PalRle tile on `PALETTE`,
/// with a pass for that tile (and one for tile (3, 3)) in the retransmit
/// cache, a delivered palette, and a frame pipeline to queue controls on.
fn oob_bridge() -> (IoBridge, UnixStream) {
    let (mut bridge, peer) = bridge();
    bridge.set_frame_backend(Box::new(IdleBackend));
    bridge.tile.metrics_tracker.resize(4, 4);
    bridge.tile.metrics_tracker.get_mut(1, 2).codec_state = CodecState::PalRle {
        palette_id: PALETTE,
    };
    bridge.tile.palette_table.delivered.insert(PALETTE);
    let now = now_std();
    for (seq, x, y) in [(1u32, 1u8, 2u8), (2, 3, 3)] {
        bridge.wire.reliable_emitter.submit_one(
            EmitKey::new(seq, x, y, 0),
            bytes::Bytes::from(vec![0u8; 20]),
            now,
            None,
            now,
        );
    }
    (bridge, peer)
}

/// Premises of `oob_bridge`, so the assertions below cannot pass on a bridge
/// that never had anything to recover.
fn assert_oob_premises(bridge: &IoBridge) {
    assert!(bridge.tile.palette_table.delivered.contains(PALETTE));
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2)
    );
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(3, 3)
    );
    assert_eq!(bridge.mode.classifier.repaint_grace_until_us(), None);
    assert!(bridge.frame_path.pending_controls.is_empty());
}

/// Code 5 on an in-grid PalRle tile rebundles its palette (as code 3 does)
/// and re-encodes the tile the way a CONTENT_REJECTED tile is: its passes in
/// flight are cancelled, the baseline is invalidated so the next frame sends
/// it whole, and the repaint is not read as demand. Another tile is left
/// alone.
#[tokio::test]
async fn index_oob_rebundles_the_palette_and_reencodes_the_tile() {
    let (mut bridge, _peer) = oob_bridge();
    assert_oob_premises(&bridge);

    bridge.handle_decode_error(index_oob(1, 2));

    assert!(
        !bridge.tile.palette_table.delivered.contains(PALETTE),
        "the palette is bundled again with its next emission"
    );
    assert!(
        !bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2),
        "a pass for the dropped tile is not retransmitted after the fresh one"
    );
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(3, 3),
        "another tile's pass is untouched"
    );
    assert_eq!(
        bridge.frame_path.pending_controls,
        vec![Control::InvalidateBaseline(1)],
        "the next frame is a full repaint"
    );
    assert!(
        bridge.mode.classifier.repaint_grace_until_us().is_some(),
        "the repaint is not demand"
    );
    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 0);
}

/// Code 3 stays a rebundle only: no tile is cancelled, no repaint is queued.
/// (The client did not drop a tile that has a fresh copy coming; it asked for
/// the palette.)
#[tokio::test]
async fn thin_uncached_still_only_rebundles() {
    let (mut bridge, _peer) = oob_bridge();
    assert_oob_premises(&bridge);

    bridge.handle_decode_error(thin_uncached(1, 2));

    assert!(!bridge.tile.palette_table.delivered.contains(PALETTE));
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2)
    );
    assert!(bridge.frame_path.pending_controls.is_empty());
    assert_eq!(bridge.mode.classifier.repaint_grace_until_us(), None);
}

/// An out-of-grid code 5 is dropped like every other out-of-grid code: it
/// acts on no tile, queues no repaint, and is counted.
#[tokio::test]
async fn an_out_of_grid_index_oob_acts_on_nothing() {
    let (mut bridge, _peer) = oob_bridge();
    assert_oob_premises(&bridge);

    for (x, y) in [(4u8, 2u8), (1, 4), (255, 255), (17, 2)] {
        bridge.handle_decode_error(index_oob(x, y));
    }

    assert_eq!(bridge.inbound_diag.decode_errors_out_of_grid, 4);
    assert!(bridge.tile.palette_table.delivered.contains(PALETTE));
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2)
    );
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(3, 3)
    );
    assert!(bridge.frame_path.pending_controls.is_empty());
    assert_eq!(bridge.mode.classifier.repaint_grace_until_us(), None);
}

/// A code 5 for a tile whose frame is being finished: the re-encode is not
/// deferred (it reads no codec state, and deferring it would cancel the
/// passes the commit admits for the tile), the rebundle is (it reads the
/// tile's real palette id, assigned at commit).
#[tokio::test]
async fn a_deferred_index_oob_reencodes_now_and_rebundles_after_the_commit() {
    let (mut bridge, _peer) = oob_bridge();
    bridge.frame_path.in_flight = Some(finishing_tile(vec![(1, 2)]));
    assert_oob_premises(&bridge);

    for _ in 0..100 {
        bridge.handle_decode_error(index_oob(1, 2));
    }
    bridge.handle_decode_error(thin_uncached(1, 2));
    assert_eq!(
        bridge.frame_path.deferred_decode_errors.len(),
        1,
        "one deferred rebundle per tile, not one per message"
    );
    assert!(
        bridge.tile.palette_table.delivered.contains(PALETTE),
        "nothing reads tentative codec state"
    );
    assert!(
        !bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2),
        "the re-encode did not wait"
    );
    assert_eq!(
        bridge.frame_path.pending_controls,
        vec![Control::InvalidateBaseline(1)],
        "queued once, however many errors named the tile"
    );
    assert!(bridge.mode.classifier.repaint_grace_until_us().is_some());

    // The commit admits a fresh pass for the tile. The replay must not cancel
    // it.
    let now = now_std();
    bridge.wire.reliable_emitter.submit_one(
        EmitKey::new(9, 1, 2, 0),
        bytes::Bytes::from(vec![0u8; 20]),
        now,
        None,
        now,
    );
    bridge.frame_path.in_flight = Some(InFlight {
        stage: frame::InFlightStage::FinishingDiscard,
        ..finishing_tile(Vec::new())
    });
    bridge.on_frame_worker_message(FromWorker::Discarded { seq: 1 });

    assert!(
        bridge.frame_path.deferred_decode_errors.is_empty(),
        "the replay ran"
    );
    assert!(!bridge.tile.palette_table.delivered.contains(PALETTE));
    assert!(
        bridge
            .wire
            .reliable_emitter
            .has_cache_entries_for_tile(1, 2),
        "the replay left the commit's fresh pass alone"
    );
    assert_eq!(
        bridge.frame_path.pending_controls,
        vec![Control::InvalidateBaseline(1)],
        "the replay queued nothing more"
    );
}
