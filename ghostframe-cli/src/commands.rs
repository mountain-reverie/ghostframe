// SPDX-License-Identifier: MIT OR Apache-2.0
//! `login`, `logout`, and `connect` — the CLI's actual behaviour.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ghostframe_client_native::{
    Client, ClientEvent, Config, DumpConfig, GpuOptions, NativeDiagnosticsSnapshot, PublishedFrame,
};
use ghostframe_diagnostics::Diagnostics;
use ghostframe_tsnet::{GhostbridgeConfig, GhostbridgeHandle};

use crate::chord::{Chord, ChordAction};
use crate::cli::parse_prefix;
use crate::geometry::{Placement, map_pointer};
use crate::input_script::{Action, ScriptEvent, ScriptPlayer, Step, has_snapshot};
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
    Window(#[from] window::WindowError),
    #[error("{0}")]
    Message(String),
}

/// `$XDG_STATE_HOME/ghostframe/tsnet`, falling back to
/// `$HOME/.local/state/ghostframe/tsnet`.
pub fn state_dir() -> Result<PathBuf, CommandError> {
    state_dir_from(|k| std::env::var(k).ok())
}

/// [`state_dir`] over a lookup, so a test needs no environment. The XDG base
/// directory specification says a relative `XDG_STATE_HOME` must be ignored (it
/// would put the node's keys under whatever directory the shell happens to be
/// in), so it falls through to `HOME`; a relative `HOME` has nothing to fall
/// back to and is an error.
fn state_dir_from(get: impl Fn(&str) -> Option<String>) -> Result<PathBuf, CommandError> {
    if let Some(xdg) = get("XDG_STATE_HOME")
        && std::path::Path::new(&xdg).is_absolute()
    {
        return Ok(PathBuf::from(xdg).join("ghostframe").join("tsnet"));
    }
    let home = get("HOME").ok_or_else(|| {
        CommandError::Message("neither XDG_STATE_HOME nor HOME is set".to_string())
    })?;
    if !std::path::Path::new(&home).is_absolute() {
        return Err(CommandError::Message(format!(
            "HOME is {home:?}, not an absolute path, and XDG_STATE_HOME is not an absolute path \
             either: cannot place the state directory"
        )));
    }
    Ok(PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("ghostframe")
        .join("tsnet"))
}

/// What `login` was given, kept next to the node's keys so `connect` and
/// `logout` use the same control server and host name. tsnet re-applies both
/// on every start, so a `connect` that did not know them would rename the node
/// and point it at the default control plane.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoginSettings {
    /// What `login` registered with: `--login-server`, else `TS_CONTROL_URL`;
    /// `None` is tsnet's default (the public control plane).
    pub control_url: Option<String>,
    /// The node name `login` registered.
    pub hostname: Option<String>,
}

/// The settings file's name inside the state directory.
const LOGIN_SETTINGS_FILE: &str = "ghostframe-login.json";

impl LoginSettings {
    /// Write to `dir` (mode 0600), through a temporary file and a rename so a
    /// crash leaves the old file or the new one, never half of one.
    pub fn write(&self, dir: &std::path::Path) -> Result<(), CommandError> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let msg = |what: &str, e: std::io::Error| {
            CommandError::Message(format!("{what} {}: {e}", dir.display()))
        };
        let json = serde_json::json!({
            "control_url": self.control_url,
            "hostname": self.hostname,
        });
        let tmp = dir.join(format!("{LOGIN_SETTINGS_FILE}.tmp"));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| msg("writing the login settings in", e))?;
        f.write_all(json.to_string().as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| msg("writing the login settings in", e))?;
        std::fs::rename(&tmp, dir.join(LOGIN_SETTINGS_FILE))
            .map_err(|e| msg("saving the login settings in", e))?;
        // The rename itself must survive a crash, or `connect` falls back to
        // the defaults it exists to avoid.
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| msg("saving the login settings in", e))
    }

    /// `Ok(None)` when there is no file (a state directory from before the file
    /// existed); an error when there is one that cannot be read.
    pub fn read(dir: &std::path::Path) -> Result<Option<Self>, CommandError> {
        let path = dir.join(LOGIN_SETTINGS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(CommandError::Message(format!("{}: {e}", path.display())));
            }
        };
        let bad = |why: &str| {
            CommandError::Message(format!(
                "{} is not valid ({why}); run 'ghostframe login' again",
                path.display()
            ))
        };
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| bad(&e.to_string()))?;
        if !v.is_object() {
            return Err(bad("not a JSON object"));
        }
        let field = |name: &str| -> Result<Option<String>, CommandError> {
            match v.get(name) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(s)) if s.is_empty() => Ok(None),
                Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(bad(&format!("{name} is not a string"))),
            }
        };
        Ok(Some(Self {
            control_url: field("control_url")?,
            hostname: field("hostname")?,
        }))
    }

    /// The settings of the node in `dir`, or the defaults with a note when it
    /// was logged in before this file existed.
    fn read_or_default(dir: &std::path::Path) -> Result<Self, CommandError> {
        match Self::read(dir)? {
            Some(s) => Ok(s),
            None => {
                tracing::info!(
                    "no login settings saved in {}; using the default node name and control server",
                    dir.display()
                );
                Ok(Self::default())
            }
        }
    }
}

