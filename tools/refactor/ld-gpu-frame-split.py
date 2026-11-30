#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Split the two monster functions of `gpu_pipeline/frame.rs`: a pure move.

Review 2026-11-25, LD-6 (PR "ld/gpu-frame-split"). This moves the blocks of

  * `record_shared_stages` (412 lines) into five methods, one per stage group:
        record_compact_scan     Stage 1.5a/b   palrle_compact, indirect args
        record_cdf53_compact    Stage 4a/4b    cdf53_compact, its indirect args
        record_cdf53_forward    Stage 4c/4d    forward wavelet, escalation
        record_palette_fold     Stage 2a/2b    palette fold, subset fold
        record_palrle_index     Stage 3        pal_rle_index
  * `process_frame_with_imported` (370 lines) into
        process_first_frame     the `prev_image.is_none()` branch
        record_frame            "subsequent frames" up to `end_command_buffer`
        read_back_dirty_tiles   step 7, the SAD read-back and its diagnostic

(LD.md calls the last three `prepare_frame_resources` / `record_frame` /
`read_back_analysis`; the submit is one line and stays in the caller, and the
descriptor-set bookkeeping is already part of the recorded block.)

What changes is glue and indentation (the first-frame branch loses one level
and rustfmt rewraps it); every statement, comment and SAFETY note is moved.
Descriptor-set guards keep their drop order: a stage's guards are locals of
its method, the caller's earlier guards are locals of the caller, so an early
`?` still unwinds newest first; `RecordedFrame` declares its fields in reverse
creation order and the caller destructures it in creation order, as
`SharedStageGuards` already does.

Usage (repository root):

    tools/refactor/ld-gpu-frame-split.py                 # rewrite frame.rs
    tools/refactor/ld-gpu-frame-split.py --verify-against <unsplit frame.rs>

