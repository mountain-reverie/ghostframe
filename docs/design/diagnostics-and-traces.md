# Diagnostics and input-to-display traces

**Status:** Phase 0, the Phase 1 trace foundation and Phase 2's T6 server
frame stages/transport events and T7 client stages are implemented; later
phases (T8–T10 and Phase 3) remain proposed.

**Date:** 2026-12-23.

**Context:** builds on the OpenTelemetry diagnostics collection survey, the
existing latency echo in [wire-protocol.md §9](../wire-protocol.md) and
[stats-panel-design.md](../specs/stats-panel-design.md).

### Implementation status (2026-12-25)

Phase 0 (D0–D3 plus D4's OTLP field-mapping/encoding; the optional Collector
config is not shipped) and the Phase 1 trace foundation (T1–T5) are in the
tree. The scope as built:

- **Runtime gate and control.** The server, native client and browser have a
  process-local `off`/`capture` gate with TTL auto-off (server/native runtime
  default 60 s and hard maximum 600 s; the browser toggle likewise defaults to
  60 s and is bounded by the 600 s maximum), clear-on-disable/expiry, bounded
  rings and same-UID `0600` control sockets on server/native. The CLI has
  `status|enable|disable|clear|collect`. The browser page exposes a local
  toggle and downloads its JSON snapshot with the allowlisted fields
  `capture`, `stats_line`, `core_stats`, `capabilities`, `recent_errors` and
  `traces` (there is no `backend` field). `collect` merges the server and
  native control snapshots into one bundle and additionally accepts a saved
  browser snapshot through `--client-json` (browser data is not pulled live);
  the bundle includes the server journald fallback and the pre-enable
  baseline rings/counters. No restart, reconnect or page reload is needed to
  toggle.
- **Access control.** Diagnostics remain owner-only (`AllowReason::Owner`);
  listed users/tags and wrong-UID peers are refused for trace records and
  control/snapshot. There is no new network listener in this phase.
- **Bundle shape.** The archive is a deterministic `.tar.gz` when `--out` ends
  in `.tar.gz` (a directory is written otherwise). `collect` writes
  `manifest.json`, `server/snapshot.json` and `client/snapshot.json` when a
  snapshot is present, `server/logs.otlp.jsonl`, `server/metrics.otlp.jsonl`
  and `traces.otlp.jsonl`. Every payload is bounded and redacted: the shared
  redactor covers literal shapes, tokens, absolute paths and structured
  path/host/login fields in journald text, while the compact browser copy
  covers the same literal shapes plus absolute paths.
