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
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ghostframe_diagnostics::{
    ControlRequest, ControlResponse, Diagnostics, Snapshot, ensure_socket_dir, same_uid,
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

/// Removes the socket file when the control task ends (or is aborted).
struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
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
    if let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    let guard = SocketGuard(path);
    Ok(tokio::spawn(async move {
        let _guard = guard;
        serve_control(listener, diag, snapshot, version).await;
    }))
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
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
        ControlRequest::Status => ControlResponse {
            ok: true,
            capture: Some(diag.status(now_ms)),
            snapshot: None,
            error: None,
        },
        ControlRequest::Enable { ttl_ms } => ControlResponse {
            ok: true,
            capture: Some(diag.enable(now_ms, ttl_ms)),
            snapshot: None,
            error: None,
        },
        ControlRequest::Disable => ControlResponse {
            ok: true,
            capture: Some(diag.disable(now_ms)),
            snapshot: None,
            error: None,
        },
        ControlRequest::Clear => ControlResponse {
            ok: true,
            capture: Some(diag.clear(now_ms)),
            snapshot: None,
            error: None,
        },
        ControlRequest::Snapshot => {
            let capture = diag.status(now_ms);
            let current = snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
            match serde_json::to_value(current) {
                Ok(data) => ControlResponse {
                    ok: true,
                    capture: Some(capture),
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
                    snapshot: None,
                    error: Some("snapshot serialization failed".to_string()),
                },
            }
        }
    };
    stamp_version(&mut response, env!("CARGO_PKG_VERSION"));
    response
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

    #[test]
    fn handle_request_covers_status_enable_disable_clear_snapshot() {
        let diag = Diagnostics::new(0);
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
        let c = handle_request(&diag, &snapshot, 7100, ControlRequest::Status)
            .capture
            .unwrap();
        assert_eq!(c.mode, Mode::Off);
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
}
