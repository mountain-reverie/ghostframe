# H.264 transport

**Status:** describes the H.264 transport: wire v2, ledger integration, stall
rules, and acked-reference recovery on the libva-direct and OpenH264 backends
(section 10). The ffmpeg encoder and the Phase A policy built for it (periodic
GOP IDR, loss IDR, IDR hold, reopen on a rate change, XOR parity) were removed
in B7b: every H.264 session is an acked-reference session, and a client that
sets no `CAP_H264` bit in its HELLO is served the tile codec.

This is the note to read before touching H.264 code. It names code by file and
function or constant, not by line. When a constant here disagrees with the
code, the code is right and this note is stale.

## 1. Overview

H.264 is one of two frame modes. The other is the tile codec (Solid, PalRLE,
CDF 5/3; see [codecs.md](../codecs.md)). The classifier (`tile/classifier.rs`,
`Classifier::decide_core`) picks the mode per frame. Reasons, in priority
order:

| Reason string | Meaning |
|---|---|
| `test_force` | `GHOSTFRAME_FORCE_FRAME_MODE` pins the mode; beats everything, `h264_unsupported` included |
| `h264_unsupported` | HELLO bit 0x02 clear (Firefox WebGPU): tile codec only, beats everything below |
| `h264_stalled`, `h264_stalled_holdoff` | transport stall (section 6): leave H.264 and stay out |
| `headroom_guard` | capacity too low for the tile codec: force H.264 (reads `capacity_bps`, below) |
| `loss_override` | loss rate above 10 %: force H.264. **Off by default**; `GHOSTFRAME_LOSS_OVERRIDE=1` enables it, `GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD` moves the line. One lost fragment kills a whole H.264 frame, so "H.264 rides through loss" no longer holds |
| `suspension` | WiFi suspension detected: force H.264 |
| `bandwidth_short` | the tile codec's first-pass demand stayed above 0.70 x capacity for 500 ms, and a frame with first-pass bytes was seen within `MOTION_GAP_US` (150 ms; `GHOSTFRAME_MODE_MOTION_GAP_MS`, 0..=1000, overrides): enter H.264. **Reading trap:** a call blocked only by the motion rule reports the same reason as a demand drop (`hysteresis_clamp`), so a still screen with a demand above the line looks like any other held call |
| `bandwidth_fits` | first-pass demand below 0.40 x capacity for 1 s, and the exit repaint drains within 1 s at capacity: leave H.264 |
| `estimate_unknown` | the estimate has not moved since the session reset: hold the mode |
| `hysteresis_clamp` | the reason on every frame that does not switch: the bandwidth rule's condition has not held long enough, or does not hold at all: keep the previous mode |

