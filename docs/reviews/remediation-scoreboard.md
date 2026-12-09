# Remediation scoreboard

Tracks the [remediation orchestration plan](2026-10-10-remediation-orchestration-plan.md).
States: `open` · `in-progress` · `in-review` (PR open) · `merged` · `closed-already-fixed`.

Base for Wave A: origin/master `36cac03` (2026-10-10).

## Closed before the campaign started

| Finding | State | Evidence |
|---|---|---|
| PS-1 O(dirty×backlog) scans | closed-already-fixed | `by_tile` index, fddb711 |
| PC-2 diag `Array.shift()` stall | closed-already-fixed | 9fa65ef |
| PS-M6 scheduler duplicate retry paths | closed-already-fixed | 7b013da, 1abf0c5, 464ae0f |
| Sender-side loss / suspension | closed-already-fixed | e655a20, 3665f69 |
| H.264 oversize-parity fragmenting | closed-already-fixed | 466a3b1 |

## Wave A

Status at 2026-10-11.

| WS | Branch | Findings | PR | State |
|---|---|---|---|---|
| A1 | `security/session-gating` | P0-1, P0-2, transport SEC-M/L | #129 | merged; endpoint slab leak, slot-holding, PalRLE count clamp recorded as not fixed |
| A2 | `security/client-core-hardening` | P0-3, P0-4, client-core SEC-M | #120 | merged |
| A3 | `hardening/ffi-xdaemon-cli` | P0-5, xdaemon/cli availability + quality | #126 | merged |
| A4 | `capi/contracts` | P0-6, P0-7, capi F4–F11 | #119 | merged |
| A5 | `perf/native-client` | native PC-1, PC-M1/M3–M7/M9–M11, Q-M10, published-frame leak | #122 | merged; PC-4, PC-M8, Q-M7 delivery deferred |
| A6 | `web/constants` → `web/demolition` → `web/perf` | R-1, R-2, Q-H1–H3, web PC-1, PC-3 | #121 (constants), #127 (demolition), #131 (perf) | merged |
| A7 | `config/lib-plumbing` | R-3, Q-M4 | #123 | merged |
| A8 | `harness/burst-loss-and-scenes` | protocol §5 instruments | #128 | merged; §5.3 competitive baseline dropped (optional) |
| A9 | `crypto/pqc-provider` | protocol §4.1, SEC-L5 | #124 | merged; Chrome's hashed-WebTransport path stays classical |

## Found during Wave A, scheduled later

| Item | Where | Scheduled |
|---|---|---|
| BWE startup ladder truncated, cwnd ↔ budget loop, slow settling | [findings](2026-10-11-bwe-startup-findings.md) | WS-D1, after Wave B |
| Browserless harness drains at 100 ms, bills 33 ms | same | WS-D1 step 1 |
| `native_client_renders_the_test_pattern_into_an_exported_dmabuf` reads blue for red on the dev host, on master | PR #124 comment | unscheduled |
| Web `cdf53.ts` early-returns on a same-tile-count resize before rebuilding bind groups | PR #122 review | WS-A6 `web/perf` |
| `browserless_determinism` flakes 1 in 64 on master (quinn packet-number skip) | PR #122 | fixed by #122 |
| `e2e_palrle_session_reset_chromium` fails on master (`saw codecs: []`); CI skips it | PR #129 | unscheduled |
| `e2e_polled_globals_are_live` needs VKMS, so CI skips the guard | PR #127 | unscheduled; needs a non-GPU variant. moot: removed by the 2026-10-29 ghostframe-server rework |
| `?e2e` gating of web recorders and pixel readbacks (PC-2 remainder) | PR #127 | WS-A6 `web/perf` |
| AGENTS.md and `docs/specs/budget-floor-deployment-check.md` describe stats-line fields #127 removes | PR #127 | unscheduled, docs |
| Scenes: estimate never follows a 5→15 Mbit step; settles at 0.37 of a 10 Mbit drop-tail link | PR #128 | WS-D1 entry evidence |
| Scroll scene: H.264 on 99 % of frames while scrolling, exact 9.4 s after (n=1) | PR #128 | WS-D2 entry evidence |
| Idle-gap scene is not wire-idle (retransmit drain), so it does not isolate slow-start-after-idle | PR #128 | WS-D1 step 1 |
| Web renderer paints in fixed codec order with no `frame_seq` in its queues: two frames in one rAF can leave an older Solid/H.264 draw over a newer CDF53 tile | PR #131 review | WS-C7 `web/render-queue-frame-seq` |
| Web dimension clamp rejects 8K (32 400 tiles > 65 535-workgroup L1 dispatch needs chunking) | PR #131 | unscheduled |
| `HELLO_DEADLINE` is 20 s armed at accept; arming at session-ready would allow a short one | PR #129 | owner decision; candidate for WS-B1 |
| quinn endpoint slab entry leaked for every connection the server dropped (fixed: `Drained` now reaches the endpoint on both removal paths); PalRLE GPU counts unclamped; connect/HELLO/close loop not rate-limited | PR #129 review | unscheduled |

