# Continuous integration

Ghostframe runs four GitHub Actions workflows. This page documents what
each one does, how to reproduce a failure locally, and the triage flow for
nightly-sweep issues.

**One source of truth.** The commands CI runs for lint, unit tests and the
release build are Just recipes (`ci-clippy`, `ci-unit`, `ci-release`), and
`just ci-local` calls the same three. The workflow runs `just <recipe>`; it
does not repeat the command list. To change what a CI job checks, edit the
recipe, and the local gate changes with it. The two were kept by hand before,
and had drifted (the local gate lacked the GLES and GStreamer checks and
`bwe_bench`, and ran the binary tests without an X server).

## Workflows

### `ci.yml` — fast tier

Runs on every pull request and every push to `master`. Nine parallel jobs:

| Job | What it runs | Local equivalent |
|---|---|---|
| `fmt` | `cargo fmt --all -- --check` | `just fmt-check` |
| `cargo-deny` | `cargo deny check bans sources` (blocking), then `check advisories` (warns only on a PR: `continue-on-error`). Policy in `deny.toml`; licences stay `ci/check-licenses.py`'s | `just deny` (network) or `just deny-offline` |
| `clippy` | `just ci-clippy`: `cargo clippy --workspace --all-targets -- -D warnings`; the rustdoc gate (`doc-check`); `ghostframe-render` for wasm32 (`check-render-wasm`); `ghostframe-lib` with `cdf53-diag`; the GLES and GStreamer backends (`check-gles`, `check-gstreamer`); the check scripts (`ci/check-env-reads.sh`, `check-test-features.sh`, `check-local-paths.sh`, `check-licenses.py`, `check-release-features.sh`) | `just ci-clippy` |
| `unit` | `just ci-unit "<skip list>"`: `cargo test --workspace --lib` minus the GPU-only tests; the `capture::` doctests (`cargo test -p ghostframe-lib --doc capture::`); `cargo test --workspace --bins` under `xvfb-run`; `cargo test -p ghostframe-server --test commands` | `just ci-unit` (no skip list, so the GPU tests run) |
| `shaders` | `just check-shaders`: recompiles every shader and compares byte for byte with the checked-in `.spv` (14 files). The compilers are LunarG's Vulkan SDK 1.4.363.0 (glslang 16.6.0, glslc 2026.4), installed by `ci/install-shader-tools.sh` pinned by SHA-256 and cached. `ci/shaders.sh` holds the one invocation per file | `just check-shaders` (`--soft` skips on a machine without those compilers; `ci-local` does that) |
| `build-release` | `just ci-release`: `cargo build --workspace --release --exclude ghostframe-e2e`, then the checks on the binary (`ci/check-release-binary.sh` and the software-Vulkan literal). Not the build to install from: that is `just build-release` (`-p ghostframe-server` only) | `just ci-release` |
| `web-client` | `ci/build-web.sh`, then the wasm size gate (`ci/check-wasm-size.sh`) | `just build-web` |
| `cbindgen-check` | `cargo check -p ghostframe-server-capi` + `git diff --exit-code ghostframe-server-capi/include/ghostframe.h`, the same for `ghostframe-client-capi`, and `ci/check-c-header.sh` | `cargo check -p ghostframe-server-capi && git status` |
| `go-vet` | `go vet`, `go build` and `go test` in `ghostbridge/`, with and without `-tags noweb` | `cd ghostbridge && make sync-dist && go vet ./... && go build ./...` |

All nine run on every PR; make `cargo-deny` a required check after a week green (EC-3). Its advisories step only warns on a PR by design (owner decision D3): the scheduled run below fails on them.

To run the whole fast tier locally in one shot: `just ci-local`.

The rustdoc gate is `just doc-check` (`RUSTDOCFLAGS="-D warnings" cargo doc --workspace
--no-deps --exclude ghostframe-e2e --keep-going`), the second step of `ci-clippy`
and so of the `clippy` job and `ci-local`; `ci-client` runs `doc-check-client`
over the client crates. A broken or private intra-doc link, or a bare URL, fails
it. It does not pass `--document-private-items`: that would be noisy.

