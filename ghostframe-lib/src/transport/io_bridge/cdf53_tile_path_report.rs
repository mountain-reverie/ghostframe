// SPDX-License-Identifier: AGPL-3.0-or-later
//! A measurement, not a gate: what `GpuBackend::analyse` + `finish_tile` cost
//! per frame on a real GPU, scene by scene, and what they produce.
//!
//! It exists to compare the CDF 5/3 tile path before and after its encode
//! moves onto the GPU. It touches only `FrameBackend::analyse`,
//! `FrameBackend::finish_tile`, `FrameBackend::apply` and the `TileOut` they
//! return, so the same file runs unchanged on both sides of that change. The
//! digest it prints (FNV-1a, 64 bit) covers every CDF 5/3 output in a stable
//! order: equal digests mean byte-identical wire payloads.
//!
//! `#[ignore]`d. Run it alone, release (the CPU encode cost depends on
//! optimisation), through the GPU wrapper:
//! `gf-gpu-run cargo test -p ghostframe-lib --release --lib cdf53_tile_path_report -- --ignored --nocapture`
//!
//! What the daemon's worker does per frame (`frame_worker.rs`) is mirrored:
//! `analyse(frame, escalation candidates)`, then `finish_tile` with a
//! `TileRequest` of the escalation slots and the fallback tiles. The loop's
//! classifier is not run: the GPU decides CDF 5/3 versus PalRle, the scenes
//! decide the escalation and fallback lists as the loop would for that event.
#![allow(
    clippy::disallowed_methods,
    reason = "wall-clock measurement of real GPU/CPU time; no tokio clock in these tests"
)]

use std::time::Instant;

use rayon::prelude::*;

use super::frame_backend::{
    Cdf53Encoded, Control, EscalationSlot, FrameBackend, GpuBackend, TileOut, TileRequest,
};
use crate::capture::gpu_pipeline::{GpuFrameProcessor, MAX_FRAME_TILES};
use crate::frame_damage::{Content, FrameDamage, TileBits};
use crate::server::FrameSubmission;

/// Runs per (layout, scene) cell. Each run uses a fresh processor.
const RUNS: usize = 3;
/// Frames submitted, not measured, before a scene's measured frames.
const WARM_FRAMES: usize = 4;
/// What the loop asks to escalate per frame at most
/// (`gpu_pipeline::MAX_ESCALATION_PER_FRAME`).
const ESCALATION_PER_FRAME: usize = 512;

const LAYOUTS: [(&str, u32, u32); 3] = [
    ("1920x1080", 1920, 1080),
    ("3840x2160", 3840, 2160),
    ("3840x1080", 3840, 1080),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    Idle,
    Typing,
    Scrolling,
    Video,
    WindowSwitch,
    H264Exit,
    /// Tiles left in H.264 state go idle and the loop escalates them 512 a
    /// frame, row-major (`detect_escalation_candidates`).
    H264IdleEscalation,
}

impl Scene {
    const ALL: [Scene; 7] = [
        Scene::Idle,
        Scene::Typing,
        Scene::Scrolling,
        Scene::Video,
        Scene::WindowSwitch,
        Scene::H264Exit,
        Scene::H264IdleEscalation,
    ];
    fn name(self) -> &'static str {
        match self {
            Scene::Idle => "idle",
            Scene::Typing => "typing",
            Scene::Scrolling => "scrolling",
            Scene::Video => "video",
            Scene::WindowSwitch => "window-switch",
            Scene::H264Exit => "h264-exit",
            Scene::H264IdleEscalation => "h264-idle-escalation",
        }
    }
    /// Measured frames (events, for the exit scene) of this scene on a screen of `tiles`.
    fn frames(self, tiles: usize) -> usize {
        match self {
            Scene::Idle => 45,
            Scene::Typing => 45,
            Scene::Scrolling => 20,
            Scene::Video => 12,
            Scene::WindowSwitch => 20,
            Scene::H264Exit => 5,
            Scene::H264IdleEscalation => tiles.div_ceil(ESCALATION_PER_FRAME),
        }
    }
}

// ── Deterministic content ────────────────────────────────────────────────

