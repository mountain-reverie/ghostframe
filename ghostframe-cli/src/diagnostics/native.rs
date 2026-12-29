// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native client local diagnostics control socket.
//!
//! Listens on `$XDG_RUNTIME_DIR/ghostframe/client-<pid>.sock` (directory
//! `0700`, socket `0600`) from a dedicated thread, so the CLI event loop never
//! blocks on control I/O. Every connection's `SO_PEERCRED` uid must equal this
//! process's effective uid *before* any request is read or snapshot is
//! returned: the CLI runs as the client node's owner, so local same-UID
//! access is owner-only by construction. No network listener is opened in
//! phase 1; a server or other tailnet peer cannot toggle or read this client.
//! Any future in-session/network diagnostic request must additionally prove
//! owner admission with the same client-owner rule and require the client
//! owner's opt-in/consent before returning client data.
//!
//! Requests and responses are one JSON line each, shared with
//! `ghostframe_diagnostics::ControlRequest`/`ControlResponse`.

use std::fs::{self, Permissions};
use std::io::{self, Read};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ghostframe_client_native::{
    DiagnosticsHandle, NativeDiagnosticsSnapshot, ServerTraceEvent, TraceEventKind,
};
use ghostframe_diagnostics::{
    ControlRequest, ControlResponse, Diagnostics, Mode, Snapshot, TokenTable, client_socket_path,
    ensure_socket_dir, same_uid, write_response,
};

use crate::commands::CommandError;

/// Largest request line accepted, in bytes. Control requests are tiny.
const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Upper bound for reading a complete request or writing a response.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for one blocking read while waiting for the rest of a request;
/// the outer absolute deadline still caps the whole request.
const READ_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long the accept loop sleeps between nonblocking checks of the stop flag.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Owns one native client control socket and its listener thread.
///
/// Dropping the guard stops and joins the listener thread and removes the
/// socket file, so a session that ends (or a failed connect) leaves no stale
/// `client-<pid>.sock` behind.
pub(crate) struct SocketGuard {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Create the private socket directory, replace a stale socket, bind
/// `client-<pid>.sock` with mode `0600`, and serve control requests on a
/// dedicated thread.
pub(crate) fn spawn_native_control(
    runtime_dir: &Path,
    diag: Diagnostics,
    handle: DiagnosticsHandle,
    snapshot: Arc<Mutex<NativeDiagnosticsSnapshot>>,
    version: String,
) -> Result<SocketGuard, CommandError> {
    ensure_socket_dir(runtime_dir).map_err(|error| {
        control_error("creating diagnostics socket directory", runtime_dir, error)
    })?;
    let path = client_socket_path(runtime_dir, std::process::id());
    remove_stale_socket(&path)
        .map_err(|error| control_error("removing stale diagnostics socket", &path, error))?;
    let listener = UnixListener::bind(&path)
        .map_err(|error| control_error("binding diagnostics socket", &path, error))?;
    if let Err(error) = fs::set_permissions(&path, Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&path);
        return Err(control_error(
            "setting diagnostics socket permissions on",
            &path,
            error,
        ));
    }
    if let Err(error) = listener.set_nonblocking(true) {
        let _ = fs::remove_file(&path);
        return Err(control_error(
            "setting diagnostics socket nonblocking on",
            &path,
            error,
        ));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_handle = std::thread::Builder::new()
        .name("ghostframe-native-diagnostics".to_string())
        .spawn(move || {
            serve_native_control(listener, &thread_stop, diag, handle, snapshot, &version);
        })
        .map_err(|error| {
            let _ = fs::remove_file(&path);
            control_error("spawning diagnostics control thread for", &path, error)
        })?;
    Ok(SocketGuard {
        path,
        stop,
        handle: Some(thread_handle),
    })
}

fn control_error(what: &str, path: &Path, error: io::Error) -> CommandError {
    CommandError::Message(format!("{what} {}: {error}", path.display()))
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn serve_native_control(
    listener: UnixListener,
    stop: &AtomicBool,
    diag: Diagnostics,
    handle: DiagnosticsHandle,
    snapshot: Arc<Mutex<NativeDiagnosticsSnapshot>>,
    version: &str,
) {
    let our_uid = current_uid();
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => match peer_uid(&stream) {
                Ok(peer) => serve_peer(
                    stream,
                    peer,
                    our_uid,
                    stop,
                    ControlTarget {
                        diag: &diag,
                        handle: &handle,
                        snapshot: &snapshot,
                        version,
                    },
                ),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "native diagnostics control peer credential lookup failed"
                    );
                }
            },
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::warn!(error = %error, "native diagnostics control accept failed");
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

struct ControlTarget<'a> {
    diag: &'a Diagnostics,
    handle: &'a DiagnosticsHandle,
    snapshot: &'a Mutex<NativeDiagnosticsSnapshot>,
    version: &'a str,
}

