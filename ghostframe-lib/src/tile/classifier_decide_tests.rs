// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use crate::config::ClassifierConfig;

fn cdf53_states(n: u32) -> Vec<CodecState> {
    vec![
        CodecState::Cdf53 {
            passes_sent: 0,
            present_passes: 0x3FFF,
        };
        n as usize
    ]
}

/// A context with a known estimate, for tests that exercise the bandwidth rule.
fn known(estimate_bps: u64) -> AdaptationContext {
    AdaptationContext {
        supports_h264: true,
        bwe_estimate_bps: estimate_bps,
        capacity_bps: estimate_bps,
        estimate_known: true,
        ..Default::default()
    }
}

fn solid_states(n: u32) -> Vec<CodecState> {
    vec![CodecState::Solid; n as usize]
}

/// Compute the frame index (0-based) at which a wall-clock dwell of `dwell_us`
/// first elapses when frames arrive at `frame_interval_us` apart and the timer
/// starts at frame 0 (t=0). The switch fires when `frame_idx * frame_interval_us
/// >= dwell_us`, i.e. `ceil(dwell_us / frame_interval_us)`.
fn switch_frame(dwell_us: u64, frame_interval_us: u64) -> u32 {
    dwell_us.div_ceil(frame_interval_us) as u32
}

#[test]
fn enter_streak_resets_on_a_frame_that_fits() {
    // 20 Mbit/s: one frame of 2040 tiles (21 Mbit over the window) is over
    // 0.7 x 20; the window then drains, so a long run of empty frames puts
    // the demand back under it and the enter hold restarts.
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(20_000_000));
    let busy = cdf53_states(2040);
    let mut t = 0u64;
    // Busy for just under the 500 ms enter hold.
    while t < c.enter_sustain_micros - 17_000 {
        assert_eq!(
            c.decide_frame_mode_at(t, &busy, FrameMode::TileCodec),
            FrameMode::TileCodec
        );
        t += 16_667;
    }
    // A long quiet gap drains the window: the demand falls under the share
    // and the enter timer is reset.
    t += 1_100_000;
    assert_eq!(
        c.decide_frame_mode_at(t, &[], FrameMode::TileCodec),
        FrameMode::TileCodec
    );
    // The first busy frame after the reset restarts the hold: still tiles,
    // even though the old timer started more than the hold ago.
    t += 16_667;
    assert_eq!(
        c.decide_frame_mode_at(t, &busy, FrameMode::TileCodec),
        FrameMode::TileCodec
    );
}

#[test]
fn exits_h264_after_sustain_frames_when_demand_drops() {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(100_000_000));
    let cheap = solid_states(2); // demand trivial, under 0.4 x the estimate
    // exit_sustain_micros = 1_000_000 µs; at 60 fps that is 60 frames.
    let sw = switch_frame(c.exit_sustain_micros, 16_667);
    for frame in 0..sw {
        assert_eq!(
            c.decide_frame_mode_at((frame as u64) * 16_667, &cheap, FrameMode::H264),
            FrameMode::H264,
            "should not exit before sustain elapsed (frame {frame})",
        );
    }
    assert_eq!(
        c.decide_frame_mode_at((sw as u64) * 16_667, &cheap, FrameMode::H264),
        FrameMode::TileCodec
    );
}

#[test]
fn enters_h264_after_the_enter_hold_when_the_first_pass_does_not_fit() {
    // 2040 Cdf53 tiles per frame at the prior (154 B): 2.5 Mbit in the window
    // after one frame, over 0.7 x 3 Mbit/s from the first frame on.
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(3_000_000));
    let states = cdf53_states(2040);
    // enter_sustain_micros = 500_000 µs; at 60 fps that is 30 frames.
    let sw = switch_frame(c.enter_sustain_micros, 16_667);
    for frame in 0..sw {
        assert_eq!(
            c.decide_frame_mode_at((frame as u64) * 16_667, &states, FrameMode::TileCodec),
            FrameMode::TileCodec,
            "should not enter before sustain elapsed (frame {frame})",
        );
    }
    assert_eq!(
        c.decide_frame_mode_at((sw as u64) * 16_667, &states, FrameMode::TileCodec),
        FrameMode::H264
    );
}

#[test]
fn empty_tentative_in_h264_drives_exit_streak_to_completion() {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(100_000_000));
    // Frames with no dirty tiles (static content): zero demand.
    // exit_sustain_micros = 1_000_000 µs; at 60 fps that is 60 frames.
    let empty: Vec<CodecState> = Vec::new();
    let exit_sw = switch_frame(c.exit_sustain_micros, 16_667);
    for frame in 0..exit_sw {
        assert_eq!(
            c.decide_frame_mode_at((frame as u64) * 16_667, &empty, FrameMode::H264),
            FrameMode::H264,
            "should not exit before sustain elapsed (frame {frame})",
        );
    }
    assert_eq!(
        c.decide_frame_mode_at((exit_sw as u64) * 16_667, &empty, FrameMode::H264),
        FrameMode::TileCodec,
        "empty dirty tiles for exit_sustain_micros must flip H264 → TileCodec",
    );
}

#[test]
fn empty_tentative_in_tilecodec_stays_tilecodec() {
    let mut c = Classifier::new(ClassifierConfig::default());
    let empty: Vec<CodecState> = Vec::new();
    for frame in 0..100u32 {
        assert_eq!(
            c.decide_frame_mode_at((frame as u64) * 16_667, &empty, FrameMode::TileCodec),
            FrameMode::TileCodec,
            "no input should never trigger H264 entry",
        );
    }
}

#[test]
fn headroom_guard_forces_h264_below_threshold() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};
    let mut c = Classifier::new(ClassifierConfig::default());
    // Below threshold: 1 Mbit/s of estimate.
    let ctx = AdaptationContext {
        supports_h264: true,
        bwe_estimate_bps: 1_000_000,
        capacity_bps: 1_000_000,
        smoothed_rtt_us: 50_000.0,
        loss_rate: 0.0,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    // Use a "would normally pick TileCodec" workload: 1 Solid tile.
    let tentative = vec![CodecState::Solid];
    // Not at once: the estimate has to stay low for the hold.
    assert_eq!(
        c.decide_frame_mode_at(0, &tentative, FrameMode::TileCodec),
        FrameMode::TileCodec,
        "one low reading must not engage the guard"
    );
    let mut mode = FrameMode::TileCodec;
    for i in 0..=40u64 {
        mode = c.decide_frame_mode_at(i * 16_667, &tentative, mode);
    }
    assert_eq!(mode, FrameMode::H264, "headroom guard should override");
}

#[test]
fn loss_override_forces_h264_above_threshold() {
    use crate::tile::classifier::{AdaptationContext, Classifier, LOSS_OVERRIDE_THRESHOLD};
    use crate::tile::{CodecState, FrameMode};
    // Enabled explicitly: it is off by default.
    let mut c = Classifier::new(ClassifierConfig {
        loss_override_enabled: true,
        ..Default::default()
    });
    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: LOSS_OVERRIDE_THRESHOLD + 0.05,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];
    assert_eq!(
        c.decide_frame_mode(&tentative, FrameMode::TileCodec),
        FrameMode::H264
    );
}

#[test]
fn suspension_override_forces_h264() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};
    let mut c = Classifier::new(ClassifierConfig::default());
    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: 0.0,
        suspended: true,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];
    assert_eq!(
        c.decide_frame_mode(&tentative, FrameMode::TileCodec),
        FrameMode::H264
    );
}

#[test]
fn hysteresis_micros_holds_dwell_across_frame_rate() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};
    // Same first-pass rate at both frame rates: the window sums per frame, so
    // the 60 fps run dirties half the tiles per frame. 338 tiles at 30 fps
    // (169 at 60 fps) are 12.5 Mbit/s at the prior, against a 10 Mbit/s
    // estimate: over the 0.7 enter share.
    let make_tentative = |n: usize| -> Vec<CodecState> {
        let present_passes: u16 = 0x3FFF;
        (0..n)
            .map(|_| CodecState::Cdf53 {
                passes_sent: 0,
                present_passes,
            })
            .collect()
    };

    let mut c60 = Classifier::new(ClassifierConfig::default());
    c60.set_adaptation_context(known(10_000_000));
    let mut switch_at_60 = None;
    for frame in 0..1000u32 {
        let now_us = (frame as u64) * 16_667; // 60 fps
        let mode = c60.decide_frame_mode_at(now_us, &make_tentative(169), FrameMode::TileCodec);
        if mode == FrameMode::H264 {
            switch_at_60 = Some(now_us);
            break;
        }
    }

    let mut c30 = Classifier::new(ClassifierConfig::default());
    c30.set_adaptation_context(known(10_000_000));
    let mut switch_at_30 = None;
    for frame in 0..1000u32 {
        let now_us = (frame as u64) * 33_333; // 30 fps
        let mode = c30.decide_frame_mode_at(now_us, &make_tentative(338), FrameMode::TileCodec);
        if mode == FrameMode::H264 {
            switch_at_30 = Some(now_us);
            break;
        }
    }

    let us60 = switch_at_60.expect("60fps must eventually switch");
    let us30 = switch_at_30.expect("30fps must eventually switch");
    let diff = us60.abs_diff(us30);
    // Wall-clock dwell at 60fps and 30fps should match within one 30-fps frame.
    assert!(
        diff <= 33_333,
        "frame-rate-independent dwell broken: 60fps switched at {us60}us, 30fps at {us30}us, diff {diff}us"
    );
}

