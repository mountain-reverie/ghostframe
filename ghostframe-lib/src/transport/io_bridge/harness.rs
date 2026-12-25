// SPDX-License-Identifier: AGPL-3.0-or-later
//! Test and browserless-harness entry points on `IoBridge`: the `*_for_test`
//! constructors, the drop-plan setter, the injection drains and the scheduler
//! peeks. What a caller reads back after moving the bridge into a task is
//! `IoBridge::snapshot_rx` (`snapshot.rs`).
//!
//! Every item here keeps its own `#[cfg(any(test, feature =
//! "browserless-harness"))]` attribute (or the loss-injection one); the module
//! itself is not gated, so the file compiles to little in a production build.
//! What stays is the injected arm's no-op handlers (`recv_injected`,
//! `on_injected`, `held_deadline`, `on_held_over`), which let `IoBridge::turn`'s
//! `select!` keep its two harness arms without naming a harness type. The
//! bandwidth-estimator accessors (`bwe_snapshot`, ...) live in `bwe_glue.rs`
//! and the `set_tick_budget_floor_bytes` setter in `pacing.rs`.
//!
//! The `IoBridge` fields these methods read and write live in
//! [`HarnessHooks`], one field of the bridge.

use super::*;

/// The unit-test knobs and logs. The struct-level `#[cfg(test)]` gates all of them at once.
#[cfg(test)]
pub(crate) struct TestHooks {
    /// Unit tests only: every datagram handed to `send_counted`, in order,
    /// whether or not a session was there to take it.
    pub(crate) sent_log_for_test: Vec<Vec<u8>>,
    /// Unit tests only: the record id (server-internal, not in the bytes) of
    /// each entry of `sent_log_for_test`, at the same index.
    pub(crate) sent_ids_for_test: Vec<Option<u32>>,
    /// Unit tests only: what `live_fifo_depth` reports, so a test can stand
    /// the gate saturated without a handshaked connection.
    pub(crate) forced_fifo_depth_for_test: Option<usize>,
    /// Unit tests only: the largest datagram payload the drain accepts. It
    /// replaces the limit AFTER the WebTransport framing is subtracted from
    /// quinn's size, so it bypasses that arithmetic; see
    /// `forced_raw_datagram_size_for_test` to exercise it.
    pub(crate) forced_datagram_limit_for_test: Option<usize>,
    /// Unit tests only: what quinn's `datagrams().max_size()` reports (framing
    /// included), so the drain's own `raw - framing` arithmetic runs without a
    /// handshaked connection.
    pub(crate) forced_raw_datagram_size_for_test: Option<usize>,
    /// Which `select!` arm each `run()` iteration took, in order. The arm
    /// *order* is the behaviour under test and leaves no other trace: with
    /// every source ready the loop drains them all inside one poll.
    pub(super) loop_arm_trace: Vec<LoopArm>,
    /// Unit tests only: when `Some`, stats frames are recorded here and
    /// reported as written instead of going to a connection.
    pub(super) stats_capture_for_test: Option<Vec<(ConnectionHandle, Vec<u8>)>>,
    pub(super) test_commit_dg_size: Option<usize>,
    /// Unit tests only: every bundle handed to quinn (or the test wire).
    pub(crate) sent_frames_for_test: Vec<Vec<u8>>,
    /// Unit tests only: `(bundle_seq, record ids)` of each entry of
    /// `sent_frames_for_test`, at the same index.
    pub(crate) sent_bundle_records_for_test: Vec<(u32, Vec<u32>)>,
    /// Unit tests only: stands in for the quinn connection when framing is on
    /// and a unit bridge has none: `blocked` refuses every bundle, `cum` is
    /// the accepted byte counter (frame plus one byte of framing each).
    pub(crate) test_wire: Option<bundle_tx::TestWire>,
}

/// Everything the unit tests and the browserless harness bolt onto an
/// `IoBridge`: loss injectors and ack blackouts, the drop plan, the hold and
/// read logs, the inline peer lookups. One field of the bridge (`hooks`)
/// instead of seventeen; an empty struct in a daemon build.
///
/// `test-loss-injection` alone (the e2e container image) carries only
/// [`LossHooks`]; the harness features add the rest. In a daemon build it has
/// no fields at all: a zero-sized value whose few methods are the no-ops the
/// event loop's two injection arms call.
pub(crate) struct HarnessHooks {
    /// The knobs `test-loss-injection` enables.
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub(crate) loss: LossHooks,
    /// Pre-encoded tile work injected by the browserless harness, bypassing
    /// capture and classification.
    pub(crate) inject_rx: InjectRx,
    /// An injected frame that carries a `cost` waits here for its deadline, off
    /// the critical path, while the loop keeps serving the network; one at a
    /// time, in order. A deadline on the loop's own select rather than a
    /// spawned task, so it fires at a virtual instant the harness can name.
    pub(crate) held: Held,
    /// Harness only: the tokio-clock instant at which the inbound arm took
    /// each packet off the socket, in order. Paired by position with the
    /// instants the harness wrote them, it gives the loop's inbound service
    /// delay. `Arc<Mutex<_>>` for the same reason as `drop_plan`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(crate) inbound_read_log: Option<Arc<std::sync::Mutex<Vec<std::time::Instant>>>>,
    /// Harness only: `(start, end)` on tokio's clock of every `cost` hold the
    /// injected arm actually performed, so a scene reports when the loop was
    /// really held rather than when the driver submitted the frame.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(crate) hold_log: Option<HoldLog>,
    /// Harness only: set once a turn's `select!` has picked an arm, cleared at
    /// the start of the next turn. A stepping caller that finds the turn
    /// pending while this is set would drop the rest of the handler on the
    /// floor; see `step_until_idle`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(crate) arm_picked: bool,
    /// Harness only: answer peer lookups in place instead of on a task.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(crate) inline_peer_lookups: bool,
    /// Unit tests only: what the tests read and force on the bridge.
    #[cfg(test)]
    pub(crate) test: TestHooks,
}

