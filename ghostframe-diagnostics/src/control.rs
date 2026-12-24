// SPDX-License-Identifier: MIT OR Apache-2.0
//! Local same-UID Unix control protocol for diagnostics.

use crate::runtime::{CaptureStatus, CollectionLease};
use crate::snapshot::Snapshot;
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, Metadata, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long `send_unix` waits for the peer's JSON line.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for one JSON response line.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// A request sent over the local control socket.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    Enable {
        ttl_ms: Option<u64>,
    },
    /// Start or extend capture for one timed collection lease.
    BeginCollection {
        ttl_ms: Option<u64>,
    },
    /// Release one timed collection lease (never an explicit manual disable).
    EndCollection {
        lease: CollectionLease,
    },
    Disable,
    Clear,
    Snapshot,
}

/// The reply to a [`ControlRequest`]. Failures are reported with `ok = false`
/// and an `error` string rather than closing the connection abruptly.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ControlResponse {
    pub ok: bool,
    pub capture: Option<CaptureStatus>,
    /// Opaque lease id returned by [`ControlRequest::BeginCollection`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<CollectionLease>,
    /// Diagnostics runtime instance that produced this reply. A timed
    /// collector requires it to match the lease's instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<u64>,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
}

/// Same-UID predicate used on both sides of the socket (`SO_PEERCRED` on the
/// server, socket-file ownership on the client).
pub fn same_uid(peer_uid: u32, our_uid: u32) -> bool {
    peer_uid == our_uid
}

/// Directory holding all diagnostics control sockets.
pub fn socket_dir(runtime_base: &Path) -> PathBuf {
    runtime_base.join("ghostframe")
}

/// Path of the server daemon's control socket.
pub fn server_socket_path(runtime_base: &Path) -> PathBuf {
    socket_dir(runtime_base).join("server.sock")
}

/// Path of a native client process's control socket.
pub fn client_socket_path(runtime_base: &Path, pid: u32) -> PathBuf {
    socket_dir(runtime_base).join(format!("client-{pid}.sock"))
}

/// Create the socket directory with mode `0700` and verify an existing one is
/// owned by this user and is not group/other writable.
pub fn ensure_socket_dir(runtime_base: &Path) -> io::Result<PathBuf> {
    let dir = socket_dir(runtime_base);
    let our_uid = current_euid()?;
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            validate_socket_dir_metadata(&meta, our_uid)?;
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir)?;
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
            let meta = fs::symlink_metadata(&dir)?;
            validate_socket_dir_metadata(&meta, our_uid)?;
        }
        Err(e) => return Err(e),
    }
    Ok(dir)
}

/// Send one JSON request line to a local control socket and read one JSON
/// response line.
///
/// Before connecting, the socket path must be a Unix socket owned by this
/// process's effective uid with no group/other permission bits.
pub fn send_unix(path: &Path, req: &ControlRequest) -> io::Result<ControlResponse> {
    let meta = fs::symlink_metadata(path)?;
    let our_uid = current_euid()?;
    validate_socket_metadata(&meta, our_uid)?;
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    let mut request =
        serde_json::to_string(req).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    request.push('\n');
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    read_response(&mut stream)
}

/// Write one JSON response line and flush it.
pub fn write_response<W: Write>(stream: &mut W, resp: &ControlResponse) -> io::Result<()> {
    let mut line =
        serde_json::to_string(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

fn read_response(stream: &mut UnixStream) -> io::Result<ControlResponse> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut limited = (&mut reader).take((MAX_RESPONSE_BYTES + 1) as u64);
    let read = limited.read_line(&mut line)?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty control response",
        ));
    }
    if line.len() > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control response too large",
        ));
    }
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated control response",
        ));
    }
    serde_json::from_str(line.trim_end()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn validate_socket_metadata(meta: &Metadata, our_uid: u32) -> io::Result<()> {
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control path is not a Unix socket",
        ));
    }
    if !same_uid(meta.uid(), our_uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control socket is owned by another user",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "control socket is group/other accessible",
        ));
    }
    Ok(())
}

fn validate_socket_dir_metadata(meta: &Metadata, our_uid: u32) -> io::Result<()> {
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket directory path is not a directory",
        ));
    }
    if !same_uid(meta.uid(), our_uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket directory is owned by another user",
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket directory is group/other writable",
        ));
    }
    Ok(())
}

