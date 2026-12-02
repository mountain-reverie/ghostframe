#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Installs the shader compilers the checked-in SPIR-V was built with into
# $GF_SHADER_TOOLS/bin (default target/shader-tools/bin; CI sets it outside
# target/, which rust-cache prunes): glslangValidator and glslc, taken from
# LunarG's Vulkan SDK release pinned below by SHA-256. `ci/shaders.sh check`
# compares compiler output byte for byte, and the SPIR-V header records the
# generator version, so the check needs exactly these tools. Distribution
# packages are older (Ubuntu 24.04's are the 1.3.275 SDK) and do not reproduce
# the files.
#
# Verified 2026-12-01: SDK 1.4.363.0's glslang 16.6.0 and shaderc v2026.4
# reproduce all 12 files under ghostframe-lib/src/capture/shaders/ exactly.
#
# The tarball is 350 MB and only two binaries are kept, so the CI job caches
# the result, keyed on this file. To move to another SDK: change the version and
# hash here and the two versions in ci/shaders.sh, run `just shaders`, and
# commit the .spv files that change.
set -euo pipefail

sdk=1.4.363.0
sha256=197962f5cbf80baf2775a03336a01cee7c8745686c65aaa70d3f751ade4d7e43

# Resolved against the caller's directory, before the cd below.
tools=$(realpath -m "${GF_SHADER_TOOLS:-$(dirname "$0")/../target/shader-tools}")
cd "$(dirname "$0")/.."
if [[ -x "$tools/bin/glslc" && -x "$tools/bin/glslangValidator" && -f "$tools/sdk-$sdk" ]]; then
    echo "shader tools $sdk already in $tools"
    exit 0
fi

# Only replace a directory this script made: a mistyped GF_SHADER_TOOLS must not
# delete anything else.
if [[ -e "$tools" ]] && [[ -n "$(ls -A "$tools")" ]] && ! compgen -G "$tools/sdk-*" >/dev/null; then
    echo "install-shader-tools: $tools exists, is not empty and is not a shader-tools directory; refusing to replace it" >&2
    exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -o "$work/sdk.tar.xz" \
    "https://sdk.lunarg.com/sdk/download/$sdk/linux/vulkansdk-linux-x86_64-$sdk.tar.xz"
echo "$sha256  $work/sdk.tar.xz" | sha256sum --check --strict

rm -rf "$tools"
mkdir -p "$tools/bin"
# glslangValidator is a symlink to glslang inside the SDK; keep both.
tar -xJf "$work/sdk.tar.xz" -C "$tools/bin" --strip-components=3 \
    "$sdk/x86_64/bin/glslc" "$sdk/x86_64/bin/glslang"
ln -s glslang "$tools/bin/glslangValidator"
touch "$tools/sdk-$sdk"
"$tools/bin/glslc" --version | head -1
"$tools/bin/glslangValidator" --version | head -1
