// SPDX-License-Identifier: AGPL-3.0-or-later
//! Whether leaving H.264 for the tile codec needs a repaint, and of what kind
//! (issue #478, spec section 3.1).
//!
//! The repaint exists to replace an H.264 picture on the client's screen with
//! the lossless tiles. A stretch in H.264 that put nothing on that screen (no
//! dirty tile on any frame, entering frame included, and no frame the client
//! decoded) leaves the tile picture exactly as it was, and a repaint would be
//! pure cost: it is what turned a still screen into a 20 s stall.
//!
//! Numbering: every `seq` here is the capture frame sequence, which is also
//! the manager's `frame_seq` and the number the client's frame ack (0x0A)
//! reports its decoded bits against (31-bit serial arithmetic, `seq_lt`).

use crate::encoder::h264::tracker::seq_lt;

/// What the exit does about the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitAction {
    /// The screen holds no H.264 picture: leave it alone.
    NoRepaint,
    /// Repaint every tile. `marked`: the client holds the tiles until the
    /// repaint is complete (an H.264 picture is on screen, and a partial
    /// repaint would show a patchwork). Unmarked: nothing worth holding.
    Repaint { marked: bool },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ExitRepaint {
    /// A stretch in H.264 is running (since the session start or an entry).
    in_h264: bool,
    /// The stretch was entered from the tile codec, so a tile picture is on
    /// the client's screen; false for the session-start stretch.
    began_on_tiles: bool,
    /// Oldest frame of the stretch: a decode of an older frame is not ours.
    /// `None` at session start (every frame of the session is ours).
    first_seq: Option<u32>,
    /// The client decoded a frame of the stretch.
    decoded: bool,
    /// Some frame of the stretch, the entering one included, had a dirty tile.
    dirty: bool,
    /// The last stretch ended without a marked repaint (`NoRepaint` or an
    /// unmarked one): a decode of one of its frames,
    /// reported late, still owes a marked repaint (once).
    late_owed: bool,
}

impl ExitRepaint {
    /// The state of a session that has not seen a frame: H.264 from the
    /// start, nothing on the screen.
    pub(super) fn new() -> Self {
        Self {
            in_h264: true,
            began_on_tiles: false,
            first_seq: None,
            decoded: false,
            dirty: false,
            late_owed: false,
        }
    }

    /// A new client session: the screen is empty and the stretch starts in
    /// H.264 (`fire_session_reset`).
    pub(super) fn on_session_reset(&mut self) {
        *self = Self::new();
    }

    /// A frame classified for the tile codec while not in a stretch.
    pub(super) fn on_tile_frame(&mut self) {
        self.in_h264 = false;
    }

    /// The tile codec handed the screen to H.264, on frame `first_h264_seq`.
    /// A new stretch cancels what the last one owed: its own exit decides.
    pub(super) fn on_enter(&mut self, first_h264_seq: u32, has_dirty: bool) {
        *self = Self {
            in_h264: true,
            began_on_tiles: true,
            first_seq: Some(first_h264_seq),
            decoded: false,
            dirty: has_dirty,
            late_owed: false,
        };
    }

    /// A frame classified while in H.264 (after the entering one).
    pub(super) fn on_frame(&mut self, _seq: u32, has_dirty: bool) {
        if self.in_h264 && has_dirty {
            self.dirty = true;
        }
    }

    /// The client reports frame `seq` decoded. In a stretch it records the
    /// picture; after an exit that made no marked repaint (`NoRepaint` or an
    /// unmarked session-start one) the first decode of that stretch's frames
    /// returns the marked repaint now owed.
    pub(super) fn on_decoded(&mut self, seq: u32) -> Option<ExitAction> {
        if self.first_seq.is_some_and(|f| seq_lt(seq, f)) {
            return None;
        }
        if self.in_h264 {
            self.decoded = true;
            return None;
        }
        if self.late_owed {
            self.late_owed = false;
            return Some(ExitAction::Repaint { marked: true });
        }
        None
    }

