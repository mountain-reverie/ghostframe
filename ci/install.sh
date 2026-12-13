#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# A classic `make install`: build, then copy the binaries, the C libraries, their
# headers and a pkg-config file per library under a prefix.
#
#   ci/install.sh <build|install|all> <release|debug> [prefix]
#
# What lands where (every directory can be moved by its variable):
#   $BINDIR      ($PREFIX/bin)            ghostframe-server, ghostframe
#   $LIBDIR      ($PREFIX/lib)            libghostframe.so.N, libghostframe_client.so.N,
#                                         their .so links and .a archives
#   $INCLUDEDIR  ($PREFIX/include)        ghostframe.h, ghostframe_client.h
#   $PKGCONFIGDIR ($LIBDIR/pkgconfig)     ghostframe.pc, ghostframe-client.pc
# DESTDIR is prepended to every path and never written into a file, as for a
# package build: `DESTDIR=/tmp/stage just install /usr`.
#
# The prefix is the third argument, else $PREFIX, else /usr/local.
#
# Two builds, not one, on purpose. Cargo unifies features over a build, and the
# server side turns on ghostframe-tsnet's `web-embed` (the browser client baked
# into the binary); built together, the native client and its C library would
# carry the SPA as well. Nothing here selects ghostframe-e2e, so no test feature
# reaches the daemon, and a release build is checked as `just build-release`'s is.
#
# Root never builds: cargo run as root leaves root-owned files in target/ and
# would use root's toolchain. `sudo just install` installs what an earlier
# `just build-install` (as yourself) produced, and fails if it is not there.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
    echo "usage: $0 <build|install|all> <release|debug> [prefix]" >&2
    exit 2
}
[[ $# -ge 2 && $# -le 3 ]] || usage
step=$1
profile=$2
case $step in build | install | all) ;; *) usage ;; esac
case $profile in
    release) cargo_profile=(--release) target_dir=target/release build_hint="just build-install" ;;
    debug) cargo_profile=() target_dir=target/debug build_hint="just build-install debug" ;;
    *) usage ;;
esac

# The libraries' link flags for a static link, as rustc reports them. Kept next to
# the archives, since rustc only says it while linking them.
static_libs_note() { echo "$target_dir/.install-$1.native-static-libs"; }

# `cargo rustc` rather than `cargo build` for the C libraries: it is the only way
# to hand `--print native-static-libs` to the last crate alone (in RUSTFLAGS it
# would rebuild every crate). The JSON stream carries the note even when the crate
# is fresh: cargo replays a cached compile's messages.
build_capi() {
    local pkg=$1 lib=$2
    shift 2
    local note
    note=$(cargo rustc "${cargo_profile[@]}" -p "$pkg" --lib "$@" \
        --message-format=json -- --print native-static-libs |
        python3 -c '
import json, sys
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if msg.get("reason") != "compiler-message":
        continue
    text = msg["message"].get("message", "")
    if text.startswith("native-static-libs:"):
        print(text.split(":", 1)[1].strip())
    elif not text.startswith("link against the following native artifacts"):
        sys.stderr.write(msg["message"].get("rendered") or text + "\n")
')
    [[ -n "$note" ]] || {
        echo "error: rustc printed no native-static-libs for $pkg" >&2
        exit 1
    }
    printf '%s\n' "$note" >"$(static_libs_note "$lib")"
}

build() {
    if [[ $EUID -eq 0 ]]; then
        echo "error: not building as root; run \`$build_hint\` as yourself first" >&2
        exit 1
    fi
    echo "=== web client (embedded in the daemon) ==="
    ci/build-web.sh
    echo "=== server: ghostframe-server, libghostframe ($profile) ==="
    cargo build "${cargo_profile[@]}" -p ghostframe-server
    build_capi ghostframe-server-capi ghostframe
    if [[ $profile == release ]]; then
        ci/check-release-features.sh
        ci/check-release-binary.sh "$target_dir/ghostframe-server"
    fi
    echo "=== native client: ghostframe, libghostframe_client ($profile) ==="
    cargo build "${cargo_profile[@]}" -p ghostframe-cli
    build_capi ghostframe-client-capi ghostframe_client
}

# The SONAME the build script wrote into the library (build.rs of each capi crate).
soname_of() {
    local so=$1 name
    name=$(readelf -d "$so" | sed -n 's/.*Library soname: \[\(.*\)\]/\1/p')
    [[ -n "$name" ]] || {
        echo "error: $so has no SONAME (its build.rs sets one)" >&2
        exit 1
    }
    echo "$name"
}

crate_version() {
    cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
name = sys.argv[1]
print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == name))
' "$1"
}