fn hash(a: u32, b: u32, c: u32) -> u32 {
    let mut h =
        a.wrapping_mul(0x9E37_79B1) ^ b.wrapping_mul(0x85EB_CA6B) ^ c.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^ (h >> 15)
}

/// BGRA of a dark syntax colour.
const INK: [[u8; 4]; 6] = [
    [30, 30, 30, 255],
    [150, 60, 40, 255],
    [60, 130, 40, 255],
    [40, 90, 190, 255],
    [140, 40, 150, 255],
    [30, 120, 150, 255],
];

/// Glyph-like rows on a light background: 8x16 cells, each a 6x9 bitmap in one
/// of six ink colours, about one cell in five blank.
fn text_px(x: u32, y: u32, seed: u32) -> [u8; 4] {
    let (line, ly, cx, lx) = (y / 16, y % 16, x / 8, x % 8);
    let bg = [245, 245, 245, 255];
    let h = hash(line, cx, seed);
    if h.is_multiple_of(5) || !(3..12).contains(&ly) || !(1..7).contains(&lx) {
        return bg;
    }
    let wide = (u64::from(h) << 32) | u64::from(hash(cx, line, seed ^ 0x55));
    let bit = (ly - 3) * 6 + (lx - 1);
    if (wide >> bit) & 1 == 1 {
        INK[((wide >> 58) % 6) as usize]
    } else {
        bg
    }
}

/// Triangle wave, 0..=255, period 256 (integer: the same on every host).
fn tri(i: u32) -> u32 {
    let p = i & 255;
    if p < 128 { p * 2 } else { (255 - p) * 2 }
}

/// Smooth colour gradients with a low-amplitude texture, like a photograph.
fn photo_px(x: u32, y: u32, seed: u32, w: u32, h: u32) -> [u8; 4] {
    let s1 = tri(x / 5 + y / 9 + seed * 3);
    let s2 = tri(x / 11 + 2 * (y / 7) + seed);
    let n = (hash(x, y, seed) & 7) as i32 - 4;
    let b = (s1 / 2 + 64 + x * 96 / w.max(1)) as i32 + n;
    let g = (s2 / 2 + 40 + y * 96 / h.max(1)) as i32 + n;
    let r = ((s1 + s2) / 4 + 60) as i32 + n;
    [
        b.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        r.clamp(0, 255) as u8,
        255,
    ]
}

fn noise_px(x: u32, y: u32, seed: u32) -> [u8; 4] {
    let h = hash(x, y, seed ^ 0xABCD);
    [h as u8, (h >> 8) as u8, (h >> 16) as u8, 255]
}

/// A page of scrolling content: text, with a photo band 128 px tall every
/// 512 px (a web page, an editor with an image).
fn page_px(x: u32, y: u32, seed: u32, w: u32, h: u32) -> [u8; 4] {
    if (y / 128) % 4 == 3 {
        photo_px(x, y, seed + 9, w, h)
    } else {
        text_px(x, y, seed)
    }
}

/// A desktop: a page column on one side, a photo above and beside it, a small
/// noise patch in the corner. `flip` mirrors it left-right: another window.
fn desk_px(x: u32, y: u32, w: u32, h: u32, seed: u32, flip: bool) -> [u8; 4] {
    let x = if flip { w - 1 - x } else { x };
    if x >= w * 4 / 5 && y >= h * 4 / 5 {
        noise_px(x, y, seed)
    } else if x >= w / 2 && y < h * 7 / 10 {
        photo_px(x, y, seed, w, h)
    } else {
        page_px(x, y, seed, w, h)
    }
}

/// One video frame: a photo over the whole screen, moving, with fresh noise.
fn video_px(x: u32, y: u32, i: u32, w: u32, h: u32) -> [u8; 4] {
    photo_px(x + 3 * i, y + i, 1000 + i, w, h)
}

