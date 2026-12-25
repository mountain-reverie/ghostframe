// SPDX-License-Identifier: AGPL-3.0-or-later
//! `capture`: the daemon. Waits for X, connects the backend, joins the
//! tailnet and streams frames while a client is connected.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ghostframe_diagnostics::Diagnostics;
use ghostframe_lib::{DiagnosticSnapshot, GhostbridgeConfig, GhostframeServer};

use crate::capture::Backend;
use crate::capture::safety_net::{NetConfig, SafetyNet};
use crate::capture::tick_stats::thread_cpu_us;
use crate::config::{DamageMode, ServerConfig};
use crate::state;

/// The exit code for a failed [`X11Backend::new`](crate::capture::x11::X11Backend::new).
/// `ErrorKind::Unsupported` is its contract for "this session can never be
/// captured" (a 16 bpp or non-BGRX root): exit 2, which the unit does not
/// restart on. Anything else (a refused connection, an X server still
/// starting) may clear up, so it stays a plain failure the unit retries.
fn backend_connect_exit_code(e: &std::io::Error) -> i32 {
    if e.kind() == std::io::ErrorKind::Unsupported {
        2
    } else {
        1
    }
}

/// Why the capture loop stopped. The only member is the server dying: nothing
/// else ends the loop: the daemon is stopped by SIGTERM, which `commands::stop`
/// turns into the process's death after it releases held input, not into a
/// loop end.
enum LoopEnd {
    /// The `IoBridge` event loop is gone; the `&str` names the await that saw
    /// it.
    ServerGone(&'static str),
}

/// How long one start waits for the X server before giving up. The unit
/// restarts a failed start (no start limit, backoff to 60 s), so this only
/// sets how long a single attempt waits, not how long the daemon tries.
const X11_WAIT: Duration = Duration::from_secs(30);

/// The shortest wait the hidden `--x11-wait-ms` accepts: below it a single
/// connect attempt can lose to scheduling noise.
const X11_WAIT_MIN: Duration = Duration::from_millis(100);

/// The X wait for `--x11-wait-ms` (`None`: [`X11_WAIT`]). The flag is hidden
/// and the unit never passes it: it exists so a test can see the timeout
/// without a 30 s wait.
pub(crate) fn x11_wait(x11_wait_ms: Option<u64>) -> Duration {
    x11_wait_ms.map_or(X11_WAIT, |ms| Duration::from_millis(ms).max(X11_WAIT_MIN))
}

/// The exit code when the X server did not come up within the wait.
///
/// Retryable, by the same rule as [`backend_connect_exit_code`]: an X server
/// still starting, or a session not up yet, may clear up, so the unit
/// restarts it. Exit 2 (which it does not restart on) stays for what retrying
/// cannot fix. This used to be 2, and a slow login left the daemon dead.
fn x11_wait_exit_code() -> i32 {
    1
}

/// Run until the process is killed. Startup failures that need the operator
/// exit the process with code 2 and a message saying what to do.
///
/// There is no `Ok` outcome, and the type says so: `Result<Infallible, _>`
/// cannot be built from `Ok(())`, so a path that "ends cleanly" fails to
/// compile. A dead `IoBridge` used to end the loop with `Ok(())`, exit
/// code 0, and `Restart=on-failure` does not restart a clean exit, so the
/// daemon stayed down until someone started it by hand. Any return is now an
/// `Err`, so the process exits 1 and the unit restarts it.
pub(crate) async fn run(
    cfg: ServerConfig,
    x11_wait: Duration,
    diagnostics: Diagnostics,
) -> Result<std::convert::Infallible, Box<dyn std::error::Error + Send + Sync>> {
    // A join credential in the environment is refused before anything else:
    // this daemon registers by interactive `login` only (owner decision
    // 2026-12-07), and tsnet would otherwise pick the variable up by itself.
    if let Err(e) = cfg.refuse_auth_key_env() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    // Checked first, and regardless of DISPLAY: the installed unit always
    // sets DISPLAY (the one `install` was run from, `:0` failing that), so on
    // a Wayland session DISPLAY is always set and, without this, capture
    // would stream the XWayland root without saying so.
    if let Some(w) = cfg.wayland_display.as_deref() {
        eprintln!(
            "error: Wayland sessions are not supported yet: ghostframe-server captures \
             X11, and WAYLAND_DISPLAY={w} is set. If this is an X11 session with a stale \
             value in the user manager, `systemctl --user unset-environment \
             WAYLAND_DISPLAY` clears it"
        );
        std::process::exit(2);
    }

    let state_dir_path = match cfg.state_dir().and_then(|p| {
        crate::util::ensure_private_dir(&p)?;
        Ok(p)
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let state_dir = state_dir_path.to_string_lossy().into_owned();
    // Held until the process exits: no second tsnet may write this state.
    let _state_lock = match state::StateLock::acquire(&state_dir_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    // Only a node a person has already signed in (`ghostframe-server login`)
    // can start: there is no key to join with, and nobody to answer a sign-in
    // URL here.
    if !state::state_dir_seeded(&state_dir_path) {
        eprintln!(
            "error: this node has not joined a tailnet yet ({state_dir:?} holds no \
             completed join; tsnet's own tailscaled.state does not count).\n\
             run `ghostframe-server login` (it starts the service)"
        );
        std::process::exit(2);
    }
    let capture_fps = cfg.capture_fps;

    let config = bridge_config(&cfg, state_dir);

    if let Err(msg) = crate::capture::x11::wait_for_x11(x11_wait, cfg.display.as_deref()) {
        let dpy = cfg.display.as_deref().unwrap_or("(unset)");
        tracing::error!(
            "{msg}\n\
             The display is the user's own session, not ghostframe's to start. Confirm\n\
             this user can open it: `DISPLAY={dpy} xrandr --current`. The same failure\n\
             there means the X server refused the connection -- a wedged or exited\n\
             session, not a ghostframe misconfiguration. Exiting so the service manager\n\
             retries: the session may simply not be up yet."
        );
        std::process::exit(x11_wait_exit_code());
    }

    // The X server is up: connect the backend (frames, damage, input, display).
    let mut backend = match crate::capture::x11::X11Backend::new(&cfg) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: {e}");
            let code = backend_connect_exit_code(&e);
            if code == 2 {
                eprintln!("this is a property of the session, not a transient failure");
            }
            std::process::exit(code);
        }
    };

    let mut lib_config = match ghostframe_lib::config::LibConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("{e}; refusing to start");
            std::process::exit(2);
        }
    };
    // The H.264 encoder's per-frame budget is its rate over the rate it is fed.
    lib_config.transport.capture_fps = u32::try_from(capture_fps).unwrap_or(30);
    lib_config.diagnostics = Some(diagnostics.clone());
    tracing::info!(?lib_config, "effective LibConfig");

