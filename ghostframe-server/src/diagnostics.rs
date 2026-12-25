// SPDX-License-Identifier: AGPL-3.0-or-later
//! Local same-UID diagnostics control socket for `ghostframe-server`.
//!
//! Listens on `$XDG_RUNTIME_DIR/ghostframe/server.sock` (directory `0700`,
//! socket `0600`). Every connection's `SO_PEERCRED` uid must equal this
//! process's effective uid *before* any request is read or snapshot returned:
//! the daemon runs as the node owner, so local same-UID access is owner-only
//! by construction. Network-facing diagnostic paths added later must call
//! [`ghostframe_lib::AccessPolicy::allows_diagnostics`] instead.
//!
//! Requests and responses are one JSON line each. Control work runs in this
//! tokio task, never on the capture loop or the `IoBridge` event loop.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ghostframe_diagnostics::{
    ControlRequest, ControlResponse, Diagnostics, Mode, Snapshot, ensure_socket_dir, same_uid,
    server_socket_path,
};
use ghostframe_lib::DiagnosticSnapshot;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;

/// Largest request line accepted, in bytes. Control requests are tiny.
const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// Upper bound for reading a request or writing a response.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);

/// Wall-clock milliseconds since the Unix epoch, for the runtime gate and
/// `Snapshot::captured_at_ms`.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Removes the socket file when the control task ends (or is aborted), but
/// only if the path still names the inode this task bound.
struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.dev() == self.device
            && meta.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Create the private socket directory, replace a stale socket, bind
/// `server.sock` with mode `0600`, and spawn the accept loop.
pub(crate) fn spawn_server_control(
    runtime_dir: &Path,
    diag: Diagnostics,
    snapshot: Arc<Mutex<DiagnosticSnapshot>>,
    version: String,
) -> io::Result<JoinHandle<()>> {
    ensure_socket_dir(runtime_dir)?;
    let path = server_socket_path(runtime_dir);
    remove_stale_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    let bound = fs::symlink_metadata(&path)?;
    if let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    let guard = SocketGuard {
        path,
        device: bound.dev(),
        inode: bound.ino(),
    };
    Ok(tokio::spawn(async move {
        let _guard = guard;
        serve_control(listener, diag, snapshot, version).await;
    }))
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "{}: another server already owns the diagnostics control socket",
                path.display()
            ),
        )),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
        Err(error) => Err(error),
    }
}

