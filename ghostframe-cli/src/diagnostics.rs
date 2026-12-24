// SPDX-License-Identifier: MIT OR Apache-2.0
//! `ghostframe diagnostics`: local control commands, journald parsing and
//! privacy-safe diagnostics bundle collection.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostframe_diagnostics::{
    AttrValue, Bundle, CaptureStatus, ControlRequest, ControlResponse, KeyValue, LogRecord, Metric,
    MetricKind, MetricPoint, Mode, Resource, Snapshot, TokenTable, logs_jsonl_line,
    metrics_jsonl_line, resource, send_unix, server_socket_path, socket_dir,
};
use serde_json::Value;

use crate::cli::DiagnosticsCommand;
use crate::commands::CommandError;

mod native;

pub(crate) use native::{SocketGuard, spawn_native_control};

/// Options for [`collect`].
#[derive(Debug, Clone)]
pub struct CollectOptions {
    /// Bundle output directory, or an archive path ending in `.tar.gz`.
    pub out: PathBuf,
    /// Capture TTL in milliseconds when `--duration-ms` enables capture.
    pub ttl_ms: Option<u64>,
    /// Enable capture, wait this long, snapshot, then disable automatically.
    pub duration_ms: Option<u64>,
    /// Number of recent journal lines to read.
    pub since_lines: usize,
}

/// What [`collect`] wrote and observed.
#[derive(Debug, Clone)]
pub struct CollectReport {
    pub out: PathBuf,
    pub capture: CaptureStatus,
    pub files: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Default)]
struct JournaldOutput {
    lines: Vec<String>,
    note: Option<String>,
}

/// `$XDG_RUNTIME_DIR/ghostframe`, the directory holding the local diagnostics
/// control sockets, when `XDG_RUNTIME_DIR` is absolute.
///
/// The XDG base-directory specification says a relative runtime directory is
/// invalid and must be ignored, so it yields `None` just like an unset one.
pub fn state_dir_runtime(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    runtime_base(get).map(|base| socket_dir(&base))
}

fn runtime_base(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let raw = get("XDG_RUNTIME_DIR")?;
    if raw.is_empty() || !Path::new(&raw).is_absolute() {
        return None;
    }
    Some(PathBuf::from(raw))
}

pub(crate) fn env_runtime_base() -> Option<PathBuf> {
    runtime_base(|key| std::env::var(key).ok())
}

/// Journald fields copied into log attributes, with their OTLP attribute
/// names. Everything else (`_HOSTNAME`, `_CMDLINE`, `_EXE`, `_COMM`, `_UID`,
/// `_PID`, ...) is deliberately not read.
const JOURNALD_ATTR_ALLOWLIST: &[(&str, &str)] = &[
    ("SYSLOG_IDENTIFIER", "journald.syslog_identifier"),
    ("_SYSTEMD_UNIT", "journald.systemd_unit"),
    ("_TRANSPORT", "journald.transport"),
];

/// Parse `journalctl --output=json` lines into OTLP log records.
///
/// Extracts `__REALTIME_TIMESTAMP` (microseconds), `PRIORITY`, `MESSAGE` and
/// a small attribute allowlist. Malformed lines are skipped, and every body
/// and attribute string is passed through [`TokenTable::scrub_text`].
pub fn parse_journald_json(
    lines: impl Iterator<Item = String>,
    tokens: &mut TokenTable,
) -> Vec<LogRecord> {
    let mut records = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(time_us) = obj.get("__REALTIME_TIMESTAMP").and_then(json_u64) else {
            continue;
        };
        let Some(message) = obj.get("MESSAGE").and_then(Value::as_str) else {
            continue;
        };
        let priority = obj
            .get("PRIORITY")
            .and_then(|value| match value {
                Value::String(text) => text.trim().parse::<u8>().ok(),
                Value::Number(number) => number.as_u64().and_then(|n| u8::try_from(n).ok()),
                _ => None,
            })
            .unwrap_or(6);
        let (severity_number, severity_text) = severity_for_priority(priority);
        let mut attributes = Vec::new();
        for (journal_key, attr_key) in JOURNALD_ATTR_ALLOWLIST {
            if let Some(value) = obj.get(*journal_key).and_then(Value::as_str) {
                attributes.push(KeyValue {
                    key: (*attr_key).to_string(),
                    value: AttrValue::String(tokens.scrub_text(value)),
                });
            }
        }
        records.push(LogRecord {
            time_unix_nano: time_us.saturating_mul(1000),
            severity_number,
            severity_text: severity_text.to_string(),
            body: tokens.scrub_text(message),
            attributes,
        });
    }
    records
}

fn json_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<u64>().ok())
    })
}

fn severity_for_priority(priority: u8) -> (u8, &'static str) {
    match priority {
        0..=3 => (17, "ERROR"),
        4 => (13, "WARN"),
        5..=6 => (9, "INFO"),
        7 => (5, "DEBUG"),
        _ => (9, "INFO"),
    }
}

/// Collect a diagnostics bundle using the process environment and journald.
pub fn collect(options: &CollectOptions) -> Result<CollectReport, CommandError> {
    let runtime = env_runtime_base();
    collect_with(options, runtime.as_deref(), run_journalctl)
}

