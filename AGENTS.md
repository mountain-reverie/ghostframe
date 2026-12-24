# Notes for agents working in this repo

Start with **[DEVELOPERS.md](DEVELOPERS.md)** — repository layout, prerequisites,
test tiers, and alternative configurations. This file only adds what is easy to
get wrong and expensive to discover, most of it learned by getting it wrong.

Every common task is a `just` recipe. Read the `Justfile` before inventing a
command.

## Build, install, deploy

```bash
just build-release      # build-web THEN cargo build --release -p ghostframe-server
                        # -- the order matters; daemon only, see below
just build-web          # ci/build-web.sh: the wasm + JS into ghostframe-web-client/dist/;
                        # needs `just web-tools` once (wasm-bindgen-cli, binaryen)
just ci-local           # the real gate: fmt, env-read guard, clippy --workspace --all-targets,
                        # unit tests, web build, release build,
                        # cbindgen header diff, go vet
just lint               # clippy --workspace --all-targets -- -D warnings
just test-unit          # cargo test --workspace --lib (and --bins)
just test-e2e           # containers + Chromium over a local headscale
just install [PREFIX]   # make-install style: bins, both C libs (SONAME'd), headers,
                        # .pc files; DESTDIR/LIBDIR/...; also debug-install, build-install
just containers-build   # REQUIRED after any ghostframe-lib/ghostframe-server change,
                        # or e2e silently runs the stale image
```

Native client only — a strict subset, no server, no web bundle, no Docker.
Worth reaching for on a machine that cannot afford the workspace:

```bash
just build-client       # or build-client-release
just test-client        # clippy --all-targets + unit tests, client crates
just ci-client          # the client-only analogue of ci-local
```

Deploying to a real session (run it from that user's desktop session, never as root):

```bash
just build-release
./target/release/ghostframe-server install --force   # as the session's user, no sudo
./target/release/ghostframe-server login             # only if the node has not joined yet; it then enables and starts the unit
```

`login` stops being a hand-off: once joined it enables and starts the installed
unit itself (stop the service first, since it holds the state lock).

`install` writes the `DISPLAY` of the shell it runs in into the unit
(`Environment=DISPLAY=`), so run it from the desktop session you want captured.
`--display :N` overrides it. Over ssh (no local `DISPLAY`) a reinstall keeps the
installed unit's value; a first install with neither writes `:0` and warns.

`install --force` replaces the binary and restarts `ghostframe-server.service`
when the node has joined. `just build-release` builds `-p ghostframe-server`
only.

Then **hard-reload the browser tab** (Ctrl+Shift+R). The wasm bundle is cached
and a soft reload keeps the old one.

## Licensing

Two licences, split by which side of the wire the code is on (owner
decision, 2026-11-12):

- **AGPL-3.0-or-later** — the server: `ghostframe-lib`, `ghostframe-server`,
  and every crate that links them (`ghostframe-e2e`, `ghostframe-bench`,
  `ghostframe-test-pattern`).
- **MIT OR Apache-2.0** — everything a client links, or anyone embedding a
  client: `ghostframe-protocol`, `ghostframe-tsnet` and `ghostbridge`, every
  `ghostframe-client-*`, `ghostframe-cli`, `ghostframe-web-client`,
  `shaders/`, and the repository's scripts and tools (`ci/`, `tests/`,
  `tools/`, code under `docs/`).

Why. The server is a network service. The GPL only applies when a binary is
distributed, so it would not reach someone who runs a modified server for
other people; AGPL section 13 does. The client has to stay embeddable:
Enlightenment (BSD-2) and EFL (BSD-2 and LGPL) are meant to link
`ghostframe-client-capi`. The MIT side lets code move into BSD or LGPL code,
and the Apache side adds an explicit patent grant. It is version 3, not 2,
because the server links Apache-2.0-only code (`aws-lc-sys`, `ring`,
`gethostname`, the TQUIC `delivery_rate.rs`), and Apache-2.0 is incompatible
with GPLv2.

**A new crate or file follows these rules:**

1. **Choose the side by what links it.** If any permissive crate will
   depend on it, it is MIT OR Apache-2.0. If it is server-only, or it links
   `ghostframe-lib`, it is AGPL. If unsure, choose permissive: permissive
   code can be moved under the AGPL later, but AGPL code cannot come back
   without every contributor's agreement.
2. **Never make a permissive crate depend on `ghostframe-lib`** or any other
   AGPL crate. If the client needs something the server has, move it into a
   permissive crate, as was done for `ghostframe-protocol`. Moving existing
   server code to the permissive side is a relicensing: ask the owner first.
3. **Declare `license = "..."` explicitly in the crate's `Cargo.toml`.**
   There is no workspace-level default, on purpose: every crate is a
   decision, and a missing field fails CI.
4. **Start every source file with its SPDX line:**
   `// SPDX-License-Identifier: <the crate's licence>`.
   - Shell and Python use `#`, and the line goes after any shebang.
   - In Go, leave a blank line after it, or it becomes part of the package
     doc comment.
   - Generated C headers get the line from the `header` key in
     `cbindgen.toml`.
   - Outside any crate, the licence is MIT OR Apache-2.0.
5. **Third-party code copied into the tree keeps its own licence.** It
   needs its own SPDX line, an entry in `FILE_EXCEPTIONS` in
   `ci/check-licenses.py`, an entry in `NOTICE`, and its licence text in
   `LICENSES/`.
6. **A dependency the check rejects is a decision for the owner.** Do not
   extend the allowlist in `ci/check-licenses.py` just to make CI pass. A
   copyleft or unknown licence anywhere in the client's link closure blocks
   the embedding use case. MPL-2.0 is allowed on the AGPL side only.

`ci/check-licenses.py` enforces 3 and 4, the containment in 2, and the
third-party allowlist. `just ci-local`, `just ci-client` and CI's clippy job
all run it. It only reads `cargo metadata` and `git ls-files`, so it is quick
to run alone.

## Traps

