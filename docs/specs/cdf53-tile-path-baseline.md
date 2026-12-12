# CDF 5/3 tile path: baseline of the CPU-encode stack

What `GpuBackend::analyse` + `GpuBackend::finish_tile` cost per frame, scene by
scene, with the CDF 5/3 pass encode on one CPU thread (`encode_passes_sparse`
over i32 coefficients read back from the GPU). It is the "before" for
the CDF 5/3 GPU-encode work; the same
harness runs unchanged on the GPU-encode branch, because it uses only
`FrameBackend::{apply, analyse, finish_tile}` and the `TileOut` they return.

Measured on master at 53abf0cf plus the harness (release build).

## What is measured

Harness: `ghostframe-lib/src/transport/io_bridge/cdf53_tile_path_report.rs`, the
`#[ignore]`d test `cdf53_tile_path_report`. CI never runs it (ignored tests need
no skip-list entry).

Per frame, the worker's two calls (`frame_worker.rs`): `analyse(frame,
escalation candidates)` then `finish_tile(frame, TileRequest { cols, rows,
escalation slots, fallback })`, on a real `GpuBackend` over a real
`GpuFrameProcessor` (X11-style CPU pixels with `FrameDamage::Tiles` hints, and
`Content::Unchanged` ticks when nothing changed). The loop's classifier is not
run; the GPU decides CDF 5/3 versus PalRle, and each scene sets the escalation
and fallback lists as the loop would for that event.

| scene | what happens | escalation / fallback |
|---|---|---|
| idle | `Content::Unchanged` ticks | none |
| typing | one 8x16 glyph cell changes every third frame, other frames unchanged | none |
| scrolling | the page column (left half; text with a photo band every 512 px) shifts 32 px a frame | none |
| video | a moving photo with fresh noise over the whole screen, every frame | none |
| window-switch | one full-screen change to another mixed window, then idle | none |
| h264-exit | the mode-flip handoff: `Control::InvalidateBaseline(1)`, new full-screen mixed content, every tile in `fallback` | all tiles as fallback |
| h264-idle-escalation | tiles left in H.264 state go idle; static screen, 512 candidates a frame, row-major (`detect_escalation_candidates`) until every tile is covered | 512 escalation slots a frame |

Content is deterministic (integer-only generators, fixed seeds): glyph rows in
six ink colours on light grey, photo-like gradients with texture, and a noise
patch. 4 warm-up frames, then the measured frames. 3 runs per cell, each on a
fresh processor; the statistics pool the frames of all runs.

Columns: `dirty/f` tiles the GPU reported changed; `CDF53 tiles/f (max)` tiles
out of `cdf53_dirty` + `cdf53_escalation` + `cdf53_fallback`, mean per frame and
the largest frame; `PalRle tiles/f` the GPU classifier's PalRle list;
`CDF53 bytes/f` the encoded pass bytes of those tiles (PalRle is not counted);
`analyse` / `finish` / `total` wall time in microseconds, p50 / p95 / max;
`cpu` CPU time of the calling thread over both calls (`getrusage(RUSAGE_THREAD)`,
it includes time spent spinning on a fence) p50 / p95. The second table is
`TileTimings` (`coef_read_ns`, `coef_encode_ns`, mean per frame; filled because
the harness enables the `ghostframe::io_bridge::diag` trace target alone):
`coef_encode` is the CPU pass encode, and for fallback tiles it also holds the
GPU forward round trip.

The digest is FNV-1a 64 over every CDF 5/3 output of the scene, in a stable
order (frame index, then the dirty list sorted by tile coordinate, escalation
slots in order, fallback sorted by tile coordinate; tile coordinates,
`present_passes`, each pass index, length and bytes). Equal digests on the
GPU-encode branch mean byte-identical wire payloads. idle and typing share one
digest because they output no CDF 5/3 tile at all (see Findings).

The recorded digests predate the little-endian CDF 5/3 framing (#521), so they no longer reproduce.

## Reproduce

```
<gpu-run-wrapper> cargo test -p ghostframe-lib --release --lib \
    cdf53_tile_path_report -- --ignored --nocapture