#[test]
fn mode_decision_event_emitted_only_on_transition() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    // This is mostly a behavioral / no-panic guard: tracing events are
    // hard to capture without a subscriber. The functional check is that
    // last_emitted_mode is correctly debounced.

    let mut c = Classifier::new(ClassifierConfig::default());
    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: 0.0,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];

    // First call from default state: emits initial decision.
    let m1 = c.decide_frame_mode_at(1_000, &tentative, FrameMode::TileCodec);
    assert_eq!(c.last_emitted_mode(), Some(m1));

    // Same conditions: no transition, no new emission, last stays the same.
    let m2 = c.decide_frame_mode_at(2_000, &tentative, m1);
    assert_eq!(m1, m2);
    assert_eq!(c.last_emitted_mode(), Some(m2));

    // Now force a transition via suspension override.
    let mut ctx2 = ctx;
    ctx2.suspended = true;
    c.set_adaptation_context(ctx2);
    let m3 = c.decide_frame_mode_at(3_000, &tentative, m2);
    assert_eq!(m3, FrameMode::H264);
    assert_eq!(c.last_emitted_mode(), Some(FrameMode::H264));
}

#[test]
fn env_var_override_loss_override_threshold() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::{AdaptationContext, Classifier, LOSS_OVERRIDE_THRESHOLD};
    use crate::tile::{CodecState, FrameMode};

    // Raise the threshold to 0.50 — well above the test ctx's 0.15.
    let mut c = Classifier::new(ClassifierConfig {
        loss_override_enabled: true,
        loss_override_threshold: Some(0.50),
        ..Default::default()
    });

    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: 0.15,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];

    // 0.15 < 0.50 ⇒ override should NOT fire (would fire at default 0.10).
    assert_eq!(
        c.decide_frame_mode(&tentative, FrameMode::TileCodec),
        FrameMode::TileCodec
    );
    assert_eq!(LOSS_OVERRIDE_THRESHOLD, 0.10);
}

#[test]
fn env_var_override_headroom_min_bpus() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    // Lower the enter threshold to 0.05 B/us (400 kbit/s) -- below the test
    // ctx's 800 kbit/s estimate, which the default threshold would act on.
    let mut c = Classifier::new(ClassifierConfig {
        headroom_min_bpus: Some(0.05),
        ..Default::default()
    });

    let ctx = AdaptationContext {
        supports_h264: true,
        bwe_estimate_bps: 800_000,
        capacity_bps: 800_000,
        smoothed_rtt_us: 50_000.0,
        loss_rate: 0.0,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];

    // 800k > 400k => the guard must NOT engage, however long it is held.
    let mut mode = FrameMode::TileCodec;
    for i in 0..=120u64 {
        mode = c.decide_frame_mode_at(i * 16_667, &tentative, mode);
    }
    assert_eq!(mode, FrameMode::TileCodec);
}

/// `GHOSTFRAME_TEST_FORCE_FRAME_MODE=h264` pins the classifier to H264
/// regardless of cost or hysteresis. Used by e2e tests that need to
/// isolate the H.264 full-frame path end-to-end without depending on the
/// The dynamic mode-switch policy firing on its own.
#[test]
fn env_var_force_frame_mode_h264_pins_classifier() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    let mut c = Classifier::new(ClassifierConfig {
        force_frame_mode: Some(FrameMode::H264),
        ..Default::default()
    });

    // A 100% Solid tentative state with no adaptation signals would
    // normally stay in TileCodec; with the override it must flip to H264
    // immediately, on frame 0, and stay there.
    let tentative = vec![CodecState::Solid; 4];
    for frame in 0..5u32 {
        assert_eq!(
            c.decide_frame_mode_at((frame as u64) * 16_667, &tentative, FrameMode::TileCodec),
            FrameMode::H264,
            "force-mode override must pin H264 even from TileCodec prev",
        );
    }
}

#[test]
fn env_var_force_frame_mode_tile_pins_classifier() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    let mut c = Classifier::new(ClassifierConfig {
        force_frame_mode: Some(FrameMode::TileCodec),
        ..Default::default()
    });

    // Build a context that would normally trip the suspension hard-override
    // to H264. The force-mode override is tested above all hard overrides
    // and must win.
    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 0.0,
        smoothed_rtt_us: 50_000.0,
        loss_rate: 0.0,
        suspended: true,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);

    let tentative = vec![CodecState::Solid];
    assert_eq!(
        c.decide_frame_mode(&tentative, FrameMode::H264),
        FrameMode::TileCodec,
        "force-mode=tile must win over suspension hard-override"
    );
}

/// `GHOSTFRAME_FORCE_TILECODEC=1` is a high-level alias for
/// `GHOSTFRAME_TEST_FORCE_FRAME_MODE=tile`. Used by the
/// `e2e_lossless_golden_png` test to bypass the H.264 forced-start at
/// session entry so the cdf53 first-paint burst actually gets exercised
/// (H.264 has its own FEC + parity + NACK so it renders fully even
/// under wire loss, masking tile-codec regressions).
#[test]
fn env_var_force_tilecodec_pins_classifier() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    // `GHOSTFRAME_FORCE_TILECODEC=1` collapses to this same override in
    // `ClassifierConfig::from_env` — the alias distinction does not exist
    // in the config itself, by design.
    let mut c = Classifier::new(ClassifierConfig {
        force_frame_mode: Some(FrameMode::TileCodec),
        ..Default::default()
    });

    // Build a context that would normally trip the suspension hard-override
    // back to H264. The force-tilecodec alias must beat every hard override.
    let ctx = AdaptationContext {
        supports_h264: true,
        bytes_per_us: 0.0,
        smoothed_rtt_us: 50_000.0,
        loss_rate: 0.0,
        suspended: true,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);

    let tentative = vec![CodecState::Solid];
    assert_eq!(
        c.decide_frame_mode(&tentative, FrameMode::H264),
        FrameMode::TileCodec,
        "GHOSTFRAME_FORCE_TILECODEC=1 must win over suspension hard-override"
    );
}

#[test]
fn env_var_force_tilecodec_true_also_pins() {
    use crate::config::ClassifierConfig;
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    // `GHOSTFRAME_FORCE_TILECODEC=true` collapses to the same override as
    // `=1` in `ClassifierConfig::from_env`.
    let mut c = Classifier::new(ClassifierConfig {
        force_frame_mode: Some(FrameMode::TileCodec),
        ..Default::default()
    });

    let tentative = vec![CodecState::Solid; 4];
    assert_eq!(
        c.decide_frame_mode_at(0, &tentative, FrameMode::H264),
        FrameMode::TileCodec,
        "GHOSTFRAME_FORCE_TILECODEC=true must also pin TileCodec"
    );
}

#[test]
fn classifier_takes_its_overrides_from_config_not_env() {
    // No env mutation, and therefore no lock: the whole point of the refactor.
    use crate::config::ClassifierConfig;
    use crate::tile::FrameMode;
    use crate::tile::classifier::Classifier;

    let cfg = ClassifierConfig {
        force_frame_mode: Some(FrameMode::H264),
        ..Default::default()
    };
    let mut classifier = Classifier::new(cfg);
    let mode = classifier.decide_frame_mode_at(0, &[], FrameMode::TileCodec);
    assert_eq!(mode, FrameMode::H264, "config override must pin the mode");
}

/// Regression test for commit `7e3e041` (hysteresis-micros refactor) +
/// fix `da2729b` (hybrid). When wall-clock elapsed past `enter_sustain_micros`
/// in a SINGLE call (e.g. docker scheduling preemption pause), the hybrid
/// guard requires the streak counter to ALSO reach `enter_sustain_frames_min`
/// before flipping. Pre-fix behavior: single big-jump call would spuriously
/// flip to H264 during what should be a static half, canceling refinement.
#[test]
fn hybrid_hysteresis_wall_clock_jump_without_streak_does_not_flip() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    let mut c = Classifier::new(ClassifierConfig::default());
    // 3 Mbit/s: one 2000-tile frame (2.5 Mbit in the window at the prior) is
    // over the enter share from the first call on.
    c.set_adaptation_context(known(3_000_000));

    // Construct a workload that triggers enter_now=true (bandwidth rule picks H264).
    let present_passes: u16 = 0x3FFF;
    let tentative: Vec<CodecState> = (0..2000)
        .map(|_| CodecState::Cdf53 {
            passes_sent: 0,
            present_passes,
        })
        .collect();

    // Call 1: enter condition true, started=0, streak=1, elapsed=0.
    let m1 = c.decide_frame_mode_at(0, &tentative, FrameMode::TileCodec);
    assert_eq!(
        m1,
        FrameMode::TileCodec,
        "frame 1: streak=1 < 3, should stay"
    );

    // Call 2 simulates a docker preemption pause: now_us jumps 600ms past
    // the 500ms enter_sustain_micros. Pre-fix code would have computed
    // elapsed = 600_000 - 0 = 600_000 >= 500_000 and flipped. Hybrid: streak
    // is only 2 < enter_sustain_frames_min (3), so we still stay.
    let m2 = c.decide_frame_mode_at(600_000, &tentative, m1);
    assert_eq!(
        m2,
        FrameMode::TileCodec,
        "frame 2 after 600ms preemption-like jump: streak=2 < 3, must NOT flip \
         despite wall-clock elapsed past threshold (this was the 7e3e041 regression)"
    );

    // Call 3: still enter_now, streak reaches 3, BOTH conditions satisfied.
    let m3 = c.decide_frame_mode_at(650_000, &tentative, m2);
    assert_eq!(
        m3,
        FrameMode::H264,
        "frame 3: streak=3 + elapsed=650ms — both conditions satisfied, now flip"
    );
}