    tracing::info!("Connecting to Tailscale...");
    let server = match GhostframeServer::new(
        config,
        ":443",
        lib_config,
        backend.input_injector(),
        backend.display_controller(),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            if needs_login(&e) {
                eprintln!(
                    "error: the node is not authorised (key expired or removed?); \
                     run `ghostframe-server login`"
                );
                std::process::exit(2);
            }
            if matches!(
                e,
                ghostframe_lib::BridgeError::WebServer(
                    ghostframe_lib::WebServerError::HttpsCertsDisabled
                )
            ) {
                tracing::error!(
                    "HTTPS Certificates are not enabled for this tailnet. \
                     Enable them at https://login.tailscale.com/admin/dns and restart."
                );
                std::process::exit(2);
            }
            // `main` prints its error with `Debug`, which for a BridgeError is
            // the variant name without its explanation ("NoGpu(NoDevice(..))").
            // Say the sentence here.
            tracing::error!(error = %e, kind = e.kind_str(), "the server could not start");
            return Err(e.into());
        }
    };

    // Runtime diagnostics: the snapshot is refreshed from the bridge on this
    // loop; control requests are served by a separate task so neither the
    // capture loop nor the IoBridge ever blocks on control I/O.
    let diagnostic_snapshot = Arc::new(Mutex::new(server.diagnostic_snapshot()));
    let _diagnostics_control = match cfg.runtime_dir() {
        Some(runtime_dir) => match crate::diagnostics::spawn_server_control(
            &runtime_dir,
            diagnostics.clone(),
            diagnostic_snapshot.clone(),
            env!("CARGO_PKG_VERSION").to_string(),
        ) {
            Ok(handle) => {
                tracing::info!(
                    socket = %ghostframe_diagnostics::server_socket_path(&runtime_dir).display(),
                    "diagnostics control socket listening"
                );
                Some(handle)
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not start diagnostics control socket; continuing without local control"
                );
                None
            }
        },
        None => {
            tracing::warn!(
                "XDG_RUNTIME_DIR is not set; diagnostics control socket disabled \
                 (collection still works via journald)"
            );
            None
        }
    };

    // Stopping by SIGTERM/SIGINT must not leave a key or button the remote
    // client held down on this X server (see `commands::stop`).
    match super::stop::StopSignals::install() {
        Ok(mut signals) => {
            tokio::spawn(super::stop::release_then(
                async move { signals.recv().await },
                backend.input_injector(),
                super::stop::die_by,
            ));
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not catch SIGTERM/SIGINT; input held at a stop stays held");
        }
    }

    // The join completed (an auth-key join, or already-authorised state).
    // Without the marker a later start would not count this state as joined.
    if let Err(e) = state::mark_joined(&state_dir_path) {
        tracing::warn!(error = %e, "could not record the join; the next start will ask for `login`");
    }

    tracing::info!("Server ready, entering capture loop");

    // The damage safety net. In `shadow` it only judges; in `on` the band
    // grab also acts on its plan.
    let mut net = cfg
        .damage_mode
        .net_runs()
        .then(|| SafetyNet::new(NetConfig::for_fps(capture_fps)));
    if net.is_some() {
        server.feedback().enable();
        if cfg.damage_mode == DamageMode::On {
            backend.set_allow_unchanged(true);
            tracing::info!(
                full_grab_above_pct = crate::capture::x11::bands::FULL_GRAB_ABOVE_PCT,
                "GHOSTFRAME_DAMAGE_MODE=on: the grab copies only the rows damage, the \
                 sweep and the cursor name (full grab above the threshold, when damage \
                 is unknown or distrusted); the library compares the rows they name, \
                 and a tick with nothing to show sends no pixels at all"
            );
        }
        tracing::info!(
            mode = ?cfg.damage_mode,
            sweep_every_ticks = crate::capture::safety_net::SWEEP_EVERY,
            sweep_slices = crate::capture::safety_net::SWEEP_SLICES,
            "damage safety net running; counters follow as `damage safety net` lines"
        );
    }
    let mut feedback_buf = Vec::new();
    // Roughly every five seconds of ticks.
    let net_log_every = capture_fps.saturating_mul(5).max(1);

    let frame_interval = Duration::from_micros(1_000_000 / capture_fps);
    let mut frame_count = 0u64;
    // Tracks whether the loop is currently in idle (no-client) mode, so we
    // emit a single info log on each idle↔active flip. The IoBridge logs the
    // corresponding event on its side; this log shows the capture loop's view
    // (root grab suspended/resumed).
    // None = nothing logged yet, so the FIRST pass through the loop announces
    // whichever state it finds. Seeded `true` this stayed silent on the most
    // common startup path -- no client yet -- so the daemon logged "entering
    // capture loop" and then went permanently quiet at 0% CPU with no frames.
    // That is correct behaviour (capture is gated on a connected client) but it
    // reads exactly like a hang, and cost real time to tell apart from one.
    let mut was_idle: Option<bool> = None;

    // Optional capture-dump diagnostic: when set, write each captured frame
    // as a PNG to this directory (filename: frame_<count>.png). Useful for
    // visually verifying the server's view of the desktop alongside trace
    // logs.  Disabled when the env var is absent.
    let capture_dump_dir = cfg.capture_dump_dir.clone();
    if let Some(dir) = &capture_dump_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::warn!(?dir, error = %e, "could not create capture-dump dir; PNG dump disabled");
        } else {
            tracing::info!(?dir, "capture-dump enabled — writing frame PNGs");
        }
    }

    // Heartbeat cadence — emit one debug line every Nth iteration so we can
    // tell from logs whether the capture loop is alive, blocked on
    // submit_frame (= IoBridge backpressure), or has exited.
    let heartbeat_every = cfg.heartbeat_every;
    let mut capture_failures = CaptureFailures::default();
    // getrusage costs a syscall; only pay it when the trace line is wanted.
    let cost_trace = tracing::enabled!(
        target: "ghostframe::server::capture",
        tracing::Level::TRACE
    );

    let end = 'capture: loop {
        let loop_iter_start = std::time::Instant::now();
        update_diagnostic_snapshot(&server, &diagnostic_snapshot);
        // Skip the capture scrape entirely when nobody is connected. Without
        // this gate, the root grab copies a full 1920x1080 framebuffer through
        // the X server every 33 ms regardless of demand.
        //
        // `wait_for_client` parks on the connect event itself. The earlier
        // version slept a fixed 500 ms and only re-read the gate on waking,
        // which put up to the whole interval between a client connecting and
        // the first frame being scraped -- for no benefit, since the gate is
        // already refreshed the moment a session's H3 handshake completes.
        if server.connected_session_count() == 0 {
            if was_idle != Some(true) {
                // Tear the damage subscription down with the gate. Draining
                // and discarding instead would leave the X server generating
                // one RAW_RECTANGLES event per damaged rectangle for output
                // nobody reads -- and would need a timer to do the
                // draining, which is the idle poll this loop no longer has.
                backend.disarm_damage();
                if let Some(net) = net.as_mut() {
                    net.reset_stream();
                    // Verdicts for the departed client's frames.
                    server.feedback().drain_into(&mut feedback_buf);
                    feedback_buf.clear();
                }
                tracing::info!(
                    "no client connected; capture loop parked until one arrives \
                     (XDamage disarmed)"
                );
                was_idle = Some(true);
            }
            if let Err(e) = server.wait_for_client().await {
                // The IoBridge event loop is gone, so no client can ever
                // arrive. Previously this loop could only notice a dead
                // server via a failed `submit_frame` -- which it never
                // reaches while the gate is shut -- so it polled a dead
                // server at 2 Hz forever. Both this and the `submit_frame`
                // path end the loop with `ServerGone`, and `run` then
                // returns an error: a non-zero exit, so the unit restarts
                // the daemon.
                tracing::warn!(frames = frame_count, "{e}; capture loop exiting");
                break LoopEnd::ServerGone("wait_for_client");
            }
            // Re-check from the top: the client may already be gone again.
            continue;
        }
        if was_idle != Some(false) {
            backend.arm_damage();
            // `xdamage_armed` is the one place an operator can tell a working
            // damage path from a silently dead one: an unarmed monitor
            // reports no dirty tiles, every frame falls back to full-frame
            // comparison, and the output stays correct while costing more.
            tracing::info!(
                xdamage_armed = backend.damage_armed(),
                "client connected; capture loop resuming"
            );
            was_idle = Some(false);
        }

        // Backpressure: every frame slot may still be in the pipeline. Wait
        // here, before the damage drain, so the wait does not widen the
        // drain-to-grab window. A slot is only ever held by a frame in
        // flight, so this ends when the library finishes one; the warning
        // is for the day a slot leaks and this wait never ends.
        if let Some(pool) = backend.frame_pool() {
            let mut waited = 0u32;
            loop {
                tokio::select! {
                    () = pool.wait_free() => break,
                    // A slot held by something that outlives a dead bridge
                    // would otherwise strand this wait, and the daemon with it.
                    _ = server.closed() => break 'capture LoopEnd::ServerGone("frame slot"),
                    () = tokio::time::sleep(Duration::from_secs(5)) => {
                        waited += 5;
                        tracing::warn!(
                            waited_s = waited,
                            slots = pool.slots(),
                            "capture waiting for a free frame slot; the pipeline is not returning frames"
                        );
                    }
                }
            }
        }

        let capture_start = std::time::Instant::now();
        // Only the ticks whose line is logged (`frame_count` is bumped before it).
        let sample_cpu = cost_trace && (frame_count + 1).is_multiple_of(heartbeat_every);
        let cpu_start = if sample_cpu { thread_cpu_us() } else { 0 };

        let timestamp_us = (frame_count * frame_interval.as_micros() as u64) as u32;
        // The library's verdicts on earlier frames reach the net before it
        // plans this tick.
        if let Some(net) = net.as_mut() {
            server.feedback().drain_into(&mut feedback_buf);
            crate::capture::ingest_feedback(&mut backend, net, feedback_buf.drain(..));
        }
        let consumes = cfg.damage_mode == DamageMode::On;
        // One atomic hint read per tick: off adds no capture clock read.
        backend.set_capture_trace(diagnostics.maybe_capturing());
        let (_damage, grabbed) = match net.as_mut() {
            // The net plans the tick before the grab in both modes, so a
            // failed grab counts as a tick in both; only `on` acts on the plan.
            Some(net) => crate::capture::damage_net_grab(&mut backend, net, timestamp_us, consumes),
            None => crate::capture::damage_then_grab(&mut backend, timestamp_us),
        };
        let submission = match grabbed {
            // `frame.damage` is whatever the backend filled in: `Tiles` only
            // from a planned `on` tick, `Unknown` otherwise.
            Ok(frame) => Some(frame),
            Err(e) => {
                tracing::warn!("X11 capture failed: {e}");
                None
            }
        };

        // No await between `cpu_start` and here, so this is one thread.
        let cpu_us = if sample_cpu {
            thread_cpu_us().saturating_sub(cpu_start)
        } else {
            0
        };
        let tick_stats = backend.take_tick_stats();
        let capture_done = std::time::Instant::now();
        let capture_us = capture_done.duration_since(capture_start).as_micros() as u64;

        if let Some(frame) = submission {
            let frame_w = frame.width;
            let frame_h = frame.height;
            let frame_stride = frame.stride;
            let frame_pixels_len = frame.pixels.len();

            // Optional PNG dump of the captured frame so we can SEE what the
            // daemon is feeding into the encoder pipeline (gated on
            // GHOSTFRAME_CAPTURE_DUMP_DIR).  Runs BEFORE submit so we still
            // get a file even if submit blocks/fails.
            if let Some(dump_dir) = &capture_dump_dir
                && !frame.pixels.is_empty()
            {
                dump_frame_as_png(dump_dir, frame_count, &frame);
            }

            let submit_start = std::time::Instant::now();
            let submit_res = server.submit_frame(frame).await;
            update_diagnostic_snapshot(&server, &diagnostic_snapshot);
            #[allow(
                clippy::disallowed_methods,
                reason = "ghostframe-server is a standalone capture-loop process with its own tokio runtime, never driven by the browserless harness's paused clock -- submit_us is real wall-clock latency telemetry for how long submit_frame() actually took"
            )]
            let submit_us = submit_start.elapsed().as_micros() as u64;
            if let Err(e) = submit_res {
                tracing::warn!(
                    frames = frame_count,
                    "submit_frame returned Err — channel closed, capture loop exiting: {e}"
                );
                break LoopEnd::ServerGone("submit_frame");
            }
            frame_count += 1;
            if let Some(net) = net.as_ref()
                && frame_count.is_multiple_of(net_log_every)
            {
                net.log_counters(cfg.damage_mode, backend.damage_armed());
            }
            if frame_count == 1 {
                tracing::info!("first frame submitted");
            } else if frame_count.is_multiple_of(30) {
                // Bumped from 300 → 30 so e2e runs (~10-20s wall) see at
                // least one line.  Stays infrequent enough not to
                // dominate prod logs.
                tracing::info!(frames = frame_count, "capture running");
            }
            // Per-iter heartbeat — trace level so prod and the default e2e
            // log volume stay quiet (RUST_LOG now defaults to
            // `ghostframe=info`; the e2e harness sets `ghostframe=trace,debug`
            // which still hits trace for ghostframe targets when explicitly
            // debugging).
            // Captures the four timing components separately so we can spot
            // exactly which one stalls when the daemon goes silent.
            if frame_count.is_multiple_of(heartbeat_every) {
                tracing::trace!(
                    target: "ghostframe::server::capture",
                    frames = frame_count,
                    w = frame_w,
                    h = frame_h,
                    stride = frame_stride,
                    pixels_len = frame_pixels_len,
                    capture_us = capture_us,
                    submit_us = submit_us,
                    cpu_us = cpu_us,
                    bytes_copied = tick_stats.bytes_copied,
                    bytes_grabbed = tick_stats.bytes_grabbed,
                    grab_requests = tick_stats.grab_requests,
                    allocs = tick_stats.allocs,
                    "[CAP] iter done"
                );
            }
            capture_failures.record_success();
        } else {
            tracing::trace!(
                target: "ghostframe::server::capture",
                frames = frame_count,
                capture_us = capture_us,
                "[CAP] capture returned None (no submission this iter)"
            );
            // A capture that fails every iteration used to warn 30x/s forever
            // while the process stayed up, so systemd (Restart=on-failure)
            // never got a failure to act on. Exit non-zero instead.
            if capture_failures.record_failure() {
                tracing::error!(
                    consecutive = capture_failures.consecutive,
                    "capture failed on every attempt; exiting so the service manager restarts us"
                );
                return Err(format!(
                    "capture failed {} consecutive times",
                    capture_failures.consecutive
                )
                .into());
            }
        }

        #[allow(
            clippy::disallowed_methods,
            reason = "ghostframe-server paces real screen capture against real wall-clock frame_interval on its own tokio runtime (not the browserless harness's paused one) -- this elapsed time directly controls how long tokio::time::sleep below actually sleeps"
        )]
        let elapsed = loop_iter_start.elapsed();
        if elapsed < frame_interval {
            tokio::time::sleep(frame_interval - elapsed).await;
        }
    };

    let LoopEnd::ServerGone(at) = end;
    // The supervisor publishes the reason a moment after the channels close;
    // a short wait names the cause (a panic message, an error) in the exit.
    let why = tokio::time::timeout(Duration::from_secs(1), server.closed()).await;
    let why = match why {
        Ok(exit) => exit.to_string(),
        Err(_) => "the cause was not published".to_owned(),
    };
    tracing::error!(frames = frame_count, at, %why, "capture loop exited");
    Err(format!(
        "the server event loop ended (seen at {at}): {why}; exiting non-zero so the \
         service manager restarts us"
    )
    .into())
}

