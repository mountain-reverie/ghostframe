// SPDX-License-Identifier: AGPL-3.0-or-later
//! `codec_report` — M3.5 Layer B bench binary. Drives the
//! ghostframe-e2e harness against the configured scenes and emits
//! a markdown report.
//!
//! Spec: docs/superpowers/specs/2026-06-01-m3.5-bench-publication-design.md.

mod aggregate;
mod bandwidth_matrix;
mod cli;
mod headroom_sweep;
mod loss_axis;
mod report;
mod runner;
mod shaping_matrix;

use clap::Parser;
use ghostframe_e2e::harness::process_env::{set_env, unset_env};

// The sweeps configure each scene through the process environment
// (`harness::scene` forwards it into the containers), with `set_env`/`unset_env`,
// which are `unsafe` (edition 2024) because libc's `environ` is not locked. What
// the calls rely on, and what is not proven:
// - std serialises Rust readers of the environment, and every call below runs on
//   the one task that drives the scenes, between awaited scenes.
// - The tsnet nodes' Go runtime reads its own snapshot of the environment. Its
//   one write to libc's `environ` (`envknob.Setenv` in `ghostbridge/main.go`,
//   from `gbridge_new`) runs synchronously inside `TestNode::join`, on the
//   calling thread, never during these calls.
// - NOT proven: that no Go or cgo thread calls libc `getenv` (the cgo resolver
//   is the candidate) while a call runs. Nodes of earlier scenes keep running in
//   the background (`ScenarioStack` does not abort their tasks), so "idle" is
//   not claimed. The race exists unchanged in the 2021 code, where the same
//   calls were safe-looking `std::env::set_var`; edition 2024 only makes it
//   visible.
// - If a sweep ever runs scenes concurrently, these calls must move into the
//   scene spec instead.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "codec_report=info".into()),
        )
        .init();

    let args = cli::Cli::parse();
    tracing::info!(?args, "codec_report start");

    let scenes = runner::resolve_scenes(&args.scenes, args.scene_duration);
    let mut state = aggregate::ReportState::new(&args);
    if args.headroom_sweep {
        use ghostframe_e2e::harness::{FrameMode, SceneSpec};
        // CDF53 + CAPTURE_FPS needed for PixelPerfect signal (see M3.7a note).
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            set_env("GHOSTFRAME_ENABLE_CDF53", "1");
            set_env("CAPTURE_FPS", "30");
        }
        for shape in headroom_sweep::HEADROOM_SHAPING_POINTS {
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                set_env("SHAPE_BANDWIDTH_KBPS", shape.bandwidth_kbps.to_string());
                set_env("SHAPE_DELAY_MS", shape.delay_ms.to_string());
                set_env("SHAPE_LOSS_PCT", shape.loss_pct.to_string());
            }
            for hp in headroom_sweep::HEADROOM_VALUES_BPUS {
                // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
                // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
                // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
                // runtime keeps its own copy of the environment (see `process_env`).
                unsafe {
                    set_env(
                        "GHOSTFRAME_TEST_HEADROOM_MIN_BPUS",
                        hp.value_bpus.to_string(),
                    );
                }
                let labeled_name = format!("{}/{}", hp.label, shape.label);
                let spec = SceneSpec {
                    name: Box::leak(labeled_name.clone().into_boxed_str()),
                    test_pattern_args: headroom_sweep::DEFAULT_TEST_PATTERN_ARGS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    duration: args.scene_duration,
                    initial_mode: FrameMode::TileCodec,
                };
                tracing::info!(
                    headroom_bpus = hp.value_bpus,
                    shape = shape.label,
                    "headroom-sweep run"
                );
                if let Err(e) = runner::run_one_scene(&spec, &mut state).await {
                    tracing::warn!(headroom_bpus = hp.value_bpus, shape = shape.label, error = %e, "headroom-sweep scene failed, continuing");
                }
                if let Some(summary) = state.scenes.get_mut(&labeled_name) {
                    summary.sweep_axis_label = Some(format!("{}/{}", hp.label, shape.label));
                }
                // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
                // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
                // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
                // runtime keeps its own copy of the environment (see `process_env`).
                unsafe {
                    unset_env("GHOSTFRAME_TEST_HEADROOM_MIN_BPUS");
                }
            }
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                unset_env("SHAPE_BANDWIDTH_KBPS");
                unset_env("SHAPE_DELAY_MS");
                unset_env("SHAPE_LOSS_PCT");
            }
        }
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            unset_env("GHOSTFRAME_ENABLE_CDF53");
            unset_env("CAPTURE_FPS");
        }
    } else if args.shaping_matrix {
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            set_env("GHOSTFRAME_ENABLE_CDF53", "1");
            set_env("CAPTURE_FPS", "30");
        }
        let scenes = runner::resolve_scenes(&args.scenes, args.scene_duration);
        for shape in shaping_matrix::SHAPING_POINTS {
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                set_env("SHAPE_BANDWIDTH_KBPS", shape.bandwidth_kbps.to_string());
                set_env("SHAPE_DELAY_MS", shape.delay_ms.to_string());
                set_env("SHAPE_LOSS_PCT", shape.loss_pct.to_string());
            }
            for spec in &scenes {
                let labeled_name = format!("{}/{}", shape.label, spec.name);
                let mut labeled_spec = spec.clone();
                labeled_spec.name = Box::leak(labeled_name.clone().into_boxed_str());
                tracing::info!(scene = spec.name, shape = shape.label, "shaping-matrix run");
                if let Err(e) = runner::run_one_scene(&labeled_spec, &mut state).await {
                    tracing::warn!(scene = spec.name, shape = shape.label, error = %e, "shaping-matrix scene failed, continuing");
                }
                if let Some(summary) = state.scenes.get_mut(&labeled_name) {
                    summary.sweep_axis_label = Some(format!("shape_{}", shape.label));
                }
            }
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                unset_env("SHAPE_BANDWIDTH_KBPS");
                unset_env("SHAPE_DELAY_MS");
                unset_env("SHAPE_LOSS_PCT");
            }
        }
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            unset_env("GHOSTFRAME_ENABLE_CDF53");
            unset_env("CAPTURE_FPS");
        }
    } else if args.loss_axis {
        use ghostframe_e2e::harness::{FrameMode, SceneSpec};
        // Required for CDF53 refinement (PixelPerfect column needs it).
        // The threshold ITSELF stays at production default (0.10) across
        // the sweep — we vary the inbound loss rate and observe where
        // the default threshold starts firing loss_override.
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            set_env("GHOSTFRAME_ENABLE_CDF53", "1");
            set_env("CAPTURE_FPS", "30");
        }
        // loss_override is off by default since the H.264 rework; this axis
        // exists to see where it fires, so turn it on for the sweep.
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            set_env("GHOSTFRAME_LOSS_OVERRIDE", "1");
        }
        for point in loss_axis::LOSS_VALUES {
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                set_env(
                    "GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP",
                    loss_axis::DEFAULT_BANDWIDTH_BYTES_PER_SEC.to_string(),
                );
                set_env(
                    "GHOSTFRAME_INBOUND_LOSS_PROBABILITY",
                    point.probability.to_string(),
                );
                set_env("GHOSTFRAME_INBOUND_LOSS_SEED", "42");
                set_env("GHOSTFRAME_INBOUND_LOSS_PREDICATE", "tile");
            }
            let labeled_name = format!("{}/{}", point.label, loss_axis::DEFAULT_SCENE_NAME);
            let spec = SceneSpec {
                name: Box::leak(labeled_name.clone().into_boxed_str()),
                test_pattern_args: loss_axis::DEFAULT_TEST_PATTERN_ARGS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                duration: args.scene_duration,
                initial_mode: FrameMode::TileCodec,
            };
            tracing::info!(loss = point.probability, "loss-axis run");
            if let Err(e) = runner::run_one_scene(&spec, &mut state).await {
                tracing::warn!(loss = point.probability, error = %e, "loss-axis scene failed, continuing");
            }
            if let Some(summary) = state.scenes.get_mut(&labeled_name) {
                summary.sweep_axis_label = Some(point.label.to_string());
            }
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                unset_env("GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP");
                unset_env("GHOSTFRAME_INBOUND_LOSS_PROBABILITY");
                unset_env("GHOSTFRAME_INBOUND_LOSS_SEED");
                unset_env("GHOSTFRAME_INBOUND_LOSS_PREDICATE");
            }
        }
        // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
        // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
        // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
        // runtime keeps its own copy of the environment (see `process_env`).
        unsafe {
            unset_env("GHOSTFRAME_LOSS_OVERRIDE");
            unset_env("GHOSTFRAME_ENABLE_CDF53");
            unset_env("CAPTURE_FPS");
        }
    } else if args.bandwidth_matrix {
        for point in bandwidth_matrix::BANDWIDTH_POINTS {
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                set_env(
                    "GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP",
                    point.bytes_per_sec.to_string(),
                );
            }
            if point.loss_probability > 0.0 {
                // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
                // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
                // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
                // runtime keeps its own copy of the environment (see `process_env`).
                unsafe {
                    set_env(
                        "GHOSTFRAME_INBOUND_LOSS_PROBABILITY",
                        point.loss_probability.to_string(),
                    );
                    set_env("GHOSTFRAME_INBOUND_LOSS_SEED", "42");
                    set_env("GHOSTFRAME_INBOUND_LOSS_PREDICATE", "tile");
                }
            }
            for spec in &scenes {
                let labeled_name = format!("{}/{}", point.label, spec.name);
                tracing::info!(
                    scene = %spec.name, bw = point.label,
                    loss = point.loss_probability,
                    "running scene under bandwidth + loss"
                );
                let mut labeled_spec = spec.clone();
                // SAFETY: SceneSpec.name is &'static str. To label with a
                // dynamic prefix we leak the formatted string — it's a
                // bench binary, lives until process exit.
                labeled_spec.name = Box::leak(labeled_name.clone().into_boxed_str());
                runner::run_one_scene(&labeled_spec, &mut state).await?;
            }
            // SAFETY: codec_report is the only thing running in its process, and it sets the scene's variables on its own task, between
            // the awaited scenes, before the next scene is brought up: no scene is running and the only in-process reader of
            // these variables (`scene.rs`, which forwards them into the containers) runs on this same task. The Go tsnet
            // runtime keeps its own copy of the environment (see `process_env`).
            unsafe {
                unset_env("GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP");
                unset_env("GHOSTFRAME_INBOUND_LOSS_PROBABILITY");
                unset_env("GHOSTFRAME_INBOUND_LOSS_SEED");
                unset_env("GHOSTFRAME_INBOUND_LOSS_PREDICATE");
            }
        }
    } else {
        for spec in &scenes {
            tracing::info!(name = %spec.name, "running scene");
            runner::run_one_scene(spec, &mut state).await?;
        }
    }

    let criterion_data = report::load_criterion(&args.reuse_criterion_json).ok();
    if let Some(parent) = args.output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out_file = std::fs::File::create(&args.output)?;
    report::write(&mut out_file, &state, criterion_data.as_ref())?;
    tracing::info!(out = ?args.output, "report written");
    Ok(())
}