```

About two minutes. One test, release, GPU wrapper, nothing else on the GPU. The
test fails if a cell's digest differs between its 3 runs, or if video,
window-switch, h264-exit or h264-idle-escalation emit no CDF 5/3 tile.
Timings vary a few percent between invocations; digests do not (two
invocations compared identical on all 21 cells).

## Host

- GPU: AMD Radeon RX 480 (RADV POLARIS10), Mesa 26.2.7, Vulkan compute.
- CPU: AMD Ryzen 5 3600 6-core.
- Kernel 7.3.0.

## Results on master

| layout | scene | frames/run | dirty/f | CDF53 tiles/f (max) | PalRle tiles/f | CDF53 bytes/f | analyse us p50/p95/max | finish us p50/p95/max | total us p50/p95/max | cpu us p50 / p95 | digest |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1920x1080 | idle | 45 | 0.0 | 0.0 (0) | 0.0 | 0 | 136 / 143 / 156 | 1 / 2 / 3 | 137 / 144 / 157 | 36 / 43 | 04fb233f5cf3de49 |
| 1920x1080 | typing | 45 | 0.3 | 0.0 (0) | 0.3 | 0 | 140 / 331 / 398 | 1 / 4 / 12 | 141 / 334 / 404 | 44 / 574 | 04fb233f5cf3de49 |
| 1920x1080 | scrolling | 20 | 1020.0 | 252.0 (300) | 768.0 | 558437 | 4709 / 4864 / 4984 | 20717 / 25635 / 25850 | 25431 / 30451 / 30613 | 21737 / 26558 | 8087bbf2dfd6130b |
| 1920x1080 | video | 12 | 2040.0 | 2040.0 (2040) | 0.0 | 4430975 | 7112 / 7345 / 7386 | 172462 / 175033 / 175891 | 179685 / 182250 / 182900 | 171734 / 174672 | 81af86548323057b |
| 1920x1080 | window-switch | 20 | 102.0 | 55.8 (1116) | 46.2 | 132532 | 139 / 243 / 6192 | 1 / 14 / 100963 | 140 / 257 / 107155 | 37 / 1012 | a2e8437ee7913ac9 |
| 1920x1080 | h264-exit | 5 | 2040.0 | 2040.0 (2040) | 924.0 | 5904591 | 5478 / 5529 / 5529 | 209992 / 211382 / 213928 | 215470 / 216851 / 219457 | 208417 / 209283 | 05f46b152510c094 |
| 1920x1080 | h264-idle-escalation | 4 | 0.0 | 510.0 (512) | 0.0 | 1455401 | 966 / 995 / 1001 | 51869 / 54151 / 54169 | 52824 / 55095 / 55164 | 51822 / 53819 | a93b6d10ff738673 |
| 3840x2160 | idle | 45 | 0.0 | 0.0 (0) | 0.0 | 0 | 209 / 236 / 246 | 1 / 1 / 2 | 210 / 237 / 248 | 38 / 42 | 04fb233f5cf3de49 |
| 3840x2160 | typing | 45 | 0.3 | 0.0 (0) | 0.3 | 0 | 240 / 615 / 646 | 1 / 6 / 7 | 241 / 620 / 652 | 54 / 948 | 04fb233f5cf3de49 |
| 3840x2160 | scrolling | 20 | 4080.0 | 1008.0 (1200) | 3072.0 | 2222975 | 18155 / 18375 / 18442 | 82752 / 97813 / 101508 | 100890 / 116107 / 119829 | 85172 / 99958 | 25a47186bcec78a2 |
| 3840x2160 | video | 12 | 8160.0 | 8160.0 (8160) | 0.0 | 17852792 | 28736 / 29094 / 29411 | 694174 / 700426 / 700696 | 722879 / 728505 / 729432 | 693280 / 699435 | c67fdd6cca6860c6 |
| 3840x2160 | window-switch | 20 | 408.0 | 216.0 (4320) | 192.0 | 519036 | 231 / 349 / 23575 | 1 / 16 / 393533 | 233 / 354 / 417108 | 40 / 814 | 1cc4b5a109b970fb |
| 3840x2160 | h264-exit | 5 | 8160.0 | 8160.0 (8160) | 3840.0 | 23491989 | 22438 / 23088 / 23093 | 836996 / 867356 / 874334 | 859904 / 889526 / 896874 | 828281 / 857246 | 1d5c443757ace290 |
| 3840x2160 | h264-idle-escalation | 16 | 0.0 | 510.0 (512) | 0.0 | 1471504 | 993 / 1045 / 1068 | 50692 / 61682 / 61869 | 51719 / 62675 / 62852 | 50771 / 61713 | 80580eefc552da2e |
| 3840x1080 | idle | 45 | 0.0 | 0.0 (0) | 0.0 | 0 | 170 / 181 / 206 | 1 / 1 / 2 | 171 / 182 / 207 | 36 / 39 | 04fb233f5cf3de49 |
| 3840x1080 | typing | 45 | 0.3 | 0.0 (0) | 0.3 | 0 | 183 / 531 / 562 | 2 / 5 / 11 | 185 / 537 / 567 | 49 / 1027 | 04fb233f5cf3de49 |
| 3840x1080 | scrolling | 20 | 2040.0 | 504.0 (600) | 1536.0 | 1115318 | 9456 / 9688 / 9922 | 41325 / 50994 / 51385 | 50837 / 60509 / 60930 | 42940 / 52628 | f8035ddae3f686ea |
| 3840x1080 | video | 12 | 4080.0 | 4080.0 (4080) | 0.0 | 8944513 | 14529 / 14721 / 16249 | 348120 / 351965 / 353705 | 362615 / 366482 / 369851 | 348337 / 350465 | 2778051f02da4192 |
| 3840x1080 | window-switch | 20 | 204.0 | 111.6 (2232) | 92.4 | 269561 | 177 / 289 / 12688 | 1 / 13 / 202969 | 178 / 294 / 215542 | 38 / 680 | bcaaa5ec39ee8817 |
| 3840x1080 | h264-exit | 5 | 4080.0 | 4080.0 (4080) | 1848.0 | 11700936 | 11280 / 11372 / 11495 | 416142 / 418885 / 424818 | 427193 / 430206 / 436098 | 412437 / 415154 | a1fd63bbdff91c56 |
| 3840x1080 | h264-idle-escalation | 8 | 0.0 | 510.0 (512) | 0.0 | 1469955 | 967 / 1004 / 1009 | 51434 / 54421 / 54588 | 52401 / 55421 / 55554 | 50822 / 54812 | 82e722afe7eb2631 |



`TileTimings`, mean per frame:

| layout | scene | coef_read us/f | coef_encode us/f | dirty tiles/f | escalation tiles/f | fallback tiles/f |
|---|---|---|---|---|---|---|
| 1920x1080 | idle | 0 | 0 | 0 | 0 | 0 |
| 1920x1080 | typing | 0 | 0 | 0 | 0 | 0 |
| 1920x1080 | scrolling | 217 | 21360 | 252 | 0 | 0 |
| 1920x1080 | video | 1876 | 170511 | 2040 | 0 | 0 |
| 1920x1080 | window-switch | 54 | 4959 | 56 | 0 | 0 |
| 1920x1080 | h264-exit | 1064 | 208110 | 1116 | 0 | 924 |
| 1920x1080 | h264-idle-escalation | 620 | 50180 | 0 | 510 | 0 |
| 3840x2160 | idle | 0 | 0 | 0 | 0 | 0 |
| 3840x2160 | typing | 0 | 0 | 0 | 0 | 0 |
| 3840x2160 | scrolling | 817 | 85154 | 1008 | 0 | 0 |
| 3840x2160 | video | 7143 | 686352 | 8160 | 0 | 0 |
| 3840x2160 | window-switch | 177 | 19414 | 216 | 0 | 0 |
| 3840x2160 | h264-exit | 3822 | 837370 | 4320 | 0 | 3840 |
| 3840x2160 | h264-idle-escalation | 476 | 50582 | 0 | 510 | 0 |
| 3840x1080 | idle | 0 | 0 | 0 | 0 | 0 |
| 3840x1080 | typing | 0 | 0 | 0 | 0 | 0 |
| 3840x1080 | scrolling | 411 | 42661 | 504 | 0 | 0 |
| 3840x1080 | video | 3645 | 344110 | 4080 | 0 | 0 |
| 3840x1080 | window-switch | 91 | 10018 | 112 | 0 | 0 |
| 3840x1080 | h264-exit | 1807 | 412855 | 2232 | 0 | 1848 |
| 3840x1080 | h264-idle-escalation | 522 | 50595 | 0 | 510 | 0 |

## Findings

- `finish_tile` is the CPU encode. `coef_encode` is 95 to 99 % of `finish` in
  every scene with CDF 5/3 output, and `cpu` equals `finish`: one thread
  saturated. Full-screen CDF 5/3 costs about 85 us a tile (video: 172 ms at
  1080p, 694 ms at 4K, 348 ms at 3840x1080); the coefficient read (i32 to i16)
  is 1 %. `analyse` is GPU time plus the upload: 7 / 29 / 15 ms for a
  full-screen video frame, 0.13 to 0.2 ms idle.
- The classifier sends most real-looking content to PalRle. Text-and-photo
  mixes put 20 to 55 % of the changed tiles on CDF 5/3 (window-switch's change
  frame: 1116 of 2040 tiles at 1080p); typing is PalRle only (one tile a
  change), so idle and typing have no CDF 5/3 output and their digest only
  proves that.
- h264-exit is the worst frame the tile path makes: 216 ms at 1080p, 860 ms at
  4K for one frame, every tile CDF 5/3 (the GPU's list plus the fallback
  forward, which re-encodes tiles PalRle already classified).
- h264-idle-escalation costs 52 ms a frame (512 tiles, about 100 us each, a
  little more than a dirty tile because of the per-slot read) for 4 / 16 / 8
  frames.
- window-switch: the single change frame costs 107 ms (1080p) to 417 ms (4K);
  the following idle frames are 1 us in `finish`.

