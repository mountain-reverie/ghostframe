# A still screen stays on the tile codec, and leaving H.264 never degrades it

Date: 2026-12-06. Status: draft, for approval. Issue #478.

## Problem

Measured with the e-ghostframe e2e test (Enlightenment's menu opened and
closed through `ghostframe connect`, 1024x768, local headscale), probes on
every classifier call:

1. **The estimate is quartered when motion resumes.** After more than `t_hold`
   (2 s) without sending, the idle-restart policy (`RestartPolicy`,
   `io_bridge/model_glue.rs` `model_restart_at`) calls
   `bwe.restart_from(now, 0.25 x held)` (floored at the 2 Mbit/s start rate).
   That rewrites goog_cc's own estimate, so every reader of
   `bwe_estimate_bps`, the classifier included, sees a quarter of the rate
   that feedback had validated. Observed at every resume: 27.7 -> 6.9,
   8.7 -> 2.17, 8.19 -> 2.05 Mbit/s.
2. **Demand outlives the motion.** `DemandWindow` (`tile/first_pass.rs`) sums
   first-pass bytes over a trailing 1 s; a still tick adds nothing and removes
   nothing. A 35-frame fade (0.58 s at 60 fps) sits in the window at its peak
   until ~0.42 s after its last frame. `bandwidth_short` needs `D > 0.70 x E`
   for 500 ms and 3 calls, and still ticks count toward both.
3. **Leaving H.264 repaints destructively.** On exit the bridge invalidates
   the baseline unconditionally (`frame.rs`, the H264 -> TileCodec handoff);
   every tile is resent as a new generation from pass 0, and the client drops
   the tile's exact planes and draws the coarse prefix
   (`ghostframe-client-core/src/cdf53_tile_state.rs`). The issue saw up to
   ~50 levels of error for ~400 ms on a screen that had not changed. It does
   this whether or not an H.264 picture was ever shown.

Reproduced: `TileCodec -> H264 reason=bandwidth_short dirty=0
bwe_bps=2609700`, 392 ms (12 ticks) after the fade's last changed frame,
with the machine loaded. Unloaded, 0 of 10 runs flipped but every run reached
`D/E` 0.95-1.1 and a 5-7 call enter streak; goog_cc lifting the estimate
~250 ms into the fade is what saved them. With
`GHOSTFRAME_CC_RESTART_FRACTION=1.0` the peak share fell to 0.07 (4 of 4).
In the reproduced run the exit's repaint-drain gate (1 s at 2.6 Mbit/s) then
kept the still screen in H.264 until the client left.

## Intent

A fix in depth, not a threshold. Three independent defects, each fixed where
it lives, so that no single one of them can put a still screen into H.264 or
make the picture worse on the way back:

- **G1.** The mode decision is made against what the path is known to carry,
  not against a pacing rate the restart policy chose for safety.
- **G2.** H.264 is entered only for motion that is still going on.
- **G3.** Leaving H.264 never shows a picture worse than the one on screen,
  and does no repaint at all when no H.264 picture reached the screen.

Non-goals: retuning `ENTER_SHARE` / `EXIT_SHARE` / the dwell times; changing
the restart policy's pacing behaviour (a quartered pacing rate after idle is
correct, see `model_glue.rs`); the session-start IDR.

Anti-goals (a failure even if it "works"):

- Making H.264 harder to enter for real sustained motion on a slow link
  (video, a window drag at 2 Mbit/s): the bandwidth rule must still fire there.
- A capacity figure that never comes down under real congestion: it must not
  become a way to ignore the estimator.
- A client that holds tiles forever: a repaint that cannot complete must not
  leave the screen stale indefinitely without a bound.

Constraints:

- No official release: breaking wire changes are fine. **No HELLO capability
  gate**; every client is updated in the same change.
- Four crates consume the wire: `ghostframe-protocol`, `ghostframe-lib`,
  `ghostframe-client-core`, `ghostframe-client-wasm`. The native client decodes
  CDF 5/3 either on the CPU (`Cdf53TileState`) or forwards passes undecoded to
  the GPU grid (`Cdf53GridState`); the hold (G3) must cover both, so it lives
  upstream of both, in client-core.