**A build that selects `ghostframe-e2e` ships test code.** Cargo unifies
features over every package in one build, and `ghostframe-e2e` depends on
ghostframe-lib with `test-loss-injection` and `browserless-harness`, so
`--workspace` or `-p ghostframe-e2e` compiles the daemon with them. A plain
`cargo build` no longer does (the root manifest's `default-members` leaves
e2e out), nor does `--workspace --exclude ghostframe-e2e`, and
`ci/check-release-features.sh` checks both and `-p ghostframe-server`.
Consequence: at the root, `cargo test --test e2e` finds no such target; name
the package, `cargo test -p ghostframe-e2e --test e2e`. Build a daemon you will
install with `just build-release` (`-p ghostframe-server`, the smallest build),
not by hand: a root release build with test targets (`--all-targets`, `--tests`)
also turns the harness features on, through ghostframe-lib's dev-dependency on
itself, and the guard reads normal and build edges only.

**`cargo build` does not rebuild the web client, and the client is embedded at
compile time.** `ghostbridge/web_dist.go` does `//go:embed all:dist`, so the
browser client is baked into the daemon binary. Building with
`cargo build -p ghostframe-server` after a protocol change ships a server that
no longer speaks the embedded client's protocol. The symptom is not a clear
error — it is a NACK storm, slow convergence and visual artifacts. Use
`just build-release`, which runs `build-web` first. After building, it is worth
confirming the bundle actually changed:
`strings target/release/ghostframe-server | grep -c <new-bundle-hash>`.

**The web client's wasm has a size gate: 880 KiB.** `ci/check-wasm-size.sh`
reads `ghostframe-web-client/dist/assets/*.wasm` (so it needs `just build-web`
first), runs in `just ci-local` and the `web-client` CI job, and fails closed
when there is no wasm. Raise the limit only deliberately, and record the new
number in `docs/specs/wasm-bundle-baseline.md`.

**The embed is behind `ghostframe-tsnet`'s `web-embed` feature, off by
default.** Server crates enable it (`ghostframe-lib` does); client crates do
not, and get a `-tags noweb` ghostbridge with no SPA and no web build step. A new
server crate that forgets it will not silently serve 404s — ghostbridge's
`startWebListeners` refuses to bind and says why — but it will get that far
before anyone notices. See DEVELOPERS.md, "Building only the native client".

**`cargo test -p <crate>` hides test binaries that fail to compile.** A
non-compiling test target is not a failing test; it vanishes from the summary
and the run still reports `0 failed`. Only `cargo clippy --workspace
--all-targets` sees it. Treat clippy as the gate, not the test summary. This
has hidden a real regression here more than once.

**CI is x86-64 only, and some clippy lints are architecture-dependent.**
`libc::c_char` is `i8` on x86-64 and `u8` on aarch64, so a
`… as *mut [c_char; N] as *mut [u8; N]` cast is necessary on one and a
no-op on the other — and `clippy::unnecessary_cast` fires on the no-op,
failing `-D warnings` on ARM while CI stays green. `ghostframe-client-capi`
had exactly this (fixed by using `pointer::cast`). If clippy fails locally
on something CI passes, check your arch before assuming a stale toolchain.

**The systemd units are *user* units**, installed to
`~<user>/.config/systemd/user/`. A drop-in placed in `/etc/systemd/system/` is
inert. Use `~<user>/.config/systemd/user/<unit>.service.d/` or
`/etc/systemd/user/<unit>.service.d/`. `systemctl daemon-reload` re-reads unit
files but does **not** restart anything; `ghostframe-server install` restarts the
service only when the node has joined a tailnet.

**An X session on an inactive VT fails every modeset.** If the session's VT is
not the active one (a VT switch, or a second login), every RandR mode change
fails and Xorg logs `get vblank counter failed`. Nothing is wrong with
ghostframe. `loginctl activate <session>` (find it with `loginctl
list-sessions`) brings the session back without root.

**`ghostframe-server-capi/include/ghostframe.h` is generated by cbindgen and
checked in.** It exports only the C API of that crate (`src/lib.rs`); the
config does not parse `ghostframe-lib` or `ghostframe-protocol`, so a `pub
const` in either never reaches it. `just ci-local` diffs this file, so a
forgotten regeneration fails CI. `ghostframe-lib` itself is an rlib: it builds
no `.so` or `.a`.

**Four crates consume the wire format**: `ghostframe-protocol`,
`ghostframe-lib` (server), `ghostframe-client-core` (client) and
`ghostframe-client-wasm` (the JS boundary). The wasm one is easy to miss
because per-crate test runs never touch it. The layouts are
[docs/wire-protocol.md](docs/wire-protocol.md); every multi-byte integer on the
wire is little-endian, and `ci/check-wire-endian.sh` (in `just ci-local`) fails
on a big-endian helper in wire code, on a missing scanned directory, and on a
stale allowlist entry. Its allowlist is the Rust-to-Go ghostbridge framing
(local, big-endian), a test that patches that frame, and one test helper's hash
input.

**A breaking wire change bumps `ghostframe_protocol::WIRE_EPOCH`.** Both clients
put it in the CONNECT URL (`?gf_epoch=N`) and the server answers 400 to any
other, so a stale cached bundle or an old client is refused with a log line
instead of producing a NACK storm. A changed message layout, reused/resized or
reinterpreted field, framing change, or protocol constant both sides read
counts. Append-only growth (a new record/stream message type, a new TLV field,
or a capability bit, per `docs/wire-protocol.md` §10) does not bump the epoch;
the additive trace messages (`TRACE_SUBSCRIBE`, `SERVER_MSG_TRACE_RECORD`) stay
on epoch 3. After a real bump, `just build-release` (the bundle embedded in the
daemon carries the epoch) and `just containers-build`.

## Reading a live session

The daemon logs to the journal; its default filter is `ghostframe=info`
(`ghostframe-server/src/main.rs`). `RUST_LOG=ghostframe=debug` turns DEBUG on;
the e2e harness runs at `ghostframe=trace,debug`, so a DEBUG-only cost shows up
in e2e and not in a stock deploy.

```bash
journalctl _UID=$(id -u <user>) --since "-10min" --no-pager
journalctl _UID=$(id -u <user>) --no-pager | grep 'cumulative emit' | tail -1
```

That `cumulative emit` line is the most informative single line in the log:
per-codec emission counts, `loss_path_resends` (retransmissions made by the loss path:
verdicts and probes; called `rto_fired` before the per-pass timer was removed),
`nack_received`, `emitter_ack_hits` /
`emitter_ack_misses`, `retransmit_attempts_total`, `cache_pending_entries`, and the
latency tiers.

