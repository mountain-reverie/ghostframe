// SPDX-License-Identifier: MIT OR Apache-2.0
//! The repaint hold (issue #478, spec section 3.3).
//!
//! When the server leaves H.264 it repaints every tile, and marks every
//! datagram of those tile generations (the TILE record's repaint flag). A marked CDF
//! 5/3 generation is held here until all its passes have arrived, then
//! released whole, so the first draw of the tile is lossless and the H.264
//! picture is never overdrawn by a coarse, progressively refining one.
//!
//! The hold sits after acknowledgement, NACK and coverage bookkeeping (it
//! delays drawing, not acknowledging) and upstream of every decode path: it
//! intercepts the [`Event`], not a renderer.
//!
//! Supersession is keyed on the core's `new_generation` verdict, never on
//! generation numbers (16 bits, they wrap).

use std::collections::{BTreeMap, HashMap};

use crate::cdf53_coverage::frame_seq_is_newer;
use crate::event::{Event, TileData};

/// A hold that has not completed, and has seen no new pass, within this long
/// is released as it stands. Each arriving pass restarts the clock, so a slow
/// link that is still delivering is not cut off, and one that has stopped is.
///
/// 5 s: well above the repaint drain gate (1 s, so a link that drains the
/// repaint in time never hits it) and far below the 30 s stuck-entry retire
/// (so a tile that lost a pass for good is not blank-held for half a minute).
pub(crate) const REPAINT_HOLD_MAX_US: u64 = 5_000_000;

/// Counters for the stats line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepaintHoldStats {
    /// Marked generations whose passes were held.
    pub holds: u64,
    /// Holds released because every pass had arrived.
    pub released_complete: u64,
    /// Holds released at the bound, incomplete.
    pub timeouts: u64,
    /// Holds dropped because newer content for the tile arrived.
    pub superseded: u64,
}

struct Hold {
    /// The frame the generation was sent in: older content cannot supersede it.
    frame_seq: u32,
    /// When the latest pass of this generation arrived.
    last_us: u64,
    /// The `present_passes` bitmap, known once pass 0 has arrived.
    present: Option<u16>,
    passes: BTreeMap<u8, Event>,
}

impl Hold {
    fn mask(&self) -> u16 {
        self.passes.keys().fold(0u16, |m, &p| m | (1u16 << p))
    }

    fn complete(&self) -> bool {
        // Pass 0 always exists and carries the bitmap; bit 0 is implied.
        self.present
            .is_some_and(|p| (p | 1) & !self.mask() == 0 && self.passes.contains_key(&0))
    }

    /// The held passes in pass order, the first flagged as a new generation.
    fn into_events(self) -> Vec<Event> {
        self.passes
            .into_values()
            .enumerate()
            .map(|(i, mut ev)| {
                set_new_generation(&mut ev, i == 0);
                ev
            })
            .collect()
    }
}

fn set_new_generation(ev: &mut Event, value: bool) {
    if let Event::TilePayload {
        data: TileData::Cdf53 { new_generation, .. } | TileData::Cdf53Wire { new_generation, .. },
        ..
    } = ev
    {
        *new_generation = value;
    }
}

/// Holds marked CDF 5/3 generations, per tile.
#[derive(Default)]
pub(crate) struct RepaintHold {
    holds: HashMap<(u16, u16), Hold>,
    stats: RepaintHoldStats,
}

