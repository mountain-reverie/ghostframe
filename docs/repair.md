# How a lost datagram gets repaired

This document describes how the server finds out that a datagram did not
arrive and what it does about it. Every server-to-client datagram is
accounted for in a per-transmission ledger. Lost content is repaired by up to
four mechanisms that share that ledger: loss-detector retransmission (ARQ),
client NACKs, Reed-Solomon forward error correction (FEC v2) and, for H.264,
frame-level recovery from an acknowledged reference. The send rate is a
separate subject and lives in [congestion-control.md](congestion-control.md).

Contents:

1. [Identities: record, bundle, transmission](#1-identities-record-bundle-transmission)
2. [The transmission ledger](#2-the-transmission-ledger)
3. [ARQ: verdicts, probes, NACKs, the cache](#3-arq-verdicts-probes-nacks-the-cache)
4. [FEC v2](#4-fec-v2)
5. [The adaptive controller](#5-the-adaptive-controller)
6. [How the mechanisms hand over to each other](#6-how-the-mechanisms-hand-over-to-each-other)
7. [H.264](#7-h264)
8. [Accounting](#8-accounting)
9. [Counters and log lines](#9-counters-and-log-lines)

Related: [architecture.md](architecture.md), [wire-protocol.md](wire-protocol.md),
[codecs.md](codecs.md), [design/h264-transport.md](design/h264-transport.md),
the FEC design history in [specs/fec-v2/fec-v2-design.md](specs/fec-v2/fec-v2-design.md)
and [specs/fec-v2/fec-v2-rev6.md](specs/fec-v2/fec-v2-rev6.md), and the frozen
frame header in [specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md).
The full field list of each log line is in [../AGENTS.md](../AGENTS.md).

## 1. Identities: record, bundle, transmission

Three identifiers exist, and the code uses the word `wire_seq` for two of them. The record id is server-internal: it is not in the record's bytes (the header's 4 `wire_seq` bytes are written as 0 and ignored, and go with the layout cut).

| Name | What it names | Allocated by |
|---|---|---|
| record | One inner datagram: a tile pass, an H.264 fragment, a probe pad. | `RecordIdAllocator` (`reliable_emitter/record_id.rs`), one per *transmission of content* |
| record id (`RecordId`; `wire_seq` in the code) | The record's id. A retransmission of the same content is a new record with a new id. Held beside the bytes (the emission queue, the parked meta, the ledger's `records`), never in them. An ACK entry or CONTENT_REJECTED `(bundle_seq, record_idx)` maps back to it through the ledger (`TransmissionLedger::record_for`, which also returns the record's content; CONTENT_REJECTED falls back to the recent-bundle ring). | the emitter |
| bundle / `bundle_seq` | One framed datagram on the wire (SOURCE, REPAIR or PLAIN frame, see [section 4](#4-fec-v2)) holding one or more records. | `Packer` (`fec_tx/packer.rs`) |

The ledger, the loss detector, the ACK and the bandwidth estimator all work on
the **bundle**. A bundle is one transmission. Its ledger key is `bundle_seq`;
the ledger, `BweSample`, `AckArrival` and the loss path call that key
`wire_seq`. The record `wire_seq`s inside it are what the emitter's caches
(`latest_ws`, `judged_ws`) know content by. Wherever this document says
"transmission", it means a bundle.

`EmitKey` (`reliable_emitter/mod.rs`) is the logical identity of a tile pass:
`(frame_seq, tile_x, tile_y, pass_idx)`. `Content` is what a record carries:
`Tile(EmitKey)`, `H264Frag { frame_seq, frag_idx }` or `Pad(wire_seq)`.

The client acknowledges bundles with the **ACK** (`0x01`,
`ghostframe-protocol/src/fec/feedback.rs`): a batch of up to
`FEC_MAX_ACK_ENTRIES` (72) entries of 8 bytes, each `bundle_seq` (u32) plus
`arrival_us`, the client's monotonic clock at arrival in microseconds, wrapping
at 32 bits. The client (`ghostframe-client-core/src/fec_rx/ack_batcher.rs`,
`AckBatcher`) flushes at 64 fresh entries
(`MAX_FRESH_ENTRIES_PER_BATCH`) or 5 ms after the first queued entry
(`FLUSH_INTERVAL_US`), and appends the last `ACK_OVERLAP_COUNT` (8) fresh
entries of earlier batches so a lost ACK datagram is usually covered by the
next. An ACK names every arriving bundle: SOURCE, REPAIR and PLAIN alike. A
source the client *rebuilt* from repair symbols is never acknowledged as an
arrival. There is one ACK; a first byte that is not a registered datagram type
(an old client's ACK revision, say) is counted as unroutable
(`unroutable_inbound_datagrams`).

## 2. The transmission ledger

`TransmissionLedger` (`ghostframe-lib/src/transport/transmission_ledger.rs`)
records every bundle the server hands to quinn and gives each exactly one
fate: acknowledged, declared lost, or forgotten. It is separate from the
retransmit cache on purpose. The cache is keyed by content and is emptied when
a tile is superseded, which on a busy screen is most of the time. A congestion
controller needs to know whether a *packet* arrived, not whether its *content*
is still wanted, so `cancel_for_tile` never touches the ledger.

Bounded by `TRANSMISSION_LEDGER_CAPACITY` (16 384, `io_bridge/bwe_glue.rs`).
The tombstone ring has the same capacity.

### 2.1 Departure stamps

A transmission carries `emit_us` (when it was built) and, once quinn sends it,
`depart_us` and `dep_idx`, its position in the order datagrams left quinn's
FIFO. `DepartureTracker` (`departure.rs`) mirrors quinn's datagram queue to
learn when each datagram left. Loss detection counts in `dep_idx` and times
from `depart_us`, never from `emit_us`, so the host's own queue is not read as
network delay. `mark_departed` sets both. The bandwidth estimator is also
given `depart_us` as the send time.

### 2.2 Fates

- **Acknowledged** (`resolve_at` returns `Resolution::Live`). Releases the
  content (cache entries, H.264 fragments, coverage) and feeds RTT, delivery
  rate and bandwidth samples.
- **Declared lost** (`detect_losses_at`, `declare_lost_by_pto`). The record
  leaves the live set, a tombstone is kept, and the caller gets
  `(wire_seq, Transmission, LossReason)`.
- **Forgotten** (`forget_undeparted`, `forget_outstanding`). The sender took
  the bundle back with no verdict (a superseded H.264 fragment removed from
  the emission queue, or a probe that found its H.264 content gone). Neither
  delivered nor lost; no estimator is told.

Counters: `LedgerStats` carries `lost_packet_threshold`,
`lost_time_threshold`, `lost_pto`, `spurious_losses`, `lost_records`,
`spurious_lost_records`, `unknown_acks`, `capacity_evictions`,
`tombstone_evictions`, `forgotten_before_departure`,
`forgotten_without_verdict`.

### 2.3 Loss rules

`LossReason` is `Packet`, `Time` or `Pto`. The rules follow RFC 9002 section 6.1
and the reordering window of RFC 8985 section 6.2.

- **Packet threshold.** A transmission is lost when `K_PKT` or more later
  departures have been acknowledged. `K_PKT` starts at `K_PKT_INITIAL` (3) and
  rises by one, to at most `K_PKT_MAX` (8), when more than
  `ADAPT_SPURIOUS_PERCENT` (10 %) of the last `ADAPT_WINDOW` (64) packet
  verdicts were contradicted by a late ACK, and at least
  `ADAPT_MIN_VERDICTS` (32) verdicts are in the window (`note_spurious`).
  It never goes back down within a session.
- **Time threshold.** A transmission is lost when a later departure has been
  acknowledged and it departed at least `time_threshold` (plus the
  reordering window, [2.4](#24-spurious-losses-and-the-reordering-window))
  ago, measured from now, not from the newest acknowledged departure
  (`detect_losses_at`). `loss_path::time_threshold` is `9/8 x max(srtt, latest_rtt)` of the
  emitter's own RTT estimator (departure to ACK receipt, so it measures the
  application acknowledgement, not quinn's transport ACK). The event loop
  wakes for `next_loss_time`, so a hole followed by fewer than `K_PKT`
  departures is found at about 9/8 of a round trip.
- **Both rules need an acknowledged later departure.** A queue that neither
  drops nor reorders produces no verdict however deep it gets. That is
  correct; delay is the estimator's signal, not the ledger's.
- **Probe timeout** (`Pto`). See [3.2](#32-the-probe-timeout).

Patience for probe bursts: a datagram of the H.264 stream (a fragment or a
pad, never a tile) that departed inside a marked probe burst is judged by the
time rule only after `BURST_REORDER_FACTOR` (3) times the threshold
(`is_patient`). The burst ends `PROBE_BURST_DRAIN` (300 ms) after its window
closes.

### 2.4 Spurious losses and the reordering window

An ACK for a bundle already declared lost resolves its tombstone
(`Resolution::Late`). That is a **spurious loss**: counted
(`spurious_losses` equals `acked_after_declared_lost`), its content is still
released, and its timing is *not* given to the estimators as a delivery (it
was already reported lost, or withdrawn). The RACK-style reordering window is
learned from these:

- `reo_wnd` starts at zero. A contradicted *packet* or *time* verdict
  (`learn_reordering`) raises it by `min_rtt / REO_STEP_DIVISOR` (8) steps, at
  most one raise per round trip, up to `min(min_rtt / REO_CAP_DIVISOR (2),
  REO_CAP_FALLBACK (50 ms))`. A probe-timeout verdict never teaches it, and a
  late ACK after an ACK-path stall counts as `reo_stall_skips`, not as
  reordering.
- With the window open, a packet verdict also needs the newest acknowledged
  departure to have left at least `reo_wnd` after the transmission. Inside
  the window the count rule stays at the learned depth (`reo_depth`, at most
  `REO_DEPTH_MAX` = 64), or at the ordinary count once later departures have
  been quiet for `reo_wnd`. These are `ReoBranch::{Open, Depth, Quiet}`,
  counted in `reo_judged_depth` and `reo_judged_quiet`. The time rule's
  threshold grows by `reo_wnd`. The window is capped at use, not only when
  learned: `detect_losses_at` and `next_loss_time` read
  `reo_wnd.min(time_threshold / 2)`, so a window learned on a slow path cannot
  outlive a move to a fast one.
- The window returns to zero after `REO_PERSIST` (16) quiet loss episodes, but
  an episode only counts when no verdict was contradicted for
  `max(REO_QUIET_SPAN (30 s), 2 x time threshold)`.

### 2.5 What the verdict does

`expire_transmissions` (`io_bridge/bwe_glue.rs`) runs `loss_path::detect`,
which asks the emitter for a retransmission of each record whose content is
still current ([3.1](#31-verdict-driven-retransmission)), then
`report_loss` for each lost transmission:

1. The ledger loss gate classifies it (`QueueLossClassifier`, [5.4](#54-the-ledger-loss-gate)).
2. It goes to `LossConfirmer` (`fec_tx/loss_confirm.rs`) and is **held**.
   goog_cc is told of it only when the client's LOSS_REPORT counts a gap for
   it. A stalled ACK path declares hundreds of phantom losses for datagrams
   the client holds; the report's `lost_pre_fec` is a budget of confirmable
   gaps, so phantoms are never released. A held verdict expires after
   `TTL_MS` (2 s) *and* `MIN_NEWER_SENT` (128) newer sequences sent, or at
   `MAX_AGE_MS` (10 s) regardless; a late ACK withdraws it. Probe padding and
   datagrams that departed inside a probe window are withheld from goog_cc
   (`in_probe_burst`).
3. It enters the sender-side loss window that feeds the frame-mode
   classifier (`LossWindow`).
4. `RecentBundles` remembers its records for a late CONTENT_REJECTED.

## 3. ARQ: verdicts, probes, NACKs, the cache

### 3.1 Verdict-driven retransmission

`ReliableTileEmitter::request_retransmit(content, wire_seq, cause)`
classifies the request (`classify_retx`) and returns a `RetxRequest`:

| Result | Meaning |
|---|---|
| `Queued` | Content is current. One retransmission waits for budget in `pending_loss`. |
| `ContentGone` | The pass is not cached: acknowledged, superseded or retired. |
| `NewerInFlight` | A newer transmission of the pass exists (`latest_ws` differs); its own verdict is coming. |
| `AlreadyQueued` | A loss request or a NACK repair already waits for this pass. |
| `NotRetransmitted` | A *loss* verdict on a fragment of an H.264 P frame. The caller recovers differently ([7](#7-h264)). |
| `Deferred` | The pass has already been resent `LOSS_RETX_MAX_ATTEMPTS` (3) times by the loss path. |
| `Disabled` | `GHOSTFRAME_NO_RTO=1`. It exists only in test builds (the `test` and `test-loss-injection` features, `DiagnosticsConfig::no_rto`); a release daemon ignores it. |

`RetxCause` is `Loss`, `Probe` or `Handoff`. `classify_retx` treats only
`Loss` as loss-like, so the attempt cap and the P-frame rule apply to a loss
verdict alone. A `Probe` is exempt from both (it resends a P fragment to draw an
ACK). A `Handoff` (an FEC block gave up,
[6](#6-how-the-mechanisms-hand-over-to-each-other)) is exempt too, and
`GHOSTFRAME_NO_RTO` does not turn it off.

`loss_attempts` counts the resends made from `pending_loss` (verdict, probe and
hand-off): `tick_loss_budgeted` and `resend_h264_fragment` increment it for
every cause, though only a loss verdict is held to the cap. A client NACK says nothing about whether the path is losing the pass, so
NACK repairs do not count toward the cap. A `Deferred` pass is left to its own
deadline: `last_sent_at` plus the probe timeout at its attempt count, which
doubles with each resend (`defer`, `take_due_deferred`). `loss_path::detect`
serves due deferred passes every turn, at most `PROBE_COUNT` (2) per turn, so
they are served while ACKs flow, which the single connection timer is not.

Queued retransmissions leave under the admission bucket in this order
(`AdmitClass::PRIORITY`): NACK repair, then loss retransmission
(`tick_nacks_budgeted`, `tick_loss_budgeted`), then first sends. Each
retransmission gets a fresh record id (and a new emit stamp), and travels in a
new bundle, so the ledger can tell which transmission an ACK refers to.

### 3.2 The probe timeout

There is one probe timer per connection, not one per pass
(`reliable_emitter/pto.rs`, `loss_path::probe`).

- Interval: `RttEstimator::pto_interval` (RFC 9002 section 6.2: `srtt + max(4 x
  rttvar, 1 ms) + max_ack_delay`, with `MAX_ACK_DELAY` = 5 ms; 1004 ms with no
  sample), doubled per consecutive expiry since the last ACK (exponent capped
  at 8), held to `RTO_BACKOFF_MAX` (5 s, `GHOSTFRAME_RTO_BACKOFF_MAX_MS`).
- Deadline: `pto_deadline` is the later of the newest departure, the newest
  ACK and the last expiry, plus the interval. Any ACK restarts it. It is not
  armed while the cache and the H.264 cache are empty.
- On expiry (`probe`): scan the newest outstanding transmissions from the back
  of departure order (`PROBE_SCAN` = 32 records per round, up to
  `PROBE_MAX_ROUNDS` = 32 rounds) and queue at most `PROBE_COUNT` (2)
  retransmissions. The probe draws an ACK, and the ACK lets the threshold rules
  find whatever else was lost.
- A transmission whose every record's content is gone is declared lost on the
  spot (`LossReason::Pto`) so a dead tail cannot occupy the probe. An H.264
  fragment whose cache entry is gone is *forgotten* instead, with no verdict:
  it may have been trimmed, not lost.
- A candidate in an FEC block that still owes its outcome is not resent. The
  probe asks for one new repair row of that block (`repair_asks`,
  `BlockTable::on_pto`), a transmission of its own that draws the same ACK.

### 3.3 Client NACKs

There are two client-driven NACK paths, both carried as TILE_NACK datagrams
(`0x05`, `NackBatcher` flushes at 64 entries or 5 ms).

- **Gap NACK.** When a tile pass arrives and a lower pass of the same
  generation is missing, the client queues a NACK for the missing pass,
  debounced `NACK_DEBOUNCE_US` (50 ms). Before sending it re-checks the
  coverage bitmap and drops a pass that arrived meanwhile
  (`flush_pending_nacks`). Pass-major order, so pass 0 of every tile goes
  before pass 1 (`ghostframe-client-core/src/lib.rs`).
- **Tail sweep.** Every `TAIL_SWEEP_INTERVAL_US` (500 ms), `tail_sweep`
  re-queues the missing passes of any tile that has gained no pass for
  `TAIL_FALLBACK_US` (1.5 s). Only passes with **gap evidence** are asked
  for (`CoverageEntry::gap_evidence_mask`): a missing pass is known to be lost
  only if a higher pass of the same generation arrived (the server sends a
  tile's passes in order). Silence alone is not evidence; the server may not
  have sent the pass yet. A tile gets `MAX_TAIL_SWEEP_ATTEMPTS` (6) sweeps
  without progress and then stops asking. Consequence: a lost *final* pass of
  a tile has no gap evidence and no client-side repair; the server's
  verdict, probe or the 30 s retirement ([3.4](#34-the-retransmit-cache)) is
  its only repair.

Server side (`dispatch_tile_nack_datagram`): each entry goes to
`ReliableTileEmitter::on_nack`. A NACK names a pass the client never received,
so it cannot echo the right `frame_seq`; the cache looks up exact `EmitKey`
first, then by content `(tile_x, tile_y, pass_idx)` and resends the newest
entry (`nack_resolved_by_content`). Repeats are deduplicated
(`nack_deduped`). A request waits in `pending_nacks`, oldest first, and is
served first in the admission order. A NACK for a pass an FEC block
still protects (`BlockTable::tile_protected`, checked only with the FEC block
machinery on, `fec_machinery()`) is counted in `dispatch_tile_nack_datagram`
(`nack_on_protected`); the server does not refuse it. The loss path plays no
part in that count. A miss is split into "still queued in the scheduler"
(`nack_miss_pending`) and "not owed any more" (`nack_miss_not_owed`).

### 3.4 The retransmit cache

`RetransmitCache` (`reliable_emitter/cache.rs`) holds the emitted datagram of
each unacknowledged tile pass by `EmitKey`, with `first_sent_at`,
`last_sent_at`, `attempts`, `loss_attempts`, `latest_ws` and the probe tag. It
has **no capacity bound**: a first paint at 1080p is about 28 000 tile-passes,
and an LRU bound once left half of a burst with no coverage
(`lru_eviction` is always 0 and kept as a tripwire).

An entry leaves the cache by:

- **ACK** of a bundle carrying it (`on_ack`), live or late. Also by
  RECOVERED, which releases content without resolving the ledger entry.
- **Supersession.** A new encode of the tile bumps its generation and calls
  `cancel_for_tile`, which drops every entry for the tile. A superseded pass
  is never resent; a loss verdict on it returns `ContentGone`. The client
  mirrors this: a newer `frame_seq` replaces the tile's whole coverage entry.
- **Age.** `sweep_stuck_entries` (every `STUCK_SWEEP_EVERY_TICKS` = 30
  ticks) retires entries first sent more than `STUCK_ENTRY_AGE` (30 s) ago
  and forces a re-dirty of the screen, so the tile is re-encoded at a current
  `frame_seq` instead of resending a stale snapshot. A warning is logged;
  sustained non-zero means acknowledgements are not retiring content the
  normal way.
- **Session end.** `clear_cache` on connection loss.

The scheduler also has a priority-tile retry (`retry_after`, set from the
emitter's first-attempt PTO). It is a fallback for a pass nothing else holds;
it never resends a pass the cache owns.

### 3.5 CONTENT_REJECTED

The client can receive a datagram intact and still refuse its content (CDF 5/3
prevalidation). It reports `(bundle_seq, record_idx)` on the repair-status
stream ([4.5](#45-the-repair-status-stream)). The server (`on_content_rejected`)
finds the records in the ledger, or in `RecentBundles` (the last
`RECENT_BUNDLES` = 4096 bundles that left the ledger), because the ACK may
already have released the cache entry, and resending the same bytes could
fail again. A tile is **re-encoded fresh** (`reencode_tile_fresh`: cancel what
is in flight, invalidate the baseline). An H.264 P fragment makes its frame
suspect, as a loss verdict does; an IDR fragment starts a new epoch. Congestion
state is untouched. Counters: `content_rejected_rx`,
`content_rejected_tile`, `content_rejected_h264`, `content_rejected_unknown`.

## 4. FEC v2

FEC v2 is one Reed-Solomon erasure code over every protected first send. It is
always on and has no switch (`FecMode::Adaptive`); the off and fixed modes
exist only in tests and the browserless harness. The adaptive controller
decides when repair is live: until loss is shown, every bundle is PLAIN and
loss is repaired by ARQ alone.

### 4.1 Frames

Every server-to-client datagram is a frame
(`ghostframe-protocol/src/fec/frame.rs`; layout frozen in
[specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md)). Byte 0 bits 7-6
are the kind; kind `00` is reserved and rejected.

| Frame | Header | Contents |
|---|---|---|
| SOURCE (kind 01), 8 B | LAST flag (bit 5), `T_adv` code (bits 4-2), scheme (bits 1-0); `bundle_seq` u32, `block_id` u16, `idx` u8 | records |
| REPAIR (kind 10), 9 B | RTT hint code (bits 5-2), scheme; `bundle_seq`, `block_id`, `k` u8, `repair_idx` u8 | one coded symbol |
| PLAIN (kind 11), 5 B | reserved bits zero; `bundle_seq` | records, outside any block |

Records inside a frame are `[len u16][bytes]`. A coded symbol is
`[len u16][bundle_seq u32][records]`, so a rebuilt source also says which
bundle it was (`FEC_SYMBOL_OVERHEAD` = 6). A block holds at most 256 symbols
(`FEC_MAX_SYMBOLS`; with `repair_idx` counted from 0, `k + repair_idx <= 255`).

### 4.2 The code

Repair rows are GF(2^8) Cauchy combinations of the block's source symbols
(`fec/coef.rs`, `fec/codec.rs`). The coefficient of source `j` in row `i`
depends on `(i, j)` only, never on `k` or on how many rows were planned. That
is what lets the server fold sources in as they are sent and send more rows
later (on request, on probe) from the same code. Row 0 is all ones, so one loss
is rebuilt by XOR. Any `k + rows <= 256` is MDS. Decode solves only the
`e x e` system for the `e` missing sources.

Which records are protected: first sends of tiles and H.264 fragments
(`WireClass::Critical`, `Refinement`, `H264`). Retransmissions, hand-offs,
pads and control datagrams travel PLAIN (`bundle_tx.rs`, `protect`). A bundle
of a block must leave room for its own repair: record bytes are bounded by
`max_dg - FEC_RECORDS_HEADROOM` (15).

### 4.3 Blocks and close causes

The packer (`fec_tx/packer.rs`, `fec_tx/blocks.rs`) groups protected bundles
into a block and closes it for one of these causes (`CloseWhy`):

| Cause | Rule |
|---|---|
| `KMax` | The block reached `k_max` sources. |
| `Time` | `t_ms` elapsed since its first source was sealed (`close_if_due`, once per loop turn in `service_blocks`). |
| `Empty` | The admission pump ran dry. The last bundle is sealed with LAST, or, if its sources were sealed in earlier pumps, the block closes without LAST. |
| `Mtu` | The path MTU shrank so that a repair of the longest symbol no longer fits (`close_for_mtu`). Closed at its current size without LAST. |
| `Declined` | The client declined the block while it was still taking sources (`blocks_on_declined`). Nothing is repaired. |

Changing the live parameters closes the open block first, under the
parameters it was built with (`apply_fec_live`).

At close, `r` repair rows are encoded for the block
(`process_closed_blocks`), `r` from the adaptive controller
([5.2](#52-sizing-r)). If a repair of the longest symbol does not fit
`max_dg`, the rows are dropped (`repairs_dropped_mtu`). Repairs are queued as
`RepairJob`s and admitted as `Critical` bytes by `service_pending_repairs`; a
`bundle_seq` is allocated once the row is admitted and sealed, so a repair
still queued does not leave a gap the client counts as lost. If quinn then
refuses the sealed REPAIR it waits in `pending_bundles` and is offered again.

### 4.4 Advertised timing

Server and client derive the recovery windows from one table in
`ghostframe-protocol/src/fec/timing.rs`.

- **`T_adv`**: each SOURCE carries the block's advertised span as a 3-bit code.
  The block advertises the smallest table entry at least `t_ms` plus
  `QUEUE_TARGET` (10 ms, `BlockSpan::for_t_ms`). Table (`T_ADV_US` by code 0-7):
  33, 10, 15, 20, 25, 40, 50, 66 ms. Code 0 means "nothing advertised" and is
  read as 33 ms.
- **RTT hint**: each REPAIR carries the smoothed RTT, rounded up, in a 4-bit
  code (`RTT_HINT_US`: sqrt 2 per step from 4 ms; 0 is unknown; code 15
  saturates at 512 ms). `rtt_hint_now` on the server.
- **First window**: the client waits `T_adv + ALLOWANCE_US` (10 ms) after the
  block's first arrival (`first_window_us`; 43 ms with no advertisement).
- **Request round**: after asking for a row, it waits `hint + REQUEST_MARGIN_US`
  (30 ms) (`request_round_us`; 43 ms with no hint).
- **H.264 skip**: an H.264 block is declined without a request when the hinted
  RTT exceeds `H264_LIFE_US` (66 ms), because the frame is superseded by then
  (`h264_skips_request`).

### 4.5 Client behaviour and the repair-status stream

`BlockStore` (`ghostframe-client-core/src/fec_rx/blocks.rs`) keeps the coded
symbols of up to `FEC_RX_MAX_OPEN_BLOCKS` (64) blocks, at most
`FEC_RX_MAX_HELD_BYTES` (4 MiB), within a window of `FEC_RX_BLOCK_WINDOW`
(1024) block ids. A source that arrives is dispatched at once. When enough
symbols are held it rebuilds the missing sources and dispatches them too.

When the first window ends without the block complete, `on_timeout`:

1. If the block is not requested yet, and it is not an H.264 block that
   `h264_skips_request` rules out, sends **one** REPAIR_REQUEST entry
   `{block_id, have, missing, first_new_idx}` (`0x0B`, at most
   `FEC_MAX_REPAIR_REQUEST_ENTRIES` = 16 per datagram) and waits the request
   round. `k` may be unknown to the client (no LAST, no REPAIR seen); then it
   asks for one row.
2. Otherwise (already requested, the skip applies, or a decode problem) it
   gives the block up and sends **DECLINED**.

Three records travel on the **repair-status stream**, a reliable
client-opened bidirectional stream whose first byte is the stream kind
`STREAM_KIND_REPAIR_STATUS` (`0x02`), each `[type u8][len u16][body]` with
`len <= 1020` (`ghostframe-protocol/src/fec/repair_status.rs`). The server counts a malformed
stream in `repair_status_malformed` and ignores the rest of its bytes. They are sent once; quinn or the browser retransmits them.

| Record | Type | Meaning |
|---|---|---|
| RECOVERED | `0x10` | These `bundle_seq`s were rebuilt from repair symbols. Content is delivered; release it. |
| CONTENT_REJECTED | `0x11` | `(bundle_seq, record_idx)` arrived and was refused. See [3.5](#35-content_rejected). |
| DECLINED | `0x12` | The client gave up on `block_id`: reason (`Pruned`, `Evicted`, `InvalidSymbol`, `LengthBound`, `HeaderMismatch`), `k`, and a bitmap of missing indices. |

The client also sends a LOSS_REPORT (`0x07`) every
`LOSS_REPORT_INTERVAL_US` (250 ms), or earlier once `LOSS_REPORT_COUNT_TRIGGER`
(128) datagrams (received, plus lost in settled runs) have been counted. It carries pre-FEC loss from `bundle_seq` gaps counted after a
`REORDER_WINDOW` (64) of newer sequences (`wire_loss.rs`), the run-length
histogram, and recovered and residual counts. A run still open is closed after
`OPEN_RUN_MAX_US` (1 s) so a long outage arrives whole.

### 4.6 The block table

`BlockTable` (`fec_tx/block_table.rs`) is the server's state machine for blocks. It is
pure: the bridge feeds it what happened and it answers with `Action`s.

Phases: `Sending` (open in the packer) -> `Repair` (closed, waiting for
ACKs) -> `Deferred` (the client holds at least `k` distinct symbols, so a
RECOVERED or DECLINED is on its way) -> closed.

Every source ends in exactly one `Outcome`: `Acked`, `Recovered`, `HandedOff`
(tile content went back to ARQ) or `Lost` (told to the H.264 manager).

Inputs and what they do:

- `on_arrival` (an ACK, live or late): the source is `Acked`.
- `on_recovered`: the source is `Recovered`.
- `on_request` (REPAIR_REQUEST): serves
  `needed = max(k - have, missing, 1 if have == k)` fresh rows starting at
  `max(first_new_idx, next_row)`. A request is capped at
  `r + EXTRA_ROWS_BEYOND_R` (4) extra rows per block in total
  (`request_over_cap`), may not exceed row `255 - k`, and marks the block
  `request_served`. `have > k` is malformed and declines the block.
- `on_declined`: hands off every source not yet accounted. The bitmap is only
  a cross-check (`declined_bitmap_extra`, `declined_k_mismatch`). Close reason
  is `Declined`, or `DeclinedLate` if a request had been served.
- `on_timer`, three timers per block, each an instant plus a constant plus an
  RTT-dependent slack:
  - **`T_lr`** (tail-loss repair): `T_adv + 10 ms` after the last symbol was
    sent, plus `srtt + 2 x rttvar`. Sends one proactive extra row if no request
    arrived (`block_t_lr_fired`).
  - **Release deadline.** Tile: `last_sent + T_adv + 10 ms + request_round +
    srtt + max_ack_delay` (`tile_deadline`). H.264: `T_adv + (request_round -
    10 ms) + srtt + max_ack_delay + RAF_ALLOWANCE` (17 ms, the browser
    batching datagrams once per animation frame) (`h264_deadline`), which is
    3 ms before the tile deadline for every code and hint. At the deadline the
    still-open sources are released: tile content is handed to ARQ, H.264
    fragments are told to the manager as lost.
  - **Deferral alarm.** A `Deferred` H.264 block that stays so for `2 x srtt +
    H264_DEFERRAL_SLACK` (100 ms) is released and counted
    (`block_deferral_timeout`); a tile block for `T_DEF` (60 s, `t_def_fired`).
    Both should read 0.
- The round used for the deadline is built from the **largest RTT hint sent in
  the last 1-2 s** (`HintTracker`), because the client keeps the last hint it
  saw, which can lag a rising RTT by seconds. The server's round
  (`Rtt::round`) is never shorter than the no-hint round: it takes the larger
  of `request_round_us(hint)` and `request_round_us(0)` (43 ms), so a small hint
  does not shorten it, and with no RTT sample the no-hint round applies.

Bounds: `FEC_TX_MAX_BLOCKS` (1024) blocks and `FEC_TX_MAX_CACHED_BYTES`
(16 MiB) of source symbols; the oldest block past either is evicted as
`HandedOff` (`block_evicted`). Closed blocks leave tombstones for
bundles a late verdict may name (`TOMBSTONE_RETENTION` 10 s,
`RESOLVED_TOMBSTONES` 4096, hard cap `FEC_TX_TOMBSTONES` 2^18); a verdict on
them answers `Skip`.

Close reasons (`CloseReason`): `Accounted` (the good ending), `Declined`,
`DeclinedLate`, `HandedOff`, `TimedOut`. The adaptive controller reads them.

## 5. The adaptive controller

`FecAdapt` (`fec_tx/adapt.rs`, `fec_tx/adapt_size.rs`) decides whether blocks
are live, how wide they are and how many repair rows each gets. It is sans-IO.
The bridge steps it on every LOSS_REPORT and once per loop turn
(`adapt_step`).

### 5.1 Estimating loss and the clean/engaged state

Inputs per LOSS_REPORT are only `received`, `lost_pre_fec` and
`loss_run_hist`. Two decayed accumulators give `p_hat = lost / total`
(loss rate over all datagrams, repairs included) and a second pair over the run
histogram gives `b_hat`, the mean loss-run length. Decay per report is
`exp(-n / FEC_ADAPT_WINDOW_DATAGRAMS)` (10 000) by count, and
`exp(-dt / FEC_ADAPT_TAU_US)` (10 s) by time, with a minimum mass
`FEC_ADAPT_MIN_MASS` (5000) so a slow link can still release.

State is `Clean` (r = 0, every bundle PLAIN) or `Engaged`.

- **Engage** needs the loss rate *shown* to be above `FEC_LOSS_FLOOR` (0.1 %):
  at least `FEC_ADAPT_MIN_LOSSES` (3) decayed losses and a Poisson upper tail
  at the floor rate of at most `FEC_ENGAGE_ALPHA` (0.0228), read from a faster
  accumulator pair (`FEC_ENGAGE_TAU_US` 5 s). The bar follows the traffic
  volume: more datagrams in the window, more losses needed.
- **Release** is slower: after `FEC_ADAPT_MIN_DWELL_US` (5 s), when the upper
  bound `(l + Z_RELEASE x sqrt(l + 1) + 1) / n` (`Z_RELEASE` 2.33) is under the
  floor.

Three inputs are removed before they count (the last two combine as
`min(kept, lost - excused)` in `LossEstimator::on_report_excusing`: the report
drops the larger of the two exclusions, not their sum):

- **Congested intervals.** A report read while the driver sees a standing
  queue (`GoogCcDriver::standing_queue`: quinn's smoothed RTT above 1.25 x its
  10 s minimum and at least 5 ms over it; see
  [congestion-control.md](congestion-control.md#42-the-estimate-ceiling)) adds its datagrams to `total` and its losses to nothing
  (`adapt_congestion_skips`).
- **Excused losses.** Losses the ledger loss gate charges to the sender, not
  the path ([5.4](#54-the-ledger-loss-gate)) stay in `total` and are left out
  of `lost` (`adapt_losses_excused`).
- **Unrepairable runs.** A run longer than FEC could repair is for the resend
  path, and must neither engage FEC nor raise its estimates
  (`split_runs`). The limit is `repairable_run_limit(k)` = `max(2 x r_cap(k),
  FEC_UNREPAIRABLE_FLOOR (4))`, with `k` the widest block the ladder could
  build at the current rate and the sender's own recent source rate, held at
  its peak for `RUN_LIMIT_HOLD_US` (3 s). The `>32` histogram bucket is always
  left out.

### 5.2 Sizing `r`

Per closed block, `r_for_block(k)`:

1. Smallest `r >= 1` such that the probability that more than `r` of the
   block's `k + r` datagrams are lost is at most `FEC_ADAPT_TARGET` (1e-3),
   from an exact dynamic program (`tail_probability`): i.i.d. loss when
   `b_hat <= 1.05`, else two-state Gilbert-Elliott with mean bad run `b_hat`.
   Memoised per quantised `(p, b)`.
2. Capped by `r_cap(k) = max(1, ceil(k / 4))`, at most `FEC_ADAPT_R_MAX` (32)
   and `255 - k`. When the target is unreachable inside the cap, the cap is
   used and the block is counted as `saturated` (`adapt_saturated`). That is a
   state of the link, not a controller fault.
3. **Declined-share trim** (`DeclinedTrim`): +1 to `r` when more than 1 % of
   the last `FEC_ADAPT_TRIM_WINDOW` (256) closed blocks ended `Declined`,
   until the share falls under 0.5 %. Only `Declined` counts. `DeclinedLate`
   does not, because it measures the request round, not the proactive `r`;
   a `HandedOff` is often a cap eviction and a `TimedOut` an alarm. A window
   under 256 never acts. Times the trim switched on: `adapt_trim_steps`.
4. **Step limit**: for a given `k`, `r` may fall by at most 1 per
   `FEC_ADAPT_NOTCH_DWELL_US` (1 s); a rise is immediate. A fresh engagement
   starts from the untouched sizing.

### 5.3 The span ladder and notches

While `Engaged`, `Ladder::step` picks `(k_max, t_ms)` by notch; the notch moves
at most once per second. Entering or leaving changes the live parameters at
a block boundary. A span that differs from the live one by at most 1 ms and
12.5 % of `k_max` is not applied, so the estimate's wobble does not close the
open block every turn.

| Notch | `t_ms` | `k_max` | Entered when |
|---|---|---|---|
| Narrow | `min(max(5 ms, 6 slots), 20 ms)` (`t_base_ms`, a slot is `max_dg` at the source rate) | 64 (`K_MIN`) | start; `b_hat < 1.25` from Wide |
| Wide | 20 ms (`T_MAX_MS`) | the sources per 20 ms at the rate, clamped to 64..223 | `b_hat > 1.5` from Narrow |
| Frame | the frame interval (`frame_interval_ms`) | `255 - 32` | `b_hat > 6.0` **and** a frame with 20 % repair no longer fits one 255-symbol block (`fill > 1`); left when `b_hat < 4.0` or `fill <= 0.9` |

One block spans a frame in the Frame notch and `T_adv` advertises the frame
interval. The 6.0 and 4.0 are midpoints between measured points, not
measured crossings (`adapt_size.rs`). The gain was measured at 150 Mbit/s and
up; zero entries (`adapt_frame_entries`) at a low rate is expected.

### 5.4 The ledger loss gate

A queue overflow at the host, or a datagram quinn discards itself, is a loss
the stream made, not the path. `QueueLossClassifier`
(`fec_tx/queue_loss.rs`) separates them, so the estimator does not engage FEC
for the sender's own overflow.

- For each acknowledged bundle it computes `q = OWD - min OWD` over the last
  10 s from the departure stamp and `arrival_us` (the clock offset
  is constant, so the windowed minimum removes it). `q` above `Q_SANE_MS`
  (5 s) restarts the base.
- A bundle the ledger judges lost is a **queue loss** (`LossClass::Queue`) when
  the nearest acknowledged bundle before it had `q >= max(Q_FLOOR_MS (80),
  Q_FRACTION (0.8) x q_max)`: it was sent into a queue at about the deepest the
  link has held.
- A bundle quinn discarded locally is **local** (`LossClass::Local`). quinn
  does this on an MTU black-hole event (`drop_oversized`); the bridge checks
  `black_holes_detected` after each quinn call (`check_black_hole`) and stamps
  the discarded bundles. Counters: `adapt_local_discards`, `adapt_black_holes`.
- Either class gives the next LOSS_REPORT a credit of one loss to excuse, for
  `CREDIT_TTL_MS` (2 s). A late ACK of a bundle whose credit was spent
  becomes a debit against the next report.
- Repair and control bundles carry no source records and get no credit, so a
  lost repair is never excused. This under-excuses, which is the safe side.

## 6. How the mechanisms hand over to each other

The rule: a protected source owes its outcome to its block. A ledger verdict
on it still counts as congestion state, but ARQ does not resend it while the
block can still decide.

1. **At verdict.** `BlockTable::protected_block(bundle_seq)` is `Some` when
   the verdict is `Park` (a source of an open, unaccounted block) or `Skip`
   (the outcome was already taken). `loss_path::detect` still declares the
   transmission lost and reports it, but queues no retransmission for it
   (`loss_path::Outcome::protected_suppressed`, logged as
   `protected_timer_suppressed`). PLAIN bundles,
   REPAIRs and unknown bundles are `Pass`: ARQ handles them as usual.
2. **At request.** Missing sources are rebuilt from fresh repair rows
   (REPAIR_REQUEST, `T_lr`, probe-timeout rows). Each such row is a
   transmission of its own: recorded in the ledger, billed as repair
   ([8](#8-accounting)), and registered with the block (`register_repair`) so
   its ACK counts toward the client's held symbols.
3. **At decline or deadline.** The block releases what is unaccounted:
   - tile records become `Action::HandOffTile`, resent as PLAIN
     `RetxCause::Handoff` retransmissions (`block_handoffs`,
     `block_handoff_queued`);
   - H.264 fragments become `Action::ContentLostH264` and go to the
     `RefManager` ([7](#7-h264)).
4. **At RECOVERED.** Content is released without any ACK-side effect: no RTT
   sample, no bandwidth sample, no loss-window entry, no ledger resolution
   (`on_recovered` only peeks at the ledger). The original transmission stays
   outstanding and will be judged lost later, but its block outcome is
   `Recovered`, so the verdict answers `Skip`.
5. **No repair possible.** A block closed with no repair row sent (every row
   dropped for MTU, or `k = 255`) hands off at once
   (`blocks_without_repairs`).

A NACK for a tile pass that a block still protects is served anyway
(counted in `nack_on_protected`); the client has more information than the server there.

(The module comment of `io_bridge/block_tx.rs` says a lost source "still also
retransmits through the loss path". The code does not: `loss_path::detect`
skips the retransmission for a protected source.)

## 7. H.264

An H.264 frame is a set of fragments; one lost fragment loses the frame. The
mechanics are in [design/h264-transport.md](design/h264-transport.md)
(sections 8 and 10). In summary:

- A loss verdict on an H.264 P fragment is not retransmitted
  (`RetxRequest::NotRetransmitted`): the client would decode it 1.5 round trips
  late behind newer frames that chain from it. The loss path reports the
  verdict to the `RefManager`, which marks the frame suspect and plans the next
  frame from an acknowledged anchor instead of an IDR. A probe *does* resend a
  P fragment, to draw an ACK.
- Verdicts on sources of an open FEC block are **parked**
  (`verdicts_parked_by_fec` on `h264 stats`): the manager is not told until the
  block's content outcome (RECOVERED, DECLINED, or its deadline) is known. A
  lost fragment that FEC then rebuilds never shows as a suspect frame.
- The H.264 release deadline is shorter than the tile one ([4.6](#46-the-block-table)),
  and H.264 blocks are declined without a request when the RTT exceeds one
  frame's life ([4.4](#44-advertised-timing)).
- An IDR fragment released by a block is sent again as a `Handoff`. CONTENT_REJECTED
  of an IDR fragment starts a new epoch.
- Padding fragments (probe padding, [congestion-control.md](congestion-control.md))
  are never resent, never protected, and a pad judged lost pauses the probe raise.
- A fragment whose cache entry is gone when the probe meets it is forgotten, not
  declared lost, so goog_cc is not told of a loss nothing observed.

## 8. Accounting

- **Repair rows are transmissions.** Every REPAIR (at close, on request, on
  probe, `T_lr`) is recorded in the ledger and added to the offered bytes
  (`offered_repair_B`). If it were not, the payload fraction would fall to
  about `1 / (1 + rho)` and the estimate ceiling would read a saturated sender
  as unsaturated. The row causes are `RowCause::{Initial, Request, Pto, TLr}`.
- **`Rho`** (`fec_tx/adapt.rs`) is an EWMA (`RHO_TAU_US` 2 s, samples of at
  least `RHO_SAMPLE_US` 250 ms) of repair wire bytes over source wire bytes. It
  reads 0 while blocks are not live and for `RHO_WARMUP_US` (2 s) after they
  go live. The H.264 rate policy clamps it to `RHO_MAX` (0.5) and tells the
  encoder `RATE_SHARE / (1 + rho)` (`RatePolicy::set_overhead`), so source plus
  repair stays at 0.8 times the bandwidth estimate. Near the 300 kbit/s floor
  the total can exceed that by up to `RHO_MAX`.
- **Billing.** `offered_*_B` byte fields still sum to `quinn_bytes_enqueued`.
  Per-class datagram counts are billing entries: one per record plus one
  `Control` entry per bundle for its frame header. The number of datagrams
  quinn took is `offered.bundles`.
- **Verdict units.** A ledger verdict covers every record in the bundle, so
  `lost_by_packet`, `lost_by_time`, `lost_by_pto` and `spurious_ledger`
  count bundles. `ledger_lost_records` and `ledger_spurious_lost_records`
  count records. Each record is resent on its own.
- **Shared risk.** `admit_short_bundle_shared_risk` counts short bundles quinn
  accepted behind another short one with its FIFO non-empty: pairs that can
  share a QUIC packet and so one loss. Observability only.

## 9. Counters and log lines

All lines are cumulative and are logged at the `cumulative emit` cadence,
every `CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES` (60) frames
(`io_bridge/stat_lines.rs`, `io_bridge/frame.rs`). The daemon logs to the
journal at `ghostframe=info`. The complete field lists are in
[../AGENTS.md](../AGENTS.md) ("Reading a live session", "Reading FEC v2").
Which line to read:

| Question | Line | Fields to start with |
|---|---|---|
| What was lost, by which rule, how much was spurious? | `loss path` | `k_pkt`, `reo_wnd_us`, verdicts by rule, `spurious_*`, `pto_fires` and retransmission causes |
| How many retransmissions, and from whom? | `cumulative emit` | `loss_path_resends`, `nack_received`, `emitter_ack_hits`, `emitter_ack_misses`, `retransmit_attempts_total`, `cache_pending_entries` |
| What did the client tell us? | `fec v2 inbound` | `recovered_rx`, `declined_rx`, `repair_requests_rx`, `loss_reports_rx`, `content_rejected_*`; `*_malformed` must be 0 |
| How do blocks close, how many repairs? | `fec v2 blocks` | `blocks_closed_{kmax,time,empty,mtu}`, `block_k_mean`, `repairs_sent`, `repair_bytes`, `closed_declined`, `closed_declined_late`, `block_requests_served`, `pto_repair_rows`, `block_handoffs`; `block_deferral_timeout` and `block_alarms` must be 0 |
| What is the controller doing? | `fec v2 adapt` | `adapt_state`, `adapt_p_hat_ppm`, `adapt_b_hat_x100`, `adapt_k_max`, `adapt_t_ms`, `adapt_frame_notch`, `adapt_r_at_k8`, `adapt_r_at_k64`, `adapt_trim_steps`, `adapt_saturated`, `adapt_queue_losses`, `adapt_local_discards`, `adapt_losses_excused` |
| How is H.264 repaired? | `h264 stats`, `h264 refs` | `verdicts_parked_by_fec`, `idr_*` causes, `tx_recorded`, `tx_acked_live`, `tx_judged_lost`, `tx_forgotten`, `recoveries`, `dead_chain_ms_max` |

Reading rules that are easy to get wrong:

- Zero `repairs_sent` is a clean link or an adaptive controller still `clean`,
  not a broken probe. Zero `repair_requests_rx` means the client never needed a
  second round.
- On a clean 2 Mbit/s start-up, `adapt_queue_losses + adapt_local_discards`
  (the latter counts every datagram quinn discarded, of any kind) equals the
  report's `lost_pre_fec` and the state stays `clean`. A `lost_pre_fec` with
  `adapt_losses_excused` 0 is a gap the loss gate did not close.
- In H.264 mode `tx_recorded >= tx_acked_live + tx_judged_lost + tx_forgotten`;
  the gap is still outstanding. `tx_*` count H.264 fragment records, not bundles.
- A `loss path` verdict covers a bundle. The record count
  (`LedgerStats::lost_records`) is on no log line: it reaches only
  `InstrumentSummary::ledger_lost_records`, which is for instruments.

Env-gated diagnostic probes (off by default; `GHOSTFRAME_RTO_PROBE=1` writes to
standard error with `eprintln!`, `GHOSTFRAME_ACK_ORDER_PROBE=1` logs target
`ghostframe::ackorder`). `GHOSTFRAME_NO_RTO=1` exists only in test builds
(`test-loss-injection`); a release daemon does not read it. See
[../AGENTS.md](../AGENTS.md) "Diagnostic probes".