/// Symmetric regression test for the exit dwell.
#[test]
fn hybrid_hysteresis_exit_wall_clock_jump_without_streak_does_not_flip() {
    use crate::tile::classifier::Classifier;
    use crate::tile::{CodecState, FrameMode};

    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(100_000_000));

    // Empty tentative → demand = 0 → exit_now = true (well below
    // 0.4 x the estimate).
    let tentative: Vec<CodecState> = Vec::new();

    // Start in H264. Call 1: exit_now=true, started=0, streak=1.
    let m1 = c.decide_frame_mode_at(0, &tentative, FrameMode::H264);
    assert_eq!(m1, FrameMode::H264, "frame 1: streak=1 < 30, should stay");

    // Simulate a 2-second preemption jump (>> 1s exit_sustain_micros: use 2s).
    // Streak only reaches 2, far below exit_sustain_frames_min = 30.
    let m2 = c.decide_frame_mode_at(2_000_000, &tentative, m1);
    assert_eq!(
        m2,
        FrameMode::H264,
        "frame 2 after 2s preemption-like jump: streak=2 < 30, must NOT flip"
    );
}

#[test]
fn h264_unsupported_forces_tile_codec_even_with_low_headroom() {
    // Even in the "headroom_guard would force H.264" zone, a Firefox-style
    // client (`supports_h264 == false`) must end up in TileCodec because
    // H.264 frames would be silently dropped on the renderer side.
    let mut c = Classifier::new(ClassifierConfig::default());
    let ctx = AdaptationContext {
        supports_h264: false,
        bwe_estimate_bps: 500_000, // well below the guard's threshold
        capacity_bps: 500_000,
        smoothed_rtt_us: 50_000.0,
        loss_rate: 0.0,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);

    let tentative = vec![CodecState::Solid];
    // Long enough for the guard to have engaged were H.264 supported.
    let mut mode = FrameMode::TileCodec;
    for i in 0..=120u64 {
        mode = c.decide_frame_mode_at(i * 16_667, &tentative, mode);
    }
    assert_eq!(
        mode,
        FrameMode::TileCodec,
        "h264_unsupported override should beat headroom_guard"
    );
}

#[test]
fn h264_unsupported_forces_tile_codec_even_with_high_loss() {
    // Symmetric coverage: loss_override would normally force H.264 here,
    // but supports_h264=false must win.
    let mut c = Classifier::new(ClassifierConfig {
        loss_override_enabled: true,
        ..Default::default()
    });
    let ctx = AdaptationContext {
        supports_h264: false,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: 0.50, // way past loss threshold
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];
    let mode = c.decide_frame_mode(&tentative, FrameMode::TileCodec);
    assert_eq!(
        mode,
        FrameMode::TileCodec,
        "h264_unsupported override should beat loss_override"
    );
}

#[test]
fn h264_unsupported_forces_tile_codec_when_previously_in_h264() {
    // Coming from a previous-mode of H264 (a stale decision before HELLO
    // arrived), the override must drop straight back to TileCodec on the
    // next decision.
    let mut c = Classifier::new(ClassifierConfig::default());
    let ctx = AdaptationContext {
        supports_h264: false,
        bytes_per_us: 100.0,
        smoothed_rtt_us: 5_000.0,
        loss_rate: 0.0,
        suspended: false,
        last_update_seq: 1,
        ..Default::default()
    };
    c.set_adaptation_context(ctx);
    let tentative = vec![CodecState::Solid];
    let mode = c.decide_frame_mode(&tentative, FrameMode::H264);
    assert_eq!(mode, FrameMode::TileCodec);
}

// ---- h264_stalled, the headroom guard's hysteresis, loss_override off ----

mod a5_guard {
    use super::*;
    // The thresholds are spelled as literals on purpose: a test that reads
    // the constant would follow it wherever a regression moved it. They are
    // the shipped numbers: enter < 2.0 Mbit/s held 500 ms, exit
    // > 3.0 Mbit/s held 1 s, re-entry 2 s after the stall flag clears.
    const ENTER_BPS: u64 = 2_000_000;
    const EXIT_BPS: u64 = 3_000_000;
    const ENTER_HOLD_US: u64 = 500_000;
    const EXIT_HOLD_US: u64 = 1_000_000;
    const REENTRY_US: u64 = 2_000_000;

    const FRAME_US: u64 = 16_667;
    /// A screen with something changing (an idle one releases the guard).
    const BUSY: [CodecState; 1] = [CodecState::Solid];

    fn ctx() -> AdaptationContext {
        AdaptationContext {
            supports_h264: true,
            bytes_per_us: 100.0,
            smoothed_rtt_us: 20_000.0,
            bwe_estimate_bps: 100_000_000,
            capacity_bps: 100_000_000,
            estimate_known: true,
            ..Default::default()
        }
    }

    /// One evaluation: `(mode, reason)` at `now_us`, with `prev` as the mode.
    fn step(
        c: &mut Classifier,
        now_us: u64,
        t: &[CodecState],
        prev: FrameMode,
    ) -> (FrameMode, &'static str) {
        c.decide_inner(now_us, t, prev)
    }

    /// Drive `from_us..=to_us` in `FRAME_US` steps with the estimate fixed.
    fn run(
        c: &mut Classifier,
        from_us: u64,
        to_us: u64,
        t: &[CodecState],
        mut prev: FrameMode,
    ) -> (FrameMode, &'static str) {
        let mut out = (prev, "none");
        let mut now = from_us;
        while now <= to_us {
            out = step(c, now, t, prev);
            prev = out.0;
            now += FRAME_US;
        }
        out
    }

    fn heavy_motion() -> Vec<CodecState> {
        // 8 x 2040 Cdf53 tiles per frame: about 600 Mbit/s of first pass at
        // the prior, over 0.7 x any estimate this module uses (at most
        // 100 Mbit/s).
        (0..8 * 2040)
            .map(|_| CodecState::Cdf53 {
                passes_sent: 3,
                present_passes: 0x3FFF,
            })
            .collect()
    }