fn collect_with(
    options: &CollectOptions,
    runtime_base: Option<&Path>,
    journald: impl FnOnce(usize) -> JournaldOutput,
) -> Result<CollectReport, CommandError> {
    validate_output(&options.out)?;
    let mut notes = Vec::new();
    let (server_path, client_paths) = match runtime_base {
        Some(base) => (
            Some(server_socket_path(base)),
            discover_client_sockets(base, &mut notes),
        ),
        None => {
            push_note(
                &mut notes,
                "XDG_RUNTIME_DIR is not set or not an absolute path; control sockets unavailable"
                    .to_string(),
            );
            (None, Vec::new())
        }
    };

    // When a duration is requested, enable capture on every reachable control
    // socket and remember the ones that accepted it, so the guard disables
    // exactly those on every return path (including write errors).
    let mut disable_guard = DisableGuard::default();
    if let Some(duration_ms) = options.duration_ms {
        let request = ControlRequest::Enable {
            ttl_ms: options.ttl_ms,
        };
        let mut enabled_any = false;
        if let Some(server) = &server_path {
            match send_unix(server, &request) {
                Ok(response) if response.ok => {
                    enabled_any = true;
                    disable_guard.push(server.clone());
                }
                Ok(response) => push_note(
                    &mut notes,
                    format!(
                        "server enable failed: {}",
                        response
                            .error
                            .unwrap_or_else(|| "request refused".to_string())
                    ),
                ),
                Err(error) => push_note(
                    &mut notes,
                    format!("server control socket unavailable: {error}"),
                ),
            }
        }
        for client in &client_paths {
            let name = socket_name(client);
            match send_unix(client, &request) {
                Ok(response) if response.ok => {
                    enabled_any = true;
                    disable_guard.push(client.clone());
                }
                Ok(response) => push_note(
                    &mut notes,
                    format!(
                        "{name} enable failed: {}",
                        response
                            .error
                            .unwrap_or_else(|| "request refused".to_string())
                    ),
                ),
                Err(error) => push_note(
                    &mut notes,
                    format!("{name} control socket unavailable: {error}"),
                ),
            }
        }
        if !enabled_any {
            push_note(
                &mut notes,
                "detailed capture was not enabled on any control socket".to_string(),
            );
        }
        if duration_ms > 0 {
            std::thread::sleep(Duration::from_millis(duration_ms));
        }
    }

    let mut server_capture: Option<CaptureStatus> = None;
    let mut server_snapshot: Option<Snapshot> = None;
    if let Some(server) = &server_path {
        match send_unix(server, &ControlRequest::Status) {
            Ok(response) if response.ok => {
                if let Some(capture) = response.capture {
                    server_capture = Some(capture);
                } else {
                    push_note(
                        &mut notes,
                        "server status response had no capture status".to_string(),
                    );
                }
            }
            Ok(response) => push_note(
                &mut notes,
                format!(
                    "server status failed: {}",
                    response
                        .error
                        .unwrap_or_else(|| "request refused".to_string())
                ),
            ),
            Err(error) => push_note(
                &mut notes,
                format!("server control socket unavailable: {error}"),
            ),
        }
        match send_unix(server, &ControlRequest::Snapshot) {
            Ok(response) if response.ok => {
                if let Some(capture) = response.capture {
                    server_capture.get_or_insert(capture);
                }
                if let Some(snapshot) = response.snapshot {
                    server_snapshot = Some(snapshot);
                } else {
                    push_note(
                        &mut notes,
                        "server snapshot response had no snapshot".to_string(),
                    );
                }
            }
            Ok(response) => push_note(
                &mut notes,
                format!(
                    "server snapshot failed: {}",
                    response
                        .error
                        .unwrap_or_else(|| "request refused".to_string())
                ),
            ),
            Err(error) => push_note(
                &mut notes,
                format!("server control socket unavailable: {error}"),
            ),
        }
    }

    let mut client_snapshot: Option<Snapshot> = None;
    let mut client_capture: Option<CaptureStatus> = None;
    for client in &client_paths {
        let name = socket_name(client);
        match send_unix(client, &ControlRequest::Snapshot) {
            Ok(response) if response.ok => {
                if let Some(capture) = response.capture {
                    client_capture.get_or_insert(capture);
                }
                match response.snapshot {
                    Some(snapshot) if client_snapshot.is_none() => {
                        client_snapshot = Some(snapshot);
                    }
                    Some(_) => push_note(
                        &mut notes,
                        format!(
                            "additional {name} snapshot ignored; bundle holds the first client snapshot"
                        ),
                    ),
                    None => push_note(
                        &mut notes,
                        format!("{name} snapshot response had no snapshot"),
                    ),
                }
            }
            Ok(response) => push_note(
                &mut notes,
                format!(
                    "{name} snapshot failed: {}",
                    response
                        .error
                        .unwrap_or_else(|| "request refused".to_string())
                ),
            ),
            Err(error) => push_note(
                &mut notes,
                format!("{name} control socket unavailable: {error}"),
            ),
        }
    }

    let journald = journald(options.since_lines);
    if let Some(note) = journald.note {
        push_note(&mut notes, note);
    }
    let mut tokens = TokenTable::default();
    let log_records = parse_journald_json(journald.lines.into_iter(), &mut tokens);

    let capture = server_capture
        .or(client_capture)
        .unwrap_or_else(off_capture_status);
    let mut bundle = Bundle::new(env!("CARGO_PKG_VERSION"), now_unix_ms(), capture.clone());
    bundle.manifest.sources.push("server".to_string());
    if client_snapshot.is_some() {
        bundle.manifest.sources.push("client".to_string());
    }
    bundle.manifest.notes = notes.clone();

    let resource = server_resource(server_snapshot.as_ref());
    if let Some(snapshot) = &server_snapshot {
        bundle.add("server/snapshot.json", snapshot_json_bytes(snapshot)?);
    }
    if let Some(snapshot) = &client_snapshot {
        bundle.add("client/snapshot.json", snapshot_json_bytes(snapshot)?);
    }
    let logs_bytes = if log_records.is_empty() {
        Vec::new()
    } else {
        let mut line = logs_jsonl_line(&resource, "ghostframe", &log_records);
        line.push('\n');
        line.into_bytes()
    };
    bundle.add("server/logs.otlp.jsonl", logs_bytes);
    let metrics_bytes = match &server_snapshot {
        Some(snapshot) => {
            let metrics = server_metrics(snapshot, &capture);
            let mut line = metrics_jsonl_line(&resource, "ghostframe", &metrics);
            line.push('\n');
            line.into_bytes()
        }
        None => Vec::new(),
    };
    bundle.add("server/metrics.otlp.jsonl", metrics_bytes);
    // Traces are assembled in a later phase; keep the entry present and empty.
    bundle.add("traces.otlp.jsonl", Vec::new());

    if is_tar_gz(&options.out) {
        bundle
            .write_tar_gz(&options.out)
            .map_err(|error| write_error(&options.out, error))?;
    } else {
        bundle
            .write_dir(&options.out)
            .map_err(|error| write_error(&options.out, error))?;
    }
    drop(disable_guard);

    let mut files = Vec::with_capacity(bundle.files.len() + 1);
    files.push("manifest.json".to_string());
    files.extend(bundle.files.keys().cloned());
    Ok(CollectReport {
        out: options.out.clone(),
        capture,
        files,
        notes,
    })
}

