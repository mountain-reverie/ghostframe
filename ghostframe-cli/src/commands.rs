// SPDX-License-Identifier: MIT OR Apache-2.0
//! `login`, `logout`, and `connect` — the CLI's actual behaviour.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ghostframe_client_native::{Client, ClientEvent, Config, DumpConfig, GpuOptions};
use ghostframe_tsnet::{GhostbridgeConfig, GhostbridgeHandle};

use crate::chord::{Chord, ChordAction};
use crate::cli::parse_prefix;
use crate::geometry::{map_pointer, Placement};
use crate::window::{self, Backend, WindowEvent};

/// Errors surfaced by the CLI's subcommands.
///
/// Every variant's `Display` is written for a terminal, not a log: `main`
/// prints it verbatim (`ghostframe: {e}`) and exits non-zero, with no
/// backtrace.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("tailnet: {0}")]
    Bridge(#[from] ghostframe_tsnet::GhostbridgeError),
    #[error("client: {0}")]
    Client(#[from] ghostframe_client_native::ClientError),
    #[error("window: {0}")]
    Window(#[from] crate::window::WindowError),
    #[error("{0}")]
    Message(String),
}

/// `$XDG_STATE_HOME/ghostframe/tsnet`, falling back to
/// `$HOME/.local/state/ghostframe/tsnet`.
pub fn state_dir() -> Result<PathBuf, CommandError> {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("ghostframe").join("tsnet"));
        }
    }
    let home = std::env::var("HOME")
        .map_err(|_| CommandError::Message("neither XDG_STATE_HOME nor HOME is set".to_string()))?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("ghostframe")
        .join("tsnet"))
}

/// The environment variable that stops this client advertising H.264.
pub const NO_H264_ENV: &str = "GHOSTFRAME_NO_H264";

/// Whether to advertise H.264, given `GHOSTFRAME_NO_H264`'s value. `1` or
/// `true` withholds it, which makes the server's classifier stay on the tile
/// codecs (`h264_unsupported` comes before every rule that would force H.264).
/// Anything else, including unset, leaves the decision to the hardware probe.
///
/// For a link too slow for full-frame keyframes: each is ~340 KB at 1080p,
/// and on the Pinebook's Wi-Fi every frame queued behind one arrived ~400 ms
/// late -- a keystroke echo included.
pub fn h264_allowed(no_h264: Option<&str>) -> bool {
    !matches!(no_h264, Some("1" | "true"))
}

/// A sensible default node name: `ghostframe-<machine hostname>`, or a
/// fixed fallback if the machine's hostname can't be determined.
fn default_hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| format!("ghostframe-{s}"))
        .unwrap_or_else(|| "ghostframe-client".to_string())
}

fn print_ips(bridge: &GhostbridgeHandle) -> Result<(), CommandError> {
    let ips = bridge.get_ips()?;
    println!("tailnet IPs:");
    for ip in ips {
        println!("  {ip}");
    }
    Ok(())
}

pub fn login(
    authkey: Option<String>,
    login_server: Option<String>,
    hostname: Option<String>,
) -> Result<(), CommandError> {
    let dir = state_dir()?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| CommandError::Message(format!("creating state dir {}: {e}", dir.display())))?;

    let config = GhostbridgeConfig {
        hostname: hostname.unwrap_or_else(default_hostname),
        authkey: authkey.clone().unwrap_or_default(),
        state_dir: dir.to_string_lossy().into_owned(),
        control_url: login_server.unwrap_or_default(),
        quiet: false,
        non_interactive: false,
        redact_auth_urls: false,
    };

    let bridge = GhostbridgeHandle::connect(&config)?;

    if authkey.is_some() {
        bridge.up()?;
        println!("logged in.");
    } else {
        match bridge.login_url()? {
            Some(url) => {
                println!(
                    "To authorise this node, open:\n\n    {url}\n\nWaiting for authorisation..."
                );
                bridge.up()?;
                println!("authorised.");
            }
            None => {
                // `login_url` blocks until the node either gets a URL or
                // reaches Running -- `None` means the latter already
                // happened, so there is nothing to wait for.
                println!("already authorised.");
                print_ips(&bridge)?;
                return Ok(());
            }
        }
    }

    print_ips(&bridge)?;
    Ok(())
}

