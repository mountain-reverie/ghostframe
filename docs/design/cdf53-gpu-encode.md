# CDF 5/3 encode on the GPU

**Status:** describes the server's CDF 5/3 tile encode as it runs on the GPU:
the forward transform, the bit-planes, the presence mask, the RLE and the
packing of the wire payload are all one compute dispatch per tile list. The
host reads back the payload and a 48-byte record per tile, checks every
record, and cuts it into the same `Cdf53Encoded` the CPU encoder returned.
`cdf53::encode_passes_sparse` no longer runs on the CPU in production; it is
the oracle the GPU is held to, byte for byte.

This note names code by file and function or constant, not by line. When a
constant here disagrees with the code, the code is right and this note is
stale.

## 1. What runs where

`ghostframe-lib/src/capture/shaders/cdf53_encode.comp` is one source with
three builds, each a checked-in SPIR-V file made by `just shaders`
(`ci/shaders.sh`):

| File | What it is | Used by |
|---|---|---|
| `cdf53_forward.spv` | the transform only: 3 x 1024 `i32` coefficients per tile | the `cdf53-diag` build's diff log |
| `cdf53_encode_sg.spv` | transform and encode; RLE scans with subgroup shuffles and ballots in 32-lane clusters | production, where the device allows it |
| `cdf53_encode_wg.spv` | transform and encode; RLE scans in workgroup memory, basic compute only | production everywhere else; the fallback |

One workgroup of 96 invocations handles one listed tile (3 channels x 32
lines). The transform's lifting block is generated
(`gpu_pipeline/cdf53_shader_gen.rs`) and checked against the CPU forward by
`cdf53_forward_gate_tests`.

Three tile lists are encoded, each into its own `Cdf53Out` (payload buffer,
record buffer, byte counter; `gpu_pipeline/mod.rs`):

- **The frame's dirty list.** Dispatched indirectly from the compact list
  inside `analyse`, on every frame whatever the codec mode
  (`record_cdf53_encode` in `gpu_pipeline/frame.rs`). The byte counter is
  zeroed in `record_cdf53_compact`'s own fill and barrier, so an idle frame
  costs one indirect dispatch of zero workgroups, not a second fill.
- **The idle-escalation candidates.** Up to `MAX_ESCALATION_PER_FRAME` (512)
  tiles, dispatched directly.
- **The fallback tiles** (`GpuFrameProcessor::encode_cdf53_tiles`): tiles
  that no tile encoder will carry, such as the exit repaint after H.264. The
  tiles are uploaded as one small image per chunk of 512, one GPU round trip
  per chunk.

## 2. The record

Per list slot the shader writes a record of `RECORD_WORDS` (12) `u32`, and the
tile's payload at a 4-byte aligned offset of the list's payload buffer. The
payload is the concatenation of the passes `encode_passes_sparse` returns, in
ascending pass order. Record words (as in the module doc of
`gpu_pipeline/cdf53_encode.rs`):

```text
0       byte offset of the payload       1  byte length
2       present_passes (low 16) | status << 16   (0 ok, 1 no room)
3..=9   per-pass byte lengths, u16 x 14, pass 0 in the low half of word 3
10      the tile index the slot encoded (what the shader read from its list)
11      zero
```

Space comes from one `atomicAdd` on the list's byte counter (`used`), so the
tiles of a list are packed in whatever order the workgroups ran. A tile whose
space would end past `cap_bytes` gets status 1 and writes nothing. The shader
copies the payload out as whole 32-bit words from workgroup memory: no
8-bit storage capability is needed.

The record and the payload are GPU-written memory. `decode_slot` and
`decode_record` (`cdf53_encode.rs`) check all of it before anything is
trusted: the status, 4-byte alignment, that `offset + length` lies inside the
payload buffer and inside the bytes the counter says were handed out, the tile
index in word 10 against the tile the slot was listed for (the compact list
entry for the dirty list, the candidate for escalation, the position in the
batch for the fallback; a record written for another tile, or never written,
is refused), the zero word 11, that pass 0 is present, that no bit past the last pass is set,
that the 14 lengths add up to the record's length, that no absent pass has
bytes and no present pass is empty, that pass 0 starts with the big-endian
`present_passes`, and that each present pass's three channel streams (a
2-byte length and that many bytes) end exactly at the pass's end, and that
each stream RLE-decodes to exactly 128 bytes (one bit-plane; counted as
`cdf53::rle_expanded_len` counts, without decoding, three streams at a time:
the scan costs about 1 ns per payload byte, see section 8). The
cross-record overlap of two tiles' bytes is not checked (that would cost
O(n log n)): a record that points into another tile's bytes is still
bounds-safe, and the oracle tests catch a shader that does it.