fn write_error(path: &Path, error: io::Error) -> CommandError {
    CommandError::Message(format!("writing {}: {error}", path.display()))
}

fn validate_output(out: &Path) -> Result<(), CommandError> {
    if is_tar_gz(out) {
        match fs::symlink_metadata(out) {
            Ok(meta) if meta.file_type().is_dir() => {
                return Err(CommandError::Message(format!(
                    "{}: output archive path is a directory",
                    out.display()
                )));
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(CommandError::Message(format!(
                    "checking {}: {error}",
                    out.display()
                )));
            }
        }
    }
    match fs::symlink_metadata(out) {
        Ok(meta) if meta.file_type().is_dir() => {
            let mut entries = fs::read_dir(out).map_err(|error| {
                CommandError::Message(format!("reading {}: {error}", out.display()))
            })?;
            if entries.next().is_some() {
                return Err(CommandError::Message(format!(
                    "{}: output directory is not empty",
                    out.display()
                )));
            }
            Ok(())
        }
        Ok(_) => Err(CommandError::Message(format!(
            "{}: output path is not a directory",
            out.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CommandError::Message(format!(
            "checking {}: {error}",
            out.display()
        ))),
    }
}

fn is_tar_gz(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".tar.gz"))
}

fn socket_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "control socket".to_string())
}

fn push_note(notes: &mut Vec<String>, note: String) {
    if !notes.iter().any(|existing| existing == &note) {
        notes.push(note);
    }
}

fn discover_client_sockets(runtime_base: &Path, notes: &mut Vec<String>) -> Vec<PathBuf> {
    let dir = socket_dir(runtime_base);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            push_note(
                notes,
                format!("could not read control socket directory: {error}"),
            );
            return Vec::new();
        }
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("client-") && name.ends_with(".sock") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    paths
}