pub fn logout() -> Result<(), CommandError> {
    let dir = state_dir()?;
    if !dir.join("tailscaled.state").exists() {
        println!("not logged in; nothing to do.");
        return Ok(());
    }

    let config = GhostbridgeConfig {
        hostname: default_hostname(),
        authkey: String::new(),
        state_dir: dir.to_string_lossy().into_owned(),
        control_url: String::new(),
        quiet: false,
        non_interactive: false,
        redact_auth_urls: false,
    };
    let bridge = GhostbridgeHandle::connect(&config)?;

    // logout() BEFORE removing state: it needs the credentials in the
    // state dir to tell the control plane this node is leaving. Deleting
    // state first would strand the node in the tailnet's device list with
    // no way to reach it. And if logout() itself fails, leave the state
    // dir alone -- silently deleting it after a failed logout is the worst
    // outcome, since it discards the user's only means to retry.
    bridge.logout()?;

    std::fs::remove_dir_all(&dir)
        .map_err(|e| CommandError::Message(format!("removing state dir {}: {e}", dir.display())))?;
    println!("logged out.");
    Ok(())
}

/// One input event ready to forward to the remote, already decoded from a
/// `WindowEvent` and (for pointer events) mapped through the current
/// `Placement`. Kept as plain data, rather than calling `client.push_*`
/// directly, so [`route_window_event`] stays pure and testable without a
/// `Client`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputToSend {
    Key {
        keysym: u32,
        down: bool,
    },
    PointerMotion {
        x: i16,
        y: i16,
    },
    PointerButton {
        x: i16,
        y: i16,
        button: u8,
        down: bool,
    },
    Wheel {
        dx: i16,
        dy: i16,
    },
}

/// What the loop should do with one window event. Pure, so the routing is
/// testable without a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Forward(InputToSend),
    Quit,
    Minimize,
    Recompute,
    /// Release on the remote every key [`HeldKeys`] still has down.
    ReleaseHeld,
    /// Ask the client to republish the whole frame.
    Redraw,
    None,
}

/// The keys forwarded to the remote as pressed and not yet released.
///
/// A key held when the window loses focus is released in another window, so
/// its release never reaches this one and the remote keeps it down -- the
/// stuck-Ctrl bug. The loop feeds every forwarded key event through
/// [`HeldKeys::track`] and, on [`LoopAction::ReleaseHeld`], sends a release
/// for each key [`HeldKeys::release_all`] returns.
#[derive(Debug, Default)]
pub struct HeldKeys {
    // Ordered so the releases go out in a deterministic order.
    down: std::collections::BTreeSet<u32>,
}

impl HeldKeys {
    /// Record one key event as forwarded. A repeated press (autorepeat) is
    /// still one held key.
    pub fn track(&mut self, keysym: u32, down: bool) {
        if down {
            self.down.insert(keysym);
        } else {
            self.down.remove(&keysym);
        }
    }

    /// Every key still down, each once, leaving none held.
    pub fn release_all(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.down).into_iter().collect()
    }
}

/// Decide what a single backend [`WindowEvent`] means for the loop.
///
/// `chord` owns all modifier/prefix bookkeeping -- this function does not
/// re-check modifiers itself, it just dispatches on what `chord.on_key`
/// decides. `placement` maps pointer window-coordinates to remote
/// framebuffer coordinates; `map_pointer`'s clamping guarantee is what
/// keeps pointer events in the black surround well-defined.
pub fn route_window_event(
    ev: &WindowEvent,
    chord: &mut Chord,
    placement: &Placement,
) -> LoopAction {
    match *ev {
        WindowEvent::Key { keysym, down } => match chord.on_key(keysym, down) {
            ChordAction::Forward => LoopAction::Forward(InputToSend::Key { keysym, down }),
            ChordAction::Quit => LoopAction::Quit,
            ChordAction::Minimize => LoopAction::Minimize,
        },
        WindowEvent::PointerMotion { x, y } => {
            let (rx, ry) = map_pointer(placement, x, y);
            LoopAction::Forward(InputToSend::PointerMotion { x: rx, y: ry })
        }
        WindowEvent::PointerButton { x, y, button, down } => {
            let (rx, ry) = map_pointer(placement, x, y);
            LoopAction::Forward(InputToSend::PointerButton {
                x: rx,
                y: ry,
                button,
                down,
            })
        }
        WindowEvent::Wheel { dx, dy } => LoopAction::Forward(InputToSend::Wheel { dx, dy }),
        // The new output size lives in the event, but the loop already has
        // it (it owns `out_w`/`out_h`) by the time it calls this function --
        // returning `Recompute` just tells it to rebuild the `Placement`.
        WindowEvent::Resized { .. } => LoopAction::Recompute,
        WindowEvent::CloseRequested => LoopAction::Quit,
        WindowEvent::Exposed => LoopAction::Redraw,
        WindowEvent::FocusLost => {
            chord.reset();
            LoopAction::ReleaseHeld
        }
    }
}

