// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostics runtime gate, local control protocol and snapshot types.

pub mod control;
pub mod runtime;
pub mod snapshot;

pub use control::{
    ControlRequest, ControlResponse, client_socket_path, ensure_socket_dir, same_uid, send_unix,
    server_socket_path, socket_dir, write_response,
};
pub use runtime::{CaptureStatus, DEFAULT_CAPTURE_TTL_MS, Diagnostics, MAX_CAPTURE_TTL_MS, Mode};
pub use snapshot::{Snapshot, SnapshotSource};
