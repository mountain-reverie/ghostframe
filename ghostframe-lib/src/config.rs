// SPDX-License-Identifier: AGPL-3.0-or-later
//! Library configuration, parsed once at the executable boundary.
//!
//! `ghostframe-lib` must never read `std::env` outside this file. Environment
//! variables are process-global while `cargo test` runs tests as threads in one
//! process, so call-time reads made tests race each other (~2 failures per 6
//! full-suite runs before this refactor). Threading configuration through
//! constructors makes that class of bug structurally impossible.
//!
//! Variable names and parsing are frozen: the e2e suite drives the
//! containerised daemon through these exact names.
//!
//! ## Adding a variable
//!
//! 1. Add a field to the relevant `*Config` struct (or a new one), with a
//!    doc comment naming its environment variable and accepted range.
//! 2. Parse it in that config's `from_lookup` (or `from_env`, for configs
//!    that have not yet been converted).
//! 3. Thread it through the constructor of whatever it configures.
//! 4. Never read `std::env` at the consumption site — that reintroduces the
//!    process-global race this module exists to remove.

use crate::tile::FrameMode;

/// Tuning knobs for the frame-mode classifier. All `None`/default means the
/// compiled-in value: every field is an override of a constant that stays the
/// default, and an unset or out-of-range variable changes nothing.
///
/// These are parsed in every build, under unprefixed names, and have no
/// feature gate: they are operator knobs (a bench-tuned constant is wrong on
/// other hardware). The `GHOSTFRAME_TEST_*` names are still accepted as
/// aliases, because the e2e and bench crates set them; the new name wins when
/// both are present.
///
/// Every field is **wired**: `Classifier::new` consumes them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClassifierConfig {
    /// Pins the frame mode. Fed by `GHOSTFRAME_FORCE_FRAME_MODE`
    /// (`h264` | `tile`; alias `GHOSTFRAME_TEST_FORCE_FRAME_MODE`), or by
    /// `GHOSTFRAME_FORCE_TILECODEC=1|true` as a high-level alias for
    /// `TileCodec`.
    pub force_frame_mode: Option<FrameMode>,
    /// Overrides `ENTER_SHARE`: enter H.264 when the first-pass demand stays
    /// above this share of the estimate. `GHOSTFRAME_MODE_ENTER_SHARE`,
    /// `(0.0, 1.0]`.
    pub enter_share: Option<f32>,
    /// Overrides `EXIT_SHARE`. `GHOSTFRAME_MODE_EXIT_SHARE`, `(0.0, 1.0]`,
    /// and below the enter share (see `from_lookup`).
    pub exit_share: Option<f32>,
    /// Overrides `MOTION_GAP_US`, in milliseconds: how long after the last
    /// frame with first-pass bytes the screen still counts as live motion for
    /// entering H.264. `GHOSTFRAME_MODE_MOTION_GAP_MS`, `0..=1000`; out of
    /// range or unparsable is ignored with one warning.
    pub motion_gap_ms: Option<u32>,
    /// Overrides the headroom guard's enter threshold (the exit threshold
    /// keeps its 3:2 ratio to it), in bytes per microsecond of the
    /// path capacity (`capacity_bps` from the capacity tracker; `0.25` =
    /// 2 Mbit/s). Fed by
    /// `GHOSTFRAME_HEADROOM_MIN_BPUS` (alias
    /// `GHOSTFRAME_TEST_HEADROOM_MIN_BPUS`); accepts any value `> 0.0`.
    pub headroom_min_bpus: Option<f32>,
    /// Overrides `LOSS_OVERRIDE_THRESHOLD`. Fed by
    /// `GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD` (alias
    /// `GHOSTFRAME_TEST_LOSS_OVERRIDE_THRESHOLD`); accepts `(0.0, 1.0]`.
    pub loss_override_threshold: Option<f32>,
    /// Whether `loss_override` is evaluated at all. **Off by default**: one
    /// lost fragment kills an H.264 frame, so "H.264 rides through loss
    /// better" is not what the transport does any more. Fed by
    /// `GHOSTFRAME_LOSS_OVERRIDE=1|true|yes|on` (any case; alias
    /// `GHOSTFRAME_TEST_LOSS_OVERRIDE`).
    pub loss_override_enabled: bool,
}

/// First variable of `names` that `get` can see. Used for env-name aliases:
/// the preferred name goes first, so it wins when both are set.
/// A boolean switch: `1`/`true`/`yes`/`on` (any case) is on; `0`/`false`/`no`/
/// `off`/empty or unset is off; anything else is off too, with one warning per
/// process so a typo does not silently look like a deliberate "off".
fn parse_switch(name: &str, value: Option<String>) -> bool {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(v) = value else { return false };
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "" | "0" | "false" | "no" | "off" => false,
        other => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    "{name}={other:?} is not a recognised switch value (1/true/yes/on or \
                     0/false/no/off); treating it as off"
                );
            }
            false
        }
    }
}

fn get_first(get: &impl Fn(&str) -> Option<String>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| get(n))
}

fn positive_f32(raw: Option<String>) -> Option<f32> {
    raw.and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn share(raw: Option<String>) -> Option<f32> {
    raw.and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
}

fn motion_gap_ms(raw: Option<String>) -> Option<u32> {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let raw = raw?;
    let parsed = raw.trim().parse::<u32>().ok().filter(|v| *v <= 1000);
    if parsed.is_none() {
        WARNED.call_once(|| {
            tracing::warn!(
                target: "ghostframe::config",
                "GHOSTFRAME_MODE_MOTION_GAP_MS={raw:?} is not an integer in 0..=1000; ignoring it"
            );
        });
    }
    parsed
}

impl ClassifierConfig {
    /// Parse from an arbitrary lookup. `from_env` is this with a real
    /// environment lookup; tests use a map so they never touch process-global
    /// state. Keeping the parsing here means the crate reads the process
    /// environment in exactly one place.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let enter = share(get("GHOSTFRAME_MODE_ENTER_SHARE"));
        let exit = share(get("GHOSTFRAME_MODE_EXIT_SHARE"));
        let enter_eff = enter.map_or(crate::tile::classifier::ENTER_SHARE, f64::from);
        let exit_eff = exit.map_or(crate::tile::classifier::EXIT_SHARE, f64::from);
        let (enter_share, exit_share) = if exit_eff < enter_eff {
            (enter, exit)
        } else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    target: "ghostframe::config",
                    "GHOSTFRAME_MODE_EXIT_SHARE ({exit_eff}) must be below \
                     GHOSTFRAME_MODE_ENTER_SHARE ({enter_eff}); ignoring both"
                );
            });
            (None, None)
        };
        Self {
            enter_share,
            exit_share,
            motion_gap_ms: motion_gap_ms(get("GHOSTFRAME_MODE_MOTION_GAP_MS")),
            loss_override_threshold: get_first(
                &get,
                &[
                    "GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD",
                    "GHOSTFRAME_TEST_LOSS_OVERRIDE_THRESHOLD",
                ],
            )
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|v| *v > 0.0 && *v <= 1.0),
            loss_override_enabled: parse_switch(
                "GHOSTFRAME_LOSS_OVERRIDE",
                get_first(
                    &get,
                    &["GHOSTFRAME_LOSS_OVERRIDE", "GHOSTFRAME_TEST_LOSS_OVERRIDE"],
                ),
            ),
            headroom_min_bpus: positive_f32(get_first(
                &get,
                &[
                    "GHOSTFRAME_HEADROOM_MIN_BPUS",
                    "GHOSTFRAME_TEST_HEADROOM_MIN_BPUS",
                ],
            )),
            // `GHOSTFRAME_FORCE_TILECODEC=1`/`true` is a high-level alias
            // for `GHOSTFRAME_FORCE_FRAME_MODE=tile`. Used by the
            // `e2e_lossless_golden_png` test to bypass the H.264 forced-
            // start at session entry so the cdf53 first-paint burst gets
            // exercised (H.264 has its own retransmission and recovery and renders
            // fully even under wire loss, masking tile-codec regressions).
            force_frame_mode: get("GHOSTFRAME_FORCE_TILECODEC")
                .filter(|s| s == "1" || s == "true")
                .map(|_| FrameMode::TileCodec)
                .or_else(|| {
                    get_first(
                        &get,
                        &[
                            "GHOSTFRAME_FORCE_FRAME_MODE",
                            "GHOSTFRAME_TEST_FORCE_FRAME_MODE",
                        ],
                    )
                    .and_then(|s| match s.as_str() {
                        "h264" | "H264" => Some(FrameMode::H264),
                        "tile" | "TileCodec" | "tilecodec" => Some(FrameMode::TileCodec),
                        _ => None,
                    })
                }),
        }
    }

    /// Parse environment variables into a classifier configuration.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// Transport-layer knobs: fault injection, pacing overrides.