    /// The sequence that stuck in H.264 on master: the probe-inclusive rate
    /// (`bytes_per_us`) sits under 0.25 B/us (2 Mbit/s) while the estimate is
    /// fine and the screen is idle. Master forced H264 on every evaluation;
    /// now the guard does not engage and the bandwidth rule leaves H264.
    #[test]
    fn a_low_model_rate_with_a_healthy_estimate_no_longer_sticks_in_h264() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bytes_per_us: 0.20,
            bwe_estimate_bps: 4_000_000,
            capacity_bps: 4_000_000,
            ..ctx()
        });
        let (mode, reason) = run(&mut c, 0, 3_000_000, &[], FrameMode::H264);
        assert_eq!(mode, FrameMode::TileCodec, "last reason: {reason}");
        assert_ne!(reason, "headroom_guard");
    }

    /// And the converse: a healthy model rate with an estimate under 2 Mbit/s
    /// does engage it (the guard reads the estimate, not `bytes_per_us`).
    #[test]
    fn the_guard_reads_the_estimate_not_the_model_rate() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bytes_per_us: 100.0,
            bwe_estimate_bps: ENTER_BPS - 1,
            capacity_bps: ENTER_BPS - 1,
            ..ctx()
        });
        let (mode, reason) = run(&mut c, 0, 1_000_000, &[], FrameMode::TileCodec);
        assert_eq!((mode, reason), (FrameMode::H264, "headroom_guard"));
    }

    #[test]
    fn the_guard_needs_the_enter_hold_and_the_threshold_is_strict() {
        let mut c = Classifier::new(ClassifierConfig::default());
        let low = AdaptationContext {
            bwe_estimate_bps: ENTER_BPS - 1,
            capacity_bps: ENTER_BPS - 1,
            ..ctx()
        };
        c.set_adaptation_context(low);
        // Just short of the hold: not engaged.
        let (_, r) = run(&mut c, 0, ENTER_HOLD_US - 1, &[], FrameMode::TileCodec);
        assert_ne!(r, "headroom_guard");
        assert!(!c.guard.headroom_active);
        // At the hold: engaged.
        let (m, r) = step(&mut c, ENTER_HOLD_US, &[], FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::H264, "headroom_guard"));

        // Exactly at the threshold is not "below" it.
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: ENTER_BPS,
            capacity_bps: ENTER_BPS,
            ..ctx()
        });
        run(&mut c, 0, 5_000_000, &[], FrameMode::TileCodec);
        assert!(!c.guard.headroom_active);
    }

    /// An estimate that dips below the threshold on alternate evaluations
    /// never holds for the dwell: the guard must not engage. Once engaged, an
    /// estimate that keeps coming back under the exit threshold must not let
    /// it go.
    #[test]
    fn a_wandering_estimate_neither_engages_nor_releases_the_guard() {
        let mut c = Classifier::new(ClassifierConfig::default());
        let mut prev = FrameMode::TileCodec;
        for i in 0..300u64 {
            let bps = if i % 2 == 0 {
                ENTER_BPS - 100_000
            } else {
                ENTER_BPS + 100_000
            };
            c.set_adaptation_context(AdaptationContext {
                bwe_estimate_bps: bps,
                capacity_bps: bps,
                ..ctx()
            });
            prev = step(&mut c, i * FRAME_US, &BUSY, prev).0;
            assert!(!c.guard.headroom_active, "engaged at evaluation {i}");
        }

        // Engage, then wobble around the exit threshold.
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        let t0 = 300 * FRAME_US;
        run(&mut c, t0, t0 + 1_000_000, &BUSY, prev);
        assert!(c.guard.headroom_active);
        let t1 = t0 + 1_100_000;
        for i in 0..300u64 {
            let bps = if i % 2 == 0 {
                EXIT_BPS + 500_000
            } else {
                EXIT_BPS - 500_000
            };
            c.set_adaptation_context(AdaptationContext {
                bwe_estimate_bps: bps,
                capacity_bps: bps,
                ..ctx()
            });
            step(&mut c, t1 + i * FRAME_US, &BUSY, FrameMode::H264);
            assert!(c.guard.headroom_active, "released at evaluation {i}");
        }
    }

    /// The dwell is wall-clock AND a streak of evaluations: two readings a
    /// second apart (a stalled process, a paused container) are not half a
    /// second of low estimate.
    #[test]
    fn a_long_gap_between_two_evaluations_does_not_engage_the_guard() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        step(&mut c, 0, &BUSY, FrameMode::TileCodec);
        let (m, r) = step(&mut c, 5_000_000, &BUSY, FrameMode::TileCodec);
        assert_eq!(m, FrameMode::TileCodec, "{r}");
        assert!(!c.guard.headroom_active);
        // Same for letting go.
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        assert!(c.guard.headroom_active);
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 5_000_000,
            capacity_bps: 5_000_000,
            ..ctx()
        });
        step(&mut c, 2_000_000, &BUSY, FrameMode::H264);
        step(&mut c, 9_000_000, &BUSY, FrameMode::H264);
        assert!(c.guard.headroom_active);
    }

    #[test]
    fn the_guard_releases_only_after_the_exit_hold_above_the_exit_threshold() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        assert!(c.guard.headroom_active);

        // Between the thresholds nothing changes, however long.
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 2_500_000,
            capacity_bps: 2_500_000,
            ..ctx()
        });
        run(&mut c, 1_100_000, 6_000_000, &BUSY, FrameMode::H264);
        assert!(c.guard.headroom_active, "the dead band must hold the state");

        // Exactly at the exit threshold is not "above" it.
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: EXIT_BPS,
            capacity_bps: EXIT_BPS,
            ..ctx()
        });
        run(&mut c, 6_100_000, 9_000_000, &BUSY, FrameMode::H264);
        assert!(c.guard.headroom_active);

        // Above it: held through the hold, released at it.
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: EXIT_BPS + 1,
            capacity_bps: EXIT_BPS + 1,
            ..ctx()
        });
        let t = 9_100_000;
        run(&mut c, t, t + EXIT_HOLD_US - 1, &BUSY, FrameMode::H264);
        assert!(c.guard.headroom_active, "released before the exit hold");
        step(&mut c, t + EXIT_HOLD_US, &BUSY, FrameMode::H264);
        assert!(!c.guard.headroom_active, "not released at the exit hold");
    }

    /// An unknown estimate (0) neither engages nor releases, and restarts
    /// both holds.
    #[test]
    fn an_unknown_estimate_changes_nothing() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(ctx());
        run(&mut c, 0, 5_000_000, &[], FrameMode::TileCodec);
        assert!(!c.guard.headroom_active);

        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 5_100_000, 6_100_000, &[], FrameMode::TileCodec);
        assert!(c.guard.headroom_active);
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 0,
            capacity_bps: 0,
            estimate_known: false,
            ..ctx()
        });
        run(&mut c, 6_200_000, 12_000_000, &[], FrameMode::H264);
        assert!(c.guard.headroom_active);
    }

    /// The encoder latch: with no encoder available the classifier never picks
    /// H.264, whatever pushes toward it, and the decision names the latch.
    #[test]
    fn an_unavailable_encoder_keeps_the_stream_on_tiles_whatever_pushes_toward_h264() {
        let mut c = Classifier::new(ClassifierConfig::default());
        let h = heavy_motion();
        let low = AdaptationContext {
            bwe_estimate_bps: 500_000,
            capacity_bps: 500_000,
            ..ctx()
        };
        // Premise: without the latch this context reaches H.264.
        c.set_adaptation_context(low);
        let (m, r) = run(&mut c, 0, 1_000_000, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::H264, "headroom_guard"));

        c.set_adaptation_context(AdaptationContext {
            h264_encoder_unavailable: true,
            ..low
        });
        let t = 1_100_000;
        assert_eq!(
            step(&mut c, t, &h, FrameMode::H264),
            (FrameMode::TileCodec, "h264_encoder_unavailable")
        );
        // Not re-entered: no holdoff, no dwell, however long the pressure.
        let (m, r) = run(&mut c, t, t + 60_000_000, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "h264_encoder_unavailable"));

        // Clearing the flag (a per-configuration latch, on a size change)
        // lets the same pressure back in.
        c.set_adaptation_context(low);
        let (m, _) = run(
            &mut c,
            t + 61_000_000,
            t + 64_000_000,
            &h,
            FrameMode::TileCodec,
        );
        assert_eq!(m, FrameMode::H264);
    }

    /// The latch beats the mode pin: a pinned H.264 with no encoder would
    /// classify every frame as H.264 and discard it, a frozen screen.
    #[test]
    fn the_encoder_latch_beats_the_h264_mode_pin() {
        let mut c = Classifier::new(ClassifierConfig {
            force_frame_mode: Some(FrameMode::H264),
            ..Default::default()
        });
        let h = heavy_motion();
        // Premise: the pin alone holds H.264.
        c.set_adaptation_context(ctx());
        assert_eq!(
            step(&mut c, 0, &h, FrameMode::TileCodec),
            (FrameMode::H264, "test_force")
        );
        c.set_adaptation_context(AdaptationContext {
            h264_encoder_unavailable: true,
            ..ctx()
        });
        assert_eq!(
            step(&mut c, 20_000, &h, FrameMode::H264),
            (FrameMode::TileCodec, "h264_encoder_unavailable")
        );
    }

    #[test]
    fn stalled_goes_to_tile_then_holds_h264_off_for_the_reentry_time() {
        let mut c = Classifier::new(ClassifierConfig::default());
        // Everything that would put the session in H264 at once: an engaged
        // headroom guard's estimate, and heavy motion.
        let h = heavy_motion();
        let low = AdaptationContext {
            bwe_estimate_bps: 500_000,
            capacity_bps: 500_000,
            ..ctx()
        };
        c.set_adaptation_context(low);
        let (m, r) = run(&mut c, 0, 1_000_000, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::H264, "headroom_guard"));

        let t0 = 1_100_000;
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            ..low
        });
        assert_eq!(
            step(&mut c, t0, &h, FrameMode::H264),
            (FrameMode::TileCodec, "h264_stalled")
        );
        // While the flag stays up, tile.
        let (m, r) = run(&mut c, t0, t0 + 3_000_000, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "h264_stalled"));
        let last = t0 + 3_000_000 / FRAME_US * FRAME_US;

        // Flag clear: the re-entry time counts from the last evaluation that
        // had it. Not a microsecond earlier.
        c.set_adaptation_context(low);
        let (m, r) = step(&mut c, last + REENTRY_US - 1, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "h264_stalled_holdoff"));
        // At it the holdoff is over. The link is still starved and the
        // guard's state survived the stall, so it forces H264 again: that is
        // the re-entry, and it is 2 s after the flag cleared, not before.
        let (m, r) = step(&mut c, last + REENTRY_US, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::H264, "headroom_guard"));
    }

    /// The bandwidth rule's re-entry after the holdoff goes through its own
    /// hysteresis (3 evaluations and 500 ms), not at once.
    #[test]
    fn after_the_holdoff_the_bandwidth_path_still_needs_its_own_dwell() {
        let mut c = Classifier::new(ClassifierConfig::default());
        let h = heavy_motion();
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            ..ctx()
        });
        step(&mut c, 0, &h, FrameMode::H264);
        c.set_adaptation_context(ctx());
        let t = REENTRY_US;
        let (m, r) = step(&mut c, t, &h, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "hysteresis_clamp"));
        let (m, r) = run(&mut c, t + FRAME_US, t + 700_000, &h, FrameMode::TileCodec);
        assert_eq!(m, FrameMode::H264, "{r}");
    }

    /// A flag raised again inside the re-entry time restarts it.
    #[test]
    fn a_second_stall_restarts_the_reentry_time() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            ..ctx()
        });
        step(&mut c, 0, &[], FrameMode::H264);
        c.set_adaptation_context(ctx());
        assert_eq!(
            step(&mut c, 1_500_000, &[], FrameMode::TileCodec).1,
            "h264_stalled_holdoff"
        );
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            ..ctx()
        });
        step(&mut c, 1_900_000, &[], FrameMode::TileCodec);
        c.set_adaptation_context(ctx());
        // 2.4 s after the first stall, 0.5 s after the second.
        assert_eq!(
            step(&mut c, 2_400_000, &[], FrameMode::TileCodec).1,
            "h264_stalled_holdoff"
        );
        assert_ne!(
            step(&mut c, 1_900_000 + REENTRY_US, &[], FrameMode::TileCodec).1,
            "h264_stalled_holdoff"
        );
    }

    /// `h264_stalled` is evaluated before the headroom guard, the loss
    /// override and suspension, including after the guard engaged.
    #[test]
    fn stalled_beats_every_override_that_forces_h264() {
        let mut c = Classifier::new(ClassifierConfig {
            loss_override_enabled: true,
            ..Default::default()
        });
        let all = AdaptationContext {
            bwe_estimate_bps: 100_000,
            capacity_bps: 100_000,
            loss_rate: 0.9,
            suspended: true,
            ..ctx()
        };
        c.set_adaptation_context(all);
        // Each of them alone, and then together, forces H264 ...
        let (m, r) = run(&mut c, 0, 1_000_000, &[], FrameMode::TileCodec);
        assert_eq!(m, FrameMode::H264, "{r}");
        // ... and the stall flag beats all three.
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            ..all
        });
        assert_eq!(
            step(&mut c, 1_100_000, &[], FrameMode::H264),
            (FrameMode::TileCodec, "h264_stalled")
        );
        // Even with the guard's state already engaged, and in holdoff.
        c.set_adaptation_context(all);
        let (m, r) = step(&mut c, 1_200_000, &[], FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "h264_stalled_holdoff"));
    }

    #[test]
    fn loss_override_is_off_unless_enabled() {
        let lossy = AdaptationContext {
            loss_rate: 0.5,
            ..ctx()
        };
        let mut off = Classifier::new(ClassifierConfig::default());
        off.set_adaptation_context(lossy);
        let (m, r) = run(
            &mut off,
            0,
            2_000_000,
            &[CodecState::Solid],
            FrameMode::TileCodec,
        );
        assert_eq!(m, FrameMode::TileCodec, "{r}");

        let mut on = Classifier::new(ClassifierConfig {
            loss_override_enabled: true,
            ..Default::default()
        });
        on.set_adaptation_context(lossy);
        assert_eq!(
            step(&mut on, 0, &[CodecState::Solid], FrameMode::TileCodec),
            (FrameMode::H264, "loss_override")
        );
    }

    /// A new session starts with no stall holdoff and a disengaged guard.
    #[test]
    fn reset_clears_the_guard_and_the_stall_holdoff() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            h264_stalled: true,
            bwe_estimate_bps: 100_000,
            capacity_bps: 100_000,
            ..ctx()
        });
        step(&mut c, 0, &[], FrameMode::H264);
        c.reset();
        c.set_adaptation_context(ctx());
        assert_ne!(
            step(&mut c, 10, &[], FrameMode::TileCodec).1,
            "h264_stalled_holdoff"
        );
    }

    /// A static screen cannot raise the estimate (P frames of a few hundred
    /// bytes are no probe), so an engaged guard whose estimate is back above
    /// the enter threshold lets go after 2 s with no dirty tile.
    #[test]
    fn an_idle_screen_releases_the_guard_once_the_estimate_is_back() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        assert!(c.guard.headroom_active);
        // 2.5 Mbit/s: above enter, inside the dead band (no hysteresis exit).
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 2_500_000,
            capacity_bps: 2_500_000,
            ..ctx()
        });
        let t = 1_100_000;
        run(&mut c, t, t + 1_900_000, &[], FrameMode::H264);
        assert!(c.guard.headroom_active, "released before 2 s idle");
        run(&mut c, t + 1_900_000, t + 2_100_000, &[], FrameMode::H264);
        assert!(!c.guard.headroom_active, "not released after 2 s idle");

        // Not while the estimate is still under the threshold ...
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        run(&mut c, 1_100_000, 9_000_000, &[], FrameMode::H264);
        assert!(c.guard.headroom_active);
        // ... nor when the screen is not idle (a tile at 1.9 s restarts it).
        step(&mut c, 9_050_000, &BUSY, FrameMode::H264);
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 2_500_000,
            capacity_bps: 2_500_000,
            ..ctx()
        });
        let t = 9_100_000;
        run(&mut c, t, t + 1_800_000, &[], FrameMode::H264);
        step(&mut c, t + 1_900_000, &BUSY, FrameMode::H264);
        run(&mut c, t + 1_920_000, t + 3_700_000, &[], FrameMode::H264);
        assert!(
            c.guard.headroom_active,
            "activity must restart the idle time"
        );
    }

    /// The guard's timers run while a stall or its holdoff has the session in
    /// tile: an estimate that recovered meanwhile releases the guard on time.
    #[test]
    fn the_guard_releases_during_a_stall_holdoff() {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 1_000_000,
            capacity_bps: 1_000_000,
            ..ctx()
        });
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        assert!(c.guard.headroom_active);
        // The stall, with the estimate already recovering ...
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 6_000_000,
            capacity_bps: 6_000_000,
            h264_stalled: true,
            ..ctx()
        });
        let t = 1_100_000;
        step(&mut c, t, &BUSY, FrameMode::H264);
        c.set_adaptation_context(AdaptationContext {
            bwe_estimate_bps: 6_000_000,
            capacity_bps: 6_000_000,
            ..ctx()
        });
        // ... held for the exit hold (1 s) inside the 2 s holdoff.
        let (m, r) = run(
            &mut c,
            t + FRAME_US,
            t + 1_200_000,
            &BUSY,
            FrameMode::TileCodec,
        );
        assert_eq!((m, r), (FrameMode::TileCodec, "h264_stalled_holdoff"));
        assert!(
            !c.guard.headroom_active,
            "the guard sat frozen through the holdoff"
        );
        // So after the holdoff nothing forces H264.
        let (m, r) = step(&mut c, t + 2_100_000, &BUSY, FrameMode::TileCodec);
        assert_eq!((m, r), (FrameMode::TileCodec, "hysteresis_clamp"));
    }

    /// Stalls that follow a re-entry double the holdoff (2, 4, 8, 16, 30, 30
    /// s); H.264 that then runs 10 s without a stall resets it to 2 s.
    #[test]
    fn the_reentry_holdoff_backs_off_and_resets_after_healthy_h264() {
        // Engage the guard so that re-entry is immediate once the holdoff
        // ends, then drive stall / holdoff / re-entry / short run.
        fn engaged() -> (Classifier, u64) {
            let mut c = Classifier::new(ClassifierConfig::default());
            c.set_adaptation_context(AdaptationContext {
                bwe_estimate_bps: 500_000,
                capacity_bps: 500_000,
                ..ctx()
            });
            run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
            assert!(c.guard.headroom_active);
            (c, 1_100_000)
        }
        let low = AdaptationContext {
            bwe_estimate_bps: 500_000,
            capacity_bps: 500_000,
            ..ctx()
        };
        // Stall at `t` out of H264, measure the holdoff, re-enter, run H264
        // for `run_us`; returns (holdoff_us, time after the run).
        fn episode(c: &mut Classifier, low: AdaptationContext, t: u64, run_us: u64) -> (u64, u64) {
            c.set_adaptation_context(AdaptationContext {
                h264_stalled: true,
                ..low
            });
            assert_eq!(
                step(c, t, &BUSY, FrameMode::H264),
                (FrameMode::TileCodec, "h264_stalled")
            );
            c.set_adaptation_context(low);
            // Find the holdoff by probing in 100 ms steps.
            let mut h = 100_000;
            while step(c, t + h, &BUSY, FrameMode::TileCodec).1 == "h264_stalled_holdoff" {
                h += 100_000;
            }
            // (probing at the boundary: the first step outside it re-entered)
            let reentered = step(c, t + h, &BUSY, FrameMode::TileCodec);
            assert_eq!(reentered, (FrameMode::H264, "headroom_guard"));
            let end = t + h + run_us;
            run(c, t + h + FRAME_US, end, &BUSY, FrameMode::H264);
            (h, end + FRAME_US)
        }
        let (mut c, mut t) = engaged();
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (h, next) = episode(&mut c, low, t, 3_000_000);
            seen.push(h / 1_000_000);
            t = next;
        }
        assert_eq!(seen, [2, 4, 8, 16, 30, 30]);

        // 10 s of healthy H.264 resets the ladder ...
        let (mut c, mut t) = engaged();
        for _ in 0..2 {
            t = episode(&mut c, low, t, 3_000_000).1;
        }
        let (h, t) = episode(&mut c, low, t, 10_100_000);
        assert_eq!(h / 1_000_000, 8, "premise: the third rung");
        let (h, _) = episode(&mut c, low, t, 3_000_000);
        assert_eq!(h / 1_000_000, 2, "10 s of healthy H.264 resets the holdoff");

        // ... 9 s does not.
        let (mut c, mut t) = engaged();
        for _ in 0..2 {
            t = episode(&mut c, low, t, 3_000_000).1;
        }
        let (h, t) = episode(&mut c, low, t, 9_000_000);
        assert_eq!(h / 1_000_000, 8);
        let (h, _) = episode(&mut c, low, t, 3_000_000);
        assert_eq!(h / 1_000_000, 16);
    }

    /// A path that stalls half a second after every re-entry (the starved
    /// link): without backoff that is a flip every ~2.5 s, 24 a minute; with
    /// it the holdoffs 2, 4, 8, 16, 30 s bound it to a handful.
    #[test]
    fn a_path_that_always_stalls_flips_a_bounded_number_of_times_a_minute() {
        let low = AdaptationContext {
            bwe_estimate_bps: 500_000,
            capacity_bps: 500_000,
            ..ctx()
        };
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(low);
        run(&mut c, 0, 1_000_000, &BUSY, FrameMode::TileCodec);
        assert!(c.guard.headroom_active);
        let mut t = 1_100_000u64;
        let mut mode = FrameMode::H264;
        let mut entered = t;
        let mut stalls = 0;
        while t < 61_000_000 {
            // The bridge reports a stall 500 ms into every H.264 stretch.
            c.set_adaptation_context(AdaptationContext {
                h264_stalled: mode == FrameMode::H264 && t - entered >= 500_000,
                ..low
            });
            let (m, _) = step(&mut c, t, &BUSY, mode);
            if m != mode {
                if m == FrameMode::TileCodec {
                    stalls += 1;
                } else {
                    entered = t;
                }
            }
            mode = m;
            t += FRAME_US;
        }
        assert!(stalls >= 4, "premise: it kept stalling: {stalls}");
        assert!(stalls <= 6, "{stalls} stalls in a minute");
    }
}