/// Everything `connect` needs beyond the host, grouped so the signature does
/// not grow a tail of booleans.
#[derive(Debug, Default)]
pub struct ConnectOptions {
    /// Skip opening a window. See `Command::Connect`'s `--headless`.
    pub headless: bool,
    /// Write every frame here as binary PPM.
    pub dump_dir: Option<std::path::PathBuf>,
    /// Stop this long after the session is established.
    pub duration: Option<Duration>,
}

/// `base` with the dump settings of `--dump-dir` laid over it: every frame, not
/// a sample, because the point of a dump directory is a complete record to step
/// through afterwards. Creates the directory. `None` leaves `base` as it is.
fn gpu_options(
    mut base: GpuOptions,
    dump_dir: Option<&std::path::Path>,
) -> Result<GpuOptions, CommandError> {
    let Some(dir) = dump_dir else {
        return Ok(base);
    };
    std::fs::create_dir_all(dir)
        .map_err(|e| CommandError::Message(format!("creating {}: {e}", dir.display())))?;
    base.dump = DumpConfig {
        frame_prefix: Some(dir.join("frame").to_string_lossy().into_owned()),
        export_prefix: Some(dir.join("export").to_string_lossy().into_owned()),
        every: 0,
        count: u64::MAX,
    };
    tracing::info!(dir = %dir.display(), "dumping every frame");
    Ok(base)
}

pub fn connect(
    host: String,
    port: u16,
    chord_prefix: String,
    opts: ConnectOptions,
) -> Result<(), CommandError> {
    // Argument validation before any I/O or state check: a typo'd
    // --chord-prefix should fail the same way whether or not the caller
    // happens to be logged in.
    let prefix = parse_prefix(&chord_prefix).map_err(CommandError::Message)?;
    let mut chord = Chord::new(prefix);

    let dir = state_dir()?;
    if !dir.join("tailscaled.state").exists() {
        return Err(CommandError::Message(
            "not logged in: run 'ghostframe login' first".to_string(),
        ));
    }

    // GPU knobs: the environment's diagnostic variables, with `--dump-dir`
    // laid over the dump settings. Handed to the client as data; nothing here
    // writes the process environment.
    let gpu = gpu_options(GpuOptions::from_env(), opts.dump_dir.as_deref())?;

    // Open the window BEFORE constructing the `Client`, even though "connect,
    // then show a window" reads as the natural order. `Config::preferred_modifiers`
    // has to reach `Client::new`/`connect` so the render thread's export ring
    // allocates dmabufs the compositor can actually import (see
    // `Backend::preferred_dmabuf_modifiers`); the only place that list comes
    // from is a backend that is already open.
    //
    // Headless has no backend to ask, so it names LINEAR explicitly rather
    // than passing an empty list. Empty means "library picks", which would let
    // the export come back in whatever the driver prefers -- on Mali that is
    // AFBC, which nothing but that GPU can read and which `map_read` then
    // refuses, silently costing the export dump this mode exists to produce.
    let mut backend = if opts.headless {
        None
    } else {
        Some(window::open("ghostframe")?)
    };
    let preferred_modifiers = match backend.as_ref() {
        Some(b) => b.preferred_dmabuf_modifiers(),
        None => vec![0 /* DRM_FORMAT_MOD_LINEAR */],
    };

    // Independent of `backend`: a separate, short-lived probe connection
    // (see `display_probe`'s module doc for why). `None` just means no
    // `DisplayInfo` is sent -- the server falls back to whatever it did
    // before display negotiation existed, so a probe failure is never
    // fatal to `connect`.
    let display = crate::display_probe::probe();

    let supports_h264 = h264_allowed(std::env::var(NO_H264_ENV).ok().as_deref());
    if !supports_h264 {
        tracing::info!("{NO_H264_ENV} set: not advertising H.264; the server will use tile codecs");
    }

    let config = Config {
        hostname: default_hostname(),
        authkey: String::new(),
        state_dir: dir,
        supports_h264,
        indices_raw: false,
        n_export_buffers: 3,
        preferred_modifiers,
        debug_map_frames: false,
        display,
        // The control URL is tsnet's to resolve (`TS_CONTROL_URL`, else the
        // public control plane) until login settings are persisted.
        control_url: None,
        gpu,
    };

    let mut client = Client::new(config)?;
    client.connect(&host, port)?;
    println!("connected to {host}:{port}.");

    // The duration is measured from here -- the session being established --
    // rather than from process start, so it times the session and not however
    // long the tailnet took to come up.
    let deadline = opts.duration.map(|d| Instant::now() + d);
    install_quit_signals();
    let mut should_quit = move || {
        QUIT_SIGNALLED.load(std::sync::atomic::Ordering::Relaxed)
            || match deadline {
                Some(at) => Instant::now() >= at,
                None => false,
            }
    };

    let result = match backend.as_mut() {
        Some(backend) => run_window_loop(
            &mut client,
            backend.as_mut(),
            &mut chord,
            &mut |_| {},
            &mut should_quit,
        ),
        None => run_headless_loop(&mut client, &mut should_quit),
    };

    // Always tear the session down, even if the loop errored -- best-effort,
    // since we don't want a teardown failure to hide the loop's own error
    // (which is almost always the more useful one to report).
    if let Err(e) = client.disconnect() {
        tracing::warn!("disconnect after window loop: {e}");
    }

    result
}