fn snapshot_json_bytes(snapshot: &Snapshot) -> Result<Vec<u8>, CommandError> {
    let mut bytes = serde_json::to_vec_pretty(snapshot)
        .map_err(|error| CommandError::Message(format!("serializing snapshot: {error}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn off_capture_status() -> CaptureStatus {
    CaptureStatus {
        mode: Mode::Off,
        window_start_ms: None,
        window_end_ms: None,
        generation: 0,
    }
}

fn server_resource(snapshot: Option<&Snapshot>) -> Resource {
    let mut attributes = Vec::new();
    if let Some(snapshot) = snapshot {
        if let Some(version) = snapshot.data.get("version").and_then(Value::as_str) {
            attributes.push(KeyValue {
                key: "service.version".to_string(),
                value: AttrValue::String(version.to_string()),
            });
        }
        if let Some(epoch) = snapshot.data.get("wire_epoch").and_then(value_to_i64) {
            attributes.push(KeyValue {
                key: "ghostframe.wire_epoch".to_string(),
                value: AttrValue::Int(epoch),
            });
        }
    }
    resource("ghostframe-server", &attributes)
}

fn value_to_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
}

struct ServerMetricSpec {
    field: &'static str,
    name: &'static str,
    kind: MetricKind,
    unit: &'static str,
    description: &'static str,
}

const SERVER_METRIC_SPECS: &[ServerMetricSpec] = &[
    ServerMetricSpec {
        field: "connected_sessions",
        name: "ghostframe.connected_sessions",
        kind: MetricKind::Gauge,
        unit: "1",
        description: "Connected sessions",
    },
    ServerMetricSpec {
        field: "bwe_bitrate_bps",
        name: "ghostframe.bwe_bitrate_bps",
        kind: MetricKind::Gauge,
        unit: "bit/s",
        description: "Bandwidth estimate",
    },
    ServerMetricSpec {
        field: "capacity_bps",
        name: "ghostframe.capacity_bps",
        kind: MetricKind::Gauge,
        unit: "bit/s",
        description: "Tracked path capacity",
    },
    ServerMetricSpec {
        field: "send_errs",
        name: "ghostframe.send_errs",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Send errors",
    },
    ServerMetricSpec {
        field: "emitter_loss_path_resends",
        name: "ghostframe.emitter_loss_path_resends",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Loss-path retransmissions",
    },
    ServerMetricSpec {
        field: "emitter_retransmit_attempts",
        name: "ghostframe.emitter_retransmit_attempts",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Retransmission attempts",
    },
    ServerMetricSpec {
        field: "emitter_ack_hit",
        name: "ghostframe.emitter_ack_hit",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Emitter ACK cache hits",
    },
    ServerMetricSpec {
        field: "emitter_nack_hit",
        name: "ghostframe.emitter_nack_hit",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Emitter NACK cache hits",
    },
    ServerMetricSpec {
        field: "h264_stalled",
        name: "ghostframe.h264_stalled",
        kind: MetricKind::Gauge,
        unit: "1",
        description: "Whether the H.264 bridge is stalled (0 or 1)",
    },
    ServerMetricSpec {
        field: "h264_frame_acks_received",
        name: "ghostframe.h264_frame_acks_received",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "H.264 frame acknowledgements received",
    },
    ServerMetricSpec {
        field: "transport_cwnd",
        name: "ghostframe.transport_cwnd",
        kind: MetricKind::Gauge,
        unit: "1",
        description: "Transport congestion window",
    },
    ServerMetricSpec {
        field: "transport_lost_packets",
        name: "ghostframe.transport_lost_packets",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Packets judged lost by the transport",
    },
    ServerMetricSpec {
        field: "probes_completed",
        name: "ghostframe.probes_completed",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Completed bandwidth probes",
    },
    ServerMetricSpec {
        field: "probes_abandoned",
        name: "ghostframe.probes_abandoned",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Abandoned bandwidth probes",
    },
    ServerMetricSpec {
        field: "ack_latency_count",
        name: "ghostframe.ack_latency_count",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "ACK-arrival latency samples",
    },
    ServerMetricSpec {
        field: "queued_ack_latency_count",
        name: "ghostframe.queued_ack_latency_count",
        kind: MetricKind::SumMonotonic,
        unit: "1",
        description: "Queued ACK-latency samples",
    },
];

fn server_metrics(snapshot: &Snapshot, capture: &CaptureStatus) -> Vec<Metric> {
    let time_unix_nano = snapshot.captured_at_ms.saturating_mul(1_000_000);
    let start_unix_nano = capture
        .window_start_ms
        .map(|ms| ms.saturating_mul(1_000_000));
    let mut metrics = Vec::new();
    for spec in SERVER_METRIC_SPECS {
        let Some(raw) = snapshot.data.get(spec.field) else {
            continue;
        };
        let value = if spec.field == "h264_stalled" {
            raw.as_bool().map(|stalled| if stalled { 1.0 } else { 0.0 })
        } else {
            raw.as_f64()
                .or_else(|| raw.as_u64().map(|n| n as f64))
                .or_else(|| raw.as_i64().map(|n| n as f64))
        };
        let Some(value) = value else {
            continue;
        };
        let start = match spec.kind {
            MetricKind::SumMonotonic => start_unix_nano,
            MetricKind::Gauge => None,
        };
        metrics.push(Metric {
            name: spec.name.to_string(),
            unit: spec.unit.to_string(),
            description: spec.description.to_string(),
            kind: spec.kind,
            points: vec![MetricPoint {
                attributes: Vec::new(),
                time_unix_nano,
                start_unix_nano: start,
                value,
            }],
        });
    }
    metrics
}

#[derive(Default)]
struct DisableGuard {
    sockets: Vec<PathBuf>,
}

impl DisableGuard {
    fn push(&mut self, socket: PathBuf) {
        if !self.sockets.contains(&socket) {
            self.sockets.push(socket);
        }
    }
}

impl Drop for DisableGuard {
    fn drop(&mut self) {
        for socket in &self.sockets {
            let _ = send_unix(socket, &ControlRequest::Disable);
        }
    }
}

fn run_journalctl(since_lines: usize) -> JournaldOutput {
    let lines_arg = format!("--lines={since_lines}");
    let output = match Command::new("journalctl")
        .args([
            "--no-pager",
            "--user",
            "--unit",
            "ghostframe-server.service",
            "--output=json",
            &lines_arg,
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            return JournaldOutput {
                lines: Vec::new(),
                note: Some(format!("journalctl could not run: {}", error.kind())),
            };
        }
    };
    if !output.status.success() {
        return JournaldOutput {
            lines: Vec::new(),
            note: Some(format!("journalctl failed ({})", output.status)),
        };
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    JournaldOutput {
        lines: stdout.lines().map(str::to_owned).collect(),
        note: None,
    }
}

/// Run a `ghostframe diagnostics` subcommand.
pub fn run(command: DiagnosticsCommand) -> Result<(), CommandError> {
    match command {
        DiagnosticsCommand::Status => control_command(ControlRequest::Status),
        DiagnosticsCommand::Enable { ttl_ms } => control_command(ControlRequest::Enable { ttl_ms }),
        DiagnosticsCommand::Disable => control_command(ControlRequest::Disable),
        DiagnosticsCommand::Clear => control_command(ControlRequest::Clear),
        DiagnosticsCommand::Collect {
            out,
            ttl_ms,
            duration_ms,
            since_lines,
        } => {
            let report = collect(&CollectOptions {
                out,
                ttl_ms,
                duration_ms,
                since_lines,
            })?;
            println!("wrote diagnostics bundle to {}", report.out.display());
            for note in &report.notes {
                println!("note: {note}");
            }
            Ok(())
        }
    }
}

fn control_command(request: ControlRequest) -> Result<(), CommandError> {
    let base = env_runtime_base().ok_or_else(|| {
        CommandError::Message(
            "XDG_RUNTIME_DIR is not set or not an absolute path; cannot locate diagnostics control sockets"
                .to_string(),
        )
    })?;
    let mut notes = Vec::new();
    let mut endpoints = vec![("server".to_string(), server_socket_path(&base))];
    for path in discover_client_sockets(&base, &mut notes) {
        endpoints.push((socket_name(&path), path));
    }

    let mut succeeded = 0usize;
    let mut errors = Vec::new();
    for (label, path) in endpoints {
        match send_unix(&path, &request) {
            Ok(response) if response.ok => {
                succeeded += 1;
                print_control_status(&label, &response);
            }
            Ok(response) => errors.push(format!(
                "{label}: {}",
                response
                    .error
                    .unwrap_or_else(|| "request refused".to_string())
            )),
            Err(error) => errors.push(format!("{label}: {error}")),
        }
    }
    for note in notes {
        eprintln!("ghostframe: diagnostics: {note}");
    }
    if succeeded == 0 {
        return Err(CommandError::Message(if errors.is_empty() {
            "no diagnostics control socket available (is ghostframe-server running?)".to_string()
        } else {
            errors.join("; ")
        }));
    }
    for error in errors {
        eprintln!("ghostframe: diagnostics: {error}");
    }
    Ok(())
}

fn print_control_status(label: &str, response: &ControlResponse) {
    match &response.capture {
        Some(status) => println!(
            "{label}: mode={} window_start_ms={} window_end_ms={} generation={}",
            mode_name(status.mode),
            option_ms(status.window_start_ms),
            option_ms(status.window_end_ms),
            status.generation
        ),
        None => println!("{label}: ok"),
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "off",
        Mode::Capture => "capture",
    }
}

fn option_ms(value: Option<u64>) -> String {
    value
        .map(|ms| ms.to_string())
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use ghostframe_diagnostics::{
        CaptureStatus, ControlRequest, ControlResponse, Manifest, Mode, Snapshot, TokenKind,
        client_socket_path, ensure_socket_dir, server_socket_path, socket_dir, write_response,
    };
    use std::fs;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "gf-cli-diagnostics-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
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

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        }
    }

    fn off_status() -> CaptureStatus {
        CaptureStatus {
            mode: Mode::Off,
            window_start_ms: None,
            window_end_ms: None,
            generation: 0,
        }
    }

    fn capture_status() -> CaptureStatus {
        CaptureStatus {
            mode: Mode::Capture,
            window_start_ms: Some(1000),
            window_end_ms: Some(61000),
            generation: 1,
        }
    }

    struct MockEndpoint {
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<ControlRequest>>>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockEndpoint {
        fn start(path: &Path, role: &'static str, initial: CaptureStatus) -> Self {
            let listener = UnixListener::bind(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop_thread = stop.clone();
            let reqs = requests.clone();
            let handle = std::thread::spawn(move || {
                let mut capture = initial;
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut line = String::new();
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            if reader.read_line(&mut line).is_err() {
                                continue;
                            }
                            let Ok(req) = serde_json::from_str::<ControlRequest>(line.trim())
                            else {
                                continue;
                            };
                            reqs.lock().unwrap().push(req.clone());
                            let resp = match req {
                                ControlRequest::Status => ControlResponse {
                                    ok: true,
                                    capture: Some(capture.clone()),
                                    snapshot: None,
                                    error: None,
                                },
                                ControlRequest::Enable { ttl_ms } => {
                                    let ttl = ttl_ms.filter(|v| *v > 0).unwrap_or(60_000);
                                    capture = CaptureStatus {
                                        mode: Mode::Capture,
                                        window_start_ms: Some(1000),
                                        window_end_ms: Some(1000 + ttl),
                                        generation: capture.generation + 1,
                                    };
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::Disable | ControlRequest::Clear => {
                                    capture = CaptureStatus {
                                        mode: Mode::Off,
                                        window_start_ms: None,
                                        window_end_ms: None,
                                        generation: capture.generation + 1,
                                    };
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::Snapshot => ControlResponse {
                                    ok: true,
                                    capture: Some(capture.clone()),
                                    snapshot: Some(match role {
                                        "server" => Snapshot {
                                            source: "ghostframe-server".into(),
                                            captured_at_ms: 1234,
                                            data: serde_json::json!({
                                                "version": "9.9.9-test",
                                                "wire_epoch": 3,
                                                "connected_sessions": 2,
                                                "bwe_bitrate_bps": 1000,
                                                "capacity_bps": 2000,
                                                "send_errs": 5,
                                                "emitter_loss_path_resends": 1,
                                                "emitter_retransmit_attempts": 1,
                                                "emitter_ack_hit": 4,
                                                "emitter_nack_hit": 1,
                                                "h264_stalled": false,
                                                "h264_frame_acks_received": 0,
                                                "transport_cwnd": 10,
                                                "transport_lost_packets": 1,
                                                "probes_completed": 2,
                                                "probes_abandoned": 1,
                                                "ack_latency_count": 3,
                                                "queued_ack_latency_count": 1,
                                                "recent_traces": []
                                            }),
                                        },
                                        _ => Snapshot {
                                            source: "ghostframe-client".into(),
                                            captured_at_ms: 1234,
                                            data: serde_json::json!({
                                                "connected": true,
                                                "frames_presented": 7
                                            }),
                                        },
                                    }),
                                    error: None,
                                },
                            };
                            let _ = write_response(&mut stream, &resp);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                stop,
                requests,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> Vec<ControlRequest> {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockEndpoint {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn bind_server(runtime: &Path, initial: CaptureStatus) -> MockEndpoint {
        ensure_socket_dir(runtime).unwrap();
        MockEndpoint::start(&server_socket_path(runtime), "server", initial)
    }

    fn journald_line(message: &str) -> String {
        serde_json::json!({
            "__REALTIME_TIMESTAMP": "1700000000000000",
            "PRIORITY": "6",
            "MESSAGE": message,
            "SYSLOG_IDENTIFIER": "ghostframe-server /home/alice/id",
            "_HOSTNAME": "secret-host",
            "_CMDLINE": "/usr/bin/ghostframe --secret",
            "_EXE": "/usr/bin/secret-exe",
            "_COMM": "secret-comm",
            "_UID": "4111",
            "_PID": "987654321"
        })
        .to_string()
    }

    #[test]
    fn state_dir_runtime_uses_absolute_xdg_runtime_dir_only() {
        assert_eq!(
            state_dir_runtime(lookup(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            Some(PathBuf::from("/run/user/1000/ghostframe"))
        );
        assert_eq!(
            state_dir_runtime(lookup(&[("XDG_RUNTIME_DIR", "run/user/1000")])),
            None
        );
        assert_eq!(state_dir_runtime(lookup(&[("XDG_RUNTIME_DIR", "")])), None);
        assert_eq!(state_dir_runtime(lookup(&[])), None);
    }

    #[test]
    fn cli_diagnostics_subcommands_parse() {
        use crate::cli::{Cli, Command, DiagnosticsCommand};

        let cli = Cli::try_parse_from(["ghostframe", "diagnostics", "status"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Command::Diagnostics {
                command: DiagnosticsCommand::Status
            }
        ));

        let cli = Cli::try_parse_from(["ghostframe", "diagnostics", "enable", "--ttl-ms", "5000"])
            .unwrap();
        match cli.cmd {
            Command::Diagnostics {
                command: DiagnosticsCommand::Enable { ttl_ms },
            } => assert_eq!(ttl_ms, Some(5000)),
            _ => panic!("wrong subcommand"),
        }

        assert!(matches!(
            Cli::try_parse_from(["ghostframe", "diagnostics", "disable"])
                .unwrap()
                .cmd,
            Command::Diagnostics {
                command: DiagnosticsCommand::Disable
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["ghostframe", "diagnostics", "clear"])
                .unwrap()
                .cmd,
            Command::Diagnostics {
                command: DiagnosticsCommand::Clear
            }
        ));

        let cli = Cli::try_parse_from([
            "ghostframe",
            "diagnostics",
            "collect",
            "--out",
            "/tmp/bundle.tar.gz",
            "--ttl-ms",
            "1000",
            "--duration-ms",
            "250",
            "--since-lines",
            "42",
        ])
        .unwrap();
        match cli.cmd {
            Command::Diagnostics {
                command:
                    DiagnosticsCommand::Collect {
                        out,
                        ttl_ms,
                        duration_ms,
                        since_lines,
                    },
            } => {
                assert_eq!(out, PathBuf::from("/tmp/bundle.tar.gz"));
                assert_eq!(ttl_ms, Some(1000));
                assert_eq!(duration_ms, Some(250));
                assert_eq!(since_lines, 42);
            }
            _ => panic!("wrong subcommand"),
        }

        assert!(
            Cli::try_parse_from(["ghostframe", "diagnostics", "collect"]).is_err(),
            "collect must require --out"
        );
    }

    #[test]
    fn parse_journald_json_redacts_allowlisted_attrs_and_skips_malformed() {
        let lines = vec![
            journald_line("h264 stats total_us=1234"),
            serde_json::json!({
                "__REALTIME_TIMESTAMP": "1700000000000001",
                "PRIORITY": "3",
                "MESSAGE": "path=/home/alice/x key=tskey-auth-abc"
            })
            .to_string(),
            serde_json::json!({
                "__REALTIME_TIMESTAMP": "1700000000000002",
                "PRIORITY": "4",
                "MESSAGE": "warn key=tskey-auth-abc"
            })
            .to_string(),
            "not json".to_string(),
            serde_json::json!({
                "__REALTIME_TIMESTAMP": "not-a-number",
                "PRIORITY": "6",
                "MESSAGE": "bad timestamp"
            })
            .to_string(),
            "[\"array\"]".to_string(),
        ];
        let mut tokens = TokenTable::default();
        let records = parse_journald_json(lines.into_iter(), &mut tokens);
        assert_eq!(records.len(), 3);

        assert_eq!(records[0].time_unix_nano, 1_700_000_000_000_000_000);
        assert_eq!(records[0].severity_number, 9);
        assert_eq!(records[0].severity_text, "INFO");
        assert!(
            records[0].body.contains("total_us=1234"),
            "{:?}",
            records[0].body
        );
        assert_eq!(records[1].severity_number, 17);
        assert_eq!(records[1].severity_text, "ERROR");
        assert_eq!(records[2].severity_number, 13);
        assert_eq!(records[2].severity_text, "WARN");
        assert!(records[1].body.contains("<PATH-"), "{}", records[1].body);
        assert!(records[1].body.contains("<TOKEN-"), "{}", records[1].body);
        let token = tokens.token(TokenKind::Token, "tskey-auth-abc");
        assert!(records[2].body.contains(&token), "{}", records[2].body);

        let serialized = serde_json::to_string(&records).unwrap();
        for leak in [
            "secret-host",
            "/usr/bin/ghostframe",
            "/usr/bin/secret-exe",
            "secret-comm",
            "4111",
            "987654321",
            "/home/alice",
            "tskey-auth-abc",
        ] {
            assert!(
                !serialized.contains(leak),
                "leaked {leak:?} in {serialized}"
            );
        }
    }

    #[test]
    fn collect_duration_enables_snapshots_metrics_and_disables() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: Some(5000),
            duration_ms: Some(0),
            since_lines: 42,
        };
        let report = collect_with(&opts, Some(&runtime), |n| {
            assert_eq!(n, 42);
            JournaldOutput {
                lines: vec![journald_line("h264 stats /home/alice/x key=tskey-auth-abc")],
                note: None,
            }
        })
        .unwrap();
        let requests = server.finish();
        assert_eq!(
            requests.first(),
            Some(&ControlRequest::Enable { ttl_ms: Some(5000) })
        );
        assert!(requests.contains(&ControlRequest::Status));
        assert!(requests.contains(&ControlRequest::Snapshot));
        assert_eq!(requests.last(), Some(&ControlRequest::Disable));

        assert_eq!(report.out, out);
        assert_eq!(report.capture.mode, Mode::Capture);
        assert_eq!(report.capture.window_start_ms, Some(1000));
        assert_eq!(report.capture.window_end_ms, Some(6000));

        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.capture.mode, Mode::Capture);
        assert_eq!(manifest.sources, vec!["server"]);
        assert!(manifest.notes.is_empty(), "{:?}", manifest.notes);
        let paths: Vec<_> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"server/snapshot.json"), "{paths:?}");
        assert!(paths.contains(&"server/logs.otlp.jsonl"), "{paths:?}");
        assert!(paths.contains(&"server/metrics.otlp.jsonl"), "{paths:?}");
        assert!(paths.contains(&"traces.otlp.jsonl"), "{paths:?}");
        assert!(!paths.contains(&"client/snapshot.json"), "{paths:?}");
        assert!(fs::read(out.join("traces.otlp.jsonl")).unwrap().is_empty());

        let snapshot: Snapshot =
            serde_json::from_slice(&fs::read(out.join("server/snapshot.json")).unwrap()).unwrap();
        assert_eq!(snapshot.source, "ghostframe-server");
        assert_eq!(snapshot.data["connected_sessions"], 2);

        let logs = fs::read_to_string(out.join("server/logs.otlp.jsonl")).unwrap();
        for leak in ["secret-host", "/home/alice", "tskey-auth-abc"] {
            assert!(!logs.contains(leak), "leaked {leak:?} in {logs}");
        }
        let logs_json: Value = serde_json::from_str(logs.trim()).unwrap();
        let resource_logs = &logs_json["resourceLogs"][0];
        let resource_attrs = resource_logs["resource"]["attributes"].as_array().unwrap();
        assert!(resource_attrs.iter().any(|a| {
            a["key"] == "service.name" && a["value"]["stringValue"] == "ghostframe-server"
        }));
        assert!(resource_attrs.iter().any(|a| {
            a["key"] == "service.version" && a["value"]["stringValue"] == "9.9.9-test"
        }));
        assert!(
            resource_attrs
                .iter()
                .any(|a| { a["key"] == "ghostframe.wire_epoch" && a["value"]["intValue"] == "3" })
        );
        let record = &resource_logs["scopeLogs"][0]["logRecords"][0];
        assert_eq!(record["severityNumber"], 9);
        assert_eq!(record["severityText"], "INFO");
        let body = record["body"]["stringValue"].as_str().unwrap();
        assert!(!body.contains("/home/alice") && !body.contains("tskey-auth-abc"));

        let metrics = fs::read_to_string(out.join("server/metrics.otlp.jsonl")).unwrap();
        let metrics_json: Value = serde_json::from_str(metrics.trim()).unwrap();
        let rm = &metrics_json["resourceMetrics"][0];
        let metric_list = rm["scopeMetrics"][0]["metrics"].as_array().unwrap();
        let connected = metric_list
            .iter()
            .find(|m| m["name"] == "ghostframe.connected_sessions")
            .unwrap();
        assert_eq!(connected["gauge"]["dataPoints"][0]["asDouble"], 2.0);
        assert_eq!(
            connected["gauge"]["dataPoints"][0]["timeUnixNano"],
            "1234000000"
        );
        let send_errs = metric_list
            .iter()
            .find(|m| m["name"] == "ghostframe.send_errs")
            .unwrap();
        assert_eq!(send_errs["sum"]["dataPoints"][0]["asDouble"], 5.0);
        assert_eq!(
            send_errs["sum"]["dataPoints"][0]["startTimeUnixNano"],
            "1000000000"
        );
        let metric_attrs = rm["resource"]["attributes"].as_array().unwrap();
        assert!(metric_attrs.iter().any(|a| {
            a["key"] == "service.version" && a["value"]["stringValue"] == "9.9.9-test"
        }));
        assert!(!metrics.contains("secret-host") && !metrics.contains("hostname"));
    }

    #[test]
    fn collect_plain_leaves_existing_capture_mode_unchanged() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, capture_status());
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let requests = server.finish();
        assert!(
            !requests.iter().any(|r| matches!(
                r,
                ControlRequest::Enable { .. } | ControlRequest::Disable | ControlRequest::Clear
            )),
            "plain collect must not change mode: {requests:?}"
        );
        assert!(requests.contains(&ControlRequest::Status));
        assert!(requests.contains(&ControlRequest::Snapshot));
        assert_eq!(report.capture.mode, Mode::Capture);
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.capture.mode, Mode::Capture);
        assert_eq!(manifest.capture.window_start_ms, Some(1000));
    }

    #[test]
    fn collect_missing_control_socket_notes_and_keeps_journald_fallback() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput {
            lines: vec![journald_line("server ready")],
            note: None,
        })
        .unwrap();
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("control") || n.contains("socket")),
            "missing socket must be noted: {:?}",
            report.notes
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.notes, report.notes);
        assert!(manifest.sources.iter().any(|s| s == "server"));
        assert!(!out.join("server/snapshot.json").exists());
        let logs = fs::read_to_string(out.join("server/logs.otlp.jsonl")).unwrap();
        assert!(logs.contains("server ready"));
        assert!(out.join("server/metrics.otlp.jsonl").exists());
        assert!(out.join("traces.otlp.jsonl").exists());

        // No runtime directory at all and a failing journalctl still succeed
        // with notes (bundle remains useful and uncorrupted).
        let out2 = tmp.path().join("bundle2");
        let opts2 = CollectOptions {
            out: out2.clone(),
            ..opts
        };
        let report = collect_with(&opts2, None, |_| JournaldOutput {
            lines: Vec::new(),
            note: Some("journalctl could not run: NotFound".into()),
        })
        .unwrap();
        assert!(report.notes.iter().any(|n| n.contains("XDG_RUNTIME_DIR")));
        assert!(report.notes.iter().any(|n| n.contains("journalctl")));
        assert!(out2.join("manifest.json").exists());
        assert!(
            fs::read(out2.join("server/logs.otlp.jsonl"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn collect_tar_gz_output_round_trips_and_redacts() {
        let tmp = TempDir::new();
        let out = tmp.path().join("bundle.tar.gz");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
        };
        let report = collect_with(&opts, None, |_| JournaldOutput {
            lines: vec![journald_line("path=/home/alice/x key=tskey-auth-abc")],
            note: None,
        })
        .unwrap();
        assert_eq!(report.out, out);
        assert!(out.is_file());

        let file = fs::File::open(&out).unwrap();
        let gz = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(gz);
        let mut names = Vec::new();
        let mut contents = std::collections::BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            names.push(name.clone());
            contents.insert(name, data);
        }
        assert_eq!(names[0], "manifest.json");
        let manifest: Manifest = serde_json::from_slice(&contents["manifest.json"]).unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|f| f.path == "server/logs.otlp.jsonl")
        );
        assert!(manifest.files.iter().any(|f| f.path == "traces.otlp.jsonl"));
        let logs = String::from_utf8(contents["server/logs.otlp.jsonl"].clone()).unwrap();
        assert!(!logs.contains("/home/alice") && !logs.contains("tskey-auth-abc"));
    }

    #[test]
    fn collect_refuses_non_empty_output_directory_without_side_effects() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let out = tmp.path().join("bundle");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), b"keep me").unwrap();
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: Some(0),
            since_lines: 10,
        };
        let err = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default())
            .expect_err("non-empty directory must be refused");
        assert!(err.to_string().contains("not empty"), "{err}");
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep me");
        assert!(!out.join("manifest.json").exists());
        assert!(
            server.finish().is_empty(),
            "collection must validate output before enabling capture"
        );

        // An existing non-directory path is refused for directory output too.
        let file_out = tmp.path().join("afile");
        fs::write(&file_out, b"x").unwrap();
        let opts = CollectOptions {
            out: file_out,
            ..opts
        };
        let err = collect_with(&opts, None, |_| JournaldOutput::default()).unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err}");
    }

    #[test]
    fn collect_merges_client_snapshot_and_tolerates_dead_client_socket() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let client_path = client_socket_path(&runtime, 4242);
        let client = MockEndpoint::start(&client_path, "client", capture_status());
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        assert_eq!(report.capture.mode, Mode::Off);
        let _ = server.finish();
        let client_requests = client.finish();
        assert!(client_requests.contains(&ControlRequest::Snapshot));
        assert!(
            !client_requests
                .iter()
                .any(|r| matches!(r, ControlRequest::Enable { .. } | ControlRequest::Disable))
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert!(manifest.sources.iter().any(|s| s == "client"));
        let client_snap: Snapshot =
            serde_json::from_slice(&fs::read(out.join("client/snapshot.json")).unwrap()).unwrap();
        assert_eq!(client_snap.source, "ghostframe-client");
        assert_eq!(client_snap.data["frames_presented"], 7);

        // A stale/dead client socket is a note, never a failed bundle.
        let tmp2 = TempDir::new();
        let runtime2 = tmp2.path().join("runtime");
        let _server2 = bind_server(&runtime2, off_status());
        ensure_socket_dir(&runtime2).unwrap();
        let dead_path = client_socket_path(&runtime2, 9999);
        {
            let _listener = UnixListener::bind(&dead_path).unwrap();
            fs::set_permissions(&dead_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let out2 = tmp2.path().join("bundle");
        let opts2 = CollectOptions {
            out: out2.clone(),
            ..opts
        };
        let report = collect_with(&opts2, Some(&runtime2), |_| JournaldOutput::default()).unwrap();
        assert!(
            report.notes.iter().any(|n| n.contains("client")),
            "{:?}",
            report.notes
        );
        assert!(!out2.join("client/snapshot.json").exists());
        assert!(out2.join("manifest.json").exists());
        assert_eq!(socket_dir(&runtime2), runtime2.join("ghostframe"));
    }

    #[test]
    fn collect_duration_enables_and_disables_client_sockets_too() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let client_path = client_socket_path(&runtime, 77);
        let client = MockEndpoint::start(&client_path, "client", off_status());
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out,
            ttl_ms: Some(2500),
            duration_ms: Some(0),
            since_lines: 10,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let server_requests = server.finish();
        let client_requests = client.finish();
        assert_eq!(
            server_requests.first(),
            Some(&ControlRequest::Enable { ttl_ms: Some(2500) })
        );
        assert_eq!(
            client_requests.first(),
            Some(&ControlRequest::Enable { ttl_ms: Some(2500) })
        );
        assert_eq!(client_requests.last(), Some(&ControlRequest::Disable));
        assert_eq!(report.capture.mode, Mode::Capture);
    }
}
