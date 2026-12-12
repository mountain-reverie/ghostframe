// SPDX-License-Identifier: MIT OR Apache-2.0
// Wire encoders for INPUT_MSG_TYPE (0x03).
//
// Layout (little-endian): `[0x03][len u16][sub_kind u8][client_time_us u32][event]`
//   pointer-move    sub 0x01  [x:i16][y:i16]                     len 9,  12 bytes
//   pointer-button  sub 0x02  [x:i16][y:i16][button:u8][down:u8] len 11, 14 bytes
//   wheel           sub 0x03  [dx:i16][dy:i16]                   len 9,  12 bytes
//   key-down        sub 0x04  [keysym:u32]                       len 9,  12 bytes
//   key-up          sub 0x05  [keysym:u32]                       len 9,  12 bytes
//
// `client_time_us` is the client's monotonic clock when the event was made, in
// microseconds, truncated to `u32` (it wraps every 71.6 minutes; a reader
// compares differences). The core is sans-IO, so the caller supplies it.
//
// Ported from ghostframe-web-client/src/input/encode.ts and keymap.ts

/// Input event message type. Wire layouts are documented at the top of
/// this module; every encoder below emits this as byte 0.
pub use ghostframe_protocol::feedback_stream::INPUT_MSG_TYPE;
use ghostframe_protocol::feedback_stream::{INPUT_MAX_SIZE, InputEvent, InputMsg};

/// A monotonic clock reading in microseconds, truncated to the `u32` an INPUT
/// message carries.
pub fn client_time_us_from(monotonic_us: u64) -> u32 {
    monotonic_us as u32
}

/// Encode `event` into a fixed array. The wire layout is defined once, in
/// `ghostframe_protocol::feedback_stream::InputMsg`; `N` is that message's
/// length and the encoders below name it for their return types.
fn fixed<const N: usize>(event: InputEvent, client_time_us: u32) -> [u8; N] {
    const { assert!(N <= INPUT_MAX_SIZE) };
    let msg = InputMsg {
        event,
        client_time_us,
    };
    let mut full = [0u8; INPUT_MAX_SIZE];
    let n = msg.encode_into(&mut full);
    // Not a debug_assert: a wrong N in a release build would send zero
    // padding, which the server reads as the start of the next message.
    assert_eq!(n, N, "{msg:?} is {n} bytes on the wire");
    let mut out = [0u8; N];
    out.copy_from_slice(&full[..N]);
    out
}

/// Encode a pointer-move event (12 bytes).
pub fn encode_pointer_move(x: i16, y: i16, client_time_us: u32) -> [u8; 12] {
    fixed(InputEvent::PointerMove { x, y }, client_time_us)
}

/// Encode a pointer-button event (14 bytes).
pub fn encode_pointer_button(
    x: i16,
    y: i16,
    button: u8,
    down: bool,
    client_time_us: u32,
) -> [u8; 14] {
    fixed(
        InputEvent::PointerButton { x, y, button, down },
        client_time_us,
    )
}

/// Encode a wheel event (12 bytes).
pub fn encode_wheel(dx: i16, dy: i16, client_time_us: u32) -> [u8; 12] {
    fixed(InputEvent::Wheel { dx, dy }, client_time_us)
}

/// Encode a key-down event (12 bytes).
pub fn encode_key_down(keysym: u32, client_time_us: u32) -> [u8; 12] {
    fixed(InputEvent::KeyDown { keysym }, client_time_us)
}

/// Encode a key-up event (12 bytes).
pub fn encode_key_up(keysym: u32, client_time_us: u32) -> [u8; 12] {
    fixed(InputEvent::KeyUp { keysym }, client_time_us)
}

// X11 KeySym translation for browser KeyboardEvent.key values.
//
// Two paths:
//   1. Named keys (Enter, ArrowUp, F-keys, modifiers, ...) - lookup table.
//   2. Printable single-codepoint text - X11 keysym-from-Unicode rule:
//      U+0020..U+00FF maps directly; higher BMP ORs with 0x01000000.

/// Get the X11 keysym for a named key, or None if not found.
fn named_key_to_keysym(key: &str) -> Option<u32> {
    match key {
        // Whitespace / control
        "Backspace" => Some(0xff08),
        "Tab" => Some(0xff09),
        "Enter" => Some(0xff0d),
        "Escape" => Some(0xff1b),
        "Delete" => Some(0xffff),

        // Navigation
        "Home" => Some(0xff50),
        "End" => Some(0xff57),
        "PageUp" => Some(0xff55),
        "PageDown" => Some(0xff56),
        "ArrowLeft" => Some(0xff51),
        "ArrowUp" => Some(0xff52),
        "ArrowRight" => Some(0xff53),
        "ArrowDown" => Some(0xff54),

        // Editing
        "Insert" => Some(0xff63),

        // Function keys
        "F1" => Some(0xffbe),
        "F2" => Some(0xffbf),
        "F3" => Some(0xffc0),
        "F4" => Some(0xffc1),
        "F5" => Some(0xffc2),
        "F6" => Some(0xffc3),
        "F7" => Some(0xffc4),
        "F8" => Some(0xffc5),
        "F9" => Some(0xffc6),
        "F10" => Some(0xffc7),
        "F11" => Some(0xffc8),
        "F12" => Some(0xffc9),

        // Modifiers - map to the *_L variants
        "Shift" => Some(0xffe1),
        "Control" => Some(0xffe3),
        "Alt" => Some(0xffe9),
        "Meta" => Some(0xffeb),
        "AltGraph" => Some(0xfe03),
        "CapsLock" => Some(0xffe5),
        "NumLock" => Some(0xff7f),
        "ScrollLock" => Some(0xff14),

        // Misc
        "PrintScreen" => Some(0xff61),
        "Pause" => Some(0xff13),
        "ContextMenu" => Some(0xff67),
        "Space" => Some(0x0020),

        _ => None,
    }
}

