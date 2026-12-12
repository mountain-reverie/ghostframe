# Codecs and frame modes

This document describes how Ghostframe turns a captured screen into bytes
and back: the 32x32 tile model, the per-tile classifier, the three tile
codecs (Solid, PalRle, CDF 5/3), the full-frame H.264 mode, the rule that
chooses between tiles and H.264 for each frame, and what makes a still
screen end bit-exact. It names code by file and by constant or function,
not by line. When a number here disagrees with the code, the code is right.

The wire layout of the datagrams that carry these payloads is in
[wire-protocol.md](wire-protocol.md). Loss recovery (ACK, NACK,
retransmission, FEC) is in [repair.md](repair.md). The bandwidth estimate
that the frame-mode rule reads is in
[congestion-control.md](congestion-control.md). The overall system is in
[architecture.md](architecture.md). The H.264 transport has its own note,
[design/h264-transport.md](design/h264-transport.md); this document
summarises it and does not repeat it.

Contents:

1. [The tile model](#1-the-tile-model)
2. [Per-tile classification](#2-per-tile-classification)
3. [Solid](#3-solid)
4. [PalRle](#4-palrle)
5. [CDF 5/3 progressive refinement](#5-cdf-53-progressive-refinement)
6. [H.264](#6-h264)
7. [The frame-mode decision](#7-the-frame-mode-decision)
8. [The lossless guarantee](#8-the-lossless-guarantee)

## 1. The tile model

### 1.1 Grid

| Item | Value | Where |
|---|---|---|
| Tile size | 32 x 32 pixels | `TILE_SIZE`, `ghostframe-protocol/src/tile.rs` |
| Pixel | 4 bytes, BGRA | `BPP` |
| Tile | 4096 bytes | `TILE_BYTES` |
| Grid | `ceil(width/32)` columns, `ceil(height/32)` rows | `TileGrid::try_new`, `ghostframe-lib/src/tile/mod.rs` |
| Widest picture served | 8128 px | `MAX_SERVED_DIMENSION` (a capture and display-mode limit, not a wire limit) |
| Widest picture the client accepts | 8192 px | `MAX_FRAME_DIMENSION`, `ghostframe-client-core` |
| Most tiles per frame | 16384 | `MAX_FRAME_TILES`, `ghostframe-lib/src/capture/gpu_pipeline/mod.rs` |

The wire carries a tile's column and row as u16 each, so it puts no limit on
the grid; the limits are the two picture sizes above. `MAX_FRAME_TILES` sizes the GPU
buffers: one 4K screen is 8160 tiles and two side by side 16320.

An edge tile covers fewer than 32 x 32 pixels when the picture size is not a
multiple of 32. Pixels outside the picture take no part in the compare or in
the colour analysis (`inside` in `tile_sad.comp`, `in_bounds` in
`tile_analysis.comp`). The CPU helper `TileGrid::extract_tile` zero-pads.

### 1.2 What the GPU computes each frame

One frame runs these compute stages in one command buffer
(`GpuFrameProcessor::process_frame`, `capture/gpu_pipeline/frame.rs`; shaders
in `ghostframe-lib/src/capture/shaders/`):

| Stage | Shader | Output |
|---|---|---|
| SAD against the per-tile reference | `tile_sad.comp` | one `u32` per tile |
| Full-frame NV12 conversion | `bgra_to_nv12.comp` | the H.264 encoder's input |
| Colour analysis | `tile_analysis.comp` | per tile: distinct-colour count (capped at 17), the colours, edge density |
| PalRle compact list | `palrle_compact.comp`, `palrle_indirect_args.comp` | dirty tiles with 1 to 16 colours; the second shader turns the count into indirect dispatch arguments |
| Frame palette set | `palette_fold.comp`, `palette_subset_fold_init.comp`, `palette_subset_fold.comp` | palette per tile, deduplicated |
| PalRle index | `pal_rle_index.comp` | 512 bytes of packed 4-bit indices per tile |
| CDF 5/3 compact list | `cdf53_compact.comp` | dirty tiles with more than 16 colours |
| CDF 5/3 encode | `cdf53_encode.comp` | the wire payload of every pass |

The NV12 conversion runs on every frame, whatever the frame mode, and so does
the CDF 5/3 dirty-list dispatch. Section 5.3 describes the encode.

### 1.3 Dirty detection

A tile is dirty when any R, G or B byte differs from its reference. The
comparison is exact:

- `tile_sad.comp` sums `|current - reference|` over the three colour channels
  of all 1024 pixels as 8-bit integers. Alpha is ignored. The sum is zero
  exactly when every colour byte is equal.
- The host pushes `DIRTY_ABOVE` (`capture/gpu_pipeline/mod.rs`) as the
  threshold. It is `0`, so any difference makes the tile dirty. The gate was
  64 on a score that also rounded one-level changes to zero, so a slow fade
  could stay under it for ever; the exact compare removed that (#469).
- The reference is the per-tile last-committed copy of the picture
  (`prev_image`), not the previous frame. The same dispatch that finds a tile
  dirty copies that tile from the current frame into the reference, before
  the frame mode is decided. Write
  cost is proportional to the dirty tiles. A tile that did not change keeps
  its reference, so changes cannot drift below the threshold.
- A frame with no reference (the first frame, a resize, or after
  `Control::InvalidateBaseline(n)`) reports every tile dirty. The first
  session after the daemon starts is all-dirty on its first frame only
  because no baseline exists yet. Every later session runs
  `fire_session_reset` (`io_bridge/session.rs`), which asks for the next 20
  frames to be fully dirty (`InvalidateBaseline(20)`) so the repaint is spread
  over the QUIC slow start. Leaving H.264 asks for one (section 7.5).

The exact compare is the root of the lossless guarantee (section 8). In tile
mode the reference equals the last content committed for sending. In H.264
mode it equals the content given to the encoder, which the client shows only
lossily; the exit repaint (section 7.5) closes that gap.

### 1.4 Faint tiles

A dirty tile whose SAD is at most `MOTION_SAD` (64, `capture/gpu_pipeline/mod.rs`)
is faint. 64 summed levels is a handful of pixels: about 21 pixels one level
off in all of R, G and B, or one pixel off by 64. One level of one channel
over the whole tile is 1024 and is not faint.
`GpuFrameProcessor::read_back_dirty_tiles` returns the dirty list and a
parallel `dirty_faint` mask. A first or reset frame is never faint.

A faint tile is sent in full like any other. What the flag changes is only
how the frame-mode rule counts it:

| Question | Faint tile counts? |
|---|---|
| Is the tile sent, and is it exact? | Yes, in full |
| Do its first-pass bytes count as demand? | Yes |
| Does it end idleness for the headroom guard? | Yes (a tile went out) |
| Is it live motion for entering H.264 (`last_motion_us`)? | Only if the demand window itself exceeds the enter share |

The reason: a pointer-shadow tail or the last steps of a fade must not switch
the session's codec. `Classifier::decide_inner_faint` has the logic; section
7.3 states it.

### 1.5 Damage hints narrow the compare

With `GHOSTFRAME_DAMAGE_MODE=on` (the default; `DamageMode` in
`ghostframe-server/src/config.rs`; `off` and `shadow` also exist) the X11
capture tells the library which tile rows may have changed, so unchanged rows
are neither copied nor compared. The comparison stays the authority: damage
only narrows which rows are uploaded and compared.

- `FrameDamage::Tiles { hint, verify }` (`ghostframe-lib/src/frame_damage.rs`)
  names the tiles the producer believes changed (`hint`, including the
  cursor's old and new tiles) and the tiles it refreshed to check its belief
  (`verify`, the sweep slice). Every tile in a tile row that holds either is
  a candidate, so a changed tile nobody hinted is still found when it shares
  a row with one that was. A tile in no such row reads SAD zero for that tick.
- The grab copies only damaged row bands (`capture/x11/bands.rs`): bands
  within `MERGE_GAP_TILE_ROWS` (2) tile rows are merged, at most `MAX_BANDS`
  (16) per tick, and one full grab replaces the bands above
  `FULL_GRAB_ABOVE_PCT` (50) percent of the rows. The library merges damaged
  runs to at most `MAX_DISPATCH_RUNS` (16) dispatches per stage
  (`gpu_pipeline/frame.rs`); a merge only adds rows to compare.
- A safety net (`ghostframe-server/src/capture/safety_net.rs`) distrusts
  damage reports. A sweep slice of 1/12 of the tile rows is verified every 5
  ticks (`SWEEP_SLICES`, `SWEEP_EVERY`), so a full sweep takes 60 ticks, 2 s
  at the default 30 fps (`DEFAULT_CAPTURE_FPS`). A correction the sweep finds
  makes capture full-cost for `DISTRUST_SECS` (10).
- A tick the producer knows is unchanged (`Content::Unchanged`) uploads and
  compares nothing. It still drives the refinement, PixelPerfect and
  escalation state machines.

`specs/damage-driven-encoding-design.md` is the design note. It predates the
exact compare and the default-on mode; read its "threshold" as `DIRTY_ABOVE`
and its "not implemented" status as shipped.

### 1.6 Generations and passes

Every tile payload on the wire carries a generation and a pass
(the TILE record, `ghostframe-protocol/src/record.rs`; the layout is in
[wire-protocol.md](wire-protocol.md)): the generation is a u16, the pass a u8
byte whose valid values are 0 to 15 (`MAX_TILE_PASS`). A record naming a pass of
16 to 255 is `BadPass`: the client drops it, counts it as malformed and answers
CONTENT_REJECTED, and no pass is applied.

- The **generation** names one version of a tile's content. The server bumps
  it each time it sends a tile (`Scheduler::bump_generation_collecting`, `transport/scheduler.rs`; the
  u16 counter wraps modulo 65536 and is compared with serial arithmetic). The bump supersedes
  queued and in-flight work for the tile, and clears the tile's ACK state.
- The **pass** orders the records of one generation. Solid and PalRle send
  pass 0 only. CDF 5/3 sends passes 0 to 13.
- A tile is one record per pass (`MAX_TILE_PAYLOAD`,
  `ghostframe-protocol/src/protocol.rs`: the larger of a CDF 5/3 pass, 776
  bytes, and a worst-case bundled PalRle tile, 1091 bytes). A record is never
  split across datagrams.
- The client orders arrivals by the 32-bit `frame_seq` label of the record
  and uses the generation only as a tie-break for equal labels
  (`classify_arrival`, `ghostframe-client-core/src/cdf53_coverage.rs`).
  Content the tile already superseded is ignored.
- The value of the codec field of a tile record (byte 1; `Codec`,
  `protocol.rs`):

| Value | Codec | Used for |
|---|---|---|
| 0 | invalid | never sent; an all-zero buffer is not a tile |
| 1 | `H264` | defined but never sent in a TILE record: H.264 travels as H264_FRAGMENT records (kind 0x02, their own header) |
| 2 | `PalRle` | tiles of 2 to 16 colours |
| 3 | `Solid` | tiles of one colour |
| 4 | unassigned | decodes as `UnknownCodec` |
| 5 | `Cdf53` | everything else, lossless once all passes land |

Bit 0 of the tile record's `flags` byte (`repaint`) marks a tile of the repaint
that follows an H.264 stretch (section 7.5). There is no `lz4` bit.

## 2. Per-tile classification

`classify_tile` (`ghostframe-lib/src/tile/classifier.rs`) maps one tile's
metrics and its previous codec state to the next codec state. It is a pure
function. `classify_dirty_tiles` (`transport/io_bridge/frame.rs`) calls it
for the dirty tiles of each frame and stores the result as the tile's new
`codec_state`.

### 2.1 Metrics

`TileMetrics` (`tile/mod.rs`), one per tile, kept in `MetricsTracker`
(`tile/metrics_tracker.rs`):

| Field | Meaning | Source |
|---|---|---|
| `change_freq_hz` | EMA of how often the tile is dirty | `MetricsTracker::record_frame`: `freq = freq * 0.9 + (dirty ? 60 : 0) * 0.1` |
| `idle_frames` | consecutive frames the tile was not dirty | `record_frame`: 0 when dirty, else +1 |
| `unique_colors` | distinct BGRA values in the tile, alpha included; 1 to 16 exact, 17 means more | `tile_analysis.comp`, copied by `apply_gpu_metrics` |
| `edge_density` | share of pixels whose summed-RGB gradient exceeds `EDGE_GRAD_THRESHOLD` (48) | `tile_analysis.comp`; no rule reads it |
| `change_magnitude` | SAD of the last change, 0 to 1 | declared; see below |
| `codec_state` | last decision, the input to hysteresis | the classifier |
| `already_escalated_this_gen` | the tile was escalated in its current generation | escalation commit, cleared on a new generation |

`unique_colors` starts at the sentinel `UNIQUE_COLORS_UNKNOWN` (`u16::MAX`).
Rules that read the colour count skip when it is unknown. The analysis hashes
into 32 slots and stops counting at 17.

`record_frame` runs for every tile every frame. The EMA reaches about 57.5 Hz
after 30 consecutive dirty frames and falls below 5 Hz in 30 clean ones.
The 60 in the EMA is a constant of the formula, not a measured frame rate.

### 2.2 Codec states

`CodecState` (`tile/mod.rs`): `Skip`, `H264 { frames_in_h264 }`,
`PalRle { palette_id }`, `Solid`, `Cdf53 { passes_sent, present_passes }`,
`PixelPerfect`.

- `PalRle { palette_id: 0 }` from the classifier is a feasibility
  placeholder. `IoBridge::allocate_palettes` overwrites it with the real
  persistent slot, or downgrades the tile when allocation fails.
- `Cdf53 { present_passes: 0x3FFF }` from the classifier is a placeholder for
  "all 14 passes". The encode step replaces it with the bitmap of passes that
  carry data.
- `PixelPerfect` is not a classifier output for a dirty tile. The pass-ACK
  sweep sets it when every present pass of a CDF 5/3 tile has been
  acknowledged (section 5.7).

### 2.3 Rules, in order

| # | Condition | Result |
|---|---|---|
| pre | previous state `PixelPerfect` and `idle_frames > 0` | `Skip` |
| 1 | `idle_frames > 0` | `Skip` |
| 2 | `change_freq_hz > 15` and `change_magnitude > 0.3` | `H264 { frames_in_h264: prev + 1, or 1 }` |
| 3 | `change_freq_hz > 15` and `change_magnitude <= 0.3` | colour ladder |
| 4 | `5 <= change_freq_hz <= 15` and previous state `H264` | `H264 { prev + 1 }` (per-tile hysteresis) |
| 5 | `5 <= change_freq_hz <= 15`, previous state not `H264` | colour ladder |
| 6 | colour count known and `<= 1` | `Solid` |
| 7 | colour count known and `<= 16` | `PalRle { palette_id: 0 }` |
| 8 | otherwise | `Cdf53 { passes_sent: 0, present_passes: 0x3FFF }` |

The colour ladder in rules 3 and 5 is rules 6, 7, 8 in that order: count 1 is
`Solid`, count 2 to 16 is `PalRle`, anything else, or an unknown count, is
`Cdf53`. Rules 3 and 5 repeat it so a single-colour tile under churn takes
the Solid path and does not pin a persistent palette slot to a one-colour
palette.

The match on the previous state in rule 2 lists every `CodecState` variant
instead of using `_ =>`; a catch-all there once hid a wrong classifier for
three months.

### 2.4 What runs in production

Three facts about the call site change how to read the table.

1. **Only dirty tiles are classified.** `classify_dirty_tiles` passes
   `dirty_xy`, so `idle_frames` is 0 for every tile the classifier sees.
   Rule 1 and the `PixelPerfect` early-out cannot fire there. Idle tiles
   keep their last `codec_state` and send nothing.
2. **`change_magnitude` is always 0.** No code outside tests writes it:
   `record_frame` updates only frequency and idle count, and the SAD sum is
   used only as a dirty flag and the faint test. Rule 2 needs magnitude above
   0.3 and rule 4 needs a previous `H264` state, so neither fires, and no
   tile ever gets the `H264` state. Verified by searching the workspace for
   writers of the field.
3. **The effective classifier is the colour ladder.** For a dirty tile it
   returns `Solid`, `PalRle` or `Cdf53` by colour count alone, whatever the
   frequency. Frequency is tracked but decides nothing.

The consequence for H.264 is in section 8.3: the idle-escalation path
(section 5.8) is written for tiles in the `H264` state, which production does
not produce.

### 2.5 After classification

- A dirty tile that classification, or a failed allocation, leaves in `Skip`,
  `H264` or `PixelPerfect` is sent as CDF 5/3: it is a "fallback" tile.
  `worker_fallback_tiles` collects them; `commit_cdf53_fallback` forward
  transforms and commits them. A `PalRle` tile whose palette cannot be
  allocated (table full, or the frame palette set overflowed) joins them.
  `Solid` joins them only when neither pixels nor an analysis colour are
  available (`solid_color`).
- The first-pass cost of the state is the frame's demand for the mode rule
  (section 7.1). `FirstPassKind::of` prices `Solid`, `PalRle` and `Cdf53`;
  `H264` is priced as `Cdf53`; `Skip` and `PixelPerfect` cost nothing.

## 3. Solid

A Solid tile is one colour. Its payload is the 4 bytes of the tile's first
pixel, B G R A (`encode_solid`, `decode_solid`,
`ghostframe-protocol/src/codec/solid.rs`). The client fills the tile with it
(`shaders/client/solid.wgsl`, `ghostframe-render/src/pipelines/solid.rs`).

- Eligibility is `unique_colors == 1`. The count includes alpha, so a tile of
  one RGB value with two alpha values is not Solid. Every BGRA value is
  counted and listed: the analysis shader marks an empty hash slot with 0 and
  records the colour `0x00000000` in a separate flag instead of in a slot.
- The colour comes from the frame's own first pixel
  (`TileGrid::first_pixel`) when the CPU has pixels, and from the GPU
  analysis when it has none (`solid_colors_of`, `solid_color`,
  `io_bridge/frame.rs`).
- Solid is exact. It is sent as pass 0 of a one-pass generation through the
  scheduler's priority queue (`drain_priority_queue`, `transport/scheduler.rs`)
  and is never refined. The scheduler re-sends an item that stays in flight
  past `retry_after` and that the reliable emitter does not already hold; see
  [repair.md](repair.md).
- Priors for first-pass cost: 20 wire bytes (`PRIOR_BYTES`,
  `tile/first_pass.rs`: the 2-byte record length, the 14-byte tile header
  and 4 payload bytes). Calibration replaces them.

## 4. PalRle

PalRle codes a tile of 2 to 16 colours as a palette plus run-length-coded
indices. It is exact. It is for text, UI and flat graphics.

### 4.1 Server pipeline

1. **Analysis.** `tile_analysis.comp` writes, per tile, `count` (1 to 16, or
   17 for overflow) and the colours as packed BGRA, sorted ascending
   (a bitonic network) so a palette has one canonical order.
2. **Compact list.** `palrle_compact.comp` lists tiles with SAD above the
   threshold and a count of 1 to 16. (Count-1 tiles are in the list; the
   classifier sends those as Solid, and `allocate_palettes` skips any tile the
   classifier did not mark `PalRle`.)
3. **Frame palette set.** `palette_fold.comp` hashes each listed tile's sorted
   palette (FNV-1a) into an open-addressed table of `PALETTE_HASH_SLOTS` (256)
   slots, so tiles with equal palettes share one entry. The set has one
   80-byte `FramePaletteEntryRaw` per slot. A tile that finds no slot gets the
   id `0xFF` and is sent as CDF 5/3.
4. **Subset fold.** `palette_subset_fold.comp` points a palette that is a
   subset of another at the superset (ties: the larger palette, then the lower
   id), so near-identical palettes (anti-aliased text with a varying subset of
   colours) share one persistent slot.
5. **Index.** `pal_rle_index.comp` looks up each pixel in the effective
   palette (binary search) and writes 1024 4-bit indices, two per byte, low
   nibble first, 512 bytes per tile.
6. **Persistent slot.** `IoBridge::allocate_palettes` (`io_bridge/frame.rs`)
   maps the frame palette to a persistent slot with
   `PaletteTable::acquire_or_allocate` (`ghostframe-protocol/src/codec/pal_rle.rs`):
   1. reuse a slot whose bytes equal the palette (`find_matching`);
   2. else take an empty slot;
   3. else overwrite the oldest free slot that is safe to overwrite
      (`find_eligible_free_slot`: no reference, and the client either has the
      bytes or none are in flight);
   4. else fail, and the tile is sent as CDF 5/3.
7. **Encode.** `encode_palrle_payloads_with_caps` writes the wire payload
   (below), in parallel per tile.

The table has `PALETTE_TABLE_SLOTS` (256) slots in the states `Empty`, `Held`
(referenced by a tile in flight) and `FreeButCached`. A new session keeps the
slot bytes but clears the per-slot delivery state
(`PaletteTable::on_session_reset`).

### 4.2 Payload

First byte is the flags byte, second the palette id. Three forms
(`encode_pal_rle_payload`, `encode_pal_rle_payload_indices_raw`):

| Form | Flags | Layout | When |
|---|---|---|---|
| Bundled | `0x01` | `[0x01][id][count][count x 4 BGRA][RLE]` | the client has not acknowledged this slot's current bytes |
| Thin | `0x00` | `[0x00][id][RLE]` | the client has acknowledged them |
| Indices raw | `0x02` | `[0x02][id][512 B packed indices]` | thin; every client decodes it (no HELLO bit) |

RLE bytes are `(index << 4) | (run - 1)`: a run is 1 to 16 pixels of one
index, over the 1024 pixels row-major (`encode_pal_rle_indices`). The runs
must cover exactly 1024 pixels. The largest payload is
`MAX_PAL_RLE_PAYLOAD` = 2 + 1 + 16 x 4 + 1024 = 1091 bytes (a bundled tile
whose indices alternate every pixel). A bundled payload is the only form that
changes the client's palette atlas.

`bundled` is true when the slot's `delivered` bit is clear. The bit is set
when the ACK of any PalRle tile that names the slot arrives
(`ack_dispatch.rs`). A bundled emission holds `in_flight_carrying` for its
slot until acknowledged or superseded, which stops the slot being rewritten
under an emission that still carries its bytes.

### 4.3 Client

- `prevalidate_pal_rle` (`ghostframe-client-core/src/pal_rle_decode.rs`)
  checks the payload before any pixel work: length, count 1 to 16, runs that
  cover 1024 pixels and neither overshoot nor undershoot, and every index
  below the palette's count. A thin or raw payload that names a slot the
  client does not hold is the error `ThinUncachedPalette` (code 3).
- `PaletteShadow` (`palette_shadow.rs`) records which of the 256 slots hold a
  palette and with how many colours. The colours live in the GPU's palette
  atlas: 256 slots x 16 colours x 4 bytes (`PALETTE_ATLAS_SIZE`,
  `ghostframe-render/src/pipelines/palrle.rs`).
- `palrle_decode.wgsl` expands tiles on the GPU. A tile is four workgroups
  (2 x 2) of 16 x 8 invocations, each invocation writing two pixels
  (`dispatch (num_tiles, 2, 2)`). A tile is not one workgroup because WebGPU
  guarantees only 256 invocations per workgroup and some GLES devices report
  128.
- A decode error goes to the server on the feedback stream. For code 3 the
  server calls `PaletteTable::force_rebundle`, which clears the slot's
  `delivered` bit, and the next emission for the palette is bundled
  (`recover_from_decode_error`, `io_bridge.rs`).

Alpha. Solid keeps its alpha byte. The CDF 5/3 codec drops alpha and the
client writes 255. The exact compare ignores alpha. A source with
non-opaque alpha is outside what this codec set promises (unverified for the
PalRle path; X11 capture is opaque).

## 5. CDF 5/3 progressive refinement

CDF 5/3 is the codec for everything that is not Solid or PalRle: photographs,
gradients, video, anything with more than 16 colours. It is a lossless
integer wavelet sent as bit-planes. The first planes give a picture, later
planes sharpen it, and all of them together give the exact tile. Reference
implementation: `ghostframe-protocol/src/codec/cdf53.rs`. It is the oracle
for the GPU encoder, the GPU decoder and the web client.

### 5.1 The transform

- Per channel (B, G, R; alpha is dropped) the 32 x 32 tile is transformed by
  3 levels of the CDF 5/3 (Le Gall) lifting scheme in integer arithmetic
  (`forward`, `inverse`). Per line of length `n`:
  - predict: `odd[i] -= (left + right) >> 1`;
  - update: `even[i] += (left + right + 2) >> 2`;
  - then the line is deinterleaved to `[L..., H...]`.
  Boundaries mirror. Each level transforms the rows, then the columns, of the
  remaining low-low quadrant (32, 16, then 8 pixels square).
- Output is 3072 `i16` coefficients (`CDF53_TOTAL_COEFFS`): 1024 per channel,
  in B, G, R order. Within a channel the layout is `LL3 (16) HL3 (16) LH3
  (16) HH3 (16) HL2 (64) LH2 (64) HH2 (64) HL1 (256) LH1 (256) HH1 (256)`.
- `inverse` has no level shift and clamps to 0 to 255 on output. The
  transform is exactly reversible, so all coefficients give back every pixel.
- The integer lifting is why this wavelet was chosen over CDF 9/7: no
  rounding error accumulates, so exact reconstruction needs no extra
  precision.

### 5.2 Passes

`CDF53_PASS_COUNT` is 14: one sign plane and 13 magnitude planes, which cover
the worst-case 14-bit signed coefficient after three levels on 8-bit input.

| Pass | Carries |
|---|---|
| 0 | the sign plane: bit set when the coefficient is negative |
| 1 | magnitude bit 12 (most significant) |
| p, 1 to 13 | magnitude bit `13 - p` |
| 13 | magnitude bit 0 |

Each pass is a bit-plane over all 3072 coefficients, 128 bytes per channel
before coding. The wire payload of a pass (`encode_passes_sparse`):

```text
[present_passes u16 LE]              pass 0 only
[len_B u16 LE][len_B bytes RLE]      blue plane
[len_G u16 LE][len_G bytes RLE]      green plane
[len_R u16 LE][len_R bytes RLE]      red plane
```

The plane is run-length coded with tokens: `0x00` to `0x7E` is a literal
byte, `0x7F` escapes the next byte as a literal (for values of `0x7F` and
above), and `0x80` to `0xFF` is a run of `(token & 0x7F) + 1` zero bytes
(1 to 128). A plane expands to exactly 128 bytes. The worst case of one pass
is `MAX_PASS_PAYLOAD` = 3 x (2 + 2 x 128) + 2 = 776 bytes.

**Sparse encoding.** A magnitude plane that is zero for every coefficient of
all three channels is not sent. `present_passes` (a 14-bit mask, bit `i` for
pass `i`) names the passes that are. Pass 0 is always sent, even when its
plane is zero, because it carries the mask. The mask is
`present_passes` in the tile's `Cdf53` state. Typical content leaves many
high planes empty, and each empty plane would otherwise cost one datagram.
The transform has no level shift, so a flat tile of value `v` has
magnitude planes; an all-black tile is complete at pass 0. (A flat tile is
sent as Solid anyway.)

### 5.3 GPU encode on the server

The forward transform, the bit-planes, the presence mask, the RLE and the
payload packing are one compute dispatch per tile list. The full account is
[design/cdf53-gpu-encode.md](design/cdf53-gpu-encode.md); in short:

- `cdf53_encode.comp` has three builds: a transform-only build (diagnostics),
  a subgroup variant (32-lane clusters) and a workgroup-memory variant for
  devices that cannot do subgroup shuffles. One workgroup of 96 invocations
  handles one tile. `GHOSTFRAME_CDF53_RLE=wg` forces the workgroup variant.
- Three tile lists are encoded: the frame's dirty list (indirect dispatch from
  `cdf53_compact`/`cdf53_indirect_args`, every frame); the idle-escalation
  candidates (at most `MAX_ESCALATION_PER_FRAME`, 512); and fallback tiles that
  no tile encoder carries (batches of 512).
- The host reads back the payload and a 12-word record per tile
  (`decode_record`, `gpu_pipeline/cdf53_encode.rs`). The record is GPU output
  and is not trusted: status, alignment, bounds against the payload buffer,
  the tile index the slot encoded, the length of every pass, and the framing
  of every channel stream are all checked.
- **Self-test.** When a processor is built, `select_cdf53_encoder` encodes 36
  fixed tiles (flat, checkerboard, stripes, impulse, noise, gradient, at four
  seeds) with each variant and compares every byte with the CPU encoder
  (`Cdf53Encoded::of_tile`). The subgroup variant is tried first. If neither
  variant matches, the processor is not built and the daemon does not start:
  there is no tile path to fall back to.
- **Refused records.** A record that fails its checks is not dropped.
  `reencode_refused` encodes the tile again on the CPU from the frame's own
  pixels, with the oracle encoder, and sends it in the same frame. With no
  pixels (an unchanged tick) the baseline is invalidated and the tile is
  repainted next frame. The GPU is not asked again: a deterministic shader
  fault would repeat for ever.
- Memory: the dirty payload buffer holds `MAX_FRAME_TILES` tiles of 14 x 776
  = 10,864 bytes each. That constant is also called `MAX_TILE_PAYLOAD`
  (`gpu_pipeline/cdf53_encode.rs`) but is the all-pass size, not the
  protocol constant of the same name.

### 5.4 Sending the passes

`commit_tile_to_cdf53` (`io_bridge/frame.rs`) starts a new generation for the
tile, cancels the emitter's state for it, and queues every present pass in the
scheduler's refinement queue (`enqueue_refinement_subset_at`).

- The refinement queue drains pass-major: every tile's pass 0 before any
  tile's pass 1, and so on (`drain_refinement_pass_major`,
  `transport/scheduler.rs`). A screen change therefore puts a coarse picture
  of every changed tile on the wire before any tile gets a detail plane.
  Within a pass the drain resumes after the tile it last served, so a screen
  that is re-enqueued faster than the link can drain it does not starve its
  tail.
- Budget. `Scheduler::tick_at_with` splits the tick budget: refinement gets
  `refinement_bandwidth_fraction` (starts at 0.2), the priority queue (Solid,
  PalRle) the rest. When one queue is empty the other takes the whole budget.
  The fraction halves (minimum 0.05) after 10 rounds with fewer than 50 % of
  emissions acknowledged, and doubles (maximum 0.2) after 10 rounds of 80 % or
  more (`maybe_adjust_refinement_fraction`).
- The first pass is also the unit of demand: `CRITICAL_PASS_MAX` (3,
  `reliable_emitter/emission_queue.rs`) makes passes 0 to 3 the critical tier
  and 4 to 13 the refinement tier in the byte accounting. The frame-mode rule
  prices a CDF 5/3 tile at its calibrated first-pass size, a prior of 154
  wire bytes.
- A pass lost on the wire is recovered by ACK, NACK and the retransmit
  cache; see [repair.md](repair.md).

### 5.5 Decoding on the client

Two decoders implement the same arithmetic and are held to each other by
differential tests.

**CPU.** `Cdf53TileState` (`ghostframe-client-core/src/cdf53_tile_state.rs`)
keeps the decoded planes of each tile.

- A pass is *resolved* when its plane has arrived, or when the tile's
  `present_passes` says it is never coming (known once pass 0 has arrived).
  `resolved_prefix` is the length of the contiguous run of resolved passes
  from pass 0. A tile can be drawn from that prefix and no further: a gap at
  a pass marked present holds back every later pass.
- Nothing is drawn before pass 0 arrives. A prefix whose coefficients are all
  zero is not drawn unless every pass is resolved, because a sign-only prefix
  reconstructs as black and would flash black over the previous picture.
- A new generation discards all planes of the tile.

**Midpoint reconstruction.** For a prefix of `k` planes with `2 <= k < 14`,
every coefficient that has at least one magnitude bit set gets
`2^(13 - k)` added to its magnitude: the midpoint of the unknown low bits
(`decode_planes`). A coefficient with no magnitude bit stays 0, since there
is no evidence it is non-zero. `k = 14` is exact and takes no correction. The
effect is that picture quality rises monotonically with `k`: without the
midpoint, planes whose bits are mostly zero left several prefixes identical
and a coefficient set could look worse after more data.

**GPU grid.** The web client and the native client reconstruct on the GPU.

- `Cdf53Grid` (`ghostframe-render/src/pipelines/cdf53_grid.rs`) keeps a plane
  store: 14 planes x 96 words per tile. Stage A (`cdf53_planes.wgsl`) copies
  planes the host decoded into the store. Stage B (`cdf53_reconstruct.wgsl`)
  runs one workgroup of 96 invocations per listed tile: it rebuilds the
  coefficients from the planes named by the tile's `plane_mask`, applies the
  midpoint rule, runs the inverse lifting in workgroup memory and stores the
  pixels. It is bit-exact against `decode_planes` plus `inverse`.
- `Cdf53GridState` (`ghostframe-render/src/pipelines/cdf53_state.rs`) decides
  what to draw. It uses the same `resolved_prefix` rule and does not draw
  what is on screen already. One flush spends about `FLUSH_BUDGET_US` (7000)
  microseconds of estimated GPU time and at most `MAX_TILES_PER_FLUSH` (1000)
  tiles; complete tiles go first, then the oldest, and a tile that has
  waited `MAX_WAIT_FLUSHES` (6) flushes goes ahead of all. A tile that drew
  a partial prefix last flush waits one flush before drawing again.
  The first flush that finds a new generation at a partial prefix draws
  nothing and leaves the old picture on screen (`held_fresh`); the next flush
  draws whatever prefix has arrived. A tile's passes leave the server as one
  burst when the link has room, and a flush landing inside it would otherwise
  show one coarse frame before the exact one (a blinking cursor flickered at
  every blink). A generation complete when first seen is not held.
- **Self-test.** Before the grid is trusted on a device, `self_test`
  (`cdf53_grid.rs`) draws two known tiles complete and then one of them at
  prefix 11, reads the framebuffer back and compares it with
  `decode_planes` plus `inverse`. The partial frame must differ from the
  complete one, so a shader that draws nothing cannot pass. Failure selects
  the CPU decoder. The shader is sensitive to register allocation on some
  mobile GPUs, where a spilled build silently writes nothing, which is why the
  test exists.
- **CPU fallback.** The browser URL parameter `?cdf53=cpu` selects the CPU
  decoder without trying the grid (`Cdf53Mode`,
  `ghostframe-client-wasm/src/web/logic.rs`). The native client reads
  `GHOSTFRAME_CDF53_DECODE=cpu`.
- **Paint order.** A Solid, PalRle or RGBA tile newer than a tile's CDF 5/3
  state supersedes it, and older passes are refused; a decoded H.264 frame
  cancels every pending CDF 5/3 draw (`Cdf53GridState::stateless`,
  `supersede_all`).

### 5.6 Coverage and NACK

`ClientCore` (`ghostframe-client-core/src/lib.rs`) keeps a `CoverageEntry`
per tile (`cdf53_coverage.rs`): the generation, the frame label, `pass_mask`
(passes received and valid), `nacked_mask`, `present_passes` (from pass 0)
and `highest_pass_seen`.

- Arrival NACK. A pass that fails prevalidation is NACKed once. A pass that
  arrives makes every lower pass in the tile's own `present_passes` that has
  not arrived a NACK candidate, because the server sends a tile's passes in
  order. Until pass 0 arrives the only expected pass is pass 0
  (`apply_cdf53_arrival`). Requests are batched
  (`NACK_BATCH_MAX` 64 entries, `FLUSH_INTERVAL_US` 5 ms, `nack_batcher.rs`)
  and debounced by `NACK_DEBOUNCE_US` (50 ms). A NACK entry is 7 bytes:
  `frame_seq`, tile x, tile y, pass (`TileNackEntry`).
- Tail sweep. Every `TAIL_SWEEP_INTERVAL_US` (500 ms) `tail_sweep` looks for
  tiles whose coverage has not changed for `TAIL_FALLBACK_US` (1.5 s) and that
  still miss a present pass. It asks only for passes a higher pass has
  overtaken (`gap_evidence_mask`): silence alone is not evidence of loss,
  since the server may not have sent a queued refinement pass yet. A tile that
  makes no progress is asked about at most `MAX_TAIL_SWEEP_ATTEMPTS` (6)
  times, then left.
- A tile is complete when `pass_mask == present_passes`. With no pass 0 yet,
  the only pass asked for is pass 0.

The client acknowledges each pass it receives. The server records the ACK
against `(tile, generation, pass)`; the server cannot tell a tile is final
until all its present passes are acknowledged (next section).

### 5.7 When a tile is final

`pixelperfect_sweep` (`io_bridge/frame.rs`) runs every frame over all tiles.
For each tile in the `Cdf53` state, `Scheduler::tile_fully_acked` asks
whether every pass in `present_passes` has been acknowledged for the tile's
current generation. When yes, the tile's state becomes `PixelPerfect` and
`cdf53.pixelperfect` is logged. `PixelPerfect` means the client holds the
exact tile. A later change makes the tile dirty and re-classified, so the
state is left. While a tile is `PixelPerfect` and clean, nothing is sent for
it.

A tile whose passes were all received but whose ACKs were lost is not
PixelPerfect until the server is told; the unacknowledged passes are
retransmitted by the cache and re-requested by the stranded-tile path
(`detect_stranded_cdf53_tiles`): a CDF 5/3 tile idle for more than
`IDLE_THRESHOLD` (30) frames, not fully acknowledged, with nothing in the
retransmit cache and nothing queued, gets its unacknowledged passes
re-enqueued at the same generation (`stranded_reenqueue`; no generation bump,
so the client keeps the passes it already holds).

### 5.8 Idle escalation

`detect_escalation_candidates` (`ghostframe-lib/src/tile/escalation.rs`)
lists tiles to refine to CDF 5/3 on their own. A tile is a candidate when:

- `idle_frames > IDLE_THRESHOLD` (30; about 1 s at the default 30 fps);
- its `codec_state` is `H264`; and
- `already_escalated_this_gen` is false.

At most `MAX_ESCALATION_PER_FRAME` (512) candidates are returned per frame,
in row-major order, and only when the previous frame was in tile mode
(`collect_escalation_candidates`). Stranded CDF 5/3 tiles come first in the
merged list. A candidate is forward transformed from the current image, its
passes queued as a new generation, and `already_escalated_this_gen` set; a
new generation of the tile clears it.

`PalRle` and `Solid` tiles are not candidates: they are exact. `Cdf53` tiles
are not: they are already being refined. Because production never puts a tile
in the `H264` state (section 2.4), idle escalation never fires today. The
detector is covered only by unit tests (`escalation.rs`,
`io_bridge/tests.rs`); the `h264-idle-escalation` scene of the tile-path
harness (`specs/cdf53-tile-path-baseline.md`) feeds a synthetic candidate list
to measure encode cost. Exactness after H.264 comes from the exit repaint
(section 7.5).

## 6. H.264

H.264 is the alternative frame mode: the whole frame, not tiles. The mode
rule (section 7) selects it when the tile codec's first pass would not fit the
link, or when the link is too slow for tiles at all. This section is a
summary; [design/h264-transport.md](design/h264-transport.md) is the full
description and the note to read before touching H.264 code.

**What it is.** The GPU converts every frame to NV12
(`bgra_to_nv12.comp`). In H.264 mode an encoder worker encodes the NV12
buffer as one access unit per frame. The access unit is cut into fragments, each one
H264_FRAGMENT record with a 16-byte header, carried in the same FEC frames as
tiles. A
frame with no dirty tile is not encoded. H.264 mode is only used for clients
that sent the `CAP_H264` HELLO bit (it decodes H.264 and sends the
acked-reference feedback); a client without it (the Firefox WebGPU path) always gets tiles.

**Acked-reference sessions.** Every H.264 session is an acked-reference
session. The `RefManager` (`ghostframe-lib/src/encoder/h264/refs.rs`) plans
each frame and recovers from loss by predicting from a reference frame the
client has acknowledged, not by sending an IDR. There is no periodic IDR and
no GOP. IDRs happen only at the session start, a resolution change, a client
decoder failure, an MTU shrink, a re-issue of an IDR still in flight, an
encoder fault and a backend fallback. The client acknowledges decoded frames
(FRAME_ACK, [wire-protocol.md](wire-protocol.md) section 5.5) and asks for a
reset on a decoder failure (RESET_REQUEST, section 6.4).
The details are in sections 3 and 10 of the transport note.

**Backend ladder.** (`open_backend`, `io_bridge/frame_backend.rs`)

| Step | Backend | Limit |
|---|---|---|
| 1 | libva-direct (`encoder/h264/vaapi_direct.rs`), VA-API through direct libva calls | what the device offers |
| 2 | OpenH264 (`encoder/h264/openh264.rs`), loaded at run time, never shipped | at most 1920x1080 (`MAX_PIXELS`) and 30 fps (`MAX_FPS`) |
| 3 | H.264 unavailable: the session stays on tiles | |

libva-direct that hits its fault limit demotes one step to OpenH264 with one
IDR. The unavailable state has two scopes. It is *process-wide* when every
backend tried said it is not present, or OpenH264 hit its fault limit; H.264
then stays off until the daemon restarts, and the classifier reports
`h264_encoder_unavailable`. It is *per picture size* when a backend refused
the configuration or failed to open; the next size is offered H.264 again.
`GHOSTFRAME_H264_BACKEND` is `auto`, `vaapi` or `openh264`.

**Rate target.** The encoder is told `RATE_SHARE x` the smoothed bandwidth
estimate (`RATE_SHARE` 0.8, `RATE_FLOOR_BPS` 300 kbit/s,
`io_bridge/h264_rate.rs`), less the share the FEC repair takes. The rate
changes in place, with no reopen and no IDR. The application also runs its
own probe clusters and fills goog_cc's probe windows with padding, so the
stream can find headroom when it is sending at 0.8 of the estimate. Rate
control, probing and the growth gate are sections 4, 5 and 10 of the transport
note and are described with the estimator in
[congestion-control.md](congestion-control.md).

**Cost.** H.264 is lossy and 4:2:0. It is the mode for motion the link cannot
carry as exact tiles, and the screen is made exact again by a repaint when it
ends (section 7.5).

## 7. The frame-mode decision

`Classifier::decide_frame_mode_faint_at` (`tile/classifier.rs`) picks the
mode for each frame: `FrameMode::TileCodec` or `FrameMode::H264`. The tile
codec is the default. Reasons are logged on the `mode.decision` event when
the mode changes (`ghostframe::bench` target). The bridge calls it once per
frame from `classify_dirty_tiles` with the frame's tentative tile states, the
faint mask and the previous mode.

### 7.1 Order of precedence

`decide_core` returns at the first rule that applies:

| # | Reason | Mode | Condition |
|---|---|---|---|
| 1 | `h264_encoder_unavailable` | tile | no encoder can serve the stream (section 6); beats even the pin |
| 2 | `test_force` | pinned | `GHOSTFRAME_FORCE_FRAME_MODE=h264` or `tile` |
| 3 | `h264_unsupported` | tile | the client did not advertise H.264 |
| 4 | `h264_stalled` | tile | the H.264 transport stalled (section 7.4) |
| 5 | `h264_stalled_holdoff` | tile | within the holdoff after a stall |
| 6 | `headroom_guard` | H.264 | capacity is too low for tiles (section 7.4) |
| 7 | `loss_override` | H.264 | loss rate above 10 %; **off** unless `GHOSTFRAME_LOSS_OVERRIDE=1` |
| 8 | `suspension` | H.264 | the client reports a suspended link |
| 9 | `estimate_unknown` | previous | the bandwidth estimate has not moved since the session reset, or is 0 |
| 10 | `bandwidth_short`, `bandwidth_fits`, `hysteresis_clamp` | by rule | the bandwidth rule (section 7.2) |

`hysteresis_clamp` is the bandwidth rule's reason when it does not switch.
Other frames that keep the mode return the reason of the rule that decided
(`estimate_unknown`, `headroom_guard`, `h264_unsupported`, and so on).
`mode.decision` is logged only when the mode changes.

### 7.2 The bandwidth rule

The rule compares the tile codec's *first-pass demand* with the path's
capacity.

- **Demand.** Each frame's dirty tiles are priced at the calibrated first-pass
  wire size of the state the classifier gave them
  (`FirstPassModel::state_bytes`, `tile/first_pass.rs`). Priors: Solid 28
  bytes, PalRle 124, CDF 5/3 154. They are replaced by an EWMA of what tile
  mode sends: a calibration sample is one chunk of `CALIBRATION_CHUNK_TILES`
  (16) pass-0 tiles, with weight `CALIBRATION_WEIGHT` (1/16). Demand is the sum
  of the frames in the last `DEMAND_WINDOW_US` (1 s), in bit/s
  (`DemandWindow`). An H.264-state tile is priced as CDF 5/3.
- **Capacity.** `AdaptationContext::capacity_bps` is the path's validated
  capacity (`CapacityTracker`): the highest estimate shown, lowered only by
  congestion evidence, and not by the low estimate that follows an idle
  restart. The rule, the repaint-drain gate and the headroom guard read it.
  See [congestion-control.md](congestion-control.md).
- **Enter H.264** (`bandwidth_short`) when demand stays above `ENTER_SHARE`
  (0.70) of capacity *and* the screen is live (section 7.3), for at least
  `enter_sustain_micros` (500 ms) and at least `enter_sustain_frames_min` (3)
  consecutive calls. 0.70 is below the 0.8 the H.264 rate targets, so H.264 has
  headroom when it starts.
- **Leave H.264** (`bandwidth_fits`) when demand stays below `EXIT_SHARE`
  (0.40) of capacity *and* repainting the whole screen would drain within
  `REPAINT_DRAIN_MAX_US` (1 s) at capacity, for at least `exit_sustain_micros`
  (1 s) and `exit_sustain_frames_min` (30) consecutive calls.
  `repaint_drain_us` prices every tile at `repaint_state` (the colour ladder
  of rules 6 to 8) and divides by capacity. The gap between 0.70 and 0.40 and
  the longer exit dwell stop the mode flapping.
- **Hybrid dwell.** A switch needs both the wall-clock time and the call
  count. The count does not advance during a scheduling pause, so a pause
  cannot make the time elapse spuriously; the time keeps the count from
  firing at high frame rates. A frame on which the condition fails resets the
  streak.
- **`estimate_unknown`.** Until `estimate_known` is set (the bridge has seen
  feedback about this path and the estimate has moved from goog_cc's initial
  value since the session reset) the rule holds the previous mode. The
  bridge starts in tile mode, so the first session after the daemon starts
  stays there. Every later session runs `fire_session_reset`
  (`io_bridge/session.rs`), which sets H.264 and resets the exit-repaint
  tracker to its "H.264 from the start" state, so it stays in H.264 until the
  estimate is known and then the rule decides.
- **Repaint grace.** A full-screen repaint is not demand. After
  `note_repaint` the frame that dirties at least 90 % of the screen counts as
  zero demand for `REPAINT_GRACE_US` (1 s); `note_repaint_frame` marks a single
  such frame (routine baseline invalidations inside H.264). Without this, the
  repaint that follows leaving H.264 would count as demand and send the
  session straight back.
- **Env.** `GHOSTFRAME_MODE_ENTER_SHARE` and `GHOSTFRAME_MODE_EXIT_SHARE` set
  the two shares: each in `(0, 1]`, and the exit share must be below the enter
  share or both are ignored with one warning (`ClassifierConfig::from_lookup`,
  `ghostframe-lib/src/config.rs`).

### 7.3 Live motion and the faint mask

Entering H.264 needs a live screen (#478). A demand window can still hold a
finished animation, and it says nothing about what the screen sends next.

- `decide_inner_faint` sets `last_motion_us` on a frame that is not a repaint
  and has first-pass bytes from at least one non-faint tile.
- It also sets it for faint bytes when the demand window itself is above the
  enter share (`faint_over_the_link`): a faint load that does not fit the link
  is motion as far as the link is concerned.
- The screen is live for `MOTION_GAP_US` (150 ms) after the last such frame:
  two 30 Hz ticks of slack, far below the 500 ms enter dwell.
  `GHOSTFRAME_MODE_MOTION_GAP_MS` (0 to 1000) overrides it.
- Leaving H.264 reads *all* demand, faint included: the link carries a faint
  tile in full, so its bytes must count against the exit.

A still screen whose demand is above the line, because every tile it
resends is dirty, will therefore not enter H.264. The log reason of such a
frame is `hysteresis_clamp`, the same as for a demand drop (see the reading
trap in the transport note).

### 7.4 Headroom guard, stalls and holdoff

**Headroom guard.** Below about 2 Mbit/s the tile codec cannot keep up with
the frame rate. The guard forces H.264 (`headroom_guard`) when capacity stays
below `HEADROOM_ENTER_BPS` (2 Mbit/s) for `HEADROOM_ENTER_HOLD_US` (500 ms)
and releases when it stays above `HEADROOM_EXIT_BPS` (3 Mbit/s) for
`HEADROOM_EXIT_HOLD_US` (1 s); each needs `HEADROOM_MIN_EVALUATIONS` (3)
consecutive evaluations. Between the two lines it keeps its state, so a
capacity wandering around 2 Mbit/s does not flap. An unknown capacity (0)
changes nothing. A static screen cannot raise the estimate (tiny P frames are
no probe), so an engaged guard whose capacity is back at or above the enter
line is released after `HEADROOM_IDLE_RELEASE_US` (2 s) with no dirty tile.
`GHOSTFRAME_HEADROOM_MIN_BPUS` (bytes per microsecond; 0.25 is 2 Mbit/s)
moves the enter line and the exit line follows at 3:2.

**Stalls.** The bridge raises `h264_stalled` (`update_h264_stall`) when
unresolved frames exceed a bound, no frame has been decoded for 500 ms of
sending, or the client's resets exceed their rate; the exact rules are in
section 6 of the transport note. The classifier then returns to tiles and this
beats every other H.264 override, including the headroom guard and the
suspension rule. Re-entry is refused for a holdoff that starts at
`H264_STALL_REENTRY_US` (2 s), doubles with each stall that ends a stretch of
H.264 (2, 4, 8, 16 s) up to `H264_STALL_REENTRY_MAX_US` (30 s), and falls back
to 2 s after `H264_STALL_HEALTHY_RESET_US` (10 s) of H.264 without a stall.
The guard's own timers keep running through a stall, so a capacity that
recovered while the session was on tiles releases the guard on time.

### 7.5 Leaving H.264: the exit repaint

H.264 puts a lossy picture on the client's screen. When the mode returns to
tiles, the tiles must replace it. During H.264 the SAD reference keeps
advancing with the screen (the compare commits dirty tiles before the mode is
decided), so after the switch a still screen reports no dirty tile while the
client still shows the lossy H.264 picture. The exit repaint is what replaces
it. `h264_exit_repaint` (`io_bridge/frame.rs`,
decisions in `io_bridge/exit_repaint.rs`, #478) chooses:

| Action | Condition | Effect |
|---|---|---|
| none | the stretch put nothing on the client's screen: no dirty tile on any frame, no frame decoded | nothing sent |
| unmarked repaint | the session-start stretch showed nothing | `InvalidateBaseline(0)`: one all-dirty frame |
| marked repaint | an H.264 picture is on the client's screen | one all-dirty frame; its tile generations carry the `repaint` bit |

A decode acknowledged after a "none" or "unmarked" exit owes one marked
repaint (`note_decoded_for_exit_repaint`).

The client holds only the marked CDF 5/3 generations of a repaint instead of
drawing them (`repaint_hold.rs`); Solid and PalRle tiles are drawn on
arrival. A marked CDF 5/3 generation is held until all its
passes have arrived, then drawn whole, so the first draw of the tile is
exact and a coarse, progressively refining picture never overdraws the H.264
frame. A hold with no new pass for `REPAINT_HOLD_MAX_US` (5 s) is released as
it stands.

If the repaint frame is itself classified H.264 (for example under
`h264_stalled`), the next exit repaints again.

## 8. The lossless guarantee

The goal: a screen that stops changing ends as a bit-exact copy of the
server's screen, whatever codec carried it before. The chain below is what
makes that true. Each link is the code named; the tests that hold it are not
listed here.

### 8.1 What makes it exact

1. **Capture is exact and the compare is exact.** `DIRTY_ABOVE = 0` over all
   three colour channels (section 1.3). A tile that differs in any bit is
   sent. A tile that does not differ is not sent and does not need to be.
2. **The reference is what was committed for sending.** The tile reference
   advances only for tiles reported dirty (section 1.3), in the same dispatch
   that reports them. In tile mode that is the content sent; in H.264 mode it
   is the content given to the encoder, and the exit repaint closes the gap. When the server cannot send a tile it asks for a new
   baseline (`Control::InvalidateBaseline`), so the tile is reported dirty
   again: a failed CDF 5/3 fallback encode, a refused record with no pixels,
   and the exit repaint all do this.
3. **Every tile codec is lossless when complete.**
   - Solid and PalRle are exact in one datagram (sections 3, 4).
   - CDF 5/3 with all `present_passes` delivered reconstructs the exact
     coefficients, and the inverse integer lifting gives back the exact
     pixels (section 5.1). The midpoint correction applies only to partial
     prefixes (`k < 14`).
4. **Delivery is reliable and acknowledged.** Every tile pass is sent through
   the retransmit cache, with NACK on gap and a client tail sweep, and the
   server tracks the ACK of each `(tile, generation, pass)`
   ([repair.md](repair.md)). A tile is final only when the ACKs say so: a
   `PixelPerfect` CDF 5/3 tile (section 5.7). A Solid or PalRle tile is
   retried until acknowledged.
5. **Stale content cannot win.** The client orders arrivals by frame label,
   drops passes of superseded generations, and never blends planes of two
   generations (`Cdf53TileState`: a new generation discards the planes;
   `Cdf53GridState`: a mask names only the new generation's planes).
6. **Leaving H.264 repaints everything the client might hold of it**
   (section 7.5). The tiles of a marked repaint are held until complete and
   then drawn whole.
7. **A refused GPU record is re-encoded on the CPU** by the oracle encoder
   (section 5.3), so a GPU fault costs time, not a missing tile.
8. **A stuck tile is requested again.** A CDF 5/3 tile idle past
   `IDLE_THRESHOLD` and not fully acknowledged gets its unacknowledged passes
   re-enqueued at its generation (section 5.7).

### 8.2 What is not exact

- **H.264 frames.** Lossy, 4:2:0. A region is exact only after the tile repaint.
- **Partial CDF 5/3 prefixes.** A tile drawn from fewer than 14 resolved
  passes is an approximation, by design, until the rest arrive.
- **Alpha.** The compare ignores it, and CDF 5/3 does not carry it (the client
  draws 255).
- **Cursor.** X11 capture composites the cursor into the pixels
  (`blit_cursor`); the tile compare treats it as content.
- **A tile whose delivery cannot be completed.** A lost pass with no ACK
  is retransmitted until the connection ends. The client stops asking after
  `MAX_TAIL_SWEEP_ATTEMPTS`, and the server retires a cache entry after 30 s
  (`retire_stuck`, `reliable_emitter/`). In tile mode the stranded-tile path
  (`detect_stranded_cdf53_tiles`, `stranded_reenqueue`) then re-sends the
  unacknowledged passes of an idle CDF 5/3 tile. A tile stays partial only
  while delivery keeps failing.
- **A session held in H.264.** While the headroom guard, the loss override or
  suspension holds the session in H.264, a still screen stays lossy. It
  becomes exact only after the mode returns to tiles. The guard's idle
  release needs `capacity_bps >= enter_bps`, so below 2 Mbit/s it can hold
  indefinitely.

### 8.3 What does not exist yet

- **Scroll and copy.** There is no scroll detection and no copy operation. A
  scrolled document makes nearly every tile dirty, so it costs full tile
  first-pass demand and may move the session to H.264; the text is then exact
  again only after the repaint. A proposal to detect a vertical offset on the
  GPU and send a client-side blit plus the newly exposed rows is in
  [specs/scroll-detection-design-note.md](specs/scroll-detection-design-note.md);
  issue #518 tracks it. That note describes the classifier's frequency and
  magnitude axes as deciding the mode; in the code they do not (section 2.4),
  so only its bandwidth-rule argument applies.
- **Per-tile H.264.** The `H264` tile state, its hysteresis (rule 4) and the
  idle escalation of H.264 tiles to CDF 5/3 (section 5.8) exist in code but
  nothing in production creates the state, because the magnitude input is not
  fed. Production exactness after H.264 comes from the exit repaint, not from
  escalation.
- **Per-region H.264.** The H.264 mode is the whole frame. There is no mixed
  frame of tiles and an H.264 region.

## Constants and variables at a glance

| Name | Value | File |
|---|---|---|
| `DIRTY_ABOVE` | 0 | `capture/gpu_pipeline/mod.rs` |
| `MOTION_SAD` | 64 | `capture/gpu_pipeline/mod.rs` |
| `IDLE_THRESHOLD` | 30 frames | `tile/escalation.rs` |
| `MAX_ESCALATION_PER_FRAME` | 512 | `capture/gpu_pipeline/mod.rs` |
| `CDF53_PASS_COUNT` | 14 | `ghostframe-protocol/src/codec/cdf53.rs` |
| `MAX_PASS_PAYLOAD` | 776 | `ghostframe-protocol/src/codec/cdf53.rs` |
| `MAX_PAL_RLE_PAYLOAD` | 1091 | `ghostframe-protocol/src/codec/pal_rle.rs` |
| `PALETTE_TABLE_SLOTS`, `MAX_PALETTE_COUNT` | 256, 16 | `ghostframe-protocol/src/codec/pal_rle.rs` |
| `ENTER_SHARE`, `EXIT_SHARE` | 0.70, 0.40 | `tile/classifier.rs` |
| `MOTION_GAP_US` | 150 ms | `tile/classifier.rs` |
| `REPAINT_DRAIN_MAX_US`, `REPAINT_GRACE_US` | 1 s, 1 s | `tile/classifier.rs` |
| `enter_sustain_micros` / `_frames_min` | 500 ms / 3 | `Classifier::new` |
| `exit_sustain_micros` / `_frames_min` | 1 s / 30 | `Classifier::new` |
| `HEADROOM_ENTER_BPS`, `HEADROOM_EXIT_BPS` | 2 Mbit/s, 3 Mbit/s | `tile/classifier.rs` |
| `H264_STALL_REENTRY_US` / `_MAX_US` / `_HEALTHY_RESET_US` | 2 s / 30 s / 10 s | `tile/classifier.rs` |
| `RATE_SHARE`, `RATE_FLOOR_BPS` | 0.8, 300 kbit/s | `io_bridge/h264_rate.rs` |
| `REPAINT_HOLD_MAX_US` | 5 s | `ghostframe-client-core/src/repaint_hold.rs` |

| Variable | Effect |
|---|---|
| `GHOSTFRAME_DAMAGE_MODE` | `off`, `shadow`, `on` (default) |
| `GHOSTFRAME_FORCE_FRAME_MODE` | pin `h264` or `tile` (test aid) |
| `GHOSTFRAME_MODE_ENTER_SHARE`, `GHOSTFRAME_MODE_EXIT_SHARE` | move the two shares |
| `GHOSTFRAME_MODE_MOTION_GAP_MS` | live-motion window, 0 to 1000 |
| `GHOSTFRAME_HEADROOM_MIN_BPUS` | headroom guard enter line |
| `GHOSTFRAME_LOSS_OVERRIDE`, `GHOSTFRAME_LOSS_OVERRIDE_THRESHOLD` | enable and move the loss override |
| `GHOSTFRAME_H264_BACKEND` | `auto`, `vaapi`, `openh264` |
| `GHOSTFRAME_CDF53_RLE` | `auto` or `wg` (server encode variant) |
| `GHOSTFRAME_CDF53_DECODE` | `cpu` forces the native client's CPU decode |
