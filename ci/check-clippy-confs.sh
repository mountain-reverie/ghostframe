#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# A crate's own clippy.toml replaces the workspace root's: clippy reads the
# nearest one and does not merge them. So every `disallowed-methods` path of
# the root file must also be in each per-crate file, or the crate silently
# loses a guard the root states (a future root entry would do exactly that).
#
# ghostframe-lib/clippy.toml adds `std::time::Instant::now` (review
# 2026-11-25, LD-9); it must keep the root's `Instant::elapsed`.
set -euo pipefail
cd "$(dirname "$0")/.."

# Every `path = "..."` of a file, wherever it sits in an entry (one per line or
# not, spaced or not). `|| true`: a file with none must reach the message below,
# not die inside the command substitution.
paths() { { grep -oE 'path[[:space:]]*=[[:space:]]*"[^"]+"' "$1" || true; } | sed -E 's/.*"([^"]+)"/\1/' | sort -u; }

fail=0
root_paths=$(paths clippy.toml)
if [[ -z "$root_paths" ]]; then
    echo "::error::no disallowed-methods paths found in clippy.toml (did its format change?)" >&2
    exit 1
fi
while IFS= read -r conf; do
    [[ "$conf" == "clippy.toml" ]] && continue
    mine=$(paths "$conf")
    if [[ -z "$mine" ]]; then
        echo "::error::$conf has no disallowed-methods paths: clippy would read it INSTEAD of the root file" >&2
        fail=1
        continue
    fi
    missing=$(comm -23 <(printf '%s\n' "$root_paths") <(printf '%s\n' "$mine"))
    if [[ -n "$missing" ]]; then
        echo "::error::$conf lacks entries of the root clippy.toml (clippy does not merge them):" >&2
        printf '  %s\n' $missing >&2
        fail=1
    fi
done < <(git ls-files '*clippy.toml' '.clippy.toml')
exit $fail