/// Make sure `dir` is a private directory (creating it when `create`) and take
/// the state lock, which the caller holds for as long as it uses the node. Two
/// processes on one state directory would be two tsnet nodes sharing keys.
fn open_state_dir(
    dir: &std::path::Path,
    create: bool,
) -> Result<ghostframe_tsnet::state_dir::StateLock, CommandError> {
    if !create && !dir.exists() {
        // Validate only: a directory that is missing is "not logged in", and
        // must not be created here.
        return Err(CommandError::Message(
            "not logged in: run 'ghostframe login' first".to_string(),
        ));
    }
    ghostframe_tsnet::state_dir::ensure_private_dir(dir).map_err(CommandError::Message)?;
    ghostframe_tsnet::state_dir::StateLock::acquire(dir).map_err(|e| match e {
        ghostframe_tsnet::state_dir::LockError::Busy { path } => CommandError::Message(format!(
            "another ghostframe login, connect or logout is using {} (lock: {}; \
             `fuser {}` shows the holder)",
            dir.display(),
            path.display(),
            path.display()
        )),
        e => CommandError::Message(e.to_string()),
    })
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

/// The control server `login` registers with and saves: `--login-server`,
/// else `TS_CONTROL_URL`, else none (tsnet's public default). An empty value
/// is none. Folding the environment in here is what makes the saved file the
/// single source of truth: a `login` run with only `TS_CONTROL_URL` set used
/// to save no URL, and a later `connect` (or `logout`) without the variable
/// went to the public control plane.
fn login_control_url(flag: Option<String>, env: Option<String>) -> Option<String> {
    flag.filter(|u| !u.is_empty())
        .or_else(|| env.filter(|u| !u.is_empty()))
}

/// What `login` saves and what it starts tsnet with. One URL for both: the
/// node registers with the server the file names.
fn login_plan(
    dir: &std::path::Path,
    authkey: Option<&str>,
    control_url: Option<String>,
    hostname: String,
) -> (LoginSettings, GhostbridgeConfig) {
    let settings = LoginSettings {
        control_url: control_url.clone(),
        hostname: Some(hostname.clone()),
    };
    let config = GhostbridgeConfig {
        hostname,
        authkey: authkey.unwrap_or_default().to_owned(),
        state_dir: dir.to_string_lossy().into_owned(),
        control_url: control_url.unwrap_or_default(),
        quiet: false,
        non_interactive: false,
        redact_auth_urls: false,
    };
    (settings, config)
}

pub fn login(
    authkey: Option<String>,
    login_server: Option<String>,
    hostname: Option<String>,
) -> Result<(), CommandError> {
    let dir = state_dir()?;
    let _lock = open_state_dir(&dir, true)?;

    let hostname = hostname.unwrap_or_else(default_hostname);
    let control_url = login_control_url(login_server, std::env::var("TS_CONTROL_URL").ok());
    let (settings, config) = login_plan(&dir, authkey.as_deref(), control_url, hostname);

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
                // tsnet applied these flags on this start, so they are what
                // `connect` must use too.
                settings.write(&dir)?;
                print_ips(&bridge)?;
                return Ok(());
            }
        }
    }

    // Only once the node is up: a login that failed or was interrupted must not
    // overwrite the settings of the node that is already registered.
    settings.write(&dir)?;
    print_ips(&bridge)?;
    Ok(())
}

/// What `logout` starts tsnet with: the node name and control server `login`
/// saved, or the defaults for a state directory that predates them.
fn logout_config(dir: &std::path::Path) -> Result<GhostbridgeConfig, CommandError> {
    let settings = LoginSettings::read_or_default(dir)?;
    Ok(GhostbridgeConfig {
        hostname: settings.hostname.unwrap_or_else(default_hostname),
        authkey: String::new(),
        state_dir: dir.to_string_lossy().into_owned(),
        control_url: settings.control_url.unwrap_or_default(),
        quiet: false,
        non_interactive: false,
        redact_auth_urls: false,
    })
}