## Wave B

Complete at 2026-10-13: every Wave B PR is merged. Base 9d01c41.

| WS | Branch | Findings | PR | State |
|---|---|---|---|---|
| B1 | `refactor/io-bridge-split` | Q-1 steps 1–2 (test module, single `base()`) | #133 | merged |
| B1 | `refactor/io-bridge-modules` | Q-1 step 3, Q-M8 (five pure-move modules) | #139 | merged |
| B1 | `refactor/io-bridge-functions` | Q-H2, Q-H5, Q-M1, Q-M5, Q-M7, three more moves | #140 | merged; `io_bridge.rs` 12,218 → ~2,100 lines |
| B1 | `refactor/io-bridge-behaviour` | Q-M6, PS-M10, PS-M11 | #141 | merged |
| B2 | `refactor/gpu-pipeline` | Q-2 (`ComputeStage`, `HostBuffer<T>`, shared stage recording) | #134 | merged |
| B2 | `perf/gpu-capture-riders` | PS-4, PS-L6 (command buffer and fence), dead `VulkanReadback`, pool sizes, encoder move | #136 | merged; dirty-rows readback is API only, persistent descriptor sets withheld (no measured gain), raw-pointer accessors not done |
| B3 | `fix/dmabuf-import` | not in the reviews: dma-buf import assumed image pitch == stride; 21 tests skipped silently | #137 | merged; explicit-modifier and zero-copy tiers not shipped |
| — | `ci/env-read-guard-local` | env-read guard now runs in `just ci-local` | #135 | merged |

