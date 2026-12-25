// SPDX-License-Identifier: AGPL-3.0-or-later
//! The wire names a tile by one byte per axis, so a picture with more than 254
//! tiles on an axis (8128 px) must never reach the tile emitters: column 256
//! used to be sent, acknowledged and cached as column 0. The size is checked
//! where it enters (`process_frame`) and where a client asks for one
//! (`clamp_and_align_mode`).
//!
//! The grid is capped at 254 tiles, with no wire change.

use super::display_mode::clamp_and_align_mode;
use super::*;
use tokio::net::UnixStream;

fn frame(width: u32, height: u32) -> FrameSubmission {
    FrameSubmission {
        width,
        height,
        stride: width * 4,
        pixels: vec![0u8; (width * height * 4) as usize].into(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: crate::frame_damage::Content::Pixels,
        damage: crate::frame_damage::FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    }
}

fn bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    IoBridge::new_with_stream_for_test(ours, server)
}

/// 8224 px is 257 columns. It is refused, counted, and nothing is sent for it:
/// the bridge's frame sequence does not move and no frame is in flight.
#[tokio::test]
async fn a_picture_wider_than_254_tiles_is_refused_and_counted() {
    let mut b = bridge();
    let seq_before = b.frame_path.frame_seq;
    b.process_frame(frame(8224, 64));
    assert_eq!(b.frame_path.frames_refused_grid, 1);
    assert_eq!(b.frame_path.last_refused_grid, Some((8224, 64)));
    assert_eq!(
        b.frame_path.frame_seq, seq_before,
        "no sequence number was spent"
    );
    assert!(
        b.frame_path.grid_refusal_warned_at.is_some(),
        "the first refusal of a size warns and stamps the limiter"
    );
    // A tall one too, and the count keeps going.
    b.process_frame(frame(64, 8224));
    b.process_frame(frame(64, 8224));
    assert_eq!(b.frame_path.frames_refused_grid, 3);
    assert_eq!(b.frame_path.last_refused_grid, Some((64, 8224)));
}

/// The control: the widest picture the grid can address is not refused, so the
/// refusal above is the limit and not a blanket drop.
#[tokio::test]
async fn a_picture_of_exactly_254_tiles_is_not_refused() {
    let mut b = bridge();
    b.process_frame(frame(8128, 32));
    assert_eq!(b.frame_path.frames_refused_grid, 0);
}

/// A client's DisplayMode request is clamped to the grid even when the
/// controller's ceiling is higher (the RandR hardware limit is 16384).
#[test]
fn a_display_mode_is_never_granted_wider_than_the_grid() {
    let (w, h) = clamp_and_align_mode(10000, 1000, (16384, 16384));
    assert!(w <= 8128, "width {w}");
    assert_eq!((w, h), (8128, 1000));
    let (w, h) = clamp_and_align_mode(1000, 10000, (16384, 16384));
    assert_eq!((w, h), (1000, 8128));
    // A ceiling under the grid still wins.
    assert_eq!(
        clamp_and_align_mode(10000, 10000, (4096, 2160)),
        (4096, 2160)
    );
}