- `ghostframe.h` is cbindgen-generated: nothing new is `pub const` in
  ghostframe-lib.

## Approaches

Chosen by the owner: A for each part.

**Part 1, what the decision compares against.**
A (chosen): a separate *validated capacity* the bridge keeps; the restart
does not lower it; only congestion evidence does. B: suppress entry while a
restart is open. Rejected: goog_cc is still climbing for a while after the
first feedback, so the flip moves later instead of going away.

**Part 2, what counts as demand.**
A (chosen): entry requires live motion; a still tick ends the enter streak.
B: a fast-decaying average instead of the window. Rejected: one more time
constant to tune, and a fade's tail still leaks into it.

**Part 3, the way back.**
A (chosen): no repaint unless an H.264 picture was decoded since entry; when
one was, the repaint is marked on the wire and the client keeps what is on
screen for each tile until that tile's new version is complete, then swaps it
in. B: the client compares quality before drawing. Rejected: it cannot know
how good the H.264 picture was. C: send the repaint lossless in one shot.
Rejected: heavy, and it fights the 1 s repaint-drain gate on slow links.

## Design

### 1. Validated capacity (G1)

The bridge keeps `capacity_bps`, the rate feedback has shown the path to
carry, next to goog_cc's estimate. The classifier's bandwidth rule (enter,
exit, repaint drain) and the headroom guard read it instead of
`bwe_estimate_bps`. Pacing, admission, the window and the H.264 rate target
keep reading the estimate, unchanged.

Rules, applied where the bridge absorbs an estimator update (`bwe_glue.rs`,
`publish_model_window(fresh_feedback = true)`):

- **Rise:** `capacity = max(capacity, estimate)` on every update. An estimate
  above the capacity is always evidence.
- **Restart does not lower it:** `model_restart_at`'s cold restart leaves
  `capacity` untouched; it opens a *restart span* that lasts until the
  estimate is back at or above `capacity`, or until congestion evidence
  (next rule).
- **Congestion lowers it:** when the estimator reports the path pushing
  back while we are sending (a delay-based overuse decrease, a loss-based /
  loss-limited decrease, or persistent congestion, the notice `model_glue.rs`
  already logs):
  - outside a restart span: `capacity = min(capacity, estimate)`;
  - inside a restart span, the estimate was restarted from a quarter of the
    held rate, so its absolute value says nothing about the path; the
    *decrease* does. `capacity *= estimate_after / estimate_before` for that
    decrease event, and the span continues. *(Builder-check call: setting
    `capacity = estimate` here would land near the quartered value and bring
    #478 back whenever the fade's own burst trips the delay detector on a
    busy machine, which is exactly the loaded reproduction.)*

  Which goog_cc signals expose these events, and whether `BweSnapshot` needs
  a field for them, is left to the builder; the requirement is that an
  estimate *fall caused by the restart* never lowers `capacity`, and one
  caused by the path always does, in proportion.
- **Session reset:** `capacity` resets with the estimator (the
  `estimate_known` rule of the 2026-11-07 design applies to it unchanged).

Passed to the classifier as a new `AdaptationContext::capacity_bps`.
`bwe_estimate_bps` stays in the context for `mode.decision` logging.

### 2. Entry needs live motion (G2)

In `Classifier::decide_core`, tile mode: motion is **live** while a frame
with first-pass bytes was classified within the last `MOTION_GAP_US`
(150 ms). A call made when motion is not live resets `enter_started_us` and
`enter_streak`, like a call where `enter_now` is false. The enter dwell
(500 ms, 3 calls) can therefore not complete more than 150 ms past the
motion's end.

*(Builder-check call: resetting on a single still tick would break real
motion slower than the capture rate: 24 fps video at 30 fps capture gives a
still tick in five, and a window drag with uneven input gives them often. That
is the anti-goal. 150 ms is four ticks at 30 fps and covers both; it is a
`pub(crate)` constant overridable through `ClassifierConfig` like the
shares.)* The 1 s `DemandWindow` is unchanged: it
still measures how much the motion costs; it just cannot carry a decision past
the motion's end.