`--verify-against` compares the unsplit file with the split `frame.rs` ignoring
whitespace and trailing commas (what rustfmt changes), and checks that every
moved block occurs in the result exactly once. It refuses nothing else: run it
on a rebased `frame.rs` by resetting that file and re-running the script.
"""

import re
import subprocess
import sys

FRAME = "ghostframe-lib/src/capture/gpu_pipeline/frame.rs"

SHARED_HEAD = "    ) -> Result<SharedStageGuards<'a>, GpuError> {\n"
SHARED_OK = "        Ok(SharedStageGuards {\n"
BAR = "        // ============================================================\n"

PFI_HEAD = "    ) -> Result<FrameAnalysis, GpuError> {\n        let FrameGeometry {\n"
FIRST_START = "        // --- First frame: no SAD (no prev to compare), mark all dirty, run\n"
SUBSEQ_START = "        // --- Subsequent frames: both SAD and NV12 in one command buffer ---\n"
SUBMIT_START = "        // 6. Submit and wait on the persistent fence.\n"
READ_START = "        // 7. Read SAD values\n"
STEP8_START = "        // 8. Per-frame descriptor sets are freed when their RAII guards drop\n"


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def cut(text, start, end, after=0):
    i = text.index(start, after)
    j = text.index(end, i + len(start))
    return i, j


def squash(s):
    """Whitespace- and trailing-comma-insensitive form."""
    s = re.sub(r"\s+", "", s)
    return re.sub(r",([)\]}])", r"\1", s)


def dedent(block, n):
    out = []
    for line in block.split("\n"):
        out.append(line[n:] if line.startswith(" " * n) else line)
    return "\n".join(out)


def build(text):
    blocks = []  # every moved block, for the verifier

    # ---------------- record_shared_stages ----------------
    h = text.index(SHARED_HEAD)
    body_start = h + len(SHARED_HEAD)
    ok = text.index(SHARED_OK, body_start)
    body = text[body_start:ok]
    m = [
        body.index("        // Stage 1.5: zero compact_count"),
        body.index("        // Stage 4a: cdf53_compact dispatch.\n"),
        body.index(BAR + "        // Stage 4c: cdf53_forward"),
        body.index(BAR + "        // Stage 2a: palette_fold"),
        body.index(BAR + "        // Stage 3: pal_rle_index"),
        len(body),
    ]
    assert m == sorted(m) and m[0] == 0, m
    s1, s2, s3, s4, s5 = (body[m[i] : m[i + 1]] for i in range(5))
    blocks += [s1, s2, s3, s4, s5]

    lt = "ScopedDescriptorSets<'a>"
    new_shared_body = (
        "        let (palrle_compact_ds_guard, palrle_indirect_args_ds_guard) =\n"
        "            self.record_compact_scan(cmd, cols, rows)?;\n"
        "        let (cdf53_compact_ds_guard, cdf53_indirect_args_ds_guard) =\n"
        "            self.record_cdf53_compact(cmd, cols, rows)?;\n"
        "        let (cdf53_forward_ds_guard, cdf53_escalation_ds_guard) =\n"
        "            self.record_cdf53_forward(cmd, current_view, cols, rows, escalation_count)?;\n"
        "        let (\n"
        "            palette_fold_ds_guard,\n"
        "            palette_subset_fold_init_ds_guard,\n"
        "            palette_subset_fold_ds_guard,\n"
        "            pal_id_bytes,\n"
        "        ) = self.record_palette_fold(cmd)?;\n"
        "        let pal_rle_index_ds_guard = self.record_palrle_index(cmd, current_view, cols)?;\n\n"
    )
    stage_fns = (
        "\n    /// Stage 1.5a/b: zero the palrle_compact count, scan the tiles, and\n"
        "    /// write the indirect arguments.\n"
        "    ///\n    /// # Safety\n    ///\n    /// As [`Self::record_shared_stages`].\n"
        f"    unsafe fn record_compact_scan<'a>(\n        &'a self,\n        cmd: vk::CommandBuffer,\n        cols: u32,\n        rows: u32,\n    ) -> Result<({lt}, {lt}), GpuError> {{\n"
        + s1
        + "        Ok((palrle_compact_ds_guard, palrle_indirect_args_ds_guard))\n    }\n\n"
        "    /// Stage 4a/4b: the cdf53 compact scan and its indirect-args writer.\n"
        "    ///\n    /// # Safety\n    ///\n    /// As [`Self::record_shared_stages`].\n"
        f"    unsafe fn record_cdf53_compact<'a>(\n        &'a self,\n        cmd: vk::CommandBuffer,\n        cols: u32,\n        rows: u32,\n    ) -> Result<({lt}, {lt}), GpuError> {{\n"
        + s2
        + "        Ok((cdf53_compact_ds_guard, cdf53_indirect_args_ds_guard))\n    }\n\n"
        "    /// Stage 4c/4d: the CDF 5/3 forward wavelet and, when there are\n"
        "    /// idle-escalation candidates, its escalation pass.\n"
        "    ///\n    /// # Safety\n    ///\n    /// As [`Self::record_shared_stages`].\n"
        f"    unsafe fn record_cdf53_forward<'a>(\n        &'a self,\n        cmd: vk::CommandBuffer,\n        current_view: vk::ImageView,\n        cols: u32,\n        rows: u32,\n        escalation_count: u32,\n    ) -> Result<({lt}, Option<{lt}>), GpuError> {{\n"
        + s3
        + "        Ok((cdf53_forward_ds_guard, cdf53_escalation_ds_guard))\n    }\n\n"
        "    /// Stage 2a/2b: palette fold, then the subset fold. Returns the guards\n"
        "    /// and the per-tile palette-id buffer size the final barrier reuses.\n"
        "    ///\n    /// # Safety\n    ///\n    /// As [`Self::record_shared_stages`].\n"
        f"    unsafe fn record_palette_fold<'a>(\n        &'a self,\n        cmd: vk::CommandBuffer,\n    ) -> Result<({lt}, {lt}, {lt}, vk::DeviceSize), GpuError> {{\n"
        + s4
        + "        Ok((\n            palette_fold_ds_guard,\n            palette_subset_fold_init_ds_guard,\n            palette_subset_fold_ds_guard,\n            pal_id_bytes,\n        ))\n    }\n\n"
        "    /// Stage 3: pal_rle_index.\n"
        "    ///\n    /// # Safety\n    ///\n    /// As [`Self::record_shared_stages`].\n"
        f"    unsafe fn record_palrle_index<'a>(\n        &'a self,\n        cmd: vk::CommandBuffer,\n        current_view: vk::ImageView,\n        cols: u32,\n    ) -> Result<{lt}, GpuError> {{\n"
        + s5
        + "        Ok(pal_rle_index_ds_guard)\n    }\n"
    )
    # The staged methods go after `record_shared_stages`, which ends with the
    # `Ok(SharedStageGuards { .. })` literal and the fn's closing brace.
    end_of_shared = text.index("    }\n", ok) + len("    }\n")
    text = (
        text[:body_start]
        + new_shared_body
        + text[ok:end_of_shared]
        + stage_fns
        + text[end_of_shared:]
    )

    # ---------------- process_frame_with_imported ----------------
    h = text.index("unsafe fn process_frame_with_imported(")
    pfi_head = text.index(PFI_HEAD, h)
    first_i = text.index(FIRST_START, pfi_head)
    subseq_i = text.index(SUBSEQ_START, first_i)
    submit_i = text.index(SUBMIT_START, subseq_i)
    read_i = text.index(READ_START, submit_i)
    step8_i = text.index(STEP8_START, read_i)

    first_all = text[first_i:subseq_i]  # comment + `if prev_image.is_none() { .. }`
    cond = "        if self.prev_image.is_none() {\n"
    ci = first_all.index(cond)
    first_comment = first_all[:ci]
    inner_start = ci + len(cond)
    inner_end = first_all.rindex("        }\n")
    first_inner = first_all[inner_start:inner_end]
    record_block = text[subseq_i:submit_i]
    submit_block = text[submit_i:read_i]
    read_block = text[read_i:step8_i]
    # The branch ends in `return Ok(FrameAnalysis { .. });`; as the last
    # expression of its own function that is `Ok(FrameAnalysis { .. })`
    # (clippy::needless_return). Everything else is moved as it is.
    ret_at = first_inner.rindex("            return Ok(FrameAnalysis {\n")
    first_head = first_inner[:ret_at]
    first_ret = first_inner[ret_at:]
    assert first_ret.rstrip().endswith("});"), first_ret[-40:]
    first_tail = first_ret.replace("            return Ok(", "            Ok(", 1).rstrip()
    first_tail = first_tail[: -len(";")] + "\n"
    blocks += [
        first_comment,
        dedent(first_head, 4),
        dedent(first_tail, 4),
        record_block,
        submit_block,
        read_block,
    ]

    new_first_call = (
        first_comment
        + cond
        + "            return self.process_first_frame(current, geom, nv12_layout, escalation_count);\n"
        "        }\n\n"
    )
    new_mid = (
        "        let RecordedFrame {\n"
        "            cmd,\n"
        "            sad_ds_guard,\n"
        "            nv12_ds_guard,\n"
        "            analysis_ds_guard,\n"
        "            guards,\n"
        "        } = self.record_frame(current, geom, nv12_layout, escalation_count, runs)?;\n\n"
        + submit_block
        + "        let dirty = self.read_back_dirty_tiles(tile_count);\n\n"
    )
    text = text[:first_i] + new_first_call + new_mid + text[step8_i:]
    # What stays in the caller no longer reads the NV12 buffer handle.
    old_prelude = (
        "        let Nv12OutputLayout {\n            buffer: nv12_buffer,\n"
        "            y_stride: nv12_y_stride,\n            uv_offset: nv12_uv_offset,\n"
        "            uv_stride: nv12_uv_stride,\n        } = nv12_layout;\n"
    )
    new_prelude = (
        "        let Nv12OutputLayout {\n            y_stride: nv12_y_stride,\n"
        "            uv_offset: nv12_uv_offset,\n            uv_stride: nv12_uv_stride,\n"
        "            ..\n        } = nv12_layout;\n"
    )
    assert text.count(old_prelude) == 1, text.count(old_prelude)
    text = text.replace(old_prelude, new_prelude, 1)

    pre = (
        "        let FrameGeometry {\n            width,\n            height,\n            cols,\n            rows,\n        } = geom;\n"
        "        let tile_count = geom.tile_count();\n"
    )
    first_fn = (
        "    /// The first frame (no `prev_image` yet): NV12 + tile_analysis + the\n"
        "    /// snapshot, every tile dirty. Split from `process_frame_with_imported`.\n"
        "    unsafe fn process_first_frame(\n"
        "        &mut self,\n        current: &PrevFrame,\n        geom: FrameGeometry,\n        nv12_layout: Nv12OutputLayout,\n        escalation_count: u32,\n"
        "    ) -> Result<FrameAnalysis, GpuError> {\n"
        + pre
        + "        let Nv12OutputLayout {\n            y_stride: nv12_y_stride,\n            uv_offset: nv12_uv_offset,\n            uv_stride: nv12_uv_stride,\n            ..\n        } = nv12_layout;\n"
        + dedent(first_head, 4)
        + dedent(first_tail, 4)
        + "    }\n\n"
    )
    record_fn = (
        "    /// Every later frame: the SAD, NV12 and analysis dispatches, the shared\n"
        "    /// stages and the host-readback barriers, recorded into the frame's\n"
        "    /// command buffer (ended, not yet submitted). The returned guards must\n"
        "    /// outlive the fence wait.\n"
        "    unsafe fn record_frame<'a>(\n"
        "        &'a self,\n        current: &PrevFrame,\n        geom: FrameGeometry,\n        nv12_layout: Nv12OutputLayout,\n        escalation_count: u32,\n        runs: Option<&[RowRun]>,\n"
        "    ) -> Result<RecordedFrame<'a>, GpuError> {\n"
        + pre
        + "        let Nv12OutputLayout {\n            buffer: nv12_buffer,\n            y_stride: nv12_y_stride,\n            uv_offset: nv12_uv_offset,\n            uv_stride: nv12_uv_stride,\n        } = nv12_layout;\n\n"
        + record_block
        + "        Ok(RecordedFrame {\n            cmd,\n            sad_ds_guard,\n            nv12_ds_guard,\n            analysis_ds_guard,\n            guards,\n        })\n    }\n\n"
    )
    read_fn = (
        "    /// Step 7: the tiles whose SAD crossed the threshold.\n"
        "    unsafe fn read_back_dirty_tiles(&self, tile_count: u32) -> Vec<u32> {\n"
        + read_block.rstrip("\n")
        + "\n        dirty\n    }\n\n"
    )
    # New functions go right after `process_frame_with_imported`, i.e. before
    # the doc comment of `run_first_frame_passes` ("First-frame helper").
    anchor = text.index("    /// First-frame helper: NV12 conversion + tile_analysis + snapshot copy.\n")
    text = text[:anchor] + first_fn + record_fn + read_fn + text[anchor:]

    # The guards of one recorded frame.
    anchor = text.index("/// Descriptor-set guards of the stages recorded by `record_shared_stages`")
    recorded = (
        "/// What `record_frame` recorded: the command buffer and the descriptor-set\n"
        "/// guards that must stay alive until `wait_for_fences` returns. Fields are\n"
        "/// declared in REVERSE creation order, so dropping the struct whole frees the\n"
        "/// sets newest first, as the locals did. `process_frame_with_imported`\n"
        "/// destructures it at once, in creation order, so each local then unwinds\n"
        "/// newest first.\n"
        "struct RecordedFrame<'a> {\n"
        "    guards: SharedStageGuards<'a>,\n"
        "    analysis_ds_guard: ScopedDescriptorSets<'a>,\n"
        "    nv12_ds_guard: ScopedDescriptorSets<'a>,\n"
        "    sad_ds_guard: ScopedDescriptorSets<'a>,\n"
        "    cmd: vk::CommandBuffer,\n"
        "}\n\n"
    )
    text = text[:anchor] + recorded + text[anchor:]
    return text, blocks


def verify(blocks, new_text):
    flat = squash(new_text)
    for b in blocks:
        sb = squash(b)
        n = flat.count(sb)
        if n != 1:
            head = " ".join(b.split())[:70]
            sys.exit(f"moved block occurs {n} times (want 1): {head!r}")


def main():
    args = sys.argv[1:]
    if args[:1] == ["--verify-against"]:
        _, blocks = build(read(args[1]))
        verify(blocks, read(FRAME))
        print(f"ok: {len(blocks)} moved blocks occur once, unchanged, in {FRAME}")
        return
    text = read(FRAME)
    if "fn record_compact_scan" in text:
        sys.exit("frame.rs is already split")
    new, blocks = build(text)
    verify(blocks, new)
    if args[:1] == ["--check"]:
        print("ok: the split would preserve every block")
        return
    with open(FRAME, "w", encoding="utf-8") as f:
        f.write(new)
    subprocess.run(["cargo", "fmt", "-p", "ghostframe-lib"], check=True)
    print(f"split {FRAME}: {len(blocks)} blocks moved")


if __name__ == "__main__":
    main()
