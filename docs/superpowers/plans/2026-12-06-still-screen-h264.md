# Still Screen Stays on Tiles — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A still screen never enters H.264 after a short animation, and leaving H.264 never shows a worse picture than the one on screen (issue #478).

**Architecture:** Three independent layers. (1) The bridge keeps a validated `capacity_bps` that the idle restart cannot lower; the classifier's bandwidth rule and headroom guard read it. (2) The classifier's enter dwell only advances while motion is live (a frame with first-pass bytes within 150 ms). (3) The H264→tile handoff repaints only when needed; repaint tiles carry a new wire bit, and client-core holds a marked CDF 5/3 generation until it is complete, then releases it whole.

**Tech Stack:** Rust workspace (`ghostframe-protocol`, `ghostframe-lib`, `ghostframe-client-core`, `ghostframe-client-wasm`), `just` recipes; the e-ghostframe C module + Python e2e (separate repo).

**Spec:** `docs/superpowers/specs/2026-12-06-still-screen-h264-design.md`

## Global Constraints

- Branch `fix/478-still-screen-h264` from `origin/master`. Commits are SSH-signed: prefix every `git commit` with `SSH_AUTH_SOCK=/run/user/1000/ssh-agent.socket` and redirect stdin from `/dev/null`, or it hangs.
- Breaking wire change, **no HELLO gate**; every client crate updated in the same branch.
- Nothing new is `pub const` in `ghostframe-lib` (it lands in `ghostframe.h`); use `pub(crate)`.
- Pacing, admission, the window and the H.264 rate target keep reading `bwe_estimate_bps`; only the classifier's bandwidth rule, its repaint-drain gate and the headroom guard read `capacity_bps`.
- `ENTER_SHARE` 0.70, `EXIT_SHARE` 0.40, enter dwell 500 ms / 3 calls, exit dwell 1 s / 30 calls, `REPAINT_DRAIN_MAX_US` 1 s: unchanged.
- `MOTION_GAP_US = 150_000`; `REPAINT_HOLD_MAX_US = 5_000_000`.
- Gate is `cargo clippy --workspace --all-targets -- -D warnings` (a test target that fails to compile vanishes from `cargo test`), and `just ci-local` before the branch is called done.
- Every new test is checked by breaking the code it guards and watching it fail (AGENTS.md, "Testing habits").

## Decisions this plan makes (left to the builder by the spec)

- **Congestion evidence (G1):** an estimator update counts as the path pushing back iff the estimate fell since the previous update **and** (`snap.stats.loss_state.is_limited()` **or** `bwe.standing_queue()`), or the model controller counted a new persistent-congestion event since the previous update. A fall with neither (e.g. the estimate ceiling reseeding down for an app-limited sender) is not evidence.
- **No-repaint exit (G3, 3.1):** there is no per-tile re-dirty hook (only `Control::InvalidateBaseline`), so the no-repaint path is taken only when the stretch had **no dirty tile on any frame**, the entering frame included. Any dirty frame during the stretch → marked full repaint (unchanged tiles then swap to identical pixels, invisibly).
- **Marked vs unmarked:** marked = (an H.264 frame of the stretch was decoded) **or** (the stretch began on a tile picture). Only a session-start stretch with nothing decoded repaints unmarked (spec 3.1 as amended).
- **Repaint bit:** bit 7 of `TileHeader` byte 2.
- **Hold placement:** `ghostframe-client-core/src/repaint_hold.rs`, called from `deliver_tile`'s CDF 5/3 arm after coverage/NACK bookkeeping, so acknowledgement and the tail sweep are untouched.

## Review Focus

1. **Frame size change or session reset while holds are pending** — the client must drop every hold (stale coordinates would release old pixels into a new grid). Test in Task 8.
2. **A marked generation whose pass 0 never arrives** — `present_passes` is unknown, completion can never be judged; the 5 s bound must release it. Test in Task 8.
3. **4-bit generation reuse** — a new generation with the same number as the held one must still supersede the hold; key supersession on `outcome.new_generation`, not on the number. Test in Task 8.
4. **A late `Decoded` ack after a no-repaint exit** — must trigger a marked repaint once, and not again for a second late ack. Test in Task 7.
5. **A cold restart with no feedback yet ever** (`samples_seen == 0`) — capacity has no value; the classifier must keep using `estimate_known`'s hold, not a zero capacity. Test in Task 2.

---