The `unit` job passes `--skip` for the lib tests that need a real GPU or VA-API
device (`dmabuf_real_`, `gpu_pipeline::*`, `h264_direct_`, ...). They fail rather
than self-skip without the hardware, so the exemption lives in the workflow, by
name, where a reader finds it. `ci-local` passes no skip list: a developer with
a GPU should see them run. An integration-test target runs in CI only if a
workflow names it (`commands` above, the rest in `e2e.yml`).

### `client-core.yml` — the client crates and the browser

Runs on every pull request and every push to `master`, with a read-only token
and the same cancel-in-progress concurrency group as the others. Four jobs:

| Job | What it runs |
|---|---|
| `test` | `cargo test` for `ghostframe-protocol`, `-client-core`, `-render` and `-web-ui`; then a wasm32 build of those, `ghostframe-client-wasm` and `ghostframe-client-net`. `ghostframe-client-net` is built for wasm on purpose (owner decision D9): its wasm `cfg` branches compile nowhere else. Its own tests run in `e2e.yml` |
| `fuzz-check` | `cargo check --locked --manifest-path fuzz/Cargo.toml --bins` (the nightly runs them) |
| `web-ui` | clippy for wasm32, then the stats panel in headless Chrome (`wasm-pack test`) |
| `web-renderer` | clippy for wasm32 (and no `naga` in the wasm graph), the host tests, and the WebGPU renderer in headless Chrome |

The browser jobs are `just lint-web`, `just test-web-ui` and
`just test-web-renderer` locally (`ci-local` runs them).

### `e2e.yml` — end-to-end tier

Runs on every pull request and every push to `master`. Jobs:

| Job | What it runs |
|---|---|
| `loopback-h3` | `cargo test -p ghostframe-e2e --test loopback_h3` (sans-IO QUIC/H3) |
| `browserless` | `cargo test -p ghostframe-e2e --test browserless` and the named browserless, netsim and native-client suites (in-process server + headless client over the netsim), plus the client crates' own tests |
| `browserless-cc` | the congestion-control scenes (`browserless_model_controller` and friends), split out because they take about 25 minutes of wall clock |
| `harness-smoke` | `cargo test -p ghostframe-e2e --test harness_smoke` |
| `e2e` | full `cargo test -p ghostframe-e2e --test e2e` suite minus the VKMS-gated subset |

`loopback-h3`, `browserless`, `harness-smoke` and `e2e` are required for
merge. `browserless` needs no Docker, GPU, or kernel modules — it runs the real
server against a headless Rust client in one process — so it stays cheap as
the suite grows.

#### Why some e2e tests are skipped

The exact list lives in [`ci/skip-list.txt`](../ci/skip-list.txt), grouped
into two categories:

**Category 1 — VKMS-gated (~25 tests).** Tests whose body calls
`setup_e2e_webgpu_gpu(...)` or passes `--x11-sink` to the test pattern.
They require the host kernel's `vkms` module (`enable_writeback=1`) with
`/dev/dri` bind-mounted into the test-server container. GitHub-hosted
runners cannot load kernel modules.

**Category 2 — software H.264 decode too slow on 2-vCPU runners
(3 tests).** `e2e_h264_motion`, `e2e_h264_ssim_golden`, `e2e_multi_pattern`.
The GitHub-hosted `ubuntu-24.04` runner is 2 vCPU + 7 GB RAM with no real
GPU, and Chrome's software H.264 decode can't keep pace with the
server-side x264 encoder. By the time the test samples the canvas, the
decoder is still showing the first frame and the "did the spinner
animate?" assertion sees identical snapshots and fails. Chrome 148 stable
on the runner *does* support H.264 + WebCodecs (verified by the workflow's
"Probe Chromium codec support" step); the gap is purely runner-throughput.
These three remain runnable locally on any developer machine.

When a new GPU-pipeline e2e test lands, add its name to Category 1 in the
same PR. When a test no longer needs VKMS, remove it.

Developers on a machine with VKMS loaded run the full suite locally with
`just test-e2e`; the skip list is **not** consulted locally.

