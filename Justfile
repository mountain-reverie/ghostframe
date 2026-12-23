build: build-web
    cargo build

build-release: build-web
    # The daemon only: a workspace-wide build unifies ghostframe-e2e's test
    # features into the shipped binary (see ci/check-release-features.sh).
    cargo build --release -p ghostframe-server
    ci/check-release-features.sh
    ci/check-release-binary.sh

# --- make install -------------------------------------------------------
#
# A classic `make install` (ci/install.sh): the two binaries (ghostframe-server,
# ghostframe), both C libraries (libghostframe, libghostframe_client: versioned
# .so, the .so link, the .a), their headers, and a pkg-config file per library.
# The prefix is the argument, else $PREFIX, else /usr/local; BINDIR, LIBDIR,
# INCLUDEDIR, PKGCONFIGDIR and DESTDIR are honoured as make's are:
#   just install ~/.local
#   DESTDIR=/tmp/stage LIBDIR=/usr/lib64 just install /usr
#   just build-install && sudo just install     # root never runs cargo
# This is for packaging and embedders. A desktop deploy of the daemon is
# `ghostframe-server install` (user unit, autostart; README "Install").

# Build and install the release build under `prefix`.
install prefix=env_var_or_default("PREFIX", "/usr/local"):
    ci/install.sh all release {{prefix}}

# Build and install the debug build (dev profile) under `prefix`.
debug-install prefix=env_var_or_default("PREFIX", "/usr/local"):
    ci/install.sh all debug {{prefix}}

# The build `install` does, alone (`release` or `debug`), before `sudo just install`.
build-install profile="release":
    ci/install.sh build {{profile}}

# --bins is not redundant: it is the only thing that runs the tests in binary
# crates (ghostframe-server, ghostframe-e2e's codec_report). `--lib` skips them silently.
test-unit:
    cargo test --workspace --lib
    cargo test --workspace --bins

# --- Fuzzing ------------------------------------------------------------
#
# One cargo-fuzz crate at `fuzz/`, outside the workspace (DEVELOPERS.md,
# "Fuzzing"). cargo-fuzz needs a nightly: rust-toolchain.toml pins stable, and
# an explicit `+toolchain` overrides it. Keep this in step with FUZZ_NIGHTLY in
# .github/workflows/nightly.yml.
fuzz-nightly := "nightly-2026-06-08"

# Fuzz one target for `secs` seconds: `just fuzz fec_frame 300`. The targets are
# the `[[bin]]` names in fuzz/Cargo.toml.
fuzz target secs="60":
    cargo +{{fuzz-nightly}} fuzz run {{target}} -- -max_total_time={{secs}} -rss_limit_mb=2048

# Seed fuzz/corpus/<target>/ from the protocol and client-core encoders. The
# corpus is not checked in.
fuzz-corpus:
    cargo run --manifest-path fuzz/Cargo.toml --bin gen_corpus -- fuzz/corpus

# The fuzz targets still compile (stable; what the PR-time CI job runs).
fuzz-check:
    cargo check --locked --manifest-path fuzz/Cargo.toml --bins

# The openh264 lib tests and browserless scenes against ONE libopenh264, named
# by its absolute path (GHOSTFRAME_H264_OPENH264_LIB, which the tests and the
# scenes read as the daemon does). Without a path they use the system's. CI runs
# Ubuntu's 2.4.1 and a developer machine may have 2.6.x, so run it against the
# other layout before touching `openh264_sys.rs`; DEVELOPERS.md says how to get
# a 2.4.x without installing it.
test-openh264 lib="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -n "{{lib}}" ]]; then export GHOSTFRAME_H264_OPENH264_LIB="$(realpath "{{lib}}")"; fi
    cargo test --release -p ghostframe-lib --lib -- openh264 observed \
        --skip h264_direct_ --skip dmabuf_real_ --skip gpu_pipeline::
    cargo test --release -p ghostframe-e2e --test browserless_h264 openh264_ -- --test-threads=1