/// The loss, blackout, cap and one-shot-injection knobs of the e2e container
/// image and the unit tests.
#[cfg(any(test, feature = "test-loss-injection"))]
pub(crate) struct LossHooks {
    /// Cfg-gated outbound-datagram loss injector for e2e tests.
    pub(crate) outbound_loss: Option<crate::transport::loss_injection::LossInjector>,
    /// Cfg-gated inbound-datagram loss injector for e2e tests.
    pub(crate) inbound_loss: Option<crate::transport::loss_injection::LossInjector>,
    /// Harness: acknowledgement datagrams (0x01) arriving between these two
    /// instants are dropped before they are read, as if the client-to-server
    /// path lost every one: the acknowledgement stall the probe timeout has to
    /// survive. Other datagrams (frame acks, pings) and streams are untouched.
    pub(crate) ack_blackout: Option<(std::time::Instant, std::time::Instant)>,
    /// Acknowledgement datagrams the blackout dropped.
    pub(crate) acks_blacked_out: u64,
    /// Harness: frame acks (0x05) are dropped with this injector's probability
    /// between the two instants, and the number dropped.
    pub(crate) frame_ack_loss: Option<(
        crate::transport::loss_injection::LossInjector,
        std::time::Instant,
        std::time::Instant,
    )>,
    pub(crate) frame_acks_dropped: u64,
    /// Test knob: drop every client tile NACK at the door, so the loss detector
    /// and the probe are measured without the client's own repair requests.
    pub(crate) ignore_tile_nacks: bool,
    /// Cfg-gated outbound bandwidth cap for e2e tests / bench scenes.
    /// `None` ⇒ no rate limiting (the `GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP`
    /// env var was unset at construction time). Production code path is
    /// unaffected.
    pub(crate) outbound_bandwidth_cap: Option<crate::transport::bandwidth_cap::BandwidthCap>,
    /// Cfg-gated test hook: when `Some(value)`, `sample_all_path_stats`
    /// overrides `bytes_per_us` with this value instead of computing
    /// from quinn `cwnd / rtt`. Bypasses the slow QUIC bandwidth-discovery
    /// path so e2e tests can drive the headroom guard's override
    /// deterministically.
    /// Sourced from `GHOSTFRAME_TEST_FORCE_BYTES_PER_US` env var
    /// (parsed as f32). Unset / 0 / unparseable ⇒ None (no override).
    pub(crate) test_force_bytes_per_us: Option<f32>,
    /// Cfg-gated one-shot OOB-PalRle injection coordinate for e2e tests.
    /// When set to `Some((x, y))`, the next PalRle payload encoded for the
    /// matching tile coordinate is replaced with a hand-built bundled payload
    /// containing an out-of-bounds palette index. Cleared after firing once.
    pub(crate) oob_inject_at: Option<(u32, u32)>,
    /// Cfg-gated test hook: when true, the new-session handler preserves the
    /// `palette_table.delivered` bitset across the session reset (it still
    /// resets in_flight_carrying / ref_count / etc.). Drives the
    /// e2e_decode_error_thin_uncached round-trip by simulating a client
    /// that lost palette shadow without the server noticing.
    pub(crate) skip_palette_session_reset: bool,
    /// Cfg-gated deterministic drop plan for e2e tests: drops the Nth
    /// occurrence of a datagram carrying a named tile. Consulted in
    /// `send_to_all_sessions`, immediately after `outbound_loss` — this is
    /// the plaintext seam, the last point before QUIC encrypts the
    /// datagram, which is why the check lives here and not at the UDP/QUIC
    /// layer (see `drop_plan`'s module doc). `Arc<Mutex<_>>` because the
    /// harness needs to read the fired-count back out after `self` has been
    /// moved wholesale into a `spawn_local`'d task; see `set_drop_plan`.
    pub(crate) drop_plan: Option<Arc<std::sync::Mutex<crate::transport::drop_plan::DropPlan>>>,
}

/// Shared log of `(start, end)` tokio-clock instants; see `HarnessHooks::hold_log`.
#[cfg(any(test, feature = "browserless-harness"))]
pub(crate) type HoldLog = Arc<std::sync::Mutex<Vec<(std::time::Instant, std::time::Instant)>>>;

/// One scene frame's worth of pre-encoded tile work, injected by the
/// browserless harness in place of capture + classification.
///
/// Carries frame identity because enqueueing alone emits nothing: the arm
/// must also call `drain_scheduler_into_quinn`, which tags outbound
/// fragments with `seq` / `timestamp_us`.
#[cfg(any(test, feature = "browserless-harness"))]
#[derive(Debug, Clone)]
pub struct InjectedFrame {
    pub seq: u32,
    pub timestamp_us: u32,
    pub work: Vec<crate::transport::scheduler::TileWork>,
    /// Harness only: how long this frame's stand-in for the GPU and encode
    /// work takes, on tokio's clock. A task holds the frame for that long and
    /// hands it back, off the loop, the way the frame worker thread does for a
    /// real frame. A real frame's cost is CPU time, which a paused clock cannot
    /// see, so without this the browserless scenes could not model it at all.
    /// `None` (every existing scene) costs nothing.
    pub cost: Option<std::time::Duration>,
    /// Harness only: make this a scripted H.264 frame rather than tile work
    /// (see [`InjectedH264`]). `None` for every tile scene.
    pub h264: Option<InjectedH264>,
}

