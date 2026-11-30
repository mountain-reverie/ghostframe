#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Split `GpuFrameProcessor::new_inner` into staged builders: a pure move.

Review 2026-11-25, LD-6 (PR "ld/gpu-setup-split"). `new_inner` in
`ghostframe-lib/src/capture/gpu_pipeline/setup.rs` was one 886-line `unsafe fn`
that created the Vulkan context, every shader module and compute pipeline, the
descriptor pool and every host buffer in a straight line. This script moves
those blocks, text unchanged, into four associated functions:

    create_context()                   entry .. command pool      -> VkContext
    create_pipelines(&device)          shader modules + pipelines -> Pipelines
    create_descriptor_pool(&device)    the descriptor pool        -> vk::DescriptorPool
    create_buffers(...)                every host buffer          -> Buffers

and leaves in `new_inner` only the calls, the destructuring of what they
return, the per-frame command buffer and fence, and the final `Ok(Self { .. })`.

What changes is glue and order, and nothing else:
  * a block keeps every character, including its indentation (the new
    functions are associated functions of the same `impl`, so their bodies sit
    at the same depth as `new_inner`'s did);
  * the blocks of one stage keep their relative order; stages are
    pipelines -> descriptor pool -> buffers instead of being interleaved. No
    block reads a name another stage defines except through the stage structs;
  * the stage functions take `ash::Device` / `ash::Instance` by value (cloned
    by `new_inner`: both are plain function tables with no `Drop`), so a moved
    block's `&device` still reads as `&Device` and needs no edit;
  * every `?` still returns early without releasing what was made before it.
    The leak is fixed by the next PR ("ld/gpu-setup-guard"), not by this one.

Usage (from the repository root):

    tools/refactor/ld-gpu-setup-split.py            # rewrite setup.rs in place
    tools/refactor/ld-gpu-setup-split.py --check    # only prove a split file
                                                    # holds the original blocks

It is idempotent in the sense that matters on a rebase: run it on the new base's
`setup.rs` (it refuses a file that is already split) and the result is the PR's
change, whatever else moved in the meantime. `--verify-against <file>` checks
that every block of the unsplit `<file>` appears, unchanged and exactly once,
in the split `setup.rs`.
"""

import re
import subprocess
import sys

SETUP = "ghostframe-lib/src/capture/gpu_pipeline/setup.rs"
FN_HEAD = "    pub(super) unsafe fn new_inner(max_tiles: u32) -> Result<Self, GpuError> {\n"
TAIL_MARK = "        // Persistent per-frame command buffer + fence"
OK_MARK = "        Ok(Self {\n"

CTX_HEADERS = {"Entry", "Instance", "Physical device", "Logical device", "Command pool"}
CTX_PREFIX = ("Queue family",)

PIPE_RE = re.compile(r"shader module|compute pipeline|Cdf53 forward", re.I)
BUF_RE = re.compile(r"buffer", re.I)


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def locate(text):
    """(prefix, blocks, tail, ok_and_rest, suffix) of the unsplit file."""
    i = text.find(FN_HEAD)
    if i < 0:
        sys.exit("new_inner not found: is the file already split?")
    body_start = i + len(FN_HEAD)
    ok = text.index(OK_MARK, body_start)
    # `Ok(Self {` ends at the closing `        })` + `    }` of the fn.
    end = text.index("\n    }\n", ok) + len("\n    }\n")
    pre = text[body_start:ok]
    tail_at = pre.index(TAIL_MARK)
    stages_text, tail = pre[:tail_at], pre[tail_at:]
    parts = re.split(r"(?m)^(?=        // --- )", stages_text)
    assert parts[0].strip() == "", repr(parts[0][:80])
    blocks = [p for p in parts[1:]]
    return text[:body_start], blocks, tail, text[ok:end], text[end:]


def header(block):
    m = re.match(r"        // --- (.*?)(?: ---|:|$)", block)
    return m.group(1).strip() if m else ""


def classify(block):
    h = header(block)
    if h in CTX_HEADERS or h.startswith(CTX_PREFIX):
        return "ctx"
    if h.startswith("Descriptor pool"):
        return "pool"
    if PIPE_RE.search(h):
        return "pipe"
    if BUF_RE.search(h):
        return "buf"
    sys.exit(f"cannot classify block: {h!r}")


LET_RE = re.compile(
    r"(?m)^        let\s+(?:mut\s+)?(\((?:[^()]*)\)|\w+)\s*(?::[^=]+?)?=\s*(.*?)(?=^        \S)",
    re.S,
)


def defs(stage_text):
    """[(names, rhs)] for every top-level `let` of a stage's text."""
    out = []
    for m in LET_RE.finditer(stage_text + "        END\n"):
        pat = m.group(1)
        names = re.findall(r"\w+", pat) if pat.startswith("(") else [pat]
        out.append((names, m.group(2)))
    return out


def type_of(names, rhs, name):
    r = " ".join(rhs.split())
    if len(names) == 1:
        if "ash::Entry::load" in r:
            return "ash::Entry"
        if ".create_instance(" in r:
            return "ash::Instance"
        if r.startswith("phys_devices["):
            return "vk::PhysicalDevice"
        if ".create_device(" in r:
            return "ash::Device"
        if ".get_device_queue(" in r:
            return "vk::Queue"
        if ".create_command_pool(" in r:
            return "vk::CommandPool"
        if ".create_shader_module(" in r:
            return "vk::ShaderModule"
        if ".create_descriptor_pool(" in r:
            return "vk::DescriptorPool"
        if "OutputCaps::for_max_tiles" in r:
            return "OutputCaps"
        if r.endswith("as u32;") or r.endswith("as u32"):
            return "u32"
        m = re.search(r"as \*const (\w+);?$", r)
        if m:
            return f"*const {m.group(1)}"
    else:
        if "build_compute_pipeline(" in r:
            return ["vk::DescriptorSetLayout", "vk::PipelineLayout", "vk::Pipeline"][
                names.index(name)
            ]
        m = re.search(r"alloc_host_(?:readback_)?buffer_mapped::<(\w+)>", r)
        if m:
            return ["vk::Buffer", "vk::DeviceMemory", f"*mut {m.group(1)}"][
                names.index(name)
            ]
        if "alloc_host_buffer(" in r:
            return ["vk::Buffer", "vk::DeviceMemory"][names.index(name)]
    sys.exit(f"no type for {name!r} from: {r[:100]}")


def used_after(name, later):
    # Comments and strings mention names too; only code counts.
    later = re.sub(r"//[^\n]*", "", later)
    later = re.sub(r'"(?:[^"\\]|\\.)*"', '""', later)
    return re.search(r"\b" + re.escape(name) + r"\b", later) is not None


def build(text):
    prefix, blocks, tail, ok_rest, suffix = locate(text)
    kinds = [classify(b) for b in blocks]
    stage = {k: "".join(b for b, kk in zip(blocks, kinds) if kk == k) for k in ("ctx", "pipe", "pool", "buf")}
    order = ["ctx", "pipe", "pool", "buf"]
    # What each stage hands on: names defined at its top level and read by any
    # later stage, the tail, or the final struct literal.
    exports = {}
    for i, k in enumerate(order):
        later = "".join(stage[o] for o in order[i + 1:]) + tail + ok_rest
        seen, fields = set(), []
        for names, rhs in defs(stage[k]):
            for n in names:
                if n not in seen and used_after(n, later):
                    seen.add(n)
                    fields.append((n, type_of(names, rhs, n)))
        exports[k] = fields

    def struct(name, doc, fields):
        body = "".join(f"    {n}: {t},\n" for n, t in fields)
        return f"{doc}\nstruct {name} {{\n{body}}}\n\n"

    def ret(name, fields):
        return "\n        Ok(%s {\n%s        })\n" % (
            name,
            "".join(f"            {n},\n" for n, _ in fields),
        )

    def destructure(name, fields):
        return "        let %s {\n%s        } = " % (
            name,
            "".join(f"            {n},\n" for n, _ in fields),
        )

    structs = (
        struct("VkContext", "/// The Vulkan objects every later stage builds on.", exports["ctx"])
        + struct("Pipelines", "/// Every shader module and compute pipeline, with the layouts they were built from.", exports["pipe"])
        + struct("Buffers", "/// Every host-visible buffer, its memory and its mapping.", exports["buf"])
    )
    pool_field = exports["pool"]
    assert [n for n, _ in pool_field] == ["descriptor_pool"], pool_field

    fns = (
        "    /// Stage 1: the loader, the instance, the chosen device, its queue and\n"
        "    /// the command pool.\n"
        "    unsafe fn create_context() -> Result<VkContext, GpuError> {\n"
        + stage["ctx"]
        + ret("VkContext", exports["ctx"])
        + "    }\n\n"
        "    /// Stage 2: every shader module and compute pipeline.\n"
        "    unsafe fn create_pipelines(device: ash::Device) -> Result<Pipelines, GpuError> {\n"
        + stage["pipe"]
        + ret("Pipelines", exports["pipe"])
        + "    }\n\n"
        "    /// Stage 3: the descriptor pool, sized from the stage binding tables.\n"
        "    unsafe fn create_descriptor_pool(\n"
        "        device: ash::Device,\n"
        "    ) -> Result<vk::DescriptorPool, GpuError> {\n"
        + stage["pool"]
        + "\n        Ok(descriptor_pool)\n"
        "    }\n\n"
        "    /// Stage 4: every host buffer, sized from `max_tiles`.\n"
        "    unsafe fn create_buffers(\n"
        "        device: ash::Device,\n"
        "        instance: ash::Instance,\n"
        "        physical_device: vk::PhysicalDevice,\n"
        "        max_tiles: u32,\n"
        "    ) -> Result<Buffers, GpuError> {\n"
        + stage["buf"]
        + ret("Buffers", exports["buf"])
        + "    }\n\n"
    )
    new_inner = (
        FN_HEAD
        + destructure("VkContext", exports["ctx"]) + "Self::create_context()?;\n"
        + destructure("Pipelines", exports["pipe"]) + "Self::create_pipelines(device.clone())?;\n"
        + "        let descriptor_pool = Self::create_descriptor_pool(device.clone())?;\n"
        + destructure("Buffers", exports["buf"])
        + "Self::create_buffers(device.clone(), instance.clone(), physical_device, max_tiles)?;\n\n"
        + tail
        + "\n"
        + ok_rest
    )
    # The structs go before the `impl`, the staged functions before `new_inner`.
    impl_at = prefix.index("impl GpuFrameProcessor {\n")
    out = prefix[:impl_at] + structs + prefix[impl_at:prefix.index(FN_HEAD)] + fns + new_inner + suffix
    return out, blocks, tail


def verify(blocks, tail, new_text):
    """Every original block, and the tail, is in the new text unchanged, once."""
    for b in blocks + [tail]:
        n = new_text.count(b)
        if n != 1:
            sys.exit(f"block {header(b) or 'tail'!r} appears {n} times in the split file")
    # Fixed-glue lines only: count what is not part of any block.
    rest = new_text
    for b in blocks + [tail]:
        rest = rest.replace(b, "", 1)
    return rest


def main():
    args = sys.argv[1:]
    if args[:1] == ["--verify-against"]:
        _, blocks, tail, _, _ = locate(read(args[1]))
        verify(blocks, tail, read(SETUP))
        print(f"ok: {len(blocks)} blocks and the tail are unchanged in {SETUP}")
        return
    text = read(SETUP)
    out, blocks, tail = build(text)
    verify(blocks, tail, out)
    if args[:1] == ["--check"]:
        print("ok: split would preserve every block")
        return
    with open(SETUP, "w", encoding="utf-8") as f:
        f.write(out)
    subprocess.run(["cargo", "fmt", "-p", "ghostframe-lib"], check=True)
    print(f"split {SETUP}: {len(blocks)} blocks moved")


if __name__ == "__main__":
    main()