# --- Native client only -----------------------------------------------
#
# The `ghostframe` binary and the crates beneath it. None of this touches
# the server, the web client, Docker, or the e2e harness -- which matters
# on a machine that cannot afford to build the workspace. `ghostframe-tsnet`
# leaves its `web-embed` feature off here, so ghostbridge is built with
# `-tags noweb` and no web build step is involved at all.
#
# `ghostframe-client-net` is in the build list but NOT the test/lint lists:
# its dev-dependencies include `ghostframe-lib`, so exercising its tests
# drags in the whole server (and, through it, the embedded SPA). Run
# `cargo test -p ghostframe-client-net` separately when you have the
# headroom for that.
client-build-crates := "-p ghostframe-cli -p ghostframe-client-native -p ghostframe-client-gpu -p ghostframe-render -p ghostframe-client-h264 -p ghostframe-h264-syntax -p ghostframe-client-core -p ghostframe-client-net -p ghostframe-client-capi -p ghostframe-protocol -p ghostframe-tsnet"
client-test-crates := "-p ghostframe-cli -p ghostframe-client-native -p ghostframe-client-gpu -p ghostframe-render -p ghostframe-client-h264 -p ghostframe-h264-syntax -p ghostframe-client-core -p ghostframe-client-capi -p ghostframe-protocol -p ghostframe-tsnet"

# Build the `ghostframe` native client (debug). No server, no web client.
build-client:
    cargo build {{client-build-crates}}

# Build the `ghostframe` native client (release).
build-client-release:
    cargo build --release {{client-build-crates}}

# `cargo test -p <crate>` silently drops test binaries that fail to compile
# and still reports 0 failed (see AGENTS.md), so the clippy --all-targets
# pass below is the real gate, not the test summary. Both run here.
#
# Clippy and unit-test the native client crates.
test-client:
    cargo clippy {{client-test-crates}} --all-targets -- -D warnings
    cargo test {{client-test-crates}}

# Clippy the native client crates.
lint-client:
    cargo clippy {{client-build-crates}} --all-targets -- -D warnings

# The GLES backend, for GPUs with no Vulkan driver (Mali Midgard and friends).
# Mutually exclusive with the default `vulkan` feature, so it needs its own
# pass -- a `--all-features` build would fail the compile_error! guard on
# purpose.
#
# CI can only *check* this (no runner has a Mali GPU), which is exactly why it
# must be checked: a feature nobody builds is already broken. On real hardware
# run `test-client-gles` instead.
#
# Pairs `gles` with `decode-vaapi` as a compile-coverage choice: the decode
# backend is a separate feature axis (ghostframe-client-gpu's `[features]`), and
# this pairing compiles every line of the GLES render path together with the
# FFmpeg/VA-API decode path on an x86 runner. The real ARM pairing,
# `gles,decode-gstreamer`, is `check-gstreamer`'s last line and
# `build-client-gles`.
check-gles:
    cargo clippy -p ghostframe-client-gpu --no-default-features --features gles,decode-vaapi,test-support --all-targets -- -D warnings
    # The whole chain, not just client-gpu. Cargo unions features across the
    # entire graph, so a crate further up that depends on client-h264 with
    # defaults left on re-enables the other backend and collides -- from a
    # manifest the line above never looks at. That happened: client-native had
    # exactly that dependency, and a client-gpu-only gate reported green while
    # `just build-client-gles` could not link.
    cargo check -p ghostframe-cli --no-default-features --features gles,decode-vaapi

# The ARM client's decode backend (GStreamer, over the stateless V4L2 decoders),
# for a machine with no VA-API driver. Builds anywhere GStreamer's development
# headers are present, including an x86 runner, so CI compile-checks it. Checked
# on its own so a break is attributed to the decoder rather than the GPU
# backend, and so the no-ffmpeg-at-all combination is covered.
check-gstreamer:
    cargo clippy -p ghostframe-client-h264 --no-default-features --features gstreamer-backend --all-targets -- -D warnings
    cargo clippy -p ghostframe-client-h264 --no-default-features --features gstreamer-backend,test-support --all-targets -- -D warnings
    cargo check -p ghostframe-cli --no-default-features --features gles,decode-gstreamer

# The GStreamer backend's tests, including the exactness oracles against a
# software decode at 640x480 and 1920x1080. Needs a stateless H.264 decoder
# (verified on RK3399/rkvdec) and GStreamer >= 1.24.1 with gst-plugins-bad's
# v4l2codecs plugin. No patches and no environment variables -- GStreamer picks
# the device. Without the hardware the tests self-skip with the reason on stderr;
# they do not fail.
test-client-gstreamer:
    cargo test -p ghostframe-client-h264 --no-default-features --features gstreamer-backend,test-support

# Build the `ghostframe` binary against the GLES backend, for a machine with
# no Vulkan driver. The feature forwards up the chain
# (cli -> client-native -> client-gpu), so it is selected once here rather
# than per crate.
build-client-gles:
    cargo build -p ghostframe-cli --no-default-features --features gles,decode-gstreamer

