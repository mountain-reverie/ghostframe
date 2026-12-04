# Analysing a Go runtime crash from the e2e job

The e2e job's test binary embeds the Go runtime (ghostbridge, a `c-archive`).
Between 2026-12-01 and 2026-12-04 it aborted four times with
`fatal error: traceback did not unwind completely`, `unknown caller pc` or
`invalid pointer found on stack`, always during a garbage-collection stack
scan or a stack copy, always when a tsnet node was shutting down, and always
with the **outermost frames of a 4 KiB goroutine stack** overwritten with zeros
or small values. Nobody has caught the writer. The job now keeps the evidence.

## What the job does

- The `e2e` job runs `.github/workflows/_go-crash-capture` before the tests:
  `GOTRACEBACK=crash` for the rest of the job, `kernel.core_pattern` set to
  `/tmp/cores/core.%e.%p.%t`, and `ulimit -c unlimited` in the test step.
  A crash then prints every goroutine and aborts, and the kernel writes a core.
- On failure, `ci/collect-go-crash.sh` finds the newest core whose name matches
  the test binary (so a crashed browser is ignored), prints a summary to the
  log (the Go runtime's own report, the crashing thread, the goroutine being
  scanned) and uploads the artifact **`go-crash-core`**, kept 7 days:
  `core.zst`, `binary.zst` (the executable that wrote it), `go-summary.txt`,
  `gdb-summary.txt`, `environment.txt` (kernel, CPU, `ldd`) and this note.
  A job without a crash uploads nothing.
- Not covered: a crash in the `ghostframe-server` container. Its Go fatal error
  and goroutine dump are in the container's log (artifact `e2e-failure-logs`),
  but no core leaves the container.

Do **not** set `GODEBUG=gcshrinkstackoff=1` (or `asyncpreemptoff=1`) in the
e2e job while you are waiting for a core: it may hide the crash. Decide that
after the first core.

## Opening it

Download the artifact, then:

```bash
zstd -d core.zst -o core && zstd -d binary.zst -o "$(cat binary-name.txt)"
chmod +x "$(cat binary-name.txt)"
gdb -nx -iex 'set auto-load off' "./$(cat binary-name.txt)" core
```

The binary was built on the runner, so addresses and the Go DWARF match. Shared
libraries (`environment.txt` lists them) come from your machine; that only
affects frames inside C libraries, not the Go frames. Go's own DWARF lets gdb
print runtime structures: `p *gp`, `p/x gp.stack`.
(`dlv core` also works with `--check-go-version=false` if your Delve is older than
the Go version; gdb is the safer first tool here.)

## What to look at

1. **Which goroutine and which stack.** `bt` in the crashing thread usually ends
   in `runtime.throw` from `runtime.(*unwinder).next`, called by `scanstack` or
   `copystack`. `frame function runtime.scanstack`, then
   `p/x gp.stack` (the `[lo, hi)` the runtime thinks it owns), `p/x gp.sched`,
   `p/x gp.stktopsp`, `p gp.goid`, `p gp.atomicstatus`. The summary already
   prints these.
2. **The top of that stack.** `x/64gx gp.stack.hi-512`. A healthy stack ends
   with `runtime.goexit+1` as a return address at `hi-8` and the goroutine's
   entry function's frame just below it. Zeros or small integers there are the
   damage. Note the exact offset from `hi` (the crashes so far: 0x58).
3. **The signal frame.** `find /w gp.stack.lo, gp.stack.hi, 0x46505853` looks for
   the kernel's xsave magic `FPXS`. Found: a signal frame was written into this
   memory, fresh or left over from the memory's earlier use. The magic sits at
   offset 0x1d0 of the xsave area, so the area starts 0x1d0 below it; the kernel
   puts that area **above** the `rt_sigframe` (`siginfo` and `ucontext`, with the
   saved `rip` and `rsp` and the signal number), so the frame's registers are in
   the memory just below the area. Read the saved `rsp` from the `ucontext`: the
   thread whose stack pointer was there took the signal, and its `rsp` tells
   which stack it was on. A frame is 2.4 KiB (AVX-512) to 3.4 KiB, nearly a whole
   4 KiB goroutine stack. `environment.txt` says whether the CPU has AVX-512.
4. **Who owns the neighbouring memory.** `info threads` and each thread's `bt`
   (`thread apply all bt 8`). Look for a thread running a goroutine (a `Go`
   frame, not `futex`) at the time, and for threads created by Rust (not
   `runtime.mstart`): the extra Ms of `cgocallback`.
5. **Signal handlers.** A core does not record `sigaction` flags. The hazard to
   rule in or out is a handler registered without `SA_ONSTACK` (tokio's
   `signal-hook-registry` registers with `SA_RESTART` only) delivered on a thread
   that is running a goroutine: the signal frame lands on the small goroutine
   stack and overruns into its neighbour. `strace -f -e
   trace=rt_sigaction,sigaltstack` on a local run of the same tests lists the
   handlers; `ghostframe_tsnet::signals::ensure_onstack` fixes a known one.
6. **Writer candidates if there is no signal frame.** The zeroed or small values
   at a fixed offset from `hi` point at something writing to freed stack memory:
   a stack-copy that lost its top frames, a freed and reused stack with a stale
   pointer into it, or a thread's `CLONE_CHILD_CLEARTID`/robust-list write after
   exit. Check whether the same address range was a stack of another,
   finished goroutine (`allgs`: `p runtime.allgs`) and whether the damaged
   stack was recently shrunk (`gp.stack` smaller than a neighbour's).

If you have a core and need more, keep the artifact (download it before 7 days)
and rerun the job on a branch with `GODEBUG=gcshrinkstackoff=1` and then
`asyncpreemptoff=1`: a crash that stops under one of them names the mechanism.
