// SPDX-License-Identifier: AGPL-3.0-or-later
//! Unit-test shorthand for the wire form of an INPUT message
//! (`[0x03][len u16][sub_kind][client_time_us u32][event]`), so a test names
//! the event, not its bytes.

pub(crate) use ghostframe_protocol::feedback_stream::{INPUT_MSG_TYPE, InputEvent, InputMsg};

/// The wire form of `event`, with `client_time_us` 0.
pub(crate) fn input_bytes(event: InputEvent) -> Vec<u8> {
    input_bytes_at(event, 0)
}

/// The wire form of `event` stamped `client_time_us`.
pub(crate) fn input_bytes_at(event: InputEvent, client_time_us: u32) -> Vec<u8> {
    let mut v = Vec::new();
    InputMsg {
        event,
        client_time_us,
    }
    .encode(&mut v);
    v
}

/// A pointer-move INPUT message.
pub(crate) fn mv(x: i16, y: i16) -> Vec<u8> {
    input_bytes(InputEvent::PointerMove { x, y })
}