/// A scripted H.264 frame: the browserless harness's stand-in for the encoder.
///
/// The frame goes through the bridge's real H.264 path: the `RefManager`
/// plans it (`h264_refs`), an encoder run inline executes the plan (a PCM
/// writer, or the real openh264 library), and the commit and send path
/// (`send_h264_frame`: fragments, ledger, admission, probe cache) are
/// production's. The client reassembles and decodes what it is given, and the
/// result carries the truth log (the scenes,
/// `docs/design/h264-transport.md` section 10).
#[cfg(any(test, feature = "browserless-harness"))]
#[derive(Debug, Clone, Copy)]
pub struct InjectedH264 {
    /// Padded frame sizes of an IDR and of a P frame (0 for the natural size).
    pub idr_bytes: usize,
    pub p_bytes: usize,
    /// Frame size, for the dimensions datagram and resolution attribution.
    pub width: u32,
    pub height: u32,
    /// Where the frames come from.
    #[cfg(feature = "browserless-harness")]
    pub pcm: crate::encoder::h264_harness::PcmMode,
    /// An acked-reference scene runs production's rate policy and the padding
    /// it enables. Off, the encoder is not told a rate and nothing is padded
    /// (probe padding behind a reordering path stalls the stream; the scenes
    /// about loss and reordering keep it out of the way).
    #[cfg(feature = "browserless-harness")]
    pub pcm_rate_policy: bool,
    /// A scene sizes its frames from the rate the encoder was told (see
    /// [`crate::encoder::h264_harness::PcmRateModel`]) instead of from
    /// `idr_bytes` and `p_bytes`. `None`: fixed sizes.
    #[cfg(feature = "browserless-harness")]
    pub pcm_rate_model: Option<crate::encoder::h264_harness::PcmRateModel>,
    /// The scene's frame period, for the `RefManager`'s decode deadlines.
    #[cfg(feature = "browserless-harness")]
    pub pcm_cadence_us: u64,
    /// Mutation, with `pcm_rate_policy`: `true` turns the probe raise off, so a
    /// window is filled by padding alone. Production always raises; this is a
    /// control for the gates that compare against it.
    #[cfg(feature = "browserless-harness")]
    pub no_probe_raise: bool,
    /// Baseline and mutation, with `pcm_rate_policy`: the in-place policy's
    /// spike hold, `(hold in ms, releasable)`. `None`: as shipped
    /// (`SPIKE_HOLD_IN_PLACE`, let go early on a fall).
    #[cfg(feature = "browserless-harness")]
    pub spike_tune: Option<(u64, bool)>,
}

#[cfg(any(test, feature = "browserless-harness"))]
/// An injected frame waiting out its `cost`. See `HarnessHooks::held`.
pub(crate) struct HeldFrame {
    /// Read only by the hold log of the tests and the browserless harness.
    pub(crate) started: std::time::Instant,
    pub(crate) until: std::time::Instant,
    pub(crate) frame: InjectedFrame,
}

/// Upper bound on the turns one `step_until_idle` may take. A busy scene
/// needs tens; this only exists to turn a livelock into an error.
#[cfg(any(test, feature = "browserless-harness"))]
const MAX_TURNS_PER_STEP: usize = 1_000_000;

