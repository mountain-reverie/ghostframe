// SPDX-License-Identifier: MIT OR Apache-2.0
use ghostframe_client_core::{ClientConfig, ClientCore, PollOutput};

#[test]
fn new_core_emits_hello_on_stream_then_nothing() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    // HELLO: [0x01, len 1, 0][caps], CAP_H264 = 0x01 | CAP_INPUT_ECHO = 0x10.
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x01, 0x01, 0x00, 0x11]))
    );
    assert_eq!(core.poll_transmit(0), None);
}

#[test]
fn empty_datagram_is_ignored() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: false,
            ..Default::default()
        },
        0,
    );
    assert!(core.handle_datagram(&[], 0).is_empty());
}

#[test]
fn hello_advertises_h264_only_when_configured() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x01, 0x01, 0x00, 0x11]))
    );
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x01, 0x01, 0x00, 0x10]))
    );
}

#[test]
fn request_reset_queues_a_0x06_stream_message() {
    use ghostframe_client_core::ResetReason;
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    let _hello = core.poll_transmit(0);
    core.request_reset(ResetReason::DecoderFailure, 9);
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x06, 0x05, 0x00, 0x01, 9, 0, 0, 0]))
    );
    assert_eq!(core.poll_transmit(0), None);
}