enum ParsedRequest {
    Closed,
    Error(&'static str),
    Request(ControlRequest),
}

/// Serve one accepted connection. The same-UID check happens before any
/// request byte is read and before any response byte is written. The stop flag
/// interrupts an in-flight read so dropping the listener guard joins promptly.
fn serve_peer(
    mut stream: UnixStream,
    peer_uid: u32,
    our_uid: u32,
    stop: &AtomicBool,
    target: ControlTarget<'_>,
) {
    let ControlTarget {
        diag,
        handle,
        snapshot,
        version,
    } = target;
    if !same_uid(peer_uid, our_uid) {
        tracing::warn!(
            peer_uid,
            "refused native diagnostics control connection from another uid"
        );
        return;
    }
    if let Err(error) = stream.set_write_timeout(Some(CONNECTION_TIMEOUT)) {
        tracing::debug!(
            error = %error,
            "native diagnostics control timeout setup failed"
        );
        return;
    }
    let response = match read_request(&mut stream, stop) {
        Ok(ParsedRequest::Closed) => return,
        Ok(ParsedRequest::Error(message)) => error_response(message),
        Ok(ParsedRequest::Request(request)) => handle_native_request(
            diag,
            handle,
            snapshot,
            super::now_unix_ms(),
            version,
            request,
        ),
        Err(error) => {
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                error_response("request timed out")
            } else {
                tracing::debug!(
                    error = %error,
                    "reading native diagnostics control request failed"
                );
                return;
            }
        }
    };
    if let Err(error) = write_response(&mut stream, &response) {
        tracing::debug!(
            error = %error,
            "writing native diagnostics control response failed"
        );
    }
}