/// Refresh the shared snapshot the diagnostics control task serves from.
/// `try_lock` keeps the capture loop from ever waiting on a control request
/// serializing the old snapshot; the next iteration retries.
fn update_diagnostic_snapshot(server: &GhostframeServer, shared: &Mutex<DiagnosticSnapshot>) {
    let snapshot = server.diagnostic_snapshot();
    match shared.try_lock() {
        Ok(mut guard) => *guard = snapshot,
        Err(std::sync::TryLockError::Poisoned(e)) => *e.into_inner() = snapshot,
        Err(std::sync::TryLockError::WouldBlock) => {}
    }
}

/// The tailnet settings `capture` runs with.
fn bridge_config(cfg: &ServerConfig, state_dir: String) -> GhostbridgeConfig {
    GhostbridgeConfig {
        hostname: cfg.ts_hostname.clone(),
        // Nobody is there to answer a sign-in URL, and the URL in the journal
        // would be claimable by whoever can read it: fail instead
        // (`needs_login`).
        non_interactive: true,
        // Always: a node can expire or be removed after start.
        redact_auth_urls: true,
        // Never a key: see `ServerConfig::refuse_auth_key_env`.
        authkey: String::new(),
        state_dir,
        control_url: cfg.ts_control_url.clone(),
        quiet: false,
    }
}

