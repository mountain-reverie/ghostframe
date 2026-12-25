// SPDX-License-Identifier: AGPL-3.0-or-later
//! A submitted dma-buf is given back to its producer exactly once, when the
//! library will not read it again: after the worker finished the frame, when
//! a frame is dropped unprocessed, and when the bridge goes away with frames
//! queued or in flight. The producer redraws into the buffer on release, so
//! an early release tears the picture and a missing one starves the producer
//! of buffers.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::frame_backend::{
    AnalyseError, Analysed, Cdf53Encoded, Control, FrameBackend, GpuBackend, TileOut, TileRequest,
};
use super::frame_worker::{FinishAction, FramePipeline, FromWorker, ToWorker};
use super::*;
use crate::capture::gpu_pipeline::GpuFrameProcessor;
use crate::server::{DmabufFrame, FrameSubmission};

const W: u32 = 64;
const H: u32 = 64;

/// A descriptor of `W` x `H` BGRA bytes. A memfd, not a dma-buf: enough for
/// everything but a GPU import, which refuses it.
fn memfd() -> OwnedFd {
    // SAFETY: plain libc calls; the name is a NUL-terminated literal, and the
    // descriptor is owned here once `memfd_create` succeeded.
    unsafe {
        let fd = libc::memfd_create(c"gf-dmabuf-release".as_ptr(), 0);
        assert!(fd >= 0, "memfd_create");
        assert_eq!(libc::ftruncate(fd, i64::from(W * H * 4)), 0);
        OwnedFd::from_raw_fd(fd)
    }
}

/// A dma-buf frame and the number of times its release ran.
fn dmabuf_frame() -> (FrameSubmission, Arc<AtomicUsize>) {
    let released = Arc::new(AtomicUsize::new(0));
    let count = released.clone();
    let frame = FrameSubmission {
        width: W,
        height: H,
        stride: W * 4,
        pixels: Vec::new().into(),
        dmabuf_fd: Some(DmabufFrame::new(memfd()).on_release(move || {
            count.fetch_add(1, Ordering::SeqCst);
        })),
        timestamp_us: 0,
        content: crate::frame_damage::Content::Pixels,
        damage: crate::frame_damage::FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    };
    (frame, released)
}

/// A backend that reads nothing: `analyse` succeeds or fails as told, after
/// the time it is told to take.
#[derive(Default)]
struct StubBackend {
    analyse_fails: bool,
    analyse_takes: std::time::Duration,
}

