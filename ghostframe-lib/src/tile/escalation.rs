// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pure escalation-candidate detector for idle-tile refinement.
//!
//! Identifies tiles that should escalate to CDF 5/3 refinement: tile is
//! idle (idle_frames > 30), currently displayed via a full-frame H264
//! snapshot, and hasn't already been escalated this generation. Returns
//! up to `k_max` tile-idx values in row-major order. No I/O, no GPU —
//! unit-testable in isolation.
//!
//! **Source-codec set:** `{H264}` only. `PalRle` and `Solid` are lossless
//! within feasibility, so they never need refinement; `Cdf53` is already in
//! refinement and so is excluded too.

use crate::tile::{CodecState, MetricsTracker, TileMetrics};

/// Threshold: a tile must be idle for > IDLE_THRESHOLD frames
/// before becoming eligible for escalation. 30 frames ≈ 500 ms at 60 fps.
pub(crate) const IDLE_THRESHOLD: u32 = 30;

/// Returns up to `k_max` tile indices (`y * cols + x`) eligible for
/// idle-escalation, in row-major order. See module docs for eligibility.
pub(crate) fn detect_escalation_candidates(metrics: &MetricsTracker, k_max: usize) -> Vec<u32> {
    let mut out = Vec::new();
    for (idx, m) in metrics.metrics().iter().enumerate() {
        if out.len() >= k_max {
            break;
        }
        if is_eligible(m) {
            out.push(crate::narrow::u32_sat(idx));
        }
    }
    out
}

fn is_eligible(m: &TileMetrics) -> bool {
    m.idle_frames > IDLE_THRESHOLD && may_escalate_when_idle(m)
}

/// Whether idle time alone makes the tile a candidate: everything of the
/// eligibility but the idle threshold. While this holds for some tile, a
/// later tick may ask for an encode from the screen with no frame in between,
/// so whoever holds the screen's pixels has to keep them.
pub(crate) fn may_escalate_when_idle(m: &TileMetrics) -> bool {
    if m.already_escalated_this_gen {
        return false;
    }
    // Only full-frame H264 snapshots leave a lossy
    // canvas that needs idle-escalation to Cdf53 refinement. PalRle and
    // Solid are lossless within feasibility, so they never escalate.
    matches!(m.codec_state, CodecState::H264 { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tracker(rows: u32, cols: u32) -> MetricsTracker {
        MetricsTracker::new(cols, rows)
    }

    #[test]
    fn empty_tracker_yields_no_candidates() {
        let t = make_tracker(2, 2);
        assert!(detect_escalation_candidates(&t, 100).is_empty());
    }

    #[test]
    fn idle_h264_below_threshold_not_eligible() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 30; // == threshold, not >
        m.codec_state = CodecState::H264 { frames_in_h264: 5 };
        assert!(detect_escalation_candidates(&t, 100).is_empty());
    }

    #[test]
    fn idle_h264_above_threshold_eligible() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 31;
        m.codec_state = CodecState::H264 { frames_in_h264: 5 };
        assert_eq!(detect_escalation_candidates(&t, 100), vec![0]);
    }

    #[test]
    fn cdf53_already_in_refinement_not_eligible() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 100;
        m.codec_state = CodecState::Cdf53 {
            passes_sent: 0,
            present_passes: 0x3FFF,
        };
        assert!(detect_escalation_candidates(&t, 100).is_empty());
    }

    #[test]
    fn pixel_perfect_not_eligible() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 100;
        m.codec_state = CodecState::PixelPerfect;
        assert!(detect_escalation_candidates(&t, 100).is_empty());
    }

    /// L1 prune: PalRle and Solid are lossless within their
    /// feasibility predicates and therefore must NOT escalate.
    #[test]
    fn lossless_sources_not_eligible() {
        let mut t = make_tracker(2, 2);
        let palrle = t.get_mut(0, 0);
        palrle.idle_frames = 100;
        palrle.codec_state = CodecState::PalRle { palette_id: 7 };
        let solid = t.get_mut(1, 0);
        solid.idle_frames = 100;
        solid.codec_state = CodecState::Solid;
        assert!(
            detect_escalation_candidates(&t, 100).is_empty(),
            "PalRle and Solid are lossless within feasibility — must NOT escalate"
        );
    }

    #[test]
    fn already_escalated_flag_prevents_reentry() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 100;
        m.codec_state = CodecState::H264 { frames_in_h264: 5 };
        m.already_escalated_this_gen = true;
        assert!(detect_escalation_candidates(&t, 100).is_empty());
    }

    /// A tile that is not a candidate-to-be never becomes one by idling.
    #[test]
    fn idle_time_only_escalates_a_tile_that_may_escalate() {
        let states = [
            CodecState::Skip,
            CodecState::Solid,
            CodecState::PalRle { palette_id: 3 },
            CodecState::PixelPerfect,
            CodecState::Cdf53 {
                passes_sent: 0,
                present_passes: 0x3FFF,
            },
            CodecState::H264 { frames_in_h264: 2 },
        ];
        for state in states {
            for escalated in [false, true] {
                let mut t = make_tracker(1, 1);
                let m = t.get_mut(0, 0);
                m.codec_state = state;
                m.already_escalated_this_gen = escalated;
                let may = may_escalate_when_idle(t.get(0, 0));
                assert_eq!(
                    may,
                    matches!(state, CodecState::H264 { .. }) && !escalated,
                    "{state:?} escalated={escalated}"
                );
                for idle in [0, IDLE_THRESHOLD, IDLE_THRESHOLD + 1, 10_000] {
                    t.get_mut(0, 0).idle_frames = idle;
                    let candidate = !detect_escalation_candidates(&t, 4).is_empty();
                    assert_eq!(
                        candidate,
                        may && idle > IDLE_THRESHOLD,
                        "{state:?} escalated={escalated} idle={idle}"
                    );
                }
            }
        }
    }

    #[test]
    fn k_max_caps_returned_candidates() {
        let mut t = make_tracker(4, 4); // 16 tiles
        for y in 0..4 {
            for x in 0..4 {
                let m = t.get_mut(x, y);
                m.idle_frames = 100;
                m.codec_state = CodecState::H264 { frames_in_h264: 5 };
            }
        }
        let v = detect_escalation_candidates(&t, 5);
        assert_eq!(v.len(), 5);
        // Row-major order: first 5 indices are 0..5.
        assert_eq!(v, vec![0, 1, 2, 3, 4]);
    }

    /// Post-BC1-removal source-codec set: H264 only. Cdf53 is excluded
    /// because it's already in refinement; PalRle and Solid are already
    /// lossless within feasibility (pruned).
    #[test]
    fn only_h264_is_eligible() {
        let mut t = make_tracker(2, 2);
        let m = t.get_mut(0, 0);
        m.idle_frames = 100;
        m.codec_state = CodecState::H264 { frames_in_h264: 1 };
        let v = detect_escalation_candidates(&t, 100);
        assert_eq!(v, vec![0]);
    }
}
