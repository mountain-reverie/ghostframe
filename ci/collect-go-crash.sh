#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Collect what a Go runtime crash in an e2e process leaves behind, so it can be
# analysed off the runner: the core, the binary that wrote it, and a short
# summary printed to the job log. Best effort: it never fails the job.
#
# Usage: ci/collect-go-crash.sh CORES_DIR OUT_DIR LOG_FILE BINARY...
#
#   CORES_DIR  where kernel.core_pattern writes cores, named core.<comm>.<pid>.<time>
#              (set by .github/workflows/_go-crash-capture)
#   OUT_DIR    receives the files to upload; stays empty when there is no core
#   LOG_FILE   the test run's output, searched for the Go runtime's own report
#   BINARY...  candidate executables; a core is kept only when its name
#              (comm, 15 characters) matches one of them, so a crashed browser
#              or docker CLI does not fill the artifact
#
# Prints `found=true` or `found=false` to $GITHUB_OUTPUT when it is set.
# How to analyse the result: docs/go-crash-cores.md.

set -u
shopt -s nullglob

cores_dir=$1 out_dir=$2 log_file=$3
shift 3
binaries=("$@")

say() { printf '%s\n' "$*"; }
set_found() { [ -n "${GITHUB_OUTPUT:-}" ] && echo "found=$1" >> "$GITHUB_OUTPUT"; }

mkdir -p "$out_dir"

# The newest core whose comm matches a candidate binary, and that binary.
core="" binary=""
for c in $(ls -t "$cores_dir"/core.* 2>/dev/null); do
  name=${c##*/core.}
  comm=${name%.*.*} # strip .<pid>.<time>
  for b in "${binaries[@]}"; do
    [ -f "$b" ] && [ -x "$b" ] || continue
    base=${b##*/}
    if [ "${base:0:15}" = "$comm" ]; then
      core=$c binary=$b
      break 2
    fi
  done
done

if [ -z "$core" ]; then
  say "go-crash-capture: no core from a candidate binary in $cores_dir"
  ls -l "$cores_dir" 2>/dev/null | head -20
  set_found false
  exit 0
fi

say "go-crash-capture: core $core ($(du -h "$core" | cut -f1)), binary $binary"
set_found true

# 1. What Go itself said (the log is where the traceback and the stack bounds
#    of a failed unwind are).
{
  echo "# the Go runtime's report, from $log_file"
  grep -a -n -m40 -E '^fatal error|^runtime: g[0-9]+|stack=\[|^SIG[A-Z]+:|unexpected signal|^goroutine [0-9]+ gp=.*\[running|bad pointer in frame|invalid pointer found' "$log_file" 2>/dev/null | cut -c1-300
} > "$out_dir/go-summary.txt"

# 2. The machine the core was written on: the signal frame size depends on the
#    CPU's xsave area, and symbolising needs the same libraries.
{
  echo "# $(date -u +%FT%TZ)"
  uname -a
  grep -m1 'PRETTY_NAME' /etc/os-release
  lscpu | grep -E 'Model name|^CPU\(s\)'
  if grep -q -m1 avx512f /proc/cpuinfo; then echo 'avx512: yes'; else echo 'avx512: no'; fi
  command -v go > /dev/null && go version
  rustc --version 2> /dev/null
  echo "# ldd"
  ldd "$binary" 2>&1
} > "$out_dir/environment.txt"

# 3. A debugger summary of the crashing thread, when gdb can be had.
if ! command -v gdb > /dev/null; then
  sudo apt-get install -y --no-install-recommends gdb > /dev/null 2>&1 || say "go-crash-capture: gdb not installed"
fi
if command -v gdb > /dev/null; then
  gdb -batch -nx -q -iex 'set auto-load off' -iex 'set print thread-events off' "$binary" "$core" \
    -ex 'set pagination off' \
    -ex 'echo \n== crashing thread\n' -ex 'bt 40' \
    -ex 'echo \n== registers\n' -ex 'info registers rip rsp rbp' \
    -ex 'echo \n== the stack words just above rsp\n' -ex 'x/48gx $rsp' \
    -ex 'echo \n== threads\n' -ex 'info threads' \
    > "$out_dir/gdb-summary.txt" 2>&1
  # When the runtime died scanning or copying a goroutine stack (the three
  # crashes seen so far), look at that goroutine: its stack bounds, its saved
  # registers, the top of its stack, and whether the kernel's xsave magic
  # ("FPXS", 0x46505853) of a signal frame sits in it.
  fn=$(grep -a -o -m1 -E 'runtime\.(scanstack|copystack|shrinkstack|newstack) \(gp=' "$out_dir/gdb-summary.txt" | sed -E 's/ \(gp=//')
  if [ -n "$fn" ]; then
    gdb -batch -nx -q -iex 'set auto-load off' -iex 'set print thread-events off' "$binary" "$core" \
      -ex 'set pagination off' -ex "frame function $fn" \
      -ex 'echo \n== the goroutine the runtime was working on\n' \
      -ex 'p gp' -ex 'p gp.goid' -ex 'p gp.atomicstatus' -ex 'p/x gp.stack' -ex 'p/x gp.sched' -ex 'p/x gp.stktopsp' \
      -ex 'echo \n== top 512 bytes of that stack\n' -ex 'x/64gx gp.stack.hi-512' \
      -ex 'echo \n== xsave magic FPXS in that stack (a signal frame was written here)\n' \
      -ex 'find /w gp.stack.lo, gp.stack.hi, 0x46505853' \
      >> "$out_dir/gdb-summary.txt" 2>&1
  fi
  # The load segment holding rsp: a Go stack lives in a heap arena, so this
  # bounds the arena, not the stack; the stack's own bounds are in go-summary.
  rsp=$(grep -a -m1 '^rsp' "$out_dir/gdb-summary.txt" | awk '{print $2}')
  if [ -n "$rsp" ] && command -v readelf > /dev/null; then
    {
      echo "== load segment containing rsp=$rsp"
      readelf -lW "$core" | while read -r type _ va _ _ memsz _; do
        [ "$type" = LOAD ] || continue
        if ((rsp >= va && rsp < va + memsz)); then printf '  [%#x, %#x)\n' "$va" "$((va + memsz))"; fi
      done
    } >> "$out_dir/gdb-summary.txt" 2>&1
  fi
fi

say "----- go-crash-capture summary"
cat "$out_dir/go-summary.txt"
head -c 12000 "$out_dir/gdb-summary.txt" 2> /dev/null
say "----- end"

# 4. The files to take away. zstd: a core compresses several times over.
zstd -T0 -3 -q -f "$core" -o "$out_dir/core.zst"
zstd -T0 -3 -q -f "$binary" -o "$out_dir/binary.zst"
echo "${binary##*/}" > "$out_dir/binary-name.txt"
[ -f docs/go-crash-cores.md ] && cp docs/go-crash-cores.md "$out_dir/README.md"
ls -l "$out_dir"
exit 0
