#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# The one place that says how each checked-in SPIR-V file is built, and the gate
# that proves the tree still matches it.
#
#   ci/shaders.sh build [DIR]    compile every shader into DIR (default: in place,
#                                which regenerates the checked-in .spv files)
#   ci/shaders.sh check [--soft] compile into a temporary directory and compare
#                                with the tracked files, byte for byte
#
# `just shaders` and `just check-shaders` run these. The build never compiles
# GLSL (the .spv files are `include_bytes!`'d), so without the check an edit to
# a .comp that is not followed by a regeneration ships stale SPIR-V and nothing
# fails.
#
# Byte equality holds only with the same compilers: the SPIR-V header records the
# generator, and code generation changes between releases. CI installs them with
# ci/install-shader-tools.sh; `check` refuses to compare with any other version.
# `--soft` turns "tool missing or wrong version" into a skip line and exit 0,
# which is what `just ci-local` wants on a machine that has no such compilers.
set -euo pipefail
cd "$(dirname "$0")/.."

# The compilers ci/install-shader-tools.sh installs, if they are there, win over
# whatever else is on PATH.
tools=${GF_SHADER_TOOLS:-$PWD/target/shader-tools}
[[ -d "$tools/bin" ]] && PATH="$tools/bin:$PATH"

dir=ghostframe-lib/src/capture/shaders

# What `glslangValidator --version` and `glslc --version` must report.
GLSLANG_VERSION=16.6.0
SHADERC_VERSION=2026.4

# One row per .spv: name|compiler|source|extra arguments. The compiler and the
# arguments are the exact invocation that reproduces the committed bytes, which
# were measured, not chosen: ten files are plain `glslangValidator -V`, tile_sad
# is plain `glslc` (no -O), and the three cdf53_* variants (forward, encode_sg,
# encode_wg) are `glslc -O --target-env=vulkan1.1` with their define (the _wg
# one has none). Unifying them on one tool and one flag set would change the SPIR-V the
# GPU runs; that is a separate PR with GPU gates, not a recipe edit.
SHADERS=(
    "bgra_to_nv12|glslang|bgra_to_nv12.comp|"
    "cdf53_compact|glslang|cdf53_compact.comp|"
    "cdf53_indirect_args|glslang|cdf53_indirect_args.comp|"
    "palette_fold|glslang|palette_fold.comp|"
    "palette_subset_fold|glslang|palette_subset_fold.comp|"
    "palette_subset_fold_init|glslang|palette_subset_fold_init.comp|"
    "palrle_compact|glslang|palrle_compact.comp|"
    "pal_rle_index|glslang|pal_rle_index.comp|"
    "palrle_indirect_args|glslang|palrle_indirect_args.comp|"
    "tile_analysis|glslang|tile_analysis.comp|"
    "tile_sad|glslc|tile_sad.comp|"
    "cdf53_forward|glslc|cdf53_encode.comp|-O --target-env=vulkan1.1 -DCDF53_FORWARD_ONLY=1"
    "cdf53_encode_sg|glslc|cdf53_encode.comp|-O --target-env=vulkan1.1 -DCDF53_RLE_SUBGROUP=1"
    "cdf53_encode_wg|glslc|cdf53_encode.comp|-O --target-env=vulkan1.1"
)

cmd=${1:-}
shift || true

# A tool's version, or nothing when it is not installed.
glslang_version() {
    command -v glslangValidator >/dev/null || return 0
    glslangValidator --version 2>/dev/null | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | tail -1 || true
}
shaderc_version() {
    command -v glslc >/dev/null || return 0
    glslc --version 2>/dev/null | head -1 | grep -oE '[0-9]{4}\.[0-9]+' | head -1 || true
}

# Compile every shader into $1.
build_into() {
    local out=$1 row name tool src extra log
    mkdir -p "$out"
    for row in "${SHADERS[@]}"; do
        IFS='|' read -r name tool src extra <<<"$row"
        # The compilers print the file name (glslang) or nothing; show their
        # output only when one fails.
        case "$tool" in
            glslang) log=$(glslangValidator -V "$dir/$src" -o "$out/$name.spv" 2>&1) || { echo "$log" >&2; exit 1; } ;;
            # shellcheck disable=SC2086  # $extra is a flag list on purpose
            glslc) log=$(glslc $extra -o "$out/$name.spv" "$dir/$src" 2>&1) || { echo "$log" >&2; exit 1; } ;;
            *) echo "ci/shaders.sh: unknown compiler '$tool' for $name" >&2; exit 2 ;;
        esac
    done
}

# Every tracked .spv has a row and every row names a tracked .spv, so a
# thirteenth file cannot be added (or one dropped) without this table knowing.
check_table_covers_tree() {
    local row name tracked listed status=0
    tracked=$(git ls-files -- "$dir/*.spv" | sed -E 's#.*/##; s#\.spv$##' | sort)
    listed=$(for row in "${SHADERS[@]}"; do echo "${row%%|*}"; done | sort)
    if [[ "$tracked" != "$listed" ]]; then
        echo "::error::ci/shaders.sh's table and the tracked .spv files differ:" >&2
        diff <(echo "$listed") <(echo "$tracked") >&2 || true
        status=1
    fi
    return $status
}

case "$cmd" in
    build)
        out=${1:-$dir}
        check_table_covers_tree
        # Regenerate in place only with the pinned compilers: a developer's newer
        # glslang would rewrite every file and the diff would be noise.
        if [[ "$(glslang_version)" != "$GLSLANG_VERSION" || "$(shaderc_version)" != "$SHADERC_VERSION" ]]; then
            echo "ci/shaders.sh: need glslangValidator $GLSLANG_VERSION and glslc $SHADERC_VERSION (found: glslang '$(glslang_version)', shaderc '$(shaderc_version)'); ci/install-shader-tools.sh installs them" >&2
            exit 1
        fi
        build_into "$out"
        ;;
    check)
        soft=0
        [[ ${1:-} == --soft ]] && soft=1
        check_table_covers_tree
        if [[ "$(glslang_version)" != "$GLSLANG_VERSION" || "$(shaderc_version)" != "$SHADERC_VERSION" ]]; then
            msg="needs glslangValidator $GLSLANG_VERSION and glslc $SHADERC_VERSION (found: glslang '$(glslang_version)', shaderc '$(shaderc_version)'); ci/install-shader-tools.sh installs them"
            if ((soft)); then
                echo "shader staleness check skipped: $msg"
                exit 0
            fi
            echo "::error::ci/shaders.sh check $msg" >&2
            exit 1
        fi
        tmp=$(mktemp -d)
        trap 'rm -rf "$tmp"' EXIT
        build_into "$tmp"
        stale=0
        for row in "${SHADERS[@]}"; do
            name=${row%%|*}
            if ! cmp -s "$tmp/$name.spv" "$dir/$name.spv"; then
                echo "::error file=$dir/$name.spv::stale: recompiling its source gives different bytes" >&2
                stale=1
            fi
        done
        if ((stale)); then
            echo "A shader source changed without its SPIR-V being regenerated. Run 'just shaders' (with the pinned compilers, see ci/install-shader-tools.sh) and commit the .spv files." >&2
            exit 1
        fi
        echo "all ${#SHADERS[@]} SPIR-V files match their sources"
        ;;
    *)
        echo "usage: ci/shaders.sh build [DIR] | check [--soft]" >&2
        exit 2
        ;;
esac