Capacity (#478). The bandwidth rule, its repaint-drain gate and the headroom
guard read `AdaptationContext::capacity_bps`, not the raw estimate; pacing,
admission, the window and the H.264 rate target still read the estimate.
`CapacityTracker` (`transport/model_controller.rs`, fed from
`io_bridge/model_glue.rs`) follows the estimate up, but an idle restart's cold
low start does not lower it. A fall of the estimate lowers it (to the estimate
outside a restart span, by the ratio of the fall inside one) unless the growth
gate bound on that feedback; persistent congestion makes the next fall
count (capacity moves only when the estimate also fell). A restart span ends at the latest 3 s after the cold restart (`RESTART_SPAN_MAX`); capacity then drops to the highest estimate seen in it, so a path that got worse while idle is believed. `mode.decision` logs `capacity_bps` and `restart_span`.

Leaving H.264 decides one of three repaints (`io_bridge/exit_repaint.rs`,
log field `repaint=` on `H264→TileCodec handoff`): `none` (the stretch put
nothing on the client's screen: no dirty tile, no frame decoded), `marked`
(an H.264 picture is on screen) or `unmarked` (session-start stretch that
showed nothing). A repaint is `InvalidateBaseline(0)`, one all-dirty frame.
Counters on the `h264 refs` line: `exits_no_repaint`, `exits_marked`,
`exits_unmarked`, `exits_late_marked`; a decode acknowledged after a
`none` or `unmarked` exit owes one marked repaint (`exits_late_marked`).

The frame mode only switches the codec. Both modes share one transmission
ledger, one admission bucket and one bandwidth estimator.

Encoder backends, the fallback ladder (`io_bridge/frame_backend.rs`,
`open_backend`):

1. **libva-direct** (`encoder/h264/vaapi_direct.rs`), when the machine has it.
   After its fault limit (three encoder-fault epochs with no anchor confirmed
   between) it **demotes** one step, with one `backend_fallback` IDR; it never
   sets the latch below.
2. **OpenH264** (`encoder/h264/openh264.rs`), loaded at run time, up to
   1920x1080 at 30 fps.
3. **H.264 unavailable.** The stream stays on the lossless tile codec. The
   scope is decided by what the backends said:
   - **Process-wide latch**, when every backend tried said it is *not here*
     (`BackendError::Unavailable`: no VA-API device, no libopenh264), or when
     openh264 hit its fault limit (three encoder-fault epochs with no anchor
     confirmed between). One `warn` line ("H.264 is unavailable for the rest of
     this process, staying on the tile codec: ..."),
     `AdaptationContext::h264_encoder_unavailable`, the classifier answers
     `h264_encoder_unavailable` (above even `GHOSTFRAME_FORCE_FRAME_MODE`), and
     `h264 stats` shows `h264_unavailable="process"`. **The latch is not
     re-armed per session or per HELLO: H.264 stays off until the daemon
     restarts** (`systemctl --user restart ghostframe-server`). That is the
     owner's decision (D-B7-8): a run-time fault limit is a fact about the
     machine's encoder for as long as this process lives.
   - **That picture size only** (`h264_unavailable="this_size"`), when any
     backend tried *refused this configuration* (`Incapable`: above the level,
     an odd width, openh264's 1920x1080 at 30 fps ceiling) or failed at open
     (`Driver`, or an openh264 encoder that would not allocate). The next,
     different size is offered H.264 again, whatever the other backend said:
     VA-API present and no libopenh264, a dual-4K mode refused by libva-direct,
     then 1080p gets H.264. One `info` line, the count in `unavailable_events`
     once per size.

No encoder has a periodic IDR, and the encoder's rate changes in place with
each plan. IDRs are the session's, a resolution change, a client decoder
failure (RESET_REQUEST 0x06), an MTU shrink, a same-IDR re-issue, an encoder fault and
`backend_fallback`.

## 2. Wire v2 (`ghostframe-protocol`)

### H264_FRAGMENT record header, 16 bytes (`record.rs`)

Kind 0x02 inside a SOURCE or PLAIN frame; all little-endian. The full
layout is in [../wire-protocol.md](../wire-protocol.md) section 4.2.

| Offset | Field | Notes |
|---|---|---|
| 0 | kind u8 | `0x02` |
| 1 | `flags` u8 | below |
| 2 | `slots` u8 | bits 0-1 `mark_lt_idx`, bits 2-3 `target_lt_idx` |
| 3 | reserved | 0 |
| 4..8 | `frame_seq` u32 | full width; serial arithmetic over 32 bits |
| 8..10 | `frag_idx` u16 | `frag_idx >= frag_total` is malformed: the client drops it and reports CONTENT_REJECTED (its bundle is acknowledged) |
| 10..12 | `frag_total` u16 | client refuses above `MAX_FRAME_FRAGMENTS` |
| 12..16 | `ref_frame_seq` u32 | frame a P frame predicts from; 0 and ignored when flag `NO_REF` (0x80) is set (an IDR, or an unknown reference) |

There is no `wire_seq` and no `timestamp_us`: a fragment's ledger identity is
its record id, which the server keeps beside the bytes, and a client that needs
a presentation timestamp uses `frame_seq`.

Flags:

| Bit | Name | Status today |
|---|---|---|
| 0x01 | `FRAME_FLAG_IDR` | in use |
| 0x02 | `FRAME_FLAG_NON_REF` | set by acked-reference sessions (a recovery P) |
| 0x04 | `FRAME_FLAG_MARK_LT` | set by acked-reference sessions (anchor candidates; `slots` bits 0-1) |
| 0x08 | `FRAME_FLAG_TARGET_IS_LT` | set by acked-reference sessions (`slots` bits 2-3 name the slot) |
| 0x10 | `FRAME_FLAG_PAD` | probe padding (section 5) |
| 0x20 | `FRAME_FLAG_MARK_TARGET` | the long-term mark in `slots` bits 0-1 applies to the picture this frame predicts from (`ref_frame_seq`), not to this frame; set by the openh264 backend's MMCO 3 marks instead of `FRAME_FLAG_MARK_LT`, never with it |
| 0x80 | `FRAME_FLAG_NO_REF` | no reference named: an IDR, or a P frame whose reference the sender does not know; `ref_frame_seq` is 0 and ignored. Replaces the old `REF_FRAME_NONE` value, which a full 32-bit `frame_seq` cannot spare |

Every frame names its reference from the manager's plan (`Described`).

### Fragmentation

`fragment_frame_ref` cuts the access unit into fragments that fit
`max_frame_fragment_payload(max_dg_size)` less `H264_FRAGMENT_RESERVE` (3
bytes, the old parity header room, kept so the knife-edge population gates
keep their fragment sizes). Every fragment is a ledger
transmission: the emitter allocates a server-internal record id when it submits
the datagram (the bytes are not changed). There is no H.264 XOR parity: it was
removed in B7b from the server and later from the protocol and both clients;
a lost fragment is repaired by a retransmission or, failing that, a recovery
from the acknowledged anchor. Tile XOR parity is gone too; FEC v2 repair
(adaptive, always on) is the only parity.

### Frame ack, datagram 0x05 (client to server)

`FrameAck`: `[0x05][newest_seq u32 LE][decoded_mask u64 LE][refused_mask u64 LE]`,
21 bytes, cumulative over the last 64 frames: bit `i` is frame `newest_seq - i`.
`newest_seq` is the newest frame the client *handled*, decoded or refused, so a
run of refusals advances the window instead of falling off it. Both clients
send it (native and web, with `CAP_H264` in HELLO). It covers every handled frame, but is
only ever queued by `ClientCore::on_timeout`, right behind the ACK (0x01) batch
in the same drain, so both share a QUIC packet; at most one per 4 ms, on the
client core's own clock. It has no deadline of its own: a frame ack that no
batch has carried after 100 ms goes out alone (a decoder that answers after
its own frame's batch rides the next frame's; only a quiet screen waits that
long). A frame ack sent at frame completion instead would be an extra
ack-eliciting packet that carries quinn's pending ACK frame to the server
early, which changes the server's bandwidth loop (79 of 96 capacity-step seeds
reached 0.8 x the new rate against 92 without). `FrameAckWindow` is in
`ghostframe-client-core/src/h264_gate.rs`. The server counts every one
(`dispatch_frame_ack_datagram`; `frame_acks_received` and
`frame_acks_malformed` in the `h264 client feedback` line, and in the
browserless `H264Report`) and, on an acked-reference session, feeds it to the
`RefManager` (section 10).

### Reset request, RESET_REQUEST 0x06 (client to server)

`[0x06][len u16 LE = 5][reason u8][frame_seq u32 LE]`, 8 bytes, a TLV message
on the reliable feedback stream (`feedback_stream.rs`, `ResetRequest`).

| Reason | Value | Sent by |
|---|---|---|
| `DecoderFailure` | 1 | the decoder failed (`H264Outcome::DecodeError`: web WebCodecs error callback; native decode error), through the gate, paced 2.2 s |
| `Resolution` | 2 | defined; nothing sends it yet (the gate has the cause, an IDR answers it) |
| `NoDecoder` | 3 | no decoder could be opened (`H264Outcome::NoDecoder`), through the gate, paced |
| `GateReset` | 4 | the reference gate refused a P frame whose reference the client does not hold (section 7), paced 2.2 s |

**A session acts on `DecoderFailure`, `GateReset` and `Resolution`**
(`IoBridge::handle_reset_request`), at most one per `RESET_REQUEST_MIN_INTERVAL`
(2 s): a new plan epoch, which begins with an IDR. A request with no manager
serving the session is counted and ignored. **`NoDecoder` on any session** is not answered with an IDR, which cannot
help a client with nothing to decode it: H.264 is marked unavailable for the
rest of the session (`supports_h264` cleared, so the classifier falls back to
the tile codec) until the next HELLO.

### HELLO capability bits (`feedback_stream.rs`, `client_caps.rs`)

`[0x01][len u16 LE = 1][caps u8]` (HELLO_MSG_TYPE 0x01, sent first on the
feedback stream).

| Bit | Name | Meaning |
|---|---|---|
| 0x01 | `CAP_H264` | The client decodes H.264 and sends FRAME_ACK (0x05 datagram) and RESET_REQUEST (0x06). **Required for H.264** (`session.rs::apply_hello`): a client without it gets the tile codec |
| 0x02 | `CAP_COPY` | reserved |
| 0x04 | `CAP_TILE_DELTA` | reserved |
| 0x08 | `CAP_H264_TILE_MASK` | reserved |
| 0x10 | `CAP_INPUT_ECHO` | the client wants the FRAME_INFO latency echo |
| 0xE0 | reserved | server ignores |

Both clients set `CAP_H264` whenever they can decode H.264 (the web client
runs the same gate through wasm). Chrome stays on H.264. The server records
the caps (`HELLO received` log line); a session with `CAP_H264`, on a backend
that executes plans, recovers by acked references (section 10). Every client
reads the 16-byte fragment header regardless.

## 3. Server transport

Code: `transport/io_bridge/h264_tx.rs` (tracker, hold, IDR policy, stall flag),
`io_bridge/frame.rs` (`send_h264_frame`, `finish_h264_arm`),
`transport/reliable_emitter/h264.rs` (probe cache, pad ring).

**Fragments in the ledger.** Each source fragment is submitted with
`ReliableTileEmitter::submit_h264_fragment`, which records a
`Content::H264Frag { frame_seq, frag_idx }` transmission, charges the admission
bucket and feeds the estimators. Every recorded transmission ends as exactly
one of: acknowledged live, judged lost, or forgotten. `tx_forgotten` counts
both fragments purged before departure (`forget_purged`) and fragments whose
content was gone when the probe timeout looked (`poll_pto` in
`io_bridge/bwe_glue.rs`). The `h264 stats` line gives `tx_recorded >=
tx_acked_live + tx_judged_lost + tx_forgotten`; the gap is still outstanding
(not logged). The identity is exact only within one session and without ledger
capacity evictions: the counters are cumulative, the ledger is wiped on a
session reset. Acknowledged H.264 fragments are BWE samples.

**Frame tracker.** `FrameTracker` is a ring of `TRACKER_RING` (256) frames with
one bit per fragment; it tells when a frame is fully acknowledged.

**Probe cache.** `H264Cache` keeps the fragments of frames not yet fully
acknowledged (at most `H264_CACHE_FRAMES`, 64 frames). The loss path asks it
whether a fragment is still current. Without an entry the fragment's content is
"gone" and would be declared lost on the spot, which under an ack stall would
hand goog_cc a false mass loss. Entries die on acknowledgement, on supersession
by an IDR, on trimming, or at session end.

**What is resent.** A loss verdict on an **IDR** fragment resends it
(`RetxCause::Loss`, counter `idr_fragments_resent`). The probe timeout resends
any fragment to draw an acknowledgement (`probe_fragments_resent`). A verdict
on a **P** fragment resends nothing; the manager recovers from its anchor.

**P hold.** After an IDR no P frame is planned until every fragment of that IDR
is acknowledged (`RefManager::plan_next` returns `Plan::Hold`). The client
evicts assemblies older than `latest - 2`, so P frames behind an unfinished IDR
would push it out. The IDR has its own timeout (`RefManager::idr_timeout`),
after which it is sent again.

**A loss verdict on a P fragment** makes the frame suspect and nothing else: the
manager recovers from the anchor (section 10), no IDR is made.

**IDR causes** (`IdrCause`): `session`, `client_reset`, `resolution`, `reentry`
(tile to H.264 with no usable anchor), `mtu_shrink`, `backend_fallback`,
`encoder_fault`.

**MTU shrink.** Fragments are cut for the datagram size quinn reports when the
frame is made, and are stored (emission queue, loss-path cache) at that size.
quinn's MTU discovery can raise the size to about 1412 and its black-hole
detector can put it back to the 1200-byte floor (about 1160 of datagram), so a
stored fragment may no longer fit. Offering it fails `TooLarge`, and a refusal
re-queues the datagram at the head of the emission queue, so the drain stops at
it for good and the IDR is never delivered. The bridge's drain therefore checks
every datagram against the size quinn takes now and retires one that does not
fit: it is not offered, the ledger forgets it with no verdict, and its owner is
told. The manager is told, and no IDR is requested for a P frame: the P frame
becomes suspect, as if the ledger had judged it lost, and the manager recovers
from the anchor with frames cut at the new size. Only an incomplete in-flight
IDR is abandoned and sent again, cut at the new size, under `mtu_shrink` (the
re-send does not back the IDR timeout off: a retirement is not a slow link,
though it still counts in `idr_reissued`). A tile pass is dropped from the
retransmit cache and the next capture is made whole; probe padding and tile parity
are dropped. Counters: `oversize_h264`, `oversize_tile`, `oversize_pad`,
`oversize_untracked`; `send_too_large` counts quinn refusals and must stay 0.
On a refs session `mtu_retired` counts frames (the first oversize fragment of
each; its siblings are purged with it), `mtu_retired_idr` those of them that
were the IDR in flight, and the manager's `idr_mtu_shrink` the IDRs actually
sent again for it (counted when sent, not when abandoned).

**Frame skip.** The encoder is not run (the capture is dropped, the next frame
is made fully dirty) while the manager holds for an IDR, or while the emission
queue holds more H.264 bytes than
`max(one 33.3 ms frame period of the admission rate, two gate depths, one
datagram)` (`h264_backlog_exceeded`; an IDR the manager owes runs past it).

**H.264 to tile.** On the mode switch `abandon_h264_inflight` makes the frames
sent so far no longer count as in flight, purges what is queued for them,
drops their cache entries, forgets padding and the probe cadence and restarts
the rate policy's estimate. Retransmissions already with quinn are left alone.
The return to H.264 is a recovery from the anchor (`h264_refs_reentry`), or an
`IdrCause::Reentry` IDR with none.

## 4. Rate (`io_bridge/h264_rate.rs`, `RatePolicy`)

The target is `clamp(0.8 x E, 300 kbit/s, 50 Mbit/s)` where `E` is
`bwe.snapshot().bitrate_bps` smoothed by a 250 ms EWMA. It is not the model
controller's probe-inclusive rate. The initial rate before any estimate is
4 Mbit/s. The 0.8 share (`RATE_SHARE`) is asserted at compile time to stay
below the BWE ceiling's `SATURATION`, or the ceiling would judge the sender
saturated and shrink the estimate it follows.

The rate changes in place with each plan (`RatePolicy::step_in_place`, section
10, "Rate control"): no reopen, no IDR, no GOP. A candidate is adopted if it
moved more than 10 % from the last one, or every 1 s, evaluated at most every
250 ms; a change is applied when it leaves a 10 % band (15 % for a rise), never
twice within 250 ms. A raw estimate more than 1.5 x the smoothed one is a spike
and is held for 2 s (let go early on a fall), so the target can follow a probe
that goog_cc pulls back faster than the EWMA rises. A fall of more than 30 %
from the recent high is a cut and starts a quiet period (3 s) with no padding.
The encoder is opened at the real capture rate (`CAPTURE_FPS`, default 30),
because its rate control divides the rate by fps to get a frame budget.

## 5. Probing

goog_cc's periodic probing is driven by its ALR (application-limited) detector.
The fork's detector (`AlrDetectorConfig::default()`: `alr_bandwidth_usage_percent`
80, `alr_start_budget_level_percent` 40, stop at -60) budgets 80 % of the
estimate, lets unused budget build up over a 500 ms window, and starts an
application-limited region when the budget is more than 40 % full. A stream
held at 0.8 x E refills that budget exactly as fast as it spends it, and every
IDR burst overdraws it, so it is not reliably seen as application-limited
(a stream that undershoots, as VBR does on busy content, can still trip it).
The design relies on goog_cc not probing for it after the start-up ladder; the
app probes below run regardless. goog_cc is also never given a `NetworkStateEstimate`
(`bwe/googcc.rs`, `GoogCcDriver::new`), so its network-state probes are off in
every mode. Capacity step-ups in H.264 mode are therefore found by probes of
ghostframe's own and by the IDR burst.

**App probes** (`h264_start_app_probe`). A probe cluster (at least 5 packets) every `APP_PROBE_INTERVAL` (5 s), where E here is the raw
`bwe.snapshot().bitrate_bps`, not the rate policy's EWMA. The first probe of a
chain under 4 Mbit/s is 2.5 x E for 65 ms; every other probe is 2 x E for
100 ms. The chain continues
while that raw estimate is at least 0.7 x the previous probe's target rate: the
next probe follows after 400 ms, up to 4 in a chain. Cluster ids start at 1,000,000,000, a range goog_cc never issues;
goog_cc measures any cluster id it finds on acknowledged packets. A cluster
that padding could not fill (needs a window under 15 ms at the cap) is skipped
and counted (`app_probes_skipped`).

**Probe size and the growth gate** (measured 2026-11-19, 48 seeds of the
2 -> 6 Mbit/s step, 0x6701..0x6730). The first probe after a step proves about
2 x the pre-step estimate, and a step counts as found at 0.8 x the new capacity
(4.8 Mbit/s). Before the growth gate (`bwe/growth_gate.rs`) the step-up was
fast partly because goog_cc's unchecked drift had already carried the estimate
to 1.2 x the old link (2.4 Mbit/s) before the probe; with the gate (drift
published at 3 %/s, probes proved by our own meter) the median step-up is
2.0 s, p90 6.7 s, 46 of 48 within 11 s, against 1.1 s, 4.9 s and 47 without the
gate, which overshot the old link by more than 1.1 x on 4 seeds (up to 1.268 x)
and fell under 0.8 x its pre-step minimum on one. A probe at 2.5 x E gave
0.9 s, 3.5 s and 47, but its bigger bursts broke the bottleneck gate
(`queueing_loss_at_a_bottleneck_is_gated`: 5 of 5 seeds engaged FEC, 2 of 5
at 2 x), the control-law sweep (criteria 3, 4, 6), `browserless_fec_rate`
(one seed at 0.87) and refs scene 6c (134 of 150 frames, bound 136), so it
stayed at 2 x then. The bottleneck failures are not probe-burst losses (gating report
intervals that overlap a probe's `bundle_seq` span changed nothing): they come
after the capacity drop, from the overload that follows it, and arrive after
the tail-drop queue has drained, where the standing-queue gate cannot see them.
A capacity drop's losses are not the link's random loss.

**The 2.5 x first probe** (2026-11-23, on the confirmed-loss estimator and the
FEC rule for unrepairable runs, which cleared the gate and scene failures
above). Same 48 seeds, the estimate held and used (`sus_use`): 42 of 48 against
31 at 2 x, median 2.2 s against 5.0 s, p90 10.6 s for both. It is limited to
estimates under 4 Mbit/s and to 65 ms. At 100 ms it delayed frames by up to
209 ms at the next probe after a capacity drop. Over 4 Mbit/s the short probe
barely moved the estimate near capacity (`browserless_fec_rate`, 2 of 16 seeds
under 0.9), and at 2.5 x it would be skipped above 70 Mbit/s, where 2 x still
fits to 87 Mbit/s. The accepted cost, at 2 Mbit/s: late frames 1.23 % -> 1.74 %;
after a drop right behind a spike (scene 6c), 95 % of frames within 20 ms of the
2 x probe and the slowest 29 to 67 ms later.

**Padding** (`h264_probe_pad`). The cluster is filled with copies of an
already acknowledged P-frame fragment (at least 600 bytes) in bundles of their
own, with new record ids, flagged `FRAME_FLAG_PAD`. The client acknowledges their bundles on receipt
(that is the measurement) and drops them without touching any assembly
(section 7). They are never resent. Limits: 1.2 x the cluster's `min_bytes`;
at most 384 KiB per window and 0.3 s of the estimate; stop when the pad ring is
full. A window goog_cc itself asked for (start-up ladder, repeated initial probes,
ALR) is claimed first, by `open_probe_window_for_burst`; the app probe starts
only if none was pending. Padding is not sent when:

- the emission queue holds anything beyond the frame just queued;
- within 3 s of a rate cut;
- an IDR is pending or due within 150 ms (the IDR is the burst);
- the IDR is a recovery IDR (every IDR now): its P hold waits for its
  fragments, and padding behind them would delay the hold.

The empty-queue and quiet-period guards apply only when a window is opened and
to an IDR's top-up; a P frame continuing an already open window is exempt (its
own earlier padding is in the queue).

An IDR is the burst of the window it claims and is not padded.
After padding, the BWE ceiling is held off for 1 s (`PAD_CEILING_HOLD`) so a
burst that spends the whole grant is not read as a saturated, silent path.

**What the ceiling reads as saturated.** A CBR stream at 0.8 x its estimate is
not rate-limited, and its ceiling readings say so only if the signal measures
the path. Two things made it measure the sender instead. A pass the model
window stopped forfeits its bank, and counting that as spend made 95 % of the
readings saturated whenever the acknowledgements were late (the window is the
acknowledgement clock, not the link): it counts now only with a queue standing
(quinn's round trip over 1.25 x its ten-second minimum and at least 5 ms over it), which puts the share
at about 0.4 and makes the result independent of when the client acknowledges.
And a window holding a stall in its acknowledgements (longer than the round
trip and than a quarter of the window, so that a path faster than the client's
5 ms flush and a frame interval is not mistaken for one: a frame the pacer had
not released, a run of skipped frames) read as a path
delivering a tenth of its rate; the sender, paced to that bound and spending
all of it, read its own rate back as the path's and sat there until the next
application probe, 0.13 to 0.2 x its pre-step estimate on a lossless link. A
saturated reading across such a stall is now set aside with no queue standing
(the last bound read from a window without a stall stays, goog_cc is not
moved). With a queue standing the low rate is the path's answer and is
published, as before. After a base round trip rise (a route change), and under
jitter that lifts quinn's round trip (WiFi), the queue test stays true for up
to ten seconds and both rules behave as they did before: the fix gives those
paths nothing. The cost: when the base round trip steps up with no queue yet,
the cut that the stalled window used to deliver waits for the first
acknowledgement (`p8e`: a short second dip after the restore, up to 200 ms on
two seeds of fourteen, one in fourteen before).

Where the stalls came from (historical; the parity is gone): an IDR was
followed by its parity (K = 2, so 38
datagrams for a 77-fragment IDR, 54 kB), queued behind the fragments and
unacknowledged by design. Paced at the estimate that is a quarter second or
more with no acknowledgement at all, and the P frame queued behind it waits as
long. Seeds 0x6720 and 0x6724 showed 0.7 s of it (38 parity datagrams of one
IDR, none acked, the next frame's first fragment behind them) while the
client's acknowledgement path was healthy.

**PadRing** (`reliable_emitter/h264.rs`): up to `PAD_RING_CAP` (512) entries,
each forgotten after `PAD_ENTRY_TTL` (2 s). An entry exists only to carry the
probe tag to the acknowledgement and to count the pad's bytes as in flight.

**Ledger patience** (`transmission_ledger.rs`, `BURST_REORDER_FACTOR`). A
datagram of the H.264 stream (pad or fragment, never a tile) that departed
inside a marked probe burst is judged lost by the time rule only after 3 x the
usual threshold, because a burst queues behind itself. The packet-count rule
is unchanged. The burst window ends `PROBE_BURST_DRAIN` (300 ms) after the
probe window closes.

## 6. Stall rules and the headroom guard

`update_h264_stall` (h264_tx.rs) evaluates `h264_stalled` once per frame
decision and publishes it to the classifier. Frames before the last IDR (and before the frame at which the session last
left H.264, `ignore_before`), and frames a verdict doomed, are not counted
(`FrameTracker::unresolved` skips `frame_seq` below that floor).
Raised by any of:

- **(a) in-flight bound:** unresolved frames exceed
  `max(32, ceil(2 x srtt / 33.3 ms) + 8)` (`stall_inflight_bound`);
- **(b) no progress:** a frame was sent after the client last made progress,
  and 500 ms (`STALL_NO_PROGRESS`) have passed since. Progress is the decode
  clock: a frame newly decoded (0x05), an IDR fragment acknowledged (a large IDR
  on a slow link drains a fragment at a time), or a P fragment acknowledged
  unless the client has refused a frame since its last decode (a 0x05 blackout
  with the transport acks flowing is not a stall; a client that only refuses
  is);
- **(c) reset storm:** 3 honoured `DecoderFailure` resets within 10 s raise
  the flag for 500 ms.

The classifier then returns `TileCodec` with `h264_stalled`. It beats every
other override, including the ones that force H.264. Re-entry is refused for a
holdoff (`h264_stalled_holdoff`). The stall time is refreshed on every stalled
evaluation, so the holdoff runs from when the stall clears: 2 s after the first stall, doubling with each
stall that ends a stretch of H.264 (2, 4, 8, 16, 30 s cap). H.264 that then
runs 10 s without a stall resets the holdoff to 2 s.

**headroom_guard** reads capacity (`capacity_bps`; not the raw estimate, nor the
probe-inclusive rate): engage below 2 Mbit/s held 500 ms, release above 3 Mbit/s held 1 s, at least 3
consecutive evaluations either way; between the thresholds it keeps its state.
An idle screen for 2 s releases an engaged guard whose capacity is back at or
above the enter line (tiny P frames cannot raise the estimate). The guard's timers
keep running through a stall and its holdoff. `GHOSTFRAME_HEADROOM_MIN_BPUS`
moves the enter threshold (bytes per microsecond; 0.25 is 2 Mbit/s), the exit
keeps the 3:2 ratio.

## 7. Client behaviour

`ghostframe-client-core/src/frame_assembly.rs` (shared by the native and wasm
clients):

- **Acknowledge on receipt.** The bundle carrying a fragment is acknowledged
  (ACK names `bundle_seq`) before anything else is decided, whatever then
  becomes of the fragment. A malformed fragment is dropped and reported
  CONTENT_REJECTED.
- **Pad drop.** A `FRAME_FLAG_PAD` fragment is acknowledged (with its bundle) and then dropped.
- **Stale drops.** A P fragment at or before the newest delivered frame is
  dropped. An IDR that completes at or before the newest delivered frame is
  dropped.
- **IDR assembly exemption.** Assemblies older than `latest - 2` are evicted,
  except the newest IDR assembly for `IDR_EXEMPT_US` (2 s), since the server
  resends IDR fragments and holds P frames, so an IDR can complete after newer
  `frame_seq`s were seen. Only one is exempt, so a hostile stream of IDR
  fragments cannot park memory.
- **Reference gate** (`ghostframe-client-core/src/h264_gate.rs`, pure; design
  7.1). Every completed access unit passes `H264Gate::on_frame`, which feeds it
  iff its `frame_seq` is newer than the last frame fed and it is an IDR or
  names a picture the client really holds: a long-term target
  (`FRAME_FLAG_TARGET_IS_LT`) must match the content of the named slot, a
  short-term target must be a good frame and still the newest reference. A
  refused frame never reaches a decoder; it is reported in the frame ack's
  refused mask. An IDR resets the gate (`good={idr}`, `lt[0]=idr`) and tells
  the decoder to reset (`Event::NeedsH264.reset_decoder`); the gate is the only
  thing that does. A stream that sets no flag names a short-term target on the newest
  reference, so the same rule gives the old behaviour: a P whose reference
  never arrived, and everything chained from it, is held back until an IDR, and
  `GateReset` (RESET_REQUEST 0x06) goes out
  at once, paced 2.2 s (the server's own limit is 2 s). A P frame naming no
  reference (flag `NO_REF`) is fed unless the gate is already waiting for an
  IDR. A stream that has shown a non-ref, mark or long-term-target flag is an
  acked-reference stream: its server repairs from an anchor on the refused bit,
  so the gate only asks for an IDR after 2.2 s of refusing with nothing fed.
- **Decoder results.** The consumer reports each fed frame once through
  `ClientCore::h264_result`: `Decoded` (same-call output with the frame's pts;
  native `decode_pts` / `HwFrame::pts`, web the `VideoDecoder` output callback
  for the chunk's timestamp), `NotOutput` (consumed with no picture, or in web
  overtaken by a later output), `DecodeError` or `NoDecoder`. A frame is usable
  as a reference from the moment it is fed (a WebCodecs decoder answers
  later). `NotOutput` is only a refused bit: a decoder with one frame of
  output delay answers every frame so and still holds them all, so nothing is
  evicted (the core counts the run, `h264_not_output_stats`, and the native
  renderer warns when older pictures come out instead). `DecodeError` and
  `NoDecoder` reset the gate and send `DecoderFailure` / `NoDecoder` (RESET_REQUEST 0x06).
  All reset requests share one 2.2 s pacing slot, and `NoDecoder` is sent once.
  After an error every result is refused until a frame fed with
  `reset_decoder` (the native renderer also stops decoding until then). The native
  render thread hands the results to the net thread (`NetCommand::H264Result`);
  the web client calls wasm `h264Result` and drains the transmit queue.
- **Web decoder.** `FrameDecoder` (`ghostframe-client-wasm/src/app/decoder.rs`) drops deltas after an async decode error
  until the next key chunk, answering each as `NotOutput`, and rebuilds the
  decoder at it. An IDR to a healthy decoder is just another key chunk.
- **Repaint hold** (`ghostframe-client-core/src/repaint_hold.rs`). The exit
  repaint's tile generations carry the repaint flag (bit 0 of the TILE
  record's `flags` byte, `TILE_FLAG_REPAINT`). The core holds a marked
  CDF 5/3 generation until it is complete, then draws it exact, so the
  lossless tiles replace the H.264 picture without a patchwork; a hold is
  bounded at `REPAINT_HOLD_MAX_US` (5 s), and a newer generation supersedes
  it. Counters on the `cdf53-coverage` line: `repaint_holds`,
  `repaint_released_complete`, `repaint_hold_timeouts`,
  `repaint_hold_superseded`.
- Malformed input, oversize access units (`MAX_H264_ACCESS_UNIT_BYTES`) and
  large `frag_total` are refused without panics.

## 8. Observability

The `h264 stats` line (target `ghostframe::h264`, INFO, cumulative, same
cadence as `cumulative emit`; `io_bridge/frame.rs`). Fields:

| Group | Fields |
|---|---|
| frames | `frames_sent`, `frames_idr`, `frames_acked`, `frames_suspect`, `backend`, `h264_unavailable` (`""`, `"this_size"` or `"process"`: the latch of section 1) |
| IDRs by cause | `idr_session`, `idr_client_reset`, `idr_resolution`, `idr_reentry`, `idr_mtu_shrink`, `idr_encoder_fault`, `idr_backend_fallback`, `send_too_large`, `oversize_h264`, `oversize_tile`, `oversize_pad`, `oversize_untracked` |
| rate and probing | `rate_target_bps`, `app_probes`, `probe_padding_windows`, `probe_padding_bytes`, `frames_skipped_pad` |
| verdicts | `verdicts_idr_frag`, `verdicts_p_frag`, `verdicts_already_acked` |
| resends | `idr_fragments_resent`, `probe_fragments_resent` |
| skips | `frames_skipped_hold`, `frames_skipped_backpressure`, `frames_unfragmentable` (an encoded frame that needed more fragments than the protocol allows: dropped, the manager told), `queue_purged`, `queued_bytes`, `cache_fragments` |
| stall | `h264_stalled_ms`, `stalls_inflight`, `stalls_no_progress`, `stalls_reset` |
| ledger | `tx_recorded`, `tx_acked_live`, `tx_judged_lost`, `tx_forgotten`, `tx_acked_late`, `bwe_samples_seen` |
| plan budget | `frame_cap_bytes`, `idr_cap_bytes`, `frames_over_cap`, `max_cap_ratio_pct` (section 10) |
| probe pads | `pads_lost`, `probe_padding_windows`, `probe_padding_bytes` |
| observed mode | `idr_backend_fallback`, `marks_observed`, `mark_unrepresentable`, `ltr_recoveries_requested`, `ltr_mark_failed_sent`, `backend_demotions`, `openh264_rate_refused` (section 10, "OpenH264 and observed mode") |

`H264Stats` also holds `app_probes_skipped`, `p_verdicts_in_probe`,
`verdicts_unknown_frame`, `probe_padding_datagrams`, which the log line omits
(the tracing macro is at its field limit); the browserless harness reads them
through `H264Report`. A second line, `h264 client feedback` (target
`ghostframe_lib::transport::io_bridge`, not `ghostframe::h264`), carries
`frame_acks_received`, `frame_acks_malformed`, `reset_requests_received`,
`reset_requests_honoured`, `reset_requests_rate_limited`. Rate moves and
stalls also log one event each (`H.264 rate: moved in place`,
`h264 stalled: the classifier is told to leave H.264`). Reading it:
`frames_idr` against `frames_sent` is the IDR tax; `tx_recorded` is at least the sum of
its three outcomes; the gap is the outstanding count (not logged), exact only
within one session and without ledger capacity evictions.

The `h264 refs` line (same target and cadence) is the acked-reference
manager's and the loop's view of the session. Counters are cumulative since the
process started, except the manager's, which restart with each session (the
manager is rebuilt); `*_p50` / `*_p95` / `*_p99` are over the last 256 samples
and read 0 until 32 have been taken.

| Group | Fields |
|---|---|
| plans | `frame_seq` (the frame the line was logged at), `backend`, `plans`, `holds` (frames the manager held for an IDR being delivered), `epoch_dropped`, `backend_failures`, `plan_mismatch` (an emitted header that did not match its plan; three in a row start an encoder-fault epoch) |
| frame kinds | `p_healthy`, `p_recovery`, `recoveries` (episodes entered), `recovered` (left), `reroots`, `deadline_suspects` |
| IDRs | `idr_session`, `idr_resolution`, `idr_client_reset`, `idr_encoder_fault`, `idr_mtu_shrink`, `idr_reissued`, `idr_probes`, `mtu_retired`, `mtu_retired_idr`, `client_resets` |
| anchors | `candidates_marked`, `anchors_confirmed`, `late_confirm_ignored`, `mark_to_ack_ms_p50` / `_p95` (send to decoded, P-frame candidates only) |
| client answers | `frame_acks_applied`, `frames_decoded_acked`, `frames_refused`, `suspect_overridden`, `verdicts`, `frames_dead` (refused, or suspect and then superseded by a decoded recovery) |
| recovery cost | `dead_chain_ms_max` (the longest recovery episode, ms, from the frame decision that found no usable reference to the decoded re-root, or to the IDR that replaced it; a return from the tile codec starts a new episode), `reentries`, `reentry_bytes`, `anchor_age_ms` (at the last return from the tile codec) |
| encoder | `encode_us_p50` / `_p99` (the backend call, measured by the encode path; 0 for the PCM test backend) |
| exits | `exits_no_repaint`, `exits_marked`, `exits_unmarked` (exits from H.264 by what they did to the screen: no repaint, a marked repaint, an unmarked one), `exits_late_marked` (marked repaints owed by a decode acknowledged after a no-repaint or unmarked exit) |
| rate | `rate_updates`, `rate_applies_up` / `_down`, `rate_sends`, `rate_sends_10s` |
| probe raise | `probe_raise_windows` / `_frames` / `_bytes`, `raised_frame_lost`, `raised_frames_acked`, `raised_delivery_us_max` / `_mean` |

The names the design note (section 9) gave, against what the code has:

| Design name | Now |
|---|---|
| `idr_unexpected` | obsolete: the IDR causes are a closed list and every one is counted by name; an IDR the backend made unasked is `idr_backend_fallback`, a header that disagrees with its plan is `plan_mismatch` |
| `frames_dead` | `frames_dead` (h264 refs) |
| `verdict_overridden_by_decoded` | `suspect_overridden` |
| `occupant_ignored` | `late_confirm_ignored` |
| `fragments_retransmitted` | `idr_fragments_resent` + `probe_fragments_resent` (h264 stats); P fragments are never retransmitted by design, the loss path's total is `loss_retransmits` on the `loss path` line |
| `probe_cap_raises` | `probe_raise_windows` / `_frames` / `_bytes` |
| `max_frame_cap_hits` | `frames_over_cap`, `max_cap_ratio_pct` |
| `dead_chain_ms_max` | `dead_chain_ms_max` |
| mark-to-ack p50/p95 | `mark_to_ack_ms_p50`, `mark_to_ack_ms_p95` |
| `encode_us` p50/p99 | `encode_us_p50`, `encode_us_p99` |
| `anchor_age_frames/ms` | `anchor_age_ms` only (a time rule; the frame count is derived from it) |
| `frames_single_frag_hit` | not kept: a suspect frame stops being counted at its first verdict, so it cannot say how many fragments it lost. `verdicts_p_frag / frames_suspect` is the mean fragments judged per hit frame (near 1: single-fragment hits) |
| `reentry_bytes`, `plan_mismatch`, `p_healthy`, `p_recovery`, `reroots`, `recoveries`, `frames_refused`, `frames_decoded_acked`, `anchors_confirmed`, `rate_updates`, `h264_stalled_ms`, `frames_skipped_backpressure` | same names |
| `idr_hold_ms` | `holds` (h264 refs), `frames_skipped_hold` (h264 stats): counts of frames, not time |
| `encoder_bps_actual` / `_target` | `rate_target_bps`; the actual rate is not logged (bytes per frame are `frame_cap_bytes` bounded) |
| `bwe_estimate_bps` | the `bwe periodic snapshot` line |
| Phase A causes (`gop_periodic`, `loss_interim`) | gone with Phase A (B7b) |

The reordering window (`reo_wnd`, `transmission_ledger.rs`) is on the `loss
path` line (same target and cadence as
`cumulative emit`), not on `h264 stats`: `reo_wnd_us`, `reo_wnd_raises`, `reo_learned_packet`, `reo_learned_time`,
`spurious_disp_max`, `spurious_gap_us_max`, `reo_depth`, `reo_judged_depth`, `reo_judged_quiet`, `reo_stall_skips`. It is zero until a verdict has been
contradicted by a late acknowledgement (a packet or time verdict; a
probe-timeout verdict followed by a late ack says the path stalled, not that it
reorders). From then on a packet-threshold verdict also needs the newest
acknowledged departure to have left at least `reo_wnd` after the datagram (RFC
8985 section 6.2), and the time rule's threshold grows by `reo_wnd`. Inside the
window, which includes every datagram stamped with the same departure (a frame
burst), the count rule stays but at the depth the path was seen to displace a
datagram by plus one, saturating at 64 (one outlier, or the inflation a batch of
acknowledgements adds, does not switch the rule off). `reo_wnd` is also clamped
at use to half the current time threshold, so a window learned on a slow path
does not outlive a move to a fast one. A late acknowledgement that follows an
ack-path stall (nothing newer was acknowledged since the verdict, and a time
threshold has passed) teaches nothing (`reo_stall_skips`); neither does one
while `min_rtt` is unknown. `reo_wnd` grows by `min_rtt / 8` per
contradicted round trip towards the departure gap measured at the verdict, at
most `min(min_rtt / 2, 50 ms)`, and returns to zero after 16 quiet loss
episodes (an episode is a verdict batch past the previous episode's recovery
point). A real loss on such a session is judged by whichever comes first: the
packet rule once the newest acknowledged departure is `reo_wnd` later than it
(about one frame later) or `depth` datagrams later in its own burst, or the time
rule, which is `reo_wnd` (at most 50 ms) later than it would have been. A path
that never reorders keeps it at zero and judges as before.

Environment variables (some of the classifier ones also accept an older
`GHOSTFRAME_TEST_*` name, e.g. `GHOSTFRAME_TEST_HEADROOM_MIN_BPUS`; the two
share variables, `GHOSTFRAME_MODE_ENTER_SHARE` and `GHOSTFRAME_MODE_EXIT_SHARE`,
have none):

| Variable | Effect | Default |
|---|---|---|
| `GHOSTFRAME_H264_BACKEND` | encoder: `auto` (libva-direct, then openh264, then H.264 unavailable), `vaapi` (libva-direct only), `openh264` (openh264 only). Any other value warns and means `auto`. Anything that excludes openh264 never loads the library | `auto` |
| `GHOSTFRAME_H264_OPENH264_LIB` | absolute path of the libopenh264 to load (a relative one warns and is ignored). Optional: unset, the loader's cache is searched (section 10, "OpenH264 and observed mode") | unset |
| `CAPTURE_FPS` | encoder frame rate | 30 |
| `GHOSTFRAME_LOSS_OVERRIDE` | enable `loss_override` (`1`, `true`, `yes`, `on`) | off |
| `GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD` | loss rate that triggers it | 0.10 |
| `GHOSTFRAME_HEADROOM_MIN_BPUS` | headroom guard enter threshold | 0.25 (2 Mbit/s) |
| `GHOSTFRAME_FORCE_FRAME_MODE` | pin the frame mode (tests) | unset |
| `GHOSTFRAME_MODE_ENTER_SHARE`, `GHOSTFRAME_MODE_EXIT_SHARE` | classifier: H.264 when the tile codec's first pass stays above the enter share of capacity (0.70), back when below the exit share (0.40) | compiled in |
| `GHOSTFRAME_MODE_MOTION_GAP_MS` | classifier: entering H.264 needs a frame with first-pass bytes within this many ms. An integer in 0..=1000; anything else (non-integer, above 1000) warns once and is ignored | 150 |
| `GHOSTFRAME_RTO_PROBE=1` | one line per loss-path retransmission and verdict | off |

## 9. Known limitations

- **Shared loss path, spurious verdicts.** H.264 fragments are judged by the
  same loss path as tiles. At about 2 ms of path jitter it judges many
  fragments lost for reasons of its own. Each makes a frame suspect and costs a
  recovery P from the anchor (never an IDR), unless the client's decoded bit
  overrides it. Since the reordering window (section 8) a path that reorders
  stops producing them after its first few contradicted verdicts.
- **Padding overhead,** roughly 5 to 8 % of the stream's bytes in the old
  (pre-B7b) measurements; the probe raise (section 10) cuts it.
- **IDR rate at low bitrate.** Near the 300 kbit/s floor an IDR is many times
  a P frame; the IDRs left are the session's, a reset, an MTU shrink and a
  fault.
- Resolution resets are defined but never sent (an IDR answers a resolution
  change).

## 10. Acked-reference sessions (Phase B, `io_bridge/h264_refs.rs`)

Every H.264 session recovers from loss without an IDR. The client must have
set `CAP_H264` in HELLO (`h264_acked_ref`; the classifier is told at the HELLO, so a
client without it gets the tile codec), and the encode worker's backend
executes plans: libva-direct, when the machine has it, else openh264 (the
subsection "OpenH264 and observed mode" on how it differs). The decision is made
on the first planned frame: a worker whose backends all refuse answers
`H264Reply::Unavailable` and the bridge sets the latch of section 1 (for the
process, or for that picture size), and three failed encodes in a row make it
a process-wide one unless libva-direct can be demoted.

**Per frame** the loop owns the `RefManager` (`encoder/h264/refs.rs`) and
calls `plan_next(frame_seq, now)` with the plan epoch; `Plan::Hold` skips the
frame (the IDR of the epoch is still being delivered, section 5.4 of the
design), as does emission backpressure. The plan and the resident reference
set go to the worker (`FinishAction::H264Planned`), the worker's backend
encodes it from the GPU's NV12 buffer, and `on_h264_planned_done` commits the
access unit: a result of an older epoch is dropped, the wire header is written
from the plan (`FramePlan::wire_info`: IDR, non-ref, mark and target-is-LT
flags, the slot indices) with `ref_frame_seq` taken from the reference the
backend really put in `RefPicList0[0]` (`AuMeta.ref_seq`), the frame goes
through `send_h264_frame_described`, and `frame_sent` tells the manager what
was emitted (a mismatch kills the frame; three in a row restart with an IDR).
One frame is in flight, so a plan is always committed (or its epoch ended)
before the next is made.

**Feedback** goes to the manager: fragment acknowledgements (`frag_acked`), loss
verdicts on P fragments (`frame_suspect`: a hypothesis, which the client's
decoded bit overrides; the queued fragments of that frame are purged and the
next capture is made whole), the 0x05 frame ack (`frame_ack`), and every RESET_REQUEST
(0x06) reason but `NoDecoder` (`client_reset`, a new epoch that begins with an IDR;
the 2 s limit and the reset-storm stall rule apply). A frame the client
answered for stops counting as in flight for the stall flag. On these sessions
progress for the no-progress rule is a frame *newly* decoded, the IDR
draining, or a P fragment acknowledged while the client has not refused
anything since its last decode. A decoded *bit* is not progress: the mask is
cumulative, so a client that refuses everything after its IDR still shows one
for 64 frames; and a 0x05 blackout with the transport acks flowing is not a
stall. Frames sent for 500 ms since the last progress raise `h264_stalled`. The
clock starts with the first frame sent that nothing has decoded yet and is
cleared when the stream leaves H.264 (`abandon_h264_inflight`), so a stall that
sent the classifier to the tile codec, or an ordinary switch with an undecoded
last frame, does not hold the flag for the tile stretch.

A suspect frame's still-queued fragments are purged: its dependents are refused
by the client's gate anyway, a recovery P is cheap, and reordering is covered
(scene 4 recovers without an IDR). A frame the client reports decoded after
all overrides the suspicion until a recovery frame supersedes it.

Encoder faults (a failed encode, an unparsable access unit, an IDR flag that
disagrees with the plan) restart the stream with an IDR counted as an encoder
fault, whether the encode failed or three plans in a row did not match the
stream; three in a row with no *P-frame* anchor confirmed between them give
the backend up: libva-direct is demoted one step (`backend_demotions`, a
`backend_fallback` IDR); anything else makes H.264 unavailable for the process
(section 1, logged at warn). A decoded IDR
does not count: it is candidate 0 of every epoch. Leaving H.264 while the
epoch's IDR is still being delivered purges it and marks it dead, so the return
sends it again at once.

**There is no** periodic GOP IDR, loss-triggered IDR, IDR hold other than the
manager's `Plan::Hold` (the loss path still resends IDR fragments), reopen on a
rate change, or H.264 XOR parity (the datagram format and the client's recovery are gone
too). The rate moves in place. The IDR is not the
probe burst; padding and the application's probe clusters (section 5) are the
only probing.

**Rate control (B6).** `RatePolicy::step_in_place` (section 4) moves the rate
because a change of rate is a re-send of the rate buffers on a P frame, not an
IDR (T4, the RX 480:
the HRD restarts at 40 % fullness, so the first frame after a re-send is about
1.00 of the average, then a short dip of 0.56 and 0.87; the worst 1 s window at
4 Hz of noisy re-sends is 0.97 of the rate told).

- Candidate and target as in section 4 (`0.8 x` the smoothed estimate, a raw
  jump held), but a jump is held for 2 s (`SPIKE_HOLD_IN_PLACE`). A probe's
  result is the estimate's peak for a few hundred milliseconds, and the stream
  has to send at the rate it found for long enough for the acknowledgements to
  confirm it, or goog_cc pulls the estimate back before the stream used it. At
  1 s of hold the stream used the headroom on 28/16/18 of 96 timelines against
  52/58/55 at 2 s (the sustained metric below).
- The hold is **releasable**: it is let go when the raw estimate falls below
  the smoothed estimate from before the spike (the path is worse than it was),
  or below 0.85 of the spike while goog_cc reports a loss limit
  (`LossState`) or a standing queue (the queue estimate non-zero for
  `SPIKE_QUEUE_PERSIST`, 400 ms). A queue seen for less than that is not
  read as distress (a probe burst builds one by design: with the queue read
  at once the hold was let go on most step-ups and the stream used the
  headroom on 12 of 96). goog_cc's delay detector state is not
  exposed, so a delay-only overuse is seen as the estimate falling below the
  pre-spike level, not as itself. A hold that cannot be let go keeps a stream
  at three times its path for the rest of the 2 s after a drop that follows a
  rise (scene 6C, the drop 600 ms after the spike, three seeds: 144 kB over the
  link in the 3 s after it in all, against 98 kB, and 114 / 140 / 115 of 150
  frames shown against 129 / 146 / 138; the twin's latency does not tell them
  apart, 410-500 ms in both).
- An apply needs a 10 % fall or a 15 % rise from the running rate and is never
  closer than 250 ms to the last. Inside the band nothing is re-sent. There is
  no 2 s lock, so a drop shortly after a rise applies at once, and no confirmation
  count.
- A **cut** (the 3 s quiet period without padding, `last_cut_at`) is a fall of
  more than 30 % from the highest rate applied *outside a spike* in the last
  second, or from the rate in force before the spike. A spike is only
  recognised above 1.5 x the smoothed estimate, so its give-back is always a
  fall of over 30 %; counting it a cut silenced padding, the raise and the
  application's probes for 3 s after every probe.
- An expired spike is not re-armed by a later one (`observe` took the maximum
  with the previous spike's value without asking whether it was still held: a
  10 Mbit/s blip on a 6 Mbit/s path applied 8 Mbit/s on a 2 Mbit/s path
  for 2.1 s, 17 s after the blip, on a 3.5 Mbit/s reading). Phase A shares the line and is fixed with it.
- Every plan carries a `RateTarget`: `bps`, a P-frame cap of 3 average frames
  (`max_frame_bytes`, soft: the VCE overshoots it), the IDR budget `max(0.25 s of
  the rate, 32 kB)` (`idr_max_bytes`, an IDR is content-limited and lands within
  1.15 of it), and a VBV of `max(0.1 s of the rate, one cap)`, raised to the IDR
  budget on an IDR frame. The buffers (rate control, HRD, max frame size) are
  sent together; a change that only touches the cap is latched by a +-16 bps
  nudge of the rate. One writer: the planner's request, never the control
  channel. `rate_sends` / `rate_sends_10s` count every plan whose target differs
  from the last one sent, so the probe raise's re-sends (entering a window,
  leaving it) are counted with the policy's.
- **Probe raise (always on).** A probe window is made of real frames where
  it can be. While a window is open (goog_cc's request or the application's
  own) each P frame is planned at `RATE_SHARE x` the window's rate (up to three
  frames of a 100 ms window at 30 fps, 2.1 on average), its fragments are
  tagged into the window, and the estimate ceiling is held off for it (for any
  window real frames claim, IDRs included, and for any tagged datagram: an
  IDR that claims a window holds the ceiling too, which is
  intended, its burst being the same burst). Padding stays, for the shortfall:
  on the first frame it is sized for the cluster less what the frames still to
  come are expected to carry (`RAISE_EXPECTED_YIELD`, half an average frame
  each), and the last frame tops up the whole shortfall; padding late in the
  window runs past its end and leaves at the pacer's rate, which measured worse
  than none. After the window the next plan is at the normal rate again: a
  re-send that costs a dip of about 0.5 of the average for two frames (T4 lever
  B), not "about nothing".

  The guards are checked for **every raised plan**, not only when a window
  opens: a cut (3 s), a late acknowledgement (the memory is two checkpoints at
  least 5 s apart, so it keeps the raise off for 5 to 10 s), a raised frame or
  a probe pad judged lost (`RAISE_LOSS_PAUSE`, 10 s). There is no wait for
  padding to be sent and judged first (tried as `RAISE_TRUST_AFTER`, 300 ms after
  the stream's first padding; removed, see below). The backlog guard is the plan's own (a backed-up queue skips the frame before
  the raise is considered).

  **It is on, and the trade.** The raise always runs on an acked-reference
  stream; there is no switch (the browserless harness has a mutation,
  `InjectedH264::no_probe_raise`, for the gates that compare with padding alone).
  On a 600 ms buffer it is a gain: the P-B step-up (96 seeds, three ack timings)
  used the headroom (`sus_use`) on 70/67/71 against 52/58/55 with padding alone,
  and the p50 step-up on `sus_use` is 4.5-5.2 s against 4.1-4.3 s with a
  better p90 on all three (11.0/9.9/5.5 s against 16.8/11.0/6.6 s). The cost is on links
  that buffer less than a window's burst: it drops the real frames queued behind
  the front of the burst (a padding-only window loses padding, which costs
  nothing). On 16 seeds as sent: at 60 ms `sus_use` 7 against 11, 37 raised
  frames lost (2.3 a run); at 30 ms 6 against 10, 60 lost (3.75 a run). On 48
  timelines (16 seeds, three ack timings): 23 against 31 at 60 ms, 26 against 30
  at 30 ms. A "padding judged first" wait (300 ms after the stream's first
  padding) cut the early losses but cost more than it saved: 55/28/44 of 96 at
  600 ms (its `sus_use`), and 31/48 at both shallow depths; it was removed. What
  limits the damage on a shallow buffer is the 10 s pause after a lost raised
  frame or a lost pad: without it 214 raised frames are lost in the 16 runs at
  30 ms and `sus_use` falls to 1 of 16. With a pessimistic model (a window's
  frames yield 0.86 of the profile) the raise finds the headroom less often than
  padding alone (`sus_use` 57/36/21 against 51/58/55): the gain depends on the
  encoder giving the window's bytes. `probe_raise_*` and `raised_frame_*`
  (below) account for it.
- **Measured** (browserless `p_b_seed_population`, `GF_POP_MODE`, 96 seeds, three
  ack timings, the P-B capacity step 2 -> 6 Mbit/s, `T_UP` = 11 s, a 600 ms link
  buffer, no collapse in any row). `reached` is the first estimate sample over
  `0.8 x 6` Mbit/s, which a transient spike gives. `sus_est` is the first time
  from which every estimate sample in the next second is over the line;
  `sus_use` also needs the access units captured in that second to total at
  least `0.8 x` the line (the stream uses what the estimate says). Hits within
  `T_UP`, per ack timing, and the step-up p50 / p90 on `sus_use` (ms):

  | | reached | sus_est | sus_use | step-up on sus_use |
  |---|---|---|---|---|
  | **shipped: in place, 2 s releasable hold, raise on** | 96/96/95 | 85/89/85 | **70/67/71** | 4500/11000, 5200/9900, 4500/5500 |
  | the same, raise mutated off (padding alone; the earlier default) | 90/95/91 | 66/66/63 | 51/58/55 | 4100/16800, 4200/11000, 4300/6600 |
  | the same, raise at the pessimistic yield 0.86 | 96/94/92 | 79/53/37 | 57/36/21 | 4800/10700, 4400/18500, 6200/17800 |
  | the same, hold never released | 90/95/91 | 66/67/64 | 52/58/56 | 4700/17000, 4700/20400, 4800/14000 |
  | the same, 1 s hold (raise off) | 92/84/81 | 67/52/52 | 28/16/18 | 11100/17300, 11300/17900, 8300/22300 |
  | the same, 1 s hold, raise on | 66/45/67 | 23/11/27 | 13/3/21 | 14400/21400, 14900/21700, 12600/16000 |
  | Phase A policy | 90/81/85 | 74/61/55 | 60/48/43 | 10400/20500, 10600/17300, 10800/18100 |
  | raise on, with the "padding judged" wait (removed) | 95/92/93 | 74/63/64 | 55/28/44 | 5300/16900, 6600/20000, 6000/11800 |

  Before this review's fixes the shipped row (2 s hold, raise on, the stale spike
  re-armed, the earlier model) read 96/95/95 reached, 78/71/72 `sus_est` and
  69/65/62 `sus_use`: "reached" was mostly a transient spike. Shallow buffers
  (48 timelines, as sent): `sus_use` 30 / 31 of 48 at 30 / 60 ms without the
  raise, 26 / 23 with it as shipped. Scene 6 (a capacity drop, with a drop shortly
  after a rise, 6B, and 600 ms after the probe's spike, 6C) bounds the bytes coded at the
  rate in force in any 1 s window at 1.15 x `RATE_SHARE x` the estimate, the
  backpressure skips after the drop at half those of a stream with no rate
  policy, and for 6C the bytes over the link, the frames shown and the latency.
- The model's raise: frames of a window's rate follow 1.00 / 0.36 / 0.83 of the
  average (mean yield 0.73, min 0.63, max 0.79 on the VCE, T4
  `h264_direct_probe_raise_lever_b_at_40pct`), the fall that ends the window
  dips to 0.5 for two frames, and the pessimistic gate runs at 0.86 of the
  profile (the VCE's minimum). The model's `idr_fill` (0.6) underestimates an
  IDR whose content is the limit (the VCE gave up to 1.15 x its budget).

**Tile codec.** Leaving H.264 is unchanged. Returning is `mode_reentry`: the
first frame is a recovery P from the newest confirmed anchor (an IDR only when
there is none), logged as `reentry_bytes` and `anchor_age_ms`. `frame_seq` is
shared with tile frames, so nothing here assumes +1.

**Observability.** The `h264 refs` line (target `ghostframe::h264`, the
`cumulative emit` cadence) carries the backend, plans, holds, the manager's
counters (recoveries, reroots, anchors confirmed, candidates marked, plan
mismatches, deadline suspects, `suspect_overridden`), the client's decoded and
refused counts, client resets, `reentry_bytes` and `anchor_age_ms`, the rate
(`rate_updates`, `rate_applies_up` / `_down`, `rate_sends`, `rate_sends_10s`)
and the probe raise (`probe_raise_windows` / `_frames` / `_bytes`,
`raised_frame_lost`, `raised_frames_acked`, `raised_delivery_us_max` / `_mean`).
`h264 stats` carries the plan's budget: `frame_cap_bytes`, `idr_cap_bytes`,
`frames_over_cap`, `max_cap_ratio_pct`.

**Client.** The web decoder reads profile, constraint flags and level from the
IDR's SPS (`codecStringFromSps`) and reconfigures on a key chunk when they
differ; libva-direct writes High at level 4.2 or above by frame size and rate.

**Tests.** `browserless_h264` `refs_scenes` run design T3 scenes 1 to 5, 7, 8
and 10 on this path with a PCM backend (`encoder/h264/harness.rs`) in place of
the encoder, and `openh264_scenes` run the observed-mode counterparts with the
real library (below); `h264_direct_worker_path_*` (`io_bridge/tests.rs`, local, GPU) runs
the real worker and libva-direct through a loss.

### OpenH264 and observed mode (B7)

**Backend choice.** `auto` opens libva-direct if the machine has it and the
stream fits, else openh264, else H.264 is unavailable (section 1); `vaapi` and
`openh264` try only that one.
A libva-direct open that fails because the machine lacks the device, driver or
entrypoint is remembered for the process; one that is *incapable* for this
stream (a picture under 128x128, a rate-control mode) is not, so a later stream
can still use it. libva-direct at its fault limit under `auto` demotes the
stream to openh264 (a `backend_fallback` IDR, `backend_demotions`); openh264
giving up makes H.264 unavailable until the daemon restarts (section 1). openh264 is offered pictures of even
sides, at least 64 on each, with no more pixels than 1920x1080 (the limit is on
the area, so 2560x800 passes), at up to 30 fps; a larger picture or a higher
`CAPTURE_FPS` is refused with one warning naming the size and rate, and the
stream is served as if the backend were absent: with libva-direct unavailable
too, the tile codec carries that picture size (the latch is per size, so a
later, smaller stream is offered H.264 again). A libva-direct refusal of a
configuration with no libopenh264 installed is per size too.

**Loading.** The library is never linked, shipped or downloaded: `dlopen` by
soname through the loader cache, in order `libopenh264.so.8` (2.6.x and 2.7.x),
`libopenh264.so.7` (2.4.x and 2.5.x: e.g. Ubuntu 24.04's `libopenh264-7`),
then `libopenh264.so`, or only the absolute path in
`GHOSTFRAME_H264_OPENH264_LIB` (an explicit choice that fails is an error, not
a hint). Each candidate is confirmed with `WelsGetCodecVersion`; 2.4 and 2.5
share a 40-byte `SLayerBSInfo`, 2.6 and 2.7 have 56 (2.7.0's public headers
are 2.6.0's, byte for byte, but for the version), and any other version is refused
with one line naming what was found. A missing library is one line listing
every candidate and why it failed, then the next backend.

**Settings** (`OpenH264Backend::params_for`), each a trap: camera usage,
because long-term references are silently off under screen-content usage;
scene-change detection off, because it answers a scene change with an IDR nobody
asked for (counted as `idr_backend_fallback`); frame skip off, so `frame_seq`
and `frame_num` stay in step; `CONSTANT_ID` so SPS/PPS ids do not alternate;
one thread and one slice, so an access unit has one slice header; complexity
LOW (about 45 % faster than MEDIUM per P frame at the same bytes); QP floor 20,
because after a quiet stretch the rate control codes a scene change at QP 0 into
a frame larger than the library's output buffer; the LTR cycle is two pictures
marked every 30 frames. Rate changes go to spatial layer 0 only, and a change
under 5 % is not passed on (each `SetOption` restarts the rate control). There
is no per-frame size cap: a scene change codes in one frame well over the cap
(`frames_over_cap`, `max_cap_ratio_pct` count it), and the pacer and the
backpressure skip absorb it.

**Observed mode.** openh264 chooses its own references and marks; the manager's
plan is only an IDR request. The first IDR's SPS and PPS are parsed into the
manager's `StreamParams`, which switches it to observed mode: every access
unit's slice header is read (`RefManager::observe`) to learn the reference and
any marking it made, the wire header describes what the stream did
(`FRAME_FLAG_MARK_TARGET` says the long-term mark is on the frame's
*predecessor*, which is what a delayed mark is), and the client's gate checks
that. The receiver's word becomes the library's feedback, in order, before each
encode: a carrier decoded gives `LtrMarked` (with the *marked* picture's
`frame_num`), a carrier refused, or judged lost, or suspect for longer than the candidate
timeout, gives `LtrMarkFailed` (a merely suspect one does not: a later decoded
ack still confirms it), and a loss
gives `LtrRecover` naming the confirmed anchor (with the *carrier's*
`frame_num`; the marked number makes the library log an invalid mark and send
an IDR). A recovery request names only a mark whose `LtrMarked` has already
gone out. An IDR the library made unasked is adopted as a new epoch and
counted as `idr_backend_fallback`; P frames wait for it to be acknowledged as
for any IDR. The manager models the stream with its `DecoderModel` (POC type 2
included), and a P from any confirmed anchor counts as a re-root, so a
`LtrMarked` and a `LtrRecover` that reach the library in one batch (it
recovers from the older anchor then) cost no second request.

The `h264 stats` line carries the `backend`, `idr_backend_fallback`,
`marks_observed`, `mark_unrepresentable` (a mark the wire cannot describe: it is
reported failed so the library marks again), `ltr_recoveries_requested`,
`ltr_mark_failed_sent` and `backend_demotions` (the `h264 refs` line has the
`backend` too, and the manager's own counters). A non-zero
`idr_backend_fallback` outside a demotion is the library's own fallback and
worth a look.

**Licence.** "OpenH264 Video Codec provided by Cisco Systems, Inc." is logged
when a session opens (`openh264 session open`). Cisco's patent grant covers
only the binary Cisco itself builds and distributes, under conditions including
that the user can turn the codec off (`GHOSTFRAME_H264_BACKEND=vaapi` never
loads it) and that this attribution is shown. A library built by
a distribution from the source carries no grant; patent licensing is the
operator's decision, and ghostframe fetches no binary. `NOTICE`, the README and
`ghostframe-server --help` say so.

**Tests.** `openh264_*` lib tests need a library (`libopenh264-7` on
Debian/Ubuntu); they fail with the install hint, by design, when it is missing.
They and the scenes load the library the daemon would
(`GHOSTFRAME_H264_OPENH264_LIB` through `config`, else the system's), so
`just test-openh264 /abs/path/libopenh264.so.2.4.1` runs both against one
layout (DEVELOPERS.md says how to unpack 2.4.x without installing it). CI's
`ubuntu-24.04` runner installs 2.4.1, so CI runs the 40-byte layout and
developer machines on 2.6.0 the 56-byte one; the scenes were run on both, with
the same numbers except where the library differs by a frame or two.
`Openh264Sim` is a model of the library's marking and recovery behaviour,
checked against the real library by a differential test and by a closed loop
(encoder, manager, client gate and decoder model, loss and reorder).

`browserless_h264` `openh264_scenes` run design T3 on the real library, in
`PcmMode::OpenH264`: each frame's canvas (a marker per 16x16 cell as nine flat
4x4 blocks, one bit each, 192 levels apart, in the middle of a noisy border) is
encoded inline and the client's picture is read back by the nearest level of
each block, so a lossy codec is not a wrong picture and a drifted cell is. The
oracle is the comparison with the canvas the source painted: a deliberately
stale paint is a wrong picture (a scene asserts that), and the reader's margin
is asserted (no block farther than 8 from its level, 4 at baseline; the two
scenes that starve the rate control on purpose, 6 and 9, allow up to the 64 at
which the reader calls a block ambiguous, against a halfway point of 96). The
truth log's reference of a frame is the manager's own reading of the stream,
so `header_ref_mismatches` and `refs_to_undisplayed` are not oracles for
correctness here. The freeze bounds are absolute (two recoveries and the
freeze allowance: 573 ms; at most 700 ms frozen in all), not scaled by how much
was lost, so a slower recovery cannot raise them. Scenes: clean, iid 1 and 5 %
loss, bursts, lost 0x05 frame feedback, reordering, tile re-entry, a lost IDR,
a capacity drop (3 to 0.8 Mbit/s, with a steady load of new texture so the
library's rate control is what holds it: the stream must stay within 1.2 x the
share of the estimate in every second, and at least 0.6 x on average), a heavy
scene change. Scenes that need explicit references (the slot-overwrite race,
non-reference probe P frames) remain `refs_scenes` only.

**Recovery latency against the RefManager twin** (5 % independent loss, 10 s,
three seeds, `refs_scene_1` against `openh264_scene_1`; 2.6.0 and 2.4.1 gave
the same openh264 figures). Longest stretch without a correct picture: openh264 233,
234, 134 ms; twin 193, 255, 199 ms. Time frozen beyond the allowance:
openh264 136, 136, 2 ms; twin 193, 125, 102 ms. Recoveries made: openh264 11,
12, 15; twin 23, 30, 28. Pictures the encoder never got to show: openh264 38,
41, 46; twin 72, 77, 73. The two are in the same range, openh264 slightly
better on frozen time and recoveries. It is not a like-for-like comparison:
the twin's PCM frames are larger, it marks every frame (about 100 anchors
against openh264's 8 to 10, a mark every 30 frames).

**What is not covered in CI.** Every H.264 end-to-end test (`e2e_mode_switch*`,
`e2e_h264_*`, the headroom guard and loss override) is in `ci/skip-list.txt`, so
CI never decodes an openh264 stream in a browser: WebCodecs on the observed
stream (MMCO 3, POC type 2) is checked locally by `e2e_h264_openh264_motion`
(forces the backend with the GPU harness, moves a spinner, and checks the
server's `h264 refs` / `h264 stats` lines show the library's session and
`marks_observed`). `e2e_mode_switch_chromium` and `tests/h264.rs` count an
openh264 session as an acked-reference outcome when libva-direct is absent;
`GHOSTFRAME_E2E_REQUIRE_VAAPI=1` still means libva-direct.

### Known limits

- Probe padding stalls a reordering path on Phase A: with the rate policy
  running and 8 ms of reordering on a 20 ms link, the scripted CBR stream sent 39
  frames in 6 s against 164 on a clean path (the padding cluster fills quinn's
  FIFO ahead of the frames). The acked-reference loss and reordering scenes now
  run with the rate policy on (`refs_rated`): under 8 ms and 45 ms of
  reordering the stream makes at least 0.8 of the frames it makes without the
  policy (measured 0.93 to 0.98), with one IDR. The raise (off by default) keeps
  off for 5 to 10 s after a late acknowledgement for the same reason.
- The step-up population reports the first sample over `0.8 x` the new capacity
  (`reached`) beside the sustained metric (`sus_est`, `sus_use`); the gates use
  `sus_use`. `reached` counts a probe's transient spike.
- The model's raise profile and post-window dip are one VCE's (the RX 480, T4);
  the P-frame cap is soft (`frames_over_cap` observes it).
- A raise in the window of a probe that fails (a real loss during it) costs the
  frames' picture quality, not padding bytes; `raised_frame_lost` counts them,
  and `pads_lost` (`h264 stats`) the probe pads the loss path judged lost, each
  of which pauses the raise.
