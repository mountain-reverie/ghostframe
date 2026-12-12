#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Every multi-byte integer on the ghostframe wire is little-endian, and wire
# encoding lives in ghostframe-protocol. This guard fails when a big-endian
# helper appears in the crates that touch the wire, unless the line is in
# ci/wire-endian-allowlist.txt with a reason.
set -euo pipefail
cd "$(dirname "$0")/.."

dirs=(
    ghostframe-protocol/src
    ghostframe-lib/src/transport
    ghostframe-client-core/src
    ghostframe-client-wasm/src
    ghostframe-client-native/src
    ghostframe-client-net/src
)
pattern='to_be_bytes|from_be_bytes|BigEndian|read_u16::<BE|be_u16|be_u32'
allow=ci/wire-endian-allowlist.txt

existing=()
for d in "${dirs[@]}"; do [[ -d $d ]] && existing+=("$d"); done

status=0
# grep exits 1 on "no match", the passing case.
hits=$(grep -rnE "$pattern" --include='*.rs' "${existing[@]}" || true)
while IFS= read -r line; do
    [[ -z $line ]] && continue
    path=${line%%:*}
    rest=${line#*:}
    text=${rest#*:}
    ok=0
    while IFS= read -r entry; do
        [[ -z $entry || $entry == \#* ]] && continue
        epath=${entry%%:*}
        epat=${entry#*:}
        if [[ $path == "$epath" && $text == *"$epat"* ]]; then ok=1; break; fi
    done <"$allow"
    if ((ok == 0)); then
        echo "$line"
        status=1
    fi
done <<<"$hits"
if ((status != 0)); then
    echo "::error::big-endian helper in wire code; the wire is little-endian (add to $allow only with a true reason)"
fi
exit $status
