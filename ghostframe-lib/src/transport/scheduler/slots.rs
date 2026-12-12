// SPDX-License-Identifier: AGPL-3.0-or-later
//! Dense per-tile delivery state, indexed `tile_y * cols + tile_x`.
//!
//! Replaces `Scheduler::generations: Vec<u8>` and the
//! `cdf53_passes_acked: HashMap<(u8, u8, u8), u16>` it sat beside. Folding
//! the ACK bitmap into the slot removes the full-map scan `bump_generation`
//! did on every bump, and makes an ACK for a stale generation a comparison
//! rather than a lookup.
//!
//! At most one generation per tile is live — `bump_generation` supersedes
//! the rest — so a single `current_gen` plus one mask is sufficient.
//!
//! Out-of-range tiles are a silent no-op rather than a panic: `index`
//! rejects any coordinate beyond `cols`/`rows`, so `record_ack`,
//! `bump_generation` and the handle accessors all do nothing. That makes the
//! grid sizing load-bearing in a way the previous `HashMap<(tile, gen), mask>`
//! did not — it keyed on the raw tuple and tracked any coordinate regardless
//! of the declared grid.
//!
//! Production maintains the invariant: `IoBridge` resizes the scheduler in
//! lockstep with the dirty-detection grid at the top of frame handling, before
//! any tile can be enqueued or acknowledged, so every tracked tile is in
//! range. A bridge constructed but never given a frame has a 0x0 grid and
//! tracks nothing, which is correct — there is nothing to track yet.

use crate::transport::scheduler::Handle;

/// Cdf53 emits 14 progressive passes; single-pass codecs use index 0.
pub(crate) const PASS_SLOTS: usize = 14;

#[derive(Debug, Clone)]
pub(crate) struct TileSlot {
    pub current_gen: u16,
    /// The frame identity every datagram of this generation is stamped with:
    /// that of the first one sent. `None` until then, and again after the
    /// generation is superseded. See [`SlotMap::label_or_assign`].
    pub label: Option<u32>,
    pub acked_mask: u16,
    pub passes: [Option<Handle>; PASS_SLOTS],
}

impl Default for TileSlot {
    fn default() -> Self {
        Self {
            current_gen: 0,
            label: None,
            acked_mask: 0,
            passes: [None; PASS_SLOTS],
        }
    }
}

#[derive(Debug)]
pub(crate) struct SlotMap {
    cols: u32,
    rows: u32,
    slots: Vec<TileSlot>,
}

