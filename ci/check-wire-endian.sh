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

status=0
for d in "${dirs[@]}"; do
    if [[ ! -d $d ]]; then
        echo "::error::listed directory $d does not exist; update ci/check-wire-endian.sh"
        status=1
    fi
done
((status == 0)) || exit 1

# grep exits 1 on "no match" (the passing case) and above 1 on an error,
# which must fail the guard rather than read as "clean".
rc=0
hits=$(grep -rnE "$pattern" --include='*.rs' "${dirs[@]}") || rc=$?
if ((rc > 1)); then
    echo "::error::grep failed (exit $rc) while scanning the wire code"
    exit 1
fi

used=()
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
        if [[ $path == "$epath" && $text == *"$epat"* ]]; then
            ok=1
            used+=("$entry")
            break
        fi
    done <"$allow"
    if ((ok == 0)); then
        echo "$line"
        status=1
    fi
done <<<"$hits"
if ((status != 0)); then
    echo "::error::big-endian helper in wire code; the wire is little-endian (add to $allow only with a true reason)"
fi

# An allowlist entry that matches no hit is a stale reason.
while IFS= read -r entry; do
    [[ -z $entry || $entry == \#* ]] && continue
    found=0
    for u in "${used[@]:-}"; do [[ $u == "$entry" ]] && found=1; done
    if ((found == 0)); then
        echo "::error::stale allowlist entry (matches no hit): $entry"
        status=1
    fi
done <"$allow"
exit $status