The view the frame lends to `finish_tile` (`FrameOutputs`) decodes records on
request. A slot the GPU did not dispatch this frame (escalation slots beyond
the count) is never decoded: it would hold an earlier frame's record.

## 3. The two variants, and which runs

The subgroup variant needs the 32 roles of a channel in one aligned 32-lane
cluster. `plan_subgroups` (`cdf53_encode.rs`) says when that holds:

- `Native`: the device's subgroup size is a multiple of 32 (an RX 480 under
  RADV has a fixed 64).
- `Pinned32`: the device's own size is smaller, but `VK_EXT_subgroup_size_control`
  lets the compute stage demand 32-lane full subgroups, and three of them fit
  a workgroup. The pipeline is built with a required subgroup size
  (`build_compute_pipeline_sized` in `pipeline_builder.rs`) and
  `REQUIRE_FULL_SUBGROUPS`.
- Neither: no subgroup pipeline is built (lavapipe's subgroup size is 8).

The workgroup variant needs 96 invocations and `SHARED_BYTES_WG` (29,148 B) of
workgroup memory; the subgroup one declares 18,396 B. Vulkan guarantees only
16,384 B of `maxComputeSharedMemorySize` in every version from 1.0 to 1.4
(32,768 B is required only by the Roadmap 2026 profile), so
`device_can_run_encode` is a real check and a device below the figure refuses
to start, naming the limit. A test asserts `SHARED_BYTES_WG <= 32768` so a
shader change that outgrows the common 32 KB fails in CPU tests.

`GHOSTFRAME_CDF53_RLE=wg` forces the workgroup variant (`Cdf53RleChoice`,
`config.rs`; the probe is in AGENTS.md).

## 4. The start-up self-test and the refusal policy

When a processor is built, `select_cdf53_encoder` encodes `self_test_tiles()`
(36 tiles: flat extremes, a checkerboard, stripes, a corner impulse, noise, a
gradient and a 2x2-block checkerboard, at four seeds each) with each
candidate variant and compares every result with `Cdf53Encoded::of_tile`, the
CPU encoder. This is validation only; the CPU result is never sent.
The self-test runs the direct-dispatch fallback path only (at most 36
workgroups, the byte counter zeroed in the encode stage itself); the production
dirty path is an indirect dispatch with the counter zeroed in the compact
stage, which only the GPU gate tests (`cdf53_encode_gate_tests`) cover.
`choose_encoder` applies the policy:

1. A subgroup variant that was built is tested first; if it passes, it is used.
2. Otherwise (none built, `wg` forced, or it failed) the workgroup variant is
   tested; if it passes it is used, and a failed subgroup variant is logged as
   a warning.
3. If neither passes, `GpuFrameProcessor` construction fails with
   `GpuError::Cdf53Encode` naming both reasons, and the daemon does not
   start (`require_gpu_backend` turns it into `BridgeError::NoGpu`). There is
   no tile path to fall back to: a GPU that cannot reproduce the CPU encoder is
   not trusted with any tile.

The journal says which variant ran: the info line `CDF 5/3 GPU encode` with
`encoder=`, `subgroup_plan=` and `reason=`.

The self-test is the only net on a machine that is not the developer's, so
the tests hold the shader to it from outside as well: the gate tests build
processors with `GpuFrameProcessor::unchecked` (no self-test) and compare each
variant, the frame's dirty and escalation lists, the fallback batches and a
capacity overflow with the CPU encoder. A shader mutation fails both nets
independently (the construction refuses, and the gate tests fail on their own
assertions).

## 5. A refused record

A record the checks in section 2 refuse (or status 1) is not trusted, and the
tile is not dropped:

- **Dirty or escalation list, frame with pixels:** `finish_tile`
  (`io_bridge/frame_backend.rs`) logs (see below), then `reencode_refused`
  encodes each refused tile again as a new tile, from the frame's own pixels,
  **on the CPU** (`Cdf53Encoded::of_tile`, the oracle the start-up self-test
  holds the shader to), and emits it in the same frame in the list it came
  from. The dirty list keeps its order. The GPU is deliberately not asked
  again: a tile the shader gets wrong deterministically would be refused again,
  the baseline would be invalidated, the whole screen repainted every frame and
  the tile would never arrive. Each tile is encoded on its own, so one cannot
  sink the others, and the CPU result is the same bytes the shader is held to,
  so the client sees nothing different.
- **No pixels** (an unchanged tick: idle escalation happens on exactly those,
  and its pixel source is empty): there is nothing to encode from. The baseline
  is invalidated (`invalidate_baseline(1)`), the escalation slot stays empty
  and the dirty placeholder is dropped, and the next frame repaints the tile.
- **A fallback batch:** a refused record fails the batch. The caller
  (`commit_cdf53_fallback`) logs, invalidates and retries, as it did.

The warning `cdf53 GPU record refused` (fields `refused`, `first_reason`,
`frames_in_a_row`) is written at most once per frame, and only when the count
of consecutive refusing frames is a power of two (1, 2, 4, 8, ...;
`log_gpu_failure`), so a persistent shader fault does not become a line per
tile (the journal's rate limit would hide the cause). The count resets on a
frame with no refusal. The related message is `cdf53 refused records have no
pixels to be encoded again from` (the baseline was invalidated).

## 6. Counters

On the per-frame trace (`io_bridge/frame.rs`) `TileTimings` has
`payload_copy_ns` (checking and copying dirty and escalation payloads out of
the mapped buffers into `Cdf53Encoded`) and `fallback_encode_ns` (the whole
fallback encode, GPU round trips included, and the CPU re-encode of refused
records), and the trace carries `blocking_encodes_total`. These replace
`coef_read_ns` and `coef_encode_ns`, which measured a different thing (reading
12 KiB of coefficients per tile and encoding them on the CPU): the two sets
of columns are not comparable.

## 7. Memory

The frame's dirty payload buffer is `MAX_FRAME_TILES` (16,384, two 4K screens)
x `MAX_TILE_PAYLOAD` (14 passes x 776 B, 10,864 B) = 178 MB, against the 201 MB
coefficient buffer it replaces. The escalation and fallback buffers are 512 x
10,864 B. Under `cdf53-diag` (the e2e image) the coefficient buffer stays beside
it, because the diff log reads it.

## 8. Measured

Machine: RX 480 (RADV, subgroup 64, the subgroup variant). The measurement is
the `cdf53_tile_path_report` harness over seven scenes and three layouts
(`docs/specs/cdf53-tile-path-baseline.md` has the baseline on the CPU encode),
three runs on this branch against six on master; digests of every scene are
identical to master's, in all layouts, for both variants.

GPU time, from timestamps around the same dispatches in one command buffer
(`cdf53_encode_gpu_time`, 512 tiles per dispatch, median of 30; microseconds
per tile): the forward-only stage costs 1.5 to 1.7, the workgroup variant 1.5
to 1.7, the subgroup variant 1.1 to 1.2 (noise, photograph-like, text-like and
mixed tiles). The forward-only stage writes 12 KiB per tile into host-visible
memory, so it is not a floor for the encode: the encode writes only the
payload. An encode dispatch over an empty list (counter fill, barriers, zero
workgroups) costs about 10 us per frame. At 8,160 tiles (a full 4K screen) that
is about 9 ms (subgroup) or 12 ms (workgroup) of GPU time per frame, which in
H.264 mode is spent on a dirty list nobody reads and competes with VA-API for
the GPU.

Wall time per frame, microseconds, medians over runs (master, then this
branch):

| 3840x2160 scene | total p50 | analyse p50 | CPU p50 |
|---|---|---|---|
| video (8,160 CDF 5/3 tiles) | 725,790 to 41,956 | 29,068 to 20,364 | 692,086 to 23,509 |
| h264-exit (4,320 dirty, 3,840 fallback) | 867,375 to 72,569 | 22,607 to 17,041 | 828,447 to 39,676 |
| scrolling | 116,152 to 20,558 | 18,567 to 17,439 | 85,222 to 5,422 |
| idle | 237 to 218 | 236 to 217 | 38 to 38 |

`analyse` falls, most likely because master's frame wrote the coefficients
(12 KiB per tile) to host memory and the encode writes the payload only (the
cause was not isolated). In the 4K video scene,
`finish_tile` p95 is 21.6 ms, of which `payload_copy` is 20.8 ms per frame. In the
4K h264-exit scene `finish_tile` p95 is 56 ms: `payload_copy` is 11.9 ms
and the fallback encode 28.6 ms per frame for 3,840 tiles in eight round trips
(about 7.4 us per tile against about 1.5 us of GPU time per tile).

Most of that is the record check's RLE-length scan (section 2), about 1 ns per
payload byte: before it was added the same scenes read 6.1 ms (`payload_copy`
5.3 ms) and 31 to 39 ms (`payload_copy` 3.0 ms, fallback encode 15.6 ms).
Noise is its worst case (2.2 KB a tile, close to one token a byte, a chain of
dependent loads); the tables above are one run of the harness, not the median
of three, and the 4K scrolling scene, which is nearer real content, goes from
1.0 to 3.2 ms of `finish_tile` p95. The three channel streams of a pass are
scanned together, which cut the cost to a third of the single-stream scan.

The workgroup variant, forced on the same GPU, matches master's digests too
and costs 2.9 ms more `analyse` at 4K video (23.3 ms against 20.5 ms), which
is the 0.37 us per tile the GPU time test shows times 8,160 tiles.