impl IoBridge {
    /// Test-only constructor that accepts a pre-built stream and server,
    /// bypassing the real ghostbridge connection. No tsnet node is held, so
    /// `_handle` is `None` and no `gbridge_close` is called on Drop.
    /// Available under `cfg(test)` or the `browserless-harness` feature; never
    /// in a production build.
    ///
    /// Defaults to `LibConfig::default()` — every transport/diagnostics
    /// knob production-inert — except the three loss-path diagnostics, which
    /// read their environment switches (see the body). Tests
    /// that need a specific config should call
    /// `new_with_lib_config_for_test` instead.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn new_with_stream_for_test(stream: TokioUnixStream, server: QuicServer) -> Self {
        // The three loss-path diagnostics keep their environment switches in
        // the harness (`GHOSTFRAME_RTO_PROBE`, `_ACK_ORDER_PROBE`, `_NO_RTO`:
        // the browserless tests' documented way to diagnose or mutate a run),
        // as when they were process-wide. Everything else stays inert.
        let env = crate::config::DiagnosticsConfig::from_env();
        let lib_config = crate::config::LibConfig {
            diagnostics_config: crate::config::DiagnosticsConfig {
                rto_probe: env.rto_probe,
                ack_order_probe: env.ack_order_probe,
                no_rto: env.no_rto,
                ..Default::default()
            },
            ..Default::default()
        };
        Self::new_with_lib_config_for_test(stream, server, lib_config)
    }

    /// Test-only constructor taking a full `LibConfig`, for tests that need
    /// to set specific transport/diagnostics knobs without touching the
    /// process environment. `new_with_stream_for_test` is this with
    /// `LibConfig::default()`.
    /// Available under `cfg(test)` or the `browserless-harness` feature; never
    /// in a production build.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn new_with_lib_config_for_test(
        stream: TokioUnixStream,
        server: QuicServer,
        lib_config: crate::config::LibConfig,
    ) -> Self {
        // Warm rayon's global thread pool so the first PalRLE-heavy frame
        // doesn't pay thread-spin-up latency on the hot path.
        IntoParallelIterator::into_par_iter(0..1u32).for_each(|_| {});

        let local_addr = "0.0.0.0:443".parse().unwrap();
        // No tailnet here, so no WhoIs. The gate still runs the real rule,
        // against an in-memory source that reports every peer as this
        // node's owner. Only these test constructors install it.
        let mut server = server;
        server.set_peer_gate(PeerGate::single_owner_for_tests());
        Self::base(
            stream.into(),
            server,
            lib_config,
            BaseDiffs {
                handle: None,
                local_addr,
                frame_backend: None,
            },
        )
    }

    /// Rebuild the model controller with these settings. Call
    /// before the first connection; harness only, because production reads
    /// them through `LibConfig`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn use_model_controller_for_test(&mut self, settings: crate::config::ModelSettings) {
        self.install_model_controller(settings);
    }

    /// The openh264 library an injected `PcmMode::OpenH264` scene opens (what
    /// the daemon gets from `LibConfig`; the harness's bridge is built
    /// without one). `None`: the system's.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_openh264_lib_for_test(&mut self, lib: Option<std::path::PathBuf>) {
        self.h264.openh264_lib = lib.as_deref().map(Arc::<std::path::Path>::from);
    }

    /// The VA-API render node libva-direct opens in an injected scene (what
    /// the daemon gets from `LibConfig`). `None`: the default node.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_vaapi_device_for_test(&mut self, device: Option<Arc<str>>) {
        self.h264.vaapi_device = device;
    }

    /// Set the FEC block mode (the daemon is always adaptive; this
    /// selects the off control arm or fixed parameters). Meant for a bridge with nothing open.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_fec_mode_for_test(&mut self, mode: crate::config::FecMode) {
        self.fec.fec_mode = mode;
        self.fec.fec_live = mode.initial_live();
        self.fec.fec_adapt = matches!(mode, crate::config::FecMode::Adaptive)
            .then(crate::transport::fec_tx::adapt::FecAdapt::new);
        self.wire.packer.set_blocks(self.fec.fec_live);
    }

    /// Allow (`true`, the default) or forbid the adaptive controller's frame
    /// notch. Test only: the control arm of a frame-notch scene. Call after
    /// `set_fec_mode_for_test`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_fec_frame_notch_for_test(&mut self, frame: bool) {
        if self.fec.fec_adapt.is_some() {
            self.fec.fec_adapt = Some(crate::transport::fec_tx::adapt::FecAdapt::with_frame_notch(
                frame,
            ));
        }
    }

    /// Set fixed FEC block parameters. `None` is the off control arm.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_fec_blocks_for_test(&mut self, params: Option<crate::config::FecBlockParams>) {
        self.set_fec_mode_for_test(params.into());
    }

    /// Change the live block parameters at a block boundary
    /// (`apply_fec_live`), for a test.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn apply_fec_live_for_test(&mut self, params: Option<crate::config::FecBlockParams>) {
        self.apply_fec_live(params);
    }

    /// Replace the QUIC peer gate, for a test that needs a specific policy
    /// or a background identity source.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_peer_gate_for_test(&mut self, gate: PeerGate) {
        self.server.set_peer_gate(gate);
    }

    /// MEASUREMENT ONLY: install a real GPU frame processor on a test
    /// bridge so `process_frame` takes the production GPU path.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_gpu_frame_processor_for_measurement(&mut self, p: GpuFrameProcessor) {
        self.frame_path.frame_pipeline = Some(FramePipeline::new(Box::new(GpuBackend::new(p))));
    }

    /// Install a frame backend (a fake with controllable latency, or a
    /// recording one) in place of the GPU one.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_frame_backend(&mut self, backend: Box<dyn FrameBackend>) {
        self.frame_path.frame_pipeline = Some(FramePipeline::new(backend));
    }

    /// Hold an injected frame for its `cost`: it is applied when the loop's
    /// select reaches the deadline (arm 3c), and the loop serves the network
    /// meanwhile. Stands in for the worker thread's GPU and encode time in
    /// browserless scenes, where CPU time is invisible to a paused clock.
    #[cfg(any(test, feature = "browserless-harness"))]
    fn hold_injected_frame(&mut self, inj: InjectedFrame, cost: std::time::Duration) {
        let started = now_std();
        self.hooks.held = Some(HeldFrame {
            started,
            until: started + cost,
            frame: inj,
        });
    }

    /// Frame-carrying variant of the test constructor, accepting a pre-built
    /// stream, server, and frame channel. Delegates to `new_with_stream_for_test`
    /// and adds frame injection support.
    /// Available under `cfg(test)` or the `browserless-harness` feature; never
    /// in a production build.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn new_with_frames_for_test(
        stream: TokioUnixStream,
        server: QuicServer,
        frame_rx: mpsc::Receiver<FrameSubmission>,
    ) -> Self {
        let mut bridge = Self::new_with_stream_for_test(stream, server);
        bridge.frame_rx = Some(frame_rx);
        bridge
    }

    /// Injection-carrying variant of the test constructor, accepting a
    /// pre-built stream, server, and injected-tile-work channel. Delegates
    /// to `new_with_stream_for_test` and adds tile-injection support for the
    /// browserless harness.
    /// Available under `cfg(test)` or the `browserless-harness` feature; never
    /// in a production build.
    /// `grid_cols`/`grid_rows` size the scheduler once, up front, from the
    /// scene's known dimensions — mirroring how the real capture path sizes
    /// it from the frame's `TileGrid` in `dispatch_dirty_tiles_via_scheduler`.
    /// See `apply_injected_frame` for why this must not change mid-scene.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn new_with_injection_for_test(
        stream: TokioUnixStream,
        server: QuicServer,
        inject_rx: mpsc::Receiver<InjectedFrame>,
        grid_cols: u32,
        grid_rows: u32,
    ) -> Self {
        let mut bridge = Self::new_with_stream_for_test(stream, server);
        bridge.tile.scheduler.resize(grid_cols, grid_rows);
        bridge.hooks.inject_rx = Some(inject_rx);
        bridge
    }

    /// Constructor for a bridge the caller steps by hand: injection channel
    /// as `new_with_injection_for_test`, but reading and writing an in-memory
    /// pipe instead of a socketpair, and answering peer lookups in place.
    /// Drive it with [`step_until_idle`](Self::step_until_idle), never `run`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn new_stepped_for_test(
        stream: MemStream,
        server: QuicServer,
        inject_rx: mpsc::Receiver<InjectedFrame>,
        grid_cols: u32,
        grid_rows: u32,
    ) -> Self {
        // `new_with_lib_config_for_test` wants a socket; build on a throwaway
        // pair and swap the real stream in before anything is read.
        let (dummy, _peer) = TokioUnixStream::pair().expect("socketpair for a placeholder stream");
        let mut bridge =
            Self::new_with_injection_for_test(dummy, server, inject_rx, grid_cols, grid_rows);
        bridge.stream = BridgeStream::Mem(stream);
        bridge.hooks.inline_peer_lookups = true;
        bridge
    }

    /// Turn the event loop until it has nothing ready, then return.
    ///
    /// This is `run()`'s own body ([`turn`](Self::turn)), polled by hand
    /// instead of by a spawned task: when it returns, every source the loop
    /// selects over (inbound bytes, injected frames, a held frame, the next
    /// QUIC timer) is not ready *at the current instant*, and the caller owns
    /// the clock. Nothing here awaits anything that can complete later, so
    /// the number and order of turns is a function of the inputs alone.
    ///
    /// The dropped, pending turn is safe to drop: with whole frames pushed
    /// into the pipe the inbound `read_exact` either completes in one poll or
    /// has consumed nothing, and every other arm is rebuilt each turn.
    ///
    /// Returns the number of turns that completed, or an error from the loop.
    /// A [`TurnEnd::Eof`] ends the stepping early.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn step_until_idle(&mut self) -> Result<usize, BridgeError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll, Wake};

        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let waker = std::task::Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        let mut turns = 0usize;
        loop {
            // A loop that never goes idle (a timer that stays due, say) would
            // otherwise hang the caller's thread; production would spin too,
            // but a harness must say so.
            if turns >= MAX_TURNS_PER_STEP {
                return Err(BridgeError::NotIdle(MAX_TURNS_PER_STEP));
            }
            flag.0.store(false, Ordering::SeqCst);
            // Unconstrained: tokio's cooperative budget would make a long
            // enough run of ready channel reads report Pending, which here
            // would end the step early for no reason related to the scene.
            let mut fut = Box::pin(tokio::task::unconstrained(self.turn()));
            let polled = fut.as_mut().poll(&mut cx);
            drop(fut);
            match polled {
                Poll::Ready(Ok(TurnEnd::Continue)) => turns += 1,
                Poll::Ready(Ok(TurnEnd::Eof)) => return Ok(turns),
                Poll::Ready(Err(e)) => return Err(e),
                // Pending after the select picked an arm means a handler (or
                // `post_turn`) awaited something that was not ready. Dropping
                // the turn here, as the arms below do, would silently throw
                // away the rest of that handler: a half-read frame body, a
                // half-applied step. Say so instead.
                Poll::Pending if self.hooks.arm_picked => {
                    return Err(BridgeError::PendingInHandler);
                }
                // Woken while polled means "poll me again" (a yield), not
                // "waiting on something external".
                Poll::Pending if flag.0.load(Ordering::SeqCst) => {}
                Poll::Pending => return Ok(turns),
            }
        }
    }

    /// The earliest instant at which the loop has something to do without any
    /// new input: the QUIC timer, a display-mode debounce, a close deadline or
    /// a held frame. The stepping caller sleeps its clock to the minimum of
    /// this and its own deadlines.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn next_wake_for_harness(&mut self) -> Option<std::time::Instant> {
        // Not part of `next_wake_deadline`: that feeds the loop's timer arm,
        // which sits ahead of the held-frame arm and would starve it.
        let held = self.hooks.held.as_ref().map(|h| h.until);
        [self.next_wake_deadline(), held]
            .into_iter()
            .flatten()
            .min()
    }

    /// Install a deterministic drop plan, for a caller that is about to move
    /// `self` into a `spawn_local`'d task (as the browserless harness does
    /// with `IoBridge::run`) and needs a way to both drive the plan from
    /// inside `send_to_all_sessions` and read its fired-count back out
    /// afterwards. Unlike the snapshot (`snapshot_rx`), the `Arc` here
    /// originates with the *caller* (it already holds the rules to enforce)
    /// rather than with the bridge, so this is a setter rather than a
    /// handle getter — but the reason an `Arc<Mutex<_>>` is needed at all is
    /// the same ownership problem: once `self` is owned by a spawned task, a
    /// plain `&self`/`&mut self` accessor is unreachable, so the caller must
    /// keep its own clone of the `Arc` from *before* the move and read the
    /// clone's contents *after* aborting the task.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_drop_plan(
        &mut self,
        plan: Arc<std::sync::Mutex<crate::transport::drop_plan::DropPlan>>,
    ) {
        self.hooks.loss.drop_plan = Some(plan);
    }

    /// Record the `(start, end)` of every injected-frame `cost` hold. See
    /// `hold_log`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_hold_log(&mut self, log: HoldLog) {
        self.hooks.hold_log = Some(log);
    }

    /// Record, in `log`, the tokio-clock instant at which the inbound arm
    /// takes each packet off the socket. See `inbound_read_log`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_inbound_read_log(&mut self, log: Arc<std::sync::Mutex<Vec<std::time::Instant>>>) {
        self.hooks.inbound_read_log = Some(log);
    }

    /// Drop every acknowledgement datagram that arrives in `[from, until)`
    /// (see `ack_blackout`).
    #[cfg(any(test, feature = "test-loss-injection"))]
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn set_ack_blackout(&mut self, from: std::time::Instant, until: std::time::Instant) {
        self.hooks.loss.ack_blackout = Some((from, until));
    }

    /// Drop frame acks (0x05) with probability `p` between `from` and `until`
    /// (seeded, deterministic): the loss of the feedback alone, with every
    /// frame datagram and transport ack intact.
    #[cfg(any(test, feature = "test-loss-injection"))]
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn set_frame_ack_loss(
        &mut self,
        p: f32,
        seed: u64,
        from: std::time::Instant,
        until: std::time::Instant,
    ) {
        self.hooks.loss.frame_ack_loss = Some((
            crate::transport::loss_injection::LossInjector::new(
                p,
                |dg| dg.first() == Some(&crate::transport::protocol::FRAME_ACK_ENVELOPE),
                seed,
            ),
            from,
            until,
        ));
    }

    /// Drop every client tile NACK at the door (see `ignore_tile_nacks`).
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_ignore_tile_nacks(&mut self, ignore: bool) {
        self.hooks.loss.ignore_tile_nacks = ignore;
    }

    /// Clone of the scheduler's record of tiles that have had a pass 0 sent.
    /// Call before moving `self` into a task; read after aborting it.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn pass0_sent_handle(&self) -> Arc<std::sync::Mutex<std::collections::HashSet<(u8, u8)>>> {
        self.tile.scheduler.pass0_sent_handle()
    }

    /// Drive exactly one injected frame: enqueue its work, then attempt the
    /// drain. Returns the number of items `apply_injected_frame` actually
    /// enqueued into the scheduler — NOT the number of items submitted in
    /// the batch. Tiles outside the fixed grid are skipped and excluded
    /// from the count (see `apply_injected_frame`'s grid-bounds check), so
    /// a harness asserting on this value gets an accurate signal that work
    /// was dropped instead of a false "all delivered".
    ///
    /// This awaits the next message on `inject_rx`: on an open channel
    /// with nothing queued yet, the call blocks until a frame arrives (or
    /// the sender drops the channel) — it does **not** time out on its
    /// own. Under `tokio::time::pause()` (the reason the
    /// `browserless-harness` feature exists) that means a scene which
    /// never sends another frame hangs here indefinitely rather than
    /// returning 0. Returns 0 only when the channel is closed or was
    /// never set up (`inject_rx.is_none()`). Callers that want to poll
    /// "is a frame ready right now" instead of blocking should use
    /// `try_drain_injection_for_test`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub async fn drain_injection_for_test(&mut self) -> usize {
        let inj = match self.hooks.inject_rx.as_mut() {
            Some(rx) => match rx.recv().await {
                Some(f) => f,
                None => return 0,
            },
            None => return 0,
        };
        self.apply_injected_frame(inj)
    }

    /// Non-blocking counterpart to `drain_injection_for_test`. If a frame
    /// is already queued on `inject_rx`, drains and applies it exactly
    /// like the blocking version and returns the number of items
    /// enqueued (same submitted-vs-enqueued distinction applies). If
    /// nothing is queued right now — or the channel is closed or was
    /// never set up — returns 0 immediately instead of waiting.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn try_drain_injection_for_test(&mut self) -> usize {
        let inj = match self.hooks.inject_rx.as_mut() {
            Some(rx) => match rx.try_recv() {
                Ok(f) => f,
                Err(_) => return 0,
            },
            None => return 0,
        };
        self.apply_injected_frame(inj)
    }

    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn scheduler_peek_for_test(&self) -> Vec<crate::transport::scheduler::TileWork> {
        self.tile.scheduler.peek_for_test()
    }

    /// Same as `scheduler_peek_for_test`, but for `refinement_queue` — lets
    /// a test confirm CDF53 injected work lands in the pass-major-drained
    /// queue rather than the FIFO one.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn scheduler_refinement_peek_for_test(&self) -> Vec<crate::transport::scheduler::TileWork> {
        self.tile.scheduler.refinement_peek_for_test()
    }
}

