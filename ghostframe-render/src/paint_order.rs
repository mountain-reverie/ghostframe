// SPDX-License-Identifier: MIT OR Apache-2.0
//! Which of a batch's tile updates may still be painted.
//!
//! [`TileRenderer::flush`](crate::tile_renderer::TileRenderer::flush) draws a batch in a
//! fixed codec order, whatever server frame each entry came from. When two
//! frames land in one batch, an older stateless draw (Solid, PalRle,
//! `TileReady`) could sit over a newer one from another codec. The ledger
//! records the newest `frame_seq` seen per tile; a stateless entry strictly
//! older than that is superseded and dropped, which loses nothing because it
//! only overwrites pixels.
//!
//! CDF 5/3 entries are not asked about either, but they are not simply
//! "never dropped" any more. A pass feeds `Cdf53GridState`, which may hold it
//! back for a later flush (GPU budget), refuse it (older than a newer
//! stateless tile or H.264 frame already drawn over the tile) or cancel it
//! (superseded while waiting). A CDF 5/3 tile counts towards the newest
//! `frame_seq` **only in the flush that lists it for drawing**, so a pass that
//! is held back or draws nothing cannot make an older stateless draw
//! disappear; once listed, an older stateless draw under it is dropped, and the
//! grid is recorded first so that a newer stateless draw lands on top. Refinement
//! passes of one tile re-use a single `frame_seq` (see `dirty.rs`). Equal
//! sequence numbers never supersede.
//!
//! The ledger outlives a flush (see [`SeqLedger`]), so the same rule holds
//! across flushes, and an H.264 picture is ordered against the tiles too.
//!
//! Comparisons are RFC 1982 serial arithmetic, so a `u32` wrap is safe.

use std::collections::HashMap;

/// True when `a` is strictly newer than `b`: the 31-bit serial arithmetic the
/// core uses for the wire's `frame_seq` (bit 31 is the tile-datagram flag).
/// A tile left unpainted for 2^30 frames (about 207 days at 60 fps) would
/// compare wrongly; that is accepted.
pub(crate) fn seq_newer(a: u32, b: u32) -> bool {
    ghostframe_client_core::cdf53_coverage::frame_seq_is_newer(a, b)
}

/// The newest `frame_seq` painted (or about to be, in the batch being built)
/// per tile, kept for the life of the picture: it is **not** cleared by a
/// flush, so a late stateless entry or H.264 picture cannot repaint over a
/// newer paint from an earlier flush. Cleared when the framebuffer is
/// resized. One lookup per tile; the table is allocated by the first note, so
/// a client that never paints costs nothing.
///
/// Bounded by the framebuffer's tile grid ([`SeqLedger::set_grid`]): a tile
/// outside it is not painted and not noted, so a hostile stream's `u16`
/// coordinates cannot grow the table past `cols x rows` entries. Before the
/// first grid is set (no FRAME_DIMENSIONS yet) every tile is outside it.
#[derive(Debug, Default)]
pub(crate) struct SeqLedger {
    /// `(columns, rows)` of the framebuffer's tile grid.
    grid: (u32, u32),
    newest: HashMap<(u16, u16), u32>,
    /// Newest `frame_seq` of a tile entry noted anywhere on the screen.
    max_tile: Option<u32>,
    /// Newest H.264 picture blitted. It covers every tile, so it is one value
    /// here rather than a write to every tile.
    h264: Option<u32>,
}

fn newest_of(cur: Option<u32>, seq: u32) -> Option<u32> {
    Some(match cur {
        Some(c) if !seq_newer(seq, c) => c,
        _ => seq,
    })
}

impl SeqLedger {
    /// A ledger for a framebuffer whose tile grid is `cols x rows`.
    pub(crate) fn with_grid(cols: u32, rows: u32) -> Self {
        Self {
            grid: (cols, rows),
            ..Self::default()
        }
    }

    /// The framebuffer's grid changed to `cols x rows`: forget the tiles that
    /// are no longer in it.
    pub(crate) fn set_grid(&mut self, cols: u32, rows: u32) {
        self.grid = (cols, rows);
        self.newest
            .retain(|&(x, y), _| u32::from(x) < cols && u32::from(y) < rows);
    }