- **Phase 1 traces are coarse.** Server `TRACE_RECORD` (append-only
  `TRACE_SUBSCRIBE` / `SERVER_MSG_TRACE_RECORD`, no `WIRE_EPOCH` bump: new
  stream message types and TLV fields are additive under
  [wire-protocol.md §10](../wire-protocol.md#10-changing-the-wire)) carries
  `frame_seq`, the echo fields, `capture_us` and `stages`; the reserved finer
  stage and `bundle_seq` fields are omitted in Phase 1. Client trace samples
  carry the echo `total_us`, `server_us`, `stages` and captured/presented
  timestamps — echo-derived coarse marks, not separate
  capture/send/receive/decode/render/present spans. Traces are assembled
  client-anchored and joined to server records by `(input_echo, frame_seq)`;
  gaps are named rather than inventing precision. The browser wasm client
  does not subscribe to or receive server trace TLV records in Phase 1, so
  browser traces use client samples only and merge into a bundle through the
  saved `--client-json` file.
- **Native baseline.** The native snapshot carries the client's trace samples
  and received server trace records while capture is enabled, plus the
  always-on baseline: a bounded `recent_errors` ring of host-visible client
  errors/warnings (redacted at export) and `core_stats` sample counters.
  Separate renderer/decoder detail is not part of Phase 1.
- **Phase 2 T6 server stages and transport events (implemented 2026-12-24).**
  Tile and H.264 frames populate the append-only `TRACE_RECORD` fine fields
  (`capture_done_us`, `analyze_us`, `encode_us`, `pack_us`, `send_us`,
  `bundle_seq` and the new `input_us` field `0x0B`), still one record per
  echoed input and held until its stages are measured and its first frame
  bundle is offered. `stages[0]`, `stages[1]` and `server_us` keep their
  Phase 1 meanings. Late ACK, loss, retransmit, FEC repair/recovered/declined
  and content-rejected facts travel as bounded append-only `TRACE_EVENT`
  frames (server stream type `0x04`, at most 16 unique events per frame with
  duplicate coalescing and the `recent_trace_events_dropped` counter), always
  after that frame's record. Server record/event creation and delivery stay
  owner-only through the existing `AccessPolicy` owner decision and
  `IoBridge` owner-admitted/subscribed session gate, and pending/active state
  clears on capture generation change, disable, TTL expiry, demotion/session
  forget or ring eviction; no `WIRE_EPOCH` bump (still 3). Server and native
  snapshots expose each entry flat with an optional `events` array, the
  native client parses `TRACE_EVENT` only when capture is enabled (non-wasm),
  CLI merge dedupes events and keeps a richer record's fields, and bundle
  assembly exports measured `input_us` as `server.input.receive_inject`,
  splits producer capture out of the echo wait once (never double-counting
  it), and attaches allowlisted `SpanEvent`s to `server.frame.pack_send` (or
  `transport.gap`, or the root span when neither exists) on the
  client-anchored timeline. Browser wasm still compiles no trace-event
  handling or OTel crate and stays under the 880 KiB gate. Off-path trace
  hooks and capture add no clock reads, allocations or events.
- **Phase 2 T7 client stages (implemented 2026-12-25).** A capture-gated,
  bounded (32-frame) client mark table records transport receive, decoder
  queue/decode, render and present stages in `ClientCore` and the native and
  browser adapters: core receive/ready and inline tile decode; native net
  mirror, decode-thread tile decode, renderer H.264 decode/blit and
  flush/publish phases plus the optional native display-latch estimate; browser
  WebCodecs decode and traced rAF paint/decode/render/present marks. Samples
  carry optional `client_*` fields and codec/decoder enums; snapshots and CLI
  merge stay backward compatible. Bundle assembly emits
  `client.transport.receive`, `client.decode.queue`, `client.decode`,
  `client.render` and `client.present` spans at the tail of the
  client-anchored root (reducing `transport.gap`, clamping overflow with
  `ghostframe.timing_clipped`, never changing `total_us`/`server_us`). Marks
  clear on disable, TTL expiry, explicit sample/mark clear (which also clears
  the authoritative core marks so a mirror cannot restore them while server
  trace records survive), capture-generation change and session reset/teardown
  (native thread teardown/reconnect and browser `WebRenderer` reset). Off path
  adds no clock reads, allocations or events. Access control is unchanged:
  local same-UID `0600` IPC or browser explicit local export only, owner-only
  server trace path, no new wire/listener/token and no server→client control;
  the existing owner-only peer-auth refusal/demotion and same-UID IPC tests
  cover those paths. Tests cover the core marks, gating and clear durability,
  native decode/render/mirror stage paths and lifecycle regressions, GPU
  renderer hook replacement, wasm stage packing/renderer reset, CLI
  parsing/merge and legacy snapshots, a native snapshot check that client
  stages are omitted while capture is off or expired, and browserless
  tile/H.264 stage presence (with a mutation check proving a dropped receive
  stage fails). Browser wasm links no OTel crate and stays under the unchanged
  880 KiB gate (`900,810 B` raw, `366,312 B` gzip with the build's
  `wasm-opt -Oz`).

  What the numbers mean. A frame is many tiles, and its stages are laid end to
  end up to the picture that was shown, so they never count a moment twice:
  - *receive* runs from the frame's first datagram to its last tile (or H.264
    fragment). Tiles decode while later ones arrive; that overlap is receive
    time, because the picture was waiting for the network. A tile that arrives
    after the frame was rendered is not part of it.
  - *decode* is what decoding added after the last arrival; 0 (no span) if it
    had already finished.
  - CDF 5/3 tiles reconstructed on the GPU are `gpu_tile`. The renderers time
    recording that work on the CPU, not the GPU executing it, and the same
    holds for render and present. A frame with both CPU and GPU tiles reports
    the GPU decode; the CPU part falls in *decode queue*.
  - Native *render* begins when the frame's first tile reaches the renderer, so
    it includes waiting for the frame clock.
  - Whatever no stage covers stays in `transport.gap`, which therefore also
    holds client-side waits (the browser's wait for the next animation frame).
- **Deferred to Phase 2/3.** On-demand trigger/sampling/overhead guards (T8),
  trace summary UI (T9) and broader e2e coverage (T10) are tracked in issues
  #546–#548. Browser wasm TRACE_SUBSCRIBE/server-TLV receipt remains deferred,
  keeping the wasm bundle under the 880 KiB gate at `opt-level = 3` with no
  OTel crate linked in wasm. Live OTLP export, optional Collector configuration
  and profiling (T11/T12, #549/#550) are deferred to Phase 3.

The rest of this document is the original design and roadmap; it is kept as
written except where noted above.

## Intent

Two related capabilities, built in phases:

1. **Diagnostic bundles (near term).** An on-demand, local-first tool collects
   anonymous metrics and structured logs from a ghostframe server and, when
   available, its native client, and writes an OTLP-shaped bundle for debugging
   a user session.
2. **North-star trace goal.** The same data model eventually contains **OTel
   traces for a single input event from the client's input handling, through
   the server's injection, capture, encode and transport, back to the client's
   decode, render and presentation on screen**. This includes the transport,
   queueing and recovery stages that the current latency echo collapses into
   "network + client".

The goal is to explain a bad session (a slow keypress, a stuck frame, a loss
burst, a decoder stall) as one readable trace, without asking the user to
reproduce with special debug builds or parse raw timing logs by hand.

**Collection must be switchable at runtime, without restarting or reconnecting
the server or client.** A restart would destroy the session state and the
history we are trying to capture. Turning diagnostics/OTel on starts or
extends a bounded capture window; turning it off stops capture/export cleanly;
both operate on a live process.

## Goals

- **Input → frame → display traces.** For a recorded input, one trace shows
  spans/events for the stages that ran, their durations, the frame and codec
  involved, and any retransmission/FEC repair or stall.
- **Works with the existing stack first.** Reuse `CAP_INPUT_ECHO`, `INPUT`
  `client_time_us`, `FRAME_INFO` (`input_echo`, `stages`, `capture_us`,
  `echo_source`), the periodic frame-stage logs and the stats stream. Do not
  require an always-running OpenTelemetry Collector on a user's machine.
- **Local-first, opt-in traces.** Recording is off by default or explicitly
  triggered for a bounded window; traces travel in the same local bundle and
  obey the same privacy allowlist as metrics/logs.
- **No restart or reconnect to toggle.** Enabling/disabling collection in the
  running server daemon, native client and browser client must not rebuild
  providers, reconnect the session, restart the systemd unit or reload the
  page. Toggling is a local control operation with a TTL and a visible status;
  disabling returns to the zero-cost baseline and clears captured detail.
- **Pre-enable history is not lost.** The bundle must still include context
  from before the enable command: server journald logs and cumulative counters,
  plus a small always-on baseline ring of recent client warnings/errors and
  latency summaries. Detailed per-input traces cover the capture window and
  the manifest records that window.
- **Same access-control rule; owner-only for telemetry.** Diagnostics reuse
  the existing tailnet identity + `AccessPolicy` rule (tsnet WhoIs, owner
  compared by stable numeric user ID), not a new identity or trust path. Only
  the user who enrolled/logged in the node may toggle, read or export its
  diagnostics: the server's owner for server data, the client's owner for
  client data. `GHOSTFRAME_ALLOWED_USERS` and ACL tags govern normal sessions
  but never grant diagnostic/Otel access; tagged nodes with no owner fail
  closed remotely. Local control remains same-UID `0600` IPC; a server or other
  peer cannot silently turn on or pull a client's diagnostics.
- **Low and bounded overhead.** No extra clock reads or heap allocations in
  the frame/input hot path when tracing is off. Rings and trace counts are
  bounded; drops are counted.
- **Compatible by construction.** Prefer append-only protocol growth
  (capability bit, new message/record kind, `FRAME_INFO` TLV field). Bump
  `WIRE_EPOCH` only if the wire rules require it. Older peers must keep working
  when they do not advertise the trace capability.
- **Honest clocks and causality.** Client and server clocks are never assumed
  synchronised. The client's monotonic clock is authoritative for the
  end-to-end latency, as in the existing echo. The trace labels whether the
  input→frame match is the heuristic (`echo_source=0`) or named by an
  embedder (`echo_source=1`).
- **No OTel SDK in the browser bundle or client-embed libraries.** The wasm
  client cannot use `opentelemetry-rust`/`opentelemetry-otlp` today and has an
  880 KiB gate; traces are assembled/encoded by the diagnostic tool (or a tiny
  native-side exporter later), not by linking OTel into wasm.

## Non-goals and anti-goals

Non-goals for the first trace releases:

- Proving which tile or pixel belongs to which input on every frame. The X11
  daemon path remains the existing heuristic; the C API embedder can name the
  frame for exact matches.
- Tracing every pointer move always-on. High-frequency input is sampled or
  captured only for an explicit bounded window.
- Per-packet/loss-verdict spans for every datagram. Attach selected
  retransmit/FEC/repair events to the traced frame instead.
- Real-time production APM export as the default. Live OTLP export is an
  optional later phase.

- **Off is the default and has no per-frame cost.** No extra clock reads,
  allocations, locks or background exporter work on the frame/input path when
  collection is off; no OTel SDK/provider hot-swap is required for the bundle
  path.
- **No unauthenticated network control.** Runtime toggling is same-UID local
  IPC (or an explicit browser UI action); remote/session operator requests are
  a later, capability-gated and consented feature.

Anti-goals (fail conditions even if traces exist):

- Recording keysyms, pointer coordinates, window titles, clipboard, pixels,
  hostnames, paths, IPs or tokens in trace attributes.
- Adding visible latency or extra per-frame allocations to the server/client
  hot path.
- Requiring a live backend/Collector to produce a debugging bundle.
- Breaking older native clients or shifting existing input/capture semantics.
- Requiring a daemon restart, service reinstall, client reconnect or page
  reload to start/stop a diagnostic capture.
- Letting another tailnet peer, or a user admitted only through
  `GHOSTFRAME_ALLOWED_USERS`/tags, read, enable or export diagnostics because
  it can connect to the session.
- Adding a second authorization path (a token, a raw IP allowlist, or world-
  accessible socket) that disagrees with the node-owner access policy.
- Leaving diagnostics recording or exporting indefinitely because the user
  forgot to turn it off.

## What already exists

The stack already has most of the data needed; the gap is collecting it into a
queryable trace and splitting the coarse stages.

- **Input echo (wire-protocol §9).** Clients with `CAP_INPUT_ECHO` stamp every
  `INPUT` with `client_time_us`. The server records the newest injected stamp
  and echoes it once on the first sent changed frame within 1 s, with
  `FRAME_INFO` fields `input_echo`, `stages` (`[inject→capture start,
  capture start→FRAME_INFO built]`), `capture_us`, and `echo_source`.
  Embedders can name the exact frame through the server C API.
- **Client tracking.** `ghostframe-client-core::echo` turns the echo into an
  `InputLatency` (`total_us`, `server_us`, `network_and_client_us`,
  `echo_source`) when the frame's content is first presented. Native clients
  use presentation feedback/frame clock (`ghostframe-client-native`); the wasm
  client logs `input-latency` on its stats line and exposes the latest value
  under `?e2e`.
- **Server stage timing.** `IoBridge` already has per-frame marks and stage
  timers: `capture_started_us` / `capture_done_ns`, `queue_frame_info`'s
  `built_us`, `StageTrace` (`pre_us`, `gpu_us`, `classify_us`), `Lap`-timed
  `frame.tile_stages`, and the periodic `frame.stages` / `frame.tile_stages`
  trace lines. These are gated on trace-level logging and not exported on the
  wire today.
- **Stats infrastructure.** `STATS_SUBSCRIBE` returns an OTel-style descriptor
  schema and 1 Hz samples on the feedback stream pinned by the latest
  subscription (the native client uses one dedicated feedback stream for both
  services, separate from input). The stats
  panel design already intends future OpenTelemetry metrics to appear without
  client changes.
- **Latency echo limits.** Only one newest pending input is echoed per changed
  frame; `stages` has two buckets; queueing/pacing, per-stage encode timings,
  network, decode, render and present are not separately exposed in the trace;
  server `frame.stages` only goes to logs. This is what the issues below close.

## Trace model

A trace is recorded **per sampled/triggered input event**, not per frame and
not for every event by default.

```
trace: ghostframe.input_to_display (client clock, input capture -> display present)
  client.input.capture            (platform event -> encoded/queued)
  client.input.send               (stream queue/write/flush -> wire)
  server.input.receive_inject     (stream read -> decode -> X11 injection)
  server.capture.wait             (injection -> capture start; existing stages[0])
  server.frame.capture            (capture start -> capture done)
  server.frame.analyze            (GPU SAD/damage/tile analysis/classify)
  server.frame.encode             (tile CDF 5/3/PalRle/RLE or H.264 encode)
  server.frame.pack_send          (packer/FEC block/pacing -> quinn send)
  transport                       (estimated/observed network + queue gap)
  client.transport.receive        (QUIC receive -> FEC/reassembly -> frame complete)
  client.decode                   (tile/H.264 decoder queue + decode)
  client.render                   (renderer draw/composite)
  client.present                  (present blit/swapchain/display latch)
```

Rules:

- **Client-anchored timeline.** For the bundle, start at `t_input` on the
  client clock and lay out stages using measured durations, with total end at
  the echo's presentation time. Server stage durations come from the server
  trace record; no cross-machine timestamp subtraction. Where a gap cannot be
  split (network vs server queue/pacing), expose it as one named gap/attribute
  rather than inventing precision. Attribute `ghostframe.clock=client_anchored`
  makes this explicit; raw per-host clocks may be kept in the manifest.
- **Authoritative totals remain the echo.** `total_us = present - input` and
  `server_us = sum(server stages)` retain their existing definitions and units.
  Extra spans must sum consistently with them within a documented tolerance;
  tests compare the trace to the existing stats line.
- **Causality.** A trace is optimistic attribution to the first changed frame
  after an input (or the embedder-named frame). Attributes carry
  `echo_source`; no trace is created if the input causes no visible change
  within the 1 s expiry. A frame can only echo one input in this model; a
  future embedder or multi-input record is out of scope.
- **Trace identity.** When recording is active, each recorded input gets a
  trace ID and span IDs. In bundle-only phases the ID can be derived from the
  ephemeral bundle/session ID plus `(input_echo, frame_seq)`; it is never a
  persistent user/install identifier. Live export later may carry a standard
  trace context on the wire.
- **Privacy allowlist.** Attributes are limited to stable names, coarse input
  kind (`key`, `pointer.move`, `pointer.button`, `wheel`), stage/mode/codec/
  backend, `frame_seq`, `bundle_seq` where useful, and timings. No keysyms,
  coordinates, button identity, text, window titles, file paths, hostnames,
  IPs, or screen pixels. Input timing itself is sensitive; traces are
  local-first and subject to the same redaction/preview as the bundle.

## Runtime enable/disable without restart

The diagnostic/OTel gate is a live, process-local runtime state, created at
startup **before** the tracing subscriber is installed and shared by the
server, native client and browser core. It exists in the `off` mode by
default; no environment variable or restart is needed to change mode.

### Modes

| Mode | Behaviour |
|---|---|
| `off` (default) | Diagnostic/OTel gate closed. No additional clock reads, allocations, trace-ring writes or export tasks on the hot path. Normal `tracing` logs and existing periodic stats continue exactly as before. A previously written bundle is untouched. |
| `capture` | Detailed metric snapshots and per-input/frame trace records are written to bounded in-memory rings with a TTL. No network egress. `ghostframe diagnostics` can pull a bundle at any time while active. |
| `export` (phase 3 only) | Same as `capture` plus optional OTLP export to a configured endpoint/Collector. Off by default, requires explicit configuration/consent, and obeys the same allowlist/redaction. |

`enable` is idempotent and extends/restarts the TTL (bounded by a configured
maximum, e.g. a few minutes by default). On TTL expiry or `disable` the gate
closes: new records stop, the current capture window is closed/flushed, rings
are cleared unless a snapshot is being written, and any exporter is drained
and shut down. Restarting a process resets the mode to `off` unless a startup
flag explicitly asks otherwise.

### Control surfaces

- **Server daemon.** One `0600` Unix socket owned by the session user
  (`SO_PEERCRED` same-UID check), serving newline-delimited JSON request and
  response lines: `status`, `enable {duration_s}`, `begin_collection`,
  `end_collection`, `disable`, `snapshot`, `clear`. The
  snapshot endpoint is the one already planned for the bundle; enable/disable
  shares the socket. Requests are handled by a dedicated task or an `IoBridge`
  `select!` arm; the frame loop never blocks on I/O or waits for a response.
  No TCP/Tailscale listener is opened in phase 1; the CLI must run locally as
  the same user (the node's owner process).
- **Native client.** A matching `0600` control UDS created while `connect` runs
  (per-process path under `$XDG_RUNTIME_DIR/ghostframe/`, registered in a
  small discovery file or discoverable by PID). It supports the same
  `status/enable/disable/snapshot/clear` commands and does not require the
  session to reconnect. It is owned by the client's OS user, who is the owner
  of the client node; a server or other tailnet peer cannot toggle it.
- **Browser client.** No local socket. The page exposes an explicit control
  (button and `window.ghostframeDiagnostics`-style JS API) to start/stop
  capture and download the diagnostics JSON/OTLP bundle; enabling also
  subscribes to the existing stats stream if needed. Server/operator-initiated
  capture requests arrive only in the later capability-gated wire phase, must
  come from the server owner, and must show a consent/indicator in the page
  unless the client owner has already opted in. OTel crates are never added to
  the wasm build.
- **CLI orchestration.** `ghostframe diagnostics status|enable|disable|clear`
  contacts the local server/client sockets. `ghostframe diagnostics collect
  --duration N --out bundle.tar.gz` enables capture for the window, waits,
  snapshots server+client, then disables automatically. A plain `collect`
  while `off` still succeeds with journald logs, cumulative counters and
  baseline rings, and labels the bundle as having no detailed trace window.

### Authorization (same rule, owner-only)

- **Reuse the existing access-control decision.** Tailnet-facing diagnostic
  operations use the same identity lookup and rule as QUIC/WebTransport and
  the embedded web server (`transport/peer_auth.rs`: tsnet WhoIs by peer IP,
  `AccessPolicy::decide`, owner matched by stable numeric user ID, origin
  check for browser requests, and the configured
  `GHOSTFRAME_ACCESS_RECHECK_SECS` recheck for any long-lived channel). There
  is no second token/ACL/allowlist.
- **Owner only for telemetry.** A diagnostic request is admitted only when
  `AccessPolicy::decide` returns `Decision::Allow(AllowReason::Owner)` — the
  user who logged in/enrolled that node. `AllowReason::ListedUser` and
  `AllowReason::ListedTag` (from `GHOSTFRAME_ALLOWED_USERS`) still allow
  ordinary remote-desktop sessions but must be refused for diagnostics/Otel
  data and for enable/disable/clear/snapshot. A tagged node or one with no
  valid owner fails closed for remote diagnostics; only local same-UID
  operation remains.
- **Separate ownership per process.** The server gates server data against
  the server node's owner; the client gates client data against the client
  node's owner. Local sockets are mode `0600` and verify `SO_PEERCRED` same
  UID. A server/operator-triggered client request is never ambient authority:
  the client owner must have enabled capture locally or explicitly consent,
  and the client still checks the requester's existing owner decision before
  returning data. There is no new network listener in phase 1; later
  tailnet/session endpoints apply this rule before exposing any diagnostic
  payload.
- **Deny-log behaviour** reuses the existing denial logging/recheck paths;
  refusals are counted/logged without payload and do not reveal whether a
  capture is active.

### Gated implementation shape

- Install the diagnostics capture hook at process start but have its fast path
  be a cached boolean/atomic check that returns immediately when `off`; only
  the enabled path reads clocks and writes fixed-size ring records. Server
  timing already has `Lap`/`StageTrace` patterns that compile out work when
  disabled; the runtime gate generalises them.
- Existing cumulative counters and periodic stats stay always-on (they exist
  for the product today), so enabling mid-session still includes totals since
  startup. Server journald already holds the pre-enable INFO history. The
  native/wasm client keeps a small fixed baseline ring of recent
  warnings/errors and input-latency summaries, updated on events only, so a
  bundle taken after enabling still shows what happened just before.
- Detailed per-input trace rings are allocated/written only in `capture` or
  `export`; when the gate closes they are dropped (or copied into an
  in-progress snapshot). `status` reports mode, remaining TTL, capture window
  timestamps, ring fill/drop counters and whether export is active.
- For phase 3 live export, OTel Rust's global provider is set once and has no
  hot reset. Plan for a long-lived provider/processor with an atomic gate, or
  a swappable `TraceSink` behind the capture hook that owns a lazily-created
  exporter; `export`/`off` must only start/stop the exporter and flush it,
  never recreate the process or tracing subscriber.
- Toggle actions are logged as non-sensitive events (`diagnostics enabled`,
  `disabled`, reason `command`/`ttl`) and appear in the bundle manifest with
  the exact `[window_start, window_end]` of detailed capture.

## Approaches

| Approach | Summary | Trade-offs |
|---|---|---|
| **A. Bundle-recorded, client-assembled traces** (recommended for phases 0–2) | Keep lightweight rings in server and client; on demand, server sends trace records to the client (append-only capability-gated path); the client/diagnostic tool joins them with the existing input echo and writes OTLP `TracesData` JSONL into the bundle, client-anchored. | No OTel SDK in hot paths, no clock sync, works offline, bounded/off by default; needs protocol-conformant trace record return path and client/server rings; live backend viewing requires later export. |
| **B. Live OTel distributed tracing from day one** | Client starts a W3C trace per input, sends trace context on the wire, server/client emit OTLP spans to a Collector; tail sampling in Collector. | Real-time traces in an OTel backend, standard distributed tracing; but adds OTel/HTTP deps to hot processes, trace context on every input/frame, clock-skew handling, wasm constraints, collector requirement, and more privacy surface before the bundle works. |
| **C. Derive traces from existing logs only** | Parse `frame.stages`, `frame.tile_stages`, input echo and stats logs into a trace. | Almost no protocol change; but no client decode/render/present stages, no reliable server-to-client correlation beyond echo, log delivery/rate-limit loss and fragile log schemas. Useful only as a fallback summary, not the north-star. |

**Recommendation: A first, then B as an optional phase 3.** Define the span
model once now so bundle traces and live OTel traces use the same trace/span
names and attributes. Phase 3 turns on capability-gated trace context and an
exporter for users/maintainers who run a Collector; nothing in phase 1/2
depends on it.

## Phases and issue backlog

Each issue is intentionally small enough to have a single acceptance goal.
"Deferred" issues are not blockers for the earlier phases.

### Phase 0 — Diagnostic bundle foundation (metrics + logs)

- **D0 — Runtime diagnostics gate and local control surface (no restart).**
  Goal: add a process-local diagnostics runtime with `off`/`capture` (and
  reserved `export`) modes, TTL auto-off, clear/status, and an always-installed
  gated capture hook whose off path does no clock reads/allocations. Add the
  same-UID `0600` control/snapshot UDS to server and native client, the
  browser UI/JS toggle, and CLI `status|enable|disable|clear|collect`
  orchestration. Acceptance: enable/disable while server and native client are
  connected leaves the session alive (no restart/reconnect/reload); TTL
  auto-off fires; wrong-UID connections are refused; disabled path benchmark
  shows no added hot-path work; disable clears rings and stops export; status
  and manifest report the capture window; browser toggle works without
  OTel in wasm; access is owner-only (tests cover owner vs listed
  user/tag/wrong-uid and tagged/no-owner fail-closed).
- **D1 — Shared diagnostics data model, bundle schema and redactor.**
  Goal: add a shared permissive crate (`MIT OR Apache-2.0`, no
  `ghostframe-lib` dependency) defining bundle manifest/schema, OTLP JSONL
  metrics/logs encoding, allowlist redactor with consistent tokens, size caps
  and a preview command. Acceptance: synthetic secret/leak fixtures fail if
  redaction is disabled; golden manifest and OTLP JSONL validate; no client
  embed/wasm dependency added; `just ci-local` passes.
- **D2 — Server snapshot payload, journald fallback and collect command.**
  Goal: extend the D0 server control socket with version, `WIRE_EPOCH`,
  session state, counters and bounded rings; `ghostframe-server diagnostics`
  reads it plus a bounded user-journal tail (prefer JSON logs, fallback text)
  and writes a bundle; a plain collect while `off` uses journald + counters +
  baseline rings. Acceptance: works against a running session without
  restart; no secrets/frames/inputs included; journald-only fallback works if
  the socket is absent; bundle labels whether a detailed capture window was
  active; only the node owner's same-UID session can control/snapshot.
- **D3 — Native client snapshot, merge and browser export.**
  Goal: extend the D0 native client socket with the client snapshot (core
  stats/caps, decoder/renderer info, baseline ring, recent errors) and let the
  CLI merge server/client bundles; browser client downloads the diagnostics
  JSON (stats line/core stats/caps/backend/errors) from the explicit control.
  Acceptance: native/wasm tests; no wasm size regression; browser export
  contains no keys/coords/window titles; merged bundle correlates
  server/client records with an ephemeral session ID; both work with the
  process/page still live; client control/snapshot is same-UID and
  client-owner-only.
- **D4 — Map existing metrics/logs to OTel and document optional Collector.**
  Goal: map the existing periodic stat lines and stats descriptor table to OTel
  metrics/logs without new hot-path instrumentation; publish an optional
  `otelcol-contrib` config for maintainers (redaction processors, file output/
  persistent queue). Acceptance: field-mapping tests/golden samples; Collector
  config keeps allowlist redaction; no Collector binary embedded in ghostframe.

### Phase 1 — Input-to-display trace foundation

- **T1 — Freeze trace model, privacy allowlist and overhead budget.**
  Goal: turn the "Trace model" above into an implementation spec: exact span
  names/IDs, attribute allowlist, clock/tolerance rules, heuristic vs embedder
  attribution, sampling/trigger API, ring sizes, overhead budget. Acceptance:
  reviewed spec with tests planned; any wire additions described against
  wire-protocol §10 rules.
- **T2 — Client trace ring and local stage marks.**
  Goal: fixed-size ring in client core/platform capturing, for recorded
  inputs only: input capture/encode/queue/send, content applied, decode, render
  and present times (native uses existing presentation feedback/frame clock;
  wasm uses paint/present hooks). Guarded by the D0 runtime gate: off path does
  no clock reads/allocations; no event values stored; always-on baseline ring
  keeps recent warnings/errors and latency summaries only. Acceptance:
  wrap-safe ring bounds/unit tests; trace-off path has no added timings; native
  and wasm both produce marks; no keys/coords in records; wasm size gate
  unchanged; toggling on/off mid-session works without reconnect/reload.
- **T3 — Server trace ring and stage marks.**
  Goal: bounded ring keyed by `frame_seq`/`input_echo` recording input
  receive/inject, capture wait/capture done, GPU analyze/classify, encode and
  pack/queue/send marks. Reuse `Lap`/`StageTrace`/`capture_done_ns`/scheduler
  points; gated by D0 so disabled tracing performs no clock reads or
  allocations. Acceptance: unit tests show non-zero stage durations when
  enabled; ring bounds; TTL/disable clears it; no frame output/behaviour
  change; trace-off performance and existing stat lines unchanged.
- **T4 — Append-only server-to-client trace record path.**
  Goal: let a client that advertised a new diagnostic capability receive the
  server trace records for its traced inputs (new capability bit plus a new
  stream message/record/TLV as appropriate). Older clients never receive it;
  old servers simply yield client-only traces. Update
  `ghostframe-protocol`, its registries, docs, golden byte tests and fuzzers.
  Acceptance: old/new pair compatibility tests; unknown types/fields still
  skip correctly; additive means no `WIRE_EPOCH` bump (if any existing layout
  must change instead, bump epoch and run `just build-release` +
  `just containers-build`); endianness/registry/fuzz checks pass; trace
  records are sent/captured only for the owner principal and only while the
  owner-enabled runtime gate is capturing (`AllowReason::ListedUser`/listed
  tags and non-owner peers get no trace data).
- **T5 — Assemble OTLP traces in the bundle.**
  Goal: join client ring + server trace records using `(input_echo,
  frame_seq)`, synthesize one client-anchored OTel trace per recorded input
  and write `TracesData` JSONL into the bundle alongside metrics/logs, with
  total/server/network+client echo fields and `echo_source`. Acceptance:
  golden trace test; arithmetic matches existing `InputLatency` within
  tolerance; graceful degradation when only client or only server records
  exist; unrecorded inputs and inputs with no visible frame are handled
  explicitly; privacy attributes only.

### Phase 2 — Finer stages, loss attribution and controls

- **T6 — Finer server stage boundaries and transport events.**
  Goal: split server spans for capture, analyze/classify, encode (tile paths
  and H.264), pack/FEC block, queue/pacing, quinn send, ACK and selected
  loss/retransmit/repair events; attach `bundle_seq` and loss verdicts to the
  traced frame. Acceptance: spans/events appear for both tile and H.264
  sessions; no extra work when trace is off; trace still consistent with the
  echo total.
- **T7 — Finer client stages (implemented 2026-12-25; scope in
  Implementation status).**
  Goal: split transport receive/unbundle/FEC/reassembly, decoder queue/decode
  (tile vs H.264; WebCodecs/native FFmpeg/GStreamer), renderer and present/
  display latch. Acceptance: native and wasm marks cover each implemented
  stage; browserless/e2e tests prove non-zero timings; no wasm size regression;
  no user-content attributes.
- **T8 — On-demand trigger, sampling and overhead guards.**
  Goal: explicit commands/API to trace the next N inputs or a bounded time
  window via the D0 runtime gate, with server/client subscribed state, fixed
  memory caps, drop counters and optional low-rate sampling; trace-off default.
  Acceptance: deterministic e2e capture of a requested window without
  restart/reconnect; caps enforced; benchmark shows trace-off overhead ~0 and
  sampled overhead within budget; no traces when off; TTL/disable clears
  capture state.
- **T9 — Trace summary surface.**
  Goal: show the latest trace's stage breakdown in the stats panel/CLI/log
  summary while keeping existing stats-line compatibility; one concise line,
  not per-frame spam. Acceptance: browser and native display the breakdown;
  tests updated; no default log-rate increase.
- **T10 — Trace e2e and regression coverage.**
  Goal: browserless/e2e scenarios exercising input→frame→present for tile and
  H.264 (with loss/repair where feasible), verifying stage presence/non-zero
  measurements, privacy allowlist, old-peer compatibility and arithmetic
  against the echo. Acceptance: tests fail if a stage is dropped or made
  constant-zero; stable in CI (`just ci-local`, `just test-client`/e2e as
  applicable).

### Phase 3 — Optional live OTel traces and profiling (deferred)

- **T11 — Capability-gated wire trace context propagation.**
  Goal: for users who enable live tracing, propagate a standard trace context
  from client input to server frame spans (new capability + append-only
  message/field/record) and link client presentation spans; document
  clock-skew handling and keep the echo totals authoritative. Acceptance:
  sampled input yields linked spans across processes in a Collector; old peers
  unaffected; protocol docs/golden/fuzz/endian checks; epoch rules followed;
  trace context is exported only for owner-authorized sessions and is
  rechecked on the existing access-recheck interval.
- **T12 — Optional live OTLP export and profiling artifacts.**
  Goal: feature-gated, off-by-default OTLP export for server/client (or
  Collector relay) using the same span model; optionally attach a `perf`/
  pprof-style capture to a stalled trace (OTel Profiles is still Alpha).
  Acceptance: standard OTLP accepted by a Collector; redaction before egress;
  licence/embeddability/wasm gates unchanged; no default network traffic;
  documentation for maintainers; export is owner-only and rechecked like the
  session access rule (origin/WhoIs/AccessPolicy; no second token or IP
  allowlist).

## Open decisions

- Default capture TTL and hard maximum; whether `enable` extends the TTL or
  starts a fresh window (current proposal: extension with a hard cap, rings
  cleared on disable/TTL).
- Whether trace recording in Phase 1 is triggered per session by the
  diagnostic command (requires client/server cooperation) or always keeps a
  tiny ring and only enables detailed marks for the requested window.
- Whether T4 uses a new feedback/pull message or a dedicated return stream;
  both can be append-only, but the choice affects which client components
  need to subscribe.
- Exact stage tolerance for "spans sum to echo total" (microsecond rounding
  and missing optional stages).
- Whether the public browser client exposes a user-triggered trace download in
  Phase 1 or only after Phase 3 live export, and how a server/operator request
  is presented to the browser user for consent.