impl FrameBackend for StubBackend {
    fn apply(&mut self, _control: Control) {}
    fn analyse(
        &mut self,
        _frame: &FrameSubmission,
        _escalation: &[u32],
        _want_diag: bool,
    ) -> Result<Analysed, AnalyseError> {
        std::thread::sleep(self.analyse_takes);
        if self.analyse_fails {
            return Err(AnalyseError::Failed("told to fail".into()));
        }
        Ok(Analysed::default())
    }
    fn finish_tile(&mut self, _frame: &FrameSubmission, _req: &TileRequest<'_>) -> TileOut {
        unreachable!("no tile finish is sent")
    }
    fn finish_discard(&mut self) {}
    fn encode_cdf53_tiles(&mut self, _tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String> {
        Ok(Vec::new())
    }
}

fn pipeline(analyse_fails: bool) -> FramePipeline {
    FramePipeline::new(Box::new(StubBackend {
        analyse_fails,
        ..Default::default()
    }))
}

fn analyse(p: &FramePipeline, frame: FrameSubmission) {
    assert!(p.send(ToWorker::Analyse {
        seq: 1,
        frame,
        escalation: Vec::new(),
        want_diag: false,
        controls: Vec::new(),
    }));
}

/// The worker answers its requests in order: once this returns, it is done
/// with everything sent before, the drop of that step's frame included.
fn worker_is_idle(p: &FramePipeline) {
    p.encode_cdf53_tiles(&[]).expect("the worker answers");
}

#[tokio::test]
async fn a_dmabuf_is_released_once_when_its_frame_is_finished_and_not_before() {
    let mut p = pipeline(false);
    let (frame, released) = dmabuf_frame();
    analyse(&p, frame);
    assert!(matches!(
        p.rx.recv().await,
        Some(FromWorker::Analysed { .. })
    ));
    worker_is_idle(&p);
    // Analysed, not finished: the finish may still read the buffer.
    assert_eq!(released.load(Ordering::SeqCst), 0);

    assert!(p.send(ToWorker::Finish {
        seq: 1,
        action: FinishAction::Discard,
        controls: Vec::new(),
    }));
    assert!(matches!(
        p.rx.recv().await,
        Some(FromWorker::Discarded { .. })
    ));
    worker_is_idle(&p);
    assert_eq!(released.load(Ordering::SeqCst), 1);
    drop(p);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_dmabuf_is_released_once_when_its_analysis_fails() {
    let mut p = pipeline(true);
    let (frame, released) = dmabuf_frame();
    analyse(&p, frame);
    assert!(matches!(
        p.rx.recv().await,
        Some(FromWorker::AnalyseFailed { .. })
    ));
    worker_is_idle(&p);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

/// The server goes away between a frame's two steps: the worker gives the
/// frame it holds back before the pipeline's drop returns.
#[tokio::test]
async fn a_dmabuf_in_flight_is_released_once_when_the_pipeline_is_dropped() {
    let mut p = pipeline(false);
    let (frame, released) = dmabuf_frame();
    analyse(&p, frame);
    assert!(matches!(
        p.rx.recv().await,
        Some(FromWorker::Analysed { .. })
    ));
    worker_is_idle(&p);
    assert_eq!(released.load(Ordering::SeqCst), 0);
    drop(p);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

/// The server goes away with frames still in its queue, which is what
/// `gf_server_destroy` does to a frame the loop never took.
#[tokio::test]
async fn a_queued_dmabuf_is_released_once_when_the_bridge_is_dropped() {
    let (our_end, _peer) = std::os::unix::net::UnixStream::pair().expect("pair");
    our_end.set_nonblocking(true).unwrap();
    let server = QuicServer::new().expect("server");
    let (tx, rx) = mpsc::channel(2);
    let mut bridge =
        IoBridge::new_with_frames_for_test(UnixStream::from_std(our_end).unwrap(), server, rx);
    bridge.set_frame_backend(Box::new(StubBackend::default()));
    let (first, first_released) = dmabuf_frame();
    let (second, second_released) = dmabuf_frame();
    assert!(tx.try_send(first).is_ok(), "room for the first");
    assert!(tx.try_send(second).is_ok(), "room for the second");
    assert_eq!(first_released.load(Ordering::SeqCst), 0);
    drop(bridge);
    assert_eq!(first_released.load(Ordering::SeqCst), 1);
    assert_eq!(second_released.load(Ordering::SeqCst), 1);
    // The queue is closed: nothing can be queued behind the release.
    assert!(tx.is_closed());
}

/// The server goes away while the worker is still in a frame's GPU stage, for
/// longer than a shutdown otherwise waits for a worker. The bridge lives in a
/// task of a runtime, as under `gf_server_destroy`, which drops that runtime:
/// the producer has its buffer back when that returns, not at some later time
/// when it may have torn down what the release reaches into.
#[test]
fn a_dmabuf_slow_in_the_worker_is_released_before_the_runtime_drop_returns() {
    // The stage holds the process-wide hardware lock, which the other tests'
    // workers wait for, so the bound is shortened instead of outlasted.
    let bound = std::time::Duration::from_millis(50);
    let analyse_takes = bound * 6;
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let (frame, released) = dmabuf_frame();
    let (bridge, peer) = runtime.block_on(async {
        let (our_end, peer) = std::os::unix::net::UnixStream::pair().expect("pair");
        our_end.set_nonblocking(true).unwrap();
        let server = QuicServer::new().expect("server");
        let (_tx, rx) = mpsc::channel(1);
        let mut bridge =
            IoBridge::new_with_frames_for_test(UnixStream::from_std(our_end).unwrap(), server, rx);
        bridge.set_frame_backend(Box::new(StubBackend {
            analyse_takes,
            ..Default::default()
        }));
        let pipeline = bridge.frame_path.frame_pipeline.as_mut().expect("pipeline");
        pipeline.set_shutdown_join(bound);
        bridge.start_analysis(frame, 1, 1200, Vec::new(), 0);
        (bridge, peer)
    });
    // An event loop that is not running the bridge when the server goes.
    runtime.spawn(async move {
        let _bridge = bridge;
        pending::<()>().await;
    });
    assert_eq!(released.load(Ordering::SeqCst), 0);
    drop(runtime);
    assert_eq!(released.load(Ordering::SeqCst), 1);
    drop(peer);
}

/// A frame the loop refuses before any pipeline sees it is dropped there.
#[tokio::test]
async fn a_dmabuf_the_bridge_drops_unprocessed_is_released_once() {
    let (our_end, _peer) = std::os::unix::net::UnixStream::pair().expect("pair");
    our_end.set_nonblocking(true).unwrap();
    let server = QuicServer::new().expect("server");
    let (_tx, rx) = mpsc::channel(1);
    let mut bridge =
        IoBridge::new_with_frames_for_test(UnixStream::from_std(our_end).unwrap(), server, rx);
    bridge.set_frame_backend(Box::new(StubBackend::default()));
    // No session is connected: `begin_gpu_frame` drops the frame.
    let (frame, released) = dmabuf_frame();
    bridge.process_frame(frame);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

/// A descriptor the GPU cannot import (a memfd is no dma-buf) is read through
/// a CPU mapping, and the producer is told, so that it can stop sending
/// dma-buf frames that cost a copy anyway. Needs a Vulkan GPU, which CI has
/// not: it skips the `dmabuf_real_` prefix.
#[test]
fn dmabuf_real_backend_reports_a_refused_import_as_cpu_ingest() {
    let _gpu = crate::gpu_test_lock::lock();
    let processor =
        GpuFrameProcessor::new(256).expect("this test needs a Vulkan GPU and must not skip");
    let mut backend = GpuBackend::new(processor);
    let cpu_ingest = Arc::new(AtomicBool::new(false));
    let frame = FrameSubmission {
        width: W,
        height: H,
        stride: W * 4,
        pixels: Vec::new().into(),
        dmabuf_fd: Some(DmabufFrame::new(memfd()).report_cpu_ingest(cpu_ingest.clone())),
        timestamp_us: 0,
        content: crate::frame_damage::Content::Pixels,
        damage: crate::frame_damage::FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    };
    backend.analyse(&frame, &[], false).expect("analyse");
    assert!(cpu_ingest.load(Ordering::SeqCst));
}

/// The counterpart: a real dma-buf goes through the GPU import and nothing
/// is reported. Needs a Vulkan GPU and `/dev/udmabuf`.
#[test]
fn dmabuf_real_backend_reports_nothing_for_a_gpu_import() {
    let _gpu = crate::gpu_test_lock::lock();
    let processor =
        GpuFrameProcessor::new(256).expect("this test needs a Vulkan GPU and must not skip");
    let mut backend = GpuBackend::new(processor);
    let cpu_ingest = Arc::new(AtomicBool::new(false));
    let dmabuf = crate::capture::gpu_pipeline::dmabuf_fixture::udmabuf_solid(W, H, [1, 2, 3, 255]);
    let frame = FrameSubmission {
        width: dmabuf.width,
        height: dmabuf.height,
        stride: dmabuf.stride,
        pixels: Vec::new().into(),
        dmabuf_fd: Some(DmabufFrame::new(dmabuf.fd).report_cpu_ingest(cpu_ingest.clone())),
        timestamp_us: 0,
        content: crate::frame_damage::Content::Pixels,
        damage: crate::frame_damage::FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    };
    backend.analyse(&frame, &[], false).expect("analyse");
    assert!(!cpu_ingest.load(Ordering::SeqCst));
}