### `nightly.yml` — nightly sweep

Runs at 03:00 UTC daily and on `workflow_dispatch`. Same skip list as
`e2e.yml`, but uses `cargo-nextest run --retries 2` so flaky tests are
re-attempted before failing the run.

The nightly workflow has more than the sweep:

- `e2e-sweep` (above), with `report-failure` opening the issue. Both create the
  `nightly-failure` label first if the repository does not have it yet.
- `deny-advisories` (below).
- `fuzz` (one job per target of `fuzz/`, five minutes each) and `miri` (the two
  crates with `unsafe`), on a pinned nightly toolchain, the only nightly use in
  the repository (decision D4). `report-fuzz-failure` opens their issue.

The same workflow runs `cargo deny check advisories` as `deny-advisories`: a new
advisory against an unchanged `Cargo.lock` surfaces here without waiting for a
pull request. It opens (or comments on) its own issue, "cargo-deny found a
security advisory". Triage: bump the crate, or add an `ignore` entry to
`deny.toml` with the advisory ID, a reason and a revisit date.

On failure, the workflow opens (or comments on) an issue labeled
`nightly-failure`. The nightly is **not required for merge** — it's a
post-merge canary.

#### Triaging a nightly-failure issue

1. Open the linked run; download the `nightly-nextest-report` artifact.
2. The report's `target/nextest/.../report.junit.xml` lists per-test
   attempts. A test that failed all three attempts is a real regression;
   one that passed on retry is a flake.
3. If the failure is in a test that's documented as flaky in
   `~/.claude/projects/-home-cedric-work-ghostframe/memory/feedback_e2e_test_isolation_flake.md`
   (or similar memory files), it's expected churn — comment on the issue
   and leave it open until the underlying flake is fixed.
4. If the failure is in a previously-stable test, it's a regression — open
   a PR that fixes it; close the issue with a reference to the fix commit.

## Reproducing CI failures locally

The CI runs the Just recipes above and plain `cargo` commands, with no special
environment beyond the system packages installed by the
[`_setup-system-deps`](../.github/workflows/_setup-system-deps/action.yml)
composite action. Mirroring locally:

```bash
# Install build deps (Ubuntu 24.04)
sudo apt-get install -y \
  build-essential pkg-config clang libclang-dev \
  libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libavdevice-dev \
  libx264-dev \
  libx11-dev libxext-dev libxdamage-dev libdrm-dev

# Then mirror the fast tier (or one job of it: just ci-clippy, just ci-unit,
# just ci-release). `ci-unit` runs the binary tests under xvfb-run, so it
# needs Xvfb installed (Debian/Ubuntu: `xvfb`).
just ci-local

# Or mirror the e2e tier (requires Docker)
just test-e2e
```

For the e2e tier, the CI also passes `--skip` flags constructed from
`ci/skip-list.txt`. Locally, you typically want the full suite, so don't
pass `--skip` and just run `just test-e2e`.

## Configuring branch protection (one-time admin step)

The workflows produce status checks that should be marked required in the
repo's branch-protection rules for `master`. After the workflows have run
at least once (so GitHub knows the status-check names), apply:

```bash
gh api \
  --method PUT \
  -H "Accept: application/vnd.github+json" \
  repos/<OWNER>/<REPO>/branches/master/protection \
  -F required_status_checks[strict]=false \
  -F required_status_checks[contexts][]='fmt' \
  -F required_status_checks[contexts][]='clippy' \
  -F required_status_checks[contexts][]='unit' \
  -F required_status_checks[contexts][]='build-release' \
  -F required_status_checks[contexts][]='web-client' \
  -F required_status_checks[contexts][]='cbindgen-check' \
  -F required_status_checks[contexts][]='go-vet' \
  -F required_status_checks[contexts][]='loopback-h3' \
  -F required_status_checks[contexts][]='browserless' \
  -F required_status_checks[contexts][]='harness-smoke' \
  -F required_status_checks[contexts][]='e2e' \
  -F enforce_admins=false \
  -F required_pull_request_reviews= \
  -F restrictions=
```