# The GLES backend's tests. Needs a GLES 3.1 device with
# EGL_MESA_image_dma_buf_export -- verified on Mali-T860/panfrost. Skips
# gpu_import (Vulkan-only; see that file's header).
test-client-gles:
    cargo test -p ghostframe-client-gpu --no-default-features --features gles,decode-gstreamer,test-support

# The portable tile renderer must keep building for the browser. It shares
# its source with the native client, so a native-only call added to it (a
# blocking wait, a clock, a thread) compiles here and panics in the browser:
# `ci/check-render-portable.sh` catches what the compiler cannot.
# Clippy is `--lib` only, on purpose: the crate's unit tests call the
# native-only `block_on_device`, so a wasm32 test target does not compile.
# Do not "fix" it to `--all-targets`; the host clippy covers the tests.
check-render-wasm:
    cargo check -p ghostframe-render --target wasm32-unknown-unknown
    cargo clippy -p ghostframe-render --target wasm32-unknown-unknown --lib -- -D warnings
    ci/check-render-portable.sh

# Build, lint and test the native client -- the client-only `ci-local`.
ci-client: build-client
    @echo "=== fmt-check ==="
    just fmt-check
    @echo "=== env reads only in config.rs ==="
    ci/check-env-reads.sh
    @echo "=== no big-endian helpers in wire code ==="
    ci/check-wire-endian.sh
    @echo "=== test-only features named nowhere they could unify into a build ==="
    ci/check-test-features.sh
    @echo "=== no home-directory paths in tracked files ==="
    ci/check-local-paths.sh
    @echo "=== every relative link in a tracked Markdown file resolves ==="
    ci/check-doc-links.py
    ci/check-clippy-confs.sh
    @echo "=== licences: crate fields, AGPL containment, SPDX headers ==="
    ci/check-licenses.py
    @echo "=== clippy + unit tests (native client) ==="
    just test-client
    @echo "=== cbindgen header up-to-date ==="
    cargo check -p ghostframe-client-capi
    git diff --exit-code ghostframe-client-capi/include/ghostframe_client.h
    @echo "=== the C header compiles (C99, C++11, -fshort-enums) and its layout holds ==="
    ci/check-c-header.sh
    @echo "=== rustdoc: no broken or private intra-doc links (client crates) ==="
    just doc-check-client
    @echo "=== GLES backend still compiles ==="
    just check-gles
    @echo "=== GStreamer decode backend still compiles ==="
    just check-gstreamer
    @echo "=== ghostframe-render still builds for the browser ==="
    just check-render-wasm
    @echo "=== ci-client passed ==="

# The stats panel's host tests and its headless-Chrome test (wasm-pack drives
# chromedriver; needs Chrome or Chromium installed).
test-web-ui:
    cargo test -p ghostframe-web-ui
    wasm-pack test --headless --chrome ghostframe-web-ui

# The browser renderer: the host tests of its decisions (router, idle skip,
# frame limits) and its browser tests (WebGPU in Chrome; every test file of
# the crate, so a new tests/*.rs is picked up without being named). Needs
# wasm-pack 0.15.0 and Chrome or Chromium.
test-web-renderer:
    cargo test -p ghostframe-client-wasm --lib
    WASM_BINDGEN_TEST_TIMEOUT=300 wasm-pack test --headless --chrome ghostframe-client-wasm

# Clippy for the wasm32-only code, which the workspace clippy never compiles.
lint-web:
    cargo clippy -p ghostframe-client-wasm -p ghostframe-web-ui --target wasm32-unknown-unknown --all-targets -- -D warnings
    @out="$(cargo tree -p ghostframe-client-wasm --target wasm32-unknown-unknown -i naga 2>&1 || true)"; echo "$out"; if echo "$out" | grep -q '^naga v'; then echo "naga is in the wasm32 graph" >&2; exit 1; fi

# Builds the browser client into ghostframe-web-client/dist/ (ghostbridge
# //go:embeds it at compile time): ci/build-web.sh, shared with CI. Needs the
# pinned tools: `just web-tools` once.
build-web:
    ci/build-web.sh

# Installs the web build's pinned tools into target/web-tools/ (repo-local,
# nothing in $HOME): wasm-bindgen-cli at Cargo.lock's version and binaryen
# version_117 (the wasm-opt wasm-pack 0.15.0 used).
web-tools:
    ci/install-web-tools.sh