impl RepaintHold {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Offer one CDF 5/3 pass of `tile`. Returns the events to hand on now:
    /// the pass itself when it is not held, the whole generation when it
    /// completes one, nothing while it is held.
    ///
    /// `present_passes` is `Some` on pass 0 only (as the event carries it).
    #[allow(clippy::too_many_arguments, reason = "the brief fixes this signature")]
    pub(crate) fn offer(
        &mut self,
        tile: (u16, u16),
        repaint: bool,
        new_generation: bool,
        pass_idx: u8,
        present_passes: Option<u16>,
        ev: Event,
        now_us: u64,
    ) -> Vec<Event> {
        if !repaint {
            if new_generation && self.holds.remove(&tile).is_some() {
                self.stats.superseded += 1;
            }
            return vec![ev];
        }
        // Passes are 0..=13 on the wire; anything else is not held.
        if pass_idx >= 16 {
            return vec![ev];
        }
        if new_generation {
            if self.holds.remove(&tile).is_some() {
                self.stats.superseded += 1;
            }
            self.stats.holds += 1;
            let frame_seq = if let Event::TilePayload { frame_seq, .. } = &ev {
                *frame_seq
            } else {
                0
            };
            self.holds.insert(
                tile,
                Hold {
                    frame_seq,
                    last_us: now_us,
                    present: None,
                    passes: BTreeMap::new(),
                },
            );
        }
        // A marked pass with no hold: its generation was already released
        // (complete, or at the bound). Let it through as an ordinary pass.
        let Some(hold) = self.holds.get_mut(&tile) else {
            return vec![ev];
        };
        if pass_idx == 0 {
            hold.present = present_passes;
        }
        hold.last_us = now_us;
        hold.passes.insert(pass_idx, ev);
        if hold.complete() {
            self.stats.released_complete += 1;
            return self
                .holds
                .remove(&tile)
                .map(Hold::into_events)
                .unwrap_or_default();
        }
        Vec::new()
    }

    /// Solid or PalRle content for `tile`, sent in frame `frame_seq`, arrived:
    /// it replaces whatever is held, unless the hold is from a newer frame (a
    /// datagram that overtook the repaint, or was delayed behind it, is stale).
    pub(crate) fn supersede(&mut self, tile: (u16, u16), frame_seq: u32) {
        if let Some(hold) = self.holds.get(&tile) {
            if frame_seq_is_newer(hold.frame_seq, frame_seq) {
                return;
            }
            self.holds.remove(&tile);
            self.stats.superseded += 1;
        }
    }

    /// Drop every hold (the picture size changed).
    pub(crate) fn clear(&mut self) {
        self.holds.clear();
    }

    /// When the oldest hold reaches its bound.
    pub(crate) fn deadline(&self) -> Option<u64> {
        self.holds
            .values()
            .map(|h| h.last_us.saturating_add(REPAINT_HOLD_MAX_US))
            .min()
    }

    /// Release every hold whose bound has passed, as it stands.
    pub(crate) fn on_timeout(&mut self, now_us: u64) -> Vec<Event> {
        let mut due: Vec<(u16, u16)> = self
            .holds
            .iter()
            .filter(|(_, h)| now_us >= h.last_us.saturating_add(REPAINT_HOLD_MAX_US))
            .map(|(&t, _)| t)
            .collect();
        due.sort_unstable();
        let mut out = Vec::new();
        for t in due {
            if let Some(h) = self.holds.remove(&t) {
                self.stats.timeouts += 1;
                out.extend(h.into_events());
            }
        }
        out
    }

    pub(crate) fn stats(&self) -> RepaintHoldStats {
        self.stats
    }