///
/// Deliberately not `Clone`: `outbound_loss`/`inbound_loss` carry a
/// `LossInjector`, whose PRNG state a clone would duplicate rather than
/// fork, producing bit-identical "independent" loss sequences. See
/// `LossInjector`'s doc comment.
#[derive(Debug, Default)]
pub struct TransportConfig {
    // `loss_injection` is itself a `#[cfg(any(test, feature =
    // "test-loss-injection"))]` module (`transport/mod.rs:17`), so these two
    // fields carry the same gate — the type does not exist otherwise. This
    // mirrors `IoBridge`'s own fields at `io_bridge.rs:388,397`. Unit tests are
    // unaffected: `any(test, ..)` means the fields exist under `cargo test`.
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub outbound_loss: Option<crate::transport::loss_injection::LossInjector>,
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub inbound_loss: Option<crate::transport::loss_injection::LossInjector>,
    /// Rate in bytes/sec. Deliberately a plain `u64` rather than a
    /// `BandwidthCap` (also a gated module): the config carries data, and
    /// `IoBridge` constructs the gated type from it. That keeps this field
    /// ungated.
    pub outbound_bandwidth_cap_bps: Option<u64>,
    /// `(frame_seq, tile_index)` at which to inject an out-of-range PalRLE
    /// index, from `GHOSTFRAME_INJECT_OOB_PALRLE`.
    pub oob_inject_at: Option<(u32, u32)>,
    /// From `GHOSTFRAME_SKIP_PALETTE_SESSION_RESET=1|true`. See
    /// `IoBridge::maybe_fire_session_reset`'s doc comment.
    pub skip_palette_session_reset: bool,
    /// From `GHOSTFRAME_SESSION_START_BUCKET_EMPTY=1|true`: start the
    /// session-start token bucket with no tokens instead of the full burst.
    /// E2E only. The test that reads the 0x6705 close code on the page needs
    /// a refused start, and draining the normal bucket by reloading is
    /// unreliable: a round takes at least the page's own load time, which on
    /// a loaded runner is about the 2 s a token takes to come back, so the
    /// bucket never empties (issue #525). Starting empty makes the first
    /// start after the exempt first-ever session deterministically refused.
    ///
    /// Gated like `outbound_loss`: this is an admission fault, not a tuning
    /// knob, so in a build without `test-loss-injection` the field does not
    /// exist and an embedding caller cannot select an empty bucket.
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub session_start_bucket_empty: bool,
    /// Overrides `sample_all_path_stats`'s `bytes_per_us`. From
    /// `GHOSTFRAME_TEST_FORCE_BYTES_PER_US`; accepts any value `> 0.0`.
    pub test_force_bytes_per_us: Option<f32>,
    /// The model controller's settings, from `GHOSTFRAME_CC_*`.
    pub model: ModelSettings,
    /// Which H.264 encoder backends may open, from `GHOSTFRAME_H264_BACKEND`
    /// (`auto` | `vaapi` | `openh264`). `auto` is the default; any other value
    /// warns and means `auto`.
    pub h264_backend: H264BackendChoice,
    /// The CDF 5/3 GPU encode variant, from `GHOSTFRAME_CDF53_RLE` (`auto` | `wg`).
    pub cdf53_rle: Cdf53RleChoice,
    /// The openh264 library to load, from `GHOSTFRAME_H264_OPENH264_LIB`: an
    /// absolute path. `None` (the default) tries the system sonames. openh264
    /// is neither shipped nor linked.
    pub openh264_lib: Option<std::path::PathBuf>,
    /// The VA-API render node libva-direct opens, from
    /// `GHOSTFRAME_VAAPI_DEVICE` (wrong default on multi-GPU hosts). `None`
    /// when unset or blank: `/dev/dri/renderD128`. Threaded to the encoder in
    /// `StreamConfig::device`; read once, when the config is built.
    pub vaapi_device: Option<std::sync::Arc<str>>,
    /// The capture rate the H.264 encoder is fed at (frames per second), set
    /// by the server from its own configuration; 0 means unknown and is read
    /// as `H264_DEFAULT_FPS`. The encoder's per-frame budget is the rate
    /// divided by it.
    pub capture_fps: u32,
    /// The reliable emitter's retransmission-timer knob. Copied into each
    /// `ReliableTileEmitter` at construction, so two emitters in one process
    /// can differ.
    pub emitter: EmitterConfig,
}

/// The FEC v2 mode. The daemon always runs [`FecMode::Adaptive`]; there is no
/// switch. `Off` and `Fixed` exist only for tests and the browserless harness
/// (the control arm and the fixed-parameter scenes), and are compiled out of a
/// release daemon. The mode is fixed for the process; the parameters in force
/// at a moment are the bridge's `fec_live`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FecMode {
    /// No block machinery: every bundle is PLAIN. Test and harness control arm.
    #[cfg(any(test, feature = "browserless-harness"))]
    Off,
    /// The block machinery with these parameters for the whole process. Test
    /// and harness only.
    #[cfg(any(test, feature = "browserless-harness"))]
    Fixed(FecBlockParams),
    /// The block machinery with parameters chosen at run time; none are live
    /// (every bundle PLAIN) until the controller sets some.
    #[default]
    Adaptive,
}

impl FecMode {
    /// The parameters live from the first bundle: the fixed parameters for `Fixed`, none
    /// for `Off` and `Adaptive`.
    pub fn initial_live(self) -> Option<FecBlockParams> {
        match self {
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::Fixed(p) => Some(p),
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::Off => None,
            Self::Adaptive => None,
        }
    }

    /// The block table, ACK hooks and repair service run.
    pub fn machinery(self) -> bool {
        match self {
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::Off => false,
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::Fixed(_) => true,
            Self::Adaptive => true,
        }
    }
}

#[cfg(any(test, feature = "browserless-harness"))]
impl From<Option<FecBlockParams>> for FecMode {
    fn from(p: Option<FecBlockParams>) -> Self {
        p.map_or(Self::Off, Self::Fixed)
    }
}

/// Fixed `(k_max, T, r)` FEC block parameters (test and harness only):
/// a block closes at `k_max` source symbols, at `t_ms` after its first
/// source, or at Empty, and carries `r` repair symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecBlockParams {
    /// Source symbols per block at most. Valid in `1..=255 - r`.
    pub k_max: u8,
    /// Block duration in milliseconds. Valid in `1..=50` (`T_MS_MAX`): the block advertises its
    /// span, and the client's first window follows it.
    pub t_ms: u8,
    /// Repair symbols per block. Valid in `1..=32`.
    pub r: u8,
}

impl FecBlockParams {
    /// The longest `t_ms` a block may use. The advertised span table tops out
    /// at 66 ms and a block advertises `t_ms` plus the queue allowance, so 50 is
    /// the last value that still fits (asserted below). The adaptive ladder
    /// caps lower (`adapt_size::T_MAX_MS`, 20): this range serves the split of
    /// a frame into interleaved blocks, not the narrow and wide notches.
    pub(crate) const T_MS_MAX: u8 = 50;
}

const _: () = assert!(
    FecBlockParams::T_MS_MAX as u128 + crate::transport::admission::QUEUE_TARGET.as_millis() <= 66
);

/// Which H.264 encoder backends the daemon may open
/// (`GHOSTFRAME_H264_BACKEND`). Choosing one that excludes openh264 is the
/// off switch Cisco's patent-grant conditions ask for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum H264BackendChoice {
    /// libva-direct when the machine has it, then openh264.
    #[default]
    Auto,
    /// libva-direct only.
    Vaapi,
    /// openh264 only.
    Openh264,
}

impl H264BackendChoice {
    /// An unset variable is `auto`; an unrecognised value is ignored with a
    /// warning.
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") | Some("auto") => Self::Auto,
            Some("vaapi") => Self::Vaapi,
            Some("openh264") => Self::Openh264,
            Some(other) => {
                tracing::warn!(
                    target: "ghostframe::config",
                    value = %other,
                    "GHOSTFRAME_H264_BACKEND is not auto|vaapi|openh264: using auto"
                );
                Self::Auto
            }
        }
    }
}

/// Which CDF 5/3 GPU encode variant the daemon may use
/// (`GHOSTFRAME_CDF53_RLE`). `auto` takes the subgroup variant where the
/// device supports it and it passes its start-up self-test, else the
/// workgroup-memory one; `wg` forces the latter (A/B runs, and exercising it
/// on hardware that would pick the subgroup one).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cdf53RleChoice {
    #[default]
    Auto,
    Workgroup,
}

impl Cdf53RleChoice {
    /// An unset variable is `auto`; an unrecognised value is ignored with a
    /// warning.
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") | Some("auto") => Self::Auto,
            Some("wg") => Self::Workgroup,
            Some(other) => {
                tracing::warn!(
                    target: "ghostframe::config",
                    value = %other,
                    "GHOSTFRAME_CDF53_RLE is not auto|wg: using auto"
                );
                Self::Auto
            }
        }
    }
}

/// `GHOSTFRAME_H264_OPENH264_LIB`: an absolute path, else ignored with a
/// warning (a relative one would be searched for by the loader).
fn openh264_lib_from_lookup(get: &impl Fn(&str) -> Option<String>) -> Option<std::path::PathBuf> {
    let raw = get("GHOSTFRAME_H264_OPENH264_LIB")?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let p = std::path::PathBuf::from(raw);
    if !p.is_absolute() {
        tracing::warn!(
            target: "ghostframe::config",
            value = %raw,
            "GHOSTFRAME_H264_OPENH264_LIB is not an absolute path: using the system library"
        );
        return None;
    }
    Some(p)
}

/// The capture rate assumed when the server has not said (it is the server's
/// default, `DEFAULT_CAPTURE_FPS`).
pub(crate) const H264_DEFAULT_FPS: u32 = 30;

/// Settings of the model controller: the window gain and the idle-restart
/// policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelSettings {
    /// `G`: the window is `G x R_w x (min_rtt + max_ack_delay)`. A BDP bound,
    /// not a rate limiter (admission paces). `GHOSTFRAME_CC_GAIN`.
    pub gain: f64,
    /// `G` from the first send after an idle until the first feedback that
    /// follows it. `GHOSTFRAME_CC_RESTART_GAIN`.
    pub restart_gain: f64,
    /// A gap in sending this long is an idle: the next send is a restart.
    /// `GHOSTFRAME_CC_IDLE_AFTER_MS`.
    pub idle_after: std::time::Duration,
    /// How long the last validated rate is held through an idle. Past it the
    /// restart resumes at `restart_fraction x` the held rate.
    /// `GHOSTFRAME_CC_T_HOLD_MS`.
    pub t_hold: std::time::Duration,
    /// The share of the held rate a restart past `t_hold` resumes at (never
    /// under the start rate). `GHOSTFRAME_CC_RESTART_FRACTION`.
    pub restart_fraction: f64,
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            gain: 2.0,
            restart_gain: 1.0,
            idle_after: std::time::Duration::from_millis(250),
            t_hold: std::time::Duration::from_secs(2),
            restart_fraction: 0.25,
        }
    }
}

impl ModelSettings {
    /// Unparseable or out-of-range values keep the default: a gain under 1
    /// would make the window smaller than the rate it carries.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let d = Self::default();
        let f = |k: &str, lo: f64, hi: f64, dflt: f64| {
            get(k)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && (lo..=hi).contains(v))
                .unwrap_or(dflt)
        };
        // Millisecond settings are bounded like the others: an idle shorter
        // than a frame interval would make every pass a restart, and a hold
        // shorter than the idle that starts it would make every idle cold.
        let ms = |k: &str, lo: u64, hi: u64, dflt: std::time::Duration| {
            get(k)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|v| (lo..=hi).contains(v))
                .map_or(dflt, std::time::Duration::from_millis)
        };
        let mut out = Self {
            gain: f("GHOSTFRAME_CC_GAIN", 1.0, 64.0, d.gain),
            restart_gain: f("GHOSTFRAME_CC_RESTART_GAIN", 1.0, 64.0, d.restart_gain),
            idle_after: ms("GHOSTFRAME_CC_IDLE_AFTER_MS", 100, 60_000, d.idle_after),
            t_hold: ms("GHOSTFRAME_CC_T_HOLD_MS", 100, 3_600_000, d.t_hold),
            restart_fraction: f(
                "GHOSTFRAME_CC_RESTART_FRACTION",
                0.01,
                1.0,
                d.restart_fraction,
            ),
        };
        if out.t_hold < out.idle_after {
            out.idle_after = d.idle_after;
            out.t_hold = d.t_hold;
        }
        out
    }
}