# E2E tests that must not share a run with the rest of the suite.
#
# They pass alone and fail after a long sweep. The contention is
# machine-level and cumulative -- thermal, page cache, Docker churn --
# not concurrency within the test process, so `--test-threads=1` does
# not help: it is already in force. Measured on 2026-10-08,
# `e2e_mode_switch_chromium` passed standalone and failed 3/3 when run
# straight after a 20-minute container build and a 24-test sweep.
#
# Giving each its own `cargo test` invocation is a mitigation, not a cure:
# `e2e_multi_pattern` still came out ~50% (2/4) alone, on master as well as
# on a branch, so it is listed here to give it the best conditions rather
# than because isolation makes it deterministic. The alternative -- retuning
# thresholds that are correct on an unsaturated machine -- would make the
# tests weaker at catching the thing they exist for.
#
# Note these are all skipped on CI already (VKMS-gated, or software H.264 too
# slow on 2-vCPU runners -- see ci/skip-list.txt), so this split only shapes
# the local developer run, which is the only place they are load bearing.
e2e-isolated := "e2e_mode_switch_chromium e2e_multi_pattern e2e_progressive_refinement_chromium"

# Full e2e suite: the sweep, then the contention-sensitive tests alone.
test-e2e: build-web containers-build
    cargo test -p ghostframe-e2e --test e2e -- --test-threads=1 \
        --skip e2e_mode_switch_chromium \
        --skip e2e_multi_pattern \
        --skip e2e_progressive_refinement_chromium
    cargo test -p ghostframe-e2e --test display_resize -- --test-threads=1
    just test-e2e-isolated

# Browser display-resize e2e suite alone: rebuilds the web client and both
# images first (the client is embedded in the daemon, and e2e runs the image,
# not the tree). Needs no GPU or VKMS.
test-e2e-display-resize: build-web containers-build
    cargo test -p ghostframe-e2e --test display_resize -- --test-threads=1

# Run only the contention-sensitive e2e tests, one process each.
test-e2e-isolated: containers-build
    #!/usr/bin/env bash
    set -euo pipefail
    for t in {{ e2e-isolated }}; do
        echo "=== $t (isolated run)"
        docker rm -f ghostframe-server headscale >/dev/null 2>&1 || true
        cargo test -p ghostframe-e2e --test e2e -- "$t" --exact --test-threads=1
    done

# The stats panel e2e alone: rebuilds the web client and both images first
# (the client is embedded in the daemon, and e2e runs the image, not the tree).
test-e2e-stats: build-web containers-build
    docker rm -f ghostframe-server headscale >/dev/null 2>&1 || true
    cargo test -p ghostframe-e2e --test e2e e2e_stats_panel_subscribe_samples_unsubscribe -- --exact --test-threads=1 --nocapture

# Builds both e2e images. The server binaries are compiled inside the image
# (matching the Ubuntu runtime's glibc/ffmpeg), so no host cargo build is
# needed. The Rust target dir and cargo registry live in BuildKit cache mounts
# (ids ghostframe-target, ghostframe-cargo-registry, ghostframe-cargo-git), so
# rebuilds are incremental. The cache is not bounded: reclaim it with
#   docker builder prune --filter type=exec.cachemount
# (add `--all` to drop image layers too). Parallelism: --build-arg CARGO_JOBS=N.
containers-build:
    docker build -t ghostframe/test-server -f tests/containers/test-server/Dockerfile .
    docker build -t ghostframe/test-headscale -f tests/containers/headscale/Dockerfile tests/containers/headscale/

# Regenerate every checked-in SPIR-V file (ghostframe-lib/src/capture/shaders/*.spv)
# from its .comp, with the pinned compilers: ci/shaders.sh holds the exact
# invocation per file, and `ci/install-shader-tools.sh` installs the compilers
# (glslangValidator 16.6.0, glslc 2026.4) into target/shader-tools/bin. The first
# step rewrites cdf53_encode.comp's lifting block from its generator
# (gpu_pipeline/cdf53_shader_gen.rs); the .spv files are checked in and the build
# never runs a shader compiler. Run after any edit to a .comp or to the generator.
shaders:
    cargo test -p ghostframe-lib --lib cdf53_shader_gen::regenerate -- --ignored
    ci/shaders.sh build

# The old name, kept because the shader generator's ignored test and DEVELOPERS.md
# still say `just shaders-cdf53`. It does what `just shaders` does.
shaders-cdf53: shaders

