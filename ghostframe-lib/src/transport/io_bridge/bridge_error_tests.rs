// SPDX-License-Identifier: AGPL-3.0-or-later
//! `BridgeError`: the seam every startup and event-loop failure crosses. A
//! caller matches a variant instead of reading text or calling `downcast_ref`,
//! and the text of each variant is the text of the boxed error it replaced.
//!
//! Review 2026-11-25, LD-2c.

use super::*;
use crate::transport::ghostbridge::{GhostbridgeError, WebServerError, WhoIsError};
use crate::transport::quic::QuicSetupError;

#[test]
fn bridge_error_is_send_sync_and_a_std_error() {
    fn check<T: Send + Sync + 'static + std::error::Error>() {}
    check::<BridgeError>();
}

/// The texts the boxed errors carried: the journal and the e2e's asserted
/// substrings depend on them.
#[test]
fn display_keeps_the_text_the_boxed_errors_had() {
    assert_eq!(
        BridgeError::NoGpu(GpuError::NoDevice("none".into())).to_string(),
        "no usable GPU: the server needs a Vulkan compute device and has no software path (none)"
    );
    assert_eq!(
        BridgeError::from(GhostbridgeError::Ffi("gbridge_up", -7)).to_string(),
        GhostbridgeError::Ffi("gbridge_up", -7).to_string()
    );
    assert_eq!(
        BridgeError::from(WebServerError::HttpsCertsDisabled).to_string(),
        WebServerError::HttpsCertsDisabled.to_string()
    );
    assert_eq!(
        BridgeError::ListenAddr("nope".into()).to_string(),
        "invalid listen_addr: nope"
    );
    assert_eq!(
        BridgeError::NoTailnetIp.to_string(),
        "tsnet node reported no tailnet IPs"
    );
    assert_eq!(
        BridgeError::NoAccessPolicy.to_string(),
        "IoBridge has a tsnet handle but no access policy"
    );
    assert_eq!(
        BridgeError::Identity(WhoIsError::NotFound).to_string(),
        format!(
            "cannot determine this node's tailnet identity ({}); refusing to start \
             without an access policy",
            WhoIsError::NotFound
        )
    );
    assert_eq!(
        BridgeError::FrameWorker("the frame worker has stopped".into()).to_string(),
        "the frame worker has stopped"
    );
    assert_eq!(
        BridgeError::NotIdle(7).to_string(),
        "the bridge took 7 turns without going idle"
    );
}

/// `kind_str` names the variant, and no two variants share a name: a log field
/// that cannot tell "no GPU" from "tailnet" would defeat the point.
#[test]
fn kind_str_names_every_variant_distinctly() {
    let all = [
        BridgeError::NoGpu(GpuError::NoDevice(String::new())),
        BridgeError::Ghostbridge(GhostbridgeError::Frame("x")),
        BridgeError::WebServer(WebServerError::ListenFailed),
        BridgeError::Quic(QuicSetupError::Config(String::new())),
        BridgeError::Io(io::Error::other("x")),
        BridgeError::Identity(WhoIsError::NotFound),
        BridgeError::NoTailnetIp,
        BridgeError::ListenAddr(String::new()),
        BridgeError::NoAccessPolicy,
        BridgeError::FrameWorker(String::new()),
        BridgeError::NotIdle(0),
        BridgeError::PendingInHandler,
    ];
    let names: std::collections::HashSet<_> = all.iter().map(BridgeError::kind_str).collect();
    assert_eq!(names.len(), all.len(), "kind_str repeats a name");
    let pinned = [
        "no_gpu",
        "ghostbridge",
        "web_server",
        "quic",
        "io",
        "identity",
        "no_tailnet_ip",
        "listen_addr",
        "no_access_policy",
        "frame_worker",
        "not_idle",
        "pending_in_handler",
    ];
    for (e, want) in all.iter().zip(pinned) {
        assert_eq!(e.kind_str(), want);
    }
}

/// A host with no GPU is `NoGpu`, not an `io::Error` a caller has to read.
#[test]
fn no_gpu_is_matchable_and_keeps_the_cause() {
    let err = match require_gpu_backend(Err(GpuError::NoDevice("no Vulkan device".into()))) {
        Ok(_) => panic!("startup must fail without a GPU"),
        Err(e) => e,
    };
    match err {
        BridgeError::NoGpu(GpuError::NoDevice(why)) => assert_eq!(why, "no Vulkan device"),
        other => panic!("expected NoGpu(NoDevice), got {other:?}"),
    }
}

#[test]
fn a_listen_address_without_a_port_is_a_listen_addr_error() {
    assert!(matches!(
        parse_listen_port("nope"),
        Err(BridgeError::ListenAddr(a)) if a == "nope"
    ));
    assert!(matches!(
        parse_listen_port(":abc"),
        Err(BridgeError::ListenAddr(_))
    ));
    assert_eq!(parse_listen_port(":443").unwrap(), 443);
}
