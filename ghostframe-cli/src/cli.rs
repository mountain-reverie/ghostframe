// SPDX-License-Identifier: MIT OR Apache-2.0
//! Command-line surface: `ghostframe login|logout|connect`.

use crate::chord::Prefix;

#[derive(clap::Parser)]
#[command(name = "ghostframe", about = "ghostframe native client")]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Join a tailnet.
    Login {
        /// Read a non-interactive auth key from stdin (a hidden prompt on a
        /// terminal, otherwise one line). Without this or `--authkey-file`,
        /// an auth URL is printed. There is deliberately no `--authkey
        /// <KEY>`: argv is world-readable through /proc.
        #[arg(long, conflicts_with = "authkey_file")]
        authkey_stdin: bool,
        /// Read a non-interactive auth key from this file (first line). The
        /// file must not be readable by group or others.
        #[arg(long, value_name = "PATH")]
        authkey_file: Option<std::path::PathBuf>,
        /// Custom control plane (e.g. a headscale instance); default:
        /// `TS_CONTROL_URL`, else Tailscale. Saved, and used by `connect` and
        /// `logout` from then on.
        #[arg(long)]
        login_server: Option<String>,
        /// Node name to present to the tailnet.
        #[arg(long)]
        hostname: Option<String>,
    },
    /// Leave the tailnet and remove local state.
    Logout,
    /// Local diagnostics control and bundle collection.
    Diagnostics {
        #[command(subcommand)]
        command: DiagnosticsCommand,
    },
    /// Connect to a server and open a window.
    Connect {
        host: String,
        #[arg(long, default_value_t = 443)]
        port: u16,
        /// `ctrl-alt-b` (default) or `super-b`.
        #[arg(long, default_value = "ctrl-alt-b")]
        chord_prefix: String,

        /// Run without opening a window: connect, render, dump, exit.
        ///
        /// For debugging and for machines with no display. The render path is
        /// unchanged -- frames are still decoded, composited and exported as
        /// dmabufs -- only the present step is skipped, so a dump taken here
        /// is the same image a window would have shown.
        #[arg(long)]
        headless: bool,

        /// Write every frame into this directory as binary PPM.
        ///
        /// `frame-NNNNNN.ppm` is what the client rendered (the framebuffer,
        /// read back through wgpu) and `export-NNNNNN.ppm` is the dmabuf a
        /// display server would import. Both, because a difference between
        /// them localises a fault that looks identical from outside: matching
        /// but wrong means the fault is upstream in decode; differing means it
        /// is in the export path.
        #[arg(long, value_name = "DIR")]
        dump_dir: Option<std::path::PathBuf>,

        /// Exit this many seconds after the session is established.
        ///
        /// Timed from "session ready", not from process start, so it measures
        /// the session rather than however long the tailnet took to come up.
        #[arg(long, value_name = "SECONDS")]
        duration: Option<u64>,

        /// Replay timed input and display-mode events from this file.
        ///
        /// Needs `--headless`. One line per step, `#` starts a comment:
        ///
        ///   MS mode WIDTH HEIGHT
        ///   MS move X Y
        ///   MS button X Y BUTTON down|up
        ///   MS wheel DX DY
        ///   MS key KEYSYM down|up      (KEYSYM decimal or 0x hex)
        ///   wait-frame TIMEOUT_MS
        ///   wait-still QUIET_MS TIMEOUT_MS
        ///   snapshot PATH
        ///   quit
        ///
        /// `MS`, in milliseconds, counts from the first frame's arrival, not from the
        /// connection: a server has nothing to act on before it has sent a
        /// frame. Times never go back between two waits. The whole file is
        /// checked before connecting. With `--duration`, events still due
        /// when it ends are not sent.
        ///
        /// `wait-frame`, `wait-still`, `snapshot` and `quit` carry no time and run right
        /// after the line before them. `wait-frame` continues when a frame
        /// arrives after it began; that frame need not be an answer to the
        /// event just sent. `wait-still` continues once no frame has arrived
        /// for QUIET_MS (0 < QUIET_MS <= TIMEOUT_MS), counted from the later
        /// of its start and the last frame since. A wait not satisfied within
        /// its timeout fails the run. After a wait, `MS` counts from the
        /// moment it completed and may start again from 0. To act and look at
        /// the settled result: wait-still, the events, wait-frame, wait-still.
        ///
        /// `snapshot PATH` writes the latest frame to PATH as a binary PPM (what
        /// the client exported, in RGB). PATH is one word, without
        /// whitespace or `#`, relative to the current directory. Take it after a
        /// wait-still, when the picture has settled. The file is
        /// complete when the line is done; a snapshot that cannot be taken
        /// fails the run. A script with a `snapshot` allocates the export
        /// buffers in CPU-mappable memory, which production does not (see
        /// `Config::debug_map_frames`): use it for tests.
        ///
        /// `quit` ends the session cleanly and must be the last line. A
        /// script that has one must reach it: the run fails if `--duration`,
        /// a signal or the session dropping ends it earlier. Put a wait
        /// before `quit`, or the last input may not reach the server.
        #[arg(long, value_name = "PATH", requires = "headless", verbatim_doc_comment)]
        input_script: Option<std::path::PathBuf>,
    },
}