/// Whether `e` is a non-interactive `up` that found the node needing a login.
/// Only a top-level `Ghostbridge` variant counts: no other variant wraps a
/// `GhostbridgeError` as its source, and one that did would need a new arm here.
fn needs_login(e: &ghostframe_lib::BridgeError) -> bool {
    matches!(
        e,
        ghostframe_lib::BridgeError::Ghostbridge(ghostframe_lib::GhostbridgeError::Ffi(
            "gbridge_up",
            rc
        )) if *rc == ghostframe_lib::UP_NEEDS_LOGIN_RC
    )
}

/// Consecutive failed captures tolerated before the daemon exits (about ten
/// seconds at the default 30 fps). Transient failures (a mode switch, a
/// momentary DRM master loss) clear well inside this.
const MAX_CONSECUTIVE_CAPTURE_FAILURES: u32 = 300;

#[derive(Debug, Default)]
struct CaptureFailures {
    consecutive: u32,
}

impl CaptureFailures {
    fn record_success(&mut self) {
        self.consecutive = 0;
    }

    /// Returns true once the failure budget is exhausted.
    fn record_failure(&mut self) -> bool {
        self.consecutive = self.consecutive.saturating_add(1);
        self.consecutive >= MAX_CONSECUTIVE_CAPTURE_FAILURES
    }
}