Decisions: Q-M2 (delete the RTO probe) is closed as **kept** — WS-D1 needs it. L1–L8 do not exist as IDs in the review; its two transport Lows were already fixed (1caf15d, PR #129).

## Suspected during Wave B

Scheduled as Wave V in the [plan](2026-10-10-remediation-orchestration-plan.md), section 4b. "Read" means read from code and never run; "observed" means seen in a test run. Line numbers are from before the io_bridge split; the code is now under `transport/io_bridge/`.

### Transport (WS-V1)

| ID | Suspected bug | Evidence | Source |
|---|---|---|---|
| T1 | On a `process_frame` error for a dma-buf frame, `io_bridge.rs` ~4474 falls back to `process_frame_cpu` with empty pixels and emits black tiles; the readback site ~4902 returns instead | read, flagged by two reviews | #137 |
| T2 | The GPU→CPU fallback in `process_frame_gpu` increments `frame_seq` twice and calls `emit_frame_dimensions` twice | read | WS-B1 |
| T3 | `palrle_compact_count` goes into `from_raw_parts` unclamped; the CDF53 count is clamped (same item as the #129 review's "PalRLE GPU counts unclamped") | read | WS-B1, #129 |
| T4 | A late ACK retracts from `loss_window`, but the loss already pushed to `pending_losses` still reaches goog_cc | read | WS-B1 |
| T5 | Queued-latency fallback subtracts the u32-wrapping `emit_us` from a non-wrapping u64; `BweSample::server_emit_us` is still the wrapped u32; the synthetic `AckArrival.wire_seq` can collide | read | WS-B1 |
| T6 | `handle_nack` is unused, yet `recent_frame_fragments` is cloned on every H.264 frame to feed it, with a hard-coded 60 fps interval | read | WS-B1 |
| T7 | Stale SAFETY comment on `sweep_rto_retransmits`; the `*mut IoBridge` aliasing also touches `datagram_send_err_first_logged`, `last_hello_from` and the loss-injection fields | read | WS-B1 |
| T8 | `fec_k` is write-only; the H.264 path uses a local `fec_group_size()` | read | WS-B1 |
| T9 | Hygiene: `_ =>` catch-all on `SchedulerEmissionPolicy`; `let _caps = self.client_caps;`; redundant nested cfg in `post_turn`; docs attached to the wrong item (`pacer_tick_budget_bytes`, `apply_path_stats_snapshot`, `base_budget_bytes`, `WT_VARINT_OVERHEAD`); references to a non-existent `SCHEDULER_TICK_BUDGET_FLOOR_BYTES` | read | WS-B1 |
| T10 | `post_turn`'s `poll_probe_window` and `on_timeout` each read `now_std()` separately from the rest of the turn | read; a note for WS-D1, not a bug by itself | WS-B1 |
| T11 | `already_escalated_this_gen` has no test at all: removing the dirty-path reset, or writing `false` on the escalation path, leaves all 11 `e2e_cdf53_` tests green (and no unit test reaches the GPU-only path). Smallest test: factor the "commit tile to CDF53" lines into one method taking `escalated: bool` and assert the escalation sweep returns the tile after a dirty commit and not after an escalation commit | mutation run, [#140 comment](https://github.com/mountain-reverie/ghostframe/pull/140#issuecomment-6143941114) | WS-B1 |

### GPU capture (WS-V2)

| ID | Suspected bug | Evidence | Source |
|---|---|---|---|
| G1 | Odd-width NV12: UV rows are `width` bytes apart but hold ceil(w/2) pairs, so one byte is written twice (or one byte past the buffer on the last row) | observed as nondeterministic output; shader read independently | #137, #136 |
| G2 | `import_pixels` copies `min(stride, pitch)` bytes per row; it should be `min(w*4, pitch)`. A stride above the pitch overruns the row, and on the last row the allocation | read; #137's fallback passes tight rows to avoid it | #137 |
| G3 | `sad_buffer` lacks `TRANSFER_DST` but is `cmd_fill_buffer`ed on every first frame; RADV tolerates it | read (spec violation) | #136 |
| G4 | `DRAW_INDIRECT` used as a destination stage on a compute-only queue family; setup prefers such a family | read | #136 |
| G5 | Error-path leaks: first-frame snapshot image if `run_first_frame_passes` fails; `import_pixels`, `allocate_owned_image`, `alloc_host_buffer`, `new_inner` | read; the `import_dmabuf` leak is fixed by #137 | #136 |
| G6 | `FrameAnalysis` slice helpers trust GPU-written counts without clamping | read | #136 |
| G7 | `palette_fold` over-dispatches 16x; `cdf53_escalation_count_buffer` is bound to nothing; the escalation HOST_READ barrier is recorded twice | read; cost only | #136 |
| G8 | `process_frame(fd, w, h, stride)` assumes offset 0 and linear BGRA; nothing carries a DRM modifier | read; moot: removed by the 2026-10-29 ghostframe-server rework | #137 |
| G9 | The `frame_palette_set_count` doc says "unique palettes"; it is a hash-slot high-water mark | observed (two tests expected the wrong value) | #137 |
| G10 | `readback_dmabuf` returns a `&[u8]` over memory the producer can still write; no retry on EINTR for `DMA_BUF_IOCTL_SYNC`; `QUEUE_FAMILY_EXTERNAL` where `FOREIGN_EXT` would be exact | read | #136, #137 |
| G11 | No content check for the known VKMS→AMD cross-device staleness on the buffer-import tier | not built; moot: removed by the 2026-10-29 ghostframe-server rework | #137 |
| G12 | `tile_analysis.comp` edge density is blind to isoluminant hue edges and 1-pixel alternating patterns | read; by design, owner decision | #137 |
| G13 | `tests/gpu_pipeline.rs` is listed in no workflow; the `dmabuf_real_*` tests are skipped on CI without proof the runner lacks `/dev/udmabuf`; the xdaemon live-framebuffer assertion ran on a blank framebuffer | observed; moot: removed by the 2026-10-29 ghostframe-server rework | #137 |

### E2E failing on unmodified master (WS-V3)

| ID | Test | Evidence |
|---|---|---|
| E1 | `e2e_palrle_session_reset_chromium` (`saw codecs: []`); CI skips it | fails on master, PR #129 |
| E2 | `native_client_renders_the_test_pattern_into_an_exported_dmabuf` reads blue for red | fails on master, PR #124 |
| E3 | `e2e_decode_error_thin_uncached` | 2 of 2 on 9d01c41 |
| E4 | `e2e_saturated_link_starves_tiles_into_giving_up` | 2 of 2 on 9d01c41 |
| E5 | `e2e_palrle_oob_index` (`e2e.rs:1127`, "expected 'client decode error' tracing line in server logs") | intermittent on master: 6 of 16 failed on c4555f3 run alone, 2 of 16 on #141; the two blocks of each side disagree, so the rate itself is unstable |
| E6 | `e2e_progressive_refinement_chromium` failed 2 of 4 on #133 under shared-host load, then 12 of 12 clean | not reproduced; record only |
| E7 | The `*_firefox` tests cannot run on the dev host (no geckodriver) | gap, not a failure |
| E8 | `e2e_h264_forced_solid_red` failed once inside the ~30-minute full sweep on #141 | then 5 of 5 alone on #141 and on master; the sweep was not repeated, so "load flake" is a guess |
| E9 | `e2e_multi_pattern` failed once run alone on #141 ("solid: only 6/9 samples were red", `e2e.rs:2642`) | then 5 of 5 on #141 and on master; same class as E8 (red samples in an H.264 phase) |
| E10 | `e2e_palette_eviction_chromium` failed once in a six-test batch on #139 ("final palette region should be visible after churn", rgb=(13,0,0), `e2e.rs:2544`) | then 15 of 15 batches on #139 and 5 of 5 on master |

E6 and E8–E10 share a shape: a pixel or stillness assertion that fails once on a loaded host and never when re-run. AGENTS.md's rule applies: a knife-edge timing flake has been a product bug here before, so WS-V3 treats them as one investigation (what the server was doing in the failing run), not as four tests to retry.

### Build (WS-V4)

| ID | Item | Evidence |
|---|---|---|
| B1 | `--features cdf53-diag` does not build: `scheduler.rs:1826` lacks `palette_bundled`; clippy error at `io_bridge.rs:5120`. CI never builds the feature | observed on two branches; not confirmed on master |

### Wave V outcomes (2026-10-15)

Every item was reproduced before it was fixed, or closed with the reason it could not be.

| ID | Outcome | PR |
|---|---|---|
| B1 | fixed; the feature builds, lints and is gated in CI | #143 |
| T1, T2, T3, T11 | fixed, each with a test that failed first | #144 |
| T4 | fixed: a late ACK now withdraws the pending loss too. Caveat for WS-D1: a late-ACKed stall now reads as neither loss nor delay to the estimator. nested_cc `s2_idle8s_c10`, 12 runs a side, final estimate median 5.24 → 5.51 Mbps, no regression | #146 |
| T5 | fixed (estimator send times past the 71.6 min wrap; boundary vectors in #147); `AckArrival::wire_seq` deleted | #146, #147, #154 |
| T6, T7, T8, T9, T10 | deleted or cleaned (T7: the emitter drain no longer goes through a raw pointer). With T8, `TransportConfig::fec_k`, `GHOSTFRAME_FEC_K` and `e2e_fec_parity_enabled` deleted (owner's call) | #154 |
| T12 | fixed: a superseded bundled PalRle emission lowered the palette carry count twice. Then: thin emissions took a palette reference the ACK path never released; the ack now gives it back (`palette_held`), once | #157 |
| T13 | not-reproduced: the `msg_type=64` bytes are the bidirectional-stream prefix. A prefix coalesced with HELLO would lose HELLO until `HELLO_DEADLINE` (inferred, untested) | — |
| T14 | fixed: the GPU-written PalRle compact list is validated before use | #154 |
| G1, G2 | fixed | #150 |
| G3, G5, G6 | fixed (from the spec; no validation layer on the host) | #151 |
| G4 | not a bug: `DRAW_INDIRECT` is the defined stage for indirect dispatch parameters and is valid on compute queues | #151 |
| G7, G9, G10 | fixed (G10: EINTR retry; `QUEUE_FAMILY_FOREIGN_EXT` not changed, no evidence it matters on RADV) | #152 |
| G8 | needs-owner-decision: no offset or modifier is carried; the xdaemon modesetting CPU path ignores both today; moot: removed by the 2026-10-29 ghostframe-server rework | — |
| G11 | recorded: a content check would cost about one CPU-mmap ingest per frame | — |
| G12 | recorded: edge density is unused by the classifier, so the blind spots cost nothing today | — |
| G13 | fixed: the xdaemon live-framebuffer check no longer passes on a blank scanout; `gpu_pipeline.rs` documented as local-only; moot: removed by the 2026-10-29 ghostframe-server rework | #149 |
| G14 | VCE faults (three host crashes, 2026-10-13/14/15): a test handed a memfd to the VA driver, and GPU tests ran in parallel within one binary; both fixed test-side. Host tests now skip VA-API by default (`gf-gpu-run`). A solo run of the encoder tests on the real encoder is still owed | #153 |
| `new_inner` leaks | needs-owner-decision | — |
| E1, E2, E3, E5 | fixed | #148 |
| E4 | deferred to WS-D1 (needs the bandwidth estimator work); still fails on master | — |
| E6, E8–E10 | idle: 24 of 24 clean. Loaded: `e2e_palette_eviction_chromium` failed 1 of 6 (rgb=(11,0,0) at `e2e.rs:2544`, server side normal), the others 6 of 6. The loaded phase was suspended after the host crashes; resume only on the owner's go-ahead | — |
| E7 | gap: no geckodriver on the dev host | — |

CI infra errors seen on #148 (`e2e_tile_skip` "Address already in use", `e2e_webgpu_fallback_swiftshader` `gbridge_dial_udp (rc=-3)`): likely a tsnet node teardown race; acted on only if they recur.

Build infra: the e2e image caches its Rust build in BuildKit cache mounts, so a rebuild after one ghostframe-lib change takes 159 s instead of 716 s (#156).

## Waves C–D

Wave C started 2026-10-15 with C1 (`perf/server-copy-chain`), C2 (`perf/event-loop-unblock`, design phase first), C6 (`ops/cert-rotation`) and C7 (`web/render-queue-frame-seq`). C3 and C4 follow C1, which owns the same emitter files. C5 changes the VA-API encoder, the block behind all three host crashes, so it runs last and only with the owner present. WS-D1 entry evidence now includes E4 and the T4 caveat above.

Owner decisions and items added 2026-10-15:
- C2 runs before WS-D1: D1's baselines are taken on the loop structure that ships.
- C2 scope is the move only (GPU wait and encode on one dedicated worker thread); whether Phase B, logging, dispatch or pipelining follow is decided from measurements after the move. One process-wide lock on the hardware encoder; bounded 1–2 s join on shutdown; a worker panic is fatal; `invalidate_baseline` becomes max-of instead of last-wins (own PR).
- C6: certificates are backdated by 1 day (validity 13 days from notBefore, served 7).
- C7 also fixes the H.264 decoder that stayed dead for the session after one async decode error, and carries the H.264 `frame_seq` through `EncodedVideoChunk.timestamp` instead of a side FIFO.
- New stream after C7 merges: the native client (`ghostframe-client-gpu`) has the same paint-order fault, worse (Raw uploaded on arrival, CDF53 lifted last, H.264 blitted immediately, no `frame_seq` anywhere).
- Design item, not scheduled: C7 orders paints within one rAF tick only. Late H.264 output and an old-`frame_seq` CDF53 retransmit can still repaint over newer tiles; closing it needs a last-painted sequence kept per tile across ticks.
- `just lint-client` was broken on master by 2a0b373 (#159 fixes it); CI does not run that recipe.

### FEC v2 and loss-adaptive repair (owner decisions 2026-10-15)

Design: [`docs/specs/fec-v2/fec-v2-design.md`](../specs/fec-v2/fec-v2-design.md), built on C3's phase-1 study. Findings:
- Most retransmission today is a transport defect, not missing FEC. In C3's lossy browserless scenes 86–98 % of retransmissions are RTO fires, 2.7–26 per datagram the network lost; a perfect FEC would avoid 4–34 % of them. The suspected cascade (quinn Cubic backoff, datagrams queued where quinn's RTT cannot see them, ledger horizon at 3x RTT, RTO deadline stuck at its 150 ms floor) fits the numbers but is not yet instrumented.
- Tile XOR FEC recovers ≤0.8 % because ~11 tile datagrams share one QUIC packet; H.264 parity is sent and dropped by every client; there is no pre-FEC loss metric. FEC-rebuilt datagrams are ACKed under their original `wire_seq`, so the server's only loss rate is post-FEC.
- Kyber (kymux) was read from source: unforked quinn with default Cubic, static mode choice, static 30 % RaptorQ per frame (minimum 2 repair symbols), no loss estimation or adaptive retransmission of its own.

Owner decisions (all as recommended in the design):
- Treat the retransmission storm as a transport defect; tile FEC work waits for WS-D1, with exit gate ≤1.2 retransmissions per lost datagram with FEC off.
- Reconstruction first, everywhere FEC protects: the receiver closes each block's recovery window and only then sends `REPAIR_REQUEST(block, m)`, deadline-gated; the sender answers with new repair symbols, never re-sent sources, and runs no RTO on protected blocks beyond one last-resort timer for lost feedback. QUIC streams for refinement passes are rejected (quinn's stream recovery cannot see FEC).
- Bundles sized to one QUIC packet are the fix for coalescing (one bundle = one packet = one FEC symbol = one ACK).
- In-house GF(2^8) Cauchy RS whose first repair row is XOR (~5 KB gzip wasm), not `reed-solomon-simd` or RaptorQ; wasm SIMD decided in D3 after measurement.
- One HELLO bit (bit 2) for all of FEC v2; legacy path kept two releases for old native clients.
- Recovered counts as not received for the bandwidth estimator; parity is billed against the estimate.
- Overhead: off below 0.3 % loss, capped at 25 %, none on refinement passes; H.264 frames get at least 2 repair symbols; redundancy chosen from loss, burst length and RTT relative to each class's deadline.
- Accept higher repair latency under bursts at low RTT in exchange for no wasted repairs.

Schedule:
- Wave C: C3 PRs 1–3 (client decoder duplicate fix, client consumes the existing H.264 parity, tile FEC off by default after C4 and an A/B with large datagrams), C3-M (measurement only: pre-FEC loss and burst counters, `datagrams_recovered_fec`, quinn path stats, spurious RTOs, retransmission causes), C3-W (`congestionControl: "low-latency"` in the web client).
- C4: per-fragment retransmit cache and ACKs for Raw.
- WS-D1: RTO/ledger fixes plus a per-class timer and ledger-timeout hook (no behaviour change).
- New stream D3 "fec-v2" after D1: formats and codec, client (recovery window, repair request), server bundling, FEC emission with the last-resort timer, RTT-dependent adaptation table, delete the legacy path. H.264 per-frame RS needs only the codec PR and can pair with C5.

### Wave C progress (2026-10-16)

| Stream | Outcome | PR |
|---|---|---|
| C1 | fixed: stamp in place, shared `Bytes`, dead LRU removed; outbound writes batched in 32 KiB chunks (one 4K frame's 8975 packets: 12.4–18.2 ms → 2.3–2.7 ms). measured-no-gain: varint prefix reserve, inbound buffer reuse. closed-already-fixed: `bytes_outstanding` (fddb711), fingerprint (a5ca496). Deferred: Phase B scratch (C2's file), housekeeping cadence (D1), `TileWork: Bytes` | #161, #166 |
| C3 | fixed: parity decoder no longer rebuilds datagrams that already arrived (0.7 % duplicates on a clean link); the client rebuilds a lost H.264 fragment from the existing XOR parity (40-fragment frame lost at 2 % iid: 59.1 % → 5.6 %; bursts of 4: 21.4 % → 16.4 %); web client asks for `congestionControl: "low-latency"`. C3-M (loss counters) in progress; tile FEC off by default waits for the Raw removal | #167, #169, #171 |
| C4 | Q-M3: coverage stays (owner's option a); docs corrected | #162, #168 |
| C4 | fixed: CPU-read GPU buffers come from cached host memory. CDF 5/3 coefficient read 733 → 3.5 ms at 1080p, 2928 → 12 ms at 4K; NV12 copy 68 → 1.1 ms at 4K | #172 |
| C6 | fixed: certificate rotation | #160 |
| C7 | fixed: web client paints by newest `frame_seq`; H.264 seq carried through the decoder; dead decoder rebuilt on the next keyframe | #164 |
| C7n | fixed: native client paints by newest `frame_seq` within a flush batch. Deferred: an out-of-order stale H.264 access unit is caught only as a seq gap | #170 |

Owner decisions 2026-10-16:
- Nothing is in production: wire changes need no backward compatibility. This supersedes the FEC v2 design's "legacy path kept two releases"; the HELLO bit is optional.
- Raw tiles are dropped. CDF 5/3 (lossless after all passes) is the GPU-path fallback, done first through a second small GPU forward dispatch for the tiles PalRle cannot take; then Raw leaves protocol, server and all clients. The server is GPU-first and software paths are avoided. A host without a usable GPU refuses to start; unit tests keep a `#[cfg(test)]`-only CPU CDF 5/3 route. A software server path, if ever, is a separate explicit decision.
- The Raw per-fragment ACK fix is abandoned. Once Raw is gone a CDF 5/3 pass is at most 776 B (proven by test), so every tile datagram is single-fragment and tile fragmentation can be deleted later.
- The Go-side ghostbridge per-packet work (2 reads and one `ResolveUDPAddr` per packet) is not optimised: the owner is considering the Rust Tailscale implementation instead.

WS-D1 entry evidence added:
- C3-M cascade measurement (burst-loss scene, 1 % iid, 3 seeds): 68–75 % of ~19k RTO fires are spurious; quinn's send queue grows to 2.6 MB and never drains while cwnd collapses from 177–310 KB to 7–38 KB. With `GHOSTFRAME_NO_RTO=1` retransmissions fall 43x to about one per lost datagram, but the queue and cwnd collapse remain: the RTO amplifies, the cause is Cubic's cut with a pacer that does not follow it down. Client receive-buffer drops are 0; loss runs of 9–16 datagrams confirm coalescing.
- C2 baseline before #172: `process_frame` p50 74 ms at 1080p with 5 % dirty, 1.1 s full dirty, 4.5 s at 4K full dirty, and the event loop answers nothing for the whole of it. Re-measured with per-stage timers after #172.

Flake: `e2e_palrle_exact_pixels` fails about 1 run in 5 on master (pixel (160,320) read as [0,0,0,0]); not investigated.

### C2 measurement after #172 (2026-10-16, release, p50)

| Scene | process_frame | CDF53 pass encode (CPU) | GPU | coefficient read |
|---|---|---|---|---|
| 1080p, 5 % dirty | 24 ms | 16 ms | 7 ms | 0.1 ms |
| 1080p, full | 300 ms | 273 ms | 18.5 ms | 1.7 ms |
| 4K, 5 % dirty | 93 ms | 63 ms | 27 ms | 0.4 ms |
| 4K, full | ~1.25 s | ~1.15 s | 71.5 ms | 7 ms |

- The coefficient read is solved (#172). The CDF53 pass encode (`encode_passes_sparse`, ~134 µs per tile, pure CPU) is now the dominant stage; release is only ~20 % faster than the test profile. PalRLE phases, the RTO sweep and scheduler dispatch are small.
- The move (C2 PR-2) puts the pass encode on the worker; it unblocks the loop but does not make frames faster. Meeting the full-screen tile frame target needs the pass encode itself to get faster or move to the GPU: proposed as a Wave D candidate, not yet decided.
- The classifier calls `refinement_deficit_tiles()` every frame, an O(queue) rebuild costing 2.5 ms at a 4K full-screen queue (114k entries). C2 replaces it with an incremental per-tile counter in `Scheduler` (own PR).
- H.264 encode is not measured (VA-API off for agents); owed in the owner-present solo run.

## Closing workstream: project documentation (owner decision 2026-10-16)

After the last wave:
1. Write the project documentation from the durable parts of the plans and reviews: architecture (capture, GPU pipeline, transport, clients), wire protocol, codecs (PalRLE, CDF 5/3 progressive refinement, H.264, FEC and repair), congestion control and bandwidth estimation.
2. Repoint every reference to the agents' working plans at the new documents. Done: code no longer cites them, and the last mentions in `docs/` name the plan by date and subject.
3. Delete the working-plan directory and add it to `.gitignore`, so agents' working plans stay local. Done, with `ci/check-doc-links.py` added to the gates.
4. Fold or remove the rest of the campaign's working notes under `docs/` in the same pass.

Related, already enforced: no tracked file outside `docs/` may name a home directory (`ci/check-local-paths.sh`, #175).

## D1 status (2026-10-29)

Merged to master (Wave D1, transport and congestion control):
- PR-3 #228
- PR-6 #229
- PR-4 #230
- PR-1 #233
- PR-9 #234
- PR-5 #237
- PR-6b #239
- FEC v2 docs #240 and #241
- goog_cc observation #246
- C3-3, tile XOR FEC off by default #247
- PR-8 #248: the model controller is the default; `GHOSTFRAME_CC=cubic` was the fallback (removed in PR-10, the variable is now ignored)

Remaining: PR-10 (the exit gate and a live run). The legacy Cubic path is deleted: `CongestionMode`, `GHOSTFRAME_CC`, the `cwnd / srtt` capacity hint, `PacingMode` and the Cubic browserless arms.

**Follow-ups**
- damage-driven encoding (`damage_tiles` ignored), next
- Wayland/PipeWire capture spec
- D3 FEC v2 implementation
- D2 scroll copy-op
- route-change estimate dip of about 2 s (P8e)
- P8d cold-restart queue peak of 150-236 ms
- c10 drop-tail duplicate resends of 1.39 per loss
- live Chrome ACK-decimation check (PR-10)

## Campaign 2026-11-25

Tracks the [2026-11-25 remediation plan](2026-11-25-remediation-plan.md) for the
[full review](2026-11-25-full-review.md). Base `e85fb005`. States as above, plus
`stale` (closed by an earlier commit, named in the design section) and `decided`
(an owner decision, recorded with its date). Owner decisions D1–D12 are in the
plan, section 3.

| Finding | Sev | Wave | PR (branch) | State |
|---|---|---|---|---|
| AV-1 | High | A | `fix/av-decode-error-grid-bounds` | pr #339 |
| AV-2 | High | A | `fix/av-capture-exit-nonzero` (+ D6 restart policy) | pr #340 |
| AV-3 | Med | B | `fix/av-xtest-worker` | pr #354 |
| AV-4 | Med | B | `fix/av-release-held-input` | pr #360 |
| AV-5 | Med | A/B | `fix/av-x11-wait-retryable`, `feat/av-install-records-display` (D6 decided 2026-11-25) | part 1 pr #344; part 2 pr #358 |
| AV-6 | Low | B | `fix/av-xtest-worker` | pr #354 |
| AV-7 | Low | A/B | `fix/av-ghostbridge-log-rate-limit`, `fix/av-log-rate-limits` | Go half: pr #338; Rust half pr #364; remaining warns pr #408 |
| AV-8 | Low | B | `fix/av-session-start-bucket` | pr #361 |
| AV-9 | Low | — | D7 | open (decision) |
| WP-0 | — | — | 5cd35e7f | stale |
| WP-1 | Low-Med | B | `wp/seq31` | pr #365 |
| WP-2 | Low | A | `wp/palrle-index-oob` | pr #341 |
| WP-3 | Low | A | `wp/client-net-connect-bounds` | pr #346 |
| WP-4 | Low | A | `wp/h264-drop-refcontinuity` | pr #347 |
| WP-5 | Med | C | `wp/fuzz-nightly` (D4) | pr #389 |
| WP-6 | Med | C | `wp/feedback-codecs-to-protocol` 5a/5b (D1 approved) | 5a pr #373, 5b pr #381 |
| WP-7 | Low | C | `wp/protocol-consistency` 7a/7b/7c (D5) | 7a pr #391, 7b pr #392, 7c pr #393 |
| UF-1 | Med | B | `fix/uf-frame-outputs-view` | pr #367 |
| UF-2 | Low | A | `fix/uf-export-drop-leak-on-busy` | pr #343 |
| UF-3 | Low | A | `fix/uf-gst-download-bounds` | pr #345 |
| UF-4 | Low | B | `fix/uf-frame-outputs-view` | pr #367 |
| UF-5 | Low | B | `fix/uf-borrowed-fd` | pr #369 |
| UF-6 | Info | A | `fix/uf-openh264-trace-unwind` | pr #337 |
| UF-7 | Info | C | `refactor/client-gpu-options` (R1) | in-review: pr #376 |
| UF-8 | Med | C/D | `chore/uf-unsafe-lints-*` 7a–7f, 8a–8d | in-review: 7d pr #396, 7f pr #402; 7a–7c, 7e closed-already-fixed (EC-4 left no allow); 8a pr #417, 8c pr #419; 8b closed-already-fixed (no site in `encoder/h264/*` or `transport/*` outside io_bridge); 8d open (ffi.rs, one io_bridge.rs block, the lib.rs allows) |
| LD-1 | High | D | LD-C #17–#25 | P1a (LD 17) pr #447, P1b (LD 18) pr #448, P1c-1 (LD 19a) pr #449, P1c-2 (LD 19b) pr #451, P1d (LD 20) pr #452, P2a (LD 21) pr #453, P2b (LD 22) pr #454, LD 24 pr #455, P3 cluster 1 (LD 25) pr #456 |
| LD-2 | High | B/C/D | `ld/quic-errors`, `ld/gpu-error`, `ld/bridge-error` | 2a pr #379, 2b pr #355, 2c pr #426 |
| LD-3 | High | D | `ld/harness-snapshot`, `ld/harness-hooks`, `ld/harness-cfg-arms` | 3a pr #434, 3b/3c pr #435, 3d partial pr #443 |
| LD-4 | Med | B | `ld/dead-code` | pr #352, #368 (io_bridge remainder) |
| LD-5 | Med | D | `ld/tile-coord` (D11, R6) | pr #429 |
| LD-6 | Med | C/D | `ld/gpu-setup-split`, `ld/gpu-setup-guard`, `ld/gpu-frame-split`, `ld/emit-log-*`, `ld/iob-split-emit` | 6 `new_inner` split: pr #383, leak guard: pr #387, frame split: pr #390, emit-log golden: pr #438, emit-log lines: pr #444, iob-split-emit: pr #455 |
| LD-7 | Med | D | `ld/pub-surface`, `ld/c-api` (D2 decided: move C API to `ghostframe-server-capi`) | LD 26 `ld/pub-surface` pr #460; LD 27 waits for UF 8d (#457) |
| LD-8 | Low/Med | B | `ld/config-threading` | pr #366; VAAPI device threaded: pr #409 |
| LD-9 | Low | D | `ld/bridge-clock` | pr #430 |
| LD-10 | Low | D | `ld/comments-*` | capture/ (LD 28) pr #471; encoder/, tile/, crate root (LD 31) pr #472; transport/ outside io_bridge (LD 30) pr #473; io_bridge (LD 29) pr #474 |
| LD-11 | Med | C | `ld/h264-syntax-crate` (D1 approved) | pr #370 |
| NC-1 | High | B | `fix/native-thread-supervision` | pr #353 |
| NC-2 | High | A/B | `fix/native-texture-limits`, `fix/native-gpu-errors` | in-review: steps 1-2 (texture limit, `FrameTooLarge`) pr #342; steps 4-8 pr #357 (step 3 deferred); lost-device polls and dispatch caps pr #386 |
| NC-3 | Med | B | `fix/native-event-queue-bounds` | pr #359 |
| NC-4 | Med | B | `fix/native-thread-supervision` | pr #353 |
| NC-5 | Med | C | `feat/capi-abi-v1` (D10), `refactor/client-gpu-options` | in-review: step 5 (`control_url`) pr #376; ABI pr #378 |
| NC-6 | Med/Low | C | `refactor/client-gpu-options` | in-review: pr #376 |
| NC-7 | Low/Med | C | `fix/native-gpu-errors`, `chore/client-hygiene` | in-review: `fill`, `read_blocking` pr #357; `testdata` moved to `tests/common` pr #398 |
| NC-8 | Low | B/C | `fix/native-thread-supervision`, `chore/client-hygiene` (D9) | in-review: `WakeFd`, `RenderThreadArgs` pr #353; rest pr #398 (`#[non_exhaustive]` on `ClientError` deferred: capi matches it exhaustively) |
| NC-9 | — | — | shared via `ghostframe-render` | stale; confirmed shared `self_test` (pr #398), no change |
| NC-10 | Med | C | `fix/cli-state-dir` (D1 approved) | in-review: pr #384 |
| EC-1 | High | B | `ec/test-feature-isolation` | pr #356 |
| EC-2 | Med | B | `ec/crypto-single-provider` | pr #362 |
| EC-3 | Med | B | `ec/cargo-deny` (D3) | pr #363; advisories (quinn-proto, rustls): pr #405 |
| EC-4 | Med | C/D | `ec/lints-table`, `ec/lints-<crate>`, `ec/edition-2024-<crate>` | pr #375, #377, #380, #382, #385, #388 (steps 1-6 of 6); lib temp allows removed: pr #410; edition 2024 for every crate but `ghostframe-lib`: pr #420, #422, #423, #425, #428, #431, #432, #433 (`ghostframe-lib` waits for the LD-C stack) |
| EC-5 | Med | A/B | `ec/go-hermetic` | pr #336 |
| EC-6 | Med | D | folded into `ld/c-api` (D2 decided 2026-11-25: keep, move to `ghostframe-server-capi`) | open |
| EC-7 | Low/Med | B | `ec/manifest-policy` (D8) | pr #350 |
| EC-8 | Low/Med | C | `ec/ci-single-source` (R5) | in-review: steps 1-4, 6 pr #400; step 5 (rustdoc gate) deferred, 69 doc-link errors in 11 crates |
| EC-9 | Low | C | `ec/spirv-gate` | in-review: pr #401 |
| EC-10 | Low | C | `ec/e2e-dedupe` | in-review: pr #413 |
| EC-11 | Low | A | `ec/repo-hygiene` | pr #335 |
| EC-12 | Low | C | `ec/e2e-dedupe` | criterion pr #413; iai-callgrind -> gungraun pr #424 (it also fixed `codec_callgrind`'s panicking tile benchmark) |