/// Fill `rect = (x0, y0, x1, y1)` (exclusive end) of a `w`-wide BGRA buffer.
fn fill(
    buf: &mut [u8],
    w: u32,
    rect: (u32, u32, u32, u32),
    f: &(impl Fn(u32, u32) -> [u8; 4] + Sync),
) {
    let (x0, y0, x1, y1) = rect;
    let row_bytes = w as usize * 4;
    buf.par_chunks_mut(row_bytes)
        .enumerate()
        .filter(|(y, _)| (y0..y1).contains(&(*y as u32)))
        .for_each(|(y, row)| {
            for x in x0..x1 {
                let o = x as usize * 4;
                row[o..o + 4].copy_from_slice(&f(x, y as u32));
            }
        });
}

fn render(w: u32, h: u32, f: &(impl Fn(u32, u32) -> [u8; 4] + Sync)) -> Vec<u8> {
    let mut buf = vec![0u8; w as usize * h as usize * 4];
    fill(&mut buf, w, (0, 0, w, h), f);
    buf
}

// ── Frames ───────────────────────────────────────────────────────────────

/// Tile rows the producer names, as the X11 capture does with its damage.
fn damage_rect(w: u32, h: u32, rect: (u32, u32, u32, u32)) -> FrameDamage {
    let mut hint = TileBits::new(w, h);
    hint.set_rect(rect.0, rect.1, rect.2 - rect.0, rect.3 - rect.1);
    FrameDamage::Tiles {
        hint,
        verify: TileBits::new(w, h),
    }
}