/// The bandwidth rule: H.264 only when the first pass
/// does not fit the estimate.
mod bandwidth_fit {
    use super::*;
    use crate::tile::first_pass::PRIOR_BYTES;

    const FRAME_US: u64 = 33_333; // 30 fps
    const CDF53: CodecState = CodecState::Cdf53 {
        passes_sent: 0,
        present_passes: 0x3FFF,
    };

    fn ctx(estimate_bps: u64) -> AdaptationContext {
        AdaptationContext {
            supports_h264: true,
            bwe_estimate_bps: estimate_bps,
            capacity_bps: estimate_bps,
            estimate_known: true,
            smoothed_rtt_us: 1_000.0,
            ..Default::default()
        }
    }

    /// `n` CDF 5/3 tiles at the prior: `n * PRIOR_BYTES[2] * 8 * 30` bit/s.
    fn tiles(n: usize) -> Vec<CodecState> {
        vec![CDF53; n]
    }

    /// The tile count whose first pass, at the prior and 30 fps, is `bps`.
    fn tiles_at_bps(bps: u64) -> Vec<CodecState> {
        tiles((bps as f64 / (PRIOR_BYTES[2] * 8.0 * 30.0)).round() as usize)
    }

    fn classifier(estimate_bps: u64) -> Classifier {
        let mut c = Classifier::new(ClassifierConfig::default());
        c.set_adaptation_context(ctx(estimate_bps));
        c.set_screen(2040, 0);
        c
    }