Unchanged: exit (a still screen still drives exit through the window
emptying), the repaint grace (`note_repaint`), the override order.

Builder note: a frame whose dirty tiles are all `Skip` (dirty set non-empty,
nothing to send) counts as still, i.e. the condition is "no first-pass bytes
this frame", not "empty slice". Settle by whichever is the same quantity
`DemandWindow::push` is given.

### 3. The way back (G3)

#### 3.1 Server: repaint only when the screen holds an H.264 picture

The bridge records, per H.264 stretch, whether the client reported any frame
of it `Decoded` (frame ack 0x0A, sent by client-core's `FrameAckWindow`; the
refs manager already counts `frames_decoded_acked`). It also records whether
the stretch began on top of a tile picture: true when the session had painted
the screen with the tile codec before entering, false for the stretch that
starts every session (`session.rs` puts a new session in H.264 before any tile
is sent). On the H264 -> TileCodec handoff:

- **The stretch began without a tile picture** (session start): repaint;
  marked (3.2) if an H.264 picture was decoded, unmarked otherwise (the
  screen is blank, so holding tiles would only delay the first picture). *(Builder-check call: the
  client's screen is blank or the IDR there; skipping the repaint would leave
  a still screen never sent, since the slow-start cushion can run out while
  the session is still in H.264.)*
