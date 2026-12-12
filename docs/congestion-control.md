# How the send rate is chosen

The server sends at a rate taken from a bandwidth estimate. The estimate is
goog_cc, the Google Congestion Control algorithm of libwebrtc, in a Rust port
that the server drives from its own acknowledgements. quinn's congestion
controller is replaced by a thin window derived from that estimate. A token
bucket paces first sends and retransmissions to the estimate. This document
follows the signal from the wire to the consumers: feedback into goog_cc,
probing, the published estimate, then everything that reads it.

Contents:

1. [The layers](#1-the-layers)
2. [Feedback into goog_cc](#2-feedback-into-goog_cc)
3. [Probing](#3-probing)
4. [The published estimate](#4-the-published-estimate)
5. [Admission: the bucket and the depth gate](#5-admission-the-bucket-and-the-depth-gate)
6. [quinn's window: the model controller](#6-quinns-window-the-model-controller)
7. [How the estimate is used](#7-how-the-estimate-is-used)
8. [Idle restart and cold start](#8-idle-restart-and-cold-start)
9. [Diagnostics](#9-diagnostics)

Related: [repair.md](repair.md) (the ledger that supplies the loss signal),
[architecture.md](architecture.md), [codecs.md](codecs.md),
[design/h264-transport.md](design/h264-transport.md) (sections 4, 5 and 10:
the H.264 rate, probing and acked-reference recovery), and the field lists in
[../AGENTS.md](../AGENTS.md) ("Reading a live session").

## 1. The layers

From the application down:

| Layer | Where | Role |
|---|---|---|
| Consumers | `scheduler.rs`, `io_bridge/h264_rate.rs`, `tile/classifier.rs` | Spend the budget: tile passes, H.264 frames, the frame-mode decision. |
| Admission | `admission.rs`, `io_bridge/pacing.rs` | One token bucket, refilled at `R = estimate / payload_fraction`, plus a depth gate on quinn's datagram FIFO. This is the pacer. |
| Estimator | `transport/bwe/` (`BweWrapper`, `GoogCcDriver`) | goog_cc, the growth gate, the estimate ceiling, the probe meter. Publishes the bandwidth estimate. |
| quinn window | `model_controller.rs` (`ModelController`) | quinn's `Controller`: a window `G x R x RTT_eff` that bounds bytes in flight. It does not react to ordinary loss or grow on ACKs. |

There is **one** rate authority: goog_cc. Admission paces to it, and quinn's
window is derived from the same figure, so the two cannot disagree. There is
no `cwnd / srtt` term anywhere (`admission_rate`). The estimator is told about
losses through the transmission ledger ([repair.md](repair.md#2-the-transmission-ledger)),
not through quinn, so quinn's controller ignores them: it must not be told
twice.

Fixed numbers (`bwe/googcc.rs`, `bwe/mod.rs`): the estimator starts at
`BweWrapper::INITIAL_BPS` (2 Mbit/s) and is bounded to `MIN_BPS` (200 kbit/s) ..
`MAX_BPS` (200 Mbit/s). goog_cc's `pacing_factor` is `PACING_FACTOR` (1.0, not
libwebrtc's 2.5), so its own pacer rate equals the estimate. That pacer rate is
published as `pacer_rate_bps` for observability only; admission reads the
estimate.

### 1.1 What the goog_cc fork changes

`goog_cc` is pinned `=0.1.4` and patched in the root `Cargo.toml`
(`[patch.crates-io]`) to a fork at one revision. Relative to 0.1.4 the fork has
two commits:

1. **ALR start from the caller's clock.** Upstream stamped the start of an
   application-limited region (ALR) with the wall clock and compared it with the
   caller's send timestamps in `probe_controller`, so periodic ALR probing
   depended on real time. The fork stamps it from the send time.
2. **`loss_based_state()`.** A read-only accessor and an exported
   `LossBasedState`, so the driver can tell whether the loss-based estimator is
   holding the estimate down (`LossState`: `DelayBased`, `Increasing`,
   `IncreasingWithPadding`, `Decreasing`). It steers one thing: the H.264 spike
hold, which `IoBridge::h264_rate_step_refs` releases early when the state is
limited ([4.3](#43-the-spike-hold-h264-consumer)). Otherwise it is counted
(`loss_state`, `ceiling_reseeds_down_loss_limited`).

The fork is two commits on 0.1.4: `1835cfa` (the ALR start from the caller's
`send_time_ms`) and `14eb7a1` (the loss-based state read-only), which is the
revision the patch pins. Two comments in the root `Cargo.toml` are stale: the
one on the `goog_cc` pin says the fork is "0.1.4 plus one commit", and the one
above `[patch.crates-io]` says "that one change". Both describe only the first
commit.

The driver configures goog_cc (`GoogCcDriver::new`): ALR probing on
(`requests_alr_probing`), repeated initial probing on
(`enable_repeated_initial_probing`), the loss-based estimator v2 with its
`not_increase_if_inherent_loss_less_than_average_loss` guard **off**
(`loss_based_bwe_v2`: with it on, steady random loss froze the estimate low), an
acknowledged-rate window of 300 ms set by time (`acked_rate_window`), and
`feedback_only: true`, so goog_cc derives RTT and loss from the feedback it is
given. goog_cc is never given a `NetworkStateEstimate`, so its network-state
probes never run. Headroom is found by the start-up ladder, the repeated
initial probes, ALR probes and, for H.264, the application's own probes.

## 2. Feedback into goog_cc

`GoogCcDriver::update` is called once per loop turn that drained at least one
acknowledgement (`io_bridge.rs`). Each acknowledged transmission becomes an
`AckArrival`:

| Field | Source |
|---|---|
| sequence number | the transmission's `bundle_seq`, unwrapped past the `u32` wrap (`SeqUnwrap`) |
| send time | the transmission's `depart_us` (when it left quinn's FIFO), in the emitter's clock, full width. Not `emit_us`: the delay signal should measure the path, not the host's queue. |
| receive time | `arrival_us` from the ACK, the client's monotonic clock in microseconds modulo 2^32, unwrapped by `UsTimeline` (serial arithmetic; right while ACKs come less than about 35 minutes apart); floored to whole milliseconds at the goog_cc boundary (`receive_timestamp`); the wire keeps the microseconds |
| size | wire bytes of the transmission (payload, headers, bundle frame; no UDP/IP framing) |
| probe tag | the `ProbeTag` of the first record, from the cache that holds it ([3](#3-probing)) |

The two clocks have an arbitrary offset; goog_cc only takes differences of
send times and of receive times, so the offset cancels. Only the server's send
series is floored against the feedback time, never the client's, for that
reason (`update`).

A late ACK (a transmission already declared lost) is **not** fed as a delivery:
it was already reported lost or withdrawn, and its arrival time reflects the
stall.

### 2.1 Losses

Losses come from the ledger, but only the ones a client report confirms
(`LossConfirmer`; [repair.md](repair.md#25-what-the-verdict-does)). A confirmed loss
becomes a `PacketResult` with no receive time. Rules:

- A loss reaches goog_cc only inside a feedback that carries at least one
  acknowledgement (`update` returns early on empty `records`: goog_cc panics on
  a report with only losses). `pending_losses` holds them until then, capped at
  `MAX_PENDING_LOSSES` (4096).
- `retract_late_acked_losses` withdraws a pending loss whose transmission was
  acknowledged late.
- Probe padding and datagrams that departed inside a probe window are withheld
  (`in_probe_burst`): the window overshoots the link by design.
- Each loss carries its own unwrapped sequence number, or the loss-based
  estimator would key all losses to sequence 0 and count at most one per
  observation.
- `data_in_flight` is `ReliableTileEmitter::bytes_in_flight`: the tile cache,
  plus the H.264 cache, plus the probe pads, so goog_cc's
  congestion-window pushback has something to push against.

### 2.2 Time discipline (issue #508)

goog_cc weights a link-capacity update by `exp(-(at_time - last) / 10 s)`. A
backwards step makes that weight exceed one, the capacity goes negative, and
`DataRate::from_bits_per_sec_float` asserts and kills the session. Two rules
keep the times goog_cc stamps its rate updates with non-decreasing:

- **`prime`.** goog_cc applies the constructor's initial constraints, which
  carry `at_time = 0`, in its first `on_process_interval`. By default that ran
  *after* the first feedback; a first ACK that came late (a Firefox session
  saw 16 s) had already stamped the capacity tracker with `now`, and the
  constraints then stepped it back to zero. `prime` runs the first process
  interval before anything else (in `update`, and in `reseed`).
- **`ctl_time`.** Every feedback, process-interval and reseed time passes
  through it and is raised to the latest time already given. The feedback time
  is first floored at the batch's own latest send stamp so no derived RTT is
  negative. Each raise increments `ctl_clock_regressions` and logs a warning at
  powers of two. A non-zero count means a bug upstream of the driver; the clamp
  only keeps the session alive. A large raise reads to goog_cc as a long RTT, so
  the rate is cut through its RTT back-off, which fails safe. Send stamps
  (`on_sent_packet`) are not clamped: goog_cc only takes differences of them.

### 2.3 Path RTT as a bound

quinn's smoothed RTT is recorded (`note_path_rtt`) but **never** fed to the
controller. goog_cc derives its own RTT from the feedback, which includes the
client's ACK batching delay and so bounds how fast it can react. quinn's RTT is
used for plausibility and queue checks: a derived RTT above `10 x path RTT +
1 s` counts as `implausible_rtt_samples` (the two clocks do not share an
epoch), and the standing-queue test ([4.2](#42-the-estimate-ceiling)). It also
sizes the estimate ceiling's window (`W = max(4 x srtt, 150 ms)`) and the
ACK-gap test that reads that window (`ack_gap_is_stall`).

## 3. Probing

A probe cluster is a burst sent at a target rate for a short window. goog_cc
measures what arrives and raises the estimate if the link carried it.

### 3.1 goog_cc's clusters

`ProbeController` asks for clusters through `NetworkControlUpdate`:

- **Start-up ladder**: clusters at `p1` (3) and `p2` (6) times the start rate,
  asked for together at the start (`BweStats::first_probe_targets_bps` records
  the first four targets).
- **Repeated initial probing**: re-probes about every second for the first few
  seconds, because the t=0 ladder is requested before the first frame has been
  captured and the windows close empty (`enable_repeated_initial_probing`).
- **ALR probing**: every 5 s at the earliest (`alr_interval`, scale 2), when
  goog_cc's ALR detector sees the sender application-limited. A tile-mode screen
  is application-limited most of the time, so these re-measure capacity. A
  rate-capped H.264 stream at 0.8 x the estimate refills the detector's 80 %
  budget as fast as it spends it, so goog_cc does not reliably see it as
  application-limited; for H.264 the application probes itself ([3.3](#33-the-applications-own-probes-h264)).

Requests are queued (`pending_probe_requests`, at most
`MAX_PENDING_PROBE_REQUESTS` = 4, oldest dropped) and converted out of goog_cc's
units at the module boundary (`ProbeRequest`). The duration is floored at three
scheduler ticks (`MIN_PROBE_TICKS` x `SCHEDULER_TICK_INTERVAL_US` = 100 ms): a
tick hands a whole frame to quinn at one instant, so a shorter window holds one
burst and goog_cc rejects it with a send interval of 0. `min_bytes` is
`target_rate x duration`.

### 3.2 The window

`open_probe_window_for_burst` claims a pending request at the moment a frame
drain with real work is about to run (`emit_via_scheduler`), so the burst lands
inside the window. While a window is open (`ActiveProbe`), admission's rate
becomes the probe's target rate ([5](#5-admission-the-bucket-and-the-depth-gate))
and the model window carries it ([6](#6-quinns-window-the-model-controller)).
Records emitted in it carry a `ProbeTag` (`id`, `min_probes`, `min_bytes`,
`bytes_sent_before`), and a tagged record travels alone in its bundle, so the
cluster's packet and byte counts mean the same to both ends. One window is open
at a time. It closes at its duration (`poll_probe_window`) and is counted
`probes_completed` or `probes_abandoned` according to whether it reached
`min_probes` and `min_bytes`.

On the **tile path** a window is filled only by real frame content; no padding
is sent. An idle link legitimately under-fills it, and goog_cc discards an
under-filled cluster. A session that never emits never probes. The ledger gives
H.264 probe material patience ([repair.md](repair.md#23-loss-rules)).

### 3.3 The application's own probes (H.264)

For H.264 the server starts clusters of its own (`h264_start_app_probe`,
`io_bridge/h264_rate.rs`), with ids from `APP_PROBE_ID_BASE` (10^9), a range
goog_cc never issues:

- every `APP_PROBE_INTERVAL` (5 s), the first look after the start-up ladder;
- the first probe of a chain, below `APP_PROBE_FIRST_BELOW_BPS` (4 Mbit/s), is
  `APP_PROBE_FIRST_MULTIPLE` (2.5) times the published estimate
  (`BweSnapshot::bitrate_bps`, read by `h264_start_app_probe`) for
  `APP_PROBE_FIRST_DURATION` (65 ms); every other probe is
  `APP_PROBE_CHAIN_MULTIPLE` (2) times for `APP_PROBE_DURATION` (100 ms);
- the chain continues, 400 ms after the last (`APP_PROBE_CHAIN_GAP`), while
  the estimate reached `APP_PROBE_CHAIN_RATIO` (0.7) of the last target, up to
  `APP_PROBE_CHAIN_MAX` (4);
- the window is shortened so padding can fill it (`PAD_MAX_BYTES` 384 KiB,
  `PAD_MAX_ESTIMATE_SECS` 0.3 s, `PAD_MARGIN` 1.2); one that would be under
  `APP_PROBE_MIN_DURATION` (15 ms) is skipped and counted
  (`app_probes_skipped`).

Two mechanisms fill a window for H.264:

- **Probe raise.** While a window is open, P frames are planned at
  `RATE_SHARE` times the window's rate and tagged into the window, at most
  `RAISE_MAX_FRAMES` (3) per window, so real frames carry part of the burst.
  It is paused after a cut, while the path shows reordering, and for
  `RAISE_LOSS_PAUSE` after a raised frame or probe pad was judged lost. It is
  always on for an acked-reference stream.
- **Padding.** Copies of an acknowledged P-frame fragment (at least
  `PAD_MIN_TEMPLATE_BYTES` = 600) under new record ids, flagged
  `FRAME_FLAG_PAD`, top up the shortfall (`h264_probe_pad`). Not sent within
  `PAD_QUIET_AFTER_CUT` (3 s) of a rate cut, or when an IDR is pending or due.
  The client acknowledges and discards pads. They are never resent. After
  padding, the estimate ceiling is held off for `PAD_CEILING_HOLD` (1 s)
  (`hold_ceiling`): the burst spends the whole grant while its acknowledgements
  are still a round trip away, and the ceiling would read a saturated sender
  with nothing acknowledged.

Details, constants and the measurements behind them are in
[design/h264-transport.md](design/h264-transport.md) section 5.

### 3.4 The probe meter

goog_cc measures each cluster in `ProbeBitrateEstimator`, but publishes the
result only through its target, where the loss-based controller can cap it in
the same feedback. The growth gate must know what the probe *measured*, so
`ProbeMeter` (`bwe/probe_meter.rs`) reads the same acknowledgements by the same
rule, once per feedback, in receive order:

- a cluster is read when at least `MIN_SHARE_PCT` (80 %) of its `min_probes`
  packets and `min_bytes` are acknowledged;
- the send and receive spans are each positive and at most `MAX_SPAN_US` (1 s);
- the send rate leaves out the last-sent packet, the receive rate the
  first-received one;
- receive over send above `MAX_RATIO` (2) is a clock artefact: no result;
- the result is the lower of the two rates, and when the receive rate is under
  `SATURATED_RATIO` (0.9) of the send rate the link was saturated and the
  result is `TARGET_UTILISATION` (0.95) of the receive rate;
- a cluster whose last arrival is over a second old is forgotten.

A result is *proved* to the growth gate (`growth_probe_proofs`,
`growth_probe_proved_max_bps`).

## 4. The published estimate

goog_cc's raw target (`estimate_bps`) is not what consumers read. They read
`BweSnapshot::bitrate_bps`: the raw target passed through the growth gate and
then bounded by the estimate ceiling. Admission, the H.264 rate target, the
frame-mode classifier, the base-rise check and the spike hold all read the
published value. goog_cc's raw target is read only by the lift-survival
counters.

### 4.1 The growth gate (D1)

`GrowthGate` (`bwe/growth_gate.rs`) applies while the sender is **not
saturated**. Decreases pass at once. A rise is free up to the highest rate
*proved* in the last `PROVED_WINDOW_US` (10 s). Above that, the published value
grows at most `UNPROBED_GROWTH_PER_S` (3 %) of itself per second, unless a probe
result lets it through. Growth credit accrues only on a feedback, and a gap
longer than `MAX_GROWTH_STEP_S` (0.5 s) counts as 0.5 s, so an idle or a
blackout earns no credit.

A rate is proved by what a probe cluster measured (`ProbeMeter`), by being
published while saturated (bounded by the ceiling), or by a restore after a
base-RTT rise (`restore`). Rises up to a proved rate are free: the way back
after a cut.

Why: goog_cc, with the pacer at the estimate, grew its estimate about 8 % per
second on one seed in ten of the 2 Mbit/s step-up scene, to 1.5 times the
acknowledged rate, with nothing to refute it, because a stream sent at 0.8 x
the estimate stays at or under the link. libwebrtc's own
`no_bitrate_increase_in_alr` does nothing here for the same reason. A hard hold
above the proved rate removed the overshoot but slowed the step-up median from
1.1 s to 5.7 s; the 3 % limit stops the overshoot seeds and lets ordinary drift
(about 2 % per second) through. The measurements are in
[design/h264-transport.md](design/h264-transport.md) section 5 and the module
doc of `bwe/googcc.rs`.

Outcomes: `growth_held_feedbacks` (the limit bound), `growth_free_recoveries`,
`growth_held_max_ratio_pct`. A zero `growth_held` on a run meant to be limited
says the gate never engaged. A saturated sender is not gated, and before the
first ceiling reading the gate is off but proves nothing.

### 4.2 The estimate ceiling

`EstimateCeiling` (`bwe/ceiling.rs`) bounds the estimate by what the path was
measured to carry. goog_cc's delay detector can miss a queue that hides its
depth from a delay gradient (CoDel drops from a standing queue, so the gradient
is a sawtooth), and the estimate then rides at its additive-increase limit of
1.5 x the acknowledged rate.

- `ceiling = K x A`, `K = 1 / AIMD_BACKOFF` (`HEADROOM`, 1/0.85), `A` the
  acknowledged rate in wire bytes over a window `W = max(4 x srtt, 150 ms)`
  (`WINDOW_SRTTS`, `WINDOW_FLOOR_US`).
- It applies **only while the sender was saturated**: over the same window,
  shifted back one round trip, it spent at least `SATURATION` (0.9) of the
  tokens the bucket granted. A sender with nothing to send (a static screen)
  would otherwise clamp the estimate to a rate the application chose.
  `RATE_SHARE` (0.8) is asserted below `SATURATION` at compile time.
- What counts as spent: tokens put on the wire, plus, with a queue standing, the
  bank a pass forfeited to quinn's window (`model_note_gated_pass`). Counted
  without a queue, a window that binds on the ACK clock made 95 % of a CBR
  stream's readings saturated.
- No ceiling before a full window of history exists.
- A window holding an ACK gap longer than both the RTT and a quarter of the
  window (`ack_gap_is_stall`) measures the stall, not the path. With no queue
  standing, the reading is set aside and the last good bound stays
  (`ceiling_reads_held`).
- **Standing queue** (`standing_queue`): quinn's smoothed RTT above
  `QUEUE_RTT_RATIO` (1.25) x its least over `MIN_RTT_SPAN_US` (10 s), and at
  least `QUEUE_MIN_EXCESS_US` (5 ms) above it.
- **Following the ceiling** (`follow_ceiling`, at most once per window): when the
  estimate is above the ceiling by more than `FOLLOW_TOLERANCE` (2 %), goog_cc is
  *reseeded* down to it through `on_target_rate_constraints`
  (`ceiling_reseeds_down`). When it is below, the sender is saturated and the
  path delivered at least `AIMD_BACKOFF` of what was offered, and no queue
  stands, goog_cc is reseeded up (`ceiling_reseeds_up`). A down-reseed is skipped when
  the window holds an ACK-gap stall (`ceiling_reseeds_skipped_gap`): the bound
  is still published, but goog_cc is not told to continue from a measurement
  of the gap. Lifts are judged one
  feedback and one second later (`ceiling_lifts_undone`,
  `ceiling_lifts_undone_1s`): goog_cc's loss-based estimator undoes most of
  them while it is in a limiting state, so this is counted and not acted on.
- **Payload fraction**: countable bytes per token billed (0.82 to 0.86
  measured), `[0.5, 1.0]`. Admission divides the estimate by it. Without the
  division `K x A` fell under the estimate whenever the fraction was under 0.85.

### 4.3 The spike hold (H.264 consumer)

A probe that finds headroom makes goog_cc set the estimate to the probe's
result and pull it back to 1.5 x the acknowledged rate within a few hundred
milliseconds. `RatePolicy` (`io_bridge/h264_rate.rs`) treats the published estimate as it
arrives (`snap.bitrate_bps`, before the policy's EWMA smoothing; here
"unsmoothed estimate", not the goog_cc raw target of
[section 4](#4-the-published-estimate)) above `SPIKE_RATIO` (1.5) times the
smoothed one as a jump and computes its
target from it for `SPIKE_HOLD_IN_PLACE` (2 s), so the stream is sent at the
probed rate long enough for the ACKs to confirm it. The hold is let go early
when the unsmoothed estimate falls below the pre-spike smoothed value, or below
`SPIKE_RELEASE_FRACTION` (0.85) of the spike while goog_cc is loss-limited or
has had a standing queue for 400 ms (`SPIKE_QUEUE_PERSIST`); that is
`distress = loss_state.is_limited() || queue_persists` in
`IoBridge::h264_rate_step_refs`. The hold is a property of the H.264 rate
policy, not of the published estimate.

### 4.4 Restores

When the base RTT rises (a route change) the model window holds the flow to
`W / srtt` below its rate, so the acknowledged rate says nothing about the path.
`BaseRise` (`model_controller.rs`) remembers the largest acknowledged rate seen
while the flow was not stale, and when the window has re-learned a base RTT more
than `BASE_RISE_RATIO` (1.25) higher and the estimate is below that peak,
`restore_from` reseeds goog_cc to the peak, marks it proved, and holds the
ceiling off for a window plus a round trip. It restores the acknowledged rate,
not the earlier estimate, because the estimate overshoots the link.

## 5. Admission: the bucket and the depth gate

Everything that leaves for quinn is billed against one bucket
(`AdmissionBucket`, `admission.rs`; the pump is `pump_admission`).

**Rate.** `admission_rate`:

```text
R = max( E / f , probe_target / f , one datagram per tick )
```

`E` is the published estimate, `f` the payload fraction (the estimate counts
goog_cc's bytes; the bucket also bills framing and control datagrams), and the
floor is one MTU-sized datagram per 33.3 ms tick
(`SCHEDULER_TICK_BUDGET_FLOOR_DATAGRAMS`), so a tile can always make progress.
The term that set `R` (`Pacer`, `Probe`, `Floor`) is tagged on departures so
the delivery sampler does not read pacer-limited samples as the path's.

**Bucket.** Refilled by elapsed time at `R`; banks at most
`burst_cap = max(2 x MTU, R x BURST_WINDOW)` (33.3 ms). A falling `R` shrinks
what is banked, so a cut takes effect at once. The first refill starts full.
`try_take` never goes into debt. `charge` (H.264 frames and control datagrams,
which are not queued behind tokens) may go into debt, bounded by one burst cap:
a debt is repaid before anything is granted, so ungated bursts freeze the gated
classes for at most one tick afterwards.

**Priority.** Strict, highest first (`AdmitClass::PRIORITY`): NACK repair,
retransmission by timer, critical tier (passes 0-3 and priority tiles),
refinement tier (passes 4 and up). A class that cannot afford its next datagram
stops; lower classes do not jump ahead (`pull_in_priority`). FEC repair rows are
admitted as `Critical` bytes.

**Depth gate.** quinn's datagram FIFO is 16 MiB deep, and nothing else read how
full it was; an excess integrated into seconds of lag. A datagram is admitted
only while quinn's FIFO holds less than `D_target = max(1 MTU, R x
QUEUE_TARGET)`, `QUEUE_TARGET` = 10 ms. The check precedes every send. Work that
cannot be admitted stays where it can still be superseded: in the scheduler, the
NACK list or the loss queue.

**Scheduler budget.** The tile scheduler's budget for a pass is
`min(tokens, max(D_target - depth, 1 MTU))` in wire bytes (the scheduler is told each item's
header and framing overhead). It splits it between the priority and refinement
queues by `refinement_bandwidth_fraction` (default 0.2, adjusted by
`maybe_adjust_refinement_fraction`; a queue that is empty hands its share to the
other). An item that crosses the budget is still sent.

A pass that stopped at the depth gate with a backlog drops the bank
(`forfeit_bank`), but only when `model_window_limit_is_load()` is true (quinn's
round trip has not outgrown the window, `srtt <= G x RTT_eff`): tokens quinn could not take must not become a burst when the
window next opens. The bucket's cumulative grant and spend go to the estimator
at the end of every pass (`note_admission`); that is the saturation signal.

## 6. quinn's window: the model controller

quinn builds a controller per connection from `ModelControllerFactory`; all of
them read one `ModelCell` shared with the bridge. The window:

```text
W = max( 4 x MTU , ceil( R_w x (min_rtt + max_ack_delay) x G ) )
```

- `R_w` is the rate in billed bytes per second, or, while a probe window is
  open, the probe's rate over `RTT_eff` at gain 1 (so a probe at or below the
  link rate is never clipped, one above it is, which is correct).
- `min_rtt` is the **windowed minimum of the smoothed RTT** over `RTT_WINDOW`
  (3 s, two buckets), not quinn's `min_rtt`, which never rises: after a route
  change or a competitor's queue that would hold the flow to `W / srtt << R`
  for the rest of the connection. `max_ack_delay` is `MAX_ACK_DELAY` (5 ms).
- `G` is `ModelSettings::gain`, default 2: slack for the ACK clock and for the
  estimate rising between updates. It also bounds the queue a wrong estimate can
  build at the bottleneck, to about `(G x R_w / C - 1) x RTT_eff`.
- Before the first RTT sample the window is `INITIAL_WINDOW_MTUS` (10) datagrams.
  The floor is `MIN_WINDOW_MTUS` (4).
- The controller does not grow or shrink on ACKs. Its one loss reaction is
  **persistent congestion**: every packet of a PTO-scaled span lost means the
  estimator may be blind (it learns nothing from ACKs that do not arrive), so the
  window drops to 4 MTU until the estimator next hears feedback
  (`ModelCell::publish` with `fresh_feedback`). It is logged as
  `model: persistent congestion` and noted for the capacity tracker.

The bridge publishes `R_w` and `G` after each estimator update, when a probe
window opens or closes, and when a restart begins (`publish_model_window`).

**Capacity tracker.** `CapacityTracker` is the highest estimate the path has
shown, lowered only by congestion evidence: a fall of the estimate counts unless
the growth gate bound on that feedback (the gate is the one app-side source of a
fall that is not about the path), or persistent congestion was reported. An idle
restart resumes the estimate low and leaves the capacity alone; inside a restart
span a congested fall lowers capacity proportionally, and a span that does not
recover within `RESTART_SPAN_MAX` (3 s) closes at the highest estimate it saw.
The frame-mode classifier reads this capacity, not the raw estimate.

## 7. How the estimate is used

### 7.1 Tile mode

Admission's `R` and the scheduler budget ([5](#5-admission-the-bucket-and-the-depth-gate)).
First sends, NACK repair and retransmissions compete for the same tokens, with
repair first. Repair rows are billed too, so FEC overhead does not make the
sender look unsaturated ([repair.md](repair.md#8-accounting)).

### 7.2 H.264

`RatePolicy` (`io_bridge/h264_rate.rs`; design in
[design/h264-transport.md](design/h264-transport.md) section 4).

- **Target**: `clamp(RATE_SHARE x E, RATE_FLOOR_BPS (300 kbit/s), RATE_CAP_BPS
  (50 Mbit/s))`, with `E` the published estimate smoothed by an EWMA of time
  constant `EWMA_TAU` (250 ms), and `RATE_INITIAL_BPS` (4 Mbit/s) before any
  estimate. `RATE_SHARE` is 0.8 so the stream never looks saturated to the
  ceiling.
- **FEC overhead**: the encoder is told `target / (1 + rho)`, `rho` from
  `Rho` clamped at `RHO_MAX` (0.5), so source plus repair stays at the share.
- **Candidate**: adopted when it moved more than `MOVE_FRACTION` (10 %) from the
  last one or every `CANDIDATE_REFRESH` (1 s), at most every `EVAL_MIN_INTERVAL`
  (250 ms).
- **Applied in place** (`step_in_place`, no reopen, no IDR, no GOP): a fall of
  `APPLY_MOVE_FRACTION` (10 %) or a rise of `APPLY_RISE_FRACTION` (15 %), never
  twice within `APPLY_MIN_INTERVAL` (250 ms). Each re-send of the rate buffers
  costs the encoder a short dip. A fall of more than `DROP_FRACTION` (30 %) from
  the highest rate applied in `CUT_LOOKBACK` (1 s) is a **cut**: it starts a
  3 s quiet period with no padding.
- **Spike hold** and **probe raise**: [4.3](#43-the-spike-hold-h264-consumer) and
  [3.3](#33-the-applications-own-probes-h264).
- **Plan caps**: every frame is planned under a `RateTarget`: bits per second, a
  P-frame cap of 3 average frames, an IDR budget of 0.25 s of the rate with a
  32 kB floor, and the VBV. The caps are soft and observed
  (`frames_over_cap`, `max_cap_ratio_pct`).

H.264 frames are *charged* to the bucket rather than gated by it.

### 7.3 Frame mode

The tile-or-H.264 decision (`tile/classifier.rs`; described in
[codecs.md](codecs.md)) compares the tile codec's first-pass demand with the
path capacity from the `CapacityTracker` ([6](#6-quinns-window-the-model-controller)):
enter H.264 when demand stays above `ENTER_SHARE` (0.70) of capacity for 500 ms
(`bandwidth_short`), leave when it stays below `EXIT_SHARE` (0.40) for 1 s and
the exit repaint would drain within `REPAINT_DRAIN_MAX_US` (1 s)
(`bandwidth_fits`). Entering also needs live motion: a frame with first-pass
bytes within `MOTION_GAP_US` (150 ms, `GHOSTFRAME_MODE_MOTION_GAP_MS`). Each
dwell is hybrid: the wall-clock time and a streak of consecutive evaluations
(3 to enter, 30 to leave) must both be met.

The headroom guard (`headroom_guard_engaged`) forces H.264 when `capacity_bps`
from the capacity tracker (which equals the estimate before the first feedback)
stays below `HEADROOM_ENTER_BPS` (2 Mbit/s) for 500 ms and 3 evaluations, and
releases when it stays above `HEADROOM_EXIT_BPS` (3 Mbit/s) for 1 s and 3
evaluations. Between the two it keeps its state. It also releases once the
capacity is back at or above the enter threshold and the screen has been idle
for `HEADROOM_IDLE_RELEASE_US` (2 s), because a static screen cannot raise the
estimate.

Until the estimate has left its initial value and moved since the session reset
(`estimate_known`), the rule holds the current mode (`estimate_unknown`:
`if !ctx.estimate_known || ctx.bwe_estimate_bps == 0`, return the previous
mode). Every session after the first since the daemon started begins in H.264
(`fire_session_reset`), so in practice the rule holds H.264 at the start of
those sessions; the first session begins in tiles.
`GHOSTFRAME_MODE_ENTER_SHARE` and `GHOSTFRAME_MODE_EXIT_SHARE` move the shares
(the exit must stay below the enter, or both are ignored).

## 8. Idle restart and cold start

**Cold start.** The first refill starts the bucket full. The estimator starts at
2 Mbit/s; goog_cc's ladder probes at 3 x and 6 x ([3.1](#31-googccs-clusters)),
claimed by the first frame drain that has real content. With no feedback yet the
policy below does nothing (`samples_seen == 0`): the start-up ladder is the
policy.

**Idle restart** (`RestartPolicy`, `io_bridge/model_glue.rs`). A send after a
gap is classified by the gap since the last send (`ModelSettings`):

| Gap | `Resume` | Effect |
|---|---|---|
| under `idle_after` (250 ms, `GHOSTFRAME_CC_IDLE_AFTER_MS`) | `No` | none |
| up to `t_hold` (2 s, `GHOSTFRAME_CC_T_HOLD_MS`) | `Hold` | keep the estimate; send with `restart_gain` (1.0, `GHOSTFRAME_CC_RESTART_GAIN`) until the first feedback |
| over `t_hold` | `Cold` | resume the estimate from `restart_fraction` (0.25, `GHOSTFRAME_CC_RESTART_FRACTION`) of the held rate, never under the start rate, with `restart_gain` |

A cold restart calls `restart_from`, which resets the growth gate and the probe
meter and reseeds goog_cc, and opens a restart span in the capacity tracker.
The reasoning: goog_cc's delay detector resets after 2 s without feedback and is
blind for 21 groups, which is exactly when the held estimate is likeliest to be
stale. The restart lifts again as the restarted flow produces the evidence the
ceiling needs. A pass with nothing to send is not a send, so the gap is measured
to the first pass that has work. The restart ends at the first estimator feedback
(`model_after_feedback`). `GHOSTFRAME_CC_GAIN` (default 2) sets `G`.

## 9. Diagnostics

The `bwe periodic snapshot` line (target `ghostframe::bwe`, `io_bridge/frame.rs`)
is logged at most once per second, on a frame. The fields that matter most:

| Field | Reading |
|---|---|
| `bwe_estimate_bps` | The published estimate. |
| `bwe_samples_seen` | Acknowledged transmissions fed so far. Zero: no feedback yet. |
| `pacer_rate_bps` | goog_cc's pacer rate. Informational; admission runs at the estimate. 0: none absorbed yet. |
| `loss_state` | Anything but `DelayBased` means goog_cc's loss-based estimator is holding the estimate down. |
| `growth_held`, `growth_free`, `growth_held_max_pct` | The growth gate: feedbacks it bound, free recoveries, largest raw/published ratio. |
| `growth_probe_proofs`, `growth_probe_proved_max_bps` | What the probe meter proved. |
| `lifts_blocked_loss`, `lifts_undone` | The ceiling's lifts blocked by, and undone by, the loss-based estimator. |
| `ctl_clock_regressions` | Times a time given to goog_cc ran backwards (#508). Must be 0. |
| `bps_critical`, `bps_refinement`, `bps_h264` | Emitted rates over the last interval. In H.264 mode the first two read about 0. |
| `fp_solid_bytes`, `fp_palrle_bytes`, `fp_cdf53_bytes` | The classifier's learned first-pass wire bytes per tile. |

For the ceiling and probes, `BweStats` (harness, tests) also holds
`ceiling_*` and `probe_requests`. `RUST_LOG=ghostframe=debug` shows probe windows
opening and closing (`bwe: probe cluster window opened`, `completed`, `abandoned`)
and `model: ...` restart lines. For H.264 the `h264 refs` and `h264 stats` lines
carry `rate_target_bps`, `rate_updates`, `rate_applies_up/down`, `app_probes`,
`probe_raise_*`, `probe_padding_*` and `frames_over_cap`; see
[../AGENTS.md](../AGENTS.md).

Environment knobs that move the rate (all read once into config, never at the
point of use):

- `GHOSTFRAME_CC_GAIN`, `GHOSTFRAME_CC_RESTART_GAIN`,
  `GHOSTFRAME_CC_IDLE_AFTER_MS`, `GHOSTFRAME_CC_T_HOLD_MS`,
  `GHOSTFRAME_CC_RESTART_FRACTION` (`ModelSettings::from_lookup`; out-of-range
  or unparsable values keep the default; a `t_hold` under `idle_after` resets
  both).
- `GHOSTFRAME_MODE_ENTER_SHARE`, `GHOSTFRAME_MODE_EXIT_SHARE`,
  `GHOSTFRAME_MODE_MOTION_GAP_MS` (0 to 1000), `GHOSTFRAME_HEADROOM_MIN_BPUS`,
  `GHOSTFRAME_FORCE_FRAME_MODE`, `GHOSTFRAME_LOSS_OVERRIDE` (off by default; `1`,
  `true`, `yes` or `on`) and `GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD` (`(0, 1]`)
  (`ClassifierConfig`).
- `GHOSTFRAME_RTO_BACKOFF_MAX_MS` (the probe timeout's ceiling, default 5000).
- `GHOSTFRAME_H264_BACKEND` for which encoder backends may open.

Reading a session: a healthy estimate moves in steps at probes and otherwise
drifts at most 3 % per second above the last proved rate. A flat `growth_held`
on a link that should be gated, a rising `ctl_clock_regressions`, a
`loss_state` stuck off `DelayBased`, or a `bwe_estimate_bps` sitting at a
fraction of the link while `growth_held_max_pct` is large are the first things
to check.