static QUIT_SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_quit_signal(_: libc::c_int) {
    QUIT_SIGNALLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Make SIGINT/SIGTERM end the session through the normal path, so the
/// client sends its CONNECTION_CLOSE. No `SA_RESTART`, so `poll` returns
/// at once; `SA_RESETHAND` makes a second signal kill the process.
fn install_quit_signals() {
    // SAFETY: the handler only stores to an atomic (async-signal-safe); the
    // sigaction struct is zero-initialised and fully set before the call.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_quit_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESETHAND;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// How long one `poll(2)` call waits for either fd before looping again.
/// Long enough to avoid spinning, short enough that the loop still notices
/// a `Ctrl-C`-adjacent shutdown promptly.
const POLL_TIMEOUT_MS: i32 = 100;

/// Drive a session with no display server: drain events, cycle export buffers,
/// stop when `should_quit` says so.
///
/// Everything upstream of the window is unchanged -- tiles are decoded,
/// composited and exported as dmabufs exactly as they would be with a window
/// open -- so a frame dumped from here is the image a window would have shown.
/// That is the whole point: it separates "the client renders the wrong thing"
/// from "the display server shows the wrong thing", which look identical from
/// in front of a screen.
///
/// Frames are acquired and released immediately. Nothing is reading them, so
/// there is no idle-notify equivalent to wait for, and holding them would stall
/// the export ring after three frames.
fn run_headless_loop(
    client: &mut Client,
    should_quit: &mut dyn FnMut() -> bool,
) -> Result<(), CommandError> {
    let client_fd = client.event_fd();
    let mut frames: u64 = 0;

    loop {
        if should_quit() {
            tracing::info!(frames, "headless run finished");
            return Ok(());
        }

        let mut fds = [libc::pollfd {
            fd: client_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: `fds` points to one valid, initialised `pollfd` for the
        // duration of the call; `poll` only writes its `revents`.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CommandError::Message(format!("poll: {err}")));
        }

        while let Some(ev) = client.next_event() {
            match ev {
                ClientEvent::FrameReady { .. } => {
                    if let Some(frame) = client.acquire_frame() {
                        client.release_frame(frame.frame_id);
                        frames += 1;
                    }
                }
                ClientEvent::Disconnected { reason, expected } => {
                    tracing::info!(frames, %reason, expected, "headless run disconnected");
                    return Ok(());
                }
                ClientEvent::Error { message } => {
                    return Err(CommandError::Message(message));
                }
                _ => {}
            }
        }
    }
}

/// Log a forwarded input event, for measuring input-to-photon latency against
/// the renderer's access-unit lines and the backend's `present complete`.
/// Pointer motion is trace-level: it arrives at the pointer's sample rate.
fn log_input_forwarded(input: InputToSend) -> InputToSend {
    match &input {
        InputToSend::Key { keysym, down } => {
            tracing::debug!(keysym, down, "input forwarded: key")
        }
        InputToSend::PointerButton { button, down, .. } => {
            tracing::debug!(button, down, "input forwarded: button")
        }
        InputToSend::Wheel { dx, dy } => tracing::debug!(dx, dy, "input forwarded: wheel"),
        InputToSend::PointerMotion { x, y } => {
            tracing::trace!(x, y, "input forwarded: motion")
        }
    }
    input
}

/// Drive the render/event loop until the user quits, the window is closed,
/// `should_quit` says to stop, or the connection drops. See the
/// module-level pseudocode in the M2 plan for the shape this mirrors.
///
/// `pub`, and parameterised by `on_frame_presented`/`should_quit`, so a test
/// can drive it directly against an already-connected `Client` and an
/// already-open `Backend` -- built the same way `connect` builds them, just
/// without `connect`'s login checks or its own tsnet node -- rather than
/// spawning the CLI binary as a subprocess. That matters here because a
/// second `tsnet.Server` per process is known not to converge a working
/// peer datapath (see `ghostframe-e2e/tests/native_client.rs`'s module
/// doc); a test wants to reuse a harness's existing node instead, which
/// only the library path allows. `connect` itself calls this with no-op
/// hooks (`&mut |_| {}`, `&mut || false`): production never quits early and
/// has no use for a frame counter.
///
/// `on_frame_presented` is called with the running count immediately after
/// each successful `backend.present`, which is the one place this loop
/// knows a frame genuinely reached the display server -- a test asserting
/// "a frame was presented" should assert on this, not merely on the
/// process/loop staying alive (that would pass even with a black window).
/// `should_quit` is polled once per iteration, before blocking in `poll`;
/// returning `true` ends the loop the same way `ChordAction::Quit` or
/// `WindowEvent::CloseRequested` would (`Ok(())`), without needing genuine
/// synthetic input -- which a headless Weston has no protocol to deliver in
/// this build (no `virtual-keyboard-unstable-v1` / `wlr-virtual-pointer`,
/// and the headless backend has no real input devices for a compositor-side
/// injection either). The prefix-chord -> quit *routing* itself is already
/// covered without a display, by `ghostframe-cli/tests/event_loop.rs`'s
/// `a_completed_quit_chord_yields_quit` and `close_requested_yields_quit`.
pub fn run_window_loop(
    client: &mut Client,
    backend: &mut dyn Backend,
    chord: &mut Chord,
    on_frame_presented: &mut dyn FnMut(u64),
    should_quit: &mut dyn FnMut() -> bool,
) -> Result<(), CommandError> {
    // The remote's screen size, learned from `ClientEvent::Resized`; `None`
    // until then, since there is nothing sensible to present or map pointer
    // coordinates against before it arrives (guarding here, rather than
    // defaulting to a made-up size, is what keeps the first frames from
    // landing at the wrong offset).
    let mut remote_size: Option<(u32, u32)> = None;
    let (mut out_w, mut out_h) = backend.output_size();
    // A degenerate 0x0 image placement until `remote_size` is known. Every
    // `map_pointer` call against it clamps to (0, 0) -- harmless, since
    // nothing has been presented yet either.
    let mut placement = Placement::centre(0, 0, out_w, out_h);

    // Frames presented but not yet reported idle by the backend, with when
    // they were presented. Only populated when the backend defers release.
    //
    // The watchdog below matters more than it looks: the export ring has three
    // buffers, so a backend that loses one idle report freezes the window after
    // exactly three frames with no error anywhere. Rather than trust the
    // contract, a frame held too long is released anyway and the lapse logged.
    let mut in_flight_frames: std::collections::HashMap<u32, Instant> =
        std::collections::HashMap::new();
    // Generous: it bounds a bug, it does not pace anything. Too short and it
    // reintroduces the very race the deferral exists to remove.
    const IDLE_WATCHDOG: Duration = Duration::from_millis(500);

    let client_fd = client.event_fd();
    let backend_fd = backend.event_fd();

    let mut frames_presented: u64 = 0;
    let mut held = HeldKeys::default();

    loop {
        if should_quit() {
            return Ok(());
        }

        let mut fds = [
            libc::pollfd {
                fd: client_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: backend_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to two valid, initialised `pollfd` entries
        // for the duration of the call; `poll` only ever writes their
        // `revents` fields.
        let rc =
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(CommandError::Message(format!("poll: {err}")));
        }
        // A `0` or spurious wakeup just means neither fd had anything; the
        // drains below are no-ops in that case and the loop goes round again.

        while let Some(ev) = client.next_event() {
            match ev {
                ClientEvent::Connected => {
                    tracing::info!(out_w, out_h, "session ready; requesting display mode");
                    // The backends report only *changes* of size as
                    // `WindowEvent::Resized`, never the size the window
                    // opened at, so a window that is never resized would
                    // otherwise leave the remote at whatever mode it had.
                    client.request_display_mode(
                        u16::try_from(out_w).unwrap_or(u16::MAX),
                        u16::try_from(out_h).unwrap_or(u16::MAX),
                    );
                }
                ClientEvent::Resized { width, height } => {
                    remote_size = Some((width, height));
                    placement = Placement::centre(width, height, out_w, out_h);
                }
                ClientEvent::FrameReady { .. } => {
                    if let Some(frame) = client.acquire_frame() {
                        // Release on EVERY path out of this block, success
                        // or failure: the export ring has only 3 buffers,
                        // and a leaked one stalls publishing after exactly
                        // 3 frames with no error anywhere -- the window
                        // just freezes.
                        let presented = remote_size.is_some();
                        let present_result = if presented {
                            backend.present(&frame, &placement)
                        } else {
                            Ok(())
                        };
                        // Releasing here is only correct when the backend hands
                        // the buffer back as `present` returns. X11 does not:
                        // the server keeps reading the pixmap after the request
                        // is queued, so recycling now lets the next publish blit
                        // into a buffer still on screen -- a flickering,
                        // partially-updated image. Those backends report the
                        // frame through `take_idle_frames` instead, drained
                        // below.
                        if !presented || !backend.defers_buffer_release() {
                            client.release_frame(frame.frame_id);
                        } else {
                            in_flight_frames.insert(frame.frame_id, Instant::now());
                        }
                        present_result
                            .map_err(|e| CommandError::Message(format!("presenting frame: {e}")))?;
                        if presented {
                            frames_presented += 1;
                            on_frame_presented(frames_presented);
                        }
                    }
                }
                ClientEvent::Disconnected { reason, expected } => {
                    if expected {
                        // Exit 0: being displaced by another client is an
                        // expected outcome, not a failure. A non-zero code
                        // would make an ordinary hand-off look like a crash
                        // to any supervisor or script wrapping this binary.
                        tracing::info!(%reason, "session ended by the server");
                        println!("ghostframe: disconnected — {reason}");
                        return Ok(());
                    }
                    // A genuine transport failure (idle timeout, reset, TLS
                    // failure, ...) is not an ordinary hand-off and must
                    // not report success.
                    return Err(CommandError::Message(format!("disconnected: {reason}")));
                }
                ClientEvent::Error { message } => {
                    return Err(CommandError::Message(message));
                }
            }
        }

        // Hand back every buffer the display server has finished with, plus any

        // the backend never reported (see IDLE_WATCHDOG).

        if backend.defers_buffer_release() {
            for frame_id in backend.take_idle_frames() {
                if in_flight_frames.remove(&frame_id).is_some() {
                    client.release_frame(frame_id);
                }
            }

            let now = Instant::now();

            let overdue: Vec<u32> = in_flight_frames
                .iter()
                .filter(|(_, at)| now.saturating_duration_since(**at) > IDLE_WATCHDOG)
                .map(|(id, _)| *id)
                .collect();

            for frame_id in overdue {
                in_flight_frames.remove(&frame_id);

                tracing::warn!(
                    frame_id,
                    "no PresentIdleNotify within the watchdog; releasing anyway -- the window would otherwise freeze after three frames"
                );

                client.release_frame(frame_id);
            }
        }

        for ev in backend.poll_events()? {
            if let WindowEvent::Resized { width, height } = ev {
                out_w = width;
                out_h = height;
                // Deliberately un-debounced here: the server already
                // debounces DisplayMode requests (250 ms -- see
                // `io_bridge.rs`), and debouncing again on this side would
                // make the effective delay the sum of both. Send on every
                // resize and let the server collapse them.
                client.request_display_mode(
                    u16::try_from(width).unwrap_or(u16::MAX),
                    u16::try_from(height).unwrap_or(u16::MAX),
                );
            }
            match route_window_event(&ev, chord, &placement) {
                LoopAction::Forward(input) => match log_input_forwarded(input) {
                    InputToSend::Key { keysym, down } => {
                        held.track(keysym, down);
                        client.push_key(keysym, down)
                    }
                    InputToSend::PointerMotion { x, y } => client.push_pointer_motion(x, y),
                    InputToSend::PointerButton { x, y, button, down } => {
                        client.push_pointer_button(x, y, button, down)
                    }
                    InputToSend::Wheel { dx, dy } => client.push_wheel(dx, dy),
                },
                LoopAction::Quit => return Ok(()),
                LoopAction::Minimize => backend.minimize()?,
                LoopAction::Recompute => {
                    if let Some((rw, rh)) = remote_size {
                        placement = Placement::centre(rw, rh, out_w, out_h);
                    }
                }
                LoopAction::ReleaseHeld => {
                    for keysym in held.release_all() {
                        client.push_key(keysym, false);
                    }
                }
                LoopAction::Redraw => client.request_redraw(),
                LoopAction::None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{gpu_options, h264_allowed, GpuOptions};

    /// `--dump-dir` reaches the client as data, and the process environment is
    /// left alone (it used to be written with `set_var`, racing every thread
    /// the Go runtime had already started).
    #[test]
    fn dump_dir_sets_gpu_options_not_env() {
        const VARS: [&str; 3] = [
            "GHOSTFRAME_CLIENT_DUMP_FRAME",
            "GHOSTFRAME_CLIENT_DUMP_EXPORT",
            "GHOSTFRAME_CLIENT_DUMP_COUNT",
        ];
        let before: Vec<_> = VARS.iter().map(std::env::var_os).collect();
        let tmp = std::env::temp_dir().join(format!(
            "gf-cli-dump-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let dir = tmp.join("dumps");
        // The base carries a (different) environment-chosen dump, which the
        // flag must replace, along with another knob it must leave alone.
        let base = GpuOptions::from_lookup(|k| match k {
            "GHOSTFRAME_CLIENT_DUMP_FRAME" => Some("/elsewhere/frame".into()),
            "GHOSTFRAME_BLOCKING_PUBLISH" => Some("1".into()),
            _ => None,
        });
        let got = gpu_options(base, Some(&dir)).expect("options");
        assert_eq!(
            got.dump.frame_prefix.as_deref(),
            Some(dir.join("frame").to_str().unwrap())
        );
        assert_eq!(
            got.dump.export_prefix.as_deref(),
            Some(dir.join("export").to_str().unwrap())
        );
        assert_eq!((got.dump.every, got.dump.count), (0, u64::MAX));
        assert!(got.publish.blocking, "other knobs survive");
        assert!(dir.is_dir(), "the dump directory is created");
        let _ = std::fs::remove_dir_all(&tmp);
        let after: Vec<_> = VARS.iter().map(std::env::var_os).collect();
        assert_eq!(before, after, "the environment is untouched");
    }

    #[test]
    fn no_dump_dir_leaves_the_options_alone() {
        let base = GpuOptions::from_lookup(|k| {
            (k == "GHOSTFRAME_CLIENT_DUMP_FRAME").then(|| "/x/frame".to_string())
        });
        let got = gpu_options(base.clone(), None).expect("options");
        assert_eq!(got, base);
    }

    #[test]
    fn no_h264_withholds_h264_only_when_asked() {
        assert!(h264_allowed(None), "unset: the probe decides");
        assert!(!h264_allowed(Some("1")));
        assert!(!h264_allowed(Some("true")));
        for v in ["", "0", "false", "yes"] {
            assert!(h264_allowed(Some(v)), "{v:?} must not disable H.264");
        }
    }
}