### Task 1: Capacity tracker (pure state machine)

**Files:**
- Modify: `ghostframe-lib/src/transport/model_controller.rs` (next to `RestartPolicy`)
- Test: same file's test module

**Interfaces:**
- Produces:
  - `pub(crate) struct CapacityTracker` (`Debug, Clone, Default`)
  - `fn on_estimate(&mut self, estimate_bps: u64, congested: bool)` — one per estimator update after feedback
  - `fn on_cold_restart(&mut self)` — opens a restart span
  - `fn capacity_bps(&self) -> Option<u64>` — `None` until the first `on_estimate`
  - `fn in_restart_span(&self) -> bool`
  - `fn reset(&mut self)`

Rules: first `on_estimate` sets capacity = estimate. Then, with `prev` the previous estimate:
- `estimate >= capacity` → capacity = estimate, span ends.
- `congested && estimate < prev`: outside a span → `capacity = min(capacity, estimate)`; inside → `capacity = capacity * estimate / prev` (span continues).
- otherwise unchanged.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn capacity_starts_unknown_and_takes_the_first_estimate() {
    let mut c = CapacityTracker::default();
    assert_eq!(c.capacity_bps(), None);
    c.on_estimate(8_000_000, false);
    assert_eq!(c.capacity_bps(), Some(8_000_000));
}
#[test] fn a_cold_restart_does_not_lower_capacity() {
    let mut c = CapacityTracker::default();
    c.on_estimate(8_000_000, false);
    c.on_cold_restart();
    c.on_estimate(2_000_000, false); // the quartered estimate
    assert_eq!(c.capacity_bps(), Some(8_000_000));
    assert!(c.in_restart_span());
}
#[test] fn the_span_ends_when_the_estimate_is_back() {
    // after on_cold_restart + low estimate, on_estimate(8_500_000,false)
    // -> capacity 8_500_000, !in_restart_span()
}
#[test] fn congestion_outside_a_span_lowers_capacity_to_the_estimate() {
    // 8M, then on_estimate(5M, true) -> Some(5M)
}
#[test] fn congestion_inside_a_span_lowers_capacity_by_the_ratio_only() {
    // 8M; cold restart; on_estimate(2M,false); on_estimate(1M,true)
    // -> Some(4_000_000), still in span
}
#[test] fn a_fall_without_congestion_is_not_evidence() {
    // 8M then on_estimate(5M, false) outside a span -> Some(8M)
}
#[test] fn reset_forgets_capacity() { /* -> None, !in_restart_span() */ }
```

- [ ] **Step 2: Run, expect FAIL (type not defined)**
Run: `cargo test -p ghostframe-lib --lib model_controller::`
- [ ] **Step 3: Implement `CapacityTracker`** per the rules above (`u64` arithmetic in `u128` for the ratio).
- [ ] **Step 4: Run, expect PASS**; break the "inside a span" branch to `min` and watch `congestion_inside_a_span…` fail, then restore.
- [ ] **Step 5: Commit** `feat(lib): a capacity tracker the idle restart cannot lower (#478)`

---

### Task 2: The classifier decides on capacity

**Files:**
- Modify: `ghostframe-lib/src/tile/classifier.rs` (`AdaptationContext`, `decide_core`, `repaint_drain_us`, `headroom_guard_engaged` caller, `mode.decision` event)
- Modify: `ghostframe-lib/src/transport/io_bridge/model_glue.rs` (`ModelGlue` gains `capacity: CapacityTracker`; `model_restart_at` Cold → `on_cold_restart()`; `model_after_feedback` → `on_estimate`; `model_note_persistent_congestion` records a pending-congestion flag consumed by the next `on_estimate`)
- Modify: `ghostframe-lib/src/transport/io_bridge/bwe_glue.rs` (`apply_path_stats_snapshot` publishes `capacity_bps`; the `test_force_bytes_per_us` override sets it equal to the forced estimate)
- Modify: `ghostframe-lib/src/transport/io_bridge/session.rs` (session reset → `capacity.reset()`)
- Test: `ghostframe-lib/src/tile/classifier_decide_tests.rs`, bridge test in `ghostframe-lib/src/transport/io_bridge/model_glue.rs` tests

**Interfaces:**
- Consumes: Task 1 `CapacityTracker`.
- Produces: `AdaptationContext::capacity_bps: u64` and `AdaptationContext::restart_span: bool`. Published value: `capacity.capacity_bps().unwrap_or(bwe_estimate_bps)`.
- `congested` for `on_estimate` = estimate fell since previous update && (`snap.stats.loss_state.is_limited()` || `self.bwe.standing_queue()`), or a persistent-congestion event is pending.

In `decide_core` and `repaint_drain_us`, `ctx.bwe_estimate_bps` → `ctx.capacity_bps` in the bandwidth rule and drain gate; `headroom_guard_engaged(now_us, ctx.capacity_bps, idle_us)`. `estimate_known` gate unchanged. `mode.decision` adds `capacity_bps` and `restart_span`.

- [ ] **Step 1: Failing classifier tests**

```rust
#[test] fn a_quartered_estimate_with_capacity_intact_does_not_enter() {
    // ctx: estimate_known, bwe_estimate_bps 2_000_000, capacity_bps 8_000_000
    // demand ~ 1.0 x 2M (i.e. 0.25 x capacity) on changing frames for 1 s
    // -> never H264
}
#[test] fn the_same_demand_enters_when_capacity_is_low() {
    // capacity_bps 2_000_000 -> H264 reason "bandwidth_short"
}
#[test] fn the_headroom_guard_reads_capacity() {
    // bwe 1_500_000, capacity 8_000_000, held 1 s -> never "headroom_guard"
}
```
- [ ] **Step 2: Failing bridge test** `a_cold_restart_keeps_the_classifier_capacity`: drive a bridge (pattern of the existing tests at `model_glue.rs:269`) to an 8 Mbit/s estimate via `bwe.update`, idle past `t_hold`, call `model_before_admission` with work so the cold restart runs, then `apply_path_stats_snapshot`; assert `adaptation_context.capacity_bps >= 8_000_000` and `bwe_estimate_bps < 4_000_000`, `restart_span == true`.
- [ ] **Step 3: Failing bridge test** `no_feedback_yet_publishes_the_estimate_as_capacity` (Review Focus 5): fresh bridge, `apply_path_stats_snapshot` → `capacity_bps == bwe_estimate_bps`, `estimate_known == false`.
- [ ] **Step 4: Run, expect FAIL**: `cargo test -p ghostframe-lib --lib classifier model_glue`
- [ ] **Step 5: Implement** the wiring above.
- [ ] **Step 6: Run, expect PASS**; revert `decide_core` to `bwe_estimate_bps` and watch the first test fail, restore.
- [ ] **Step 7: `cargo clippy --workspace --all-targets -- -D warnings`**, then commit `feat(lib): the mode decision reads validated capacity, not the restarted estimate (#478)`

---

### Task 3: Entry needs live motion

**Files:**
- Modify: `ghostframe-lib/src/tile/classifier.rs` (`MOTION_GAP_US`, `Classifier.last_motion_us: Option<u64>`, `motion_gap_us: u64`, `decide_inner` records motion, `decide_core` tile-mode branch)
- Modify: `ghostframe-lib/src/config.rs` (`ClassifierConfig::motion_gap_ms: Option<u32>` from `GHOSTFRAME_MODE_MOTION_GAP_MS`, accepted range 0..=1000, out of range warns and is ignored like the shares)
- Test: `classifier_decide_tests.rs`, `config.rs` tests

**Interfaces:**
- Produces: `pub(crate) const MOTION_GAP_US: u64 = 150_000;`
- In `decide_inner`: when the frame's first-pass bytes (the value pushed to `DemandWindow`, i.e. 0 for a repaint frame) are `> 0`, `last_motion_us = Some(now_us)`.
- In `decide_core`, tile mode: `let live = last_motion_us.is_some_and(|t| now_us - t <= motion_gap_us);` `enter_now && live` advances the streak; otherwise reset as for `!enter_now`. H.264 mode unchanged.

- [ ] **Step 1: Failing tests**

```rust
#[test] fn a_fade_followed_by_still_ticks_does_not_enter() {
    // capacity 2_000_000; 35 changing frames at 16_667 us whose demand
    // crosses 0.70 x capacity at frame 30; then 30 Hz still ticks for 1.5 s
    // -> mode stays TileCodec throughout
}
#[test] fn sustained_motion_above_the_line_still_enters() {
    // same demand, changing frames for 1 s -> H264 "bandwidth_short"
}
#[test] fn motion_slower_than_the_capture_rate_still_enters() {
    // 30 Hz calls, every 5th call still (24 fps content), demand above the
    // line for 1 s -> H264
}
```
- [ ] **Step 2: Failing config test** `motion_gap_ms_parses_and_rejects_out_of_range` (`"200"` → `Some(200)`; `"5000"` → `None`).
- [ ] **Step 3: Run, expect FAIL**
- [ ] **Step 4: Implement.**
- [ ] **Step 5: Run, expect PASS**; set the gap to `u64::MAX` and watch the fade test fail, restore.
- [ ] **Step 6: clippy gate; commit** `feat(lib): H.264 is entered only while motion is live (#478)`

---

### Task 4: The #478 timeline, end to end at classifier level

**Files:**
- Test: `ghostframe-lib/src/tile/classifier_decide_tests.rs`

**Interfaces:**
- Consumes: Tasks 2 and 3 (`capacity_bps`, live motion).

- [ ] **Step 1: Write** `issue_478_fade_after_idle_with_slow_recovery_stays_on_tiles`: 4 s of 30 Hz still ticks at capacity = estimate = 8.2 Mbit/s; at the fade, `bwe_estimate_bps` drops to 2.05 Mbit/s (capacity unchanged, `restart_span` true) and stays there for 1 s (recovery delayed past the 500 ms dwell, the loaded case); a 35-frame fade at 60 fps with per-frame tentative states that put the window at ~2.3 Mbit/s (measured peak, spec "Problem"); then 1.5 s of still ticks. Assert no `FrameMode::H264` at any call.
- [ ] **Step 2: Write** the control `the_same_timeline_with_the_old_inputs_enters`: identical, but `capacity_bps` set to the quartered estimate and the motion gap overridden to `u64::MAX` → enters H.264 within 0.5 s after the fade's last frame. (Proves the fixture can express the bug.)
- [ ] **Step 3: Run both; expect PASS** (Tasks 2-3 landed). Break each fix separately (capacity only; gap only) and confirm the first test still passes with one fix removed and fails only with both removed — record that in the commit body: the two fixes are independently sufficient here.
- [ ] **Step 4: Commit** `test(lib): pin issue 478's timeline at the classifier (#478)`

---

### Task 5: The repaint bit on the wire

**Files:**
- Modify: `ghostframe-protocol/src/protocol.rs` (`TileHeader.repaint: bool`, encode bit 7 of byte 2, decode masks `packed & 0x7F` before `Codec::from_u8(.. >> 1)`; `TileFragmentInputs.repaint: bool` copied into every fragment's header)
- Modify every `TileHeader { .. }` / `TileFragmentInputs { .. }` literal: `ghostframe-lib/src/transport/io_bridge/emit.rs:856`, `ghostframe-lib/src/transport/reliable_emitter/emitter.rs`, `ghostframe-lib/src/transport/drop_plan.rs`, `ghostframe-lib/src/config.rs`, `ghostframe-client-core/src/{frame_assembly,reassembly}.rs`, `ghostframe-client-core/tests/robustness.rs`, `ghostframe-e2e/tests/browserless_runner.rs`, `ghostframe-bench/benches/codec_callgrind.rs`, `ghostframe-protocol/src/lib.rs` (use `rtk proxy grep -rn "TileHeader {\|TileFragmentInputs {"` to find all; set `repaint: false`)
- Test: `ghostframe-protocol/src/protocol.rs` tests

**Interfaces:**
- Produces: `TileHeader::repaint`, `TileFragmentInputs::repaint`.

- [ ] **Step 1: Failing tests** `tile_header_round_trips_the_repaint_bit` (each codec × repaint true/false → encode/decode equal) and `the_repaint_bit_does_not_change_the_codec` (byte 2 = `0x80 | (5<<1)` decodes as `Cdf53`, `repaint == true`).
- [ ] **Step 2: Run** `cargo test -p ghostframe-protocol` → FAIL.
- [ ] **Step 3: Implement**, then fix every literal.
- [ ] **Step 4: Run** `cargo test -p ghostframe-protocol` → PASS; `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo build -p ghostframe-client-wasm --target wasm32-unknown-unknown` (or `just build-web`) builds; fuzz targets still build if `fuzz/` references the header (`cargo check --manifest-path fuzz/Cargo.toml` when it exists).
- [ ] **Step 5: Commit** `feat(protocol)!: a tile header carries a repaint bit (#478)`

---

### Task 6: The server marks the exit repaint

**Files:**
- Modify: `ghostframe-lib/src/transport/scheduler.rs` (`TileWork.repaint: bool`, `ResolvedTileWork.repaint: bool`, carried through resolution)
- Modify: `ghostframe-lib/src/transport/io_bridge/emit.rs` (TileWork creation at ~728 takes `repaint` from the bridge; fragment inputs at ~856 pass `work.repaint`)
- Modify: `ghostframe-lib/src/transport/io_bridge/frame.rs` (`FramePath.repaint_mark_left: u32`; `fn mark_next_repaint(&mut self)` sets it to 1 and queues `Control::InvalidateBaseline(1)`; `fn take_repaint_mark(&mut self) -> bool` consumes one per classified frame, read by the dispatch of that frame)
- Test: `ghostframe-lib/src/transport/io_bridge/tests.rs`

**Interfaces:**
- Produces: `IoBridge::mark_next_repaint()`, `IoBridge::take_repaint_mark() -> bool`, `TileWork::repaint`.

- [ ] **Step 1: Failing test** `a_marked_repaint_sets_the_bit_on_every_pass`: `recording_bridge()`, call `mark_next_repaint()`, commit a CDF 5/3 frame with 14 present passes on one tile (pattern of `the_tile_arm_commits_the_backends_cdf53_results…`), drain; every recorded tile datagram for that tile decodes with `repaint == true`. Then commit a second frame changing the tile: its datagrams have `repaint == false`.
- [ ] **Step 2: Failing test** `a_loss_path_resend_of_a_marked_pass_keeps_the_bit` (request a retransmit of pass 3 through the emitter; the resent bytes decode `repaint == true`).
- [ ] **Step 3: Run** `cargo test -p ghostframe-lib --lib io_bridge::tests::a_marked` → FAIL.
- [ ] **Step 4: Implement.**
- [ ] **Step 5: Run → PASS**; drop the flag in `ResolvedTileWork` and watch the refinement-pass assertion fail, restore.
- [ ] **Step 6: clippy; commit** `feat(lib): the exit repaint's tiles carry the repaint bit (#478)`

---

### Task 7: Repaint only when needed

**Files:**
- Create: `ghostframe-lib/src/transport/io_bridge/exit_repaint.rs` (pure state machine) — add `mod exit_repaint;` in `io_bridge.rs`
- Modify: `ghostframe-lib/src/transport/io_bridge/frame.rs` (handoff block ~1760-1790: replace the unconditional `InvalidateBaseline(1)` with the tracker's answer; feed `on_frame` from `classify_dirty_tiles`; `on_tile_frame` when a frame is classified TileCodec)
- Modify: `ghostframe-lib/src/transport/io_bridge/h264_refs.rs` (`h264_refs_frame_ack`: each newly decoded bit → `on_decoded(seq)`, evaluated **before** the `h264_refs_live()` early return so a late ack counts)
- Modify: `ghostframe-lib/src/transport/io_bridge/session.rs` (reset → `on_session_reset()`)
- Test: `exit_repaint.rs` unit tests; `ghostframe-lib/src/transport/io_bridge/tests.rs`

**Interfaces:**
- Consumes: Task 6 `mark_next_repaint()`.
- Produces:
  - `pub(super) enum ExitAction { NoRepaint, Repaint { marked: bool } }`
  - `pub(super) struct ExitRepaint` with `on_session_reset()`, `on_tile_frame()`, `on_enter(first_h264_seq: u32, has_dirty: bool)`, `on_frame(seq: u32, has_dirty: bool)` (while in H.264), `on_decoded(seq: u32) -> Option<ExitAction>` (returns `Some(Repaint{marked:true})` once for a late decode of a stretch that ended `NoRepaint`), `on_exit() -> ExitAction`.
  - Decision at `on_exit`: `!began_on_tiles` → `Repaint{marked: decoded}`; `decoded || dirty_during` → `Repaint{marked: true}`; else `NoRepaint`.
- Handoff: `Repaint{marked:true}` → `mark_next_repaint()`; `Repaint{marked:false}` → `InvalidateBaseline(1)` as today; `NoRepaint` → nothing. The existing log line becomes `"H264→TileCodec handoff"` with field `repaint = "none" | "marked" | "unmarked"`; a bridge counter per path (`exits_no_repaint`, `exits_marked`, `exits_unmarked`) on the `h264 refs` stat line.

- [ ] **Step 1: Failing unit tests** in `exit_repaint.rs`:
  `a_still_stretch_on_tiles_with_nothing_decoded_needs_no_repaint`; `a_decoded_picture_needs_a_marked_repaint`; `a_dirty_frame_during_the_stretch_needs_a_marked_repaint` (dirty on `on_enter` alone counts); `session_start_repaints_marked_only_if_decoded`; `a_late_decode_after_no_repaint_asks_once` (second late decode → `None`; Review Focus 4); `a_decode_from_an_older_stretch_is_ignored` (seq before `first_h264_seq`).
- [ ] **Step 2: Failing bridge test** `leaving_h264_on_a_still_screen_without_a_decoded_frame_does_not_invalidate`: drive a bridge with a GPU-path fake into H.264 after tile frames (force via `test_force` off and a forced bandwidth rule, or set `frame_mode` directly as `h264_tx.rs:1769` tests do), feed empty dirty frames, exit; assert no `Control::InvalidateBaseline` in `pending_controls`. And `…with_a_decoded_frame_marks_the_repaint` (call `h264_refs_frame_ack` with a decoded bit first; assert `repaint_mark_left == 1`).
- [ ] **Step 3: Run → FAIL**: `cargo test -p ghostframe-lib --lib exit_repaint io_bridge::tests::leaving_h264`
- [ ] **Step 4: Implement** and wire.
- [ ] **Step 5: Run → PASS**; make `on_exit` always `Repaint{marked:false}` and watch both bridge tests fail, restore.
- [ ] **Step 6: clippy; commit** `feat(lib): leave H.264 without a repaint when no picture reached the screen (#478)`

---

### Task 8: The client holds a marked tile until it is complete

**Files:**
- Create: `ghostframe-client-core/src/repaint_hold.rs`; `mod repaint_hold;` in `lib.rs`
- Modify: `ghostframe-client-core/src/reassembly.rs` (`deliver_tile`: the CDF 5/3 arm's `events.push(Event::TilePayload{..})` goes through `RepaintHold::offer`; the Solid and PalRle arms call `RepaintHold::supersede((tx,ty))` before pushing; frame-dimension changes (`accept_frame_dimensions`) and session reset call `RepaintHold::clear()`)
- Modify: `ghostframe-client-core/src/lib.rs` (`ClientCore::poll_timeout` mins in `RepaintHold::deadline()`; `on_timeout` emits `RepaintHold::on_timeout(now_us)`'s events; stats exposed where client-core's existing counters are)
- Test: `repaint_hold.rs` unit tests; `ghostframe-client-core/tests/reassembly.rs`

**Interfaces:**
- Consumes: Task 5 `TileHeader::repaint`.
- Produces:
  - `pub(crate) const REPAINT_HOLD_MAX_US: u64 = 5_000_000;`
  - `pub struct RepaintHold` with
    - `fn offer(&mut self, tile: (u8, u8), repaint: bool, new_generation: bool, pass_idx: u8, present_passes: Option<u16>, ev: Event, now_us: u64) -> Vec<Event>`
    - `fn supersede(&mut self, tile: (u8, u8))`
    - `fn clear(&mut self)`
    - `fn deadline(&self) -> Option<u64>`
    - `fn on_timeout(&mut self, now_us: u64) -> Vec<Event>`
    - `fn stats(&self) -> RepaintHoldStats { holds, released_complete, timeouts, superseded }`
- Rules: `repaint == false` → if a hold exists for the tile and `new_generation`, drop it (`superseded += 1`); return `vec![ev]`. `repaint == true` → `new_generation` starts a fresh hold (dropping any old one); store `ev` by `pass_idx`, record `present_passes` from pass 0; complete when pass 0 held and every bit of `present_passes` held → return the held events in pass order, the first with `new_generation: true` and the rest `false` (`released_complete += 1`). Timeout returns what is held, same ordering rule (`timeouts += 1`). The CDF 5/3 `TileData` variants (`Cdf53` and `Cdf53Wire`) both carry `new_generation`; rewrite it on release.

- [ ] **Step 1: Failing unit tests** (`repaint_hold.rs`):
  `a_marked_generation_is_released_whole_when_complete` (passes arrive 0, 2, 1 with `present_passes = 0b111` → nothing until the third, then 3 events in order 0,1,2, only the first `new_generation`);
  `an_unmarked_pass_flows_through`;
  `a_new_unmarked_generation_drops_the_hold` (Review Focus 3: same generation number, `new_generation = true`);
  `solid_or_palrle_content_supersedes_the_hold` (`supersede`);
  `a_hold_without_pass_0_is_released_at_the_bound` (Review Focus 2: `deadline()` = first arrival + 5 s; `on_timeout` before it returns nothing, at it returns the held passes);
  `clear_drops_everything` (Review Focus 1).
- [ ] **Step 2: Failing integration test** in `tests/reassembly.rs`: `a_marked_repaint_tile_is_acknowledged_on_arrival_but_drawn_once`: feed marked CDF 5/3 passes for one tile through `ClientCore::handle_datagram`; ACKs go out per datagram as today (poll the outbox); `TilePayload` events appear only after the last pass. And `a_frame_size_change_clears_held_tiles`.
- [ ] **Step 3: Run → FAIL**: `cargo test -p ghostframe-client-core`
- [ ] **Step 4: Implement**; expose stats on the client-core summary that already carries the CDF 5/3 coverage counters.
- [ ] **Step 5: Run → PASS**; disable the hold (`offer` returns `vec![ev]`) and watch the integration test fail, restore.
- [ ] **Step 6: Gate:** `just test-client`, `cargo clippy --workspace --all-targets -- -D warnings`, wasm crate builds. Commit `feat(client-core): hold a repaint tile until it is complete, then draw it exact (#478)`

---

### Task 9: Documentation and the full gate

**Files:**
- Modify: `docs/design/h264-transport.md` (section 1: reasons table notes the rule reads `capacity_bps`, the live-motion condition; section 7: the repaint hold), `AGENTS.md` ("Reading a live session": `capacity_bps` / `restart_span` on `mode.decision`, the handoff's `repaint=` field and exit counters, client `repaint_*` counters, `GHOSTFRAME_MODE_MOTION_GAP_MS`), `docs/superpowers/specs/2026-11-07-bandwidth-fit-mode-switch-design.md` section 2.3 (one line pointing at the new design for the exit)

- [ ] **Step 1: Update the docs.**
- [ ] **Step 2: Run** `just ci-local` → green.
- [ ] **Step 3: Run** `just containers-build` then the browserless suite: `cargo test --release -p ghostframe-e2e --test browserless_runner --test browserless_h264 -- --test-threads=1`. A scene that bails with `.expect("scene ran")` is a known flake: record its name, re-run it alone.
- [ ] **Step 4: Commit** `docs: capacity, live motion and the repaint hold (#478)`

---

### Task 10: e-ghostframe catches it (separate repo)

Repo: `/home/cedric/work/enlightenment/core/e-ghostframe`, new branch `test/478-no-h264-on-still`. Build against the `ghostframe-e-module` worktree after rebasing it on this branch (or point `-Dghostframe-lib`/`-Dghostframe-include`/`-Dghostframe-cli` at this branch's `target/release` and `ghostframe-server-capi/include`). The existing `build/` dir has a stale pkg-config cache; configure a fresh build dir with `PKG_CONFIG_PATH` at a copy of `wt/e-test-build/build-gl/test-root/.../enlightenment.pc` whose prefix points into `test-root`, and `-Denlightenment-build=/home/cedric/work/enlightenment/core/wt/e-test-build/build-gl`.

**Files:**
- Modify: `src/e_mod_main.c` (register a `gf_log_set_callback` that forwards records to the `ghostframe` eina log domain at the matching level, max level INFO; unregister on shutdown)
- Modify: `tests/ghostframe-e2e.py` (after `check(frames)`: read `enlightenment.log`; fail if any `mode.decision` line has `to=H264` and `reason=bandwidth_short` while the screen was still — concretely, fail on any `to=H264` line after the first `TileCodec` decision, since the scenario has no motion that should need H.264 at a local link)

- [ ] **Step 1:** Add the callback; confirm `mode decision` lines appear in `enlightenment.log` on a run.
- [ ] **Step 2:** Add the assertion; run it against the **old** library (`origin/master`) under load (`for j in $(seq $(nproc)); do timeout 400 sh -c 'while :; do :; done' & done`) until it fails at least once — it must be able to catch #478.
- [ ] **Step 3:** Run it against this branch's library, loaded, 10 times: 10 passes, zero `to=H264` after the first tile decision.
- [ ] **Step 4:** Commit in e-ghostframe `tests - fail when ghostframe takes a still screen to H.264`, and `module - route ghostframe's log into E's`.