    /// Whether `(tx, ty)` is a tile of the current grid.
    pub(crate) fn in_grid(&self, tx: u16, ty: u16) -> bool {
        u32::from(tx) < self.grid.0 && u32::from(ty) < self.grid.1
    }

    /// Record an entry for `(tx, ty)` from frame `seq`; a tile outside the
    /// grid is ignored.
    pub(crate) fn note(&mut self, tx: u16, ty: u16, seq: u32) {
        if !self.in_grid(tx, ty) {
            return;
        }
        let slot = self.newest.entry((tx, ty)).or_insert(seq);
        if seq_newer(seq, *slot) {
            *slot = seq;
        }
        self.max_tile = newest_of(self.max_tile, seq);
    }

    /// Record a CDF 5/3 pass from `seq` that is waiting to be drawn. It does
    /// not enter any tile's entry (so it cannot make an older stateless draw
    /// disappear before it is listed), but a picture older than it is stale.
    pub(crate) fn note_pending(&mut self, seq: u32) {
        self.max_tile = newest_of(self.max_tile, seq);
    }

    /// Record an H.264 picture from `seq` drawn over the whole framebuffer.
    pub(crate) fn note_h264(&mut self, seq: u32) {
        self.h264 = newest_of(self.h264, seq);
    }

    /// Whether a newer entry for the tile (or a newer H.264 picture) exists,
    /// making a stateless entry from `seq` pointless.
    pub(crate) fn superseded(&self, tx: u16, ty: u16, seq: u32) -> bool {
        self.h264.is_some_and(|h| seq_newer(h, seq))
            || self
                .newest
                .get(&(tx, ty))
                .copied()
                .is_some_and(|newest| seq_newer(newest, seq))
    }

    /// Whether an H.264 picture from `seq` is older than something already
    /// painted: a newer picture, or a tile from a later frame. Such a picture
    /// covers the whole screen, so drawing it would undo the newer paint.
    pub(crate) fn h264_stale(&self, seq: u32) -> bool {
        self.h264.is_some_and(|h| seq_newer(h, seq))
            || self.max_tile.is_some_and(|t| seq_newer(t, seq))
    }

    /// The newest `frame_seq` noted for tile `(tx, ty)`, for diagnostics.
    pub(crate) fn newest_for(&self, tx: u16, ty: u16) -> Option<u32> {
        self.newest.get(&(tx, ty)).copied()
    }

    /// The newest `frame_seq` of a tile entry noted anywhere, for diagnostics.
    pub(crate) fn max_tile(&self) -> Option<u32> {
        self.max_tile
    }

    /// The newest H.264 picture noted, for diagnostics.
    pub(crate) fn h264(&self) -> Option<u32> {
        self.h264
    }

    pub(crate) fn clear(&mut self) {
        self.newest.clear();
        self.max_tile = None;
        self.h264 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_is_superseded_equal_and_newer_are_not() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note(1, 1, 10);
        assert!(l.superseded(1, 1, 9));
        assert!(!l.superseded(1, 1, 10));
        assert!(!l.superseded(1, 1, 11));
        assert!(!l.superseded(2, 1, 9), "other tile unaffected");
    }

    #[test]
    fn newest_wins_regardless_of_note_order_and_across_a_wrap() {
        let mut l = SeqLedger::with_grid(256, 256);
        // The wire's frame_seq is 31 bits: the wrap is 0x7FFF_FFFF -> 0.
        l.note(0, 0, 0x7FFF_FFFF);
        l.note(0, 0, 2);
        l.note(0, 0, 0x7FFF_FFFE);
        assert!(l.superseded(0, 0, 0x7FFF_FFFF));
        assert!(
            !l.h264_stale(2) && l.h264_stale(0x7FFF_FFFE),
            "max_tile follows"
        );
        assert!(!l.superseded(0, 0, 2));
    }