# Fail when a checked-in .spv is not what its .comp compiles to: an edit to a
# shader without a `just shaders` ships stale SPIR-V and nothing else notices.
# Byte equality needs the pinned compilers, so the check refuses to compare with
# any others. `just check-shaders --soft` turns that refusal into a skip line (what
# `ci-local` runs on a machine without them); CI's `shaders` job installs the
# compilers with ci/install-shader-tools.sh and runs it without `--soft`.
check-shaders soft="":
    ci/shaders.sh check {{soft}}

lint:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p ghostframe-lib --all-targets --features cdf53-diag -- -D warnings

fmt-check:
    cargo fmt --all -- --check

fmt:
    cargo fmt --all

# Supply chain (deny.toml): advisories, bans, sources. Fetches the advisory
# database, so it needs the network. Licences are ci/check-licenses.py's job.
deny:
    cargo deny --workspace check advisories bans sources

# The ci-local variant. bans and sources need no network and block. Advisories
# read the last-fetched database (~/.cargo/advisory-dbs; `just deny` refreshes
# it) and only warn here, as on pull requests: a leading `-` keeps their exit
# status out of the recipe, so a missing database or a finding never fails it.
deny-offline:
    cargo deny --workspace --offline check bans sources
    -cargo deny --workspace --offline check advisories

# --- The CI tier, one recipe per job -------------------------------------
#
# .github/workflows/ci.yml calls ci-clippy, ci-unit and ci-release, and
# `ci-local` below calls the same three, so the local gate and CI cannot drift
# apart (they had: ci-local lacked the gles/gstreamer checks and `bwe_bench`, and
# ran the binary tests without an X server). The GPU-needing lib tests are the
# one intended difference: `ci-unit` takes the skip list as its argument, CI
# passes it and `ci-local` does not, so a developer with a GPU runs them.

# Every lint and static check of CI's `clippy` job, including the browser build of
# ghostframe-render, the GLES and GStreamer backends, and the repository's
# own check scripts. Needs the web client built (`just build-web`): the daemon
# embeds ghostframe-web-client/dist/.
#
# The rustdoc gate: a broken or private intra-doc link, a bare URL
# or any other rustdoc warning fails. Rustdoc lints act only under `cargo doc`, so
# clippy never sees them. ghostframe-e2e is left out (a test crate, and building it
# would unify the harness features into the lib); `--keep-going` lists every error
# rather than the first crate's. Run it after a visibility change: making an item
# private turns every doc link to it into an error here.
doc-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --exclude ghostframe-e2e --keep-going

# The rustdoc gate for the native client crates alone (no server, no web bundle).
doc-check-client:
    RUSTDOCFLAGS="-D warnings" cargo doc {{client-build-crates}} --no-deps --keep-going

# CI's `clippy` job: lints, the rustdoc gate, the GLES and GStreamer checks, the
# check scripts.
ci-clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    just doc-check
    just check-render-wasm
    cargo clippy -p ghostframe-lib --all-targets --features cdf53-diag -- -D warnings
    # The lib the daemon links (no features) and the one the e2e image links (loss
    # injection only): the unit tests always have both harness features, so these two
    # are the only builds where the harness hooks are empty or partial.
    cargo clippy -p ghostframe-lib --lib -- -D warnings
    cargo clippy -p ghostframe-lib --lib --features test-loss-injection -- -D warnings
    just check-gles
    just check-gstreamer
    ci/check-env-reads.sh
    ci/check-wire-endian.sh
    ci/check-test-features.sh
    ci/check-local-paths.sh
    ci/check-doc-links.py
    ci/check-clippy-confs.sh
    ci/check-licenses.py
    ci/check-release-features.sh

# Every unit test of CI's `unit` job. `skip` is extra libtest arguments for the
# `--lib` run, e.g. "--skip dmabuf_real_ --skip h264_direct_": CI passes the
# tests that need a GPU or a VA-API device, `ci-local` passes nothing.
#
# --bins is not redundant: it is the only thing that runs the tests in binary
# crates (ghostframe-server, ghostframe-e2e's codec_report), and `--lib` skips
# them silently. They need an X server (ghostframe-server's xdamage tests), hence
# xvfb-run; -noreset because Xvfb otherwise resets each time its last client
# disconnects and tears down a connection made during the reset.
#
# An integration-test target is run only when it is named here (or in
# e2e.yml); a new tests/*.rs is invisible to CI until it is listed.