impl TransportConfig {
    /// Parse from an arbitrary lookup. `from_env` is this with a real
    /// environment lookup; tests use a map so they never touch process-global
    /// state. Keeping the parsing here means the crate reads the process
    /// environment in exactly one place.
    ///
    /// The `#[cfg(any(test, feature = "test-loss-injection"))]` sits on the
    /// individual field initialisers below rather than on the function: the
    /// two `LossInjector` fields (whose type only exists under the feature)
    /// and the others that are gated at their read sites in `io_bridge`, mirroring
    /// the shape of `IoBridge`'s own struct literal.
    // Every read of `get` below is behind the test-loss-injection cfg, so a
    // build without it (the client crates) leaves the parameter unused.
    #[cfg_attr(
        not(any(test, feature = "test-loss-injection")),
        allow(
            unused_variables,
            reason = "only the test-loss-injection build reads it"
        )
    )]
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            #[cfg(any(test, feature = "test-loss-injection"))]
            outbound_loss: loss_injector_from_lookup("OUTBOUND", &get),
            #[cfg(any(test, feature = "test-loss-injection"))]
            inbound_loss: loss_injector_from_lookup("INBOUND", &get),
            outbound_bandwidth_cap_bps: test_knob(|| {
                get("GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP")
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|v| *v != 0)
            }),
            oob_inject_at: test_knob(|| oob_inject_at_from_lookup(&get)),
            skip_palette_session_reset: test_flag(|| {
                matches!(
                    get("GHOSTFRAME_SKIP_PALETTE_SESSION_RESET").as_deref(),
                    Some("1") | Some("true")
                )
            }),
            #[cfg(any(test, feature = "test-loss-injection"))]
            session_start_bucket_empty: test_flag(|| {
                matches!(
                    get("GHOSTFRAME_SESSION_START_BUCKET_EMPTY").as_deref(),
                    Some("1") | Some("true")
                )
            }),
            test_force_bytes_per_us: test_knob(|| {
                get("GHOSTFRAME_TEST_FORCE_BYTES_PER_US")
                    .and_then(|s| s.parse::<f32>().ok())
                    .filter(|v| *v > 0.0)
            }),
            model: ModelSettings::from_lookup(&get),
            h264_backend: H264BackendChoice::parse(get("GHOSTFRAME_H264_BACKEND").as_deref()),
            cdf53_rle: Cdf53RleChoice::parse(get("GHOSTFRAME_CDF53_RLE").as_deref()),
            openh264_lib: openh264_lib_from_lookup(&get),
            vaapi_device: vaapi_device_from_lookup(&get).map(std::sync::Arc::from),
            capture_fps: 0,
            emitter: EmitterConfig::from_lookup(&get),
        }
    }

    /// The frame rate the H.264 encoder is opened for.
    pub fn h264_fps(&self) -> u32 {
        if self.capture_fps == 0 {
            H264_DEFAULT_FPS
        } else {
            self.capture_fps
        }
    }

    /// Parse environment variables into a transport configuration. Reads the
    /// real environment in every build — see `from_lookup`'s doc comment.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// Build a `LossInjector` for one direction (`"OUTBOUND"` or `"INBOUND"`)
/// from a lookup. Returns `None` if the relevant probability is `0` or the
/// env var isn't set. Recognized env vars (`<DIR>` is `OUTBOUND`/`INBOUND`):
/// - `GHOSTFRAME_<DIR>_LOSS_PROBABILITY` — f32 in `[0.0, 1.0]`, default `0.0`
/// - `GHOSTFRAME_<DIR>_LOSS_PREDICATE` — one of `all` / `tile` / `ack` /
///   `palrle_bundled` / `palrle_thin`, default `all`. `tile`, `palrle_bundled`
///   and `palrle_thin` match the server's TILE records, so they act on
///   `OUTBOUND` only; `ack` matches the client's ACK, so it acts on `INBOUND`
///   only. In the other direction each drops nothing.
/// - `GHOSTFRAME_<DIR>_LOSS_SEED` — u64, default `0`.
#[cfg(any(test, feature = "test-loss-injection"))]
fn loss_injector_from_lookup(
    direction: &str,
    get: &impl Fn(&str) -> Option<String>,
) -> Option<crate::transport::loss_injection::LossInjector> {
    let prob_var = format!("GHOSTFRAME_{direction}_LOSS_PROBABILITY");
    let pred_var = format!("GHOSTFRAME_{direction}_LOSS_PREDICATE");
    let seed_var = format!("GHOSTFRAME_{direction}_LOSS_SEED");

    let prob: f32 = get(&prob_var).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    if prob <= 0.0 {
        return None;
    }

    // Predicate: function pointer that classifies an outbound record, or an
    // inbound datagram. Selected by the *_LOSS_PREDICATE env var. The two
    // directions carry different things: a TILE record's first byte is its
    // kind (0x01), and so is the ACK's message type, so the tile predicates
    // are outbound-only and `ack` is inbound-only (the other direction never
    // carries what they name, so they drop nothing there).
    fn predicate_all(_: &[u8]) -> bool {
        true
    }
    fn predicate_none(_: &[u8]) -> bool {
        false
    }
    fn predicate_tile(dg: &[u8]) -> bool {
        dg.first().copied() == Some(ghostframe_protocol::record::RECORD_KIND_TILE)
    }
    fn predicate_ack(dg: &[u8]) -> bool {
        dg.first().copied() == Some(ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE)
    }
    // PalRle tile records: kind TILE, codec PalRle, payload byte 0 has the
    // bundle flag set (0x01).
    fn palrle_bundle_flag(dg: &[u8]) -> Option<bool> {
        let (codec, payload) = ghostframe_protocol::record::peek_tile(dg)?;
        let flags = *payload.first()?;
        (codec == crate::transport::protocol::Codec::PalRle as u8).then_some(flags & 0x01 != 0)
    }
    fn predicate_palrle_bundled(dg: &[u8]) -> bool {
        palrle_bundle_flag(dg) == Some(true)
    }
    // Inverse: PalRle tile datagrams without the bundle flag.
    fn predicate_palrle_thin(dg: &[u8]) -> bool {
        palrle_bundle_flag(dg) == Some(false)
    }

    let outbound = direction == "OUTBOUND";
    let predicate: crate::transport::loss_injection::DropPredicate = match get(&pred_var).as_deref()
    {
        Some("tile") if outbound => predicate_tile,
        Some("palrle_bundled") if outbound => predicate_palrle_bundled,
        Some("palrle_thin") if outbound => predicate_palrle_thin,
        Some("ack") if !outbound => predicate_ack,
        Some("tile" | "ack" | "palrle_bundled" | "palrle_thin") => predicate_none,
        _ => predicate_all,
    };
    let seed: u64 = get(&seed_var).and_then(|s| s.parse().ok()).unwrap_or(0);

    tracing::info!(
        direction,
        prob,
        "test-loss-injection: installed LossInjector"
    );
    Some(crate::transport::loss_injection::LossInjector::new(
        prob, predicate, seed,
    ))
}

/// Parse `GHOSTFRAME_INJECT_OOB_PALRLE` as `"x,y"` (two u32 separated by a
/// comma). Returns `None` when the env var is unset or unparseable. The
/// resulting coordinate is stored on `IoBridge` and consumed (set to `None`)
/// the first time the matching tile is encoded.
fn oob_inject_at_from_lookup(get: &impl Fn(&str) -> Option<String>) -> Option<(u32, u32)> {
    let raw = get("GHOSTFRAME_INJECT_OOB_PALRLE")?;
    let mut parts = raw.split(',');
    let x = parts.next()?.parse::<u32>().ok()?;
    let y = parts.next()?.parse::<u32>().ok()?;
    Some((x, y))
}

/// Parse `GHOSTFRAME_CDF53_DIFF_TILE` as `"x,y"` (two u32 separated by a
/// comma, whitespace around each number trimmed). Returns `None` when the
/// env var is unset or unparseable. Mirrors the former inline parsing at
/// `io_bridge.rs:3215-3218`.
fn cdf53_diff_tile_from_lookup(get: &impl Fn(&str) -> Option<String>) -> Option<(u32, u32)> {
    let spec = get("GHOSTFRAME_CDF53_DIFF_TILE")?;
    let (sx, sy) = spec.split_once(',')?;
    let x = sx.trim().parse::<u32>().ok()?;
    let y = sy.trim().parse::<u32>().ok()?;
    Some((x, y))
}

/// Diagnostic logging and one-shot dumps.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticsConfig {
    /// From `GHOSTFRAME_DIAGNOSE_TILES=1|true`.
    pub diagnose_tiles: bool,
    /// From `GHOSTFRAME_DIAGNOSE_GPU_PIPELINE=1|true`.
    pub diagnose_gpu_pipeline: bool,
    /// From `GHOSTFRAME_DIAGNOSE_COLOR_HIST=1|true`.
    pub diagnose_color_hist: bool,
    /// Path for the one-shot raw-BGRA frame dump, from `GHOSTFRAME_DUMP_FRAME`.
    /// Consumed once via `IoBridge::take_dump_frame_path`, which `Option::take`s
    /// it — this replaces the former read-then-`remove_var` one-shot pattern.
    pub dump_frame_path: Option<String>,
    /// Tile coordinates for the GPU-vs-CPU CDF53 diff diagnostic, from
    /// `GHOSTFRAME_CDF53_DIFF_TILE="x,y"`. Only consumed under the
    /// `cdf53-diag` feature.
    pub cdf53_diff_tile: Option<(u32, u32)>,
    /// From `GHOSTFRAME_CDF53_DUMP_PENDING`; presence, not value, is the
    /// signal (`.is_ok()` semantics). Only
    /// consumed under the `cdf53-diag` feature.
    pub cdf53_dump_pending: bool,
    /// From `GHOSTFRAME_RTO_PROBE=1`: one line per loss-path retransmission
    /// (`retx`, with its cause), per ledger verdict (`lost_ws`, with its rule),
    /// per acknowledgement (`ack`) and per late acknowledgement (`late_ack`),
    /// for offline histogramming. The variable keeps its name from the
    /// per-pass RTO timer.
    pub rto_probe: bool,
    /// From `GHOSTFRAME_ACK_ORDER_PROBE=1`: log the `wire_seq` of every
    /// acknowledgement entry in arrival order (target `ghostframe::ackorder`).
    /// Replaying an RFC 9002 packet-threshold rule against that order says
    /// whether ordering-based loss inference is usable on a path: the rule
    /// declares a transmission lost once 3 later ones are acknowledged, so it
    /// is only safe where reordering stays shallow in sequence-number terms.
    pub ack_order_probe: bool,
    /// From `GHOSTFRAME_NO_RTO=1`: disable the loss path's and the probe
    /// timeout's retransmissions, leaving the cache and NACK path untouched,
    /// so a test can attribute a repair to one mechanism.
    ///
    /// Test builds only: a release daemon must not let its environment turn
    /// off loss recovery, so the field does not exist there.
    #[cfg(any(test, feature = "test-loss-injection"))]
    pub no_rto: bool,
}

