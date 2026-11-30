#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Each crate reads the process environment in exactly one place, its
# config.rs, and passes the parsed values down. This script is the guard for
# that rule. CI's clippy job and `just ci-local` / `just ci-client` both run
# it, so a stray read fails locally rather than only after a push.
#
# Comment lines are excluded deliberately: the guard constrains code, not
# prose. Matching comments would push authors to stop naming `env::var` in
# documentation, which is the opposite of useful.
set -euo pipefail
cd "$(dirname "$0")/.."

status=0
fail() {
    # `::error::` is what GitHub Actions annotates; it reads fine locally too.
    echo "::error::$1"
    status=1
}
# grep exits 1 on "no match", which is the passing case here; under
# `pipefail` that would abort the script, so every stage tolerates it.
scan() { grep -rn "$@" --include='*.rs' || true; }
scan_e() { grep -rnE "$@" --include='*.rs' || true; }
drop() { grep -v "$@" || true; }
drop_e() { grep -vE "$@" || true; }
code_only() { drop_e ':[0-9]+: *(//|///|//!)'; }

# ghostframe-lib: config.rs only.
hits=$(scan 'env::var' ghostframe-lib/src \
    | drop '^ghostframe-lib/src/config.rs' \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-lib must read std::env only in config.rs"
fi

# Every ghostframe-client-* crate, same rule. ghostframe-client-gpu's
# config.rs is the one sanctioned reader (GHOSTFRAME_CLIENT_DUMP_* and the
# other GPU knobs, as `GpuOptions`); there is no exemption.
hits=$(scan 'env::var' ghostframe-client-*/src \
    | drop_e '^ghostframe-client-[a-z0-9]+/src/config\.rs' \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-client-* crates must read std::env only in config.rs"
fi

# `GpuOptions::from_env` is the one reader of the GPU knobs; every constructor
# and thread below it takes the parsed value. A `from_env` anywhere else in the
# GPU crate or the native client (a call, or a path like
# `.unwrap_or_else(DumpConfig::from_env)`) is a constructor reading the
# environment again. The embedders (ghostframe-cli, ghostframe-client-capi)
# are the legitimate callers.
hits=$(scan_e 'from_env\b' ghostframe-client-gpu/src ghostframe-client-native/src \
    | drop '^ghostframe-client-gpu/src/config.rs' \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-client-gpu and ghostframe-client-native must not call from_env outside client-gpu's config.rs"
fi

# The C library never takes its dump paths from the environment: a shipped
# library must not write files to a path the host process's environment names.
# It builds its options with `GpuOptions::for_embedded_library_from_env`, which
# clears the dumps; the plain `from_env` constructors would bring them back.
hits=$(scan_e '(GpuOptions|DumpConfig)::from_(env|lookup)\b' ghostframe-client-capi/src \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-client-capi must build its GPU options with for_embedded_library_from_env (no dumps from the environment)"
fi

# ghostframe-render is a library for the web and native clients alike:
# nothing in it reads the environment.
hits=$(scan_e 'env::(var|vars|var_os)' ghostframe-render/src | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-render must not read the process environment"
fi

# Nothing in the client crates or the CLI mutates the environment: set_var
# races every thread the process has (the Go runtime in ghostframe-tsnet
# starts its own before main), and is unsafe in edition 2024. Settings travel
# as values (`ghostframe_client_native::Config`).
hits=$(scan_e 'env::(set_var|remove_var)' ghostframe-client-*/src ghostframe-cli/src ghostframe-render/src \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-cli and ghostframe-client-* must not mutate the process environment"
fi

# ghostframe-server, same rule. tests/ is not scanned: integration tests
# legitimately read PATH. It must not mutate the environment either.
hits=$(scan 'env::var' ghostframe-server/src \
    | drop '^ghostframe-server/src/config.rs' \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-server must read std::env only in config.rs"
fi
hits=$(scan_e 'env::(set_var|remove_var)' ghostframe-server/src \
    | code_only)
if [[ -n "$hits" ]]; then
    echo "$hits"
    fail "ghostframe-server must not mutate the process environment"
fi

exit "$status"
