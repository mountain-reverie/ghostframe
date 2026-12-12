// SPDX-License-Identifier: MIT OR Apache-2.0
//! Wire encoders for the feedback stream's one-shot and request messages:
//! HELLO, RESET_REQUEST, DISPLAY_INFO and DISPLAY_MODE. Each returns the whole
//! message, `[type][len u16 LE][body]`; the stream-kind byte is the transport's.
//!
//! (The module is named for the loss tracker it once held; FEEDBACK, the
//! message it fed, is gone, and the receive-side loss report lives in
//! `fec_rx`.)

use ghostframe_protocol::feedback_stream::{
    ClientCapabilities, DISPLAY_INFO_SIZE, DISPLAY_MODE_SIZE, DisplayInfoMsg, DisplayModeMsg,
    HELLO_SIZE, HelloMsg, RESET_REQUEST_SIZE, ResetReason, ResetRequest,
};

/// Encode a HELLO: `[0x01][len 1][caps]`. `supports_h264` is `CAP_H264`
/// (decodes H.264 and sends FRAME_ACK and RESET_REQUEST); `input_echo` is
/// `CAP_INPUT_ECHO`.
pub fn encode_hello(supports_h264: bool, input_echo: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HELLO_SIZE);
    HelloMsg {
        caps: ClientCapabilities {
            supports_h264,
            input_echo,
        },
    }
    .encode(&mut buf);
    buf
}

/// Encode a RESET_REQUEST (feedback stream type 0x06): the client asks the server
/// for a fresh IDR. See [`ghostframe_protocol::feedback_stream::ResetRequest`].
pub fn encode_reset_request(reason: ResetReason, frame_seq: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(RESET_REQUEST_SIZE);
    ResetRequest { reason, frame_seq }.encode(&mut buf);
    buf
}

/// DisplayInfo message type. Defined once in
/// `ghostframe_protocol::feedback_stream`, shared with the server.
pub use ghostframe_protocol::feedback_stream::DISPLAY_INFO_MSG_TYPE;

/// DisplayMode message type (see `feedback_stream`).
pub use ghostframe_protocol::feedback_stream::DISPLAY_MODE_MSG_TYPE;

/// Encode a DisplayInfo message:
/// `[0x04][len 10][max_w:u16][max_h:u16][scale_milli:u16][mm_w:u16][mm_h:u16]`,
/// all little-endian. `scale_milli` is authoritative; `mm_width`/`mm_height` are
/// advisory only -- see [`crate::ClientDisplay`].
pub fn encode_display_info(
    max_width: u16,
    max_height: u16,
    scale_milli: u16,
    mm_width: u16,
    mm_height: u16,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(DISPLAY_INFO_SIZE);
    DisplayInfoMsg {
        max_width,
        max_height,
        scale_milli,
        mm_width,
        mm_height,
    }
    .encode(&mut buf);
    buf
}

/// Encode a DisplayMode message: `[0x05][len 4][w:u16][h:u16]`, little-endian.
pub fn encode_display_mode(width: u16, height: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(DISPLAY_MODE_SIZE);
    DisplayModeMsg { width, height }.encode(&mut buf);
    buf
}