    /// Run frames from `from_us` for `dur_us`, returning the last decision
    /// and every transition `(time, to, reason)`.
    fn drive(
        c: &mut Classifier,
        from_us: u64,
        dur_us: u64,
        t: &[CodecState],
        prev: &mut FrameMode,
        flips: &mut Vec<(u64, FrameMode, &'static str)>,
    ) {
        let mut now = from_us;
        while now < from_us + dur_us {
            let (m, r) = c.decide_inner(now, t, *prev);
            if m != *prev {
                flips.push((now, m, r));
            }
            *prev = m;
            now += FRAME_US;
        }
    }

    #[test]
    fn a_first_pass_over_the_enter_share_enters_h264_after_the_hold() {
        // 10 Mbit/s estimate; 12.5 Mbit/s of tiles > 0.7 x 10.
        let mut c = classifier(10_000_000);
        let mut prev = FrameMode::TileCodec;
        let mut flips = Vec::new();
        drive(
            &mut c,
            0,
            2_000_000,
            &tiles_at_bps(12_500_000),
            &mut prev,
            &mut flips,
        );
        assert_eq!(flips.len(), 1, "{flips:?}");
        let (at, to, reason) = flips[0];
        assert_eq!((to, reason), (FrameMode::H264, "bandwidth_short"));
        assert!(at >= 500_000, "entered before the hold: {at}");
    }

    #[test]
    fn a_first_pass_under_the_enter_share_stays_on_tiles() {
        // 100 Mbit/s; the same 12.5 Mbit/s of tiles is 12.5 % of it.
        let mut c = classifier(100_000_000);
        let mut prev = FrameMode::TileCodec;
        let mut flips = Vec::new();
        drive(
            &mut c,
            0,
            5_000_000,
            &tiles_at_bps(12_500_000),
            &mut prev,
            &mut flips,
        );
        assert!(flips.is_empty(), "{flips:?}");
    }

    #[test]
    fn a_first_pass_under_the_exit_share_leaves_h264_after_the_hold() {
        let mut c = classifier(100_000_000);
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        drive(
            &mut c,
            0,
            3_000_000,
            &tiles_at_bps(12_500_000),
            &mut prev,
            &mut flips,
        );
        assert_eq!(flips.len(), 1, "{flips:?}");
        let (at, to, reason) = flips[0];
        assert_eq!((to, reason), (FrameMode::TileCodec, "bandwidth_fits"));
        assert!(at >= 1_000_000, "left before the hold: {at}");
    }

    #[test]
    fn between_the_shares_neither_mode_moves() {
        // 20 Mbit/s; 12.5 Mbit/s of tiles = 62 %: under enter, over exit.
        for start in [FrameMode::TileCodec, FrameMode::H264] {
            let mut c = classifier(20_000_000);
            let mut prev = start;
            let mut flips = Vec::new();
            drive(
                &mut c,
                0,
                5_000_000,
                &tiles_at_bps(12_500_000),
                &mut prev,
                &mut flips,
            );
            assert!(flips.is_empty(), "{start:?}: {flips:?}");
        }
    }

    #[test]
    fn an_unknown_estimate_holds_h264_whatever_the_demand() {
        let mut c = classifier(100_000_000);
        c.set_adaptation_context(AdaptationContext {
            estimate_known: false,
            ..ctx(100_000_000)
        });
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        drive(&mut c, 0, 5_000_000, &[], &mut prev, &mut flips);
        assert!(flips.is_empty(), "{flips:?}");
        let (m, r) = c.decide_inner(5_000_000, &[], FrameMode::H264);
        assert_eq!((m, r), (FrameMode::H264, "estimate_unknown"));
    }

    #[test]
    fn a_repaint_that_cannot_drain_in_time_keeps_a_static_screen_in_h264() {
        // A 2.65 MB repaint (a size handed in, not a prior): 7 s at
        // 3 Mbit/s, under 0.25 s at 100 Mbit/s. A static screen has no
        // demand at all.
        const REPAINT_BYTES: u64 = 2_652_000;
        let mut slow = classifier(3_000_000);
        slow.set_screen(2040, REPAINT_BYTES);
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        drive(&mut slow, 0, 5_000_000, &[], &mut prev, &mut flips);
        assert!(flips.is_empty(), "{flips:?}");

        let mut fast = classifier(100_000_000);
        fast.set_screen(2040, REPAINT_BYTES);
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        drive(&mut fast, 0, 5_000_000, &[], &mut prev, &mut flips);
        assert_eq!(flips.len(), 1, "{flips:?}");
    }

    #[test]
    fn a_repaint_frame_after_note_repaint_is_not_demand() {
        // 3 Mbit/s: a 2040-tile repaint frame alone is 2.5 Mbit over the
        // window (2040 x PRIOR_BYTES[2] x 8), over 0.7 x 3. Noted as a
        // repaint, it must not count.
        let mut c = classifier(3_000_000);
        c.note_repaint(0);
        let full = tiles(2040);
        let mut prev = FrameMode::TileCodec;
        let (m, _) = c.decide_inner(0, &full, prev);
        prev = m;
        let mut flips = Vec::new();
        drive(
            &mut c,
            FRAME_US,
            2_000_000,
            &tiles(4),
            &mut prev,
            &mut flips,
        );
        assert!(flips.is_empty(), "{flips:?}");
    }

    #[test]
    fn one_marked_repaint_frame_exempts_exactly_one_full_screen_frame() {
        let mut c = classifier(3_000_000);
        let full = tiles(2040);
        c.note_repaint_frame();
        c.decide_inner(0, &full, FrameMode::H264);
        assert_eq!(c.last_demand_bps, 0, "the marked frame is a repaint");
        c.decide_inner(FRAME_US, &full, FrameMode::H264);
        assert!(c.last_demand_bps > 0, "the next full frame is demand");
    }

    #[test]
    fn a_marked_frame_that_is_not_full_screen_still_spends_the_mark() {
        let mut c = classifier(3_000_000);
        c.note_repaint_frame();
        c.decide_inner(0, &tiles(4), FrameMode::H264);
        let small = c.last_demand_bps;
        c.decide_inner(FRAME_US, &tiles(2040), FrameMode::H264);
        assert!(
            c.last_demand_bps > small * 100,
            "the mark did not outlive its frame: {small} -> {}",
            c.last_demand_bps
        );
    }

    #[test]
    fn a_full_screen_frame_outside_the_grace_is_demand() {
        let mut c = classifier(3_000_000);
        c.note_repaint(0);
        let full = tiles(2040);
        let mut prev = FrameMode::TileCodec;
        let mut flips = Vec::new();
        // Full-screen motion starting after the 1 s grace.
        drive(&mut c, 1_100_000, 2_000_000, &full, &mut prev, &mut flips);
        assert_eq!(
            flips.first().map(|f| f.1),
            Some(FrameMode::H264),
            "{flips:?}"
        );
    }

    /// The live 2026-11-07 symptom: a LAN estimate and bursts of motion
    /// (12.5 Mbit/s of tiles for 1.5 s, quiet for 2 s). Starting in H.264 as a session
    /// does, the only transition is the start.
    #[test]
    fn intermittent_motion_on_a_lan_flips_once() {
        let mut c = classifier(150_000_000);
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        let mut t = 0;
        for _ in 0..8 {
            drive(
                &mut c,
                t,
                1_500_000,
                &tiles_at_bps(12_500_000),
                &mut prev,
                &mut flips,
            );
            t += 1_500_000;
            drive(&mut c, t, 2_000_000, &[], &mut prev, &mut flips);
            t += 2_000_000;
        }
        assert_eq!(flips.len(), 1, "{flips:?}");
        assert_eq!(flips[0].1, FrameMode::TileCodec);
    }

    #[test]
    fn sustained_full_screen_motion_on_a_slow_link_stays_in_h264() {
        let mut c = classifier(3_000_000);
        let mut prev = FrameMode::H264;
        let mut flips = Vec::new();
        drive(&mut c, 0, 10_000_000, &tiles(2040), &mut prev, &mut flips);
        assert!(flips.is_empty(), "{flips:?}");
    }

    /// An estimate stepping between 3 and 150 Mbit/s every 5 s under
    /// steady 47 Mbit/s of tile motion (under 0.4 x 150, over 0.7 x 3):
    /// one transition per step.
    #[test]
    fn a_stepping_estimate_flips_once_per_step() {
        let mut c = classifier(150_000_000);
        let mut prev = FrameMode::TileCodec;
        let mut flips = Vec::new();
        let mut t = 0;
        for step in 0..6 {
            let est = if step % 2 == 0 {
                150_000_000
            } else {
                3_000_000
            };
            c.set_adaptation_context(ctx(est));
            drive(
                &mut c,
                t,
                5_000_000,
                &tiles_at_bps(46_800_000),
                &mut prev,
                &mut flips,
            );
            t += 5_000_000;
        }
        // Steps 1..=5 each change which side of the band the demand is on.
        assert_eq!(flips.len(), 5, "{flips:?}");
    }

    #[test]
    fn calibration_moves_the_threshold() {
        // 12.5 Mbit/s of tiles at the prior is over 0.7 x 15. Calibrated to
        // a quarter of the prior per tile it is 3.1 Mbit/s: under.
        let mut c = classifier(15_000_000);
        let n = tiles_at_bps(12_500_000).len() as u64;
        let quarter = (PRIOR_BYTES[2] / 4.0).round() as u64;
        for _ in 0..400 {
            c.observe_first_pass(FirstPassKind::Cdf53, n * quarter, n as u32);
        }
        let mut prev = FrameMode::TileCodec;
        let mut flips = Vec::new();
        drive(
            &mut c,
            0,
            3_000_000,
            &tiles_at_bps(12_500_000),
            &mut prev,
            &mut flips,
        );
        assert!(flips.is_empty(), "{flips:?}");
    }

    #[test]
    fn calibration_survives_a_session_reset() {
        let mut c = classifier(15_000_000);
        for _ in 0..400 {
            c.observe_first_pass(FirstPassKind::Cdf53, 40 * 60, 40);
        }
        let learned = c.first_pass().state_bytes(CDF53);
        assert!(
            (learned - 60.0).abs() < 2.0,
            "premise: calibrated: {learned}"
        );
        c.reset();
        assert_eq!(c.first_pass().state_bytes(CDF53), learned);
    }
}

#[test]
fn the_reason_of_the_last_mode_decision_is_kept_for_readers() {
    let mut c = Classifier::new(ClassifierConfig::default());
    assert_eq!(
        c.last_decision_reason(),
        "none",
        "before any decision there is nothing to report"
    );
    let mode = c.decide_frame_mode_at(0, &[], FrameMode::TileCodec);
    assert_eq!(
        c.last_emitted_mode(),
        Some(mode),
        "premise: a decision was recorded"
    );
    let reason = c.last_decision_reason();
    assert_ne!(
        reason, "none",
        "the reason `decide_inner` returned is stored"
    );
    assert!(!reason.is_empty());
}

/// Frames of `states` at 60 fps for `span_us`, with the estimate and the
/// capacity as given; returns the mode after the last frame and every reason.
fn drive_with_capacity(
    estimate_bps: u64,
    capacity_bps: u64,
    states: &[CodecState],
    span_us: u64,
) -> (FrameMode, Vec<&'static str>) {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(AdaptationContext {
        capacity_bps,
        ..known(estimate_bps)
    });
    let mut mode = FrameMode::TileCodec;
    let mut reasons = Vec::new();
    let mut t = 0u64;
    while t <= span_us {
        let (m, r) = c.decide_inner(t, states, mode);
        mode = m;
        reasons.push(r);
        t += 16_667;
    }
    (mode, reasons)
}