/// `ghostframe diagnostics <command>`.
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsCommand {
    /// Show whether detailed diagnostics capture is active.
    Status,
    /// Turn detailed diagnostics capture on (optionally for a bounded TTL).
    Enable {
        /// Capture TTL in milliseconds; omitted means the server default.
        #[arg(long, value_name = "MS")]
        ttl_ms: Option<u64>,
    },
    /// Turn detailed diagnostics capture off.
    Disable,
    /// Turn capture off and clear captured rings.
    Clear,
    /// Collect a diagnostics bundle (journald logs, snapshot, metrics).
    Collect {
        /// Output directory, or an archive path ending in `.tar.gz`.
        #[arg(long, value_name = "PATH")]
        out: std::path::PathBuf,
        /// Capture TTL in milliseconds when `--duration-ms` enables capture.
        #[arg(long, value_name = "MS")]
        ttl_ms: Option<u64>,
        /// Enable capture, wait this many milliseconds, then disable again.
        #[arg(long, value_name = "MS")]
        duration_ms: Option<u64>,
        /// Number of recent journal lines to read.
        #[arg(long, value_name = "N", default_value_t = 2000)]
        since_lines: usize,
        /// Merge a saved browser diagnostics JSON export (its allowlisted
        /// trace samples) into the bundle.
        #[arg(long, value_name = "PATH")]
        client_json: Option<std::path::PathBuf>,
    },
}

/// `"ctrl-alt-b"` / `"super-b"` -> `chord::Prefix`.
///
/// Rejects anything else rather than falling back to a default: a typo'd
/// prefix that quietly becomes Ctrl+Alt+b leaves the user with a chord that
/// never fires and no indication why.
pub fn parse_prefix(s: &str) -> Result<Prefix, String> {
    match s {
        "ctrl-alt-b" => Ok(Prefix::CtrlAltB),
        "super-b" => Ok(Prefix::SuperB),
        other => Err(format!(
            "unknown --chord-prefix {other:?}: expected \"ctrl-alt-b\" or \"super-b\""
        )),
    }
}

/// First line of `r`, trimmed. An empty key is an error, never "no key":
/// silently falling back to the interactive flow would hang a script.
pub fn read_authkey_line(r: &mut impl std::io::BufRead) -> Result<String, String> {
    let mut line = String::new();
    r.read_line(&mut line)
        .map_err(|e| format!("reading auth key: {e}"))?;
    let key = line.trim();
    if key.is_empty() {
        return Err("auth key is empty".to_string());
    }
    Ok(key.to_string())
}