    #[test]
    fn an_h264_picture_supersedes_older_tiles_and_older_pictures_are_stale() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note(3, 4, 10);
        assert!(l.h264_stale(9), "a tile from a later frame is on screen");
        assert!(!l.h264_stale(10), "equal never supersedes");
        assert!(!l.h264_stale(11));
        l.note_h264(11);
        assert!(l.superseded(0, 0, 10), "any tile: the picture covers it");
        assert!(!l.superseded(0, 0, 11));
        assert!(l.h264_stale(10), "an older picture than the one drawn");
    }

    #[test]
    fn a_waiting_cdf53_pass_makes_an_older_picture_stale_but_not_an_older_stateless_tile() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note_pending(301);
        assert!(l.h264_stale(300));
        assert!(!l.superseded(0, 0, 300), "not in any tile's entry");
    }

    #[test]
    fn the_ledger_spans_every_u16_tile() {
        let mut l = SeqLedger::with_grid(65536, 301);
        l.note(65535, 300, 7);
        assert!(l.superseded(65535, 300, 6));
        assert!(!l.superseded(65535, 299, 6));
        assert!(!l.superseded(65534, 300, 6));
    }

    #[test]
    fn clear_forgets() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note(0, 0, 5);
        l.note_h264(5);
        l.clear();
        assert!(!l.superseded(0, 0, 1));
        assert!(!l.h264_stale(1));
    }

    #[test]
    fn older_picture_after_newer_picture_is_stale_and_an_equal_one_is_not() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note_h264(11);
        assert!(
            l.h264_stale(10),
            "an older picture queued after a newer one"
        );
        assert!(!l.h264_stale(11), "equal never supersedes");
        assert!(!l.h264_stale(12));
    }

    #[test]
    fn picture_staleness_follows_the_seq_wrap() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note_h264(1); // 1 is newer than 0x7FFF_FFFF: the 31-bit wire counter wrapped
        assert!(l.h264_stale(0x7FFF_FFFF));
        assert!(!l.h264_stale(2));
        let mut l = SeqLedger::with_grid(256, 256);
        l.note(0, 0, 1);
        assert!(
            l.h264_stale(0x7FFF_FFF0),
            "a tile after the wrap makes a pre-wrap picture stale"
        );
    }

    #[test]
    fn a_stateless_entry_equal_to_a_picture_is_kept_and_an_older_one_dropped() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note_h264(11);
        assert!(!l.superseded(5, 5, 11));
        assert!(l.superseded(5, 5, 10));
    }

    #[test]
    fn one_newer_tile_anywhere_makes_every_older_picture_stale() {
        let mut l = SeqLedger::with_grid(256, 256);
        l.note(200, 100, 50);
        for seq in [1, 49] {
            assert!(l.h264_stale(seq), "{seq}");
        }
        assert!(!l.h264_stale(50));
    }

    #[test]
    fn a_tile_outside_the_grid_is_not_noted() {
        // No FRAME_DIMENSIONS yet: the grid is empty, nothing is in it.
        let mut l = SeqLedger::default();
        l.note(0, 0, 9);
        assert_eq!((l.max_tile(), l.newest_for(0, 0)), (None, None));
        let mut l = SeqLedger::with_grid(4, 3);
        for (x, y) in [(4, 0), (0, 3), (u16::MAX, u16::MAX)] {
            l.note(x, y, 9);
            assert_eq!(l.newest_for(x, y), None, "({x}, {y})");
        }
        assert_eq!(l.max_tile(), None, "an outside tile counts for nothing");
        l.note(3, 2, 9);
        assert_eq!(l.newest_for(3, 2), Some(9));
    }

    #[test]
    fn the_table_never_outgrows_the_grid() {
        let mut l = SeqLedger::with_grid(8, 8);
        for x in 0..=u16::MAX {
            l.note(x, x % 16, u32::from(x));
        }
        assert!(l.newest.len() <= 64, "{} entries", l.newest.len());
        l.set_grid(2, 2);
        assert!(l.newest.keys().all(|&(x, y)| x < 2 && y < 2));
    }
}