async fn serve_control(
    listener: UnixListener,
    diag: Diagnostics,
    snapshot: Arc<Mutex<DiagnosticSnapshot>>,
    version: String,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let diag = diag.clone();
                let snapshot = snapshot.clone();
                let version = version.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_connection(stream, &diag, &snapshot, &version).await {
                        tracing::debug!(error = %e, "diagnostics control connection failed");
                    }
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "diagnostics control accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn serve_connection(
    mut stream: UnixStream,
    diag: &Diagnostics,
    snapshot: &Mutex<DiagnosticSnapshot>,
    version: &str,
) -> io::Result<()> {
    // SO_PEERCRED first: no request is read and no snapshot is returned to a
    // connection from another uid.
    let cred = stream.peer_cred()?;
    if !same_uid(cred.uid(), crate::util::euid()) {
        tracing::warn!(
            peer_uid = cred.uid(),
            "refused diagnostics control connection from another uid"
        );
        return Ok(());
    }

    let mut request_line = Vec::new();
    let read = tokio::time::timeout(CONNECTION_TIMEOUT, async {
        let mut limited = (&mut stream).take((MAX_REQUEST_BYTES + 1) as u64);
        let mut reader = BufReader::new(&mut limited);
        reader.read_until(b'\n', &mut request_line).await
    })
    .await;
    let response = match read {
        Ok(Ok(0)) => return Ok(()),
        Ok(Ok(_)) => {
            if request_line.len() > MAX_REQUEST_BYTES {
                error_response("request too large")
            } else if !request_line.ends_with(b"\n") {
                error_response("unterminated request")
            } else {
                match serde_json::from_slice::<ControlRequest>(&request_line) {
                    Ok(req) => {
                        let mut response = handle_request(diag, snapshot, now_ms(), req);
                        stamp_version(&mut response, version);
                        response
                    }
                    Err(_) => error_response("invalid request"),
                }
            }
        }
        Ok(Err(e)) => return Err(e),
        Err(_) => error_response("request timed out"),
    };

    let mut encoded =
        serde_json::to_vec(&response).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push(b'\n');
    match tokio::time::timeout(CONNECTION_TIMEOUT, async {
        stream.write_all(&encoded).await?;
        stream.flush().await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "writing diagnostics control response timed out",
        )),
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

/// Handle one decoded control request. `now_ms` is the caller's clock (wall
/// clock in the daemon, explicit in tests); the snapshot is cloned under its
/// lock and serialized after it is released.
pub(crate) fn handle_request(
    diag: &Diagnostics,
    snapshot: &Mutex<DiagnosticSnapshot>,
    now_ms: u64,
    req: ControlRequest,
) -> ControlResponse {
    let mut response = match req {
        ControlRequest::Status => {
            let capture = diag.status(now_ms);
            filter_shared_traces(snapshot, diag, now_ms);
            if capture.mode != Mode::Capture {
                clear_shared_traces(snapshot);
            }
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Enable { ttl_ms } => {
            let capture = diag.enable(now_ms, ttl_ms);
            filter_shared_traces(snapshot, diag, now_ms);
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::BeginCollection { ttl_ms } => {
            let (capture, lease) = diag.begin_collection(now_ms, ttl_ms);
            filter_shared_traces(snapshot, diag, now_ms);
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: Some(lease),
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::EndCollection { lease } => {
            let capture = diag.end_collection(now_ms, lease);
            filter_shared_traces(snapshot, diag, now_ms);
            if capture.mode != Mode::Capture {
                clear_shared_traces(snapshot);
            }
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Disable => {
            let capture = diag.disable(now_ms);
            clear_shared_traces(snapshot);
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Clear => {
            let capture = diag.clear(now_ms);
            clear_shared_traces(snapshot);
            ControlResponse {
                ok: true,
                capture: Some(capture),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            }
        }
        ControlRequest::Snapshot => {
            let capture = diag.status(now_ms);
            let mut current = snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if capture.mode != Mode::Capture {
                clear_shared_traces(snapshot);
            }
            current.filter_recent_traces(diag, now_ms);
            match serde_json::to_value(current) {
                Ok(data) => ControlResponse {
                    ok: true,
                    capture: Some(capture),
                    lease: None,
                    instance: None,
                    snapshot: Some(Snapshot {
                        source: "ghostframe-server".to_string(),
                        captured_at_ms: now_ms,
                        data,
                    }),
                    error: None,
                },
                Err(_) => ControlResponse {
                    ok: false,
                    capture: Some(capture),
                    lease: None,
                    instance: None,
                    snapshot: None,
                    error: Some("snapshot serialization failed".to_string()),
                },
            }
        }
    };
    response.instance = Some(diag.instance_id());
    stamp_version(&mut response, env!("CARGO_PKG_VERSION"));
    response
}

/// Filter cached trace records against the live capture generation under the
/// snapshot lock.
fn filter_shared_traces(snapshot: &Mutex<DiagnosticSnapshot>, diag: &Diagnostics, now_ms: u64) {
    snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter_recent_traces(diag, now_ms);
}

/// Clear cached trace records under the snapshot lock.
fn clear_shared_traces(snapshot: &Mutex<DiagnosticSnapshot>) {
    let mut guard = snapshot.lock().unwrap_or_else(|e| e.into_inner());
    guard.recent_traces.clear();
    guard.recent_trace_events_dropped = 0;
    guard.recent_traces_generation = None;
}

/// Add the server version to a snapshot response's `data`.
fn stamp_version(response: &mut ControlResponse, version: &str) {
    if let Some(snapshot) = response.snapshot.as_mut()
        && let Some(obj) = snapshot.data.as_object_mut()
    {
        obj.insert(
            "version".to_string(),
            serde_json::Value::String(version.to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostframe_diagnostics::{DEFAULT_CAPTURE_TTL_MS, Mode, send_unix, socket_dir};
    use std::os::unix::fs::FileTypeExt;

    fn shared(snapshot: DiagnosticSnapshot) -> Mutex<DiagnosticSnapshot> {
        Mutex::new(snapshot)
    }

    fn test_diag() -> (Diagnostics, Arc<std::sync::atomic::AtomicU64>) {
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tick = Arc::clone(&clock);
        let diag = Diagnostics::with_monotonic_clock(move || {
            tick.load(std::sync::atomic::Ordering::Relaxed)
        });
        (diag, clock)
    }

    #[test]
    fn handle_request_covers_status_enable_disable_clear_snapshot() {
        let (diag, clock) = test_diag();
        let snapshot = shared(DiagnosticSnapshot {
            connected_sessions: 2,
            bwe_bitrate_bps: 123_456,
            capacity_bps: 654_321,
            ..Default::default()
        });

        let r = handle_request(&diag, &snapshot, 1000, ControlRequest::Status);
        assert!(r.ok && r.error.is_none());
        let c = r.capture.expect("status reports capture");
        assert_eq!(c.mode, Mode::Off);
        assert_eq!(c.window_start_ms, None);
        assert_eq!(c.window_end_ms, None);
        assert!(r.snapshot.is_none());

        let r = handle_request(
            &diag,
            &snapshot,
            2000,
            ControlRequest::Enable { ttl_ms: Some(5000) },
        );
        assert!(r.ok);
        let c = r.capture.expect("enable reports capture");
        assert_eq!(c.mode, Mode::Capture);
        assert_eq!(c.window_start_ms, Some(2000));
        assert_eq!(c.window_end_ms, Some(7000));

        // The TTL given to enable is reflected in status.
        let r = handle_request(&diag, &snapshot, 2500, ControlRequest::Status);
        let c = r.capture.expect("status reports capture");
        assert_eq!(c.mode, Mode::Capture);
        assert_eq!(c.window_start_ms, Some(2000));
        assert_eq!(c.window_end_ms, Some(7000));

        let r = handle_request(&diag, &snapshot, 3000, ControlRequest::Snapshot);
        assert!(r.ok);
        assert_eq!(
            r.capture.expect("snapshot reports capture").mode,
            Mode::Capture
        );
        let snap = r.snapshot.expect("snapshot payload");
        assert_eq!(snap.source, "ghostframe-server");
        assert_eq!(snap.captured_at_ms, 3000);
        assert_eq!(snap.data["connected_sessions"], 2);
        assert_eq!(snap.data["bwe_bitrate_bps"], 123_456);
        assert_eq!(snap.data["capacity_bps"], 654_321);
        assert_eq!(snap.data["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(snap.data["recent_traces"], serde_json::json!([]));

        let r = handle_request(&diag, &snapshot, 4000, ControlRequest::Clear);
        assert!(r.ok);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);

        let r = handle_request(
            &diag,
            &snapshot,
            5000,
            ControlRequest::Enable { ttl_ms: None },
        );
        let c = r.capture.unwrap();
        assert_eq!(c.window_start_ms, Some(5000));
        assert_eq!(c.window_end_ms, Some(5000 + DEFAULT_CAPTURE_TTL_MS));

        let r = handle_request(&diag, &snapshot, 6000, ControlRequest::Disable);
        assert!(r.ok);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);

        // Expiry through status.
        let _ = handle_request(
            &diag,
            &snapshot,
            7000,
            ControlRequest::Enable { ttl_ms: Some(100) },
        );
        clock.store(100, std::sync::atomic::Ordering::Relaxed);
        let c = handle_request(&diag, &snapshot, 7100, ControlRequest::Status)
            .capture
            .unwrap();
        assert_eq!(c.mode, Mode::Off);
    }

    #[test]
    fn collection_release_is_bound_to_its_lease_and_generation() {
        let (diag, clock) = test_diag();
        let snapshot = shared(DiagnosticSnapshot::default());
        let first = handle_request(
            &diag,
            &snapshot,
            1_000,
            ControlRequest::BeginCollection {
                ttl_ms: Some(5_000),
            },
        );
        let old_lease = first.lease.expect("begin returns a lease");
        let old_generation = first.capture.expect("capture").generation;

        clock.store(5_000, std::sync::atomic::Ordering::Relaxed);
        let second = handle_request(
            &diag,
            &snapshot,
            6_000,
            ControlRequest::BeginCollection {
                ttl_ms: Some(5_000),
            },
        );
        let new_lease = second.lease.expect("begin returns a lease");
        let new_capture = second.capture.expect("capture");
        assert!(new_capture.generation > old_generation);
        assert_ne!(new_lease, old_lease);

        let stale = handle_request(
            &diag,
            &snapshot,
            6_100,
            ControlRequest::EndCollection { lease: old_lease },
        );
        assert_eq!(stale.capture.unwrap().mode, Mode::Capture);
        let released = handle_request(
            &diag,
            &snapshot,
            6_200,
            ControlRequest::EndCollection { lease: new_lease },
        );
        assert_eq!(released.capture.unwrap().mode, Mode::Off);
    }

    #[test]
    fn snapshot_carries_the_version_given_to_the_control_task() {
        let diag = Diagnostics::new(0);
        let snapshot = shared(DiagnosticSnapshot::default());
        let mut r = handle_request(&diag, &snapshot, 42, ControlRequest::Snapshot);
        stamp_version(&mut r, "9.9.9-test");
        assert!(r.ok);
        assert_eq!(
            r.snapshot.unwrap().data["version"],
            serde_json::Value::String("9.9.9-test".to_string())
        );
    }

    #[test]
    fn same_uid_rejects_another_uid() {
        let ours = crate::util::euid();
        assert!(same_uid(ours, ours));
        assert!(!same_uid(ours.wrapping_add(1), ours));
        assert!(!same_uid(0, 1));
    }

    async fn wait_for_socket(path: &Path) {
        for _ in 0..100 {
            if fs::symlink_metadata(path).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("control socket never appeared at {}", path.display());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_socket_is_private_same_uid_and_cleaned_up() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path();
        ensure_socket_dir(runtime).unwrap();
        let path = server_socket_path(runtime);
        // A crashed predecessor's socket (or any stale file) is replaced.
        fs::write(&path, b"stale").unwrap();

        let diag = Diagnostics::new(now_ms());
        let snapshot = Arc::new(Mutex::new(DiagnosticSnapshot {
            connected_sessions: 4,
            ..Default::default()
        }));
        let handle = spawn_server_control(
            runtime,
            diag.clone(),
            snapshot.clone(),
            "9.9.9-test".to_string(),
        )
        .unwrap();
        wait_for_socket(&path).await;

        let dir_meta = fs::symlink_metadata(socket_dir(runtime)).unwrap();
        assert!(dir_meta.file_type().is_dir());
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);

        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let p = path.clone();
        let resp = tokio::task::spawn_blocking(move || send_unix(&p, &ControlRequest::Status))
            .await
            .unwrap()
            .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.capture.unwrap().mode, Mode::Off);

        let p = path.clone();
        let (enabled, snapshot_resp) = tokio::task::spawn_blocking(move || {
            let enabled = send_unix(&p, &ControlRequest::Enable { ttl_ms: Some(2500) })?;
            let snapshot = send_unix(&p, &ControlRequest::Snapshot)?;
            Ok::<_, io::Error>((enabled, snapshot))
        })
        .await
        .unwrap()
        .unwrap();
        assert!(enabled.ok);
        let status = enabled.capture.unwrap();
        assert_eq!(status.mode, Mode::Capture);
        assert_eq!(
            status.window_end_ms,
            Some(status.window_start_ms.unwrap() + 2500)
        );
        assert!(snapshot_resp.ok);
        let snap = snapshot_resp.snapshot.unwrap();
        assert_eq!(snap.source, "ghostframe-server");
        assert_eq!(snap.data["version"], "9.9.9-test");
        assert_eq!(snap.data["connected_sessions"], 4);

        // A malformed request gets an ok:false response with a short error,
        // never a snapshot or a panic.
        let p = path.clone();
        let malformed = tokio::task::spawn_blocking(move || -> io::Result<String> {
            use std::io::{BufRead, BufReader, Write};
            let mut stream = std::os::unix::net::UnixStream::connect(&p)?;
            stream.write_all(b"not json\n")?;
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line)?;
            Ok(line)
        })
        .await
        .unwrap()
        .unwrap();
        let resp: ControlResponse = serde_json::from_str(malformed.trim()).unwrap();
        assert!(!resp.ok);
        assert!(resp.error.is_some());
        assert!(resp.capture.is_none() && resp.snapshot.is_none());

        // The socket file goes away with the task.
        handle.abort();
        let _ = handle.await;
        assert!(!path.exists(), "socket must be removed on task exit");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_control_socket_is_not_replaced_and_stale_guard_keeps_successor() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path();
        ensure_socket_dir(runtime).unwrap();
        let path = server_socket_path(runtime);
        let snapshot = || Arc::new(Mutex::new(DiagnosticSnapshot::default()));
        let first = spawn_server_control(
            runtime,
            Diagnostics::new(now_ms()),
            snapshot(),
            "first".to_string(),
        )
        .unwrap();
        wait_for_socket(&path).await;

        let second = spawn_server_control(
            runtime,
            Diagnostics::new(now_ms()),
            snapshot(),
            "second".to_string(),
        )
        .expect_err("a live control socket must not be unlinked");
        assert_eq!(second.kind(), io::ErrorKind::AddrInUse);
        assert!(fs::symlink_metadata(&path).is_ok());

        // Replace the path externally: the first task's guard must not remove
        // the successor's inode when it exits.
        fs::remove_file(&path).unwrap();
        let successor = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let successor_meta = fs::symlink_metadata(&path).unwrap();
        first.abort();
        let _ = first.await;
        let remaining = fs::symlink_metadata(&path).expect("successor socket survives");
        assert_eq!(remaining.ino(), successor_meta.ino());
        assert_eq!(remaining.dev(), successor_meta.dev());
        drop(successor);
    }

    #[test]
    fn parked_snapshot_hides_recent_traces_after_disable_clear_and_expiry() {
        use ghostframe_diagnostics::{
            ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
        };

        let (diag, clock) = test_diag();
        let record = ServerTraceRecord {
            frame_seq: 9,
            input_echo: 77,
            echo_source: 1,
            capture_us: 123,
            stages: [10, 20],
            ..Default::default()
        };
        let entry = ServerTraceEntry {
            record,
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 40,
                bundle_seq: Some(7),
                reason: Some(1),
                ..Default::default()
            }],
        };
        let snapshot = shared(DiagnosticSnapshot::default());
        let enable = handle_request(
            &diag,
            &snapshot,
            1_000,
            ControlRequest::Enable { ttl_ms: Some(500) },
        );
        let generation = enable.capture.expect("enable reports capture").generation;
        {
            let mut guard = snapshot.lock().unwrap();
            guard.recent_traces = vec![entry.clone()];
            guard.recent_trace_events_dropped = 4;
            guard.recent_traces_generation = Some(generation);
        }

        // A parked snapshot (capture loop has not refreshed it) still serves
        // the live generation's records before disable.
        let r = handle_request(&diag, &snapshot, 1_100, ControlRequest::Snapshot);
        let data = &r.snapshot.as_ref().unwrap().data;
        assert_eq!(data["recent_traces"][0]["frame_seq"], 9);
        assert!(data["recent_traces"][0].get("record").is_none());
        assert_eq!(data["recent_traces"][0]["events"][0]["kind"], "loss");
        assert_eq!(data["recent_trace_events_dropped"], 4);

        // Disable clears both the shared cache (and its dropped-event count)
        // and any snapshot rendered from it, without waiting for the capture
        // loop to run.
        let _ = handle_request(&diag, &snapshot, 1_200, ControlRequest::Disable);
        assert!(snapshot.lock().unwrap().recent_traces.is_empty());
        assert_eq!(snapshot.lock().unwrap().recent_trace_events_dropped, 0);
        let r = handle_request(&diag, &snapshot, 1_250, ControlRequest::Snapshot);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);
        assert_eq!(
            r.snapshot.as_ref().unwrap().data["recent_traces"],
            serde_json::json!([])
        );

        // Clear also drops cached records under the snapshot lock.
        let enable = handle_request(
            &diag,
            &snapshot,
            1_500,
            ControlRequest::Enable { ttl_ms: Some(500) },
        );
        let generation = enable.capture.expect("enable reports capture").generation;
        {
            let mut guard = snapshot.lock().unwrap();
            guard.recent_traces = vec![entry.clone()];
            guard.recent_trace_events_dropped = 7;
            guard.recent_traces_generation = Some(generation);
        }
        let r = handle_request(&diag, &snapshot, 1_600, ControlRequest::Clear);
        assert!(r.ok);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);
        assert!(snapshot.lock().unwrap().recent_traces.is_empty());
        assert_eq!(
            snapshot.lock().unwrap().recent_trace_events_dropped,
            0,
            "clear resets the dropped-event counter with the ring"
        );
        let r = handle_request(&diag, &snapshot, 1_650, ControlRequest::Snapshot);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);
        assert_eq!(
            r.snapshot.as_ref().unwrap().data["recent_traces"],
            serde_json::json!([])
        );

        // Re-enable with a stale cached generation and let TTL expire. A
        // Status request must clear the shared cache even before Snapshot.
        let enable = handle_request(
            &diag,
            &snapshot,
            2_000,
            ControlRequest::Enable { ttl_ms: Some(100) },
        );
        let generation = enable.capture.expect("enable reports capture").generation;
        snapshot.lock().unwrap().recent_traces = vec![entry.clone()];
        snapshot.lock().unwrap().recent_traces_generation = Some(generation);
        clock.store(100, std::sync::atomic::Ordering::Relaxed);
        let r = handle_request(&diag, &snapshot, 2_150, ControlRequest::Status);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);
        assert!(
            snapshot.lock().unwrap().recent_traces.is_empty(),
            "Status expiry clears the shared trace cache"
        );
        let r = handle_request(&diag, &snapshot, 2_150, ControlRequest::Snapshot);
        assert_eq!(r.capture.unwrap().mode, Mode::Off);
        assert_eq!(
            r.snapshot.as_ref().unwrap().data["recent_traces"],
            serde_json::json!([])
        );

        // A record from another generation (re-enable) is also dropped.
        let _ = handle_request(
            &diag,
            &snapshot,
            3_000,
            ControlRequest::Enable { ttl_ms: Some(500) },
        );
        snapshot.lock().unwrap().recent_traces = vec![entry];
        snapshot.lock().unwrap().recent_traces_generation = Some(generation);
        let r = handle_request(&diag, &snapshot, 3_100, ControlRequest::Snapshot);
        assert_eq!(
            r.snapshot.as_ref().unwrap().data["recent_traces"],
            serde_json::json!([])
        );
    }
}