impl DiagnosticsConfig {
    /// Parse from an arbitrary lookup. Unlike `ClassifierConfig` /
    /// `TransportConfig`, this is **not** gated behind `cfg(any(test,
    /// feature = "test-loss-injection"))`: the diagnostics it reads are compiled and read
    /// unconditionally in every build (`diagnose_tiles`, `diagnose_gpu_pipeline`,
    /// `diagnose_color_histogram`), because they are live production toggles
    /// (an operator can flip them on a running deployment), not test-only knobs. Gating this function the same way
    /// as the other two configs would silently stop honouring these
    /// variables in production — so it doesn't.
    ///
    /// `dump_frame_path` (`GHOSTFRAME_DUMP_FRAME`) parses only under
    /// `cfg(any(test, feature = "test-loss-injection"))`: it writes raw screen
    /// contents to a path the environment names, which a release daemon must
    /// never do. `cdf53_diff_tile` / `cdf53_dump_pending` only parse under
    /// the `cdf53-diag` feature, mirroring the `#[cfg]` that
    /// gates their `io_bridge.rs` call sites; a build without the feature
    /// leaves them at `Default`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            diagnose_tiles: matches!(
                get("GHOSTFRAME_DIAGNOSE_TILES").as_deref(),
                Some("1") | Some("true")
            ),
            diagnose_gpu_pipeline: matches!(
                get("GHOSTFRAME_DIAGNOSE_GPU_PIPELINE").as_deref(),
                Some("1") | Some("true")
            ),
            diagnose_color_hist: matches!(
                get("GHOSTFRAME_DIAGNOSE_COLOR_HIST").as_deref(),
                Some("1") | Some("true")
            ),
            // Writes screen contents to a caller-chosen path: test builds only.
            dump_frame_path: test_knob(|| get("GHOSTFRAME_DUMP_FRAME")),
            cdf53_diff_tile: diag_knob(|| cdf53_diff_tile_from_lookup(&get)),
            cdf53_dump_pending: diag_flag(|| get("GHOSTFRAME_CDF53_DUMP_PENDING").is_some()),
            rto_probe: get("GHOSTFRAME_RTO_PROBE").is_some_and(|v| v == "1"),
            ack_order_probe: get("GHOSTFRAME_ACK_ORDER_PROBE").is_some_and(|v| v == "1"),
            #[cfg(any(test, feature = "test-loss-injection"))]
            no_rto: get("GHOSTFRAME_NO_RTO").is_some_and(|v| v == "1"),
        }
    }

    /// Parse environment variables into a diagnostics configuration. Reads
    /// the real environment in every build — see `from_lookup`'s doc comment.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// Who, besides this node's owner, may connect. From
/// `GHOSTFRAME_ALLOWED_USERS`, a comma-separated list of tailnet login names
/// (`alice@example.com`) and ACL tags (`tag:ops`).
///
/// The list only ever ADDS: the user who owns this node is always admitted
/// (see `transport::peer_auth`), and an empty or unset list means "the owner
/// only". There is deliberately no value that admits everyone.
///
/// **Wired.** `IoBridge::new` builds the `AccessPolicy` from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessConfig {
    /// Login names, matched exactly (case-sensitive) against the peer
    /// node's owning user. Never consulted for a tagged peer.
    pub allowed_logins: Vec<String>,
    /// ACL tags, each including its `tag:` prefix, matched exactly.
    pub allowed_tags: Vec<String>,
    /// Entries that were not valid and were dropped. Kept so startup can
    /// name them: a typo here silently locks a user out otherwise.
    pub rejected: Vec<String>,
    /// `GHOSTFRAME_WEB_ORIGINS`: extra browser origins whose pages may open a
    /// session, beyond this node's own `https://<FQDN>` (see
    /// `transport::origin`). Validated where the policy is built, which
    /// reports the malformed ones.
    pub web_origins: Vec<String>,
    /// `GHOSTFRAME_ACCESS_RECHECK_SECS` (default 60): how often a connected
    /// session's peer is checked against the access rule again, and closed
    /// if it no longer passes. Whole seconds in
    /// `MIN_RECHECK_SECS..=MAX_RECHECK_SECS`. Zero, non-numeric or
    /// out-of-range values are a startup error ([`ConfigError`]), never a
    /// silent fallback: the operator asked for something, and quietly running
    /// with another interval is not what they asked for.
    pub recheck_interval: std::time::Duration,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            allowed_logins: Vec::new(),
            allowed_tags: Vec::new(),
            rejected: Vec::new(),
            web_origins: Vec::new(),
            recheck_interval: crate::transport::peer_auth::DEFAULT_RECHECK_INTERVAL,
        }
    }
}

/// A setting that is present but unusable. Startup is refused with it: the
/// process must not run with a configuration other than the one requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub variable: &'static str,
    pub value: String,
    pub expected: &'static str,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid {}={:?}: expected {}",
            self.variable, self.value, self.expected
        )
    }
}

impl std::error::Error for ConfigError {}

impl AccessConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        use crate::transport::peer_auth::{MAX_RECHECK_SECS, MIN_RECHECK_SECS};
        let mut cfg = Self::default();
        if let Some(raw) = get("GHOSTFRAME_WEB_ORIGINS") {
            cfg.web_origins = raw
                .split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(raw) = get("GHOSTFRAME_ACCESS_RECHECK_SECS") {
            match raw.trim().parse::<u64>() {
                Ok(n) if (MIN_RECHECK_SECS..=MAX_RECHECK_SECS).contains(&n) => {
                    cfg.recheck_interval = std::time::Duration::from_secs(n);
                }
                _ => {
                    return Err(ConfigError {
                        variable: "GHOSTFRAME_ACCESS_RECHECK_SECS",
                        value: raw,
                        expected: "whole seconds from 1 to 86400",
                    });
                }
            }
        }
        let Some(raw) = get("GHOSTFRAME_ALLOWED_USERS") else {
            return Ok(cfg);
        };
        for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let well_formed = !entry.chars().any(|c| c.is_whitespace() || c.is_control());
            match entry.strip_prefix("tag:") {
                Some(name) if well_formed && !name.is_empty() => {
                    cfg.allowed_tags.push(entry.to_owned());
                }
                None if well_formed => cfg.allowed_logins.push(entry.to_owned()),
                _ => cfg.rejected.push(entry.to_owned()),
            }
        }
        Ok(cfg)
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// Not `Clone`: `transport` carries `TransportConfig`, which is not `Clone`
/// (see its doc comment).
#[derive(Debug, Default)]
pub struct LibConfig {
    pub classifier: ClassifierConfig,
    pub transport: TransportConfig,
    /// The legacy per-process diagnostic logging/dump toggles parsed from the
    /// environment (`GHOSTFRAME_DIAGNOSE_*`, `GHOSTFRAME_RTO_PROBE`, ...).
    pub diagnostics_config: DiagnosticsConfig,
    /// The process-local diagnostics runtime gate. Never read from the
    /// environment: the executable creates it and attaches it here.
    pub diagnostics: Option<ghostframe_diagnostics::Diagnostics>,
    pub access: AccessConfig,
}

impl LibConfig {
    /// Parse all three sub-configs from the real environment. Intended for
    /// use at the executable boundary only (e.g. `GhostframeServer::new`'s
    /// callers) — everything downstream of that should take a `LibConfig`
    /// by value rather than calling this again.
    ///
    /// Fails on a setting that is present but unusable (see [`ConfigError`]);
    /// the caller refuses to start.
    pub fn from_env() -> Result<Self, ConfigError> {
        Ok(Self {
            classifier: ClassifierConfig::from_env(),
            transport: TransportConfig::from_env(),
            diagnostics_config: DiagnosticsConfig::from_env(),
            diagnostics: None,
            access: AccessConfig::from_env()?,
        })
    }
}

// ── Transport knobs read here, not at the consumption site ───────────────
//
// These live here for the reason this module exists: `cargo test` runs
// tests as threads in one process, so a call-time `env::var` is a
// process-global read that races other tests. CI enforces it -- grep for
// `env::var` outside this file fails the build.

/// Reliable-emitter retransmission-timer knob: the backoff ceiling.
///
/// The deadline itself is measured, not configured: an RFC 9002 probe timeout
/// from the departure-based RTT estimator (`pto::pto_for_attempt_with`). The
/// `ACK_DEADLINE_FLOOR/COLD_START/CEILING` constants and their environment
/// overrides went with the p95 x 2 formula they bounded. The default is the
/// compiled-in constant in `transport/reliable_emitter/pto.rs`, so an unset
/// environment changes nothing.
///
/// Each `ReliableTileEmitter` holds its own copy, taken at construction from
/// `TransportConfig::emitter`; `pto::pto_for_attempt_with` takes it explicitly.
///
/// There is deliberately no cache-capacity field: `RetransmitCache` is
/// unbounded by design (an un-ACKed tile-pass is never dropped) and has no
/// capacity at all, so a knob for one would read from the environment and
/// change nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmitterConfig {
    /// `GHOSTFRAME_RTO_BACKOFF_MAX_MS` (default 5000). Any value `> 0`.
    pub rto_backoff_max: std::time::Duration,
}

impl Default for EmitterConfig {
    fn default() -> Self {
        use crate::transport::reliable_emitter::pto;
        Self {
            rto_backoff_max: pto::RTO_BACKOFF_MAX,
        }
    }
}

impl EmitterConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let ms = |name: &str, default: std::time::Duration| {
            get(name)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .map(std::time::Duration::from_millis)
                .unwrap_or(default)
        };
        let d = Self::default();
        Self {
            rto_backoff_max: ms("GHOSTFRAME_RTO_BACKOFF_MAX_MS", d.rto_backoff_max),
        }
    }
}