impl SlotMap {
    pub(crate) fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            rows,
            slots: vec![TileSlot::default(); (cols as usize) * (rows as usize)],
        }
    }

    pub(crate) fn resize(&mut self, cols: u32, rows: u32) {
        self.cols = cols;
        self.rows = rows;
        self.slots = vec![TileSlot::default(); (cols as usize) * (rows as usize)];
    }

    pub(crate) fn index(&self, tile_x: u8, tile_y: u8) -> Option<usize> {
        if (tile_x as u32) >= self.cols || (tile_y as u32) >= self.rows {
            return None;
        }
        Some((tile_y as usize) * (self.cols as usize) + (tile_x as usize))
    }

    fn slot(&self, tile_x: u8, tile_y: u8) -> Option<&TileSlot> {
        self.slots.get(self.index(tile_x, tile_y)?)
    }

    fn slot_mut(&mut self, tile_x: u8, tile_y: u8) -> Option<&mut TileSlot> {
        let i = self.index(tile_x, tile_y)?;
        self.slots.get_mut(i)
    }

    pub(crate) fn generation(&self, tile_x: u8, tile_y: u8) -> u16 {
        self.slot(tile_x, tile_y).map_or(0, |s| s.current_gen)
    }

    /// Advance the generation and clear all delivery state for the tile.
    /// Returns the new generation.
    pub(crate) fn bump_generation(&mut self, tile_x: u8, tile_y: u8) -> u16 {
        match self.slot_mut(tile_x, tile_y) {
            Some(s) => {
                s.current_gen = ghostframe_protocol::seq::gen_forward(s.current_gen);
                s.label = None;
                s.acked_mask = 0;
                s.current_gen
            }
            None => 0,
        }
    }

    /// The frame identity the tile's current generation is stamped with,
    /// fixed by whichever of its datagrams is sent first (`seq` is that
    /// moment's frame). Every later datagram of the generation -- the rest of
    /// a CDF 5/3 pass set, a scheduler retry -- reuses it.
    ///
    /// A tile's passes are not sent in one go: admission spreads them over as
    /// many turns as the rate needs, and a NACK or timer repair re-sends a
    /// cached datagram with the identity it first carried. Stamped with
    /// whichever frame happened to be draining, a repair of an early pass
    /// arrives labelled older than the passes sent after it, and a receiver
    /// that drops what is older than the newest it has seen for the tile (the
    /// browserless framebuffer; the native renderer's paint ledger for
    /// stateless draws) discards the more complete image. One identity per
    /// generation is also what the client's ledger assumes: "refinement
    /// passes of one tile re-use a single `frame_seq`".
    ///
    /// Out of range: `seq` itself.
    pub(crate) fn label_or_assign(&mut self, tile_x: u8, tile_y: u8, seq: u32) -> u32 {
        match self.slot_mut(tile_x, tile_y) {
            Some(s) => *s.label.get_or_insert(seq),
            None => seq,
        }
    }

    /// Forget the tile's label, so the next datagram sent for it takes a new
    /// one. For new content that does not advance the generation.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness", feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub(crate) fn clear_label(&mut self, tile_x: u8, tile_y: u8) {
        if let Some(s) = self.slot_mut(tile_x, tile_y) {
            s.label = None;
        }
    }

    /// Record an acknowledgement. An ack naming a generation other than the
    /// tile's current one is silently ignored: it describes content that has
    /// already been superseded.
    pub(crate) fn record_ack(&mut self, tile_x: u8, tile_y: u8, generation: u16, pass_idx: u8) {
        debug_assert!(pass_idx < 16, "pass_idx {pass_idx} out of bitmap range");
        if let Some(s) = self.slot_mut(tile_x, tile_y)
            && s.current_gen == generation
        {
            s.acked_mask |= 1u16 << (pass_idx & 0x0F);
        }
    }

    pub(crate) fn acked_mask(&self, tile_x: u8, tile_y: u8, generation: u16) -> u16 {
        match self.slot(tile_x, tile_y) {
            Some(s) if s.current_gen == generation => s.acked_mask,
            _ => 0,
        }
    }

    pub(crate) fn acked_count(&self, tile_x: u8, tile_y: u8, generation: u16) -> u8 {
        u8::try_from(self.acked_mask(tile_x, tile_y, generation).count_ones()).unwrap_or(u8::MAX)
    }

    /// `present_mask` names the passes that must be acked, bit *i* set ⇒
    /// pass *i* is expected — not a count. Sparse CDF53 encoding skips empty
    /// bit-planes, so the expected set is not necessarily a contiguous
    /// `0..N` prefix; a count could not express it.
    pub(crate) fn fully_acked(
        &self,
        tile_x: u8,
        tile_y: u8,
        generation: u16,
        present_mask: u16,
    ) -> bool {
        (self.acked_mask(tile_x, tile_y, generation) & present_mask) == present_mask
    }

    pub(crate) fn unacked_mask(
        &self,
        tile_x: u8,
        tile_y: u8,
        generation: u16,
        present_mask: u16,
    ) -> u16 {
        present_mask & !self.acked_mask(tile_x, tile_y, generation)
    }

    pub(crate) fn handle(&self, tile_x: u8, tile_y: u8, pass_idx: u8) -> Option<Handle> {
        self.slot(tile_x, tile_y)?
            .passes
            .get(pass_idx as usize)
            .copied()
            .flatten()
    }

    pub(crate) fn set_handle(&mut self, tile_x: u8, tile_y: u8, pass_idx: u8, h: Option<Handle>) {
        if let Some(s) = self.slot_mut(tile_x, tile_y)
            && let Some(cell) = s.passes.get_mut(pass_idx as usize)
        {
            *cell = h;
        }
    }

    /// Drop all queued handles but keep generations and ACK state, matching
    /// `Scheduler::clear`'s documented contract: a late ACK on a stale
    /// (tile, gen) must remain a safe no-op.
    pub(crate) fn clear_handles(&mut self) {
        for s in self.slots.iter_mut() {
            s.passes = [None; PASS_SLOTS];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_is_row_major() {
        let map = SlotMap::new(4, 3);
        assert_eq!(map.index(0, 0), Some(0));
        assert_eq!(map.index(3, 0), Some(3));
        assert_eq!(map.index(0, 1), Some(4));
        assert_eq!(map.index(3, 2), Some(11));
        assert_eq!(map.index(4, 0), None, "x out of range");
        assert_eq!(map.index(0, 3), None, "y out of range");
    }

    #[test]
    fn a_generation_keeps_the_label_of_its_first_datagram() {
        let mut map = SlotMap::new(2, 2);
        assert_eq!(map.label_or_assign(1, 0, 7), 7);
        assert_eq!(
            map.label_or_assign(1, 0, 9),
            7,
            "later frames do not relabel it"
        );
        assert_eq!(map.label_or_assign(0, 0, 9), 9, "tiles are independent");
        map.bump_generation(1, 0);
        assert_eq!(map.label_or_assign(1, 0, 12), 12, "new content, new label");
        map.clear_label(1, 0);
        assert_eq!(map.label_or_assign(1, 0, 15), 15);
        assert_eq!(
            map.label_or_assign(5, 5, 3),
            3,
            "out of range is the seq itself"
        );
    }

    #[test]
    fn acking_sets_only_that_pass() {
        let mut map = SlotMap::new(2, 2);
        map.record_ack(1, 1, 0, 3);
        assert_eq!(map.acked_mask(1, 1, 0), 0b1000);
        map.record_ack(1, 1, 0, 0);
        assert_eq!(map.acked_mask(1, 1, 0), 0b1001);
    }

    #[test]
    fn an_ack_for_a_stale_generation_is_ignored() {
        let mut map = SlotMap::new(2, 2);
        map.record_ack(0, 0, 0, 1);
        map.bump_generation(0, 0);
        assert_eq!(map.acked_mask(0, 0, 1), 0, "bump clears the mask");
        map.record_ack(0, 0, 0, 2);
        assert_eq!(
            map.acked_mask(0, 0, 1),
            0,
            "an ack naming the old generation must not touch the new one"
        );
    }

    #[test]
    fn bump_advances_the_generation_and_wraps_at_sixteen_bits() {
        let mut map = SlotMap::new(1, 1);
        assert_eq!(map.generation(0, 0), 0);
        for expected in 1..=0xFFFFu16 {
            assert_eq!(map.bump_generation(0, 0), expected);
        }
        assert_eq!(map.bump_generation(0, 0), 0, "16-bit generation wraps");
    }

    #[test]
    fn generation_survives_more_than_16_bumps() {
        // An ack for the 1st generation, arriving after the tile was bumped
        // n more times, must not land on the current one. With a 4-bit
        // counter n = 16 made them equal.
        for n in 1..=40usize {
            let mut map = SlotMap::new(1, 1);
            let first = map.bump_generation(0, 0);
            for _ in 0..n {
                map.bump_generation(0, 0);
            }
            map.record_ack(0, 0, first, 3);
            let current = map.generation(0, 0);
            assert_ne!(current, first, "{n} bumps aliased the generation");
            assert_eq!(
                map.acked_mask(0, 0, current),
                0,
                "stale ack counted after {n} bumps"
            );
        }
    }

    #[test]
    fn fully_acked_needs_every_pass_below_max() {
        let mut map = SlotMap::new(1, 1);
        for p in 0..13u8 {
            map.record_ack(0, 0, 0, p);
        }
        assert!(!map.fully_acked(0, 0, 0, 0x3FFF));
        map.record_ack(0, 0, 0, 13);
        assert!(map.fully_acked(0, 0, 0, 0x3FFF));
    }

    #[test]
    fn fully_acked_only_needs_the_present_bits() {
        // Sparse present set {0, 6}: acking just those two bits is enough,
        // even though bits 1..5 and 7..13 are never acked at all.
        let mut map = SlotMap::new(1, 1);
        let present: u16 = (1 << 0) | (1 << 6);
        assert!(!map.fully_acked(0, 0, 0, present));
        map.record_ack(0, 0, 0, 0);
        assert!(!map.fully_acked(0, 0, 0, present));
        map.record_ack(0, 0, 0, 6);
        assert!(map.fully_acked(0, 0, 0, present));
    }

    #[test]
    fn unacked_mask_is_the_complement_below_max() {
        let mut map = SlotMap::new(1, 1);
        assert_eq!(map.unacked_mask(0, 0, 0, 0x3FFF), 0x3FFF);
        map.record_ack(0, 0, 0, 0);
        assert_eq!(map.unacked_mask(0, 0, 0, 0x3FFF), 0x3FFE);
    }

    #[test]
    fn handles_are_stored_and_retrieved_per_pass() {
        let mut map = SlotMap::new(1, 1);
        let h = Handle {
            index: 7,
            version: 1,
        };
        map.set_handle(0, 0, 2, Some(h));
        assert_eq!(map.handle(0, 0, 2), Some(h));
        assert_eq!(map.handle(0, 0, 3), None, "other passes are unaffected");
        map.set_handle(0, 0, 2, None);
        assert_eq!(map.handle(0, 0, 2), None);
    }
}
