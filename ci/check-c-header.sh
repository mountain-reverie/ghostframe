#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# The generated C header of the client library must be usable by a C (and C++)
# embedder, and its layout must not depend on the compiler. cbindgen writes it
# from Rust, so a type it renders badly (an `enum` field whose width the C
# compiler picks) is invisible to every Rust test.
#
#   1. the header alone compiles, as C99 and as C++11, with warnings as errors;
#   2. ci/c-header-layout.c asserts every size and offset, with the default enum
#      width and with -fshort-enums (where a plain C enum would shrink).
#
# Syntax checks only: nothing is linked or run. Needs a C and a C++ compiler
# (already a dependency: Go's cgo builds ghostbridge with one).
set -euo pipefail
cd "$(dirname "$0")/.."

hdr=ghostframe-client-capi/include/ghostframe_client.h
inc=ghostframe-client-capi/include
cc_bin=${CC:-cc}
cxx_bin=${CXX:-c++}

for short in "" "-fshort-enums"; do
    echo "C99 header: $cc_bin ${short:-(default enums)}"
    # shellcheck disable=SC2086
    "$cc_bin" -std=c99 -Wall -Wextra -Werror -pedantic $short -fsyntax-only -x c "$hdr"
    echo "layout: $cc_bin ${short:-(default enums)}"
    # shellcheck disable=SC2086
    "$cc_bin" -std=c11 -Wall -Wextra -Werror $short -I"$inc" -fsyntax-only ci/c-header-layout.c
done
echo "C++11 header: $cxx_bin"
"$cxx_bin" -std=c++11 -Wall -Wextra -Werror -fsyntax-only -x c++ "$hdr"
echo "c header checks passed"