/// `GHOSTFRAME_VAAPI_DEVICE`, `None` when unset or blank (see
/// [`TransportConfig::vaapi_device`]).
fn vaapi_device_from_lookup(get: &impl Fn(&str) -> Option<String>) -> Option<String> {
    get("GHOSTFRAME_VAAPI_DEVICE").filter(|s| !s.trim().is_empty())
}

/// Size of quinn's datagram send buffer, in bytes.
///
/// 16 MiB by default. `GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES` overrides it so
/// the buffer-size sweeps in `browserless_blocked_path` can be repeated
/// without a rebuild. A zero or unparseable value falls back to the default:
/// a zero-byte buffer rejects every datagram, which presents as total packet
/// loss rather than as a bad config value.
///
/// Deliberately **not** cached: the tests below set the variable and expect
/// the next call to observe it.
///
/// The override exists only under `cfg(any(test, feature =
/// "test-loss-injection"))`; a release daemon always uses the default.
pub fn datagram_send_buffer_bytes() -> usize {
    const DEFAULT: usize = 16 * 1024 * 1024;
    #[cfg(any(test, feature = "test-loss-injection"))]
    fn override_bytes() -> Option<usize> {
        std::env::var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| *v > 0)
    }
    #[cfg(not(any(test, feature = "test-loss-injection")))]
    fn override_bytes() -> Option<usize> {
        None
    }
    override_bytes().unwrap_or(DEFAULT)
}

/// A test knob's value: what `read` parses in a build with the test knobs
/// (`test-loss-injection`, or unit tests), `None` in a daemon, whose knobs are
/// compiled out and whose `read` is never run. One place for the build switch
/// instead of a `cfg` and a `cfg(not)` arm per field.
#[cfg(any(test, feature = "test-loss-injection"))]
fn test_knob<T>(read: impl FnOnce() -> Option<T>) -> Option<T> {
    read()
}

#[cfg(not(any(test, feature = "test-loss-injection")))]
fn test_knob<T>(_read: impl FnOnce() -> Option<T>) -> Option<T> {
    None
}

/// [`test_knob`] for a switch: `false` in a daemon.
#[cfg(any(test, feature = "test-loss-injection"))]
fn test_flag(read: impl FnOnce() -> bool) -> bool {
    read()
}

#[cfg(not(any(test, feature = "test-loss-injection")))]
fn test_flag(_read: impl FnOnce() -> bool) -> bool {
    false
}

/// [`test_knob`] for the `cdf53-diag` feature's knobs.
#[cfg(feature = "cdf53-diag")]
fn diag_knob<T>(read: impl FnOnce() -> Option<T>) -> Option<T> {
    read()
}

#[cfg(not(feature = "cdf53-diag"))]
fn diag_knob<T>(_read: impl FnOnce() -> Option<T>) -> Option<T> {
    None
}

/// [`diag_knob`] for a switch.
#[cfg(feature = "cdf53-diag")]
fn diag_flag(read: impl FnOnce() -> bool) -> bool {
    read()
}

#[cfg(not(feature = "cdf53-diag"))]
fn diag_flag(_read: impl FnOnce() -> bool) -> bool {
    false
}

