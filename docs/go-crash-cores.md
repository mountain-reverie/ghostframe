# Analysing a Go runtime crash from the e2e job

The e2e job's test binary embeds the Go runtime (ghostbridge, a `c-archive`).
Between 2026-12-01 and 2026-12-04 it aborted four times with
`fatal error: traceback did not unwind completely`, `unknown caller pc` or
`invalid pointer found on stack`, always during a garbage-collection stack
scan or a stack copy, always when a tsnet node was shutting down, and always
with the **outermost frames of a 4 KiB goroutine stack** overwritten with zeros
or small values. The first core (2026-12-06, below) caught the writer: a
SIGCHLD handled by tokio's handler, registered without `SA_ONSTACK`, on a
goroutine stack. The job still keeps the evidence, in case that was not the
only one.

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

## The first core: run 47608283053 (2026-12-06)

`fatal error: G waiting list is corrupted` in goroutine 4376 (a wireguard-go
routine parked in `chanrecv`, stack `[0x1fa3c1253000, 0x1fa3c1254000)`), while
`e2e_tile_skip` tore down and its tsnet node closed. What the core shows:

- The top 0x520 bytes of that stack, from `0x1fa3c1253ae0` up to `hi`, hold a
  kernel signal frame and a Rust handler's frames, not Go frames. `FPXS` is at
  `0x1fa3c1253f10`, so the xsave area starts at `0x1fa3c1253d40` (`fcw`
  0x037f); the `rt_sigframe` below it has `pretcode` at `0x1fa3c1253b78`
  (libc's `__restore_rt`), and the `siginfo` at `0x1fa3c1253cb0` says
  **SIGCHLD** (17), `CLD_KILLED`, status 9: a child of the test killed by
  SIGKILL. Below the frame are return addresses into
  `signal_hook_registry::handler`, its `register` closure and
  `<UnixStream as Write>::write`, and pointers to
  `tokio::signal::registry::globals::GLOBALS`.
- The saved `uc_stack` is a 32 KiB stack (`0x1fa3c14f8000`): the thread had
  Go's signal stack and the kernel did not use it, so the handler had no
  `SA_ONSTACK`.
- The saved registers: `rip` in `tailscale.com/net/portmapper.(*Client).getUPnPPortMapping`
  (portmapper.go:74), `r14` (Go's `g`) goroutine 4582, `rsp` `0x1fa3c12548c8`.
  The signal landed on goroutine 4582's 4 KiB stack `[0x1fa3c1254000,
  0x1fa3c1255000)`, 0x8c8 bytes above its `lo`; the frame and the handler
  went 0xd50 bytes and more below `rsp`, through that `lo`, into the top of
  goroutine 4376's stack just below. 4582 had finished (`_Gdead`) by the crash.
- 4376's `chanrecv` frame was overwritten while it was parked: the traceback
  prints its `c` as `0x7f10e8013570`, a C heap pointer the handler left. When
  the closing device woke it, the `sudog` local in that frame no longer matched
  `gp.waiting` (`0x1fa3c12456c0`, a valid heap pointer): the throw.

Who registered it: tokio 1.54 reaps children with a pidfd, but registers
SIGCHLD (through `signal-hook-registry`, `SA_RESTART` only) the first time a
`tokio::process::Child` is dropped before it was reaped (`process/unix/orphan.rs`).
Chromium killed on drop at teardown is one. So the handler appears mid-run, and
SIGCHLDs arrive exactly when a test tears down, which is also when the tsnet
node shuts down: the "always at node shutdown" of the four earlier crashes. The
bisect harness looped node lifecycles with no child processes, so nothing sent
it a SIGCHLD, which would explain why it never reproduced. The fix is `ghostframe_e2e::harness::signals`: `TestNode::join`
registers tokio's SIGCHLD handler first and adds `SA_ONSTACK`; tokio never
registers it again. It is the only handler in the e2e binary from
`signal-hook-registry`, and its only user is tokio.

Not proven: that the four earlier crashes were this same writer. They match it
(the outermost frames of a 4 KiB stack, a node shutting down) but their cores
were not kept.

Reading Go structures from a frame-less address works in gdb with
`set language c` and the quoted type name: `p/x (('runtime.g' *)0x1fa3c139da40)->stack`.