fn submission(w: u32, h: u32, px: &[u8], damage: FrameDamage) -> FrameSubmission {
    FrameSubmission {
        width: w,
        height: h,
        stride: w * 4,
        pixels: px.to_vec().into(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: Content::Pixels,
        damage,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    }
}

/// A tick on which the producer knows nothing changed (the idle capture).
fn unchanged(w: u32, h: u32) -> FrameSubmission {
    FrameSubmission {
        width: w,
        height: h,
        stride: w * 4,
        pixels: crate::frame_pool::FrameBuf::empty(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: Content::Unchanged,
        damage: FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    }
}

// ── Measurement ──────────────────────────────────────────────────────────

/// FNV-1a, 64 bit.
#[derive(Clone, Copy)]
struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn encoded(&mut self, e: &Cdf53Encoded) {
        self.u32(u32::from(e.present_passes));
        self.u32(e.passes.len() as u32);
        for (idx, data) in &e.passes {
            self.u32(u32::from(*idx));
            self.u32(data.len() as u32);
            self.bytes(data);
        }
    }
}

#[derive(Default, Clone)]
struct FrameStats {
    analyse_us: u64,
    finish_us: u64,
    cpu_us: u64,
    dirty: usize,
    cdf53_dirty: usize,
    cdf53_escalation: usize,
    cdf53_fallback: usize,
    palrle: usize,
    bytes: usize,
    payload_copy_us: u64,
    fallback_encode_us: u64,
}

impl FrameStats {
    fn cdf53(&self) -> usize {
        self.cdf53_dirty + self.cdf53_escalation + self.cdf53_fallback
    }
}

/// CPU time (user + system) of the calling thread, microseconds. Only a
/// difference of two calls on one thread means anything.
fn thread_cpu_us() -> u64 {
    // SAFETY: `rusage` is plain C data for which all-zero is valid; `getrusage`
    // only writes through the pointer to that local. RUSAGE_THREAD is Linux's.
    let (rc, ru) = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        (libc::getrusage(libc::RUSAGE_THREAD, &mut ru), ru)
    };
    if rc != 0 {
        return 0;
    }
    let tv = |t: libc::timeval| (t.tv_sec as u64) * 1_000_000 + t.tv_usec as u64;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Only the per-stage trace target is enabled, so `finish_tile` fills
/// `TileTimings` (it asks `tracing::enabled!`) and nothing else pays for a
/// subscriber.
struct StageTraceOnly;

impl tracing::Subscriber for StageTraceOnly {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        m.target() == "ghostframe::io_bridge::diag"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// One run of one scene: the per-frame stats and the digest of every CDF 5/3
/// output, in a stable order (tile coordinate for the lists the GPU orders,
/// slot / request order for the others).
struct RunResult {
    frames: Vec<FrameStats>,
    digest: u64,
}

struct Runner {
    backend: GpuBackend,
    cols: u32,
    rows: u32,
    digest: Digest,
    frames: Vec<FrameStats>,
    index: u32,
}

impl Runner {
    fn new(w: u32, h: u32) -> Self {
        let _gpu = crate::gpu_test_lock::lock();
        let processor = GpuFrameProcessor::new(MAX_FRAME_TILES)
            .expect("GpuFrameProcessor::new failed: this report needs a Vulkan GPU");
        Self {
            backend: GpuBackend::new(processor),
            cols: w.div_ceil(32),
            rows: h.div_ceil(32),
            digest: Digest::new(),
            frames: Vec::new(),
            index: 0,
        }
    }

    fn tiles(&self) -> usize {
        (self.cols * self.rows) as usize
    }

    /// Submit a frame the way the worker does. Measured when `measure`.
    fn frame(
        &mut self,
        sub: &FrameSubmission,
        escalation: &[u32],
        fallback: &[(u32, u32)],
        measure: bool,
    ) {
        let slots: Vec<EscalationSlot> = escalation
            .iter()
            .map(|&tile_idx| EscalationSlot {
                tile_idx,
                stranded: false,
                tile_is_cdf53: false,
            })
            .collect();
        let _gpu = crate::gpu_test_lock::lock();
        let cpu0 = thread_cpu_us();
        let t0 = Instant::now();
        let analysed = self
            .backend
            .analyse(sub, escalation, false)
            .expect("analyse");
        let t1 = Instant::now();
        let out = self.backend.finish_tile(
            sub,
            &TileRequest {
                cols: self.cols,
                rows: self.rows,
                escalation: &slots,
                fallback,
            },
        );
        let t2 = Instant::now();
        let cpu = thread_cpu_us() - cpu0;
        assert!(out.pixels.is_ok(), "finish_tile gave no pixels");
        if !measure {
            return;
        }
        let mut st = self.account(&out);
        st.analyse_us = (t1 - t0).as_micros() as u64;
        st.finish_us = (t2 - t1).as_micros() as u64;
        st.cpu_us = cpu;
        st.dirty = analysed.dirty_tiles.len();
        st.payload_copy_us = out.timings.payload_copy_ns / 1000;
        st.fallback_encode_us = out.timings.fallback_encode_ns / 1000;
        self.frames.push(st);
        self.index += 1;
    }

    /// Count a frame's output and fold it into the digest.
    fn account(&mut self, out: &TileOut) -> FrameStats {
        let mut st = FrameStats {
            palrle: out.palrle.compact_list.len(),
            ..FrameStats::default()
        };
        let d = &mut self.digest;
        d.u32(self.index);
        // The GPU's compact list is written by atomics: sort it.
        let mut dirty: Vec<_> = out.cdf53_dirty.iter().collect();
        dirty.sort_by_key(|t| (t.tile_y, t.tile_x));
        d.u32(dirty.len() as u32);
        for t in dirty {
            d.u32(u32::from(t.tile_x));
            d.u32(u32::from(t.tile_y));
            d.encoded(&t.encoded);
            st.bytes += t.encoded.passes.iter().map(|(_, b)| b.len()).sum::<usize>();
        }
        st.cdf53_dirty = out.cdf53_dirty.len();
        d.u32(out.cdf53_escalation.len() as u32);
        for (slot, e) in out.cdf53_escalation.iter().enumerate() {
            d.u32(slot as u32);
            match e {
                Some(e) => {
                    d.u32(1);
                    d.encoded(e);
                    st.bytes += e.passes.iter().map(|(_, b)| b.len()).sum::<usize>();
                    st.cdf53_escalation += 1;
                }
                None => d.u32(0),
            }
        }
        let mut fb: Vec<_> = out.cdf53_fallback.iter().collect();
        fb.sort_by_key(|((x, y), _)| (*y, *x));
        d.u32(fb.len() as u32);
        for ((x, y), e) in fb {
            d.u32(*x);
            d.u32(*y);
            d.encoded(e);
            st.bytes += e.passes.iter().map(|(_, b)| b.len()).sum::<usize>();
        }
        st.cdf53_fallback = out.cdf53_fallback.len();
        st
    }

    fn finish(self) -> RunResult {
        RunResult {
            frames: self.frames,
            digest: self.digest.0,
        }
    }
}

fn run_scene(scene: Scene, w: u32, h: u32) -> RunResult {
    let mut r = Runner::new(w, h);
    let tiles = r.tiles();
    let full = (0, 0, w, h);
    let window_a = |x, y| desk_px(x, y, w, h, 0, false);
    let mut cur = render(w, h, &window_a);
    // Warm-up: the first frame is "everything is new"; then the screen settles.
    for i in 0..WARM_FRAMES {
        let damage = if i == 0 {
            FrameDamage::Unknown
        } else {
            damage_rect(w, h, (0, 0, 1, 1))
        };
        r.frame(&submission(w, h, &cur, damage), &[], &[], false);
    }
    let n = scene.frames(tiles);
    match scene {
        Scene::Idle => {
            for _ in 0..n {
                r.frame(&unchanged(w, h), &[], &[], true);
            }
        }
        Scene::Typing => {
            for i in 0..n as u32 {
                if i % 3 != 0 {
                    r.frame(&unchanged(w, h), &[], &[], true);
                    continue;
                }
                let k = i / 3;
                let (cx, line) = (4 + k % 40, 8 + (k / 40) % 10);
                let rect = (cx * 8, line * 16, cx * 8 + 8, line * 16 + 16);
                fill(&mut cur, w, rect, &|x, y| text_px(x, y, 2000 + k));
                r.frame(
                    &submission(w, h, &cur, damage_rect(w, h, rect)),
                    &[],
                    &[],
                    true,
                );
            }
        }
        Scene::Scrolling => {
            // The page column, half the screen, shifts 32 px a frame.
            let rect = (0, 0, (w / 2) & !31, h);
            for i in 1..=n as u32 {
                fill(&mut cur, w, rect, &|x, y| page_px(x, y + 32 * i, 0, w, h));
                r.frame(
                    &submission(w, h, &cur, damage_rect(w, h, rect)),
                    &[],
                    &[],
                    true,
                );
            }
        }
        Scene::Video => {
            for i in 0..n as u32 {
                cur = render(w, h, &|x, y| video_px(x, y, i, w, h));
                r.frame(
                    &submission(w, h, &cur, damage_rect(w, h, full)),
                    &[],
                    &[],
                    true,
                );
            }
        }
        Scene::WindowSwitch => {
            cur = render(w, h, &|x, y| desk_px(x, y, w, h, 77, true));
            r.frame(
                &submission(w, h, &cur, damage_rect(w, h, full)),
                &[],
                &[],
                true,
            );
            for _ in 1..n {
                r.frame(&unchanged(w, h), &[], &[], true);
            }
        }
        Scene::H264Exit => {
            let fallback: Vec<(u32, u32)> = (0..r.rows)
                .flat_map(|y| (0..r.cols).map(move |x| (x, y)))
                .collect();
            for i in 0..n as u32 {
                cur = render(w, h, &|x, y| desk_px(x, y, w, h, 300 + i, i % 2 == 1));
                // The mode-flip handoff drops the baseline: the whole screen is dirty.
                r.backend.apply(Control::InvalidateBaseline(1));
                r.frame(
                    &submission(w, h, &cur, FrameDamage::Unknown),
                    &[],
                    &fallback,
                    true,
                );
            }
        }
        Scene::H264IdleEscalation => {
            let all: Vec<u32> = (0..tiles as u32).collect();
            for chunk in all.chunks(ESCALATION_PER_FRAME) {
                r.frame(&unchanged(w, h), chunk, &[], true);
            }
        }
    }
    r.finish()
}

// ── Statistics and the table ─────────────────────────────────────────────

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[(((v.len() - 1) as f64) * p).round() as usize]
}

fn p50_p95_max(v: impl Iterator<Item = u64>) -> String {
    let mut v: Vec<u64> = v.collect();
    let max = v.iter().copied().max().unwrap_or(0);
    format!("{} / {} / {}", pct(&mut v, 0.5), pct(&mut v, 0.95), max)
}

fn mean(v: impl Iterator<Item = usize>, n: usize) -> f64 {
    v.sum::<usize>() as f64 / n.max(1) as f64
}

#[test]
#[ignore = "a GPU measurement; run by hand (see the module doc)"]
fn cdf53_tile_path_report() {
    // Stage timings (`TileTimings`) are on only under this trace target.
    let _trace = tracing::subscriber::set_default(StageTraceOnly);
    let mut rows = Vec::new();
    let mut timing_rows = Vec::new();
    let mut unstable = Vec::new();
    for &(layout, w, h) in &LAYOUTS {
        for scene in Scene::ALL {
            let runs: Vec<RunResult> = (0..RUNS).map(|_| run_scene(scene, w, h)).collect();
            let digests: Vec<u64> = runs.iter().map(|r| r.digest).collect();
            if digests.iter().any(|&d| d != digests[0]) {
                unstable.push(format!("{layout} {}: {digests:x?}", scene.name()));
            }
            let all: Vec<&FrameStats> = runs.iter().flat_map(|r| r.frames.iter()).collect();
            let n = all.len();
            let per_run = n / RUNS;
            let cdf_max = all.iter().map(|f| f.cdf53()).max().unwrap_or(0);
            // Tile counts and bytes are the same every run (the digest says so):
            // take them over all runs anyway.
            let line = format!(
                "| {layout} | {} | {per_run} | {:.1} | {:.1} ({cdf_max}) | {:.1} | {:.0} | {} | {} | {} | {} / {} | {:016x} |",
                scene.name(),
                mean(all.iter().map(|f| f.dirty), n),
                mean(all.iter().map(|f| f.cdf53()), n),
                mean(all.iter().map(|f| f.palrle), n),
                mean(all.iter().map(|f| f.bytes), n),
                p50_p95_max(all.iter().map(|f| f.analyse_us)),
                p50_p95_max(all.iter().map(|f| f.finish_us)),
                p50_p95_max(all.iter().map(|f| f.analyse_us + f.finish_us)),
                pct(&mut all.iter().map(|f| f.cpu_us).collect::<Vec<_>>(), 0.5),
                pct(&mut all.iter().map(|f| f.cpu_us).collect::<Vec<_>>(), 0.95),
                digests[0],
            );
            rows.push(line);
            timing_rows.push(format!(
                "| {layout} | {} | {:.0} | {:.0} | {} | {} | {} |",
                scene.name(),
                all.iter().map(|f| f.payload_copy_us).sum::<u64>() as f64 / n.max(1) as f64,
                all.iter().map(|f| f.fallback_encode_us).sum::<u64>() as f64 / n.max(1) as f64,
                mean(all.iter().map(|f| f.cdf53_dirty), n).round(),
                mean(all.iter().map(|f| f.cdf53_escalation), n).round(),
                mean(all.iter().map(|f| f.cdf53_fallback), n).round(),
            ));
            // Anything that would make the report vacuous is loud.
            if matches!(
                scene,
                Scene::Video | Scene::WindowSwitch | Scene::H264Exit | Scene::H264IdleEscalation
            ) {
                assert!(
                    cdf_max > 0,
                    "{layout} {}: no CDF 5/3 tile at all; the scene proves nothing",
                    scene.name()
                );
            }
        }
    }
    println!(
        "\n| layout | scene | frames/run | dirty/f | CDF53 tiles/f (max) | PalRle tiles/f | CDF53 bytes/f | analyse us p50/p95/max | finish us p50/p95/max | total us p50/p95/max | cpu us p50 / p95 | digest |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for l in &rows {
        println!("{l}");
    }
    println!(
        "\n| layout | scene | payload_copy us/f | fallback_encode us/f | dirty tiles/f | escalation tiles/f | fallback tiles/f |"
    );
    println!("|---|---|---|---|---|---|---|");
    for l in &timing_rows {
        println!("{l}");
    }
    println!(
        "\nThe payload_copy and fallback_encode columns are not column-comparable with the CPU-encode baseline's coef_read and coef_encode: they measure different things. The main table and the digests are comparable."
    );
    assert!(
        unstable.is_empty(),
        "digests differ between runs of one cell: {unstable:#?}"
    );
}