fn current_euid() -> io::Result<u32> {
    let status = fs::read_to_string("/proc/self/status")?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut fields = rest.split_whitespace();
            let _real = fields.next();
            if let Some(euid) = fields.next().and_then(|v| v.parse::<u32>().ok()) {
                return Ok(euid);
            }
        }
    }
    Err(io::Error::other("could not determine effective uid"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{CaptureStatus, Mode};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = PathBuf::from("/tmp").join(format!(
                "ghostframe-diagnostics-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            fs::set_permissions(&p, Permissions::from_mode(0o700)).unwrap();
            TempDir(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
            let _ = fs::remove_file(&self.0);
        }
    }

    fn bind_socket(path: &Path) -> UnixListener {
        let listener = UnixListener::bind(path).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
        listener
    }

    #[test]
    fn control_request_json_shapes() {
        assert_eq!(
            serde_json::to_string(&ControlRequest::Enable { ttl_ms: Some(5000) }).unwrap(),
            r#"{"cmd":"enable","ttl_ms":5000}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::Status).unwrap(),
            r#"{"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::BeginCollection { ttl_ms: Some(5000) }).unwrap(),
            r#"{"cmd":"begin_collection","ttl_ms":5000}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::EndCollection {
                lease: CollectionLease {
                    instance: 42,
                    id: 7,
                }
            })
            .unwrap(),
            r#"{"cmd":"end_collection","lease":{"instance":42,"id":7}}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::Disable).unwrap(),
            r#"{"cmd":"disable"}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::Clear).unwrap(),
            r#"{"cmd":"clear"}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::Snapshot).unwrap(),
            r#"{"cmd":"snapshot"}"#
        );
        let parsed: ControlRequest =
            serde_json::from_str(r#"{"cmd":"enable","ttl_ms":5000}"#).unwrap();
        assert_eq!(parsed, ControlRequest::Enable { ttl_ms: Some(5000) });
        let parsed: ControlRequest =
            serde_json::from_str(r#"{"cmd":"begin_collection","ttl_ms":5000}"#).unwrap();
        assert_eq!(
            parsed,
            ControlRequest::BeginCollection { ttl_ms: Some(5000) }
        );
        let parsed: ControlRequest =
            serde_json::from_str(r#"{"cmd":"end_collection","lease":{"instance":42,"id":7}}"#)
                .unwrap();
        assert_eq!(
            parsed,
            ControlRequest::EndCollection {
                lease: CollectionLease {
                    instance: 42,
                    id: 7,
                }
            }
        );
    }

    #[test]
    fn same_uid_compares_ids() {
        assert!(same_uid(1000, 1000));
        assert!(!same_uid(1000, 1001));
        assert!(!same_uid(0, 1));
    }

    #[test]
    fn ensure_socket_dir_creates_private_directory_and_paths() {
        let tmp = TempDir::new();
        let base = tmp.path().join("run");
        fs::create_dir_all(&base).unwrap();
        let dir = ensure_socket_dir(&base).unwrap();
        assert_eq!(dir, base.join("ghostframe"));
        assert_eq!(dir, socket_dir(&base));
        let meta = fs::symlink_metadata(&dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.mode() & 0o777, 0o700);
        assert_eq!(
            server_socket_path(&base),
            base.join("ghostframe/server.sock")
        );
        assert_eq!(
            client_socket_path(&base, 4242),
            base.join("ghostframe/client-4242.sock")
        );
        // Calling again on the private directory succeeds.
        assert_eq!(ensure_socket_dir(&base).unwrap(), dir);
    }

    #[test]
    fn ensure_socket_dir_rejects_group_or_other_writable_directory() {
        let tmp = TempDir::new();
        let base = tmp.path().join("run");
        let dir = base.join("ghostframe");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
        let err = ensure_socket_dir(&base).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn send_unix_round_trip() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("control.sock");
        let listener = bind_socket(&sock);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let req: ControlRequest = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req, ControlRequest::Enable { ttl_ms: Some(5000) });
            let resp = ControlResponse {
                ok: true,
                capture: Some(CaptureStatus {
                    mode: Mode::Capture,
                    window_start_ms: Some(1),
                    window_end_ms: Some(5001),
                    generation: 1,
                }),
                lease: None,
                instance: None,
                snapshot: None,
                error: None,
            };
            write_response(&mut stream, &resp).unwrap();
        });
        let resp = send_unix(&sock, &ControlRequest::Enable { ttl_ms: Some(5000) }).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.capture.unwrap().window_end_ms, Some(5001));
        assert!(resp.error.is_none());
        server.join().unwrap();
    }

    #[test]
    fn send_unix_rejects_closed_and_missing_paths() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("closed.sock");
        {
            let listener = UnixListener::bind(&sock).unwrap();
            fs::set_permissions(&sock, Permissions::from_mode(0o600)).unwrap();
            drop(listener);
        }
        assert!(send_unix(&sock, &ControlRequest::Status).is_err());
        let missing = tmp.path().join("missing.sock");
        assert!(send_unix(&missing, &ControlRequest::Status).is_err());
    }

    #[test]
    fn send_unix_refuses_group_or_other_accessible_socket_before_connecting() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("world.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        fs::set_permissions(&sock, Permissions::from_mode(0o666)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let err = send_unix(&sock, &ControlRequest::Status).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        match listener.accept() {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock),
            Ok(_) => panic!("send_unix connected to an unsafe socket"),
        }
    }

    #[test]
    fn socket_validation_refuses_another_owner() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("owned.sock");
        let _listener = bind_socket(&sock);
        let meta = fs::symlink_metadata(&sock).unwrap();
        let our_uid = meta.uid();
        assert!(validate_socket_metadata(&meta, our_uid).is_ok());
        let err = validate_socket_metadata(&meta, our_uid.wrapping_add(1)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn send_unix_rejects_invalid_json_and_unterminated_response() {
        let tmp = TempDir::new();

        let sock = tmp.path().join("garbage.sock");
        let listener = bind_socket(&sock);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let _ = stream.write_all(b"not json\n");
        });
        let err = send_unix(&sock, &ControlRequest::Status).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();

        let sock = tmp.path().join("unterminated.sock");
        let listener = bind_socket(&sock);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let _ = stream.write_all(br#"{"ok":true}"#);
        });
        let err = send_unix(&sock, &ControlRequest::Status).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();
    }

    #[test]
    fn send_unix_rejects_oversized_response() {
        let tmp = TempDir::new();
        let sock = tmp.path().join("huge.sock");
        let listener = bind_socket(&sock);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut payload = vec![b'x'; MAX_RESPONSE_BYTES + 64];
            payload.push(b'\n');
            let _ = stream.write_all(&payload);
        });
        let err = send_unix(&sock, &ControlRequest::Status).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();
    }
}