Since FEC v2 rev 6 every server-to-client datagram is a framed **bundle**
(SOURCE or PLAIN frames, `ghostframe-protocol/src/fec/frame.rs`; the header
is rev 7's, frozen: kind in byte 0 bits 7-6, SOURCE 8 B, REPAIR 9 B, PLAIN 5 B,
see `docs/specs/fec-v2/fec-v2-rev7.md`)
holding one or more records, and the ledger's unit is the bundle. On that line
the `offered_*_B` byte fields are unchanged and still sum to
`quinn_bytes_enqueued`, but the per-class datagram counts
(`OfferedBytes::datagrams`) are billing entries, one per record plus one
`Control` entry per bundle for its frame header; the number of datagrams quinn
took is `offered.bundles`. A ledger verdict (`lost_by_packet` / `lost_by_time` /
`lost_by_pto`, `spurious_ledger` on the `loss path` event) covers every record
in the bundle, so it counts bundles; the records in those bundles are
`ledger_lost_records` / `ledger_spurious_lost_records` (instruments only, not
logged), and each record is retransmitted on its own.
`admit_short_bundle_shared_risk` counts short bundles (`len + 64 < max_dg`)
quinn accepted behind another short one with its FIFO non-empty: pairs that can
share a QUIC packet and so one loss. It is observability only. The client's ACK
is the ACK (0x01), one entry per `bundle_seq`; there is one revision, and a
datagram of an older one is an unknown type, counted as unroutable. In H.264 mode `tx_recorded`,
`tx_acked_live`, `tx_judged_lost` and `tx_forgotten` still count H.264 fragment
records, not bundles, so the identity holds as before.

The `fec v2 inbound` line (same cadence) is the client's feedback:
`recovered_rx` (RECOVERED ids), `content_rejected_rx` /
`content_rejected_unknown` (CONTENT_REJECTED; unknown = no record held; handled
as a tile re-encode or an H.264 frame repair), `declined_rx` (DECLINED),
`repair_requests_rx`, `loss_reports_rx` and `client_recovered`. The first three
arrive on the repair-status stream (stream kind 0x02), not as datagrams.
`repair_status_skipped` (an unknown type or an undecodable body on that stream),
`unknown_feedback_types`, `feedback_malformed`, `feedback_stream_failed` (a
`len` over the cap), `unknown_stream_kinds` (a client-opened stream whose kind
byte is unknown; it is closed) and `nack_entries_out_of_grid` (TILE_NACK entries
naming a tile the server cannot have sent) count what the framing skipped or
refused. Anything but 0 in `*_malformed`, `repair_status_skipped`,
`feedback_stream_failed` or `unknown_stream_kinds` is a client or framing bug;
`unknown_feedback_types` above 0 is a newer client. The layouts are in
[docs/wire-protocol.md](docs/wire-protocol.md). The goog_cc
acknowledged-rate window is 300 ms of acknowledgements, not a packet count
(`acked_rate_window`).

The service is `ghostframe-server.service` (`systemctl --user status
ghostframe-server`); `login`, `logout` and the service share a lock on the state
directory, so stop the service before `logout`. A node counts as joined when
`<state_dir>/.joined` exists; started without it, `capture` exits 2 and the
unit does not restart it.

**The server joins by interactive login only (owner decision 2026-12-07).**
`login` and `capture` exit non-zero, naming the variable, when `TS_AUTHKEY`,
`TS_AUTH_KEY` or `TS_CLIENT_SECRET` is set non-empty, and nothing passes a key
to tsnet. The server C API (`ghostframe-server-capi`) has no key parameter and refuses the same variables
(`gf_server_new*` returns null, `gf_login` returns `GF_LOGIN_KEY_IN_ENVIRONMENT`); the refusal
lives in `ghostframe_lib::config` and is shared with the daemon. Do not add a flag, env var or feature that lets one through: a reusable
key lets anyone register a device the access rule admits as the owner. tsnet
reads those variables itself when `Server.AuthKey` is empty (an empty field is
not "no key"), so `ghostbridge`'s `newTsnetServer` clears them from the process
environment when no explicit key is given. The e2e harness registers the
server container like a person: the entrypoint runs `login` (as `nobody`, since
`login` refuses root), `register_server_node` reads the printed URL from
`docker logs` and runs `headscale auth register --auth-id <id> --user <user>`
(`nodes register` is deprecated in 0.29). The test clients may still join with
a pre-auth key; they are not the server node.

In H.264 mode the same cadence also logs `h264 stats` (target
`ghostframe::h264`): `h264_unavailable` (empty, `"this_size"` or `"process"`),
IDRs by cause (`idr_session`, `idr_client_reset`, `idr_reentry`,
`idr_mtu_shrink`, `idr_encoder_fault`, ...), verdicts on IDR and P fragments,
`frames_skipped_hold` (the manager held for an IDR) /
`frames_skipped_backpressure`, and the ledger identity
`tx_recorded >= tx_acked_live + tx_judged_lost + tx_forgotten` (the gap is still
outstanding and not logged; exact only within one session, without ledger
capacity evictions). An
H.264 fragment is a ledger transmission, so `bwe_samples_seen` moves in H.264
mode; a client that does not acknowledge H.264 fragments shows up as a loss
verdict on every one. `h264_stalled_ms` and `stalls_inflight` /
`stalls_no_progress` / `stalls_reset` say how long, and why, the bridge told the
classifier to leave H.264 (`mode.decision` reason `h264_stalled`; H.264 is not
re-entered for 2 s after, doubling per repeated stall up to 30 s; 10 s of
healthy H.264 resets it). The headroom guard reads capacity (`capacity_bps`),
not the raw estimate (engage below 2 Mbit/s for 500 ms, release above 3 Mbit/s
for 1 s, or once capacity is back above the enter line, 2 Mbit/s, and the screen
has been idle for 2 s);
`loss_override` is off unless `GHOSTFRAME_LOSS_OVERRIDE=1`.

The `h264 refs` line (same target and cadence) is the manager's side: `plans`,
`holds`, `p_healthy` / `p_recovery`, `recoveries` / `recovered`, anchors
(`candidates_marked`, `anchors_confirmed`, `late_confirm_ignored`,
`mark_to_ack_ms_p50` / `_p95`), what the client answered (`frames_decoded_acked`,
`frames_refused`, `suspect_overridden`, `frames_dead`), and the cost of a loss:
`dead_chain_ms_max` (longest recovery episode; the longest the picture was
repaired rather than current), `reentry_bytes`, and `encode_us_p50` / `_p99`
(the encode call). Percentiles read 0 until 32 samples. Every field is listed in
`docs/design/h264-transport.md` section 8.