    /// Tiles currently held.
    #[cfg(test)]
    pub(crate) fn held_tiles(&self) -> usize {
        self.holds.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass_ev(tile: (u16, u16), pass: u8, present: Option<u16>, new_generation: bool) -> Event {
        Event::TilePayload {
            frame_seq: 1,
            tile_x: tile.0,
            tile_y: tile.1,
            generation: 1,
            data: TileData::Cdf53 {
                pass_idx: pass,
                bit_planes: vec![pass; 4],
                present_passes: present,
                new_generation,
            },
        }
    }

    fn offer(h: &mut RepaintHold, repaint: bool, new_gen: bool, pass: u8, now: u64) -> Vec<Event> {
        let present = (pass == 0).then_some(0b111);
        h.offer(
            (0, 0),
            repaint,
            new_gen,
            pass,
            present,
            pass_ev((0, 0), pass, present, new_gen),
            now,
        )
    }

    fn passes(evs: &[Event]) -> Vec<(u8, bool)> {
        evs.iter()
            .map(|e| match e {
                Event::TilePayload {
                    data:
                        TileData::Cdf53 {
                            pass_idx,
                            new_generation,
                            ..
                        },
                    ..
                } => (*pass_idx, *new_generation),
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_marked_generation_is_released_whole_when_complete() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 0, 10).is_empty());
        assert!(offer(&mut h, true, false, 2, 20).is_empty());
        let out = offer(&mut h, true, false, 1, 30);
        assert_eq!(passes(&out), vec![(0, true), (1, false), (2, false)]);
        let s = h.stats();
        assert_eq!((s.holds, s.released_complete, s.timeouts), (1, 1, 0));
        assert_eq!(h.deadline(), None);
    }

    #[test]
    fn an_unmarked_pass_flows_through() {
        let mut h = RepaintHold::new();
        let out = offer(&mut h, false, true, 0, 10);
        assert_eq!(passes(&out), vec![(0, true)]);
        assert_eq!(h.stats(), RepaintHoldStats::default());
    }

    #[test]
    fn a_new_unmarked_generation_drops_the_hold() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 0, 10).is_empty());
        // Same generation number is possible after a wrap: only the core's
        // `new_generation` verdict says it is new.
        let out = offer(&mut h, false, true, 0, 20);
        assert_eq!(passes(&out), vec![(0, true)]);
        assert_eq!(h.stats().superseded, 1);
        assert_eq!(h.held_tiles(), 0);
        assert_eq!(h.deadline(), None);
    }

    #[test]
    fn solid_or_palrle_content_supersedes_the_hold() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 0, 10).is_empty());
        h.supersede((0, 0), 1);
        assert_eq!(h.held_tiles(), 0);
        assert_eq!(h.stats().superseded, 1);
        h.supersede((0, 0), 1);
        assert_eq!(h.stats().superseded, 1);
    }

    #[test]
    fn a_hold_without_pass_0_is_released_at_the_bound() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 2, 1_000).is_empty());
        assert!(offer(&mut h, true, false, 1, 2_000).is_empty());
        assert_eq!(h.deadline(), Some(2_000 + REPAINT_HOLD_MAX_US));
        assert!(h.on_timeout(2_000 + REPAINT_HOLD_MAX_US - 1).is_empty());
        let out = h.on_timeout(2_000 + REPAINT_HOLD_MAX_US);
        assert_eq!(passes(&out), vec![(1, true), (2, false)]);
        assert_eq!(h.stats().timeouts, 1);
        assert_eq!(h.deadline(), None);
        // A late pass of the released generation flows as an ordinary pass.
        assert_eq!(
            passes(&offer(&mut h, true, false, 0, 6_000_000)),
            vec![(0, false)]
        );
    }

    #[test]
    fn a_new_pass_restarts_the_bound_and_silence_still_ends_it() {
        let mut h = RepaintHold::new();
        let max = REPAINT_HOLD_MAX_US;
        // present = 0b111: passes 0, 1, 2. One pass every 3 s, over 5 s total.
        assert!(offer(&mut h, true, true, 0, 0).is_empty());
        assert!(offer(&mut h, true, false, 1, 3_000_000).is_empty());
        // Past 5 s from the first arrival, but 2 s from the latest pass.
        assert_eq!(h.deadline(), Some(3_000_000 + max));
        assert!(h.on_timeout(max + 1).is_empty());
        assert_eq!(h.stats().timeouts, 0);
        // The last pass completes it, 6 s in: released whole, not timed out.
        let out = offer(&mut h, true, false, 2, 6_000_000);
        assert_eq!(passes(&out), vec![(0, true), (1, false), (2, false)]);
        assert_eq!(h.stats().timeouts, 0);
        // Passes that stop arriving: the bound still applies, from the last.
        assert!(offer(&mut h, true, true, 0, 10_000_000).is_empty());
        assert!(offer(&mut h, true, false, 1, 12_000_000).is_empty());
        assert!(h.on_timeout(12_000_000 + max - 1).is_empty());
        let out = h.on_timeout(12_000_000 + max);
        assert_eq!(passes(&out), vec![(0, true), (1, false)]);
        assert_eq!(h.stats().timeouts, 1);
    }

    #[test]
    fn clear_drops_everything() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 0, 10).is_empty());
        h.clear();
        assert_eq!(h.held_tiles(), 0);
        assert_eq!(h.deadline(), None);
        assert!(h.on_timeout(u64::MAX).is_empty());
    }

    #[test]
    fn a_new_marked_generation_replaces_an_old_hold() {
        let mut h = RepaintHold::new();
        assert!(offer(&mut h, true, true, 0, 10).is_empty());
        assert!(offer(&mut h, true, true, 0, 20).is_empty());
        assert_eq!(h.stats().superseded, 1);
        assert_eq!(h.held_tiles(), 1);
        assert_eq!(h.deadline(), Some(20 + REPAINT_HOLD_MAX_US));
    }
}