# install_lib <lib name> <crate> <header> <pc name> <description>
install_lib() {
    local lib=$1 crate=$2 header=$3 pc=$4 desc=$5
    local so="$target_dir/lib$lib.so" a="$target_dir/lib$lib.a" note
    note=$(static_libs_note "$lib")
    for f in "$so" "$a" "$note"; do
        [[ -f "$f" ]] || {
            echo "error: $f is missing; run \`$build_hint\` first" >&2
            exit 1
        }
    done
    local soname version
    soname=$(soname_of "$so")
    version=$(crate_version "$crate")

    install -Dm755 "$so" "$DESTDIR$LIBDIR/$soname"
    ln -sfn "$soname" "$DESTDIR$LIBDIR/lib$lib.so"
    install -Dm644 "$a" "$DESTDIR$LIBDIR/lib$lib.a"
    install -Dm644 "$crate/include/$header" "$DESTDIR$INCLUDEDIR/$header"

    # The .pc names its directories relative to ${prefix} when they are under it,
    # so a relocated tree (pkg-config --define-prefix) still resolves.
    local pc_libdir=$LIBDIR pc_includedir=$INCLUDEDIR
    [[ $LIBDIR == "$PREFIX"/* ]] && pc_libdir="\${prefix}${LIBDIR#"$PREFIX"}"
    [[ $INCLUDEDIR == "$PREFIX"/* ]] && pc_includedir="\${prefix}${INCLUDEDIR#"$PREFIX"}"
    mkdir -p "$DESTDIR$PKGCONFIGDIR"
    cat >"$DESTDIR$PKGCONFIGDIR/$pc.pc" <<EOF
prefix=$PREFIX
libdir=$pc_libdir
includedir=$pc_includedir

Name: $pc
Description: $desc
Version: $version
Libs: -L\${libdir} -l$lib
Libs.private: $(cat "$note")
Cflags: -I\${includedir}
EOF
    chmod 644 "$DESTDIR$PKGCONFIGDIR/$pc.pc"
    echo "  $LIBDIR/$soname, lib$lib.so, lib$lib.a; $INCLUDEDIR/$header; $PKGCONFIGDIR/$pc.pc"
}

do_install() {
    PREFIX=${PREFIX%/}
    [[ $PREFIX == /* ]] || {
        echo "error: PREFIX must be an absolute path, not '$PREFIX'" >&2
        exit 2
    }
    BINDIR=${BINDIR:-$PREFIX/bin}
    LIBDIR=${LIBDIR:-$PREFIX/lib}
    INCLUDEDIR=${INCLUDEDIR:-$PREFIX/include}
    PKGCONFIGDIR=${PKGCONFIGDIR:-$LIBDIR/pkgconfig}
    DESTDIR=${DESTDIR:-}
    DESTDIR=${DESTDIR%/}

    echo "=== installing the $profile build under ${DESTDIR}$PREFIX ==="
    for bin in ghostframe-server ghostframe; do
        [[ -f "$target_dir/$bin" ]] || {
            echo "error: $target_dir/$bin is missing; run \`$build_hint\` first" >&2
            exit 1
        }
    done
    install -Dm755 "$target_dir/ghostframe-server" "$DESTDIR$BINDIR/ghostframe-server"
    install -Dm755 "$target_dir/ghostframe" "$DESTDIR$BINDIR/ghostframe"
    echo "  $BINDIR/ghostframe-server, $BINDIR/ghostframe"
    install_lib ghostframe ghostframe-server-capi ghostframe.h ghostframe \
        "ghostframe server C API (gf_server_*): capture and serve a session"
    install_lib ghostframe_client ghostframe-client-capi ghostframe_client.h ghostframe-client \
        "ghostframe native client C API (gf_client_*)"
}

PREFIX=${3:-${PREFIX:-/usr/local}}
case $step in
    build) build ;;
    install) do_install ;;
    all)
        [[ $EUID -eq 0 ]] || build
        do_install
        ;;
esac