Every H.264 session is an **acked-reference ("refs") session** (HELLO
`CAP_H264`, bit 0x01 of its caps byte; a client without it is served the tile
codec): the `RefManager` plans each frame
and recovers from loss from an acknowledged anchor, not an IDR. The only IDRs
are the session's, a resolution change, a client decoder failure (RESET_REQUEST 0x06, reason `DecoderFailure`), an MTU
shrink, a re-issue of an IDR still in flight, an encoder fault and
`backend_fallback` (`idr_session`, `idr_client_reset`, `idr_mtu_shrink`,
`idr_encoder_fault`, ... on `h264 stats`). The fallback ladder is libva-direct,
then (after its fault limit: a demotion, one `backend_fallback` IDR, no latch)
openh264, then **H.264 unavailable**, and the session stays on the lossless tile
codec. Two scopes. A **process-wide latch** when every backend tried said it is not
here (no VA-API device, no libopenh264, or `vaapi`/`openh264` alone chosen and
absent) or openh264 hit its fault limit: one warn line ("H.264 is unavailable for
the rest of this process, staying on the tile codec: ..."), `h264_unavailable="process"`
on `h264 stats`, classifier reason `h264_encoder_unavailable`. It is not re-armed
per session: **H.264 stays off until the daemon restarts**
(`systemctl --user restart ghostframe-server`). **That picture size only**
(`"this_size"`, one info line, cleared when the size changes) when any backend
refused the configuration or failed at open, whatever the other said: libva-direct
refusing a dual-4K mode with no libopenh264 installed does not shut 1080p out.

The rate target is `0.8 x` the bandwidth estimate (smoothed, floor 300 kbit/s)
and `rate_target_bps` is the last rate it was told. A stream at `0.8 x` the
estimate is not reliably application-limited to goog_cc's ALR detector (it
spends the detector's 80 % budget as fast as it refills), so the bridge no
longer pretends otherwise: there is no `alr_signalled` (it was removed; grep
finds it only in old plans). The application starts probe clusters of its own
(`app_probes`, `h264_start_app_probe`: every interval, 2.5 x the estimate for 65 ms
under 4 Mbit/s and 2 x for 100 ms otherwise, chained at 2 x while they succeed) and
fills the probe windows goog_cc asks for with padding when no IDR is due:
copies of an acknowledged P-frame fragment in bundles of their own
(`probe_padding_windows` / `probe_padding_bytes`; the client acknowledges and
discards them). A jump of the raw estimate is held, and the estimate ceiling is
held off for a second around padding.

While the sender is not saturated the **published** estimate is rate-limited
to 3 % of itself a second above the highest rate proved in the last 10 s, unless
a probe result lets a rise through (the growth gate, D1: `bwe/growth_gate.rs`,
module doc of `bwe/googcc.rs`); goog_cc's own drift between probes is published
only that fast, because a `0.8 x` stream gives it no feedback that refutes it
(about 1 seed in 10 of the 2 Mbit/s step-up scene grew 8 %/s to 2.5 - 2.9
Mbit/s that way). A rate is proved by what a probe cluster measured (our own
meter, `bwe/probe_meter.rs`, read once per feedback in receive order) or by
being published while saturated (bounded by the ceiling); rises up to a proved
rate (the way back after a cut) are free, and only a feedback earns unprobed
growth credit. A hard hold above the proved rate was tried and slowed the step-up
median from 1.1 s to 5.7 s; the shipped gate's is 2.0 s (why, and the app
probe's shape: `docs/design/h264-transport.md` section 5).
`growth_probe_proofs` / `growth_probe_proved_max_bps` count what the meter
proved.
`growth_held` (feedbacks where the limit bound) /
`growth_free` / `growth_held_max_pct` are on the periodic `bwe periodic
snapshot` line; a zero `growth_held` on a run meant to be limited says the gate
never engaged. A saturated sender is not gated (the estimate ceiling's case).
The same line carries `ctl_clock_regressions`, which must read 0: anything
else means a time handed to goog_cc ran backwards and was raised (#508; a
backwards step there once made the capacity estimate negative and panicked
the session).

The rate moves in place: no reopen, no IDR, no GOP (`RatePolicy::step_in_place`).
`rate_updates`, `rate_applies_up` / `rate_applies_down` count the changes,
`rate_sends` / `rate_sends_10s` the re-sends of the rate buffers, the probe
raise's included (each costs a short dip of 1.00 / 0.56 / 0.87 times the average
frame, T4; a probe window's end dips to about 0.5 for two frames; so the policy
keeps a 250 ms floor between them, a 10 % band for a fall and 15 % for a rise,
and never re-sends inside the band). A jump of the raw estimate is held for 2 s
(`SPIKE_HOLD_IN_PLACE`), and let go early when the estimate
falls below its pre-spike level or under 0.85 of the spike while goog_cc is
loss-limited or has had a standing queue for 400 ms; the give-back is not a cut. Measure a step-up with `sus_use`
(the estimate held over the line for a second *and* the stream sending at
0.8 x the line), not `reached`, which counts a transient spike. Every frame is planned under a
`RateTarget` (`bps`, a P-frame cap of 3 average frames `max_frame_bytes`, an IDR
budget of 0.25 s of the rate with a 32 kB floor `idr_max_bytes`, and the VBV):
`frame_cap_bytes` / `idr_cap_bytes` are the last plan's, `frames_over_cap` and
`max_cap_ratio_pct` observe the (soft) cap and are never a gate. **Probe raise
(always on for acked-reference streams):** while a probe window is open (goog_cc's request or the application's own) the
P frames are planned at `RATE_SHARE x` the window's rate and tagged into the
window, so they carry part of the burst and padding tops up only the shortfall
(on the first frame of the window, sized for what the frames still to come are
expected to carry, and the whole shortfall on the last). `probe_raise_windows`,
`probe_raise_frames`, `probe_raise_bytes` on the `h264 refs` line count it;
`raised_frame_lost` (a verdict named a raised frame), `raised_frames_acked` and
`raised_delivery_us_mean` / `_max` are its cost. It
is on with no switch (no environment variable, no field): at a 600 ms buffer the
step-up uses the headroom on 70/67/71 of 96 timelines against 52/58/55 with
padding alone. The accepted cost is on links that buffer less than a window's
burst (30 and 60 ms), where it loses real frames and does somewhat worse than
padding alone: `sus_use` 26 / 23 of 48 against 30 / 31, about 2 to 4 raised
frames lost per run. Every guard is re-checked on every raised plan (a cut, a
late acknowledgement for 5 to 10 s, a raised frame or a probe pad judged lost
for 10 s, `pads_lost` on `h264 stats`); there is no wait for padding to have
been judged. The browserless harness can mutate it off
(`InjectedH264::no_probe_raise`) as a control. Measurements are in
`docs/design/h264-transport.md` section 10.

Damage-driven encoding is on by default (`GHOSTFRAME_DAMAGE_MODE` is `on`;
`shadow` computes the hints without acting on them, `off` disables the path, and
an unrecognised value warns and means `off`). Unless it is `off` the daemon also
logs a cumulative `damage safety net` line every 5 s (target `ghostframe::server::damage`);
`corrections_unswept` against `dirty_tiles` is the would-have-been miss rate
(design note section 3.4, "As landed (PR 4)").

`h264 stats` also carries `rate_target_bps` and the stall counters.
`h264 stats` names the `backend` (`libva-direct`, `openh264`, `pcm`; the
`h264 refs` line has `backend` too, and the manager's own counters) and, for a backend
with its own reference structure (openh264: the manager runs in observed mode,
reading each access unit's slice header), `idr_backend_fallback`
(an IDR the backend made unasked, or a stream moved down a step), `marks_observed`,
`mark_unrepresentable`, `ltr_recoveries_requested`, `ltr_mark_failed_sent` and
`backend_demotions` (libva-direct at its fault limit, moved to openh264 with
`auto`). A non-zero `idr_backend_fallback` outside a demotion is the library's
own fallback (an unknown recovery frame, scene-change detection left on) and
worth a look. openh264 has no per-frame size cap: a scene change shows as
`frames_over_cap` and `max_cap_ratio_pct` on `h264 stats`, absorbed by the
pacer.

`GHOSTFRAME_H264_BACKEND` is `auto|vaapi|openh264` (any other value warns and
means `auto`): `auto` tries libva-direct,
then openh264, then H.264 is unavailable (above); `vaapi` and `openh264`
try only that one; anything but `auto`/`openh264` never loads libopenh264, which
is the "user can turn it off" condition of Cisco's licence. The library is
loaded at run time and never shipped: `libopenh264.so.8` (2.6.x/2.7.x), `.so.7`
(2.4.x/2.5.x, e.g. Ubuntu 24.04's `libopenh264-7`), then `.so`, or the absolute path in
`GHOSTFRAME_H264_OPENH264_LIB` (optional; a configured path that fails is an
error, not a hint). An unsupported version is refused with one line naming what
was found. Pictures above 1920x1080 or `CAPTURE_FPS` above 30 are refused with one
warning and served by the next choice: libva-direct if it can, else (there is no
next encoder) the tile codec for that picture size. Patent licensing of a distribution-built
library is the operator's decision (`NOTICE`); install the library on the
session machine like any other runtime dependency. Two traps in
`OpenH264Backend::params_for`: screen-content usage silently turns long-term
references off, and scene-change detection makes IDRs nobody asked for; both
are covered by browserless scenes that go red if they are flipped. The
`openh264_*` lib tests and the `openh264_scenes` browserless scenes fail with
an install hint when no library is present (CI installs `libopenh264-7`: 2.4.1,
the 40-byte `SLayerBSInfo` layout; a developer machine on 2.6.x or 2.7.x has
the 56-byte one). `just test-openh264 <path>` runs them against one library (the same
variable, read through `config`; DEVELOPERS.md says how to get the other
layout). `e2e_h264_openh264_motion` forces the backend with the GPU harness and
checks a moving spinner through the browser's WebCodecs decoder; it is local
only (every H.264 e2e is in `ci/skip-list.txt`), so CI never decodes the
observed-mode stream in a browser.
`GHOSTFRAME_LOSS_OVERRIDE=1` turns the off-by-default loss override back on.
Every field and the variable are explained in
[docs/design/h264-transport.md](docs/design/h264-transport.md). Both clients
send the FRAME_ACK datagram (type 0x05; HELLO `CAP_H264`), so `frame_acks_received` should move with
the decoded frames; it is on the separate `h264 client feedback` line, target
`ghostframe_lib::transport::io_bridge`, not on `h264 stats`. A zero there on an
H.264 session means the client did not set `CAP_H264` in HELLO or the acks never
arrived.

FEC v2 adaptive is always on; there is no switch (see "Reading FEC v2" below).
The server groups bundles into blocks
that close at `k_max` symbols, at `t_ms`, on Empty or on an MTU shrink, and
sends REPAIR frames at close. The `fec v2 blocks` line (cumulative, same
cadence) carries `blocks_closed_kmax` / `_time` / `_empty` / `_mtu`,
`repairs_sent`, `repair_bytes`, `block_deferral_timeout` and `block_alarms`;
the deferral timeout and the alarms must read 0. The same line carries `frame_info_dropped` (FRAME_INFOs that fell off
the packer's hold of 4 unsent) and `frame_info_rode_late` (those that rode
after a record had gone out without them): the input echo is spent when the
FRAME_INFO is queued, so a dropped one is a lost latency sample, and large or
probe-tagged frames are over-represented in both. `h264 stats` carries
`verdicts_parked_by_fec`: H.264 loss verdicts on sources of an open block,
which wait for the block's content outcome instead of reaching the manager.
A lost fragment that is then recovered no longer shows as a suspect frame.

At start-up the daemon logs one `CDF 5/3 GPU encode` info line (`encoder=`
`Subgroup` or `Workgroup`, `subgroup_plan=`, `reason=`), after a self-test of
the GPU encode against the CPU encoder; a `CDF 5/3 GPU encode: using the
workgroup variant` warning means the subgroup variant failed that test, and a
`CDF 5/3 GPU encode failed its start-up self-test: refusing to start` error
means neither passed (the daemon does not start). While running, `cdf53 GPU
record refused` (fields `refused`, `first_reason`, `frames_in_a_row`) says the
GPU wrote a record the host's checks rejected; the tile is encoded again from
the frame's pixels, by the CPU encoder (not the shader again, which would
refuse it again). `cdf53 refused records have no pixels to be encoded again
from` means the frame had none (an idle tick) and the baseline was invalidated,
so the next frame repaints the tile. Any of these on a healthy GPU is a shader
or driver bug.

Client-side diagnostics are printed by the browser console. The page's stats
line is produced by the Rust client (`ghostframe-client-wasm/src/app/stats_line.rs`)
from the core and the renderer directly, not from `window` globals, so its
`Δdrain` (events applied to the renderer in the window, per codec, counted from
the core's slim records), `nack_sent` and `cdf53-coverage` fields are live.
The e2e `window.__*` globals are installed only under `?e2e`
(`ghostframe-client-wasm/src/app/debug_hooks.rs`). Under it,
`window.__ghostframeStatsSamples` and `window.__ghostframeStatsFrames` are
live: the server stats samples the core applied, and every server-stream frame
it received; both move only while the stats panel is open.

The browser renderer is Rust (`WebRenderer`, `ghostframe-client-wasm/src/web/`);
the page URL steers it: `?cdf53=cpu` decodes CDF 5/3 on the CPU without trying
the grid (the e2e run that proves the fallback:
`GHOSTFRAME_E2E_URL_QUERY_EXTRA='&cdf53=cpu' cargo test -p ghostframe-e2e --test e2e
e2e_lossless_golden_png -- --exact`). Under `?e2e`,
`window.__ghostframePaintUs()` returns `[count, p50, p99, max]` microseconds of
the painted ticks since the last call. The console line `CDF 5/3 decode on the
GPU (self-test passed ...)` or `... failed; decoding on the CPU` says which path
a session took.

The frame mode follows bandwidth demand against capacity (`capacity_bps`, the
capacity tracker's rate; equal to the estimate before the first feedback):
`mode.decision` reasons `bandwidth_short` (the tile codec's first pass stayed
above 0.70 x capacity for 500 ms) and `bandwidth_fits` (below 0.40 x for 1 s,
with the exit repaint drainable in 1 s). Until the estimate has moved since the
session reset the reason is `estimate_unknown` and the mode holds: the first
session after the daemon starts begins in tiles, every later one begins in H.264
(`fire_session_reset`), and each stays put until the estimate is known. `first_pass_demand_bps` on the same line is the demand it compared.
`GHOSTFRAME_MODE_ENTER_SHARE` and `GHOSTFRAME_MODE_EXIT_SHARE` move the two
shares (values in (0, 1]; the exit must be below the enter, or both are ignored).

The rule, its repaint-drain gate and the headroom guard read **capacity**
(`capacity_bps`, `restart_span` on `mode.decision`; `CapacityTracker`,
`transport/model_controller.rs`), not the raw estimate: a cold idle restart
does not lower it, a fall of the estimate does (unless the growth gate bound),
and persistent congestion makes the next fall count. A restart span closes after
3 s (`RESTART_SPAN_MAX`) if the estimate has not recovered, and capacity drops to
the highest estimate the span saw. Pacing, admission and the
rate target still read the estimate. Entering H.264 also needs live motion: a
frame with first-pass bytes within 150 ms (`GHOSTFRAME_MODE_MOTION_GAP_MS`,
0..=1000). **A call blocked only by the motion rule logs `hysteresis_clamp`,
the same as a demand drop**; read `first_pass_demand_bps` against the line to
tell them apart.

The `H264→TileCodec handoff` line carries `repaint=none|marked|unmarked`
(`io_bridge/exit_repaint.rs`): no repaint when no picture reached the client's
screen. The `h264 refs` line counts `exits_no_repaint`, `exits_marked`,
`exits_unmarked` and `exits_late_marked` (a decode acked after a none/unmarked
exit owes one marked repaint). The handoff queues `InvalidateBaseline(0)`, one
all-dirty frame. Its tiles carry the repaint flag (bit 0 of the TILE record's `flags` byte,
offset 2; `TILE_FLAG_REPAINT` in `ghostframe-protocol/src/record.rs`; the
change that put it there is `WIRE_EPOCH` 3) and the client core holds a marked
CDF 5/3 generation until complete (5 s bound, `repaint_holds`,
`repaint_released_complete`, `repaint_hold_timeouts`, `repaint_hold_superseded`
on the `cdf53-coverage` line).

## Diagnostic probes

Env-gated, off by default:

- `GHOSTFRAME_RTO_PROBE=1` — one line per loss-path retransmission (`retx`, with
  its cause: a verdict or the probe), ledger verdict (`lost_ws`, with its
  rule), acknowledgement, late acknowledgement and resolve miss. The `loss
  path` journal event (same cadence as `cumulative emit`) carries `k_pkt`,
  `reo_wnd_us` / `reo_wnd_raises` (the RACK-style departure-gap window: zero until
  a packet or time verdict was contradicted by a late acknowledgement, then a
  packet verdict also needs the newest acked departure to be that much later,
  or, inside the window, a count of learned depth; the time rule's threshold
  grows by it; back to zero after 16 quiet loss episodes), `reo_learned_packet` /
  `reo_learned_time` (contradicted verdicts it learned from, by rule) and
  `spurious_disp_max` / `spurious_gap_us_max` (how far past a contradicted
  verdict the newest acked departure was, in departures and microseconds),
  `reo_depth` (the in-window count depth, saturating at 64), `reo_judged_depth` /
  `reo_judged_quiet` (packet verdicts judged inside the window by depth, and by
  the stream going quiet), `reo_stall_skips` (late acknowledgements that taught
  nothing: no acknowledgement advanced the reference since the verdict and the
  gap was a time threshold, i.e. a stalled ack path), verdicts by rule, `spurious_*`, `pto_fires` and the retransmission causes.
- `GHOSTFRAME_BLOCKING_PUBLISH=1` — native client: wait for the GPU after every
  export publish, as the ring did before it stopped. The default hands the
  buffer over while the blit is still running (GLES relies on Mesa's implicit
  sync on the shared dmabuf; Vulkan imports an exportable-semaphore fence into
  it). Use it to rule the non-blocking publish in or out when frames look torn.
  `GHOSTFRAME_NO_FENCE_DEVICE=1` (Vulkan) opens the device without
  `VK_KHR_external_semaphore_fd`, which also makes publishes block.
- `GHOSTFRAME_ACK_ORDER_PROBE=1` — every acknowledged `bundle_seq` in arrival
  order, on target `ghostframe::ackorder`, one `ACKORDER` line per ACK batch.
  An entry that resolved reads `bundle_seq[id+id+...]`, the server-internal
  record ids of the records it carried (they are not on the wire); one that did
  not (already resolved, or unknown) is the bare `bundle_seq`. Replaying an RFC 9002
  packet-threshold rule against that order says whether ordering-based loss
  inference is usable on a path.
- `GHOSTFRAME_NO_RTO=1` — **test builds only** (`test` / `test-loss-injection`;
  a release daemon ignores it, the field does not exist there). Disables the
  loss-path and probe-timeout retransmissions only, leaving the
  cache and NACK path intact. Useful for attributing a retransmission to its
  mechanism. Since the client tail sweep needs gap evidence, a lost *final*
  pass of a tile has no client-side repair: with the RTO off it stays
  unrepaired until the 30 s stuck-entry retire.

- `GHOSTFRAME_NO_UPLOAD_SLABS=1` — native client only: do not create the
  upload slabs (`ghostframe-client-gpu/src/upload_pool.rs`), so every decoded
  tile travels as a `Vec` and is staged by the renderer, as before. For A/B
  runs in one binary, and as the escape hatch if a driver mishandles the
  linear texture. With `RUST_LOG=ghostframe=debug` the render thread's `1s
  summary` shows `tile_slab` against `tile_ready` (`tile_ready_nonblack` does
  not scan slab tiles) and an `upload pool` line gives `exhausted` (tiles that
  fell back to a `Vec`), per-slab `(issued, consumed)` and the decode thread's
  time inside the dma-buf sync ioctls.

- `GHOSTFRAME_NO_COMPUTE_EXPORT=1` (client) — copy damage into the export buffer
  with the render-pass blit instead of the compute kernel that writes only the
  damaged tiles (`ghostframe-client-gpu/src/export_copy.rs`). On a tiled GPU the
  blit costs its damage's bounding box, so scattered damage is where the two
  differ. The ring also falls back to the blit by itself when the export cannot
  be bound as a storage image, and per frame when the damage fills most of its
  bounding box; `ExportRing::uses_compute_copy` says which it got at creation.

- `GHOSTFRAME_CDF53_RLE=wg` (server) — encode CDF 5/3 with the workgroup-memory
  RLE variant (`cdf53_encode_wg.spv`) instead of the subgroup one. Unset
  (`auto`), the subgroup variant is used where the device has 32-lane subgroups
  (its own, or pinned with `VK_EXT_subgroup_size_control`) **and** it passes a
  start-up self-test against the CPU encoder; the journal says which one ran
  (`CDF 5/3 GPU encode`, `encoder=`). If neither variant passes, or the device
  has too little workgroup memory, the daemon refuses to start and says so. The
  whole encode (forward, bit-planes, RLE, packing) runs on the GPU; only the
  payload and a 48-byte record per tile come back, and a refused record
  (`cdf53 GPU record refused`, once per doubling of the frame count) is encoded
  again as a new tile by the CPU encoder. Edit `cdf53_encode.comp` or `cdf53_shader_gen.rs`, then
  `just shaders` (CI's `shaders` job fails on a stale `.spv`). The design,
  failure handling and measurements are in
  [docs/design/cdf53-gpu-encode.md](docs/design/cdf53-gpu-encode.md).

- `GHOSTFRAME_CDF53_DECODE=cpu` — native client only: reconstruct CDF 5/3
  tiles on the decode thread's CPU (`Cdf53TileState`), as before the GPU grid.
  Unset (or anything but `cpu`) means the GPU grid
  (`ghostframe-client-gpu/src/pipelines/cdf53_grid.rs`) **if** a start-up
  self-test on the render thread passes (it draws two known tiles and compares
  them to the CPU codec; look for `CDF 5/3 decode on the GPU (self-test
  passed)` or `... self-test failed; decoding on the CPU` in the log). The
  choice is made once per process, before the decode thread starts; in GPU mode
  the decode thread forwards `TileData::Cdf53` passes undecoded and the render
  thread's `Cdf53GridState` schedules them (about 7 ms of GPU per flush, carry
  over to the next flush, at most 1000 tiles per submit). A frame whose plane
  store exceeds the device's storage binding limit (about 8K) falls back to
  CPU decode on the render thread. With `RUST_LOG=ghostframe=debug` the
  render thread logs `cdf53 grid, 1s summary`: `listed`, `deferred` (budget),
  `throttled`, `skipped_no_magnitude`, `skipped_same_k`, `skipped_no_pass0`,
  `dropped_superseded` and `grid_frames`. **The reconstruct shader is fragile on
  panfrost:** when register allocation tips over (`MESA_SHADER_CACHE_DISABLE=true
  MIDGARD_MESA_DEBUG=shaderdb` shows "0 registers" and hundreds of spills) the
  dispatch silently writes nothing, with no error. After any edit to
  `shaders/client/cdf53_reconstruct.wgsl`, run `cargo test -p ghostframe-client-gpu
  --no-default-features --features gles,decode-gstreamer,test-support --release
  --test cdf53_grid` and check the shaderdb line (about 930 instructions, 8
  registers, ~21:57 spills is the shipped build).

Tile XOR parity is gone (`GHOSTFRAME_TILE_FEC`, `TransportConfig::tile_fec` and
`RunOptions::tile_fec` no longer exist). FEC v2 repair (REPAIR frames, R6-d) is
always on, under the adaptive controller. Until loss is shown a bundle is an
unprotected PLAIN one, and loss is then recovered by retransmission only.

### Reading FEC v2 (Reed-Solomon blocks)

**No switch.** The adaptive controller is the only mode (`FecMode::Adaptive`,
`ghostframe-lib/src/config.rs`). The off and fixed `k_max,t_ms,r` modes exist
only for tests and the browserless harness (`RunOptions::fec_off` is the control
arm, `RunOptions::fec_blocks` the fixed one) and are compiled out of the daemon.
The controller starts with no repair live (every bundle PLAIN) until loss is shown.

**Log lines**, all at the `cumulative emit` cadence, cumulative. `fec v2
inbound`: `repair_requests_rx`, `declined_rx`, `recovered_rx`,
`loss_reports_rx`, `repair_status_malformed`, `content_rejected_*`, and the
last LOSS_REPORT as `client_lost_pre_fec` / `client_recovered` /
`client_residual`. `fec v2 blocks` (only with the machinery on): closes by cause
(`blocks_closed_kmax|time|empty|mtu`, `block_k_mean`), `repairs_sent`,
`repair_bytes`, `closed_declined` (`blocks_closed_declined` is the bridge's
copy), `closed_declined_late`, `block_requests_served`, `pto_repair_rows`.
Zero `repairs_sent` is a clean link (or adaptive still Clean),
not a broken probe; zero `repair_requests_rx` means the client never needed a
second round. `fec v2 adapt` (adaptive only): `adapt_state` (`clean` = loss not
shown to reach the 0.1 % floor, r = 0; `engaged`), `adapt_p_hat_ppm` (decayed
loss rate, ppm; congested intervals are skipped, counted in
`adapt_congestion_skips`), `adapt_b_hat_x100` (mean loss-run length x 100),
`adapt_k_max` / `adapt_t_ms` (the span in force), `adapt_r_at_k8` /
`adapt_r_at_k64` (repair rows the sizer gives a block of 8 or 64 sources now),
`adapt_changes` (state and span moves), `adapt_trim_steps` (times the
declined-share trim added 1 to `r`), `adapt_blocks_sized` and `adapt_saturated`
(blocks sized at the cap because the 1e-3 target was unreachable for the
burst; a high share means the link is worse than the cap can fix). The ledger loss gate
(`fec_tx/queue_loss.rs`) adds `adapt_queue_losses` (source-bundle verdicts
sent into a queue at its deepest: the stream's own overflow),
`adapt_local_discards` (datagrams quinn threw away itself after an MTU
black hole; quinn-proto before 0.11.19 had one on the 2 Mbit/s start-up burst,
0.11.19 no longer does, so a clean start-up reads 0 here), `adapt_black_holes`
(those events) and `adapt_losses_excused` (losses a LOSS_REPORT did not charge
to the path; they stay in the estimator's `total`). On a clean 2 Mbit/s start-up
`adapt_queue_losses + adapt_local_discards` equals the report's `lost_pre_fec` and the state
stays `clean`; a `lost_pre_fec` with `adapt_losses_excused` 0 is a gap the gate
did not close. A black hole also moves the departure mirror
(`DepartureTracker::discard_oversized`), so those datagrams are not read as
departures.

**Timing the client derives.** Each SOURCE carries the block's span `T_adv` as
a 3-bit code in byte 0 bits 4-2 (rev 7; the knob's `t_ms` plus the queue allowance,
rounded up to a table entry; code 0 means "nothing advertised", 33 ms). Each
REPAIR carries an RTT hint in byte 0 bits 5-2 (smoothed RTT
rounded up, 0 = unknown, 15 saturates at 512 ms). Both sides compute from
`ghostframe-protocol/src/fec/timing.rs`: the first window is `T_adv` + 10 ms
after the block's first arrival, the REPAIR_REQUEST round is hint + 30 ms (the
no-hint window if unknown), and an H.264 block is declined without a request
when the hinted RTT exceeds 66 ms (the frame is superseded by then).

**Declined.** `Declined` is the client giving up with no request served: `r`
was too small. `DeclinedLate` is a decline after a REPAIR_REQUEST this table
served at least one row for: it measures the request round, so the closed-loop
trim (`DeclinedTrim`: +1 to `r` above 1 % declined of the last 256 closes,
off below 0.5 %) does not count it. `closed_declined` includes both;
`closed_declined_late` is the subset. A genuine `r` shortfall after a served
request lands in `Late` too. The server has no `late_rows` counter: read the served
rows from `block_request_rows_sent`. (The client's `BlockStats::late_rows`,
`ghostframe-client-core/src/fec_rx/blocks.rs`, is a different thing: blocks whose first repair row
arrived after their block was given up.)

**Accounting.** Every repair row (close, REPAIR_REQUEST, PTO, T_lr) is recorded
in the ledger and added to the offered bytes (`offered_repair_B`), or
`payload_fraction` falls to about `1 / (1 + rho)` and the ceiling misreads a
saturated sender as unsaturated. The H.264 encoder is told `RATE_SHARE / (1 +
rho)`, rho being the EWMA of repair over source wire bytes (`Rho`, clamped at
0.5, 0 until blocks have been live for 2 s), so source plus repair stays at
0.8 x the estimate.

**Frame notch** (adaptive ladder, `Notch::Frame`; the others are narrow and
wide, 20 ms at most). One block spans a frame: `T` is the frame interval and
`T_adv` advertises it. Entered when `adapt_b_hat_x100` is above 600 (mean burst
over 6) and the frame, with 20 % repair, no longer fits one 255-symbol block;
left when the burst falls under 4 or the fill is 0.9 or less, to narrow below
1.25 and wide otherwise. One notch change per second at most
(`adapt_notch_changes`; `adapt_frame_entries` counts entries,
`adapt_frame_notch` is the current state). The 6 and 4 are midpoints, not
measured crossings. Zero entries at a low rate is expected: the notch needs
rates where a frame exceeds one block (the gain was measured at 150 Mbit/s and
up).

## Known flakes

- `encoder::h264::vaapi_direct` tests that open a real VA-API device can contend
  under parallel test load. Re-run with `--test-threads=1`.
- Not a flake: `h264_direct_*` (the encode worker on libva-direct) needs a
  working VA-API encoder and fails, never skips, without one; CI skips it by
  name (`ci.yml`). A run with VA-API hidden (`GHOSTFRAME_VAAPI_DEVICE` pointed
  at a missing device) fails it with "the worker could not code the stream"
  and the backend's reason.
- The browserless suite can bail with `.expect("scene ran")` rather than an
  assertion. That is a harness stall, not a protocol failure; it is
  load-dependent. **Capture the failing test name before re-running** — it is
  easy to lose it and then be unable to tell a flake from a regression.

## Testing habits that pay here

This codebase has repeatedly produced tests that pass while proving nothing —
fixtures built from fixed-length buffers that cannot express the failing case,
counters incremented before the code they claim to measure, assertions whose
preconditions were never reached. Before trusting a green test on something
that matters:

- **Break the code and watch the test fail.** If it still passes, it is not
  testing what its name says.
- **Prove the measurement is non-zero.** A probe that never fires, or a loop
  that never executes, reports success indistinguishable from real success.
- Prefer asserting a **property** (bounded, monotonic, terminal) over a magic
  number. A number that only holds for one fixture will hold after a
  regression too.
