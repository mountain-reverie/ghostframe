// SPDX-License-Identifier: MIT OR Apache-2.0
//! Byte-exact oracle tests for the client's feedback-stream encoders. Every
//! message is `[type u8][len u16 LE][body]`; client-core cannot depend on
//! ghostframe-lib (the server crate), so these pin the wire bytes of
//! `docs/wire-protocol.md` so a change on one side without the other fails
//! loudly, mirroring ghostframe-lib's decode tests.
use ghostframe_client_core::loss_tracker::{
    encode_display_info, encode_display_mode, encode_hello, encode_reset_request,
};

#[test]
fn hello_nothing_set() {
    assert_eq!(encode_hello(false, false), vec![0x01, 0x01, 0x00, 0x00]);
}

#[test]
fn hello_h264_is_cap_0x01() {
    assert_eq!(encode_hello(true, false), vec![0x01, 0x01, 0x00, 0x01]);
}

#[test]
fn hello_input_echo_is_cap_0x10() {
    assert_eq!(encode_hello(false, true), vec![0x01, 0x01, 0x00, 0x10]);
    assert_eq!(encode_hello(true, true), vec![0x01, 0x01, 0x00, 0x11]);
}

#[test]
fn display_info_wire_bytes() {
    assert_eq!(
        encode_display_info(2560, 1440, 1500, 597, 336),
        vec![
            0x04, 0x0A, 0x00, 0x00, 0x0A, 0xA0, 0x05, 0xDC, 0x05, 0x55, 0x02, 0x50, 0x01
        ]
    );
}

#[test]
fn display_mode_wire_bytes() {
    assert_eq!(
        encode_display_mode(1280, 800),
        vec![0x05, 0x04, 0x00, 0x00, 0x05, 0x20, 0x03]
    );
}

#[test]
fn reset_request_wire_bytes() {
    use ghostframe_client_core::ResetReason;
    assert_eq!(
        encode_reset_request(ResetReason::DecoderFailure, 0x0102_0304),
        vec![0x06, 0x05, 0x00, 0x01, 0x04, 0x03, 0x02, 0x01]
    );
}