(Replace `<OWNER>/<REPO>` with the actual repo path. `strict=false`
disables the "require branches to be up to date" rule that would force a
re-run of CI on every parallel merge — see the design spec for why we keep
this off.)

## Toolchain

The compiler is pinned in [`rust-toolchain.toml`](../rust-toolchain.toml)
(currently **1.96.1**). Every job installs exactly that, once, through the
[`_setup-rust`](../.github/workflows/_setup-rust/action.yml) composite action
(`rustup toolchain install`, which reads the file, with its components and
targets), so CI, the test-server container, and your local checkout all build
and lint with the same rustc. The workflows used to install
`dtolnay/rust-toolchain@stable` first and let rustup switch to the pinned
channel afterwards: two downloads per job, with the inputs going to the wrong
toolchain.

This exists because `clippy -- -D warnings` on a floating stable turns every
new lint into a build failure on code nobody touched: on 2026-09-07 stable
moved 1.96.1 → 1.98.1 and `clippy::chunks_exact_to_as_chunks` errored on ~45
pre-existing `chunks_exact(N)` call sites across the workspace.

Bumping is its own PR, never a drive-by:

```bash
# edit rust-toolchain.toml, then
cargo clippy --workspace --all-targets -- -D warnings
```

and fix whatever the new stable reports. The fuzz and Miri jobs of `nightly.yml`
are the only users of a nightly toolchain (decision D4); they name it with
`+toolchain`, in `FUZZ_NIGHTLY`.

## Third-party actions

Every `uses:` of a third-party action names a full commit SHA, with the release
it was taken from in a comment (`uses: actions/checkout@<sha>  # v7.0.1`), so a
moved tag or a compromised branch cannot change what CI runs. Dependabot's
`github-actions` ecosystem (`.github/dependabot.yml`) keeps the SHAs current and
rewrites the comment. To add an action, resolve its tag to a commit:

```bash
gh api repos/<owner>/<repo>/commits/<tag> --jq .sha
```

and never write `@v1`, `@main` or `@stable`. This check must print nothing:

```bash
grep -rnE 'uses: [^.][^@]*@(v[0-9]+|main|stable|master)\b' .github
```

Local composite actions (`uses: ./.github/workflows/_setup-rust`) need no pin.

## Local pre-commit gate

The repo ships a git pre-commit hook that refuses commits failing
`cargo fmt --all -- --check` or `cargo clippy -p <changed crates> --all-targets -- -D warnings`
(the same checks CI's `fmt`/`clippy` jobs run). Crates that don't build on
your machine (e.g. `ghostframe-lib` without ffmpeg dev headers) are skipped
with a warning and left to CI. Enable it once per clone:

```bash
git config core.hooksPath .githooks
```

Bypass in an emergency with `git commit --no-verify` — CI will still block the PR.

## Regenerating SPIR-V

The 14 `.spv` files under `ghostframe-lib/src/capture/shaders/` are checked in and
`include_bytes!`'d; the build never runs a shader compiler. After editing a `.comp`
(or `cdf53_shader_gen.rs`), regenerate them and commit the result:

```bash
ci/install-shader-tools.sh                 # once: glslang 16.6.0 + glslc 2026.4 into target/shader-tools/bin
just shaders                               # ci/shaders.sh finds them there; the generator step, then every file's own invocation
just check-shaders                         # what CI's `shaders` job runs
```

`ci/shaders.sh` holds the exact command per file (ten are `glslangValidator -V`,
`tile_sad` is plain `glslc`, and the three `cdf53_*` variants are `glslc -O` for
Vulkan 1.1 with `-DCDF53_FORWARD_ONLY=1`, `-DCDF53_RLE_SUBGROUP=1` and no define
for `cdf53_encode_wg`); they were measured against the committed bytes, so a
first run changes nothing. The SPIR-V header records the compiler, so the check
refuses to run with any other version. Moving to a newer SDK means changing the
version and hash in `ci/install-shader-tools.sh` and the two versions in
`ci/shaders.sh`, then `just shaders` and committing the diff; unifying the files on
one tool and one flag set changes the SPIR-V the GPU runs, and is a separate PR with
the GPU gates.