/// What the injected arm of `IoBridge::turn` receives: a frame, or the channel
/// closing (`None`).
#[cfg(any(test, feature = "browserless-harness"))]
pub(super) type Injected = Option<InjectedFrame>;
/// A daemon build has nothing to inject: the type has no values, so the
/// handler below cannot have anything to take.
#[cfg(not(any(test, feature = "browserless-harness")))]
pub(super) type Injected = Option<std::convert::Infallible>;

/// The injection channel: a receiver in a harness build, nothing in a daemon
/// build. Named types, not `Option`s, so the daemon's field has no harness type
/// in it.
#[cfg(any(test, feature = "browserless-harness"))]
pub(crate) type InjectRx = Option<mpsc::Receiver<InjectedFrame>>;
#[cfg(not(any(test, feature = "browserless-harness")))]
#[derive(Default)]
pub(crate) struct InjectRx;

/// The frame waiting out its `cost` (harness build), or nothing.
#[cfg(any(test, feature = "browserless-harness"))]
pub(crate) type Held = Option<HeldFrame>;
#[cfg(not(any(test, feature = "browserless-harness")))]
#[derive(Default)]
pub(crate) struct Held;

/// Arm 3b's receive. Pending forever when there is no channel, and in a daemon
/// build. A function of the one field, not a method of the bridge or the hooks,
/// so the arm's future borrows only that field and the `select!` keeps its
/// other borrows.
#[cfg(any(test, feature = "browserless-harness"))]
pub(super) async fn recv_injected(rx: &mut InjectRx) -> Injected {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => pending().await,
    }
}