fn read_request(stream: &mut UnixStream, stop: &AtomicBool) -> io::Result<ParsedRequest> {
    let deadline = Instant::now() + CONNECTION_TIMEOUT;
    let mut line = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(ParsedRequest::Closed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request timed out"));
        }
        let wait = (deadline - now).min(READ_POLL_INTERVAL);
        stream.set_read_timeout(Some(wait))?;
        let limit = (MAX_REQUEST_BYTES + 1).saturating_sub(line.len());
        if limit == 0 {
            return Ok(ParsedRequest::Error("request too large"));
        }
        let want = limit.min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => {
                line.extend_from_slice(&buf[..n]);
                if line.len() > MAX_REQUEST_BYTES {
                    return Ok(ParsedRequest::Error("request too large"));
                }
                if let Some(newline) = line.iter().position(|&b| b == b'\n') {
                    line.truncate(newline + 1);
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    if line.is_empty() {
        return Ok(ParsedRequest::Closed);
    }
    if line.len() > MAX_REQUEST_BYTES {
        return Ok(ParsedRequest::Error("request too large"));
    }
    if !line.ends_with(b"\n") {
        return Ok(ParsedRequest::Error("unterminated request"));
    }
    match serde_json::from_slice::<ControlRequest>(&line) {
        Ok(request) => Ok(ParsedRequest::Request(request)),
        Err(_) => Ok(ParsedRequest::Error("invalid request")),
    }
}

fn error_response(error: &str) -> ControlResponse {
    ControlResponse {
        ok: false,
        capture: None,
        lease: None,
        instance: None,
        snapshot: None,
        error: Some(error.to_string()),
    }
}

/// Handle one decoded control request. `now_ms` is the caller's wall clock
/// (explicit in tests); expiry itself follows the runtime gate's monotonic
/// clock. The snapshot is cloned under its lock and serialized after it is
/// released. Enable/disable/clear touch only the process-local runtime gate,
/// never the connected client session.
pub(crate) fn handle_native_request(
    diag: &Diagnostics,
    handle: &DiagnosticsHandle,
    snapshot: &Mutex<NativeDiagnosticsSnapshot>,
    now_ms: u64,
    version: &str,
    request: ControlRequest,
) -> ControlResponse {
    let mut response = match request {
        ControlRequest::Status => {
            let status = diag.status(now_ms);
            let status = sync_trace_capture(status, handle, snapshot, false);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Enable { ttl_ms } => {
            let before = diag.capturing_status().map(|s| s.generation);
            let status = diag.enable(now_ms, ttl_ms);
            let reset = before != Some(status.generation);
            let status = sync_trace_capture(status, handle, snapshot, reset);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::BeginCollection { ttl_ms } => {
            let before = diag.capturing_status().map(|s| s.generation);
            let (status, lease) = diag.begin_collection(now_ms, ttl_ms);
            let reset = before != Some(status.generation);
            let status = sync_trace_capture(status, handle, snapshot, reset);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: Some(lease),
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::EndCollection { lease } => {
            let status = diag.end_collection(now_ms, lease);
            let status = sync_trace_capture(status, handle, snapshot, false);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Disable => {
            let status = sync_trace_capture(diag.disable(now_ms), handle, snapshot, false);
            clear_snapshot_traces(snapshot);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Clear => {
            let status = sync_trace_capture(diag.clear(now_ms), handle, snapshot, false);
            clear_snapshot_traces(snapshot);
            ControlResponse {
                ok: true,
                capture: Some(status),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Snapshot => {
            let capture = sync_trace_capture(diag.status(now_ms), handle, snapshot, false);
            let current = snapshot
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: Some(native_snapshot(current, now_ms, version)),
                error: None,
            }
        }
    };
    response.instance = Some(diag.instance_id());
    response
}

fn clear_snapshot_traces(snapshot: &Mutex<NativeDiagnosticsSnapshot>) {
    let mut snapshot = snapshot.lock().unwrap_or_else(|error| error.into_inner());
    snapshot.trace_samples.clear();
    snapshot.server_trace_records.clear();
}

/// Synchronize the runtime gate's mode into the native client's trace rings
/// and cached snapshot. `reset_rings` is set when a brand-new capture window
/// starts (generation changed), clearing stale samples even if capture was
/// already logically on before the previous window expired.
fn sync_trace_capture(
    status: ghostframe_diagnostics::CaptureStatus,
    handle: &DiagnosticsHandle,
    snapshot: &Mutex<NativeDiagnosticsSnapshot>,
    reset_rings: bool,
) -> ghostframe_diagnostics::CaptureStatus {
    let active = status.mode == Mode::Capture;
    handle.set_trace_capture(active);
    if active && reset_rings {
        handle.reset_trace_rings();
        clear_snapshot_traces(snapshot);
    } else if !active {
        clear_snapshot_traces(snapshot);
    }
    status
}

/// Snake-case name for one trace event kind, matching the CLI JSON parser.
fn trace_event_kind_name(kind: TraceEventKind) -> &'static str {
    match kind {
        TraceEventKind::Ack => "ack",
        TraceEventKind::Loss => "loss",
        TraceEventKind::Retransmit => "retransmit",
        TraceEventKind::FecRepair => "fec_repair",
        TraceEventKind::FecRecovered => "fec_recovered",
        TraceEventKind::FecDeclined => "fec_declined",
        TraceEventKind::ContentRejected => "content_rejected",
    }
}

/// One flat `server_trace_records` event object, matching the CLI parser:
/// omitted `None` fields and false flags.
fn trace_event_json(event: &ServerTraceEvent) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "kind".to_string(),
        serde_json::Value::String(trace_event_kind_name(event.kind).to_string()),
    );
    object.insert("offset_us".to_string(), serde_json::json!(event.offset_us));
    if let Some(value) = event.bundle_seq {
        object.insert("bundle_seq".to_string(), serde_json::json!(value));
    }
    if let Some(value) = event.reason {
        object.insert("reason".to_string(), serde_json::json!(value));
    }
    if let Some(value) = event.block_id {
        object.insert("block_id".to_string(), serde_json::json!(value));
    }
    if let Some(value) = event.block_k {
        object.insert("block_k".to_string(), serde_json::json!(value));
    }
    if let Some(value) = event.block_r {
        object.insert("block_r".to_string(), serde_json::json!(value));
    }
    if event.late {
        object.insert("late".to_string(), serde_json::Value::Bool(true));
    }
    if event.complete {
        object.insert("complete".to_string(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(object)
}

/// Build the allowlisted diagnostics snapshot payload for the client.
///
/// Never includes hostnames, user names, paths, addresses, keysyms or
/// coordinates; adding fields here is a privacy allowlist change.
fn native_snapshot(
    snapshot: NativeDiagnosticsSnapshot,
    captured_at_ms: u64,
    version: &str,
) -> Snapshot {
    let last_input_latency = snapshot.last_input_latency.map(|latency| {
        serde_json::json!({
            "total_us": latency.total_us,
            "server_us": latency.server_us,
            "echo_source": latency.echo_source,
            "frame_seq": latency.frame_seq,
            "input_echo": latency.input_echo,
            "stages": latency.stages,
        })
    });
    let trace_samples: Vec<serde_json::Value> = snapshot
        .trace_samples
        .iter()
        .map(|sample| {
            let mut value = serde_json::json!({
                "frame_seq": sample.frame_seq,
                "input_echo": sample.input_echo,
                "echo_source": sample.echo_source,
                "total_us": sample.total_us,
                "server_us": sample.server_us,
                "stages": sample.stages,
                "captured_at_us": sample.captured_at_us,
                "presented_at_us": sample.presented_at_us,
            });
            let client = &sample.client;
            for (key, value_opt) in [
                ("client_receive_us", client.receive_us),
                ("client_decode_queue_us", client.decode_queue_us),
                ("client_decode_us", client.decode_us),
                ("client_render_us", client.render_us),
                ("client_present_us", client.present_us),
                ("client_present_latch_us", client.present_latch_us),
            ] {
                if let Some(duration) = value_opt {
                    value[key] = serde_json::json!(duration);
                }
            }
            if client.codec.as_str() != "unknown" {
                value["client_codec"] = serde_json::json!(client.codec.as_str());
            }
            if client.decoder.as_str() != "unknown" {
                value["client_decoder"] = serde_json::json!(client.decoder.as_str());
            }
            value
        })
        .collect();
    let server_trace_records: Vec<serde_json::Value> = snapshot
        .server_trace_records
        .iter()
        .map(|entry| {
            let record = &entry.record;
            let mut value = serde_json::json!({
                "frame_seq": record.frame_seq,
                "input_echo": record.input_echo,
                "echo_source": record.echo_source,
                "capture_us": record.capture_us,
                "stages": record.stages,
                "capture_done_us": record.capture_done_us,
                "analyze_us": record.analyze_us,
                "encode_us": record.encode_us,
                "pack_us": record.pack_us,
                "send_us": record.send_us,
                "bundle_seq": record.bundle_seq,
                "input_us": record.input_us,
            });
            if !entry.events.is_empty() {
                value["events"] =
                    serde_json::Value::Array(entry.events.iter().map(trace_event_json).collect());
            }
            value
        })
        .collect();
    let mut tokens = TokenTable::default();
    let recent_errors: Vec<serde_json::Value> = snapshot
        .recent_errors
        .iter()
        .map(|event| {
            serde_json::json!({
                "severity": event.severity.as_str(),
                "message": tokens.scrub_text(&event.message),
            })
        })
        .collect();
    Snapshot {
        source: "ghostframe-client".to_string(),
        captured_at_ms,
        data: serde_json::json!({
            "version": version,
            "connected": snapshot.connected,
            "supports_h264": snapshot.supports_h264,
            "wire_epoch": snapshot.wire_epoch,
            "frames_presented": snapshot.frames_presented,
            "last_input_latency": last_input_latency,
            "core_stats": {
                "samples_accepted": snapshot.core_stats.samples_accepted,
                "samples_rejected": snapshot.core_stats.samples_rejected,
            },
            "recent_errors": recent_errors,
            "trace_samples": trace_samples,
            "server_trace_records": server_trace_records,
        }),
    }
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: `libc::ucred` is a plain C struct of integers; all-zero is valid.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` is an open socket, `cred` is writable for `len` bytes
    // and `len` is a valid in/out length pointer for the duration of the call.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected SO_PEERCRED size",
        ));
    }
    Ok(cred.uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostframe_client_native::{
        InputLatency, ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
        TraceSample,
    };
    use ghostframe_diagnostics::{
        ClientStages, DEFAULT_CAPTURE_TTL_MS, Mode, TraceCodec, TraceDecoder, client_socket_path,
        ensure_socket_dir, send_unix, socket_dir,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::sync::atomic::AtomicU64;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "gf-cli-native-diag-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_trace_sample() -> TraceSample {
        TraceSample {
            frame_seq: 7,
            input_echo: 900,
            echo_source: 1,
            total_us: 1_500,
            server_us: 420,
            stages: [300, 120],
            captured_at_us: 900,
            presented_at_us: 2_400,
            client: Default::default(),
        }
    }

    fn sample_server_record() -> ServerTraceEntry {
        ServerTraceEntry {
            record: ServerTraceRecord {
                frame_seq: 7,
                input_echo: 900,
                echo_source: 1,
                capture_us: 420,
                stages: [300, 120],
                capture_done_us: Some(100),
                analyze_us: Some(80),
                encode_us: Some(240),
                pack_us: Some(10),
                send_us: Some(5),
                bundle_seq: Some(4),
                input_us: Some(33),
            },
            events: Vec::new(),
        }
    }

    fn entry_with_loss_event() -> ServerTraceEntry {
        let mut entry = sample_server_record();
        entry.events.push(ServerTraceEvent {
            kind: TraceEventKind::Loss,
            offset_us: 55,
            bundle_seq: Some(3),
            reason: Some(1),
            ..Default::default()
        });
        entry
    }

    fn sample_snapshot() -> NativeDiagnosticsSnapshot {
        NativeDiagnosticsSnapshot {
            connected: true,
            supports_h264: true,
            wire_epoch: 7,
            frames_presented: 42,
            last_input_latency: Some(InputLatency {
                total_us: 1_500,
                server_us: 420,
                echo_source: 1,
                frame_seq: 7,
                input_echo: 900,
                stages: [300, 120],
            }),
            trace_samples: vec![sample_trace_sample()],
            server_trace_records: vec![sample_server_record()],
            recent_errors: vec![ghostframe_client_native::NativeDiagnosticEvent {
                severity: ghostframe_client_native::DiagnosticSeverity::Warning,
                message: "baseline warning".to_string(),
            }],
            core_stats: ghostframe_client_native::NativeCoreStats {
                samples_accepted: 11,
                samples_rejected: 2,
            },
        }
    }

    fn test_diag() -> (Diagnostics, Arc<AtomicU64>) {
        let clock = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&clock);
        let diag = Diagnostics::with_monotonic_clock(move || tick.load(Ordering::Relaxed));
        (diag, clock)
    }

    /// Status, enable, snapshot, disable and clear behave as the server's
    /// control surface, and toggling touches only the runtime gate -- the
    /// client snapshot stays connected (there is no disconnect path here).
    #[test]
    fn control_toggle_changes_only_runtime_and_never_marks_client_disconnected() {
        let (diag, clock) = test_diag();
        let handle = DiagnosticsHandle::default();
        let snapshot = Mutex::new(sample_snapshot());
        let before = snapshot.lock().unwrap().clone();

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            1_000,
            "9.9.9-test",
            ControlRequest::Status,
        );
        assert!(response.ok && response.error.is_none());
        assert!(response.snapshot.is_none());
        let capture = response.capture.expect("status reports capture");
        assert_eq!(capture.mode, Mode::Off);
        assert_eq!(capture.window_start_ms, None);
        assert_eq!(capture.window_end_ms, None);
        assert!(!handle.is_trace_capturing());

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            2_000,
            "9.9.9-test",
            ControlRequest::Enable {
                ttl_ms: Some(5_000),
            },
        );
        assert!(response.ok);
        let capture = response.capture.expect("enable reports capture");
        assert_eq!(capture.mode, Mode::Capture);
        assert_eq!(capture.window_start_ms, Some(2_000));
        assert_eq!(capture.window_end_ms, Some(7_000));
        assert!(handle.is_trace_capturing());
        {
            let current = snapshot.lock().unwrap();
            assert_eq!(current.connected, before.connected);
            assert_eq!(current.frames_presented, before.frames_presented);
            assert_eq!(current.last_input_latency, before.last_input_latency);
            assert!(
                current.trace_samples.is_empty() && current.server_trace_records.is_empty(),
                "a fresh capture window clears stale trace rings and cached samples"
            );
        }
        // Refill the cached snapshot so the following Snapshot response still
        // exercises every allowlisted trace field.
        {
            let mut current = snapshot.lock().unwrap();
            current.trace_samples = vec![sample_trace_sample()];
            current.server_trace_records = vec![sample_server_record()];
        }

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            3_000,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        assert!(response.ok);
        let capture = response.capture.expect("snapshot reports capture");
        assert_eq!(capture.mode, Mode::Capture);
        let snap = response.snapshot.as_ref().expect("snapshot payload");
        assert_eq!(snap.source, "ghostframe-client");
        assert_eq!(snap.captured_at_ms, 3_000);
        assert_eq!(snap.data["version"], "9.9.9-test");
        assert_eq!(snap.data["connected"], true);
        assert_eq!(snap.data["supports_h264"], true);
        assert_eq!(snap.data["wire_epoch"], 7);
        assert_eq!(snap.data["frames_presented"], 42);
        assert_eq!(snap.data["last_input_latency"]["total_us"], 1_500);
        assert_eq!(snap.data["last_input_latency"]["server_us"], 420);
        assert_eq!(snap.data["last_input_latency"]["echo_source"], 1);
        assert_eq!(snap.data["last_input_latency"]["frame_seq"], 7);
        assert_eq!(snap.data["last_input_latency"]["input_echo"], 900);
        assert_eq!(snap.data["trace_samples"][0]["frame_seq"], 7);
        assert_eq!(snap.data["trace_samples"][0]["input_echo"], 900);
        assert_eq!(snap.data["trace_samples"][0]["echo_source"], 1);
        assert_eq!(snap.data["trace_samples"][0]["total_us"], 1_500);
        assert_eq!(snap.data["trace_samples"][0]["server_us"], 420);
        assert_eq!(snap.data["trace_samples"][0]["stages"][0], 300);
        assert_eq!(snap.data["trace_samples"][0]["stages"][1], 120);
        assert_eq!(snap.data["trace_samples"][0]["captured_at_us"], 900);
        assert_eq!(snap.data["trace_samples"][0]["presented_at_us"], 2_400);
        assert_eq!(snap.data["server_trace_records"][0]["frame_seq"], 7);
        assert_eq!(snap.data["server_trace_records"][0]["input_echo"], 900);
        assert_eq!(snap.data["server_trace_records"][0]["stages"][0], 300);
        assert_eq!(snap.data["server_trace_records"][0]["capture_done_us"], 100);
        assert_eq!(snap.data["server_trace_records"][0]["bundle_seq"], 4);
        assert_eq!(snap.data["server_trace_records"][0]["input_us"], 33);
        assert!(snap.data["server_trace_records"][0].get("events").is_none());

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            4_000,
            "9.9.9-test",
            ControlRequest::Disable,
        );
        assert!(response.ok);
        assert_eq!(response.capture.unwrap().mode, Mode::Off);
        assert!(!handle.is_trace_capturing());
        let after = snapshot.lock().unwrap().clone();
        assert_eq!(after.connected, before.connected);
        assert_eq!(after.frames_presented, before.frames_presented);
        assert_eq!(after.last_input_latency, before.last_input_latency);
        assert!(
            after.trace_samples.is_empty(),
            "disable clears captured trace samples"
        );
        assert!(
            after.server_trace_records.is_empty(),
            "disable clears captured server trace records"
        );

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            5_000,
            "9.9.9-test",
            ControlRequest::Clear,
        );
        assert!(response.ok);
        assert_eq!(response.capture.unwrap().mode, Mode::Off);
        assert!(snapshot.lock().unwrap().trace_samples.is_empty());
        assert!(snapshot.lock().unwrap().server_trace_records.is_empty());

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            6_000,
            "9.9.9-test",
            ControlRequest::Enable { ttl_ms: None },
        );
        let capture = response.capture.unwrap();
        assert_eq!(capture.window_end_ms, Some(6_000 + DEFAULT_CAPTURE_TTL_MS));
        assert!(handle.is_trace_capturing());

        // Expired windows report off without a disable command.
        clock.store(DEFAULT_CAPTURE_TTL_MS, Ordering::Relaxed);
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            6_000 + DEFAULT_CAPTURE_TTL_MS,
            "9.9.9-test",
            ControlRequest::Status,
        );
        assert_eq!(response.capture.unwrap().mode, Mode::Off);
        assert!(!handle.is_trace_capturing());
    }

    #[test]
    fn fresh_enable_after_expiry_resets_rings_while_extension_preserves_them() {
        let (diag, clock) = test_diag();
        let handle = DiagnosticsHandle::default();
        let snapshot = Mutex::new(sample_snapshot());

        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            1_000,
            "9.9.9-test",
            ControlRequest::Enable {
                ttl_ms: Some(1_000),
            },
        );
        assert!(response.ok);
        assert!(handle.is_trace_capturing());
        {
            let mut snap = snapshot.lock().unwrap();
            assert!(snap.trace_samples.is_empty() && snap.server_trace_records.is_empty());
            snap.trace_samples = vec![sample_trace_sample()];
            snap.server_trace_records = vec![sample_server_record()];
        }

        // Extending an unexpired window keeps the current samples.
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            1_500,
            "9.9.9-test",
            ControlRequest::Enable {
                ttl_ms: Some(2_000),
            },
        );
        assert!(response.ok);
        assert_eq!(snapshot.lock().unwrap().trace_samples.len(), 1);
        assert_eq!(snapshot.lock().unwrap().server_trace_records.len(), 1);

        // Expiry followed immediately by Enable (no intervening Status) starts
        // a new generation and must not resurrect the old rings.
        clock.store(2_000, Ordering::Relaxed);
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            3_000,
            "9.9.9-test",
            ControlRequest::Enable {
                ttl_ms: Some(1_000),
            },
        );
        assert!(response.ok);
        assert!(handle.is_trace_capturing());
        assert!(
            snapshot.lock().unwrap().trace_samples.is_empty(),
            "new window clears stale samples"
        );
        assert!(snapshot.lock().unwrap().server_trace_records.is_empty());
    }

    #[test]
    fn socket_guard_drop_interrupts_a_stalled_request() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("run");
        ensure_socket_dir(&runtime).unwrap();
        let path = client_socket_path(&runtime, std::process::id());
        let diag = Diagnostics::new(0);
        let handle = DiagnosticsHandle::default();
        let snapshot = Arc::new(Mutex::new(sample_snapshot()));
        let guard =
            spawn_native_control(&runtime, diag, handle, snapshot, "9.9.9-test".to_string())
                .unwrap();
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"{\"cmd\":\"status\"}").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        drop(guard);
        let elapsed = Instant::now().saturating_duration_since(started);
        assert!(
            elapsed < Duration::from_millis(700),
            "shutdown must interrupt an accepted partial request promptly: {elapsed:?}"
        );
        drop(stream);
    }

    /// The snapshot JSON has an explicit allowlist of keys and no host, user,
    /// path, address, keysym or coordinate fields.
    #[test]
    fn snapshot_payload_is_allowlisted_and_hides_missing_latency() {
        let diag = Diagnostics::new(0);
        let handle = DiagnosticsHandle::default();
        let snapshot = Mutex::new(NativeDiagnosticsSnapshot {
            connected: false,
            supports_h264: false,
            wire_epoch: 3,
            frames_presented: 0,
            last_input_latency: None,
            trace_samples: Vec::new(),
            server_trace_records: Vec::new(),
            recent_errors: Vec::new(),
            core_stats: ghostframe_client_native::NativeCoreStats::default(),
        });
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            1_234,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        let snap = response.snapshot.as_ref().expect("snapshot");
        let object = snap.data.as_object().expect("object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "connected",
                "core_stats",
                "frames_presented",
                "last_input_latency",
                "recent_errors",
                "server_trace_records",
                "supports_h264",
                "trace_samples",
                "version",
                "wire_epoch",
            ]
        );
        assert!(snap.data["last_input_latency"].is_null());
        assert_eq!(snap.data["trace_samples"].as_array().unwrap().len(), 0);
        assert_eq!(
            snap.data["server_trace_records"].as_array().unwrap().len(),
            0
        );
        let serialized = serde_json::to_string(&response).unwrap();
        for forbidden in [
            "hostname",
            "username",
            "path",
            "ip_address",
            "keysym",
            "coordinate",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "snapshot leaked {forbidden}: {serialized}"
            );
        }
    }

    #[test]
    fn native_snapshot_omits_absent_client_stages_and_emits_measured_fields() {
        let mut sample = sample_trace_sample();
        sample.client = ClientStages::default();
        let snap = native_snapshot(
            NativeDiagnosticsSnapshot {
                trace_samples: vec![sample],
                ..Default::default()
            },
            1_000,
            "9.9.9-test",
        );
        let absent = &snap.data["trace_samples"][0];
        assert!(absent.get("client_receive_us").is_none());
        assert!(absent.get("client_codec").is_none());

        let mut sample = sample_trace_sample();
        sample.client = ClientStages {
            receive_us: Some(120),
            decode_queue_us: Some(30),
            decode_us: Some(140),
            render_us: Some(80),
            present_us: Some(45),
            present_latch_us: Some(6),
            codec: TraceCodec::H264,
            decoder: TraceDecoder::WebCodecs,
        };
        let snap = native_snapshot(
            NativeDiagnosticsSnapshot {
                trace_samples: vec![sample],
                ..Default::default()
            },
            1_000,
            "9.9.9-test",
        );
        let present = &snap.data["trace_samples"][0];
        assert_eq!(present["client_receive_us"], 120);
        assert_eq!(present["client_decode_queue_us"], 30);
        assert_eq!(present["client_decode_us"], 140);
        assert_eq!(present["client_render_us"], 80);
        assert_eq!(present["client_present_us"], 45);
        assert_eq!(present["client_present_latch_us"], 6);
        assert_eq!(present["client_codec"], "h264");
        assert_eq!(present["client_decoder"], "webcodecs");
    }

    fn sample_trace_sample_with_client_stages() -> TraceSample {
        let mut sample = sample_trace_sample();
        sample.client = ClientStages {
            receive_us: Some(120),
            decode_queue_us: Some(30),
            decode_us: Some(140),
            render_us: Some(80),
            present_us: Some(45),
            present_latch_us: Some(6),
            codec: TraceCodec::H264,
            decoder: TraceDecoder::WebCodecs,
        };
        sample
    }

    #[test]
    fn snapshot_while_capture_off_clears_and_omits_client_stage_fields() {
        let (diag, clock) = test_diag();
        let handle = DiagnosticsHandle::default();
        let snapshot = Mutex::new(sample_snapshot());
        snapshot.lock().unwrap().trace_samples = vec![sample_trace_sample_with_client_stages()];

        // Capture starts off: even a stale cached sample must not expose
        // measured client stages in a snapshot response.
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            1_000,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        assert_eq!(response.capture.as_ref().unwrap().mode, Mode::Off);
        let snap = response.snapshot.as_ref().expect("snapshot");
        assert!(
            snap.data["trace_samples"].as_array().unwrap().is_empty(),
            "capture off exposes no client trace samples: {}",
            snap.data["trace_samples"]
        );
        let encoded = serde_json::to_string(&response).unwrap();
        for field in [
            "client_receive_us",
            "client_decode_queue_us",
            "client_decode_us",
            "client_render_us",
            "client_present_us",
            "client_present_latch_us",
            "client_codec",
            "client_decoder",
        ] {
            assert!(
                !encoded.contains(field),
                "capture off exposed {field}: {encoded}"
            );
        }

        // An enabled window returns the fields, and TTL expiry drops them.
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            2_000,
            "9.9.9-test",
            ControlRequest::Enable {
                ttl_ms: Some(1_000),
            },
        );
        assert_eq!(response.capture.unwrap().mode, Mode::Capture);
        snapshot.lock().unwrap().trace_samples = vec![sample_trace_sample_with_client_stages()];
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            2_500,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        assert_eq!(response.capture.unwrap().mode, Mode::Capture);
        let snap = response.snapshot.as_ref().expect("snapshot");
        assert_eq!(snap.data["trace_samples"][0]["client_receive_us"], 120);

        clock.store(1_000, Ordering::Relaxed);
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            4_000,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        assert_eq!(response.capture.as_ref().unwrap().mode, Mode::Off);
        assert!(!handle.is_trace_capturing());
        let snap = response.snapshot.as_ref().expect("snapshot");
        assert!(
            snap.data["trace_samples"].as_array().unwrap().is_empty(),
            "expired capture window exposes no client trace samples"
        );
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(
            !encoded.contains("client_receive_us"),
            "expired capture exposed client stages: {encoded}"
        );
    }

    #[test]
    fn peer_uid_matches_the_process_and_other_uids_are_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        let uid = current_uid();
        assert_eq!(peer_uid(&a).unwrap(), uid);
        assert!(same_uid(peer_uid(&a).unwrap(), uid));
        assert!(!same_uid(uid.wrapping_add(1), uid));
        drop(a);
        drop(b);
    }

    /// A connection whose peer uid differs is dropped before reading its
    /// request or sending a snapshot, even when it sends valid requests.
    #[test]
    fn serve_peer_never_reads_or_answers_another_uid() {
        for request in [
            ControlRequest::Enable {
                ttl_ms: Some(5_000),
            },
            ControlRequest::Snapshot,
        ] {
            let diag = Diagnostics::new(0);
            let handle = DiagnosticsHandle::default();
            let snapshot = Mutex::new(sample_snapshot());
            let (server_end, mut peer_end) = UnixStream::pair().unwrap();
            peer_end
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let line = serde_json::to_string(&request).unwrap() + "\n";
            peer_end.write_all(line.as_bytes()).unwrap();

            let our_uid = current_uid();
            serve_peer(
                server_end,
                our_uid.wrapping_add(1),
                our_uid,
                &AtomicBool::new(false),
                ControlTarget {
                    diag: &diag,
                    handle: &handle,
                    snapshot: &snapshot,
                    version: "9.9.9-test",
                },
            );

            let mut buf = [0u8; 256];
            match peer_end.read(&mut buf) {
                Ok(read) => assert_eq!(read, 0, "no response may reach another uid"),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                    ) => {}
                Err(error) => panic!("unexpected read result: {error}"),
            }
            assert_eq!(
                diag.status(0).mode,
                Mode::Off,
                "the refused peer's request must not be read or applied"
            );
            assert_eq!(*snapshot.lock().unwrap(), sample_snapshot());
        }
    }

    fn read_response_line(stream: &mut UnixStream) -> ControlResponse {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    #[test]
    fn serve_peer_same_uid_round_trips_requests() {
        let diag = Diagnostics::new(0);
        let handle = DiagnosticsHandle::default();
        let snapshot = Mutex::new(sample_snapshot());
        let (server_end, mut peer_end) = UnixStream::pair().unwrap();
        peer_end
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let request = serde_json::to_string(&ControlRequest::Snapshot).unwrap() + "\n";
        peer_end.write_all(request.as_bytes()).unwrap();
        let uid = current_uid();
        serve_peer(
            server_end,
            uid,
            uid,
            &AtomicBool::new(false),
            ControlTarget {
                diag: &diag,
                handle: &handle,
                snapshot: &snapshot,
                version: "9.9.9-test",
            },
        );
        let response = read_response_line(&mut peer_end);
        assert!(response.ok);
        let snap = response.snapshot.as_ref().expect("snapshot");
        assert_eq!(snap.source, "ghostframe-client");
        assert_eq!(snap.data["frames_presented"], 42);
        assert_eq!(
            snap.data["trace_samples"].as_array().unwrap().len(),
            0,
            "snapshot taken while capture is off cannot export stale trace samples"
        );
    }

    #[test]
    fn spawn_native_control_binds_private_socket_serves_and_cleans_up() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("run");
        ensure_socket_dir(&runtime).unwrap();
        let path = client_socket_path(&runtime, std::process::id());
        // A crashed predecessor's stale file is replaced.
        fs::write(&path, b"stale").unwrap();

        let diag = Diagnostics::new(0);
        let handle = DiagnosticsHandle::default();
        let snapshot = Arc::new(Mutex::new(sample_snapshot()));
        let guard = spawn_native_control(
            &runtime,
            diag.clone(),
            handle.clone(),
            Arc::clone(&snapshot),
            "9.9.9-test".to_string(),
        )
        .unwrap();

        let dir_meta = fs::symlink_metadata(socket_dir(&runtime)).unwrap();
        assert!(dir_meta.file_type().is_dir());
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.uid(), current_uid());

        let status = send_unix(&path, &ControlRequest::Status).unwrap();
        assert!(status.ok);
        assert_eq!(status.capture.unwrap().mode, Mode::Off);

        let enabled = send_unix(
            &path,
            &ControlRequest::Enable {
                ttl_ms: Some(2_500),
            },
        )
        .unwrap();
        assert!(enabled.ok);
        let capture = enabled.capture.unwrap();
        assert_eq!(capture.mode, Mode::Capture);
        assert_eq!(
            capture.window_end_ms,
            Some(capture.window_start_ms.unwrap() + 2_500)
        );
        assert!(handle.is_trace_capturing());
        // Seed the shared snapshot with samples for the active window so the
        // allowlisted serialization is still exercised.
        {
            let mut snap = snapshot.lock().unwrap();
            snap.trace_samples = vec![sample_trace_sample()];
            snap.server_trace_records = vec![sample_server_record()];
        }

        let snapshot_response = send_unix(&path, &ControlRequest::Snapshot).unwrap();
        assert!(snapshot_response.ok);
        let snap = snapshot_response.snapshot.as_ref().expect("snapshot");
        assert_eq!(snap.source, "ghostframe-client");
        assert!(snap.captured_at_ms > 0);
        assert_eq!(snap.data["version"], "9.9.9-test");
        assert_eq!(snap.data["connected"], true);
        assert_eq!(snap.data["supports_h264"], true);
        assert_eq!(snap.data["wire_epoch"], 7);
        assert_eq!(snap.data["frames_presented"], 42);
        assert_eq!(snap.data["trace_samples"][0]["frame_seq"], 7);
        assert_eq!(snap.data["trace_samples"].as_array().unwrap().len(), 1);
        assert_eq!(snap.data["server_trace_records"][0]["frame_seq"], 7);
        assert_eq!(
            snap.data["server_trace_records"].as_array().unwrap().len(),
            1
        );
        let serialized = serde_json::to_string(&snapshot_response).unwrap();
        assert!(
            !serialized.contains(&runtime.display().to_string()),
            "snapshot leaked the runtime path: {serialized}"
        );
        assert_eq!(*snapshot.lock().unwrap(), sample_snapshot());

        let disabled = send_unix(&path, &ControlRequest::Disable).unwrap();
        assert!(disabled.ok);
        assert_eq!(disabled.capture.unwrap().mode, Mode::Off);

        // Malformed, oversized and unterminated requests get an ok:false
        // response with no capture or snapshot.
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"not json\n").unwrap();
        let response = read_response_line(&mut stream);
        assert!(!response.ok);
        assert!(response.error.is_some());
        assert!(response.capture.is_none() && response.snapshot.is_none());

        let mut stream = UnixStream::connect(&path).unwrap();
        let mut oversized = vec![b'a'; MAX_REQUEST_BYTES + 1];
        oversized.push(b'\n');
        stream.write_all(&oversized).unwrap();
        let response = read_response_line(&mut stream);
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("request too large"));
        assert!(response.snapshot.is_none());

        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"{\"cmd\":\"status\"}").unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let response = read_response_line(&mut stream);
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unterminated request"));
        assert!(response.snapshot.is_none());

        drop(guard);
        assert!(
            fs::symlink_metadata(&path).is_err(),
            "the socket must be removed when the guard drops"
        );
    }
    #[test]
    fn native_snapshot_scrubs_error_messages_and_exposes_core_stats() {
        let diag = Diagnostics::new(0);
        let handle = DiagnosticsHandle::default();
        let secret = concat!("/tmp", "/secret-state");
        let snapshot = Mutex::new(NativeDiagnosticsSnapshot {
            connected: true,
            supports_h264: false,
            wire_epoch: 3,
            frames_presented: 5,
            last_input_latency: None,
            trace_samples: Vec::new(),
            server_trace_records: Vec::new(),
            recent_errors: vec![ghostframe_client_native::NativeDiagnosticEvent {
                severity: ghostframe_client_native::DiagnosticSeverity::Error,
                message: format!(
                    "failed path={secret} login=barelogin node=bare-node ip=10.0.0.9 \
                     token=tskey-auth-leak123"
                ),
            }],
            core_stats: ghostframe_client_native::NativeCoreStats {
                samples_accepted: 7,
                samples_rejected: 1,
            },
        });
        let response = handle_native_request(
            &diag,
            &handle,
            &snapshot,
            500,
            "9.9.9-test",
            ControlRequest::Snapshot,
        );
        let snap = response.snapshot.expect("snapshot");
        assert_eq!(snap.data["core_stats"]["samples_accepted"], 7);
        assert_eq!(snap.data["core_stats"]["samples_rejected"], 1);
        assert_eq!(snap.data["recent_errors"][0]["severity"], "error");
        let message = snap.data["recent_errors"][0]["message"]
            .as_str()
            .expect("message");
        for leak in [
            secret,
            "barelogin",
            "bare-node",
            "10.0.0.9",
            "tskey-auth-leak123",
        ] {
            assert!(!message.contains(leak), "leaked {leak:?} in {message}");
        }
        assert!(message.contains("<PATH-"), "{message}");
        assert!(message.contains("<TOKEN-"), "{message}");
    }

    #[test]
    fn native_snapshot_serializes_server_trace_events_flat() {
        let snapshot = NativeDiagnosticsSnapshot {
            server_trace_records: vec![entry_with_loss_event()],
            ..Default::default()
        };
        let expected_entries = snapshot.server_trace_records.clone();
        let out = native_snapshot(snapshot, 1, "1.0");
        let (parsed, skipped) = crate::diagnostics::parse_server_trace_records_value(
            out.data.get("server_trace_records"),
        );
        assert_eq!(
            skipped, 0,
            "native snapshot events round-trip through the parser"
        );
        assert_eq!(parsed, expected_entries);
        assert!(out.data.get("server_trace_records").is_some());
        assert_eq!(
            out.data["server_trace_records"][0]["events"][0]["kind"],
            "loss"
        );
        assert!(out.data["server_trace_records"][0].get("record").is_none());
        assert_eq!(out.data["server_trace_records"][0]["frame_seq"], 7);
        assert_eq!(out.data["server_trace_records"][0]["input_us"], 33);
        assert_eq!(
            out.data["server_trace_records"][0]["events"][0]["offset_us"],
            55
        );
        assert_eq!(
            out.data["server_trace_records"][0]["events"][0]["bundle_seq"],
            3
        );
        assert_eq!(
            out.data["server_trace_records"][0]["events"][0]["reason"],
            1
        );
        assert!(
            out.data["server_trace_records"][0]["events"][0]
                .get("late")
                .is_none(),
            "false optional flags are omitted"
        );
        assert!(
            out.data["server_trace_records"][0]["events"][0]
                .get("block_id")
                .is_none(),
            "absent optional fields are omitted"
        );
    }
}
