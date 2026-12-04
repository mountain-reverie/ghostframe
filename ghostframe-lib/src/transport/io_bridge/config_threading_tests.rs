// SPDX-License-Identifier: AGPL-3.0-or-later
//! The bridge hands its `LibConfig` to the emitter it builds: a non-default
//! value reaches the component, with no process-global in between.
//!
//! Review 2026-11-25, LD-8.

use super::*;
use crate::config::{DiagnosticsConfig, EmitterConfig, LibConfig, TransportConfig};
use crate::transport::reliable_emitter::{EmitKey, RetxCause, RetxRequest};
use std::time::Duration;

async fn bridge_with(lib_config: LibConfig) -> IoBridge {
    let (ours, _peer) = tokio::net::UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("QuicServer::new");
    IoBridge::new_with_lib_config_for_test(ours, server, lib_config)
}

#[tokio::test]
async fn the_emitters_backoff_ceiling_comes_from_the_lib_config() {
    let ceiling = Duration::from_millis(700);
    let configured = bridge_with(LibConfig {
        transport: TransportConfig {
            emitter: EmitterConfig {
                rto_backoff_max: ceiling,
            },
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    // No RTT sample yet: the initial-RTT PTO is 1004 ms, over the ceiling, so
    // the answer is the ceiling when it was threaded and 1004 ms when not.
    assert_eq!(configured.wire.reliable_emitter.pto_at(0), ceiling);

    let default = bridge_with(LibConfig::default()).await;
    assert_eq!(
        default.wire.reliable_emitter.pto_at(0),
        Duration::from_millis(1004),
        "premise: the default bridge is not capped at 700 ms"
    );
}

#[tokio::test]
async fn no_rto_comes_from_the_lib_config_diagnostics() {
    let ask = |mut bridge: IoBridge| {
        bridge.wire.reliable_emitter.request_retransmit(
            EmitKey::new(1, 0, 0, 0),
            0,
            RetxCause::Loss,
        )
    };
    let off = bridge_with(LibConfig {
        diagnostics: DiagnosticsConfig {
            no_rto: true,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    assert_eq!(ask(off), RetxRequest::Disabled);
    // The control: an empty emitter says the content is gone, not disabled.
    assert_eq!(
        ask(bridge_with(LibConfig::default()).await),
        RetxRequest::ContentGone
    );
}
