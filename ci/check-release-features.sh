#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# The server that `just build-release` produces, and `ghostframe-server install`
# ships, must not be compiled with any of ghostframe-lib's test or diagnostic
# features. Cargo unifies features over every package in one build, so a
# workspace member with a normal dependency on those features turns them on
# for any build that selects it. The only such member is ghostframe-e2e
# (`test-loss-injection`, `browserless-harness`). Two things keep it away from
# the daemon, and this guard pins both:
#   - the root manifest's `default-members` leaves it out, so a plain
#     `cargo build` does not select it;
#   - nothing else depends on it (ghostframe-bench used to, for the
#     codec_report binary, which now lives in ghostframe-e2e), so
#     `--workspace --exclude ghostframe-e2e` does not reach it either.
# A selection that includes ghostframe-e2e (`--workspace`, `-p ghostframe-e2e`)
# is a test build and is not checked. A new dependency edge that drags a test
# feature back into one of the checked selections fails here, not in a release.
set -euo pipefail
cd "$(dirname "$0")/.."

forbidden='test-loss-injection|browserless-harness|ffmpeg-oracle|cdf53-diag|allow-software-vulkan|gpu-bench'
# "" is the root manifest's default-members.
for sel in "-p ghostframe-server" "" "--workspace --exclude ghostframe-e2e"; do
    # shellcheck disable=SC2086
    resolved=$(cargo tree $sel -e normal,build,features -i ghostframe-lib \
        | grep -oE 'ghostframe-lib feature "[a-z0-9-]+"' | sort -u)
    echo "cargo build ${sel:-(default-members)}:"
    echo "$resolved"
    if grep -Eq "\"($forbidden)\"" <<<"$resolved"; then
        echo "::error::'cargo build ${sel:-(default-members)}' resolves a test-only ghostframe-lib feature (see ci/check-release-features.sh)"
        exit 1
    fi
done

# ffmpeg is the harness's independent decoder oracle (pcm_decoder.rs), never an
# encoder or a dependency of the daemon: the H.264 encoders are libva-direct and
# a runtime-loaded openh264. A path from the daemon to ffmpeg-next means a test
# dependency leaked into a normal one.
if cargo tree -p ghostframe-server -e normal | grep -q 'ffmpeg'; then
    echo "::error::the daemon's normal dependency tree names ffmpeg (dev-only: the harness decoder oracle; see ci/check-release-features.sh)"
    exit 1
fi