#[cfg(not(any(test, feature = "browserless-harness")))]
pub(super) async fn recv_injected(_rx: &mut InjectRx) -> Injected {
    pending().await
}

/// Arm 3b's guard: one held frame at a time, so frames still apply in order.
#[cfg(any(test, feature = "browserless-harness"))]
pub(super) fn injection_free(held: &Held) -> bool {
    held.is_none()
}

#[cfg(not(any(test, feature = "browserless-harness")))]
pub(super) fn injection_free(_held: &Held) -> bool {
    true
}

/// Arm 3c's deadline: when the held frame's hold is over. Pending forever when
/// nothing is held, and in a daemon build.
#[cfg(any(test, feature = "browserless-harness"))]
pub(super) async fn held_deadline(held: &Held) {
    match held.as_ref() {
        Some(h) => sleep_until(TokioInstant::from_std(h.until)).await,
        None => pending::<()>().await,
    }
}

#[cfg(not(any(test, feature = "browserless-harness")))]
pub(super) async fn held_deadline(_held: &Held) {
    pending::<()>().await
}

impl IoBridge {
    /// Arm 3b's handler.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(super) fn on_injected(&mut self, injected: Injected) {
        match injected {
            Some(inj) => match inj.cost {
                Some(cost) => self.hold_injected_frame(inj, cost),
                None => {
                    self.apply_injected_frame(inj);
                }
            },
            None => {
                self.hooks.inject_rx = None;
            }
        }
    }

    #[cfg(not(any(test, feature = "browserless-harness")))]
    pub(super) fn on_injected(&mut self, injected: Injected) {
        if let Some(never) = injected {
            match never {}
        }
    }

    /// Arm 3c's handler: log the hold and apply the frame.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(super) fn on_held_over(&mut self) {
        if let Some(held) = self.hooks.held.take() {
            if let Some(log) = self.hooks.hold_log.as_ref() {
                log.lock()
                    .expect("hold_log mutex poisoned")
                    .push((held.started, now_std()));
            }
            self.apply_injected_frame(held.frame);
        }
    }

    #[cfg(not(any(test, feature = "browserless-harness")))]
    pub(super) fn on_held_over(&mut self) {}
}

