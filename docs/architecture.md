# Architecture

This document describes how ghostframe is put together: the crates and
processes, the path a screen takes from the X server to a client's framebuffer,
the two clients, and the life of a session. It names the types and files that
own each step so that you can go from the description to the code. The byte
layouts are in [wire-protocol.md](wire-protocol.md). The codecs, the loss
repair and the congestion control have their own documents ([codecs.md](codecs.md),
[repair.md](repair.md) and [congestion-control.md](congestion-control.md) in this directory); this one only
says where they sit.

Contents:

1. [Components and process model](#1-components-and-process-model)
2. [Data flow](#2-data-flow)
3. [The server pipeline](#3-the-server-pipeline)
4. [Network and access](#4-network-and-access)
5. [The client side](#5-the-client-side)
6. [Session lifecycle](#6-session-lifecycle)
7. [Where to look](#7-where-to-look)

## 1. Components and process model

Ghostframe is a Linux remote desktop. A server captures an X11 session,
encodes it on the GPU, and sends it over WebTransport (QUIC datagrams and
streams) inside a Tailscale tailnet. A browser or a native client decodes it.
The server serves one client at a time.

The server is one process, `ghostframe-server capture`, run as a systemd user
unit by the user whose desktop it captures. It does not start an X server: it
attaches to the session named by `DISPLAY` and exits (code 2, which the unit
does not restart on) if the session can never be captured. The Go code of
tsnet runs inside the same process, linked through a C FFI.

| Crate | Owns |
| --- | --- |
| `ghostframe-protocol` | The wire format: every message layout, `WIRE_EPOCH`, the tile and frame headers, the FEC frame header, the feedback and stats messages. No I/O. |
| `ghostframe-lib` | The server engine (an rlib): GPU frame processor, tile classifier, scheduler, reliable emitter, FEC sender, congestion control, QUIC and WebTransport (sans-IO over `quinn-proto`), the peer access policy, the H.264 encoders. |
| `ghostframe-server` | The binary. Commands `install`, `uninstall`, `login`, `logout`, `capture`. The X11 capture backend (`ShmGetImage`, XDamage, XTest, RandR), the capture loop and the damage safety net. |
| `ghostframe-server-capi` | A C API (`gf_server_*`, header `include/ghostframe.h`) for a compositor that embeds the server and submits its own frames. |
| `ghostframe-tsnet` and `ghostbridge` | The only route to the network. `ghostbridge` is Go (tsnet), `ghostframe-tsnet` the Rust side. Also embeds the browser client (`go:embed`) and serves it. |
| `ghostframe-client-core` | The client's protocol engine, sans-IO: unbundling and FEC receive, tile reassembly, validation, ACK/NACK, H.264 reference gate, stats. |
| `ghostframe-render` | The portable tile renderer (`TileRenderer`): one persistent framebuffer, the Solid, PalRle, RGBA and CDF 5/3 pipelines, paint order, damage. Builds for the host and for `wasm32`. |
| `ghostframe-client-wasm`, `ghostframe-web-client`, `ghostframe-web-ui` | The browser client: Rust compiled to wasm, the page shell that `ci/build-web.sh` fills in, and the stats panel in Leptos. |
| `ghostframe-client-net` | The native client's sans-IO QUIC and WebTransport session around `ClientCore`. |
| `ghostframe-client-gpu`, `ghostframe-client-h264` | The native renderer (a `TileRenderer` plus a dmabuf export ring, upload slabs) and FFmpeg or GStreamer H.264 decode. |
| `ghostframe-client-native` | The native client engine: a net thread, a decode thread and a render thread. No windowing. |
| `ghostframe-client-capi` | A C API over `ghostframe-client-native`, for embedding. |
| `ghostframe-cli` | The `ghostframe` binary: command line, X11 or Wayland window, input. |
| `ghostframe-h264-syntax` | H.264 bit I/O, Annex-B framing and SPS/PPS parsing, shared by the server encoder and the native decoder. |

Test and tooling crates (`ghostframe-e2e`, `ghostframe-bench`,
`ghostframe-test-pattern`) are listed in [../DEVELOPERS.md](../DEVELOPERS.md).

**Licences.** The server side (`ghostframe-lib`, `ghostframe-server`, and
every crate that links them) is AGPL-3.0-or-later. Everything a client links,
or anyone embedding a client, is MIT OR Apache-2.0: the protocol, tsnet,
ghostbridge, the client crates and the scripts. A permissive crate never
depends on an AGPL crate. The reasons, and the rules for a new crate or file,
are in [../AGENTS.md](../AGENTS.md#licensing); `ci/check-licenses.py`
enforces them.

### Threads and tasks in the server

- **The capture loop** (`ghostframe-server/src/commands/capture.rs`) runs on
  the tokio runtime. Each tick it drains XDamage, grabs the screen and
  submits a `FrameSubmission` into a channel of capacity 2
  (`GhostframeServer::new` in `ghostframe-lib/src/server.rs`). While no client
  is connected it parks and disarms XDamage.
- **The `IoBridge` task** (`ghostframe-lib/src/transport/io_bridge.rs`) is one
  tokio task and the heart of the server. Its `select!` reads the packet
  stream from ghostbridge, runs the QUIC state machine, takes submitted
  frames, runs timers and writes datagrams out. All transport state (the
  scheduler, the reliable emitter, the loss ledger, the congestion
  controller, the FEC sender, the session table) lives on it and is touched
  only from it. It stamps time with tokio's clock.
- **The frame worker** (`io_bridge/frame_worker.rs`) is one dedicated OS
  thread that owns the `FrameBackend`: the Vulkan frame processor and the H.264
  encoder. A frame crosses the seam in two steps: `Analyse` (GPU submit and
  fence wait) and then one of `Finish` for H.264, the tile path, or discard.
  The loop classifies between the two steps because the classifier state is
  the loop's. At most one frame is in flight. The worker stamps nothing that
  is protocol-visible. A panic in the worker ends `IoBridge::run`; there is no
  CPU fallback.
- **Two small tasks** run beside the loop: one republishes the certificate
  hash list to ghostbridge as the certificate rotates, and `supervise_io`
  watches the `IoBridge` task and publishes how it ended (`server.rs`).
- **Go goroutines** inside ghostbridge move UDP packets between tsnet and a
  socketpair, and serve HTTPS.

## 2. Data flow

```
 X11 session (DISPLAY)
    |  ShmGetImage (MIT-SHM) or GetImage; XDamage hints; cursor blended in
    v
 ghostframe-server: X11Backend + SafetyNet          (capture loop, 30 fps default)
    |  FrameSubmission { pixels | dmabuf, damage, timestamp }   channel, cap 2
    v
 ghostframe-lib: IoBridge task  <-------------------------------+
    |  Analyse                                                    |
    v                                                             |
 frame worker thread: GpuFrameProcessor (Vulkan compute)          |
    |  per-tile SAD vs last-committed reference -> dirty tiles    |
    |  tile analysis (colours, edges), NV12, palette, PalRle,     |
    |  CDF 5/3 coefficients                                       |
    v                                                             |
 IoBridge: classifier + frame-mode decision (tiles | H.264)      |
    |-- tiles: Solid | PalRle | CDF 5/3 passes -> Scheduler       |
    |-- H.264: NV12 -> encoder (RefManager plans) -> fragments    |
    v                                                             |
 ReliableTileEmitter: wire_seq, retransmit cache, loss path       |
    v                                                             |
 Packer -> bundles -> FEC blocks (SOURCE/REPAIR) or PLAIN         |
    v                                                             |
 quinn-proto (sans-IO) + WebTransport, pacing, goog_cc estimate   |
    v                                                             |
 ghostframe-tsnet / ghostbridge (Go tsnet), framed UDP socketpair |
    v                                                             |
 ===================== tailnet (WireGuard, DERP) ================= |
    v                                                             |
 client transport: browser WebTransport | ghostframe-client-net   |
    v                                                             |
 ClientCore: FecRx unbundle/rebuild -> reassembly -> validate     |
    |   tile payloads | H.264 access units                        |
    |   ACK v4, NACK, LOSS_REPORT, REPAIR_REQUEST, FRAME_ACK, ----+
    |   HELLO, reset, display mode, input   (back to the server)
    v
 TileDecoder / WebCodecs / ffmpeg   ->   ghostframe-render TileRenderer
    v                                    (one persistent framebuffer)
 canvas (WebGPU) | dmabuf export ring (Vulkan or GLES) -> window
```

## 3. The server pipeline

### 3.1 Capture

The only capture backend is X11 (`ghostframe-server/src/capture/x11/`),
behind the `Backend` trait in `capture/mod.rs`. A Wayland session is refused
at start (`WAYLAND_DISPLAY` set).

- **Frames** (`x11/frames.rs`). A full grab of the root window with
  `ShmGetImage` into memfd-backed MIT-SHM segments, falling back to
  `GetImage(root)` when MIT-SHM is absent or a segment cannot be attached.
  The segments are the frame slots (`POOL_SLOTS`, 4): the frame handed to the
  library is that memory, so the grab copies nothing in the server process.
  The cursor is not part of an X image; it is blended in from
  `XFixesGetCursorImage`. A screen wider or taller than 254 tiles (8128 px,
  `MAX_SERVED_DIMENSION`) is refused, because the wire carries tile
  coordinates in one byte.
- **Damage** (`x11/damage.rs`, `capture/mod.rs`). XDamage is armed only while
  a client is connected. A tick first drains the damage, then grabs
  (`damage_then_grab`); the order matters, because a draw that races the grab
  is then at worst reported twice. The damage is `Unknown` (compare
  everything), `None` (nothing changed) or `Tiles`.
- **Damage modes** (`GHOSTFRAME_DAMAGE_MODE`, `config.rs`). `off` grabs and
  compares the whole screen. `shadow` computes hints and judges them against
  the library's full compare, but still grabs everything. `on`, the default,
  grabs only the damaged rows (`x11/bands.rs`; a full grab above
  `FULL_GRAB_ABOVE_PCT`, 50, of the height), the library compares only the
  rows it is told about, and a tick with nothing to show sends no pixels
  (`Content::Unchanged`).
- **The safety net** (`capture/safety_net.rs`). Damage is a claim, not a
  fact. A sweep verifies one of `SWEEP_SLICES` (12) slices of tile rows every
  `SWEEP_EVERY` (5) ticks, so every row is checked within 60 ticks whatever
  the damage says. A tile the library finds changed that neither damage nor
  sweep covered is a suspect, and a confirmed one demotes trust in the hints.
  The library's compare stays the authority: damage only narrows which rows
  are uploaded and compared (`ghostframe-lib/src/frame_damage.rs`).
- **Input and display** (`x11/input.rs`, `x11/display.rs`). Input is injected
  with XTest. Resolution is changed with RandR, as an ordinary unprivileged X
  client, by adding a CVT mode (`x11/cvt.rs`). `GHOSTFRAME_MAX_RESOLUTION`
  lowers the ceiling; the unit that `install` writes sets 1920x1080.

**The server C API** (`ghostframe-server-capi`) lets another process own the
capture. The embedder calls `gf_server_new_with_options` with input and
display callbacks, then submits frames with `gf_server_try_submit_frame`. A
`GfFrame` carries either BGRA `pixels` with a `stride`, or a `dmabuf` (one
linear 32-bit plane that the library imports on its GPU and releases through a
callback), plus an optional array of `GfRect` damage rectangles.
`gf_server_try_submit_unchanged` reports a tick with nothing to show;
`gf_server_wait_for_client` and `gf_server_connected_session_count` let the
embedder idle while nobody watches. Structs grow by appending fields and carry
a `struct_size`. The header is generated by cbindgen and checked in.

### 3.2 The GPU frame processor

`GpuFrameProcessor` (`ghostframe-lib/src/capture/gpu_pipeline/`) runs
Vulkan compute on each frame. It takes the frame as a dma-buf (imported as a
buffer, or read through an mmap if the import fails) or as uploaded pixels. For
each frame it records, in one command buffer, these stages:

1. `tile_sad`: a per-tile sum of absolute differences between the frame and
   the tile's **last-committed reference**, an image the processor keeps. The
   shader advances the reference for exactly the tiles it reports dirty, so
   the reference is what the client was last sent, not the previous frame.
2. `bgra_to_nv12`: the frame as NV12, for the H.264 encoders.
3. `tile_analysis`: per tile, the distinct colour count (1 to 16, or 17 for
   "more than 16") with the colours, and an edge density.
4. Palette and PalRle: `palrle_compact` lists the tiles that fit a palette,
   `palette_fold` and `palette_subset_fold` dedupe palettes within the frame,
   `pal_rle_index` writes the nibble-packed indices.
5. CDF 5/3: `cdf53_compact` lists tiles for the wavelet path and the encode
   shaders produce the pass payloads on the GPU (`cdf53_encode.rs`).

The outputs sit in host-visible memory and are read through a borrowed view
(`GpuFrameProcessor::outputs`); the borrow checker keeps a later frame from
running while the view is alive.

**The compare is exact** (#469). A tile is dirty when its integer SAD exceeds
`DIRTY_ABOVE`, which is 0: any difference in any R, G or B byte. Capture is
exact, so there is no noise to ignore, and a still screen must end bit-exact.
A dirty tile whose SAD is at most `MOTION_SAD` (64) is *faint*: it is sent like
any other and its bytes count as demand, but on its own it is not live motion
for the purpose of entering H.264. A pointer-shadow tail or the last steps of a
fade must not switch the session's codec.

### 3.3 Classification and the frame mode

The classifier (`ghostframe-lib/src/tile/classifier.rs`) makes two decisions.

**Per tile** (`classify_tile`): idle tiles are skipped; a tile with one colour
is Solid; with 16 or fewer colours it is PalRle; anything else is CDF 5/3,
which is lossy-first and refines over later passes until it is lossless. The
change frequency of the tile (an EMA kept by `MetricsTracker`) feeds the
rules. Every rule that would pick H.264 for a single tile is, on a dirty tile,
emitted as CDF 5/3: H.264 is a whole-frame mode, not a per-tile codec. An idle
CDF 5/3 tile is escalated pass by pass (`tile/escalation.rs`, at most
`MAX_ESCALATION_PER_FRAME` tiles per frame) until it reaches pixel-perfect.

**Per frame** (`Classifier::decide_frame_mode`): tiles or H.264.

- The first session of a process starts in the tile codec. Every later session
  starts in H.264 (`fire_session_reset` sets it), so its first picture is one
  IDR rather than a burst of thousands of tile datagrams into a cold
  congestion window.
- Until the bandwidth estimate has moved since the session reset, the mode
  holds (`estimate_unknown`).
- The mode enters H.264 when the tile codec's first-pass demand stays above
  `ENTER_SHARE` (0.70) of the path capacity for 500 ms (`bandwidth_short`)
  and the screen is live (a frame with first-pass bytes within the last
  150 ms, `MOTION_GAP_US`),
  and leaves when it stays below `EXIT_SHARE` (0.40) for 1 s and the repaint
  that leaving costs drains in 1 s (`bandwidth_fits`).
- A headroom guard forces H.264 when the capacity (`capacity_bps` from the
  capacity tracker; it equals the estimate before the first feedback) stays
  below 2 Mbit/s for 500 ms, and releases above 3 Mbit/s for 1 s.
- A suspension report from the client also forces H.264.
- A client that did not set both H.264 HELLO bits is never moved to H.264. The
  H.264 stall rules can pull a session back to tiles.

[codecs.md](codecs.md) has the codec detail and [congestion-control.md](congestion-control.md) the capacity
estimate.

### 3.4 Encoding

**Tile path.** For each dirty tile the loop allocates a persistent palette for
a PalRle tile (a 256-slot table, `PaletteTable`, whose entries the client
caches), builds the payload, and enqueues a `TileWork` in the `Scheduler`
(`transport/scheduler.rs`). Enqueueing bumps the tile's 4-bit **generation**,
which supersedes any unfinished work for that tile. Each CDF 5/3 pass is one
`TileWork` item; a tile pass is always exactly one datagram.

**H.264 path.** The NV12 image goes to an `H264Backend`
(`ghostframe-lib/src/encoder/h264/`): libva-direct (VA-API), then OpenH264
(loaded at run time) if VA-API cannot serve the stream
(`GHOSTFRAME_H264_BACKEND`, `auto` by default). When no backend can, H.264 is
unavailable and the session stays on tiles. Every H.264 session is an
acked-reference session: the `RefManager` (`encoder/h264/refs.rs`, driven by
`io_bridge/h264_refs.rs`) plans each frame and recovers from loss from an
acknowledged anchor instead of sending an IDR. `fragment_frame_ref` cuts an
access unit into fragments. `docs/design/h264-transport.md` is the detail.

### 3.5 Scheduler, emitter, bundles

- **Scheduler.** A round-robin queue of tile work with generations and
  per-pass state. It decides what is emitted next within the pacing budget.
- **Reliable emitter** (`transport/reliable_emitter/`). Allocates a `wire_seq`
  to every record, stamps the emit time, keeps what it sent in a retransmit
  cache until acknowledged, and serves retransmissions: client NACKs, the
  loss path's verdicts and a probe timeout. H.264 fragments and probe padding
  go through it too (`Content::{Tile, H264Frag, Pad}`).
- **Packer and bundles** (`transport/fec_tx/packer.rs`,
  `io_bridge/bundle_tx.rs`). Every datagram that leaves is one *bundle*: a
  frame that holds one or more length-prefixed records. A bundle is `PLAIN`
  (unprotected) or a `SOURCE` of a Reed-Solomon block that later gets
  `REPAIR` frames. The transmission ledger is keyed by bundle.
  Until loss has been shown the adaptive controller keeps every bundle PLAIN.
  See [repair.md](repair.md).
- **Ledger and loss path.** Each bundle is a ledger transmission that the
  client's ACK v4 resolves; verdicts (by packet, by time, by probe timeout)
  drive retransmission and feed the congestion controller.

### 3.6 Transport inside the process

`QuicServer` (`transport/quic.rs`) and `WebTransportServer`
(`transport/webtransport.rs`) are sans-IO layers over `quinn-proto`: they own
no socket. `IoBridge` hands them packets read from ghostbridge and writes
what they transmit. The WebTransport layer implements the HTTP/3 SETTINGS and
CONNECT handshake and the RFC 9297 datagram framing (a quarter-stream-id
varint in front of each datagram), and routes client-opened bidirectional
streams: a stream whose first byte is the repair-status tag goes to the
repair-status reader, every other one to the feedback parser. The QUIC
certificate is self-signed and rotated in process; clients pin its SHA-256 hash.

## 4. Network and access

**The server never binds a kernel socket.** The tsnet node lives in Go
(`ghostbridge`). `ghostframe-tsnet` asks it to listen on UDP and gets back a
socketpair fd, which `IoBridge` wraps in a tokio `UnixStream`. Every packet
crosses it in a frame of `[total_len u32 BE][payload_len u32 BE][payload]
[port u16 BE][host, NUL-terminated]` (`ghostbridge/packetframe.go`;
`encode_frame` and `parse_frame_rest` on the Rust side). The native client dials
through the same bridge, so a client cannot leave the tailnet either.

**The web client is embedded in the daemon.** `ghostbridge/web_dist.go` does
`//go:embed all:dist`, so the browser bundle is part of the `ghostframe-server`
binary. ghostbridge serves it on the tailnet name over HTTPS (`:443`, tsnet's
certificates) and answers `:80` with a redirect, except `/config.json`, which
`:80` serves directly (the native client fetches it there,
`ghostframe-client-native/src/bootstrap.rs`). `/config.json` returns the
SHA-256 hashes of the WebTransport certificates (`certHash`, `certHashes`)
that a client pins. A build with `-tags noweb` (every client crate) has no SPA,
and a server built that way refuses to bind the web listeners.
`cargo build -p ghostframe-server` does not rebuild the bundle; use
`just build-release` (see [../AGENTS.md](../AGENTS.md)).

**Login is interactive only** (#507). A node joins the tailnet with
`ghostframe-server login`, which prints a sign-in URL. `TS_AUTHKEY`,
`TS_AUTH_KEY` and `TS_CLIENT_SECRET` are refused at start (`config.rs`,
`FORBIDDEN_AUTH_ENV`), and ghostbridge clears them from the environment before
it builds the node.

**Access policy** (`transport/peer_auth.rs`, one rule for both listeners).
Being on the tailnet is not enough. The peer is identified by its tailnet IP
with tsnet WhoIs. A peer that cannot be identified is refused. A tagged peer is
admitted only if one of its tags is in `GHOSTFRAME_ALLOWED_USERS`; its owning
user is not consulted. An untagged peer is admitted if its owner is this node's
owner (by numeric user ID) or its login name is listed. A tagged node has no
owner and admits only listed peers. The QUIC listener decides on a new peer's
Initial packet; the web server asks the same `AccessPolicy` through a callback
that Rust installs into ghostbridge before the web listeners bind. Decisions
are cached briefly (30 s for an allow, 5 s for a refusal). A connected peer is
re-checked every `GHOSTFRAME_ACCESS_RECHECK_SECS` (60 by default) and closed
with code 0x6704 if it no longer passes.

**Origin check** (`transport/origin.rs`). A page on any tailnet machine could
otherwise open a WebTransport session with its user's identity. The CONNECT
is refused with 403 unless it carries no `Origin` (a native client), the origin
of this node's own HTTPS name, or an entry of `GHOSTFRAME_WEB_ORIGINS`.

## 5. The client side

### 5.1 `ClientCore`

`ClientCore` (`ghostframe-client-core/src/lib.rs`) is sans-IO and has no clock
of its own: the caller passes `now_us`. The caller feeds it datagrams
(`handle_datagram`) and bytes from the server's stream (`handle_server_stream`),
asks it for what to send (`poll_transmit`), and runs its timers
(`poll_timeout`, `on_timeout`). It returns `Event`s and `PollOutput`s
(datagram, feedback-stream bytes, or repair-status-stream bytes).

- **Unbundling and FEC receive** (`fec_rx/`). `FecRx` parses each datagram as a
  SOURCE, REPAIR or PLAIN frame, tracks Reed-Solomon blocks, rebuilds a lost
  bundle from repair symbols, sends an ACK v4 per bundle, a LOSS_REPORT
  and, for a block it cannot finish, a REPAIR_REQUEST or a DECLINED record.
- **Reassembly** (`reassembly.rs`). Each record is a tile datagram (bit 31 of
  its first word set) or an H.264 frame fragment. A tile is validated before
  anything is sized from it: one fragment, inside the grid, a plausible
  generation and pass. A record the client refuses is reported to the server as
  CONTENT_REJECTED: the server then re-encodes the tile fresh, makes an H.264 P
  fragment's frame suspect, or starts a new epoch for an IDR fragment. The sentinel
  control tiles (frame dimensions, eviction) are handled inline.
- **Tile state.** CDF 5/3 coverage per tile, the palette shadow (which palettes
  the client holds), generation handling, and the repaint hold that waits for
  a whole repainted generation before showing it.
- **Feedback.** `nack_batcher` and the tail sweep ask for missing CDF 5/3
  passes; `decode_error_batcher` reports tiles that failed to decode. The
  client sends nothing periodic on the feedback stream: the server judges path
  suspension from ACK arrivals.
- **H.264.** `frame_assembly` reassembles access units. `H264Gate` decides
  which completed frames reach the decoder from the reference each carries, and
  `FrameAckWindow` builds the FRAME_ACK. Both clients send it (the web client
  always sets the acked-reference HELLO bit; `ghostframe-client-net` sets it
  whenever it supports H.264). A refused or failed frame leads to a
  reset request.
- **Stats.** `ClientStats` merges the client's counters with the server's stats
  stream for the stats panel.
- **Pixel decode.** `TileDecoder` decodes a tile payload to pixels on the CPU.
  The core can deliver payloads undecoded (`TileDelivery::Payload`, and
  `cdf53_wire` for CDF 5/3) so that a renderer decodes on the GPU.

### 5.2 `TileRenderer`

`ghostframe-render` holds the code both clients share. `TileRenderer`
(`tile_renderer.rs`) applies tile events to **one persistent framebuffer**
(`Framebuffer`, `Rgba8Unorm`, patched in place, never exported itself). It
only records events as they arrive; `flush` runs the render and compute passes
once per frame, in one submit. A paint-order ledger puts tiles and H.264
pictures in the order the core produced them. The device and queue are passed
on every call, so the web and native clients own them differently. The crate
has no threads and no `std::time::Instant`, so that it builds for `wasm32`.

CDF 5/3 is reconstructed on the GPU by a grid pipeline
(`pipelines/cdf53_grid.rs`, shader `shaders/client/cdf53_reconstruct.wgsl`)
after a start-up self-test that draws two known tiles and compares them with
the CPU codec. If the self-test fails the client reconstructs on the CPU.
`?cdf53=cpu` in the page URL, and `GHOSTFRAME_CDF53_DECODE=cpu` in the native
client, force the CPU path.

### 5.3 The browser client

`ghostframe-client-wasm` exports one function, `startClient`
(`app/client.rs`). The page loads `/config.json`, pins the certificate hashes
and opens the browser's own `WebTransport` to `https://<host>/?gf_epoch=<N>`
(`app/bootstrap.rs`). Datagrams and streams then go through `ClientCore`.
`WebRenderer` (`web/renderer.rs`) owns the wgpu device on the WebGPU backend, a
`TileRenderer` and the present blit, and paints in the animation-frame
callback only when something changed. H.264 access units go to the browser's
WebCodecs `VideoDecoder` (`app/webcodecs.rs`); each decoded `VideoFrame` is
drawn onto the framebuffer through an external texture, with no copy through
wasm memory (`web/h264.rs`). A browser that cannot create that pipeline
(Firefox) sends the H.264 HELLO bit clear and is served tiles only. The wasm
bundle has a size gate, 880 KiB (`ci/check-wasm-size.sh`).

### 5.4 The native client

`ghostframe-client-native` runs three threads so that a stall in one cannot
delay another's deadlines:

- the **net thread** owns `ClientNet` (`ghostframe-client-net`: a sans-IO
  `quinn-proto` client and WebTransport handshake around `ClientCore`) and
  every ACK and NACK timer. Its only fd is the one `dial_udp` returns;
- the **decode thread** decodes tile payloads (CDF 5/3 is the heaviest CPU work
  in the client);
- the **render thread** owns the GPU context and `ghostframe-client-gpu`'s
  `Renderer`, which wraps a `TileRenderer` and adds the **export ring**: a
  small set of exported dma-bufs, filled from the private framebuffer and
  published to the host. By default a compute kernel
  (`ghostframe-client-gpu/src/export_copy.rs`) copies the tiles changed since
  that buffer was last written. A render-pass blit is the fallback: when the
  export cannot be bound as a storage image, per frame when damage fills most
  of its bounding box, or with `GHOSTFRAME_NO_COMPUTE_EXPORT`. H.264 comes from
  `ghostframe-client-h264` (VA-API through FFmpeg, or GStreamer).

  It flushes and publishes at most once per refresh
  (`ghostframe-client-native/src/frame_clock.rs`). A host that reports when
  its frames reach the screen (`gf_client_presentation_feedback`; the CLI
  feeds it from `wp_presentation` on Wayland and from Present's
  `CompleteNotify` on X11, the refresh measured over many vblanks) latches that to the
  display: one flush half a refresh before each predicted presentation, so a
  change that arrives as a burst of datagrams lands in one picture. Without
  reports the clock paces itself and the first change after a quiet spell is
  drawn at once.

The client fetches `/config.json` to pin the server certificate
(`bootstrap.rs`) and sends no `Origin`. `ghostframe-client-capi` wraps all of
this in a C ABI (`gf_client_*`, `struct_size` on the config, event and frame structs, no panic crosses
the boundary) for a compositor that embeds the client.
`ghostframe-cli` is a ready-made host with a window and input.

## 6. Session lifecycle

1. **Join.** `ghostframe-server login` joins the tailnet; the server starts
   with a state directory that holds a completed join.
2. **Connect.** The client opens a QUIC connection to the server's tailnet
   address on `:443`. The server checks the peer against the access policy, then
   completes HTTP/3 SETTINGS and the WebTransport CONNECT. The CONNECT URL
   carries `gf_epoch=<WIRE_EPOCH>`. The server answers 403 for an `Origin` it
   does not serve and 400 for a missing or different epoch, so that a stale
   cached bundle or an old client is refused with a log line instead of
   producing a NACK storm (`WebTransportServer::connect_refusal`).
3. **HELLO.** The client opens the feedback stream and sends HELLO
   (`[0x03][caps]`) and, if it has display information, DISPLAY_INFO. The
   capability bits say whether it can decode PalRle `indices_raw` payloads,
   H.264, and the H.264 acked-reference feedback. A connection that has not sent
   HELLO within 20 s is closed (code 0x6702); until then the server drops every
   other feedback message and every datagram from it. A client that has H.264
   but not the acked-reference bit is served tiles.
4. **Live session.** HELLO makes a connection the live session. The first
   session of a process starts clean. Any later one runs a **session reset**:
   a new session epoch (so a frame a worker is still on is discarded), a reset
   of the dirty tracker, metrics, classifier, scheduler, palette table, FEC
   adaptation and bandwidth capacity; the frame mode set to H.264 so that the
   first frame is an IDR; 20 frames of all-tiles-dirty (the baseline is
   invalidated) so that tiles dropped in slow start come back; and the frame
   dimensions re-sent for the next 10 frames.
5. **One client at a time.** A second HELLO from another connection **displaces**
   the first: the incumbent gets a best-effort eviction notice (a sentinel tile
   datagram, `0xFE, 0xFE`, sent three times) and its connection is closed with
   code 0x6701 after a 1 s grace. Rate limits stop a loop of displacements:
   one takeover per second (close code 0x6703), and a burst of four session
   starts refilling one per two seconds (close code 0x6705). A connection that
   never sends HELLO cannot displace anyone.
6. **Display negotiation.** The client sends DISPLAY_INFO (maximum size, scale
   in thousandths, advisory millimetres) and DISPLAY_MODE (width, height). The
   server keeps the *last* DISPLAY_MODE for 250 ms (a window drag collapses to
   one change), clamps it to the controller's ceiling and the 254-tile limit,
   aligns the width down to a multiple of 8, applies a floor of 320x240, and
   calls `DisplayController::set_output` with the size and the scale together.
   For X that is RandR. The result reaches the client as a frame-dimensions
   sentinel datagram, never as a reply to the request: the client resizes its
   framebuffer when that arrives.
7. **Streaming.** Frames flow as in section 2. The client sends feedback on the
   stream and acknowledgements as datagrams. Input events travel on the feedback
   stream; the server releases every key and button an injector still holds
   when the session ends. A client may subscribe to the server's stats stream.
8. **Reset on request.** A client whose H.264 decoder fails, or whose reference
   gate finds no usable reference, sends RESET_REQUEST. The server answers with
   a new plan epoch that begins with an IDR, at most once every 2 s. A reset
   with reason `NoDecoder` gets no IDR, which cannot help a client with nothing
   to decode it: H.264 is turned off for the session until the next HELLO
   (`handle_reset_request`).
9. **End.** A closed connection, an access re-check that fails, or a takeover
   ends the session. When no connection is up the capture loop parks and XDamage
   is disarmed.

## 7. Where to look

| Subsystem | Files |
| --- | --- |
| Server commands, capture loop | `ghostframe-server/src/main.rs`, `commands/capture.rs`, `commands/install.rs`, `commands/login.rs`, `config.rs` |
| X11 capture, damage, input, RandR | `ghostframe-server/src/capture/x11/{frames,damage,bands,input,display,cvt}.rs`, `capture/safety_net.rs`, `capture/mod.rs` |
| Library entry, frame submission | `ghostframe-lib/src/server.rs`, `frame_damage.rs`, `frame_pool.rs`, `lib.rs` |
| Server C API | `ghostframe-server-capi/src/lib.rs`, `include/ghostframe.h` |
| GPU frame processor | `ghostframe-lib/src/capture/gpu_pipeline/{mod,frame,setup,cdf53_encode}.rs`, `capture/shaders/*.comp` |
| Classifier, frame mode | `ghostframe-lib/src/tile/{classifier,first_pass,metrics_tracker,escalation}.rs` |
| IoBridge and its parts | `ghostframe-lib/src/transport/io_bridge.rs`, `io_bridge/{frame,frame_worker,frame_backend,emit,session,ack_dispatch,repair_status,display_mode,bundle_tx,block_tx,pacing}.rs` |
| Scheduler, emitter | `ghostframe-lib/src/transport/scheduler.rs`, `reliable_emitter/` |
| FEC sender | `ghostframe-lib/src/transport/fec_tx/` |
| Congestion control, ledger | `ghostframe-lib/src/transport/{bwe,transmission_ledger,loss_path,model_controller}*`, `io_bridge/{bwe_glue,model_glue}.rs` |
| QUIC, WebTransport | `ghostframe-lib/src/transport/{quic,webtransport,origin}.rs` |
| Access policy | `ghostframe-lib/src/transport/peer_auth.rs`, `config.rs` (`AccessConfig`) |
| H.264 encoder | `ghostframe-lib/src/encoder/h264/`, `io_bridge/{h264_tx,h264_refs,h264_rate}.rs` |
| tsnet, web server | `ghostbridge/*.go`, `ghostframe-tsnet/src/` |
| Wire format | `ghostframe-protocol/src/` (see [wire-protocol.md](wire-protocol.md)) |
| Client protocol engine | `ghostframe-client-core/src/{lib,reassembly,frame_assembly,h264_gate,nack_batcher,tile_decoder}.rs`, `fec_rx/` |
| Renderer | `ghostframe-render/src/`, `shaders/client/` |
| Browser client | `ghostframe-client-wasm/src/{app,web}/`, `ghostframe-web-client/`, `ghostframe-web-ui/` |
| Native client | `ghostframe-client-net/`, `ghostframe-client-native/`, `ghostframe-client-gpu/`, `ghostframe-client-h264/`, `ghostframe-client-capi/`, `ghostframe-cli/` |
| Design notes | [design/h264-transport.md](design/h264-transport.md), [specs/damage-driven-encoding-design.md](specs/damage-driven-encoding-design.md), [specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md) |