    /// The stretch ends: decide.
    pub(super) fn on_exit(&mut self) -> ExitAction {
        let action = if !self.began_on_tiles {
            ExitAction::Repaint {
                marked: self.decoded,
            }
        } else if self.decoded || self.dirty {
            ExitAction::Repaint { marked: true }
        } else {
            ExitAction::NoRepaint
        };
        self.in_h264 = false;
        // A decode acknowledged late is the same as one decoded before: owe a
        // marked repaint after any exit that did not already make one.
        self.late_owed = matches!(
            action,
            ExitAction::NoRepaint | ExitAction::Repaint { marked: false }
        );
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entered(has_dirty: bool) -> ExitRepaint {
        let mut e = ExitRepaint::new();
        e.on_tile_frame();
        e.on_enter(100, has_dirty);
        e
    }

    #[test]
    fn a_still_stretch_on_tiles_with_nothing_decoded_needs_no_repaint() {
        let mut e = entered(false);
        for s in 101..120 {
            e.on_frame(s, false);
        }
        assert_eq!(e.on_exit(), ExitAction::NoRepaint);
    }

    #[test]
    fn a_decoded_picture_needs_a_marked_repaint() {
        let mut e = entered(false);
        assert_eq!(e.on_decoded(100), None);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: true });
    }

    #[test]
    fn a_dirty_frame_during_the_stretch_needs_a_marked_repaint() {
        let mut e = entered(false);
        e.on_frame(105, true);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: true });
        // The entering frame alone counts.
        let mut e = entered(true);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: true });
    }

    #[test]
    fn session_start_repaints_marked_only_if_decoded() {
        let mut e = ExitRepaint::new();
        e.on_frame(1, true);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: false });
        let mut e = ExitRepaint::new();
        e.on_decoded(1);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: true });
        // A reset forgets what the last session decoded.
        e.on_session_reset();
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: false });
    }

    #[test]
    fn a_late_decode_after_no_repaint_asks_once() {
        let mut e = entered(false);
        assert_eq!(e.on_exit(), ExitAction::NoRepaint);
        assert_eq!(
            e.on_decoded(102),
            Some(ExitAction::Repaint { marked: true })
        );
        assert_eq!(e.on_decoded(103), None);
        // A decode with no stretch owing anything asks nothing.
        let mut e = entered(true);
        e.on_exit();
        assert_eq!(e.on_decoded(102), None);
    }

    #[test]
    fn a_late_decode_after_an_unmarked_session_start_exit_asks_once() {
        let mut e = ExitRepaint::new();
        e.on_frame(1, true);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: false });
        assert_eq!(e.on_decoded(1), Some(ExitAction::Repaint { marked: true }));
        assert_eq!(e.on_decoded(2), None);
        // A marked exit owes nothing more.
        let mut e = ExitRepaint::new();
        e.on_decoded(1);
        assert_eq!(e.on_exit(), ExitAction::Repaint { marked: true });
        assert_eq!(e.on_decoded(2), None);
    }

    #[test]
    fn a_decode_from_an_older_stretch_is_ignored() {
        let mut e = entered(false);
        assert_eq!(e.on_decoded(99), None);
        assert_eq!(
            e.on_exit(),
            ExitAction::NoRepaint,
            "99 predates the stretch"
        );
        assert_eq!(e.on_decoded(99), None, "and owes nothing late either");
    }

    #[test]
    fn a_new_stretch_cancels_what_the_last_owed() {
        let mut e = entered(false);
        assert_eq!(e.on_exit(), ExitAction::NoRepaint);
        e.on_tile_frame();
        e.on_enter(200, false);
        assert_eq!(e.on_decoded(150), None, "older than the new stretch");
        assert_eq!(e.on_exit(), ExitAction::NoRepaint);
    }
}
