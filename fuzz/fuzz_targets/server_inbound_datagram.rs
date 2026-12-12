#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every client -> server datagram: `classify_inbound`, then the decoder its
//! discriminator names.
//!
//! Beyond "no panic": a decoder accepts only its own discriminator, and where
//! an encoder exists, `decode(encode(decode(x)))` is `decode(x)`.

use ghostframe_protocol::fec::feedback::{
    BundleAckBatch, LossReport, RepairRequest, FEC_ACK_MSG_TYPE, FEC_LOSS_REPORT_MSG_TYPE,
    FEC_REPAIR_REQUEST_MSG_TYPE,
};
use ghostframe_protocol::protocol::{
    classify_inbound, FrameAck, InboundKind, TileNackEnvelope, FRAME_ACK_ENVELOPE,
    INBOUND_DATAGRAM_TYPES, TILE_NACK_ENVELOPE,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let kind = classify_inbound(data);
    let first = data.first().copied();

    // The classifier and the registry agree on every first byte: a byte is
    // routed exactly when it is registered.
    if let Some(b) = first {
        let registered = INBOUND_DATAGRAM_TYPES.iter().any(|(v, _)| *v == b);
        assert_eq!(registered, kind != InboundKind::Unknown);
    }

    // A decoder never accepts a datagram that leads with another message's
    // discriminator.
    if let Ok(nack) = TileNackEnvelope::decode(data) {
        assert_eq!(first, Some(TILE_NACK_ENVELOPE));
        assert_eq!(kind, InboundKind::TileNack);
        let mut wire = Vec::new();
        nack.encode_clamped(&mut wire);
        assert_eq!(TileNackEnvelope::decode(&wire), Ok(nack));
    }
    if let Ok(ack) = FrameAck::decode(data) {
        assert_eq!(first, Some(FRAME_ACK_ENVELOPE));
        assert_eq!(kind, InboundKind::FrameAck);
        let mut wire = Vec::new();
        ack.encode(&mut wire);
        assert_eq!(FrameAck::decode(&wire), Ok(ack));
    }
    if let Ok(batch) = BundleAckBatch::decode(data) {
        assert_eq!(first, Some(FEC_ACK_MSG_TYPE));
        assert_eq!(kind, InboundKind::Ack);
        assert_eq!(BundleAckBatch::decode(&batch.encode()), Ok(batch));
    }
    if let Ok(report) = LossReport::decode(data) {
        assert_eq!(first, Some(FEC_LOSS_REPORT_MSG_TYPE));
        assert_eq!(kind, InboundKind::LossReport);
        assert_eq!(LossReport::decode(&report.encode()), Ok(report));
    }
    if let Ok(req) = RepairRequest::decode(data) {
        assert_eq!(first, Some(FEC_REPAIR_REQUEST_MSG_TYPE));
        assert_eq!(kind, InboundKind::RepairRequest);
        assert_eq!(RepairRequest::decode(&req.encode()), Ok(req));
    }
});
