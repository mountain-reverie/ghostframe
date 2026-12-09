#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Every relative link in a tracked Markdown file must resolve to a tracked
file or directory.

Docs that point at deleted or moved files have misled this project before, so
a link that no longer resolves fails CI instead of rotting. Checked: inline
links and images `[text](target)` and reference definitions `[id]: target`.
Skipped: URLs with a scheme (`https:`, `mailto:` ...), pure anchors (`#x`),
and anything inside fenced or inline code. An anchor on a relative link
(`file.md#section`) is checked for the file only.

Usage: ci/check-doc-links.py [--list]   (--list prints every checked link)
"""
import os
import re
import subprocess
import sys
from urllib.parse import unquote

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

INLINE = re.compile(r"!?\[(?:[^\]\[]|\[[^\]]*\])*\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
REFDEF = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s+.*)?$")
FENCE = re.compile(r"^\s{0,3}(```|~~~)")
INLINE_CODE = re.compile(r"`+[^`]*`+")
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")


def tracked():
    out = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True
    ).stdout.decode("utf-8", "surrogateescape")
    files = set(p for p in out.split("\0") if p)
    dirs = set()
    for f in files:
        d = os.path.dirname(f)
        while d and d not in dirs:
            dirs.add(d)
            d = os.path.dirname(d)
    return files, dirs


def links(path):
    in_fence = None
    with open(os.path.join(ROOT, path), encoding="utf-8", errors="replace") as fh:
        for n, line in enumerate(fh, 1):
            m = FENCE.match(line)
            if m:
                if in_fence is None:
                    in_fence = m.group(1)
                elif m.group(1) == in_fence:
                    in_fence = None
                continue
            if in_fence is not None:
                continue
            text = INLINE_CODE.sub("", line)
            for m in INLINE.finditer(text):
                yield n, m.group(1)
            m = REFDEF.match(text)
            if m:
                yield n, m.group(1)


def main():
    show = "--list" in sys.argv[1:]
    files, dirs = tracked()
    bad = []
    checked = 0
    for md in sorted(f for f in files if f.endswith(".md")):
        if not os.path.exists(os.path.join(ROOT, md)):
            continue  # deleted in the work tree, not yet staged
        base = os.path.dirname(md)
        for n, target in links(md):
            if SCHEME.match(target) or target.startswith("#"):
                continue
            target_path = unquote(target.split("#", 1)[0].split("?", 1)[0])
            if not target_path:
                continue
            if target_path.startswith("/"):
                resolved = os.path.normpath(target_path.lstrip("/"))
            else:
                resolved = os.path.normpath(os.path.join(base, target_path))
            checked += 1
            if show:
                print(f"{md}:{n}: {target}")
            if resolved.startswith(".."):
                bad.append(f"{md}:{n}: {target} (leaves the repository)")
            elif resolved not in files and resolved not in dirs:
                bad.append(f"{md}:{n}: {target} (no tracked file {resolved})")
    if bad:
        print("Relative links that do not resolve to a tracked file:", file=sys.stderr)
        for b in bad:
            print("  " + b, file=sys.stderr)
        print(f"{len(bad)} broken of {checked} relative links.", file=sys.stderr)
        return 1
    print(f"doc links: all {checked} relative links resolve.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
