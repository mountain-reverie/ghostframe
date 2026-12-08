// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a Solid tile sends is its first pixel. A frame whose pixels are on the
//! CPU reads it there; a frame whose pixels never left the GPU takes the same
//! four bytes from the tile analysis (`solid_color`).
//!
//! That the analysis of a real frame names the first pixel, byte for byte, is
//! `frame_outputs_tests::dmabuf_real_a_solid_tiles_color_in_the_analysis_is_its_first_pixel`.

use super::frame::solid_color;
use super::*;
use crate::capture::gpu_pipeline::TileAnalysis;
use crate::tile::CodecState;
use tokio::net::UnixStream;

const W: u32 = 128;

fn bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let (_tx, rx) = mpsc::channel(1);
    let mut b = IoBridge::new_with_frames_for_test(ours, server, rx);
    b.tile.scheduler.resize(4, 4);
    b.tile.metrics_tracker.resize(4, 4);
    b
}

fn analysis(count: u32, first: u32) -> TileAnalysis {
    let mut colors = [0; 16];
    colors[0] = first;
    TileAnalysis {
        count,
        colors,
        ..Default::default()
    }
}

/// Dispatch `dirty` as Solid tiles of a `W` x `W` frame and return what each
/// sent, in order: the payload of its pass 0.
fn solid_payloads(b: &mut IoBridge, pixels: &[u8], dirty: &[(u32, u32)]) -> Vec<Option<Vec<u8>>> {
    use crate::transport::reliable_emitter::EmitKey;
    for &(x, y) in dirty {
        b.tile.metrics_tracker.get_mut(x, y).codec_state = CodecState::Solid;
    }
    let grid = TileGrid::new(W, W);
    let _ = b.dispatch_dirty_tiles_via_scheduler(
        dirty,
        &grid,
        TileDispatchFrame {
            pixels,
            stride: W * 4,
            seq: 1,
            timestamp_us: 0,
        },
        1200,
        SchedulerEmissionPolicy::GpuClassifierDriven,
        None,
    );
    b.drain_scheduler_into_quinn(1, 0, 1200, usize::MAX);
    dirty
        .iter()
        .map(|&(x, y)| {
            let key = EmitKey::new(1 | TILE_DATAGRAM_FLAG, x as u8, y as u8, 0);
            let e = b.wire.reliable_emitter.cache.get(&key)?;
            Some(e.datagram[24..].to_vec())
        })
        .collect()
}

/// A count of one is the first pixel, as its four bytes in memory order.
/// Anything else, and the one single-pixel tile whose listed colour is the
/// shader's padding, says nothing.
#[test]
fn the_analysis_names_a_uniform_tiles_first_pixel_or_nothing() {
    // B = 0x11, G = 0x22, R = 0x33, A = 0x44.
    assert_eq!(
        solid_color(&analysis(1, 0x4433_2211), 1024),
        Some([0x11, 0x22, 0x33, 0x44])
    );
    assert_eq!(solid_color(&analysis(1, 0), 1024), Some([0; 4]));
    for count in [0, 2, 16, 17, u32::from(u16::MAX)] {
        assert_eq!(solid_color(&analysis(count, 0x4433_2211), 1024), None);
    }
    // White, in a tile of more than one pixel, is white.
    assert_eq!(solid_color(&analysis(1, u32::MAX), 2), Some([0xFF; 4]));
    // In a tile of one pixel it is white or a pixel of 0xA5A5A5A5.
    assert_eq!(solid_color(&analysis(1, u32::MAX), 1), None);
    assert_eq!(
        solid_color(&analysis(1, 0x4433_2211), 1),
        Some([0x11, 0x22, 0x33, 0x44])
    );
}

/// A frame with no pixels on the CPU sends the colour the analysis named.
#[tokio::test]
async fn a_solid_tile_of_a_frame_without_cpu_pixels_sends_the_analysis_color() {
    let mut b = bridge();
    b.frame_path.solid_colors.insert((1, 2), [9, 8, 7, 6]);
    b.frame_path.solid_colors.insert((3, 0), [0, 0, 0, 0xFF]);
    assert_eq!(
        solid_payloads(&mut b, &[], &[(1, 2), (3, 0)]),
        [Some(vec![9, 8, 7, 6]), Some(vec![0, 0, 0, 0xFF])]
    );
}

/// A frame with pixels on the CPU sends its own first pixel, with or without
/// a colour from the analysis.
#[tokio::test]
async fn a_solid_tile_of_a_frame_with_cpu_pixels_sends_its_first_pixel() {
    let mut b = bridge();
    let px: Vec<u8> = (0..W * W)
        .flat_map(|i| {
            let (x, y) = (i % W / 32, i / W / 32);
            [x as u8 + 1, y as u8 + 1, 0x40, 0x80 + x as u8]
        })
        .collect();
    b.frame_path.solid_colors.insert((2, 3), [3, 4, 0x40, 0x82]);
    assert_eq!(
        solid_payloads(&mut b, &px, &[(2, 3), (0, 1)]),
        [Some(vec![3, 4, 0x40, 0x82]), Some(vec![1, 2, 0x40, 0x80])]
    );
}

/// With neither, nothing is sent for the tile: no black tile is made up.
#[tokio::test]
async fn a_solid_tile_with_no_pixel_and_no_color_is_not_sent() {
    let mut b = bridge();
    assert_eq!(solid_payloads(&mut b, &[], &[(1, 1)]), [None]);
}