- **No picture decoded since entry:** no `InvalidateBaseline`, no repaint.
  The tile picture on the client is what it was at entry, and the GPU SAD
  baseline already describes it. Any tile that changed during the stretch
  was not sent (frames were H.264), so those tiles must still be resent:
  the bridge re-dirties exactly the tiles whose content changed since entry
  (the baseline comparison does this on the next frame if the baseline is the
  entry frame's; the builder confirms or marks them explicitly).
- **A picture decoded:** repaint as today, marked (3.2).

An H.264 frame acknowledged late (decoded after the handoff) is the same as
one decoded before: the decision uses what is known at the handoff, and a
late `Decoded` for a stretch that was judged pictureless triggers the marked
repaint then. (Builder: confirm the client cannot draw an H.264 picture after
it has seen tiles of a later frame; `h264_stale` suggests it does not.)

#### 3.2 Wire: the repaint mark

A tile datagram gains a **repaint** bit: set on every pass of every tile sent
by an exit repaint (any codec). Proposed location: bit 7 of `TileHeader`
byte 2 (`codec << 1 | lz4`; codecs use values 0-5, so bit 7 is free;
`Codec::from_u8(packed >> 1)` must then mask it); the builder may choose
another free bit. `TileHeader` gains `repaint: bool`;
`fragment_tile` and every encoder site carry it. Breaking change, no gate.

The bit belongs to the *generation*: all passes of a marked generation carry
it, including retransmissions and refinement passes sent long after the
repaint. A later generation of the same tile (the screen changed) is not
marked.

#### 3.3 Client: hold a marked tile until it is complete

In client-core, upstream of both decode paths (CPU `Cdf53TileState` and the
GPU grid's undecoded forwarding), a **repaint hold**:

- A pass of a marked generation of a CDF 5/3 tile is held instead of handed
  on. When the generation is complete (pass 0 seen, and every pass its
  `present_passes` names has arrived), the held passes are released together,
  so the first draw of that tile is lossless. The screen shows the H.264
  picture for that tile until then.
- Solid and PalRle repaint tiles are exact in one datagram: no hold, drawn at
  once.
- A newer, unmarked generation of the tile supersedes the hold: the held
  passes are dropped and the new generation flows as normal (the screen
  changed; normal progressive behaviour is right).
- **Bound:** a hold that has not completed within `REPAINT_HOLD_MAX` is
  released as it stands (progressive from what has arrived). Proposed 5 s;
  the builder sets it against the stuck-entry retire (30 s) and the repaint
  drain gate (1 s) and states the choice. Counted (`repaint_hold_timeouts`).
- Acknowledgement, NACK and coverage bookkeeping run on arrival as today: the
  hold delays drawing, not acknowledging. The tail sweep must see held passes
  as received.

#### 3.4 What the user sees

- Still screen, short animation, link fine: no H.264 at all (1, 2).
- H.264 entered for real motion, no picture decoded (e.g. the stretch ended
  before the IDR arrived): back to tiles with no repaint.
- H.264 shown, then exit: each tile goes from the H.264 picture straight to
  exact, tile by tile as each completes; never through a coarse prefix.
- Session start (starts in H.264 with its IDR): the first exit is always a
  repaint, marked when the IDR was decoded, so the start is clean too; with
  nothing decoded it is progressive over a blank screen, as today.

### 4. Observability

- `mode.decision` gains `capacity_bps` and `restart_span` (bool); the
  reasons are unchanged.
- The H264 -> TileCodec handoff log line says which path it took:
  `repaint=none` (no picture decoded) or `repaint=marked`, with the tiles
  re-dirtied in the first case.
- A bridge counter for exits by path; client-core counters
  `repaint_holds`, `repaint_released_complete`, `repaint_hold_timeouts`,
  `repaint_hold_superseded`, on whatever summary line client-core already
  emits.
- `docs/design/h264-transport.md` sections 1 and 7, `AGENTS.md` (the
  live-session notes) and the 2026-11-07 design's section 2.3 are updated
  where they describe the exit repaint or the estimate the rule reads.

### 5. Testing

Every new test is checked by breaking the code it guards and watching it fail
(AGENTS.md, "Testing habits").

- **Classifier unit tests** (`classifier_decide_tests.rs`):
  - G2: a demand window held above 0.70 x capacity by a fade, followed by
    still ticks, never enters; the same window with changing frames does;
    24 fps motion at 30 fps calls (a still tick in five) above the line
    still enters.
  - G1: with `capacity_bps` high and `bwe_estimate_bps` quartered, the rule
    uses capacity (no entry); with capacity lowered, it enters.
- **Capacity unit tests** (pure state machine, like `RestartPolicy`): rise;
  restart holds; restart span ends at recovery; congestion outside a span
  lowers it to the estimate, inside a span by the decrease's ratio only;
  session reset.
- **Timeline test** reproducing #478 at classifier level: 4 s still, a
  35-frame fade at 60 fps, 30 Hz still ticks, the estimate scripted through a
  cold restart at fade start with recovery delayed past 500 ms (the loaded
  case). Must not enter. Must enter for the same timeline when the fade runs
  for 2 s at a demand above 0.70 x capacity.
- **Bridge tests:** the handoff takes `repaint=none` with no `Decoded` frame
  acks and `repaint=marked` with one; the session-start stretch always
  repaints, marked when a picture was decoded and unmarked otherwise (3.1); the
  late-`Decoded` case, session-start stretches included: a late decode after
  an unmarked exit owes one marked repaint; marked tiles
  carry the bit on every pass including a loss-path retransmission.
- **Protocol tests:** round trip of the repaint bit; a fuzz/corpus update if
  the tile header has one.
- **Client-core tests:** hold until complete then one lossless draw; Solid /
  PalRle not held; supersede by a newer generation; the bound releasing a
  hold; acknowledgements and the tail sweep unaffected by the hold. Exercised
  through both the CPU decode path and the GPU-forwarding path's interface.
- **Browserless scene** (where the harness can host it): an H.264-to-tile
  exit with the mark, asserting no frame draws a tile worse than the frame
  before it.
- **e-ghostframe e2e** (separate repo): route the library's logs into E's
  log (`gf_log_set_callback`) and assert no `to=H264` decision on a still
  screen, plus the existing pictures. Run it loaded (the reproduction needed
  all cores busy) several times before calling it fixed.
- `just ci-local` green; the wasm client builds (it is easy to miss).

## Left to the builder

- Which goog_cc signals constitute "congestion evidence" for G1 and how they
  reach `capacity_bps` (section 1).
- The repaint bit's exact location if bit 7 of byte 2 is not free in practice.
- `REPAINT_HOLD_MAX` (section 3.3).
- How the no-picture exit makes sure tiles changed during the stretch are
  resent (section 3.1).
- Crate placement of the hold inside client-core, as long as it is upstream
  of both decode paths.
