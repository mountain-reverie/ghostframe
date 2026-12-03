// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the user is told when the session ends.

use ghostframe_protocol::eviction::EvictionReason;

/// QUIC application close code the server uses for a session whose peer no
/// longer passes the tailnet access rule (`CLOSE_CODE_ACCESS_REVOKED` in
/// ghostframe-lib's io_bridge session; that crate is AGPL and is never a
/// dependency here, so the value is repeated, as `close_message.ts` did).
pub const CLOSE_CODE_ACCESS_REVOKED: u32 = 0x6704;

/// QUIC application close code for a HELLO the server refused because sessions
/// have been starting too fast (`CLOSE_CODE_SESSION_START_RATE_LIMITED` in
/// ghostframe-lib's io_bridge session; repeated here for the same reason).
pub const CLOSE_CODE_SESSION_START_RATE_LIMITED: u32 = 0x6705;

/// The overlay text for a transport that closed with `close_code`, or `None`
/// when the close needs nothing beyond the page log (the session a takeover
/// displaces has its own eviction overlay; other closes are not explained to
/// the user, among them the 0x6703 a newcomer gets for a second takeover
/// inside a second: left out on purpose, with 0x6701 and 0x6702).
pub fn close_overlay_message(close_code: Option<u32>) -> Option<&'static str> {
    match close_code {
        Some(CLOSE_CODE_ACCESS_REVOKED) => Some("Access revoked"),
        // Without this the page shows nothing and a reload loop looks like a
        // dead server: the limit lifts by itself within seconds.
        Some(CLOSE_CODE_SESSION_START_RATE_LIMITED) => {
            Some("Too many connections in a short time. Wait a moment, then reload the page.")
        }
        _ => None,
    }
}

/// The overlay text for the server's eviction notice; `reason` is
/// `EvictionReason::to_byte()`.
pub fn evicted_message(reason: u8) -> &'static str {
    if reason == EvictionReason::DisplacedByNewSession.to_byte() {
        "Another session took over this desktop."
    } else {
        "The server ended this session."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_access_revoked_and_the_start_rate_limit_are_explained() {
        assert_eq!(CLOSE_CODE_ACCESS_REVOKED, 26372);
        assert_eq!(CLOSE_CODE_SESSION_START_RATE_LIMITED, 26373);
        assert_eq!(close_overlay_message(Some(0x6704)), Some("Access revoked"));
        assert!(
            close_overlay_message(Some(0x6705))
                .is_some_and(|m| m.contains("Too many") && m.contains("reload"))
        );
        assert_eq!(close_overlay_message(Some(0x6701)), None);
        assert_eq!(close_overlay_message(Some(0x6702)), None);
        assert_eq!(close_overlay_message(Some(0x6703)), None);
        assert_eq!(close_overlay_message(Some(0x6706)), None);
        assert_eq!(close_overlay_message(Some(0)), None);
        assert_eq!(close_overlay_message(None), None);
    }

    #[test]
    fn eviction_names_a_takeover_and_nothing_else() {
        assert_eq!(
            evicted_message(EvictionReason::DisplacedByNewSession.to_byte()),
            "Another session took over this desktop."
        );
        assert_eq!(evicted_message(0xEE), "The server ended this session.");
    }
}
