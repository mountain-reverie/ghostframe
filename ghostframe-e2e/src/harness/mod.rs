// SPDX-License-Identifier: AGPL-3.0-or-later
//! Public harness library for ghostframe e2e tests and the Layer B
//! bench binary (this crate's `codec_report`).
//!
//! Sub-modules group helpers by concern; everything is re-exported
//! from `ghostframe_e2e::harness` for convenience.

pub mod browser;
pub mod browserless;
pub mod cc_probe;
pub mod cleanup;
pub mod containers;
pub mod e2e_certs;
pub mod e2e_setup;
pub mod failure_dump;
pub mod fixtures;
pub mod framebuffer;
pub mod h264_scene;
pub mod load_profile;
pub mod net_shape;
pub mod pixels;
pub mod process_env;
pub mod scene;
pub mod scene_tiles;
pub mod scroll_scene;
pub mod signals;
pub mod stats_tap;
pub mod tailnet_probe;
pub mod transport;
pub mod weston;

// Flat re-exports so callers can `use ghostframe_e2e::harness::*;` and
// get the flat helper API the e2e tests use.
pub use browser::{
    BrowserSession, ChromiumSession, FirefoxLaunch, FirefoxSession, KeyEventKind, PointerEventKind,
    run_input_dispatch_smoke,
};
pub use cleanup::{
    AckedRefEvidence, AckedRefOutcome, InboundStreamHealth, acked_ref_evidence,
    acked_ref_evidence_for, acked_ref_outcome, cleanup_stale_xvfb_sockets, inbound_stream_health,
    read_server_logs_stripped, report_acked_ref_outcome, require_vaapi, wait_for_acked_ref_outcome,
};
pub use containers::{
    NETWORK_NAME, TestNode, create_preauth_key, docker_run_in_container, register_server_node,
    start_server_and_register,
};
pub use e2e_setup::{
    E2eServerSetup, E2eServerSpec, SERVER_HEADSCALE_USER, setup_e2e_server, setup_e2e_server_as,
    wait_for_frames,
};
pub use pixels::{assert_ssim_against_golden, decode_screenshot};
pub use scene::{
    ClientDiagnosticRecord, CodecHistogram, FrameMode, ProcSample, SceneResult, SceneSpec,
    ServerTelemetryRecord, run_scene,
};
pub use transport::{
    UdpDialer, start_forwarder, start_forwarder_pair, start_static_server, start_tcp_forwarder,
    tailnet_udp_dialer,
};
pub use weston::{WestonGuard, parse_weston_xwayland_display, spawn_weston_headless};