# CI's `unit` job; `skip` is extra libtest arguments for the `--lib` run.
ci-unit skip="":
    cargo test --workspace --lib {{ if skip == "" { "" } else { "-- " + skip } }}
    # Doctests run in no other step (`--lib` skips them); filtered to `capture::`,
    # the borrow-checker compile-fail checks of the gpu_pipeline views.
    cargo test -p ghostframe-lib --doc capture::
    xvfb-run -a -s "-screen 0 1280x1024x24 -noreset" cargo test --workspace --bins
    cargo test -p ghostframe-server --test commands

# CI's `build-release` job: the whole workspace in release mode, without the e2e
# harness (so no test feature reaches the daemon), then the two checks on the
# binary it made. Not the build to install from: that is `just build-release`.

# CI's `build-release` job.
ci-release:
    cargo build --workspace --release --exclude ghostframe-e2e
    if grep -aq 'software Vulkan permitted (test build)' target/release/ghostframe-server; then echo "::error::release ghostframe-server contains the software-Vulkan test-build literal: a test-only feature leaked into a release build" >&2; exit 1; fi
    ci/check-release-binary.sh

# Run the fast CI tier (everything in .github/workflows/ci.yml) locally,
# in the same order. Also covers client-core.yml's stats panel and web renderer
# jobs, which need wasm-pack 0.15.0 and Chrome. Does NOT run e2e — use `just test-e2e` for that.

# The fast CI tier, locally: ci-clippy, ci-unit, ci-release and the rest of ci.yml.
ci-local:
    @echo "=== fmt-check ==="
    just fmt-check
    @echo "=== supply chain: bans and sources (cargo-deny) ==="
    if command -v cargo-deny >/dev/null; then just deny-offline; else echo "cargo-deny not installed, skipping: cargo install cargo-deny --locked"; fi
    @echo "=== web client build (the daemon embeds dist/, so before anything compiles it) ==="
    just build-web
    @echo "=== clippy, the GLES and GStreamer backends, the check scripts (ci-clippy) ==="
    just ci-clippy
    @echo "=== SPIR-V up to date with its shaders (skipped without the pinned compilers) ==="
    just check-shaders --soft
    @echo "=== unit tests (ci-unit; no GPU skips, so the GPU tests run here) ==="
    just ci-unit
    @echo "=== stats panel (host tests + headless Chrome) ==="
    just test-web-ui
    @echo "=== web renderer (clippy wasm32, host tests, headless Chrome) ==="
    just lint-web
    just test-web-renderer
    @echo "=== wasm bundle under 1 MiB ==="
    ci/test-check-wasm-size.sh
    ci/check-wasm-size.sh
    @echo "=== release build (ci-release) ==="
    just ci-release
    @echo "=== cbindgen headers up-to-date ==="
    cargo check -p ghostframe-server-capi
    git diff --exit-code ghostframe-server-capi/include/ghostframe.h
    cargo check -p ghostframe-client-capi
    git diff --exit-code ghostframe-client-capi/include/ghostframe_client.h
    ci/check-c-header.sh
    @echo "=== go vet + build (both tags) ==="
    # Cargo no longer leaves dist/ in ghostbridge/ (build.rs builds from a mirror in OUT_DIR), and the untagged vet needs it for //go:embed.
    cd ghostbridge && make sync-dist && go vet ./... && go build ./... && go test ./...
    # The native client's archive; untagged vet never sees web_dist_noweb.go.
    cd ghostbridge && go vet -tags noweb ./... && go build -tags noweb ./... && go test -tags noweb ./...
    @echo "=== ci-local passed ==="

firefox-bin := env_var_or_default('GHOSTFRAME_E2E_FIREFOX_BIN', '/usr/bin/firefox')

# Verify host has what the Firefox e2e path needs.
e2e-firefox-doctor:
    @command -v {{firefox-bin}} >/dev/null || { echo "missing: {{firefox-bin}}"; exit 1; }
    @command -v geckodriver >/dev/null || { echo "missing: geckodriver"; exit 1; }
    @command -v certutil >/dev/null || { echo "missing: certutil (install nss-tools / nss / libnss3-tools)"; exit 1; }
    @echo "firefox-e2e prereqs OK"

# Run only the Firefox slice of the e2e suite.
e2e-firefox: containers-build
    cargo test -p ghostframe-e2e --test e2e -- _firefox --test-threads=1
