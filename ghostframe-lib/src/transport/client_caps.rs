// SPDX-License-Identifier: AGPL-3.0-or-later
//! HELLO message (msg_type = 0x03): client → server one-shot capability
//! advertisement on the reliable bidi FEEDBACK stream.
//!
//! The codec lives in `ghostframe_protocol::feedback_stream` (shared with the
//! client; review 2026-11-25, WP-6). This module keeps the lib's paths.

pub use ghostframe_protocol::feedback_stream::{
    ClientCapabilities, HelloMsg, HELLO_MSG_TYPE, HELLO_SIZE,
};