impl IoBridge {
    /// Enqueue an injected frame's tile work into the scheduler, then
    /// attempt to drain it to the wire. Used by both the `run()` select
    /// arm and the `drain_injection_for_test` test accessor, so the two
    /// paths cannot drift apart.
    ///
    /// Enqueuing alone would leave the work sitting in the scheduler
    /// forever: `drain_scheduler_into_quinn` is the only thing that turns
    /// queued `TileWork` into datagrams (see its two production callers,
    /// `dispatch_dirty_tiles_via_scheduler` and the admission pass after
    /// each drain). If there's no connected session yet,
    /// `compute_max_datagram_size` returns `None` and the drain is
    /// skipped — the work stays queued for the next opportunity.
    ///
    /// Returns the number of tiles actually enqueued into the scheduler.
    /// This is NOT the number of tiles submitted in `inj.work`: tiles
    /// outside the fixed grid are skipped by the bounds check below, so
    /// the two counts diverge whenever a harness scene mis-sizes its
    /// grid. Callers that need to know work was dropped (as opposed to
    /// merely queued) must use this return value, not `inj.work.len()`.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub(super) fn apply_injected_frame(&mut self, inj: InjectedFrame) -> usize {
        // The scripted H.264 encoder is the full harness's; a build with only
        // `cfg(test)` has no `apply_injected_h264`.
        #[cfg(feature = "browserless-harness")]
        if let Some(h) = inj.h264 {
            self.apply_injected_h264(inj.seq, inj.timestamp_us, h);
            return 0;
        }
        // Tile work after H.264 frames is the classifier's H264 -> TileCodec
        // flip (`classify_and_dispatch`): what was in flight is abandoned. An
        // empty injection is a heartbeat, not a mode.
        if !inj.work.is_empty() && self.mode.frame_mode == crate::tile::FrameMode::H264 {
            self.abandon_h264_inflight(inj.seq, now_std());
            self.mode.frame_mode = crate::tile::FrameMode::TileCodec;
        }
        // The scheduler grid is normally sized by the real capture path
        // (`dispatch_dirty_tiles_via_scheduler`, keyed off the frame's
        // actual dimensions via `TileGrid`). Injected work bypasses that
        // path entirely, so on a bridge that only ever receives injected
        // frames the scheduler is still at its construction-time (0, 0)
        // and `Scheduler::enqueue`'s bounds `debug_assert` would fire for
        // any real tile coordinate. `new_with_injection_for_test` sizes
        // the grid once, up front, from the scene's known dimensions.
        //
        // Never resize here: `Scheduler::resize` clears the priority
        // queue, the refinement queue, and every CDF53 pass-ACK record,
        // so growing the grid mid-scene would silently discard in-flight
        // work — e.g. a multi-frame scene that rewrites tile (0,0) across
        // several frames would have its queued/refinement/ACK state wiped
        // the moment a later frame first touches a tile outside the
        // original bounding box. That failure mode is invisible at the
        // call site: tiles simply never converge, with no error anywhere.
        // Coordinates outside the fixed grid are a harness-author bug —
        // surface them loudly instead of growing around them.
        let cols = self.tile.scheduler.cols();
        let rows = self.tile.scheduler.rows();
        let mut enqueued_count = 0usize;
        // Accumulate out-of-grid tiles instead of logging per-tile: a
        // mis-sized harness grid injects whole frames of out-of-grid work
        // at scene rate (e.g. 60 tiles/frame x 30 fps), and a five-line
        // `error!` per tile would bury the one summary line that actually
        // matters under ~1800 identical records per second.
        let mut out_of_grid_skipped = 0usize;
        let mut first_out_of_grid: Option<(u8, u8)> = None;

        // Newer content for a tile must invalidate whatever is still queued
        // for it, exactly as the capture path's `bump_generation` does. Skip
        // this and two versions of the same tile sit in the queue at once;
        // whichever drains later is rendered last, and since
        // `drain_scheduler_into_quinn` stamps every tile it drains with the
        // *draining* frame's seq rather than the enqueuing frame's, the older
        // content can arrive labelled newer and win.
        //
        // Done once per distinct tile before the enqueue loop, not per work
        // item: a Cdf53 tile contributes 14 pass items for the same
        // coordinate, and superseding per item would drop this very frame's
        // earlier passes.
        let mut superseded: Vec<(u8, u8)> = Vec::new();
        for work in &inj.work {
            if work.tile_x as u32 >= cols || work.tile_y as u32 >= rows {
                continue;
            }
            let coord = (work.tile_x, work.tile_y);
            if !superseded.contains(&coord) {
                // The scheduler's half of a bump (the harness supplies its own
                // generations, so it does not bump) AND the transport's half.
                // Without the latter the superseded generations' passes sit in
                // the retransmit cache and are re-sent by RTO for up to 30 s.
                self.cancel_in_flight_for_tile(coord.0, coord.1);
                self.tile
                    .scheduler
                    .supersede_pending_for_tile(coord.0, coord.1);
                superseded.push(coord);
            }
        }

