// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the browserless harness (`ghostframe-e2e`, under `browserless-harness`) reads and drives
//! on the server side. Everything else in `ghostframe-lib` is `pub(crate)`; this module is the
//! one place that lists what the harness may reach. Review 2026-11-25, LD-7.

pub use crate::capture::dmabuf::readback_dmabuf;
pub use crate::capture::gpu_pipeline::{FrameAnalysis, FrameOutputs, GpuFrameProcessor};
pub use crate::encoder::h264_harness;
pub use crate::tile::classifier::{AdaptationContext, Classifier};
pub use crate::tile::{CodecState, FrameMode};
pub use crate::transport::bwe::set_inherent_loss_guard;
pub use crate::transport::ghostbridge::{
    encode_frame, parse_frame_rest, UdpPacket, UdpPacketConn, MAX_FRAME_LEN,
};
pub use crate::transport::instruments::BlockRepairSplit;
pub use crate::transport::io_bridge::{
    block_k_bucket_range, mem_stream_pair, AnalyseError, Analysed, BridgeSnapshot, Cdf53Encoded,
    Control, FecAdaptProbe, FrameBackend, H264Report, IdrCause, InjectedFrame, InjectedH264,
    IoBridge, MemStream, OwnedPalRle, PixelSource, TileOut, TileRequest, TileTimings,
    TransportProbe,
};
pub use crate::transport::model_controller::{model_window, RTT_WINDOW};
pub use crate::transport::origin::OriginPolicy;
pub use crate::transport::reliable_emitter::emission_queue::WireClass;
pub use crate::transport::reliable_emitter::emitter::EmitterStats;
pub use crate::transport::reliable_emitter::EmitKey;
pub use crate::transport::scheduler::{TileWork, WorkState};
pub use crate::transport::transmission_ledger::{
    LossReason, ReoBranch, Resolution, Transmission, TransmissionLedger,
};
pub use crate::{GhostbridgeConfig, GhostbridgeHandle};

#[cfg(feature = "test-loss-injection")]
pub use crate::transport::drop_plan::{DropPlan, DropRule, FragSel, FrameDropRule};

/// The bridge's clock (tokio's, so `tokio::time::pause()` controls it): the harness stamps its
/// own timestamps with it. See `io_bridge::now_std` for why durations must be taken with
/// `duration_since`, never `elapsed()`.
pub fn now_std() -> std::time::Instant {
    crate::transport::io_bridge::now_std()
}