/// Whether this build of `ghostframe-lib` was compiled with its test knobs
/// (`test-loss-injection`). Lets `ghostframe-server`, which has no features
/// of its own, gate its dump env vars on the same switch.
pub fn test_knobs_compiled() -> bool {
    cfg!(feature = "test-loss-injection")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises the three tests below that read the *real* process
    /// environment.
    ///
    /// `cargo test` runs tests as threads in one process, so `set_var` /
    /// `remove_var` mutate state shared by all of them. Every other test in
    /// this file parses via `from_lookup` with a fixture and needs no lock;
    /// only the thin `from_env` wrappers touch the environment, and they would
    /// clobber each other without this.
    ///
    /// This used to live in `crate::test_env` and guard twenty tests across
    /// three modules. Threading `LibConfig` through constructors removed the
    /// need for all but these three, so it moved here with them.
    /// Poisoning is ignored: a panic in one of these must not cascade into
    /// spurious failures in the others and obscure the real cause.
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn defaults_are_production_inert() {
        let cfg = LibConfig::default();
        assert!(cfg.classifier.force_frame_mode.is_none());
        assert!(cfg.classifier.headroom_min_bpus.is_none());
        assert!(cfg.classifier.loss_override_threshold.is_none());
        assert!(cfg.transport.outbound_loss.is_none());
        assert!(cfg.transport.inbound_loss.is_none());
        assert!(cfg.transport.outbound_bandwidth_cap_bps.is_none());
        assert!(cfg.transport.oob_inject_at.is_none());
        assert!(!cfg.transport.skip_palette_session_reset);
        assert!(!cfg.transport.session_start_bucket_empty);
        assert!(cfg.transport.test_force_bytes_per_us.is_none());
        assert!(cfg.diagnostics.is_none());
        assert!(!cfg.diagnostics_config.diagnose_tiles);
        assert!(!cfg.diagnostics_config.diagnose_gpu_pipeline);
        assert!(!cfg.diagnostics_config.diagnose_color_hist);
        assert!(cfg.diagnostics_config.dump_frame_path.is_none());
        assert!(cfg.diagnostics_config.cdf53_diff_tile.is_none());
        assert!(!cfg.diagnostics_config.cdf53_dump_pending);
    }

    /// Build a lookup closure over a small fixture, the way `from_env` builds
    /// one over the real environment. Tests use this instead of mutating
    /// process env, so they need no shared-environment-lock guard and cannot
    /// race other tests' `std::env::set_var` calls.
    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    // -----------------------------------------------------------------
    // AccessConfig (GHOSTFRAME_ALLOWED_USERS)
    // -----------------------------------------------------------------

    #[test]
    fn web_origins_split_and_trim() {
        assert!(
            AccessConfig::from_lookup(lookup(&[]))
                .unwrap()
                .web_origins
                .is_empty()
        );
        let c = AccessConfig::from_lookup(lookup(&[(
            "GHOSTFRAME_WEB_ORIGINS",
            " https://a.example , ,https://127.0.0.1:* ",
        )]))
        .unwrap();
        assert_eq!(c.web_origins, ["https://a.example", "https://127.0.0.1:*"]);
        assert!(c.allowed_logins.is_empty());
    }

    #[test]
    fn allowed_users_unset_means_owner_only() {
        assert_eq!(
            AccessConfig::from_lookup(lookup(&[])).unwrap(),
            AccessConfig::default()
        );
        assert_eq!(
            AccessConfig::from_lookup(lookup(&[("GHOSTFRAME_ALLOWED_USERS", " , ,")])).unwrap(),
            AccessConfig::default()
        );
    }

    #[test]
    fn recheck_interval_defaults_to_sixty_seconds() {
        let c = AccessConfig::from_lookup(lookup(&[])).unwrap();
        assert_eq!(c.recheck_interval, std::time::Duration::from_secs(60));
    }

    #[test]
    fn recheck_interval_is_configurable() {
        let c = AccessConfig::from_lookup(lookup(&[("GHOSTFRAME_ACCESS_RECHECK_SECS", " 15 ")]))
            .unwrap();
        assert_eq!(c.recheck_interval, std::time::Duration::from_secs(15));
        assert!(c.rejected.is_empty());
    }

    // A bad value refuses startup, naming the variable and the value; it
    // neither switches re-checking off (0 would mean "never" or "spin") nor
    // quietly runs with a default the operator did not ask for.
    #[test]
    fn recheck_interval_rejects_nonsense_at_startup() {
        for bad in [
            "0",
            "-5",
            "abc",
            "",
            "1.5",
            "5m",
            "60s",
            "86401",
            "99999999999999999999",
        ] {
            let e = AccessConfig::from_lookup(lookup(&[("GHOSTFRAME_ACCESS_RECHECK_SECS", bad)]))
                .expect_err(bad);
            assert_eq!(e.variable, "GHOSTFRAME_ACCESS_RECHECK_SECS");
            assert_eq!(e.value, bad);
            let shown = e.to_string();
            assert!(shown.contains("GHOSTFRAME_ACCESS_RECHECK_SECS"), "{shown}");
            assert!(shown.contains(&format!("{bad:?}")), "{shown}");
        }
    }

    #[test]
    fn recheck_interval_bounds_are_accepted() {
        for (v, secs) in [("1", 1), ("86400", 86400)] {
            let c = AccessConfig::from_lookup(lookup(&[("GHOSTFRAME_ACCESS_RECHECK_SECS", v)]))
                .unwrap();
            assert_eq!(c.recheck_interval, std::time::Duration::from_secs(secs));
        }
    }

    #[test]
    fn allowed_users_splits_logins_from_tags() {
        let c = AccessConfig::from_lookup(lookup(&[(
            "GHOSTFRAME_ALLOWED_USERS",
            "alice@example.com, tag:ops ,bob@github",
        )]))
        .unwrap();
        assert_eq!(c.allowed_logins, vec!["alice@example.com", "bob@github"]);
        assert_eq!(c.allowed_tags, vec!["tag:ops"]);
        assert!(c.rejected.is_empty());
    }

    #[test]
    fn allowed_users_rejects_malformed_entries_by_name() {
        let c = AccessConfig::from_lookup(lookup(&[(
            "GHOSTFRAME_ALLOWED_USERS",
            "tag:,al ice@example.com,ok@example.com,tag:a b",
        )]))
        .unwrap();
        assert_eq!(c.allowed_logins, vec!["ok@example.com"]);
        assert!(c.allowed_tags.is_empty());
        assert_eq!(c.rejected, vec!["tag:", "al ice@example.com", "tag:a b"]);
    }

    // There is no spelling that admits everyone: `*` is just a login name
    // no user has.
    #[test]
    fn allowed_users_has_no_wildcard() {
        let c =
            AccessConfig::from_lookup(lookup(&[("GHOSTFRAME_ALLOWED_USERS", "*,tag:*")])).unwrap();
        assert_eq!(c.allowed_logins, vec!["*"]);
        assert_eq!(c.allowed_tags, vec!["tag:*"]);
    }

    // -----------------------------------------------------------------
    // Un-gated classifier overrides, EmitterConfig
    // -----------------------------------------------------------------

    #[test]
    fn classifier_config_accepts_new_names_and_old_aliases() {
        let c = ClassifierConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_HEADROOM_MIN_BPUS", "0.5"),
            ("GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD", "0.2"),
            ("GHOSTFRAME_FORCE_FRAME_MODE", "h264"),
        ]));
        assert_eq!(c.headroom_min_bpus, Some(0.5));
        assert_eq!(c.loss_override_threshold, Some(0.2));
        assert_eq!(c.force_frame_mode, Some(FrameMode::H264));

        // The names the e2e and bench crates still set.
        let c = ClassifierConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_TEST_HEADROOM_MIN_BPUS", "0.05"),
            ("GHOSTFRAME_TEST_LOSS_OVERRIDE_THRESHOLD", "0.5"),
            ("GHOSTFRAME_TEST_FORCE_FRAME_MODE", "tile"),
        ]));
        assert_eq!(c.headroom_min_bpus, Some(0.05));
        assert_eq!(c.loss_override_threshold, Some(0.5));
        assert_eq!(c.force_frame_mode, Some(FrameMode::TileCodec));

        // New name wins when both are set.
        let c = ClassifierConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_TEST_HEADROOM_MIN_BPUS", "1"),
            ("GHOSTFRAME_HEADROOM_MIN_BPUS", "2"),
        ]));
        assert_eq!(c.headroom_min_bpus, Some(2.0));
    }

    #[test]
    fn motion_gap_ms_parses_and_rejects_out_of_range() {
        let get = |v: &str| {
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_MODE_MOTION_GAP_MS", v)]))
                .motion_gap_ms
        };
        assert_eq!(get("200"), Some(200));
        assert_eq!(get("0"), Some(0));
        assert_eq!(get("1000"), Some(1000));
        for bad in ["1001", "5000", "-1", "x", ""] {
            assert_eq!(get(bad), None, "{bad}");
        }
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[])).motion_gap_ms,
            None
        );
    }

    #[test]
    fn mode_shares_parse_and_an_inverted_pair_is_ignored() {
        let c = ClassifierConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_MODE_ENTER_SHARE", "0.8"),
            ("GHOSTFRAME_MODE_EXIT_SHARE", "0.3"),
        ]));
        assert_eq!((c.enter_share, c.exit_share), (Some(0.8), Some(0.3)));

        // Exit at or above enter would flap: both are dropped.
        let c = ClassifierConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_MODE_ENTER_SHARE", "0.5"),
            ("GHOSTFRAME_MODE_EXIT_SHARE", "0.5"),
        ]));
        assert_eq!((c.enter_share, c.exit_share), (None, None));

        // One alone is checked against the other's default.
        let c = ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_MODE_EXIT_SHARE", "0.9")]));
        assert_eq!((c.enter_share, c.exit_share), (None, None));

        for bad in ["0", "-0.1", "1.5", "nan", "x"] {
            let c = ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_MODE_ENTER_SHARE", bad)]));
            assert_eq!(c.enter_share, None, "{bad}");
        }
    }

    /// The probes and `NO_RTO` are fields of `DiagnosticsConfig`, and the
    /// backoff ceiling of `TransportConfig`, parsed from the lookup like the
    /// rest: no process-global cache behind them.
    #[test]
    fn the_probes_and_the_emitter_knob_are_config_fields() {
        let off = DiagnosticsConfig::from_lookup(lookup(&[]));
        assert!(!off.rto_probe && !off.ack_order_probe && !off.no_rto);
        let on = DiagnosticsConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_RTO_PROBE", "1"),
            ("GHOSTFRAME_ACK_ORDER_PROBE", "1"),
            ("GHOSTFRAME_NO_RTO", "1"),
        ]));
        assert!(on.rto_probe && on.ack_order_probe && on.no_rto);
        // Only the exact value `1` turns a probe on, as before.
        let wrong = DiagnosticsConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_RTO_PROBE", "true"),
            ("GHOSTFRAME_NO_RTO", "0"),
        ]));
        assert!(!wrong.rto_probe && !wrong.no_rto);

        let t = TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_RTO_BACKOFF_MAX_MS", "1234")]));
        assert_eq!(
            t.emitter.rto_backoff_max,
            std::time::Duration::from_millis(1234)
        );
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[])).emitter,
            EmitterConfig::default()
        );
    }

    #[test]
    fn emitter_config_default_is_the_old_constants() {
        use std::time::Duration;
        let d = EmitterConfig::default();
        assert_eq!(d.rto_backoff_max, Duration::from_secs(5));
        assert_eq!(EmitterConfig::from_lookup(lookup(&[])), d);
    }

    #[test]
    fn emitter_config_parses_ms_and_rejects_nonsense() {
        use std::time::Duration;
        let c = EmitterConfig::from_lookup(lookup(&[("GHOSTFRAME_RTO_BACKOFF_MAX_MS", "10000")]));
        assert_eq!(c.rto_backoff_max, Duration::from_secs(10));
        for bad in ["0", "abc", "-5"] {
            let c = EmitterConfig::from_lookup(lookup(&[("GHOSTFRAME_RTO_BACKOFF_MAX_MS", bad)]));
            assert_eq!(c, EmitterConfig::default(), "{bad:?} ignored");
        }
    }

    #[test]
    fn vaapi_device_override_ignores_blank() {
        assert_eq!(vaapi_device_from_lookup(&lookup(&[])), None);
        assert_eq!(
            vaapi_device_from_lookup(&lookup(&[("GHOSTFRAME_VAAPI_DEVICE", "  ")])),
            None
        );
        assert_eq!(
            vaapi_device_from_lookup(&lookup(&[(
                "GHOSTFRAME_VAAPI_DEVICE",
                "/dev/dri/renderD129"
            )])),
            Some("/dev/dri/renderD129".to_string())
        );
    }

    #[test]
    fn classifier_config_parses_force_frame_mode() {
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_FORCE_FRAME_MODE", "h264")]))
                .force_frame_mode,
            Some(FrameMode::H264)
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_FORCE_FRAME_MODE", "tile")]))
                .force_frame_mode,
            Some(FrameMode::TileCodec)
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[])).force_frame_mode,
            None
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_FORCE_FRAME_MODE", "bogus")]))
                .force_frame_mode,
            None,
            "an unrecognised value must be ignored, not guessed at"
        );
    }

    #[test]
    fn force_tilecodec_is_an_alias_for_tile_mode() {
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_FORCE_TILECODEC", "1")]))
                .force_frame_mode,
            Some(FrameMode::TileCodec)
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_FORCE_TILECODEC", "true")]))
                .force_frame_mode,
            Some(FrameMode::TileCodec)
        );
        // Any other value is ignored, not an error.
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_FORCE_TILECODEC", "0")]))
                .force_frame_mode,
            None
        );
    }

    #[test]
    fn classifier_config_filters_out_of_range_values() {
        // loss_override_threshold accepts (0.0, 1.0]; bias and headroom accept > 0.0
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[(
                "GHOSTFRAME_TEST_LOSS_OVERRIDE_THRESHOLD",
                "1.5"
            )]))
            .loss_override_threshold,
            None
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[(
                "GHOSTFRAME_TEST_LOSS_OVERRIDE_THRESHOLD",
                "0.5"
            )]))
            .loss_override_threshold,
            Some(0.5)
        );
        assert_eq!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_HEADROOM_MIN_BPUS", "-1")]))
                .headroom_min_bpus,
            None
        );
    }

    /// `loss_override` is off unless `GHOSTFRAME_LOSS_OVERRIDE` says `1` or
    /// `true`; a threshold alone does not turn it on.
    #[test]
    fn loss_override_is_disabled_by_default_and_enabled_by_its_variable() {
        assert!(!ClassifierConfig::from_lookup(lookup(&[])).loss_override_enabled);
        assert!(
            !ClassifierConfig::from_lookup(lookup(&[(
                "GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD",
                "0.2"
            )]))
            .loss_override_enabled
        );
        for v in ["1", "true", "TRUE", "Yes", "on", " ON "] {
            assert!(
                ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_LOSS_OVERRIDE", v)]))
                    .loss_override_enabled,
                "{v}"
            );
        }
        assert!(
            ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_LOSS_OVERRIDE", "1")]))
                .loss_override_enabled
        );
        for v in ["0", "false", "no", "off", "", "enable"] {
            assert!(
                !ClassifierConfig::from_lookup(lookup(&[("GHOSTFRAME_LOSS_OVERRIDE", v)]))
                    .loss_override_enabled,
                "{v}"
            );
        }
    }

    /// `from_env` is a thin wrapper around `from_lookup` over the real
    /// environment; this is its only coverage for `ClassifierConfig`. It and
    /// its `TransportConfig` / `DiagnosticsConfig` counterparts further down
    /// are the only tests in this module that touch process-global state.
    #[test]
    fn from_env_reads_the_real_environment() {
        let _env = lock_env();
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::set_var("GHOSTFRAME_TEST_FORCE_FRAME_MODE", "h264") };
        assert_eq!(
            ClassifierConfig::from_env().force_frame_mode,
            Some(FrameMode::H264)
        );
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_TEST_FORCE_FRAME_MODE") };

        assert!(!ClassifierConfig::from_env().loss_override_enabled);
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::set_var("GHOSTFRAME_LOSS_OVERRIDE", "1") };
        assert!(ClassifierConfig::from_env().loss_override_enabled);
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_LOSS_OVERRIDE") };
    }

    // -----------------------------------------------------------------
    // TransportConfig
    // -----------------------------------------------------------------
    //
    // Formerly `IoBridge::loss_injector_from_env` / `oob_injector_from_env` /
    // `skip_palette_session_reset_from_env` and their tests (including the
    // three PalRLE bundled/thin predicate-selection tests) in
    // `transport::io_bridge`'s test module (moved here with the code they
    // test; `lock_env()` guards dropped since `from_lookup` never touches
    // process env).
    //
    const CODEC_BYTE_OFFSET: usize = 1;
    const PAYLOAD_START_OFFSET: usize = ghostframe_protocol::record::TILE_RECORD_HEADER_LEN;
    const PALRLE_MIN_WIRE_LEN: usize = PAYLOAD_START_OFFSET + 1;

    #[test]
    fn transport_config_parses_loss_probability_and_predicate() {
        let cfg = TransportConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "0.5"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "tile"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "42"),
        ]));
        let mut inj = cfg.outbound_loss.expect("probability > 0 must yield Some");
        // TILE record first byte (kind 0x01) → predicate matches → may drop.
        let tile_dg = [0x01u8, 0, 0, 1];
        // A FRAME_INFO record (kind 0x03) → predicate doesn't match → never drops.
        let ack_dg = [0x03u8, 0, 0, 0];
        assert!(!inj.should_drop(&ack_dg), "tile predicate filters it out");
        // Tile path may or may not drop on a given call; just exercise it.
        let _ = inj.should_drop(&tile_dg);
        // inbound_loss must be untouched by OUTBOUND-only fixture entries.
        assert!(cfg.inbound_loss.is_none());
    }

    /// A TILE record and an ACK both start with 0x01, so the predicates name a
    /// direction: an inbound `tile` predicate must not drop the client's ACKs
    /// (it used to: it matched the same byte `ack` does), and an outbound
    /// `ack` drops no record.
    #[test]
    fn loss_predicates_are_per_direction() {
        let ack = [
            ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE,
            0,
            0,
            0,
        ];
        let tile = ghostframe_protocol::record::TileRecord {
            codec: crate::transport::protocol::Codec::PalRle,
            repaint: false,
            pass: 0,
            frame_seq: 1,
            tile_x: 0,
            tile_y: 0,
            generation: 0,
            payload: &[0x01, 0],
        }
        .encode();
        let injector = |dir: &str, pred: &str| {
            let d = dir.to_string();
            loss_injector_from_lookup(dir, &move |k: &str| match k {
                k if k == format!("GHOSTFRAME_{d}_LOSS_PROBABILITY") => Some("1.0".into()),
                k if k == format!("GHOSTFRAME_{d}_LOSS_PREDICATE") => Some(pred.into()),
                _ => None,
            })
            .expect("probability 1.0")
        };
        // Probability 1.0: a match is always dropped, so a miss is the predicate's.
        let mut inbound_tile = injector("INBOUND", "tile");
        assert!(
            !inbound_tile.should_drop(&ack),
            "inbound `tile` dropped an ACK"
        );
        assert!(!inbound_tile.should_drop(&tile));
        let mut inbound_ack = injector("INBOUND", "ack");
        assert!(
            inbound_ack.should_drop(&ack),
            "inbound `ack` must drop ACKs"
        );
        let mut outbound_tile = injector("OUTBOUND", "tile");
        assert!(outbound_tile.should_drop(&tile));
        assert!(!outbound_tile.should_drop(&[0x03, 0, 0, 0]));
        let mut outbound_ack = injector("OUTBOUND", "ack");
        assert!(
            !outbound_ack.should_drop(&tile),
            "outbound `ack` dropped a TILE record"
        );
        assert!(injector("OUTBOUND", "palrle_bundled").should_drop(&tile));
        assert!(!injector("OUTBOUND", "palrle_thin").should_drop(&tile));
        assert!(!injector("INBOUND", "palrle_bundled").should_drop(&tile));
    }

    #[test]
    fn transport_config_loss_injector_none_when_unset() {
        assert!(
            TransportConfig::from_lookup(lookup(&[]))
                .inbound_loss
                .is_none()
        );
    }

    #[test]
    fn transport_config_parses_oob_inject_at() {
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_INJECT_OOB_PALRLE", "5,7")]))
                .oob_inject_at,
            Some((5u32, 7u32))
        );
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[])).oob_inject_at,
            None
        );
    }

    #[test]
    fn transport_config_parses_skip_palette_session_reset() {
        assert!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_SKIP_PALETTE_SESSION_RESET", "1")]))
                .skip_palette_session_reset,
            "env=1 must yield true"
        );
        assert!(
            !TransportConfig::from_lookup(lookup(&[])).skip_palette_session_reset,
            "unset must yield false"
        );
    }

    #[test]
    fn transport_config_parses_session_start_bucket_empty() {
        assert!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_SESSION_START_BUCKET_EMPTY", "1")]))
                .session_start_bucket_empty,
            "env=1 must yield true"
        );
        assert!(
            !TransportConfig::from_lookup(lookup(&[])).session_start_bucket_empty,
            "unset must yield false"
        );
    }

    #[test]
    fn model_settings_default_to_the_design_and_reject_nonsense() {
        let d = ModelSettings::default();
        assert_eq!(ModelSettings::from_lookup(lookup(&[])), d);
        assert_eq!(
            (d.gain, d.restart_gain, d.restart_fraction),
            (2.0, 1.0, 0.25)
        );
        assert_eq!(d.t_hold, std::time::Duration::from_secs(2));
        let s = ModelSettings::from_lookup(lookup(&[
            ("GHOSTFRAME_CC_GAIN", "8"),
            ("GHOSTFRAME_CC_RESTART_GAIN", "2"),
            ("GHOSTFRAME_CC_T_HOLD_MS", "60000"),
            ("GHOSTFRAME_CC_RESTART_FRACTION", "1"),
        ]));
        assert_eq!(
            (s.gain, s.restart_gain, s.restart_fraction),
            (8.0, 2.0, 1.0)
        );
        assert_eq!(s.t_hold, std::time::Duration::from_secs(60));
        // A gain under 1, a NaN and a zero fraction keep the default.
        let bad = ModelSettings::from_lookup(lookup(&[
            ("GHOSTFRAME_CC_GAIN", "0.5"),
            ("GHOSTFRAME_CC_RESTART_GAIN", "nan"),
            ("GHOSTFRAME_CC_RESTART_FRACTION", "0"),
        ]));
        assert_eq!(bad, d);
        // An idle of 0 ms, or a hold shorter than the idle, falls back.
        let zero = ModelSettings::from_lookup(lookup(&[("GHOSTFRAME_CC_IDLE_AFTER_MS", "0")]));
        assert_eq!(zero.idle_after, d.idle_after);
        let short = ModelSettings::from_lookup(lookup(&[
            ("GHOSTFRAME_CC_IDLE_AFTER_MS", "5000"),
            ("GHOSTFRAME_CC_T_HOLD_MS", "1000"),
        ]));
        assert_eq!((short.idle_after, short.t_hold), (d.idle_after, d.t_hold));
    }

    #[test]
    fn the_cdf53_rle_choice() {
        let cfg = |v: &[(&str, &str)]| TransportConfig::from_lookup(lookup(v));
        let choice = |v: &str| cfg(&[("GHOSTFRAME_CDF53_RLE", v)]).cdf53_rle;
        assert_eq!(cfg(&[]).cdf53_rle, Cdf53RleChoice::Auto);
        assert_eq!(TransportConfig::default().cdf53_rle, Cdf53RleChoice::Auto);
        assert_eq!(choice("auto"), Cdf53RleChoice::Auto);
        assert_eq!(choice(""), Cdf53RleChoice::Auto);
        assert_eq!(choice("wg"), Cdf53RleChoice::Workgroup);
        assert_eq!(choice(" wg "), Cdf53RleChoice::Workgroup);
        // Anything else is ignored with a warning: `auto`.
        assert_eq!(choice("sg"), Cdf53RleChoice::Auto);
    }

    #[test]
    fn the_h264_backend_choice_and_the_openh264_path() {
        let cfg = |v: &[(&str, &str)]| TransportConfig::from_lookup(lookup(v));
        let choice = |v: &str| cfg(&[("GHOSTFRAME_H264_BACKEND", v)]).h264_backend;
        assert_eq!(cfg(&[]).h264_backend, H264BackendChoice::Auto);
        assert_eq!(
            TransportConfig::default().h264_backend,
            H264BackendChoice::Auto
        );
        assert_eq!(choice("auto"), H264BackendChoice::Auto);
        assert_eq!(choice("vaapi"), H264BackendChoice::Vaapi);
        assert_eq!(choice("openh264"), H264BackendChoice::Openh264);
        // Any other value is ignored with a warning: `auto`.
        assert_eq!(choice("nonsense"), H264BackendChoice::Auto, "ignored");
        let lib = |v: &str| cfg(&[("GHOSTFRAME_H264_OPENH264_LIB", v)]).openh264_lib;
        assert_eq!(cfg(&[]).openh264_lib, None);
        assert_eq!(
            lib("/opt/cisco/libopenh264.so.8"),
            Some("/opt/cisco/libopenh264.so.8".into())
        );
        assert_eq!(lib("libopenh264.so.8"), None, "relative: ignored");
        assert_eq!(lib(""), None);
    }

    #[test]
    fn the_vaapi_device_is_a_field_two_configs_can_differ_in() {
        let cfg = |v: &[(&str, &str)]| TransportConfig::from_lookup(lookup(v));
        let dev = |v: &str| cfg(&[("GHOSTFRAME_VAAPI_DEVICE", v)]).vaapi_device;
        assert_eq!(cfg(&[]).vaapi_device, None);
        assert_eq!(TransportConfig::default().vaapi_device, None);
        assert_eq!(dev("  "), None, "blank: the default node");
        assert_eq!(
            dev("/dev/dri/renderD129").as_deref(),
            Some("/dev/dri/renderD129")
        );
        assert_ne!(dev("/dev/dri/renderD129"), dev("/dev/dri/renderD130"));
    }

    #[test]
    fn the_h264_fps_is_the_servers_or_thirty() {
        let mut t = TransportConfig::default();
        assert_eq!(t.h264_fps(), 30);
        t.capture_fps = 60;
        assert_eq!(t.h264_fps(), 60);
    }

    #[test]
    fn transport_config_parses_test_force_bytes_per_us() {
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_FORCE_BYTES_PER_US", "12.5")]))
                .test_force_bytes_per_us,
            Some(12.5)
        );
        // Non-positive values are filtered, not passed through.
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_TEST_FORCE_BYTES_PER_US", "0")]))
                .test_force_bytes_per_us,
            None
        );
    }

    #[test]
    fn transport_config_parses_outbound_bandwidth_cap_bps() {
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[(
                "GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP",
                "1250000"
            )]))
            .outbound_bandwidth_cap_bps,
            Some(1_250_000)
        );
        // Unset or zero both mean "no cap".
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[])).outbound_bandwidth_cap_bps,
            None
        );
        assert_eq!(
            TransportConfig::from_lookup(lookup(&[("GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP", "0")]))
                .outbound_bandwidth_cap_bps,
            None
        );
    }

    /// Formerly `palrle_bundled_predicate_matches_bundled_datagram` in
    /// `transport::io_bridge`.
    #[test]
    fn transport_config_palrle_bundled_predicate_matches_bundled() {
        let mut wire = vec![0u8; PALRLE_MIN_WIRE_LEN];
        wire[0] = 0x01; // TILE record kind
        wire[CODEC_BYTE_OFFSET] = crate::transport::protocol::Codec::PalRle as u8;
        wire[PAYLOAD_START_OFFSET] = 0x01; // bundled
        let mut inj = TransportConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "1.0"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "palrle_bundled"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "1"),
        ]))
        .outbound_loss
        .unwrap();
        assert!(inj.should_drop(&wire));
    }

    /// The repaint flag (bit 0 of the flags byte) must not hide the codec.
    #[test]
    fn transport_config_palrle_bundled_predicate_ignores_the_repaint_bit() {
        let mut wire = vec![0u8; PALRLE_MIN_WIRE_LEN];
        wire[0] = 0x01;
        wire[CODEC_BYTE_OFFSET] = crate::transport::protocol::Codec::PalRle as u8;
        wire[2] = ghostframe_protocol::record::TILE_FLAG_REPAINT;
        wire[PAYLOAD_START_OFFSET] = 0x01;
        let mut inj = TransportConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "1.0"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "palrle_bundled"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "1"),
        ]))
        .outbound_loss
        .unwrap();
        assert!(inj.should_drop(&wire));
    }

    /// Formerly `palrle_bundled_predicate_rejects_thin_datagram` in
    /// `transport::io_bridge`.
    #[test]
    fn transport_config_palrle_bundled_predicate_rejects_thin() {
        let mut wire = vec![0u8; PALRLE_MIN_WIRE_LEN];
        wire[0] = 0x01;
        wire[CODEC_BYTE_OFFSET] = crate::transport::protocol::Codec::PalRle as u8;
        wire[PAYLOAD_START_OFFSET] = 0x00; // thin
        let mut inj = TransportConfig::from_lookup(lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "1.0"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "palrle_bundled"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "1"),
        ]))
        .outbound_loss
        .unwrap();
        assert!(!inj.should_drop(&wire));
    }

    /// Formerly `palrle_thin_predicate_matches_thin_only` in
    /// `transport::io_bridge`.
    #[test]
    fn transport_config_palrle_thin_predicate_matches_thin_only() {
        let mut wire = vec![0u8; PALRLE_MIN_WIRE_LEN];
        wire[0] = 0x01;
        wire[CODEC_BYTE_OFFSET] = crate::transport::protocol::Codec::PalRle as u8;
        wire[PAYLOAD_START_OFFSET] = 0x00;
        let fixture = lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "1.0"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "palrle_thin"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "1"),
        ]);
        let mut inj = TransportConfig::from_lookup(fixture).outbound_loss.unwrap();
        assert!(inj.should_drop(&wire));

        wire[PAYLOAD_START_OFFSET] = 0x01;
        // Re-create inj since it consumed RNG state; the predicate is the
        // only filter at proba=1.0, so should_drop is purely predicate-driven.
        let fixture2 = lookup(&[
            ("GHOSTFRAME_OUTBOUND_LOSS_PROBABILITY", "1.0"),
            ("GHOSTFRAME_OUTBOUND_LOSS_PREDICATE", "palrle_thin"),
            ("GHOSTFRAME_OUTBOUND_LOSS_SEED", "1"),
        ]);
        let mut inj2 = TransportConfig::from_lookup(fixture2)
            .outbound_loss
            .unwrap();
        assert!(!inj2.should_drop(&wire));
    }

    /// `from_env` is a thin wrapper around `from_lookup` over the real
    /// environment.
    #[test]
    fn transport_config_from_env_reads_the_real_environment() {
        let _env = lock_env();
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::set_var("GHOSTFRAME_TEST_FORCE_BYTES_PER_US", "7.5") };
        assert_eq!(
            TransportConfig::from_env().test_force_bytes_per_us,
            Some(7.5)
        );
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_TEST_FORCE_BYTES_PER_US") };
    }

    // -----------------------------------------------------------------
    // DiagnosticsConfig
    // -----------------------------------------------------------------
    //
    // Formerly `IoBridge::diagnose_tiles_from_env` and its test in
    // `transport::io_bridge`'s test module.

    #[test]
    fn diagnostics_config_parses_diagnose_tiles() {
        assert!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_DIAGNOSE_TILES", "1")]))
                .diagnose_tiles
        );
        assert!(!DiagnosticsConfig::from_lookup(lookup(&[])).diagnose_tiles);
    }

    #[test]
    fn diagnostics_config_parses_gpu_pipeline_and_color_hist() {
        assert!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_DIAGNOSE_GPU_PIPELINE", "true")]))
                .diagnose_gpu_pipeline
        );
        assert!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_DIAGNOSE_COLOR_HIST", "1")]))
                .diagnose_color_hist
        );
        let empty = DiagnosticsConfig::from_lookup(lookup(&[]));
        assert!(!empty.diagnose_gpu_pipeline);
        assert!(!empty.diagnose_color_hist);
    }

    /// `from_env` is a thin wrapper around `from_lookup` over the real
    /// environment, and (unlike `ClassifierConfig`/`TransportConfig`) always
    /// reads it, even in production builds — see `from_lookup`'s doc comment.
    #[test]
    fn diagnostics_config_from_env_reads_the_real_environment() {
        let _env = lock_env();
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::set_var("GHOSTFRAME_DIAGNOSE_TILES", "1") };
        assert!(DiagnosticsConfig::from_env().diagnose_tiles);
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_DIAGNOSE_TILES") };
    }

    /// `dump_frame_path` parses unconditionally (no `cdf53-diag` gate) —
    /// see `from_lookup`'s doc comment.
    #[test]
    fn diagnostics_config_parses_dump_frame_path() {
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_DUMP_FRAME", "/tmp/frame.bgra")]))
                .dump_frame_path,
            Some("/tmp/frame.bgra".to_string())
        );
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[])).dump_frame_path,
            None
        );
    }

    #[cfg(feature = "cdf53-diag")]
    #[test]
    fn diagnostics_config_parses_cdf53_diff_tile() {
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_CDF53_DIFF_TILE", "5,7")]))
                .cdf53_diff_tile,
            Some((5u32, 7u32))
        );
        // Whitespace around each number is trimmed.
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_CDF53_DIFF_TILE", " 5 , 7 ")]))
                .cdf53_diff_tile,
            Some((5u32, 7u32))
        );
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[])).cdf53_diff_tile,
            None
        );
        assert_eq!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_CDF53_DIFF_TILE", "bogus")]))
                .cdf53_diff_tile,
            None
        );
    }

    #[cfg(feature = "cdf53-diag")]
    #[test]
    fn diagnostics_config_parses_cdf53_dump_pending() {
        // Presence, not value, is the signal — `.is_ok()` semantics.
        assert!(
            DiagnosticsConfig::from_lookup(lookup(&[("GHOSTFRAME_CDF53_DUMP_PENDING", "")]))
                .cdf53_dump_pending
        );
        assert!(!DiagnosticsConfig::from_lookup(lookup(&[])).cdf53_dump_pending);
    }

    // Moved here from `transport::quic`, which had its own `lock_env` over a
    // *different* mutex -- so the two sets of env tests did not serialise
    // against each other and could still race. One lock, one place.

    #[test]
    fn datagram_send_buffer_defaults_to_16_mib() {
        let _g = lock_env();
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES") };
        assert_eq!(datagram_send_buffer_bytes(), 16 * 1024 * 1024);
    }

    #[test]
    fn datagram_send_buffer_env_override_is_honoured() {
        let _g = lock_env();
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::set_var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES", "1048576") };
        assert_eq!(datagram_send_buffer_bytes(), 1024 * 1024);
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES") };
    }

    #[test]
    fn datagram_send_buffer_nonsense_values_fall_back() {
        // A zero-byte send buffer rejects every datagram, which would look
        // like total packet loss rather than a bad config value.
        let _g = lock_env();
        for bad in ["0", "-1", "lots", ""] {
            // SAFETY: `lock_env` serialises the config tests that set the environment.
            // It does not cover other test threads, which may read it (a C `getenv`
            // racing this write is the residual risk, as it was before edition 2024).
            unsafe { std::env::set_var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES", bad) };
            assert_eq!(
                datagram_send_buffer_bytes(),
                16 * 1024 * 1024,
                "{bad:?} should fall back to the default"
            );
        }
        // SAFETY: `lock_env` serialises the config tests that set the environment.
        // It does not cover other test threads, which may read it (a C `getenv`
        // racing this write is the residual risk, as it was before edition 2024).
        unsafe { std::env::remove_var("GHOSTFRAME_DATAGRAM_SEND_BUFFER_BYTES") };
    }
}

