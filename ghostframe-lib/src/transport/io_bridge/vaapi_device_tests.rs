// SPDX-License-Identifier: AGPL-3.0-or-later
//! The VA-API device the daemon's config names reaches the H.264 request the
//! worker opens its encoder from: no process-global in between, so two bridges
//! in one process can name different devices.
//!
//! Review 2026-11-25, LD-8 (the `GHOSTFRAME_VAAPI_DEVICE` remainder).

use super::*;
use crate::config::{LibConfig, TransportConfig};

async fn bridge_with(lib_config: LibConfig) -> IoBridge {
    let (ours, _peer) = tokio::net::UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("QuicServer::new");
    IoBridge::new_with_lib_config_for_test(ours, server, lib_config)
}

fn config_naming(device: Option<&str>) -> LibConfig {
    LibConfig {
        transport: TransportConfig {
            vaapi_device: device.map(std::sync::Arc::from),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn the_bridge_hands_its_configs_vaapi_device_to_the_h264_path() {
    let a = bridge_with(config_naming(Some("/dev/dri/renderD129"))).await;
    let b = bridge_with(config_naming(Some("/dev/dri/renderD130"))).await;
    let none = bridge_with(config_naming(None)).await;
    assert_eq!(a.h264.vaapi_device.as_deref(), Some("/dev/dri/renderD129"));
    assert_eq!(b.h264.vaapi_device.as_deref(), Some("/dev/dri/renderD130"));
    assert_eq!(none.h264.vaapi_device, None);
}