/// Read an auth key from `path`. Refuses a file that group or others can
/// read, for the same reason the key is not accepted on argv.
pub fn read_authkey_file(path: &std::path::Path) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{}: auth key file is accessible by other users; chmod 600 it",
            path.display()
        ));
    }
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    read_authkey_line(&mut std::io::BufReader::new(f))
}

/// The terminal attributes to put back if a signal ends the process while echo
/// is off. Read from a signal handler, so it is a plain pointer, not a lock.
static SAVED_TERMIOS: std::sync::atomic::AtomicPtr<libc::termios> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// The signals that end a process by default and would leave echo off.
const TERMINAL_SIGNALS: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

extern "C" fn restore_terminal_and_die(sig: libc::c_int) {
    let saved = SAVED_TERMIOS.load(std::sync::atomic::Ordering::SeqCst);
    if !saved.is_null() {
        // SAFETY: `tcsetattr` is async-signal-safe (POSIX); `saved` points at
        // the guard's boxed copy, which outlives the handler's installation.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, saved) };
    }
    // `SA_RESETHAND` already put the default action back, so this signal,
    // delivered once the handler returns, ends the process with the status the
    // user's Ctrl-C would have given it.
    // SAFETY: `raise` is async-signal-safe.
    unsafe { libc::raise(sig) };
}

/// Echo off on stdin for as long as it lives, and back on afterwards, whether
/// the prompt ends normally, with an error, or by SIGINT/SIGTERM/SIGHUP (the
/// handler restores the terminal and then lets the signal take its default
/// action).
struct TermiosGuard {
    saved: Box<libc::termios>,
    previous: [libc::sigaction; 4],
}

impl TermiosGuard {
    /// `None` when stdin's attributes cannot be read (not a terminal after all).
    fn echo_off() -> Option<Self> {
        // SAFETY: termios and sigaction are plain data; fd 0 is stdin.
        unsafe {
            let mut saved: Box<libc::termios> = Box::new(std::mem::zeroed());
            if libc::tcgetattr(0, &mut *saved) != 0 {
                return None;
            }
            SAVED_TERMIOS.store(&mut *saved, std::sync::atomic::Ordering::SeqCst);
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = restore_terminal_and_die as extern "C" fn(libc::c_int) as usize;
            // `SA_ONSTACK`: the Go runtime in ghostbridge owns this process's
            // threads, and a signal can land on one running a small goroutine stack.
            sa.sa_flags = libc::SA_RESETHAND | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            let mut previous: [libc::sigaction; 4] = std::mem::zeroed();
            for (sig, old) in TERMINAL_SIGNALS.iter().zip(previous.iter_mut()) {
                libc::sigaction(*sig, &sa, old);
            }
            let mut quiet = *saved;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &quiet);
            Some(Self { saved, previous })
        }
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        // SAFETY: restoring the attributes and handlers saved in `echo_off`.
        // The terminal first: a signal between the two steps still finds the
        // handler, which restores it again; the other order would not.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &*self.saved);
            for (sig, old) in TERMINAL_SIGNALS.iter().zip(self.previous.iter()) {
                libc::sigaction(*sig, old, std::ptr::null_mut());
            }
        }
        SAVED_TERMIOS.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
    }
}

/// Read the key from stdin. On a terminal, prompt on stderr with echo off.
pub fn read_authkey_stdin() -> Result<String, String> {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return read_authkey_line(&mut stdin.lock());
    }
    eprint!("Auth key: ");
    let guard = TermiosGuard::echo_off();
    let r = read_authkey_line(&mut stdin.lock());
    if guard.is_some() {
        drop(guard);
        eprintln!();
    }
    r
}

/// Resolve the login flags into a key, if one was asked for.
pub fn resolve_authkey(
    stdin_flag: bool,
    file: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    match (stdin_flag, file) {
        (_, Some(p)) => read_authkey_file(p).map(Some),
        (true, None) => read_authkey_stdin().map(Some),
        (false, None) => Ok(None),
    }
}
