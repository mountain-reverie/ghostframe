// SPDX-License-Identifier: AGPL-3.0-or-later
//! DECODE_ERROR message (msg_type = 0x04): client → server per-tile
//! decode-failure report on the reliable bidi FEEDBACK stream.
//!
//! The codec and the error-code taxonomy ([`DecodeErrorCode`]) live in
//! `ghostframe_protocol::feedback_stream`, shared with the client (review
//! 2026-11-25, WP-6). This module keeps the lib's paths.

pub use ghostframe_protocol::feedback_stream::{
    DecodeErrorCode, DecodeErrorMsg, DECODE_ERROR_MSG_TYPE, DECODE_ERROR_SIZE,
};
