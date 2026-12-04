// SPDX-License-Identifier: AGPL-3.0-or-later
//! An encoded H.264 frame that needs more fragments than the protocol allows
//! (`fragment_frame_ref` refuses it): it is counted, nothing is sent or
//! recorded, and the reference manager hears of it (review 2026-11-25, WP-7).

use super::*;
use ghostframe_protocol::protocol::MAX_FRAME_FRAGMENTS;
use tokio::net::UnixStream;

const H: ConnectionHandle = ConnectionHandle(3);
/// The datagram size a frame is fragmented for.
const DG: usize = 900;

fn meta() -> frame::FrameMeta {
    frame::FrameMeta {
        width: 64,
        height: 64,
        stride: 256,
        timestamp_us: 0,
        capture_done_ns: 0,
        unchanged: false,
    }
}

async fn bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    b.sessions
        .wt_sessions
        .insert(H, WebTransportServer::default());
    b.sessions.last_hello_from = Some(H);
    b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
    b.sessions.client_caps.supports_h264 = true;
    b.sessions.client_caps.h264_acked_ref = true;
    b
}

/// Plan frame `seq` and commit an access unit of `len` bytes the way the plan
/// describes; returns what `h264_refs_commit` did and the plan.
fn commit(b: &mut IoBridge, seq: u32, len: usize) -> (bool, crate::encoder::h264::refs::FramePlan) {
    use crate::encoder::h264::backend::{AuMeta, EncodedAu};
    use crate::encoder::h264::tracker::PicKind;
    let req = b
        .h264_refs_plan(seq, (64, 64), now_std(), false)
        .expect("premise: the manager planned the frame");
    let plan = req.plan;
    let au = EncodedAu {
        payload: vec![9; len],
        meta: AuMeta {
            idr: plan.kind == PicKind::Idr,
            header: Some(plan.slice_header(&crate::encoder::h264::syntax::StreamParams::writer())),
            ref_seq: plan.ref_frame_seq(),
            params: None,
            encode_us: 0,
        },
    };
    (b.h264_refs_commit(&plan, au, &meta(), DG, now_std()), plan)
}

/// Bytes that need one fragment more than the protocol allows at `DG`.
fn too_big() -> usize {
    let frag = max_frame_fragment_payload(DG).saturating_sub(frame::H264_FRAGMENT_RESERVE);
    (usize::from(MAX_FRAME_FRAGMENTS) + 1) * frag
}

#[tokio::test]
async fn an_ordinary_frame_is_sent_and_queued() {
    // The premise of the test below: these counters do move.
    let mut b = bridge().await;
    let (sent, _) = commit(&mut b, 1, 3_000);
    assert!(sent);
    assert_eq!(b.h264.stats.frames_sent, 1);
    assert_eq!(b.h264.stats.frames_unfragmentable, 0);
    assert!(
        !b.wire.reliable_emitter.h264.is_empty(),
        "its fragments were cached for the loss path"
    );
}

#[tokio::test]
async fn a_frame_that_cannot_be_fragmented_is_counted_unsent_and_the_idr_replanned() {
    use crate::encoder::h264::tracker::{FrameState, PicKind};
    let mut b = bridge().await;

    let (sent, plan) = commit(&mut b, 1, too_big());
    assert_eq!(
        plan.kind,
        PicKind::Idr,
        "premise: the first frame is an IDR"
    );
    assert!(!sent, "it did not go on the wire");
    assert_eq!(b.h264.stats.frames_unfragmentable, 1);
    assert_eq!(b.h264.stats.frames_sent, 0, "no frame was recorded as sent");
    assert!(
        b.wire.reliable_emitter.h264.is_empty(),
        "nothing of it was cached"
    );
    assert_eq!(
        b.wire.reliable_emitter.queued_h264_bytes(),
        0,
        "nothing of it was queued"
    );

    // The manager heard: the frame is recorded dead on arrival (unknown to it
    // otherwise), so nothing waits for an acknowledgement of a frame that was
    // never sent...
    assert_eq!(
        b.h264.refs.as_ref().and_then(|st| st.mgr.frame_state(1)),
        Some(FrameState::Dead),
        "the manager was told"
    );
    // ...and it plans the IDR again (the client never got one).
    let again = b
        .h264_refs_plan(2, (64, 64), now_std(), false)
        .expect("the manager plans after a dropped frame");
    assert_eq!(again.plan.kind, PicKind::Idr);
}