        for work in inj.work {
            if work.tile_x as u32 >= cols || work.tile_y as u32 >= rows {
                out_of_grid_skipped += 1;
                first_out_of_grid.get_or_insert((work.tile_x, work.tile_y));
                continue;
            }
            // Route CDF53 passes through `refinement_queue` so they get
            // `drain_refinement_pass_major`'s pass-major drain, exactly as
            // the production capture path does via `enqueue_refinement_at`.
            // Everything else (Solid/PalRle/Raw single-pass work) keeps
            // going through `enqueue_at` -> `priority_queue` -> FIFO drain,
            // unchanged. `enqueue_refinement_work_at` pushes the harness's
            // already-formed `TileWork` as-is, preserving its `pass_idx`/
            // `total_passes` exactly rather than rebuilding them by
            // position — load-bearing when a scene submits a partial or
            // out-of-order set of passes. See
            // docs/specs/bwe-tier-latency-baseline.md's "Correction: the
            // harness never exercises pass-major ordering".
            if work.codec == Codec::Cdf53 {
                self.tile
                    .scheduler
                    .enqueue_refinement_work_at(work, now_std());
            } else {
                self.tile.scheduler.enqueue_at(work, now_std());
            }
            enqueued_count += 1;
        }
        if let Some((tile_x, tile_y)) = first_out_of_grid {
            tracing::error!(
                target: LOG_TARGET,
                skipped = out_of_grid_skipped,
                first_tile_x = tile_x,
                first_tile_y = tile_y,
                grid_cols = cols,
                grid_rows = rows,
                "apply_injected_frame: tile coordinate(s) outside the \
                 scheduler grid fixed at construction — skipped (first \
                 offender shown, `skipped` is the count for this frame). \
                 Pass the scene's true grid_cols/grid_rows to \
                 new_with_injection_for_test instead of relying on \
                 growth-on-demand."
            );
        }
        // This gate is load-bearing for dimensions, not just for the
        // drain: `emit_frame_dimensions` below only runs inside it. With
        // no session connected yet, `compute_max_datagram_size()` returns
        // `None` and the whole block — including `emit_frame_dimensions`
        // — is skipped for that frame. Emitting dimensions unconditionally
        // here would burn all of `FRAME_DIMENSIONS_RETRANSMITS` into the
        // void with nobody connected to receive them; by the time a client
        // does connect, `dims_changed` in `emit_frame_dimensions` is false
        // (the dimensions haven't changed since the burned attempts) and
        // the retransmit counter is already exhausted, so the new client
        // would never learn the grid size. `fire_session_reset` re-arming
        // `dimensions_retransmits_left` (`:2468`) is what actually covers
        // reconnects — this gate just has to not waste the budget before
        // there is anyone to receive it.
        if let Some(max_frag) = self.compute_max_datagram_size() {
            // Tell the client the canvas / tile-grid size before draining
            // any tile work, mirroring process_frame_cpu (:2388) and
            // process_frame_gpu (:2500) — the injected path bypasses capture
            // entirely, so nothing else on this path would ever emit frame
            // dimensions, and a browserless client would receive tile
            // datagrams for a grid it was never told the size of.
            // `emit_frame_dimensions` only re-arms its retransmit counter
            // when (width, height) actually changes (`last_emitted_dimensions`,
            // :1241-1245), so calling it on every injected frame is safe even
            // though the harness's grid is fixed for the bridge's lifetime.
            // Width/height come from the scheduler grid fixed at construction
            // (`cols`/`rows` above) scaled by the same `crate::tile::TILE_SIZE`
            // (32px) edge the real capture path derives its grid from
            // (`tile::mod.rs`'s `TileGrid::try_new`).
            self.emit_frame_dimensions(
                inj.seq,
                cols * crate::tile::TILE_SIZE,
                rows * crate::tile::TILE_SIZE,
            );

            // Production queues the frame's FRAME_INFO when it commits a
            // frame with dirty tiles; a heartbeat (nothing enqueued) is not one.
            if enqueued_count > 0 {
                self.note_capture_start();
                self.queue_frame_info(inj.seq, inj.timestamp_us, None, None);
            }

            // The admission pass -- rate, depth gate, drain -- is shared with
            // `dispatch_dirty_tiles_via_scheduler` via `emit_via_scheduler`.
            // See its doc comment.
            self.emit_via_scheduler(inj.seq, max_frag);
        }
        // Mirror the frame path's post-dispatch sweep of stuck entries.
        self.sweep_stuck_entries();
        enqueued_count
    }
}

#[cfg(test)]
mod stepping_tests {
    use super::*;
    use crate::transport::ghostbridge::encode_frame;
    use crate::transport::io_bridge::mem_stream_pair;

    fn stepped() -> (IoBridge, MemStream) {
        let (ours, theirs) = mem_stream_pair();
        let (_tx, rx) = mpsc::channel(1);
        let server = QuicServer::new().expect("server");
        (
            IoBridge::new_stepped_for_test(ours, server, rx, 4, 4),
            theirs,
        )
    }

    /// A handler that awaits something not ready must be an error: the
    /// stepper drops a pending turn, which throws away the rest of the
    /// handler. Here the frame header is in the pipe and its body is not, so
    /// `process_inbound`'s body `read_exact` goes Pending after the select
    /// picked the inbound arm.
    #[tokio::test]
    async fn a_handler_that_goes_pending_mid_turn_is_an_error_not_a_dropped_half_turn() {
        let (mut bridge, theirs) = stepped();
        let frame = encode_frame(&[1, 2, 3], &"127.0.0.1:9".parse().unwrap());
        theirs.push(&frame[..8]);
        let err = bridge
            .step_until_idle()
            .expect_err("a Pending inside a handler must not be swallowed");
        assert!(matches!(err, BridgeError::PendingInHandler), "{err}");
        assert!(
            err.to_string().contains("Pending inside a handler"),
            "{err}"
        );
    }

    /// Control, so the test above cannot pass by erroring on anything: the
    /// same frame, whole, steps cleanly, and so does an empty pipe.
    #[tokio::test]
    async fn a_whole_frame_and_an_idle_pipe_step_cleanly() {
        let (mut bridge, theirs) = stepped();
        assert!(bridge.step_until_idle().is_ok(), "idle pipe");
        theirs.push(&encode_frame(&[1, 2, 3], &"127.0.0.1:9".parse().unwrap()));
        let turns = bridge.step_until_idle().expect("whole frame");
        assert!(turns >= 1, "premise: the frame was taken ({turns} turns)");
    }
}