/// Remove the state directory with the lock file last, so a `login` started
/// meanwhile is still refused until nothing else is left to race with.
fn remove_state_dir(dir: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ghostframe_tsnet::state_dir::LOCK_FILE {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    std::fs::remove_dir_all(dir)
}

pub fn logout() -> Result<(), CommandError> {
    let dir = state_dir()?;
    if !dir.join("tailscaled.state").exists() {
        println!("not logged in; nothing to do.");
        return Ok(());
    }
    let _lock = open_state_dir(&dir, false)?;

    // The node name and control server `login` used: tsnet applies both on
    // start, and the logout must reach the control server that knows the node.
    let config = logout_config(&dir)?;
    let bridge = GhostbridgeHandle::connect(&config)?;

    // logout() BEFORE removing state: it needs the credentials in the
    // state dir to tell the control plane this node is leaving. Deleting
    // state first would strand the node in the tailnet's device list with
    // no way to reach it. And if logout() itself fails, leave the state
    // dir alone -- silently deleting it after a failed logout is the worst
    // outcome, since it discards the user's only means to retry.
    bridge.logout()?;

    remove_state_dir(&dir)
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
    pub dump_dir: Option<PathBuf>,
    /// Stop this long after the session is established.
    pub duration: Option<Duration>,
    /// Timed input to replay; headless only. See `Command::Connect`'s
    /// `--input-script`.
    pub input_script: Option<PathBuf>,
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

/// What `connect` learns from the machine it runs on, as opposed to from the
/// state directory.
pub struct ConnectInputs {
    pub supports_h264: bool,
    pub preferred_modifiers: Vec<u64>,
    pub display: Option<ghostframe_client_native::ClientDisplay>,
    pub gpu: GpuOptions,
    /// Allocate export buffers in CPU-mappable memory so a frame can be read
    /// back (`Config::debug_map_frames`). Only an input script's `snapshot`
    /// needs it; production leaves it off.
    pub map_frames: bool,
}

/// The client's configuration: the node name and control server `login`
/// saved (the defaults for a state directory that predates the file), and what
/// this machine reports. Pure, so the choice is testable without a session.
pub fn connect_config(dir: PathBuf, settings: LoginSettings, inputs: ConnectInputs) -> Config {
    Config {
        hostname: settings.hostname.unwrap_or_else(default_hostname),
        authkey: String::new(),
        state_dir: dir,
        supports_h264: inputs.supports_h264,
        n_export_buffers: 3,
        preferred_modifiers: inputs.preferred_modifiers,
        debug_map_frames: inputs.map_frames,
        display: inputs.display,
        // `None` is tsnet's to resolve (`TS_CONTROL_URL`, else the public
        // control plane); what `login` saved (`--login-server`, else
        // `TS_CONTROL_URL` at that time) is the single source and wins.
        control_url: settings.control_url,
        gpu: inputs.gpu,
    }
}

/// [`connect_config`] with the settings `login` saved in `dir`.
fn saved_connect_config(dir: PathBuf, inputs: ConnectInputs) -> Result<Config, CommandError> {
    let settings = LoginSettings::read_or_default(&dir)?;
    Ok(connect_config(dir, settings, inputs))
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
    let script = match opts.input_script.as_deref() {
        Some(path) => read_input_script(path)?,
        None => Vec::new(),
    };

    let dir = state_dir()?;
    if !dir.join("tailscaled.state").exists() {
        return Err(CommandError::Message(
            "not logged in: run 'ghostframe login' first".to_string(),
        ));
    }
    // Held until the session ends (declared first, so dropped last).
    let _lock = open_state_dir(&dir, false)?;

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

    let config = saved_connect_config(
        dir,
        ConnectInputs {
            supports_h264,
            preferred_modifiers,
            display,
            gpu,
            map_frames: has_snapshot(&script),
        },
    )?;

    let mut client = Client::new(config)?;
    client.connect(&host, port)?;
    println!("connected to {host}:{port}.");

    // Process-local diagnostics gate/control socket: local same-UID IPC only,
    // created before the blocking loop and dropped (socket removed) when the
    // session ends. Diagnostics must never prevent a session from starting.
    let diagnostics = Diagnostics::new(crate::diagnostics::now_unix_ms());
    let diagnostics_handle = client.diagnostics_handle();
    let diagnostics_snapshot: SharedDiagnosticsSnapshot =
        Arc::new(Mutex::new(client.diagnostics_snapshot()));
    let diagnostics_context = NativeDiagnosticsContext {
        snapshot: Arc::clone(&diagnostics_snapshot),
        runtime: diagnostics.clone(),
        last_capture: AtomicBool::new(false),
        last_revision: AtomicU64::new(u64::MAX),
    };
    let native_control: Option<crate::diagnostics::SocketGuard> =
        match crate::diagnostics::env_runtime_base() {
            Some(runtime_dir) => match crate::diagnostics::spawn_native_control(
                &runtime_dir,
                diagnostics,
                diagnostics_handle,
                Arc::clone(&diagnostics_snapshot),
                env!("CARGO_PKG_VERSION").to_string(),
            ) {
                Ok(guard) => Some(guard),
                Err(error) => {
                    tracing::warn!(error = %error, "native diagnostics control socket unavailable");
                    None
                }
            },
            None => {
                tracing::warn!(
                    "XDG_RUNTIME_DIR is not set or not an absolute path; \
                 native diagnostics control socket disabled"
                );
                None
            }
        };

    // The duration is measured from here -- the session being established --
    // rather than from process start, so it times the session and not however
    // long the tailnet took to come up.
    let deadline = opts.duration.map(|d| Instant::now() + d);
    install_quit_signals();
    let mut should_quit = move || {
        QUIT_SIGNALLED.load(Ordering::Relaxed)
            || match deadline {
                Some(at) => Instant::now() >= at,
                None => false,
            }
    };

    let result = match backend.as_mut() {
        Some(backend) => run_window_loop_inner(
            &mut client,
            backend.as_mut(),
            &mut chord,
            &mut |_| {},
            &mut should_quit,
            Some(&diagnostics_context),
        ),
        None => run_headless_loop(
            &mut client,
            script,
            &mut should_quit,
            Some(&diagnostics_context),
        ),
    };

    // Always tear the session down, even if the loop errored -- best-effort,
    // since we don't want a teardown failure to hide the loop's own error
    // (which is almost always the more useful one to report).
    if let Err(e) = client.disconnect() {
        tracing::warn!("disconnect after window loop: {e}");
    }
    drop(native_control);

    result
}

/// Diagnostics snapshot shared between the CLI event loop (writer) and the
/// native control listener (reader).
type SharedDiagnosticsSnapshot = Arc<Mutex<NativeDiagnosticsSnapshot>>;

/// The live pieces shared by the session loop and the native control socket.
pub(crate) struct NativeDiagnosticsContext {
    snapshot: SharedDiagnosticsSnapshot,
    runtime: Diagnostics,
    /// Last trace-capture state pushed to the client.
    last_capture: AtomicBool,
    /// Last client diagnostics revision copied into `snapshot`.
    last_revision: AtomicU64,
}

/// Keep the client's trace capture and shared snapshot in step with the
/// diagnostics runtime without paying per-iteration clock reads or locks
/// while diagnostics is off and nothing changed.
fn refresh_native_snapshot(shared: &NativeDiagnosticsContext, client: &Client) {
    // The clock closure is only invoked while the runtime gate is active.
    let active = shared
        .runtime
        .capturing_status(crate::diagnostics::now_unix_ms)
        .is_some();
    if shared.last_capture.swap(active, Ordering::AcqRel) != active {
        client.set_trace_capture(active);
    }
    let revision = client.diagnostics_revision();
    if shared.last_revision.swap(revision, Ordering::AcqRel) != revision {
        let current = client.diagnostics_snapshot();
        *shared
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = current;
    }
}

static QUIT_SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_quit_signal(_: libc::c_int) {
    QUIT_SIGNALLED.store(true, Ordering::Relaxed);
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

/// Read and validate an `--input-script` file, before anything connects.
fn read_input_script(path: &std::path::Path) -> Result<Vec<Step>, CommandError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| CommandError::Message(format!("{}: {e}", path.display())))?;
    crate::input_script::parse(&text)
        .map_err(|e| CommandError::Message(format!("{}: {e}", path.display())))
}

/// Send one scripted event. Input goes through `log_input_forwarded`, so key
/// values are logged at debug and pointer motion at trace, as for a window.
fn play_script_event(client: &Client, event: ScriptEvent) {
    let input = match event {
        ScriptEvent::Mode { width, height } => {
            tracing::debug!(width, height, "script: display mode requested");
            client.request_display_mode(width, height);
            return;
        }
        ScriptEvent::Move { x, y } => InputToSend::PointerMotion { x, y },
        ScriptEvent::Button { x, y, button, down } => {
            InputToSend::PointerButton { x, y, button, down }
        }
        ScriptEvent::Wheel { dx, dy } => InputToSend::Wheel { dx, dy },
        ScriptEvent::Key { keysym, down } => InputToSend::Key { keysym, down },
    };
    match log_input_forwarded(input) {
        InputToSend::Key { keysym, down } => client.push_key(keysym, down),
        InputToSend::PointerMotion { x, y } => client.push_pointer_motion(x, y),
        InputToSend::PointerButton { x, y, button, down } => {
            client.push_pointer_button(x, y, button, down)
        }
        InputToSend::Wheel { dx, dy } => client.push_wheel(dx, dy),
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
/// the export ring after three frames. The exception is a script with a
/// `snapshot`: it holds the latest frame, as a window does, releasing the
/// previous one when a newer one arrives and the held one when the run ends,
/// however it ends.
///
/// `script` is replayed by a `ScriptPlayer`: event times count from the first
/// frame, waits follow what the server sends, and the poll timeout is cut
/// short so an event or a wait deadline is handled on time when no frame
/// arrives. A `quit` line ends the run; a failed wait is an error, and so is
/// the run ending any other way before a script's `quit`.
fn run_headless_loop(
    client: &mut Client,
    script: Vec<Step>,
    should_quit: &mut dyn FnMut() -> bool,
    snapshot: Option<&NativeDiagnosticsContext>,
) -> Result<(), CommandError> {
    let keep_latest = has_snapshot(&script);
    let player = ScriptPlayer::new(script);
    let mut held: Option<PublishedFrame> = None;
    let result = headless_session(
        client,
        player,
        keep_latest,
        &mut held,
        should_quit,
        snapshot,
    );
    if let Some(frame) = held {
        client.release_frame(frame.frame_id);
    }
    result
}

/// The body of [`run_headless_loop`]. With `keep_latest`, `held` is the most
/// recently acquired frame whenever this returns, for the caller to release.
fn headless_session(
    client: &Client,
    mut player: ScriptPlayer,
    keep_latest: bool,
    held: &mut Option<PublishedFrame>,
    should_quit: &mut dyn FnMut() -> bool,
    snapshot: Option<&NativeDiagnosticsContext>,
) -> Result<(), CommandError> {
    let client_fd = client.event_fd();
    let mut frames: u64 = 0;

    loop {
        if let Some(shared) = snapshot {
            refresh_native_snapshot(shared, client);
        }
        if should_quit() {
            let unsent = player.remaining();
            if unsent > 0 {
                tracing::info!(unsent, "headless run ended before the input script did");
            }
            tracing::info!(frames, "headless run finished");
            return reached_quit(&player);
        }

        let now = Instant::now();
        let actions = player
            .advance(now)
            .map_err(|e| CommandError::Message(e.to_string()))?;
        for action in actions {
            match action {
                Action::Play(event) => play_script_event(client, event),
                Action::Snapshot { line, path } => {
                    let message = |reason: String| {
                        CommandError::Message(format!(
                            "input script line {line}: snapshot {}: {reason}",
                            path.display()
                        ))
                    };
                    let frame = held
                        .as_ref()
                        .ok_or_else(|| message("no frame to take".to_string()))?;
                    let shot = client
                        .debug_map_frame(frame)
                        .map_err(|e| message(e.to_string()))?;
                    // The frame is mapped by its buffer's slot in the export
                    // ring, and a resolution change puts new buffers in the
                    // slots: this would be another picture.
                    if (shot.width, shot.height) != (frame.width, frame.height) {
                        return Err(message(format!(
                            "the {}x{} frame held is from before a resolution change to {}x{}; \
                             wait for a frame first",
                            frame.width, frame.height, shot.width, shot.height
                        )));
                    }
                    let ppm = encode_ppm(
                        &shot.bytes,
                        shot.stride,
                        shot.offset,
                        shot.width,
                        shot.height,
                    )
                    .map_err(message)?;
                    write_file_atomically(&path, &ppm).map_err(|e| message(e.to_string()))?;
                    tracing::info!(path = %path.display(), "script: snapshot written");
                }
                Action::Quit => {
                    tracing::info!(frames, "headless run finished: input script quit");
                    return Ok(());
                }
            }
        }
        let mut poll_timeout_ms = POLL_TIMEOUT_MS;
        if let Some(deadline) = player.next_deadline() {
            // Rounded up: waking a hair early would find nothing due and
            // spin on a zero timeout.
            let wait = deadline.saturating_duration_since(now);
            let wait_ms = i32::try_from(wait.as_millis() + 1).unwrap_or(i32::MAX);
            poll_timeout_ms = poll_timeout_ms.min(wait_ms);
        }

        let mut fds = [libc::pollfd {
            fd: client_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: `fds` points to one valid, initialised `pollfd` for the
        // duration of the call; `poll` only writes its `revents`.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, poll_timeout_ms) };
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
                    // A frame withdrawn before it could be acquired (the
                    // render thread does that on every `FrameDimensions`) is
                    // not one the script can wait on or take a snapshot of.
                    if let Some(frame) = client.acquire_frame() {
                        player.on_frame(Instant::now());
                        frames += 1;
                        if keep_latest {
                            if let Some(older) = held.replace(frame) {
                                client.release_frame(older.frame_id);
                            }
                        } else {
                            client.release_frame(frame.frame_id);
                        }
                    }
                }
                ClientEvent::Disconnected { reason, expected } => {
                    tracing::info!(frames, %reason, expected, "headless run disconnected");
                    if expected {
                        client.record_diagnostic_warning(&format!("disconnected: {reason}"));
                    } else {
                        client.record_diagnostic_error(&format!("disconnected: {reason}"));
                    }
                    return reached_quit(&player);
                }
                ClientEvent::Error { message } => {
                    return Err(CommandError::Message(message));
                }
                _ => {}
            }
        }
    }
}

/// A binary PPM (P6) of an exported frame. The export is
/// `DRM_FORMAT_ARGB8888`, B G R A in memory, so each pixel's first three
/// bytes are written reversed.
///
/// Row `y` starts at `offset + y * stride` in `bytes`, as `debug_map_frame`
/// returns them. Fails, instead of reading out of range, when the geometry does
/// not fit `bytes`.
fn encode_ppm(
    bytes: &[u8],
    stride: u64,
    offset: u64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let row_len = u64::from(width) * 4;
    if stride < row_len {
        return Err(format!(
            "stride {stride} is shorter than a {width}-pixel row"
        ));
    }
    let needed = match u64::from(height).checked_sub(1) {
        None => 0,
        Some(rows) => rows
            .checked_mul(stride)
            .and_then(|rows| rows.checked_add(offset)?.checked_add(row_len))
            .ok_or("the frame geometry overflows")?,
    };
    if needed > bytes.len() as u64 {
        return Err(format!(
            "{needed} bytes needed for {width}x{height} at stride {stride} and offset {offset}, \
             the buffer has {}",
            bytes.len()
        ));
    }
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    ppm.reserve(width as usize * height as usize * 3);
    for y in 0..u64::from(height) {
        let start = (offset + y * stride) as usize;
        for px in bytes[start..start + row_len as usize].chunks_exact(4) {
            ppm.extend_from_slice(&[px[2], px[1], px[0]]);
        }
    }
    Ok(ppm)
}

/// Write `contents` to `path` so that a reader sees either no file or the whole
/// one: to a temporary name in the same directory, then renamed over `path`.
fn write_file_atomically(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    let mut name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("not a file name"))?
        .to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    let result =
        std::fs::write(&temporary, contents).and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// How a headless run that ended without the script's say ends: an error if
/// the script has a `quit` it did not reach.
fn reached_quit(player: &ScriptPlayer) -> Result<(), CommandError> {
    match player.stopped_before_quit() {
        Some(line) => Err(CommandError::Message(format!(
            "input script line {line}: the run ended before the script's `quit`"
        ))),
        None => Ok(()),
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

/// Frames a deferring backend has been handed and not yet reported idle.
///
/// The watchdog matters more than it looks: the export ring has three
/// buffers, so a backend that loses one idle report freezes the window after
/// exactly three frames with no error anywhere. Rather than trust the
/// contract, a frame held too long is released anyway and the lapse logged.
///
/// "Too long" is counted from when a frame was *superseded*, not from when it
/// was presented, and the newest frame is never overdue. A display server may
/// keep reading the buffer on screen until a newer one replaces it: a Wayland
/// compositor does exactly that (`wl_buffer.release` comes after the next
/// commit), so on a static screen the newest frame is held indefinitely, and
/// is supposed to be. Releasing it there would hand the ring the buffer being
/// displayed, the race the deferral exists to remove. The ring still has its
/// other buffers while it waits.
#[derive(Debug, Default)]
struct InFlightFrames {
    /// Older frames, by when a newer one superseded them.
    superseded: std::collections::HashMap<u32, Instant>,
    /// The most recently presented frame still held.
    newest: Option<u32>,
}

impl InFlightFrames {
    fn presented(&mut self, frame_id: u32, now: Instant) {
        if let Some(prev) = self.newest.replace(frame_id) {
            self.superseded.insert(prev, now);
        }
    }

    /// The backend reported `frame_id` idle. `true` if it was held here (a
    /// frame the watchdog already released is not released twice).
    fn idle(&mut self, frame_id: u32) -> bool {
        if self.newest == Some(frame_id) {
            self.newest = None;
            return true;
        }
        self.superseded.remove(&frame_id).is_some()
    }

    /// Remove and return every superseded frame held longer than `watchdog`.
    fn take_overdue(&mut self, now: Instant, watchdog: Duration) -> Vec<u32> {
        let overdue: Vec<u32> = self
            .superseded
            .iter()
            .filter(|(_, at)| now.saturating_duration_since(**at) > watchdog)
            .map(|(id, _)| *id)
            .collect();
        for id in &overdue {
            self.superseded.remove(id);
        }
        overdue
    }
}

/// Drive the render/event loop until the user quits, the window is closed,
/// `should_quit` says to stop, or the connection drops. See the
/// module-level pseudocode for the shape this mirrors.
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
    run_window_loop_inner(
        client,
        backend,
        chord,
        on_frame_presented,
        should_quit,
        None,
    )
}

/// [`run_window_loop`] plus the shared diagnostics snapshot refreshed once
/// per loop iteration.
#[allow(
    clippy::too_many_arguments,
    reason = "internal loop keeps the public wrapper's five arguments plus the shared snapshot"
)]
fn run_window_loop_inner(
    client: &mut Client,
    backend: &mut dyn Backend,
    chord: &mut Chord,
    on_frame_presented: &mut dyn FnMut(u64),
    should_quit: &mut dyn FnMut() -> bool,
    snapshot: Option<&NativeDiagnosticsContext>,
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

    // Frames presented but not yet reported idle by the backend. Only
    // populated when the backend defers release; see `InFlightFrames`.
    let mut in_flight_frames = InFlightFrames::default();
    // Generous: it bounds a bug, it does not pace anything. Too short and it
    // reintroduces the very race the deferral exists to remove.
    const IDLE_WATCHDOG: Duration = Duration::from_millis(500);

    let client_fd = client.event_fd();
    let backend_fd = backend.event_fd();

    let mut frames_presented: u64 = 0;
    let mut held = HeldKeys::default();

    loop {
        if let Some(shared) = snapshot {
            refresh_native_snapshot(shared, client);
        }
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
                            in_flight_frames.presented(frame.frame_id, Instant::now());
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
                        client.record_diagnostic_warning(&format!("disconnected: {reason}"));
                        return Ok(());
                    }
                    // A genuine transport failure (idle timeout, reset, TLS
                    // failure, ...) is not an ordinary hand-off and must
                    // not report success.
                    client.record_diagnostic_error(&format!("disconnected: {reason}"));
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
                if in_flight_frames.idle(frame_id) {
                    client.release_frame(frame_id);
                }
            }

            for frame_id in in_flight_frames.take_overdue(Instant::now(), IDLE_WATCHDOG) {
                tracing::warn!(
                    frame_id,
                    "the display server never reported this frame idle within the watchdog; releasing anyway -- the window would otherwise freeze after three frames"
                );
                client.record_diagnostic_warning(
                    "display server did not release a presented frame within the watchdog",
                );

                client.release_frame(frame_id);
            }
        }

        let window_events = backend.poll_events()?;
        // Read after the dispatch inside `poll_events`, which is what
        // delivers the compositor's feedback.
        if let Some((presented_ns, refresh_ns)) = backend.take_presentation() {
            client.presentation_feedback(presented_ns, refresh_ns);
        }
        for ev in window_events {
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
    use super::{
        ConnectInputs, GpuOptions, InFlightFrames, LoginSettings, connect_config, encode_ppm,
        gpu_options, h264_allowed, open_state_dir, state_dir_from, write_file_atomically,
    };
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const WD: Duration = Duration::from_millis(500);

    #[test]
    fn the_frame_on_screen_is_never_overdue() {
        let t0 = Instant::now();
        let mut f = InFlightFrames::default();
        f.presented(1, t0);
        assert!(f.take_overdue(t0 + Duration::from_secs(60), WD).is_empty());
        assert!(f.idle(1));
        assert!(!f.idle(1), "reported once");
    }

    #[test]
    fn a_superseded_frame_is_timed_from_when_it_was_replaced() {
        let t0 = Instant::now();
        let mut f = InFlightFrames::default();
        f.presented(1, t0);
        // Shown for 10 s, then replaced: not overdue at once.
        let t1 = t0 + Duration::from_secs(10);
        f.presented(2, t1);
        assert!(
            f.take_overdue(t1 + Duration::from_millis(100), WD)
                .is_empty()
        );
        assert_eq!(f.take_overdue(t1 + Duration::from_millis(600), WD), vec![1]);
        assert!(!f.idle(1), "the watchdog already released it");
        assert!(f.take_overdue(t1 + Duration::from_secs(60), WD).is_empty());
        assert!(f.idle(2));
    }

    fn scratch(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("gf-cli-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn state_dir_ignores_relative_xdg_state_home() {
        // The XDG spec: a relative base directory is invalid and ignored.
        let got = state_dir_from(lookup(&[("XDG_STATE_HOME", "state"), ("HOME", "/srv/u")]));
        assert_eq!(
            got.unwrap(),
            Path::new("/srv/u/.local/state/ghostframe/tsnet")
        );
        // An empty one too (it used to be the only case skipped).
        let got = state_dir_from(lookup(&[("XDG_STATE_HOME", ""), ("HOME", "/srv/u")]));
        assert_eq!(
            got.unwrap(),
            Path::new("/srv/u/.local/state/ghostframe/tsnet")
        );
        // An absolute one is used.
        let got = state_dir_from(lookup(&[("XDG_STATE_HOME", "/x/state"), ("HOME", "/h")]));
        assert_eq!(got.unwrap(), Path::new("/x/state/ghostframe/tsnet"));
    }

    #[test]
    fn a_relative_home_is_refused_not_used() {
        let e = state_dir_from(lookup(&[("HOME", "home/u")])).unwrap_err();
        assert!(e.to_string().contains("not an absolute path"), "{e}");
        let e = state_dir_from(lookup(&[("XDG_STATE_HOME", "rel")])).unwrap_err();
        assert!(e.to_string().contains("HOME"), "{e}");
    }

    #[test]
    fn login_settings_round_trip_and_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("settings");
        assert_eq!(LoginSettings::read(&dir).unwrap(), None, "no file yet");
        let want = LoginSettings {
            control_url: Some("https://hs.example".into()),
            hostname: Some("foo".into()),
        };
        want.write(&dir).unwrap();
        assert_eq!(LoginSettings::read(&dir).unwrap(), Some(want));
        let mode = std::fs::metadata(dir.join("ghostframe-login.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        // The temporary file of the atomic write is gone.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["ghostframe-login.json"]);
        // No control URL is saved as absent, not as an empty string.
        let d = LoginSettings {
            control_url: None,
            hostname: Some("n".into()),
        };
        d.write(&dir).unwrap();
        assert_eq!(LoginSettings::read(&dir).unwrap(), Some(d));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_damaged_settings_file_is_an_error_that_says_what_to_do() {
        let dir = scratch("settings-bad");
        for bad in ["{", "[]", r#"{"hostname": 3}"#] {
            std::fs::write(dir.join("ghostframe-login.json"), bad).unwrap();
            let e = LoginSettings::read(&dir).unwrap_err().to_string();
            assert!(e.contains("ghostframe login"), "{bad}: {e}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    fn inputs() -> ConnectInputs {
        ConnectInputs {
            supports_h264: true,
            preferred_modifiers: vec![0],
            display: None,
            gpu: GpuOptions::default(),
            map_frames: false,
        }
    }

    #[test]
    fn only_a_snapshot_script_asks_for_mappable_frames() {
        let off = connect_config(PathBuf::from("/s"), LoginSettings::default(), inputs());
        assert!(!off.debug_map_frames);
        let on = connect_config(
            PathBuf::from("/s"),
            LoginSettings::default(),
            ConnectInputs {
                map_frames: true,
                ..inputs()
            },
        );
        assert!(on.debug_map_frames);
        assert_eq!(on.n_export_buffers, off.n_export_buffers);
    }

    #[test]
    fn ppm_turns_bgra_into_rgb_and_skips_padding() {
        // Offset 2, stride 12 for 2-pixel rows (4 bytes of padding), 2 rows.
        let mut bytes = vec![0xEE; 2];
        bytes.extend([1, 2, 3, 0xAA, 4, 5, 6, 0xAA, 0xEE, 0xEE, 0xEE, 0xEE]);
        bytes.extend([7, 8, 9, 0xAA, 10, 11, 12, 0xAA]);
        let ppm = encode_ppm(&bytes, 12, 2, 2, 2).unwrap();
        let mut want = b"P6\n2 2\n255\n".to_vec();
        want.extend([3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
        assert_eq!(ppm, want);
    }

    #[test]
    fn ppm_rejects_a_buffer_too_short_or_a_stride_too_small() {
        let bytes = vec![0u8; 2 + 12 + 8];
        assert!(encode_ppm(&bytes, 12, 2, 2, 2).is_ok());
        assert!(encode_ppm(&bytes[..bytes.len() - 1], 12, 2, 2, 2).is_err());
        assert!(encode_ppm(&bytes, 12, 3, 2, 2).is_err());
        assert!(encode_ppm(&bytes, 7, 0, 2, 2).is_err());
        assert!(encode_ppm(&[], u64::MAX, u64::MAX, 1, u32::MAX).is_err());
        assert_eq!(encode_ppm(&[], 0, 0, 0, 0).unwrap(), b"P6\n0 0\n255\n");
    }

    #[test]
    fn a_snapshot_file_appears_whole_and_leaves_nothing_behind() {
        let dir = scratch("snapshot-file");
        let path = dir.join("shot.ppm");
        write_file_atomically(&path, b"first").unwrap();
        write_file_atomically(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(names.len(), 1);
        let missing = dir.join("no-such-dir").join("shot.ppm");
        assert!(write_file_atomically(&missing, b"x").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn login_saves_the_flag_else_the_environment_else_nothing() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            super::login_control_url(some("http://flag:1"), some("http://env:2")),
            some("http://flag:1"),
            "the flag wins"
        );
        assert_eq!(
            super::login_control_url(None, some("http://env:2")),
            some("http://env:2"),
            "TS_CONTROL_URL alone is saved too"
        );
        assert_eq!(
            super::login_control_url(some(""), some("http://env:2")),
            some("http://env:2")
        );
        assert_eq!(super::login_control_url(None, some("")), None);
        assert_eq!(super::login_control_url(None, None), None);
    }

    /// What `login` saves is what it joins with, and what `connect` and
    /// `logout` then read back: one URL, from the file.
    #[test]
    fn login_saves_the_url_it_joins_with() {
        let dir = scratch("plan");
        let (settings, config) = super::login_plan(
            &dir,
            Some("tskey-x"),
            super::login_control_url(None, Some("http://hs:8080".into())),
            "foo".into(),
        );
        assert_eq!(settings.control_url.as_deref(), Some("http://hs:8080"));
        assert_eq!(config.control_url, "http://hs:8080");
        assert_eq!(config.authkey, "tskey-x");
        settings.write(&dir).unwrap();
        let cfg = super::saved_connect_config(dir.clone(), inputs()).unwrap();
        assert_eq!(cfg.control_url.as_deref(), Some("http://hs:8080"));
        assert_eq!(
            super::logout_config(&dir).unwrap().control_url,
            "http://hs:8080"
        );
        let (settings, config) = super::login_plan(&dir, None, None, "foo".into());
        assert_eq!(
            (settings.control_url, config.control_url.as_str()),
            (None, "")
        );
    }

    #[test]
    fn connect_uses_persisted_control_url_and_hostname() {
        let cfg = connect_config(
            PathBuf::from("/s"),
            LoginSettings {
                control_url: Some("https://hs.example".into()),
                hostname: Some("foo".into()),
            },
            inputs(),
        );
        assert_eq!(cfg.control_url.as_deref(), Some("https://hs.example"));
        assert_eq!(cfg.hostname, "foo");
        // Without the file: tsnet's default control server, and the machine's name.
        let cfg = connect_config(PathBuf::from("/s"), LoginSettings::default(), inputs());
        assert_eq!(cfg.control_url, None);
        assert!(cfg.hostname.starts_with("ghostframe-"), "{}", cfg.hostname);
    }

    /// The call sites, not just the pure functions: what `login` saved in the
    /// directory is what `connect` and `logout` start tsnet with.
    #[test]
    fn connect_and_logout_read_what_login_saved() {
        let dir = scratch("saved");
        LoginSettings {
            control_url: Some("https://hs.example".into()),
            hostname: Some("foo".into()),
        }
        .write(&dir)
        .unwrap();
        let cfg = super::saved_connect_config(dir.clone(), inputs()).unwrap();
        assert_eq!(cfg.control_url.as_deref(), Some("https://hs.example"));
        assert_eq!(cfg.hostname, "foo");
        let lo = super::logout_config(&dir).unwrap();
        assert_eq!(lo.control_url, "https://hs.example");
        assert_eq!(lo.hostname, "foo");
        // A directory from before the file: today's defaults, not an error.
        std::fs::remove_file(dir.join("ghostframe-login.json")).unwrap();
        let cfg = super::saved_connect_config(dir.clone(), inputs()).unwrap();
        assert_eq!(cfg.control_url, None);
        assert_eq!(super::logout_config(&dir).unwrap().control_url, "");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn logout_removes_everything_and_the_lock_goes_last() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("logout-rm");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join("tailscaled.state"), b"{}").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/x"), b"x").unwrap();
        let _lock = open_state_dir(&dir, false).unwrap();
        super::remove_state_dir(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn a_loose_state_dir_is_refused_with_the_chmod_to_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("loose");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        for create in [true, false] {
            let e = open_state_dir(&dir, create).expect_err("refused");
            assert!(e.to_string().contains("chmod 700"), "{e}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_process_on_the_state_dir_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("busy");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let first = open_state_dir(&dir, true).expect("first");
        let e = open_state_dir(&dir, false).expect_err("second is refused");
        assert!(
            e.to_string()
                .contains("another ghostframe login, connect or logout"),
            "{e}"
        );
        drop(first);
        // A parallel test that spawns `hostname` (`default_node_name`) forks
        // while `first` is held, and the child keeps the lock's open file
        // description until it execs: the lock is free again within
        // microseconds, not at the instant of the drop. Retry briefly.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match open_state_dir(&dir, false) {
                Ok(_) => break,
                Err(e) if Instant::now() >= deadline => panic!("free again: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_state_dir_is_not_created_by_connect_or_logout() {
        let dir = scratch("missing").join("nope");
        let e = open_state_dir(&dir, false).expect_err("refused");
        assert!(e.to_string().contains("not logged in"), "{e}");
        assert!(!dir.exists(), "validate-only must not create the directory");
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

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
    #[test]
    fn refresh_native_snapshot_skips_unchanged_revision_and_stays_off() {
        use super::{NativeDiagnosticsContext, NativeDiagnosticsSnapshot, refresh_native_snapshot};
        use ghostframe_client_native::{Client, Config, GpuOptions};
        use ghostframe_diagnostics::Diagnostics;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};

        let client = Client::new(Config {
            hostname: "native-diag-test".into(),
            authkey: String::new(),
            state_dir: std::env::temp_dir(),
            supports_h264: false,
            n_export_buffers: 0,
            preferred_modifiers: vec![],
            debug_map_frames: false,
            display: None,
            control_url: None,
            gpu: GpuOptions::default(),
        })
        .expect("client");
        let shared = Arc::new(Mutex::new(NativeDiagnosticsSnapshot::default()));
        let context = NativeDiagnosticsContext {
            snapshot: Arc::clone(&shared),
            runtime: Diagnostics::new(0),
            last_capture: AtomicBool::new(false),
            last_revision: AtomicU64::new(u64::MAX),
        };
        refresh_native_snapshot(&context, &client);
        assert_eq!(*shared.lock().unwrap(), client.diagnostics_snapshot());
        assert!(!context.last_capture.load(Ordering::Acquire));

        // An unchanged revision must not rewrite the shared snapshot.
        let mut sentinel = client.diagnostics_snapshot();
        sentinel.frames_presented = 999;
        *shared.lock().unwrap() = sentinel.clone();
        refresh_native_snapshot(&context, &client);
        assert_eq!(*shared.lock().unwrap(), sentinel);
        assert!(!context.last_capture.load(Ordering::Acquire));

        client.record_diagnostic_warning("changed");
        refresh_native_snapshot(&context, &client);
        assert_eq!(shared.lock().unwrap().recent_errors.len(), 1);
        assert!(!context.last_capture.load(Ordering::Acquire));
    }
}