/// Environment variables through which tsnet would take a credential to join
/// a tailnet without a person: its two auth-key spellings, and an OAuth client
/// secret (which tsnet exchanges for an auth key). Owner decision 2026-12-07:
/// the server, the `ghostframe-server` daemon and the C API alike, joins by
/// interactive sign-in only, so that a reusable key cannot be replayed to
/// register a device the access rule would admit as the owner's. There is no
/// switch to allow one. An empty value carries no key and is ignored, as tsnet
/// itself ignores it.
pub const FORBIDDEN_AUTH_ENV: [&str; 3] = ["TS_AUTHKEY", "TS_AUTH_KEY", "TS_CLIENT_SECRET"];

/// The first of [`FORBIDDEN_AUTH_ENV`] that `get` finds non-empty.
pub fn forbidden_auth_env(get: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    FORBIDDEN_AUTH_ENV
        .iter()
        .copied()
        .find(|k| get(k).is_some_and(|v| !v.is_empty()))
}

/// [`forbidden_auth_env`] over the process environment. A value that is not
/// UTF-8 counts (it is read lossily, so it is non-empty): never ignored.
pub fn forbidden_auth_env_in_process() -> Option<&'static str> {
    forbidden_auth_env(|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned()))
}

/// The refusal for `var`, for a log or an error. Names the variable, never
/// its value.
pub fn auth_key_refusal(var: &str) -> String {
    format!(
        "{var} is set in the environment, and ghostframe does not accept auth keys: a node \
         joins the tailnet by interactive sign-in only. Unset {var} (for a service: remove \
         it from the unit, its drop-ins and the user manager's environment: environment.d, \
         `systemctl --user unset-environment {var}`; `systemctl --user show-environment` \
         lists it) and sign in (`ghostframe-server login`, or `gf_login` from the C API)"
    )
}

#[cfg(test)]
mod auth_env_tests {
    use super::*;

    #[test]
    fn a_non_empty_credential_variable_is_found_by_name() {
        assert_eq!(forbidden_auth_env(|_| None), None);
        assert_eq!(forbidden_auth_env(|_| Some(String::new())), None);
        for var in FORBIDDEN_AUTH_ENV {
            assert_eq!(
                forbidden_auth_env(|k| (k == var).then(|| "x".into())),
                Some(var)
            );
            let m = auth_key_refusal(var);
            assert!(m.contains(var) && !m.contains("tskey"), "{m}");
        }
    }
}