/// Write a captured BGRA frame to `<dir>/frame_<count>.png`.  Best-effort:
/// logs and continues on any error so a failed dump never disturbs the live
/// capture path.  Gated by `GHOSTFRAME_CAPTURE_DUMP_DIR` env var.
fn dump_frame_as_png(
    dump_dir: &std::path::Path,
    count: u64,
    frame: &ghostframe_lib::FrameSubmission,
) {
    let path = dump_dir.join(format!("frame_{count:05}.png"));
    let w = frame.width;
    let h = frame.height;
    let stride = frame.stride as usize;
    let bgra = &frame.pixels;
    // Allocate tightly-packed RGBA8 (image crate accepts no stride param).
    let row_bytes = (w as usize).saturating_mul(4);
    if stride == 0 || bgra.len() < (h as usize).saturating_mul(stride.max(row_bytes)) {
        tracing::warn!(
            ?path,
            w,
            h,
            stride,
            len = bgra.len(),
            "pixel buffer too small for frame dims; skipping PNG dump"
        );
        return;
    }
    let mut rgba = vec![0u8; (h as usize).saturating_mul(row_bytes)];
    for y in 0..h as usize {
        let src_off = y.saturating_mul(stride);
        let dst_off = y.saturating_mul(row_bytes);
        for x in 0..w as usize {
            let s = src_off + x * 4;
            let d = dst_off + x * 4;
            // Wire format is BGRA; PNG expects RGBA. Swap B↔R and force
            // alpha=255 so the dump renders opaque even when X11's X-channel
            // happens to be zero.
            rgba[d] = bgra[s + 2];
            rgba[d + 1] = bgra[s + 1];
            rgba[d + 2] = bgra[s];
            rgba[d + 3] = 0xff;
        }
    }
    match image::save_buffer(&path, &rgba, w, h, image::ColorType::Rgba8) {
        Ok(()) => {
            tracing::debug!(target: "ghostframe::server::capture", ?path, count, "[CAP-PNG] wrote frame")
        }
        Err(e) => tracing::warn!(?path, error = %e, "failed to write capture PNG"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostframe_lib::GhostbridgeError;

    #[test]
    fn the_x11_wait_is_30_s_by_default_and_the_hidden_flag_is_clamped() {
        assert_eq!(x11_wait(None), Duration::from_secs(30));
        assert_eq!(x11_wait(Some(500)), Duration::from_millis(500));
        assert_eq!(x11_wait(Some(0)), Duration::from_millis(100));
    }

    #[test]
    fn only_an_unsupported_session_is_exit_2_not_a_transient_failure() {
        use std::io::{Error, ErrorKind};
        let code = |k| backend_connect_exit_code(&Error::new(k, "x"));
        assert_eq!(code(ErrorKind::Unsupported), 2);
        // X not up yet, or gone again: the unit may retry.
        assert_eq!(code(ErrorKind::ConnectionRefused), 1);
        assert_eq!(code(ErrorKind::Other), 1);
        assert_eq!(code(ErrorKind::TimedOut), 1);
        // The wait for X to come up follows the same rule, as code.
        assert_eq!(x11_wait_exit_code(), 1);
    }

    #[test]
    fn capture_never_carries_a_key_and_is_always_non_interactive() {
        // Even with a key in the lookup, nothing reaches the bridge config.
        let cfg = ServerConfig::from_lookup(
            |k| (k == "TS_AUTHKEY").then(|| "tskey-x".to_string()),
            Some("h".into()),
        );
        let c = bridge_config(&cfg, "/s".into());
        assert_eq!(c.authkey, "");
        assert!(c.redact_auth_urls && c.non_interactive);
        assert!(!c.quiet);
    }

    #[test]
    fn only_a_needs_login_up_failure_maps_to_the_login_message() {
        let up = |rc| ghostframe_lib::BridgeError::from(GhostbridgeError::Ffi("gbridge_up", rc));
        assert!(needs_login(&up(-7)));
        assert!(!needs_login(&up(-2)), "an ordinary up failure");
        let other = ghostframe_lib::BridgeError::from(GhostbridgeError::Ffi("gbridge_new", -7));
        assert!(!needs_login(&other));
        assert!(
            !needs_login(&ghostframe_lib::BridgeError::NoTailnetIp),
            "only a ghostbridge error can need a login"
        );
    }

    #[test]
    fn capture_failures_trip_after_budget_and_reset_on_success() {
        let mut f = CaptureFailures::default();
        for _ in 0..MAX_CONSECUTIVE_CAPTURE_FAILURES - 1 {
            assert!(!f.record_failure());
        }
        // A success in the middle of a streak restarts the count.
        f.record_success();
        for _ in 0..MAX_CONSECUTIVE_CAPTURE_FAILURES - 1 {
            assert!(!f.record_failure());
        }
        assert!(f.record_failure(), "budget exhausted must trip");
    }
}