/// Return the X11 KeySym for a DOM KeyboardEvent.key string, or None if it should
/// not be sent (e.g. dead-key composing state).
///
/// Ported from ghostframe-web-client/src/input/keymap.ts::keyboardEventToKeysym
pub fn key_to_keysym(key: &str) -> Option<u32> {
    // Dead keys: the browser will fire a follow-up event with the resolved
    // character. Don't send anything yet.
    if key == "Dead" || key == "Unidentified" {
        return None;
    }

    // Named keys take priority.
    if let Some(keysym) = named_key_to_keysym(key) {
        return Some(keysym);
    }

    // Single character: Unicode → X11 keysym.
    if key.chars().count() == 1 {
        let cp = key.chars().next().unwrap() as u32;
        if (0x20..=0xff).contains(&cp) {
            return Some(cp);
        }
        return Some(cp | 0x01000000);
    }

    // Unknown multi-char name we don't have in the table.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u32 = 0x0A0B_0C0D;
    const TB: [u8; 4] = [0x0D, 0x0C, 0x0B, 0x0A];

    #[test]
    fn test_encode_pointer_move() {
        let r = encode_pointer_move(400, -2, T);
        assert_eq!(
            r,
            [
                0x03, 9, 0, 0x01, TB[0], TB[1], TB[2], TB[3], 0x90, 0x01, 0xfe, 0xff
            ]
        );
    }

    #[test]
    fn test_input_msg_type_is_0x03() {
        assert_eq!(INPUT_MSG_TYPE, 0x03);
    }

    #[test]
    fn test_encode_pointer_button() {
        let r = encode_pointer_button(5, 10, 1, true, T);
        assert_eq!(
            r,
            [
                0x03, 11, 0, 0x02, TB[0], TB[1], TB[2], TB[3], 5, 0, 10, 0, 1, 1
            ]
        );
        let up = encode_pointer_button(5, 10, 3, false, T);
        assert_eq!(up[12..], [3, 0]);
    }

    #[test]
    fn test_encode_wheel() {
        assert_eq!(
            encode_wheel(0, 1, T),
            [0x03, 9, 0, 0x03, TB[0], TB[1], TB[2], TB[3], 0, 0, 1, 0]
        );
    }

    #[test]
    fn test_encode_key_down_and_up() {
        assert_eq!(
            encode_key_down(0xff0d, T),
            [
                0x03, 9, 0, 0x04, TB[0], TB[1], TB[2], TB[3], 0x0d, 0xff, 0, 0
            ]
        );
        assert_eq!(
            encode_key_up(0x61, T),
            [0x03, 9, 0, 0x05, TB[0], TB[1], TB[2], TB[3], 0x61, 0, 0, 0]
        );
    }

    #[test]
    fn client_time_truncates_to_u32() {
        assert_eq!(client_time_us_from(0x1_0000_0005), 5);
    }

    #[test]
    fn test_key_to_keysym_named() {
        assert_eq!(key_to_keysym("Enter"), Some(0xff0d));
        assert_eq!(key_to_keysym("ArrowUp"), Some(0xff52));
        assert_eq!(key_to_keysym("F1"), Some(0xffbe));
    }

    #[test]
    fn test_key_to_keysym_dead_keys() {
        assert_eq!(key_to_keysym("Dead"), None);
        assert_eq!(key_to_keysym("Unidentified"), None);
    }

    #[test]
    fn test_key_to_keysym_printable() {
        assert_eq!(key_to_keysym("a"), Some(0x61));
        assert_eq!(key_to_keysym(" "), Some(0x20));
    }

    #[test]
    fn test_key_to_keysym_latin1() {
        assert_eq!(key_to_keysym("ñ"), Some(0xf1));
    }

    #[test]
    fn test_key_to_keysym_bmp() {
        assert_eq!(key_to_keysym("中"), Some(0x01000000 | 0x4e2d));
    }

    #[test]
    fn test_key_to_keysym_unknown() {
        assert_eq!(key_to_keysym("NotARealKey"), None);
    }
}