/// An idle restart quartered the estimate, capacity is intact: the same
/// sustained demand (68 tiles a frame at 60 fps, about 5 Mbit/s: over
/// 0.7 x 3 Mbit/s, under 0.7 x 12 Mbit/s) enters H.264 against a 3 Mbit/s
/// capacity and stays on tiles against a 12 Mbit/s one. Mutation: read `bwe_estimate_bps` in `decide_core` and the
/// first assertion fails.
#[test]
fn a_quartered_estimate_with_capacity_intact_does_not_enter() {
    let states = cdf53_states(68);
    let (mode, reasons) = drive_with_capacity(3_000_000, 12_000_000, &states, 2_000_000);
    assert_eq!(mode, FrameMode::TileCodec, "{reasons:?}");
    assert!(!reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

#[test]
fn the_same_demand_enters_when_capacity_is_low() {
    let states = cdf53_states(68);
    let (mode, reasons) = drive_with_capacity(3_000_000, 3_000_000, &states, 2_000_000);
    assert_eq!(mode, FrameMode::H264, "{reasons:?}");
    assert!(reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

/// The guard engages below 2 Mbit/s held for 500 ms; it reads capacity, so a
/// 1.5 Mbit/s estimate over 8 Mbit/s of capacity never engages it, and the
/// same estimate with 1.5 Mbit/s of capacity does.
#[test]
fn the_headroom_guard_reads_capacity() {
    let busy = [CodecState::Solid];
    let (_, reasons) = drive_with_capacity(1_500_000, 8_000_000, &busy, 1_000_000);
    assert!(!reasons.contains(&"headroom_guard"), "{reasons:?}");
    let (mode, reasons) = drive_with_capacity(1_500_000, 1_500_000, &busy, 1_000_000);
    assert_eq!(mode, FrameMode::H264, "{reasons:?}");
    assert!(reasons.contains(&"headroom_guard"), "{reasons:?}");
}

/// Drive `changing` frames of `states` at `step_us`, then `still` empty ticks
/// at 30 Hz; every `still_every`-th call (0 = none) of the changing phase is
/// an empty tick too. Returns every reason and the final mode.
fn drive_motion(
    c: &mut Classifier,
    states: &[CodecState],
    changing: u32,
    step_us: u64,
    still_every: u32,
    still: u32,
) -> (FrameMode, Vec<&'static str>) {
    let mut mode = FrameMode::TileCodec;
    let mut reasons = Vec::new();
    let mut t = 0u64;
    for i in 0..changing {
        let frame: &[CodecState] = if still_every > 0 && i % still_every == still_every - 1 {
            &[]
        } else {
            states
        };
        let (m, r) = c.decide_inner(t, frame, mode);
        mode = m;
        reasons.push(r);
        t += step_us;
    }
    for _ in 0..still {
        let (m, r) = c.decide_inner(t, &[], mode);
        mode = m;
        reasons.push(r);
        t += 33_333;
    }
    (mode, reasons)
}

fn motion_classifier() -> Classifier {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(2_000_000));
    c
}

/// A short fade pushes the 1 s demand window over 0.70 x 2 Mbit/s at frame 30
/// and the window stays over it for about 0.6 s of still ticks, long enough to
/// complete the 500 ms enter dwell. Without the live-motion rule that enters
/// H.264 on a still screen (issue #478); with it the dwell only advances
/// while frames carry first-pass bytes.
#[test]
fn a_fade_followed_by_still_ticks_does_not_enter() {
    let mut c = motion_classifier();
    let (mode, reasons) = drive_motion(&mut c, &cdf53_states(38), 35, 16_667, 0, 45);
    assert_eq!(mode, FrameMode::TileCodec, "{reasons:?}");
    assert!(!reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

/// The same demand kept up (frames keep changing) does enter: the control
/// that shows the fade test's demand really crosses the line.
#[test]
fn sustained_motion_above_the_line_still_enters() {
    let mut c = motion_classifier();
    let (mode, reasons) = drive_motion(&mut c, &cdf53_states(38), 75, 16_667, 0, 0);
    assert_eq!(mode, FrameMode::H264, "{reasons:?}");
    assert!(reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

/// 24 fps content on a 30 Hz capture (every 5th call empty) leaves gaps of
/// one tick, well inside the 150 ms motion gap.
#[test]
fn motion_slower_than_the_capture_rate_still_enters() {
    let mut c = motion_classifier();
    let (mode, reasons) = drive_motion(&mut c, &cdf53_states(68), 60, 33_333, 5, 0);
    assert_eq!(mode, FrameMode::H264, "{reasons:?}");
    assert!(reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

/// Control for the fade test: with the gap rule off (`u64::MAX`) the same fade
/// enters H.264, so the fade's demand does cross the line and complete the
/// dwell on the still ticks, and only the motion rule keeps it on tiles.
#[test]
fn the_fade_enters_when_the_motion_gap_rule_is_off() {
    let mut c = motion_classifier();
    c.set_motion_gap_us(u64::MAX);
    let (mode, reasons) = drive_motion(&mut c, &cdf53_states(38), 35, 16_667, 0, 45);
    assert_eq!(mode, FrameMode::H264, "{reasons:?}");
    assert!(reasons.contains(&"bandwidth_short"), "{reasons:?}");
}

/// What the #478 timeline's calls produced: every mode and reason with its
/// time, and the first time the classifier was in H.264.
struct Timeline {
    reasons: Vec<(u64, &'static str)>,
    first_h264_us: Option<u64>,
    fade_end_us: u64,
}

/// Replay the issue's timeline the way the bridge calls the classifier: one
/// call per captured frame. 4 s of 30 Hz still ticks at 8.2 Mbit/s; at the
/// fade the estimate is quartered to 2.05 Mbit/s with `restart_span` set for
/// 1 s (`capacity_during` is what the capacity reads then); a 35-frame 60 fps
/// fade of 53 tiles a frame (the demand window peaks at about 2.3 Mbit/s);
/// then 1.5 s of 30 Hz still ticks. After the 1 s the estimate is back at 8.2.
fn replay_issue_478(c: &mut Classifier, capacity_during: u64) -> Timeline {
    let ctx = |estimate: u64, capacity: u64, restart_span: bool| AdaptationContext {
        capacity_bps: capacity,
        restart_span,
        ..known(estimate)
    };
    let mut mode = FrameMode::TileCodec;
    let mut tl = Timeline {
        reasons: Vec::new(),
        first_h264_us: None,
        fade_end_us: 0,
    };
    let mut call = |c: &mut Classifier, t: u64, states: &[CodecState]| {
        let (m, r) = c.decide_inner(t, states, mode);
        mode = m;
        tl.reasons.push((t, r));
        if m == FrameMode::H264 && tl.first_h264_us.is_none() {
            tl.first_h264_us = Some(t);
        }
    };
    c.set_adaptation_context(ctx(8_200_000, 8_200_000, false));
    let mut t = 0u64;
    while t < 4_000_000 {
        call(c, t, &[]);
        t += 33_333;
    }
    let fade_start = t;
    let fade = cdf53_states(53);
    let mut next_ctx_check = true;
    for i in 0..35u64 {
        let ft = fade_start + i * 16_667;
        if next_ctx_check {
            c.set_adaptation_context(ctx(2_050_000, capacity_during, true));
            next_ctx_check = false;
        }
        call(c, ft, &fade);
        t = ft + 16_667;
    }
    tl.fade_end_us = t - 16_667;
    let recover_at = fade_start + 1_000_000;
    let end = t + 1_500_000;
    let mut recovered = false;
    while t < end {
        if !recovered && t >= recover_at {
            c.set_adaptation_context(ctx(8_200_000, 8_200_000, false));
            recovered = true;
        }
        call(c, t, &[]);
        t += 33_333;
    }
    tl
}

/// Issue #478 end to end at the classifier: 4 s idle at 8.2 Mbit/s, the
/// restart quarters the estimate (capacity stays 8.2), a 0.58 s fade, still
/// ticks. It never enters H.264. Mutations: read `bwe_estimate_bps` in the
/// bandwidth rule, and switch off the live-motion rule, together make it
/// enter (see the control below).
#[test]
fn issue_478_fade_after_idle_with_slow_recovery_stays_on_tiles() {
    let mut c = Classifier::new(ClassifierConfig::default());
    let tl = replay_issue_478(&mut c, 8_200_000);
    assert_eq!(tl.first_h264_us, None, "{:?}", tl.reasons);
    assert!(
        !tl.reasons.iter().any(|(_, r)| *r == "bandwidth_short"),
        "{:?}",
        tl.reasons
    );
}

/// The same timeline with the old inputs (capacity is the quartered
/// estimate, no motion gap) enters H.264 within 0.5 s of the fade's last
/// frame: the fixture can express the bug.
#[test]
fn the_same_timeline_with_the_old_inputs_enters() {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_motion_gap_us(u64::MAX);
    let tl = replay_issue_478(&mut c, 2_050_000);
    let at = tl
        .first_h264_us
        .unwrap_or_else(|| panic!("never entered: {:?}", tl.reasons));
    assert!(
        at <= tl.fade_end_us + 500_000,
        "entered at {at}, fade ended {}",
        tl.fade_end_us
    );
    assert!(
        tl.reasons.iter().any(|(_, r)| *r == "bandwidth_short"),
        "{:?}",
        tl.reasons
    );
}

// ---- #469: a faint tile is demand, not (by itself) live motion ----------------------------

const FRAME_US_469: u64 = 16_667;

/// Runs `frames` ticks of `states` with `faint` marking every tile, from `prev`, and returns the
/// modes decided and the classifier.
fn run_faint(
    est_bps: u64,
    states: &[CodecState],
    is_faint: bool,
    frames: u32,
    start: FrameMode,
) -> (Vec<FrameMode>, Classifier) {
    let mut c = Classifier::new(ClassifierConfig::default());
    c.set_adaptation_context(known(est_bps));
    let mask = vec![is_faint; states.len()];
    let mut prev = start;
    let mut modes = Vec::new();
    for f in 0..frames {
        prev = c.decide_frame_mode_faint_at(u64::from(f) * FRAME_US_469, states, &mask, prev);
        modes.push(prev);
    }
    (modes, c)
}

/// (a) A faint load that fits the link is not live motion: `last_motion_us` is never set, where
/// the same tiles not marked faint set it.
#[test]
fn faint_only_change_that_fits_is_not_live_motion() {
    let tiles = cdf53_states(10);
    let (modes, c) = run_faint(20_000_000, &tiles, true, 60, FrameMode::TileCodec);
    assert!(modes.iter().all(|m| *m == FrameMode::TileCodec));
    assert_eq!(
        c.last_motion_us, None,
        "faint bytes that fit are not motion"
    );
    let (_, c) = run_faint(20_000_000, &tiles, false, 60, FrameMode::TileCodec);
    assert!(
        c.last_motion_us.is_some(),
        "premise: the same tiles, not faint, are motion"
    );
}

/// (b) A faint load that does not fit the link counts as demand and as motion once it exceeds the
/// enter share, so it trips `bandwidth_short`.
#[test]
fn faint_bytes_over_the_link_trip_bandwidth_short() {
    let tiles = cdf53_states(2040); // 21 Mbit a frame against 20 Mbit/s
    let (modes, c) = run_faint(20_000_000, &tiles, true, 60, FrameMode::TileCodec);
    assert_eq!(
        modes.last(),
        Some(&FrameMode::H264),
        "{:?}",
        c.last_decision_reason()
    );
    assert_eq!(c.last_decision_reason(), "bandwidth_short");
}

/// (b) In H.264, faint bytes that still exceed the exit share block `bandwidth_fits`.
#[test]
fn faint_bytes_over_the_link_block_the_exit_from_h264() {
    let tiles = cdf53_states(2040);
    let (modes, _) = run_faint(20_000_000, &tiles, true, 180, FrameMode::H264);
    assert!(
        modes.iter().all(|m| *m == FrameMode::H264),
        "left H.264 while faint tiles the link cannot carry were going out"
    );
}

/// A faint tile is a tile that goes out: it is not idle for the headroom guard.
#[test]
fn a_faint_tile_is_not_idle() {
    let tiles = cdf53_states(1);
    let (_, c) = run_faint(20_000_000, &tiles, true, 10, FrameMode::TileCodec);
    assert_eq!(c.guard.idle_since_us, None);
    let (_, c) = run_faint(20_000_000, &[], true, 10, FrameMode::TileCodec);
    assert!(
        c.guard.idle_since_us.is_some(),
        "premise: an empty frame is idle"
    );
}
