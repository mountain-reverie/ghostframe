// SPDX-License-Identifier: MIT OR Apache-2.0
//! `ghostframe diagnostics`: local control commands, journald parsing and
//! privacy-safe diagnostics bundle collection.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ghostframe_diagnostics::{
    AttrValue, Bundle, CaptureStatus, CollectionLease, ControlRequest, ControlResponse,
    DEFAULT_CAPTURE_TTL_MS, KeyValue, LogRecord, MAX_CAPTURE_TTL_MS, Metric, MetricKind,
    MetricPoint, Mode, Resource, ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, Snapshot,
    TokenTable, TraceCodec, TraceDecoder, TraceEventKind, TraceJoinStats, TraceSample,
    build_traces_with_stats, bundle_salt, logs_jsonl_line, metrics_jsonl_line, resource, send_unix,
    server_socket_path, socket_dir, traces_jsonl_line,
};
use serde_json::Value;

use crate::cli::DiagnosticsCommand;
use crate::commands::CommandError;

mod native;

pub(crate) use native::{SocketGuard, spawn_native_control};

/// Extra capture window kept after the requested collection duration so the
/// snapshot requests still read a live window.
const COLLECT_SNAPSHOT_GRACE_MS: u64 = 2_000;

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
    /// Optional saved browser/client diagnostics JSON to merge.
    pub client_json: Option<PathBuf>,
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

#[derive(Default)]
struct TraceSource {
    samples: Vec<TraceSample>,
    server_records: Vec<ServerTraceEntry>,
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
    collect_with_salt(options, runtime_base, journald, None)
}

fn collect_with_salt(
    options: &CollectOptions,
    runtime_base: Option<&Path>,
    journald: impl FnOnce(usize) -> JournaldOutput,
    fixed_salt: Option<[u8; 16]>,
) -> Result<CollectReport, CommandError> {
    validate_output(&options.out)?;
    let collection_ttl = effective_collection_ttl(options)?;
    let client_json_input = match &options.client_json {
        Some(path) => Some(load_client_json(path)?),
        None => None,
    };
    let mut notes = Vec::new();
    if let Some(input) = &client_json_input
        && input.skipped > 0
    {
        push_note(
            &mut notes,
            format!(
                "ignored {} malformed trace sample(s) in --client-json",
                input.skipped
            ),
        );
    }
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
        let request = ControlRequest::BeginCollection {
            ttl_ms: collection_ttl,
        };
        let mut enabled_any = false;
        if let Some(server) = &server_path {
            match send_unix(server, &request) {
                Ok(response) if response.ok => match (response.capture, response.lease) {
                    (Some(capture), Some(lease)) => {
                        enabled_any = true;
                        disable_guard.push(server.clone(), lease, capture.generation);
                    }
                    _ => push_note(
                        &mut notes,
                        "server enable response had no capture lease".to_string(),
                    ),
                },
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
                Ok(response) if response.ok => match (response.capture, response.lease) {
                    (Some(capture), Some(lease)) => {
                        enabled_any = true;
                        disable_guard.push(client.clone(), lease, capture.generation);
                    }
                    _ => push_note(
                        &mut notes,
                        format!("{name} enable response had no capture lease"),
                    ),
                },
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
                verify_collection_response(server, &response, disable_guard.expectation(server))?;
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
                verify_collection_response(server, &response, disable_guard.expectation(server))?;
                if let Some(capture) = response.capture {
                    // The snapshot response's status is newer than the earlier
                    // Status response; prefer it when present.
                    server_capture = Some(capture);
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
                verify_collection_response(client, &response, disable_guard.expectation(client))?;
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
    let mut trace_sources: Vec<TraceSource> = Vec::new();
    let mut server_snapshot_records: Vec<ServerTraceEntry> = Vec::new();
    let mut malformed_traces = 0usize;
    if let Some(snapshot) = &server_snapshot {
        let (records, skipped) =
            parse_server_trace_records_value(snapshot.data.get("recent_traces"));
        malformed_traces += skipped;
        merge_server_trace_records(&mut server_snapshot_records, &records);
    }
    if let Some(snapshot) = &client_snapshot {
        let (samples, skipped) = parse_trace_samples_value(
            snapshot
                .data
                .get("trace_samples")
                .or_else(|| snapshot.data.get("traces")),
        );
        malformed_traces += skipped;
        let (records, skipped) =
            parse_server_trace_records_value(snapshot.data.get("server_trace_records"));
        malformed_traces += skipped;
        let mut source = TraceSource::default();
        merge_trace_samples(&mut source.samples, &samples);
        merge_server_trace_records(&mut source.server_records, &records);
        if !source.samples.is_empty() || !source.server_records.is_empty() {
            trace_sources.push(source);
        }
    }
    if let Some(input) = &client_json_input {
        let mut source = TraceSource::default();
        merge_trace_samples(&mut source.samples, &input.samples);
        merge_server_trace_records(&mut source.server_records, &input.server_records);
        if !source.samples.is_empty() || !source.server_records.is_empty() {
            trace_sources.push(source);
        }
    }
    if malformed_traces > 0 {
        push_note(
            &mut notes,
            format!(
                "ignored {malformed_traces} malformed trace sample/record field(s) in snapshots"
            ),
        );
    }
    if client_snapshot.is_some() || client_json_input.is_some() {
        bundle.manifest.sources.push("client".to_string());
    }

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
            let metrics = server_metrics(snapshot);
            let mut line = metrics_jsonl_line(&resource, "ghostframe", &metrics);
            line.push('\n');
            line.into_bytes()
        }
        None => Vec::new(),
    };
    bundle.add("server/metrics.otlp.jsonl", metrics_bytes);

    let salt = match fixed_salt {
        Some(salt) => salt,
        None => match bundle_salt() {
            Ok(salt) => salt,
            Err(error) => {
                push_note(
                    &mut notes,
                    format!(
                        "trace ids: could not read /dev/urandom ({error}); using fallback salt"
                    ),
                );
                let bytes = bundle.manifest.created_at_ms.to_le_bytes();
                let mut salt = [0u8; 16];
                salt[..8].copy_from_slice(&bytes);
                salt[8..].copy_from_slice(&bytes);
                salt
            }
        },
    };
    let anchor_unix_nano = bundle.manifest.created_at_ms.saturating_mul(1_000_000);
    // Keep each client source's samples and server records together, and only
    // join records received over that same client session. The server's
    // snapshot ring is from the server process without a shared session id, so
    // it is never joined across processes; unpaired records are counted as
    // skipped instead of being attributed to another session.
    let mut spans = Vec::new();
    let mut trace_stats = TraceJoinStats::default();
    for (index, source) in trace_sources.iter().enumerate() {
        let mut source_salt = salt;
        if index > 0 {
            let bytes = (index as u64).to_le_bytes();
            for (slot, byte) in source_salt[12..].iter_mut().zip(bytes) {
                *slot ^= byte;
            }
        }
        let (source_spans, stats) = build_traces_with_stats(
            source_salt,
            anchor_unix_nano,
            &source.samples,
            &source.server_records,
        );
        spans.extend(source_spans);
        trace_stats.traces += stats.traces;
        trace_stats.joined += stats.joined;
        trace_stats.client_only += stats.client_only;
        trace_stats.server_only += stats.server_only;
    }
    let verified_server_keys: Vec<(u32, u32)> = trace_sources
        .iter()
        .flat_map(|source| {
            source
                .server_records
                .iter()
                .map(|entry| (entry.record.frame_seq, entry.record.input_echo))
        })
        .collect();
    let unverified_records: Vec<ServerTraceEntry> = server_snapshot_records
        .into_iter()
        .filter(|entry| {
            !verified_server_keys.contains(&(entry.record.frame_seq, entry.record.input_echo))
        })
        .collect();
    if !unverified_records.is_empty() {
        let (_, skipped) =
            build_traces_with_stats(salt, anchor_unix_nano, &[], &unverified_records);
        trace_stats.server_only += skipped.server_only;
    }
    if trace_stats.traces > 0 {
        push_note(
            &mut notes,
            format!(
                "traces: {} (joins: {}, client-only: {}, skipped server-only: {}; \
                 timeline is client-anchored with each trace ending at bundle \
                 created_at_ms={})",
                trace_stats.traces,
                trace_stats.joined,
                trace_stats.client_only,
                trace_stats.server_only,
                bundle.manifest.created_at_ms
            ),
        );
    }
    if trace_stats.server_only > 0 {
        push_note(
            &mut notes,
            format!(
                "clients_without_traces: {} server trace record(s) skipped without a client trace sample",
                trace_stats.server_only
            ),
        );
    }
    if let Some(input) = &client_json_input {
        push_note(
            &mut notes,
            format!(
                "browser diagnostics JSON merged: {} trace sample(s)",
                input.samples.len()
            ),
        );
    }
    let traces_bytes = if spans.is_empty() {
        Vec::new()
    } else {
        let trace_resource = ghostframe_diagnostics::resource("ghostframe-client", &[]);
        let mut line = traces_jsonl_line(&trace_resource, "ghostframe", &spans);
        line.push('\n');
        line.into_bytes()
    };
    bundle.add("traces.otlp.jsonl", traces_bytes);
    bundle.manifest.notes = notes.clone();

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

fn effective_collection_ttl(options: &CollectOptions) -> Result<Option<u64>, CommandError> {
    let requested = match options.ttl_ms {
        None | Some(0) => DEFAULT_CAPTURE_TTL_MS,
        Some(ttl) if ttl > MAX_CAPTURE_TTL_MS => {
            return Err(CommandError::Message(format!(
                "ttl {ttl} ms exceeds the maximum capture TTL of {MAX_CAPTURE_TTL_MS} ms"
            )));
        }
        Some(ttl) => ttl,
    };
    let Some(duration) = options.duration_ms else {
        return Ok(None);
    };
    if duration > MAX_CAPTURE_TTL_MS {
        return Err(CommandError::Message(format!(
            "duration {duration} ms exceeds the maximum capture TTL of {MAX_CAPTURE_TTL_MS} ms"
        )));
    }
    let needed = duration
        .checked_add(COLLECT_SNAPSHOT_GRACE_MS)
        .filter(|needed| *needed <= MAX_CAPTURE_TTL_MS)
        .ok_or_else(|| {
            CommandError::Message(format!(
                "duration {duration} ms plus {COLLECT_SNAPSHOT_GRACE_MS} ms snapshot grace \
                 exceeds the maximum capture TTL of {MAX_CAPTURE_TTL_MS} ms"
            ))
        })?;
    Ok(Some(requested.max(needed)))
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

/// Hard cap for an operator-supplied diagnostics JSON file (`--client-json`).
const MAX_CLIENT_JSON_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Default)]
struct ClientJsonInput {
    samples: Vec<TraceSample>,
    server_records: Vec<ServerTraceEntry>,
    skipped: usize,
}

fn load_client_json(path: &Path) -> Result<ClientJsonInput, CommandError> {
    let meta = fs::metadata(path)
        .map_err(|error| CommandError::Message(format!("reading {}: {error}", path.display())))?;
    if !meta.is_file() {
        return Err(CommandError::Message(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_CLIENT_JSON_BYTES {
        return Err(CommandError::Message(format!(
            "{}: diagnostics JSON is {} bytes, over the {MAX_CLIENT_JSON_BYTES} byte limit",
            path.display(),
            meta.len()
        )));
    }
    let bytes = fs::read(path)
        .map_err(|error| CommandError::Message(format!("reading {}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_CLIENT_JSON_BYTES {
        return Err(CommandError::Message(format!(
            "{}: diagnostics JSON is {} bytes, over the {MAX_CLIENT_JSON_BYTES} byte limit",
            path.display(),
            bytes.len()
        )));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        CommandError::Message(format!(
            "{}: invalid diagnostics JSON: {error}",
            path.display()
        ))
    })?;
    let object = value.as_object().ok_or_else(|| {
        CommandError::Message(format!(
            "{}: diagnostics JSON must be an object",
            path.display()
        ))
    })?;
    let data = object.get("data").and_then(Value::as_object);
    let field = |key: &str| {
        object
            .get(key)
            .or_else(|| data.and_then(|data| data.get(key)))
    };

    let mut input = ClientJsonInput::default();
    if let Some(traces) = field("traces").or_else(|| field("trace_samples")) {
        let array = traces.as_array().ok_or_else(|| {
            CommandError::Message(format!("{}: traces must be an array", path.display()))
        })?;
        for item in array {
            match trace_sample_from_json(item) {
                Some(sample) => input.samples.push(sample),
                None => input.skipped += 1,
            }
        }
    }
    if let Some(records) = field("server_trace_records").or_else(|| field("recent_traces")) {
        let array = records.as_array().ok_or_else(|| {
            CommandError::Message(format!(
                "{}: server_trace_records must be an array",
                path.display()
            ))
        })?;
        for item in array {
            let (entry, event_skips) = server_trace_entry_from_json(item);
            input.skipped += event_skips;
            match entry {
                Some(entry) => input.server_records.push(entry),
                None => input.skipped += 1,
            }
        }
    }
    Ok(input)
}

fn parse_trace_samples_value(value: Option<&Value>) -> (Vec<TraceSample>, usize) {
    let Some(value) = value else {
        return (Vec::new(), 0);
    };
    let Some(array) = value.as_array() else {
        return (Vec::new(), 1);
    };
    let mut samples = Vec::new();
    let mut skipped = 0usize;
    for item in array {
        match trace_sample_from_json(item) {
            Some(sample) => samples.push(sample),
            None => skipped += 1,
        }
    }
    (samples, skipped)
}

fn parse_server_trace_records_value(value: Option<&Value>) -> (Vec<ServerTraceEntry>, usize) {
    let Some(value) = value else {
        return (Vec::new(), 0);
    };
    let Some(array) = value.as_array() else {
        return (Vec::new(), 1);
    };
    let mut records = Vec::new();
    let mut skipped = 0usize;
    for item in array {
        let (entry, event_skips) = server_trace_entry_from_json(item);
        skipped += event_skips;
        match entry {
            Some(entry) => records.push(entry),
            None => skipped += 1,
        }
    }
    (records, skipped)
}

fn json_u32(value: &Value) -> Option<u32> {
    json_u64(value).and_then(|number| u32::try_from(number).ok())
}

fn json_u16(value: &Value) -> Option<u16> {
    json_u64(value).and_then(|number| u16::try_from(number).ok())
}

fn json_u8(value: &Value) -> Option<u8> {
    json_u64(value).and_then(|number| u8::try_from(number).ok())
}

fn parse_stages_value(value: &Value) -> Option<[u32; 2]> {
    match value {
        Value::Array(items) if items.len() == 2 => {
            Some([json_u32(&items[0])?, json_u32(&items[1])?])
        }
        _ => None,
    }
}

fn trace_sample_from_json(value: &Value) -> Option<TraceSample> {
    let object = value.as_object()?;
    let frame_seq = json_u32(object.get("frame_seq")?)?;
    let input_echo = json_u32(object.get("input_echo")?)?;
    let total_us = json_u32(object.get("total_us")?)?;
    let server_us = json_u32(object.get("server_us")?)?;
    let echo_source = match object.get("echo_source") {
        None | Some(Value::Null) => 0,
        Some(value) => json_u8(value)?,
    };
    let stages = match object.get("stages") {
        None | Some(Value::Null) => [0, 0],
        Some(value) => parse_stages_value(value)?,
    };
    let opt_time = |key: &str| -> Option<u64> {
        match object.get(key) {
            None | Some(Value::Null) => Some(0),
            Some(value) => json_u64(value),
        }
    };
    let opt_u32 = |key: &str| -> Option<Option<u32>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(json_u32(value)?)),
        }
    };
    let codec = match object.get("client_codec") {
        None | Some(Value::Null) => TraceCodec::Unknown,
        Some(Value::String(s)) => TraceCodec::from_str(s)?,
        Some(_) => return None,
    };
    let decoder = match object.get("client_decoder") {
        None | Some(Value::Null) => TraceDecoder::Unknown,
        Some(Value::String(s)) => TraceDecoder::from_str(s)?,
        Some(_) => return None,
    };
    Some(TraceSample {
        frame_seq,
        input_echo,
        echo_source,
        total_us,
        server_us,
        stages,
        captured_at_us: opt_time("captured_at_us")?,
        presented_at_us: opt_time("presented_at_us")?,
        client: ghostframe_diagnostics::ClientStages {
            receive_us: opt_u32("client_receive_us")?,
            decode_queue_us: opt_u32("client_decode_queue_us")?,
            decode_us: opt_u32("client_decode_us")?,
            render_us: opt_u32("client_render_us")?,
            present_us: opt_u32("client_present_us")?,
            present_latch_us: opt_u32("client_present_latch_us")?,
            codec,
            decoder,
        },
    })
}

fn server_trace_entry_from_json(value: &Value) -> (Option<ServerTraceEntry>, usize) {
    let Some(record) = parse_server_trace_record(value) else {
        return (None, 0);
    };
    let mut events = Vec::new();
    let mut skipped = 0usize;
    match value.get("events") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                match server_trace_event_from_json(item) {
                    Some(event) => events.push(event),
                    None => skipped += 1,
                }
            }
        }
        Some(_) => skipped += 1,
    }
    (Some(ServerTraceEntry { record, events }), skipped)
}

fn parse_server_trace_record(value: &Value) -> Option<ServerTraceRecord> {
    let object = value.as_object()?;
    let frame_seq = json_u32(object.get("frame_seq")?)?;
    let input_echo = match object.get("input_echo") {
        None | Some(Value::Null) => 0,
        Some(value) => json_u32(value)?,
    };
    let echo_source = match object.get("echo_source") {
        None | Some(Value::Null) => 0,
        Some(value) => json_u8(value)?,
    };
    let capture_us = match object.get("capture_us") {
        None | Some(Value::Null) => 0,
        Some(value) => json_u32(value)?,
    };
    let stages = match object.get("stages") {
        None | Some(Value::Null) => [0, 0],
        Some(value) => parse_stages_value(value)?,
    };
    let optional = |key: &str| -> Option<Option<u32>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(json_u32(value)?)),
        }
    };
    Some(ServerTraceRecord {
        frame_seq,
        input_echo,
        echo_source,
        capture_us,
        stages,
        capture_done_us: optional("capture_done_us")?,
        analyze_us: optional("analyze_us")?,
        encode_us: optional("encode_us")?,
        pack_us: optional("pack_us")?,
        send_us: optional("send_us")?,
        bundle_seq: optional("bundle_seq")?,
        input_us: optional("input_us")?,
    })
}

fn trace_event_kind_from_json(value: &Value) -> Option<TraceEventKind> {
    match value.as_str()? {
        "ack" => Some(TraceEventKind::Ack),
        "loss" => Some(TraceEventKind::Loss),
        "retransmit" => Some(TraceEventKind::Retransmit),
        "fec_repair" => Some(TraceEventKind::FecRepair),
        "fec_recovered" => Some(TraceEventKind::FecRecovered),
        "fec_declined" => Some(TraceEventKind::FecDeclined),
        "content_rejected" => Some(TraceEventKind::ContentRejected),
        _ => None,
    }
}

fn server_trace_event_from_json(value: &Value) -> Option<ServerTraceEvent> {
    let object = value.as_object()?;
    let kind = trace_event_kind_from_json(object.get("kind")?)?;
    let offset_us = match object.get("offset_us") {
        None | Some(Value::Null) => 0,
        Some(value) => json_u32(value)?,
    };
    let optional_u32 = |key: &str| -> Option<Option<u32>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(json_u32(value)?)),
        }
    };
    let optional_u16 = |key: &str| -> Option<Option<u16>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(json_u16(value)?)),
        }
    };
    let optional_u8 = |key: &str| -> Option<Option<u8>> {
        match object.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(json_u8(value)?)),
        }
    };
    let bool_field = |key: &str| -> Option<bool> {
        match object.get(key) {
            None | Some(Value::Null) => Some(false),
            Some(Value::Bool(value)) => Some(*value),
            Some(_) => None,
        }
    };
    Some(ServerTraceEvent {
        kind,
        offset_us,
        bundle_seq: optional_u32("bundle_seq")?,
        reason: optional_u8("reason")?,
        block_id: optional_u16("block_id")?,
        block_k: optional_u8("block_k")?,
        block_r: optional_u8("block_r")?,
        late: bool_field("late")?,
        complete: bool_field("complete")?,
    })
}

fn merge_trace_samples(target: &mut Vec<TraceSample>, incoming: &[TraceSample]) {
    for sample in incoming {
        if let Some(existing) = target.iter_mut().find(|existing| {
            existing.frame_seq == sample.frame_seq && existing.input_echo == sample.input_echo
        }) {
            if sample.client.richness() > existing.client.richness() {
                existing.client = sample.client;
            }
        } else {
            target.push(*sample);
        }
    }
}

fn server_record_richness(record: &ServerTraceRecord) -> u8 {
    [
        record.capture_done_us,
        record.analyze_us,
        record.encode_us,
        record.pack_us,
        record.send_us,
        record.bundle_seq,
        record.input_us,
    ]
    .iter()
    .filter(|field| field.is_some())
    .count() as u8
}

fn merge_server_trace_records(target: &mut Vec<ServerTraceEntry>, incoming: &[ServerTraceEntry]) {
    for entry in incoming {
        let found = target.iter_mut().find(|existing| {
            existing.record.frame_seq == entry.record.frame_seq
                && existing.record.input_echo == entry.record.input_echo
        });
        if let Some(existing) = found {
            if server_record_richness(&entry.record) > server_record_richness(&existing.record) {
                existing.record = entry.record;
            }
            for event in &entry.events {
                if !existing.events.contains(event) {
                    existing.events.push(*event);
                }
            }
        } else {
            target.push(entry.clone());
        }
    }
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

fn server_metrics(snapshot: &Snapshot) -> Vec<Metric> {
    let time_unix_nano = snapshot.captured_at_ms.saturating_mul(1_000_000);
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
        // The server counters are cumulative from bridge construction, not
        // from the diagnostics capture window. The snapshot does not carry
        // that origin, so omit startTimeUnixNano rather than reporting a
        // later window start as the series origin.
        let start = match spec.kind {
            MetricKind::SumMonotonic | MetricKind::Gauge => None,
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

#[derive(Clone, Copy)]
struct CollectionExpectation {
    lease: CollectionLease,
    generation: u64,
}

#[derive(Default)]
struct DisableGuard {
    entries: Vec<(PathBuf, CollectionExpectation)>,
}

impl DisableGuard {
    fn push(&mut self, socket: PathBuf, lease: CollectionLease, generation: u64) {
        if !self.entries.iter().any(|(path, _)| path == &socket) {
            self.entries
                .push((socket, CollectionExpectation { lease, generation }));
        }
    }

    fn expectation(&self, socket: &Path) -> Option<CollectionExpectation> {
        self.entries
            .iter()
            .find(|(path, _)| path == socket)
            .map(|(_, expectation)| *expectation)
    }
}

impl Drop for DisableGuard {
    fn drop(&mut self) {
        for (socket, expectation) in &self.entries {
            let _ = send_unix(
                socket,
                &ControlRequest::EndCollection {
                    lease: expectation.lease,
                },
            );
        }
    }
}

fn verify_collection_response(
    socket: &Path,
    response: &ControlResponse,
    expectation: Option<CollectionExpectation>,
) -> Result<(), CommandError> {
    let Some(expectation) = expectation else {
        return Ok(());
    };
    let name = socket_name(socket);
    let Some(capture) = response.capture.as_ref() else {
        return Err(CommandError::Message(format!(
            "{name} response during timed collection had no capture status"
        )));
    };
    if response.instance != Some(expectation.lease.instance) {
        return Err(CommandError::Message(format!(
            "{name} diagnostics endpoint changed during timed collection; \
             refusing to attribute its snapshot to this run"
        )));
    }
    if capture.generation != expectation.generation {
        return Err(CommandError::Message(format!(
            "{name} capture changed during timed collection (expected generation {}, got {}); \
             refusing to attribute its snapshot to this run",
            expectation.generation, capture.generation
        )));
    }
    Ok(())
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
            client_json,
        } => {
            let report = collect(&CollectOptions {
                out,
                ttl_ms,
                duration_ms,
                since_lines,
                client_json,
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
            let data = if role == "server" {
                serde_json::json!({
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
                })
            } else {
                serde_json::json!({
                    "connected": true,
                    "frames_presented": 7
                })
            };
            Self::start_with_data(path, role, initial, data)
        }

        fn start_with_data(
            path: &Path,
            role: &'static str,
            initial: CaptureStatus,
            snapshot_data: Value,
        ) -> Self {
            Self::start_inner(path, role, initial, snapshot_data, None, None)
        }

        fn start_with_snapshot_capture(
            path: &Path,
            role: &'static str,
            initial: CaptureStatus,
            snapshot_data: Value,
            snapshot_capture: Option<CaptureStatus>,
        ) -> Self {
            Self::start_inner(path, role, initial, snapshot_data, snapshot_capture, None)
        }

        fn start_with_replacement_instance(
            path: &Path,
            role: &'static str,
            initial: CaptureStatus,
            snapshot_data: Value,
            snapshot_capture: Option<CaptureStatus>,
            snapshot_instance: u64,
        ) -> Self {
            Self::start_inner(
                path,
                role,
                initial,
                snapshot_data,
                snapshot_capture,
                Some(snapshot_instance),
            )
        }

        fn start_inner(
            path: &Path,
            role: &'static str,
            initial: CaptureStatus,
            snapshot_data: Value,
            snapshot_capture: Option<CaptureStatus>,
            snapshot_instance: Option<u64>,
        ) -> Self {
            let listener = UnixListener::bind(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop_thread = stop.clone();
            let reqs = requests.clone();
            let source = if role == "server" {
                "ghostframe-server"
            } else {
                "ghostframe-client"
            };
            let handle = std::thread::spawn(move || {
                let mut capture = initial;
                let mut manual = capture.mode == Mode::Capture;
                let mut collections: Vec<CollectionLease> = Vec::new();
                let mut leased = CollectionLease { instance: 1, id: 1 };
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
                                    lease: None,
                                    instance: Some(1),
                                    snapshot: None,
                                    error: None,
                                },
                                ControlRequest::Enable { ttl_ms } => {
                                    let ttl = ttl_ms.filter(|v| *v > 0).unwrap_or(60_000);
                                    if capture.mode != Mode::Capture {
                                        capture.generation += 1;
                                        capture.window_start_ms = Some(1000);
                                    }
                                    capture.mode = Mode::Capture;
                                    capture.window_end_ms = Some(1000 + ttl);
                                    manual = true;
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        lease: None,
                                        instance: Some(1),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::BeginCollection { ttl_ms } => {
                                    let ttl = ttl_ms.filter(|v| *v > 0).unwrap_or(60_000);
                                    if capture.mode != Mode::Capture {
                                        capture.generation += 1;
                                        capture.window_start_ms = Some(1000);
                                        capture.mode = Mode::Capture;
                                    }
                                    let deadline = 1000 + ttl;
                                    if capture.generation == 0
                                        || capture.window_end_ms.is_none_or(|end| deadline > end)
                                    {
                                        capture.window_end_ms = Some(deadline);
                                    }
                                    let lease = leased;
                                    leased.id += 1;
                                    collections.push(lease);
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        lease: Some(lease),
                                        instance: Some(1),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::EndCollection { lease } => {
                                    if capture.mode == Mode::Capture
                                        && let Some(pos) =
                                            collections.iter().position(|id| *id == lease)
                                    {
                                        collections.swap_remove(pos);
                                        if collections.is_empty() && !manual {
                                            capture = CaptureStatus {
                                                mode: Mode::Off,
                                                window_start_ms: None,
                                                window_end_ms: None,
                                                generation: capture.generation + 1,
                                            };
                                        }
                                    }
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        lease: None,
                                        instance: Some(1),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::Disable | ControlRequest::Clear => {
                                    manual = false;
                                    collections.clear();
                                    capture = CaptureStatus {
                                        mode: Mode::Off,
                                        window_start_ms: None,
                                        window_end_ms: None,
                                        generation: capture.generation + 1,
                                    };
                                    ControlResponse {
                                        ok: true,
                                        capture: Some(capture.clone()),
                                        lease: None,
                                        instance: Some(1),
                                        snapshot: None,
                                        error: None,
                                    }
                                }
                                ControlRequest::Snapshot => ControlResponse {
                                    ok: true,
                                    capture: Some(
                                        snapshot_capture.clone().unwrap_or_else(|| capture.clone()),
                                    ),
                                    lease: None,
                                    instance: Some(snapshot_instance.unwrap_or(1)),
                                    snapshot: Some(Snapshot {
                                        source: source.into(),
                                        captured_at_ms: 1234,
                                        data: snapshot_data.clone(),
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

    fn bind_server_with_data(runtime: &Path, initial: CaptureStatus, data: Value) -> MockEndpoint {
        ensure_socket_dir(runtime).unwrap();
        MockEndpoint::start_with_data(&server_socket_path(runtime), "server", initial, data)
    }

    fn bind_server_with_snapshot_capture(
        runtime: &Path,
        initial: CaptureStatus,
        data: Value,
        snapshot_capture: CaptureStatus,
    ) -> MockEndpoint {
        ensure_socket_dir(runtime).unwrap();
        MockEndpoint::start_with_snapshot_capture(
            &server_socket_path(runtime),
            "server",
            initial,
            data,
            Some(snapshot_capture),
        )
    }

    fn bind_server_with_replacement_instance(
        runtime: &Path,
        initial: CaptureStatus,
        data: Value,
        snapshot_capture: CaptureStatus,
        snapshot_instance: u64,
    ) -> MockEndpoint {
        ensure_socket_dir(runtime).unwrap();
        MockEndpoint::start_with_replacement_instance(
            &server_socket_path(runtime),
            "server",
            initial,
            data,
            Some(snapshot_capture),
            snapshot_instance,
        )
    }

    fn bind_client_with_data(
        runtime: &Path,
        pid: u32,
        initial: CaptureStatus,
        data: Value,
    ) -> MockEndpoint {
        ensure_socket_dir(runtime).unwrap();
        MockEndpoint::start_with_data(&client_socket_path(runtime, pid), "client", initial, data)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn attr_value<'a>(span: &'a Value, key: &str) -> Option<&'a Value> {
        span["attributes"]
            .as_array()?
            .iter()
            .find(|attr| attr["key"] == key)
            .map(|attr| &attr["value"])
    }

    fn parse_trace_roots(traces: &str) -> Vec<Value> {
        let value: Value = serde_json::from_str(traces.trim()).unwrap();
        value["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|span| span["name"] == "ghostframe.input_to_display")
            .cloned()
            .collect()
    }

    /// A synthetic home-shaped path built at run time (never a literal path
    /// in the test source).
    fn synthetic_home_path(suffix: &str) -> String {
        format!("/{}/{}/{}", "home", "alice", suffix)
    }

    fn journald_line(message: &str) -> String {
        serde_json::json!({
            "__REALTIME_TIMESTAMP": "1700000000000000",
            "PRIORITY": "6",
            "MESSAGE": message,
            "SYSLOG_IDENTIFIER": format!("ghostframe-server {}", synthetic_home_path("id")),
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
            "--client-json",
            "/tmp/browser.json",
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
                        client_json,
                    },
            } => {
                assert_eq!(out, PathBuf::from("/tmp/bundle.tar.gz"));
                assert_eq!(ttl_ms, Some(1000));
                assert_eq!(duration_ms, Some(250));
                assert_eq!(since_lines, 42);
                assert_eq!(client_json, Some(PathBuf::from("/tmp/browser.json")));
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
        let home_x = synthetic_home_path("x");
        let lines = vec![
            journald_line("h264 stats total_us=1234"),
            serde_json::json!({
                "__REALTIME_TIMESTAMP": "1700000000000001",
                "PRIORITY": "3",
                "MESSAGE": format!("path={home_x} key=tskey-auth-abc")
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
            home_x.as_str(),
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
            client_json: None,
        };
        let report = collect_with(&opts, Some(&runtime), |n| {
            assert_eq!(n, 42);
            JournaldOutput {
                lines: vec![journald_line(&format!(
                    "h264 stats {} key=tskey-auth-abc",
                    synthetic_home_path("x")
                ))],
                note: None,
            }
        })
        .unwrap();
        let requests = server.finish();
        assert_eq!(
            requests.first(),
            Some(&ControlRequest::BeginCollection { ttl_ms: Some(5000) })
        );
        assert!(requests.contains(&ControlRequest::Status));
        assert!(requests.contains(&ControlRequest::Snapshot));
        assert_eq!(
            requests.last(),
            Some(&ControlRequest::EndCollection {
                lease: CollectionLease { instance: 1, id: 1 },
            })
        );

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
        let home_x = synthetic_home_path("x");
        for leak in ["secret-host", home_x.as_str(), "tskey-auth-abc"] {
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
        assert!(!body.contains(&home_x) && !body.contains("tskey-auth-abc"));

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
        assert!(
            send_errs["sum"]["dataPoints"][0]
                .get("startTimeUnixNano")
                .is_none(),
            "cumulative counters do not use the capture window as their origin"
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
            client_json: None,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let requests = server.finish();
        assert!(
            !requests.iter().any(|r| matches!(
                r,
                ControlRequest::Enable { .. }
                    | ControlRequest::BeginCollection { .. }
                    | ControlRequest::EndCollection { .. }
                    | ControlRequest::Disable
                    | ControlRequest::Clear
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
            client_json: None,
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
            client_json: None,
        };
        let report = collect_with(&opts, None, |_| JournaldOutput {
            lines: vec![journald_line(&format!(
                "path={} key=tskey-auth-abc",
                synthetic_home_path("x")
            ))],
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
        assert!(!logs.contains(&synthetic_home_path("x")) && !logs.contains("tskey-auth-abc"));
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
            client_json: None,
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
            client_json: None,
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
            client_json: None,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let server_requests = server.finish();
        let client_requests = client.finish();
        assert_eq!(
            server_requests.first(),
            Some(&ControlRequest::BeginCollection { ttl_ms: Some(2500) })
        );
        assert_eq!(
            client_requests.first(),
            Some(&ControlRequest::BeginCollection { ttl_ms: Some(2500) })
        );
        assert_eq!(
            client_requests.last(),
            Some(&ControlRequest::EndCollection {
                lease: CollectionLease { instance: 1, id: 1 },
            })
        );
        assert_eq!(report.capture.mode, Mode::Capture);
    }

    #[test]
    fn collect_extends_ttl_for_duration_and_rejects_over_limit() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out,
            ttl_ms: Some(500),
            duration_ms: Some(0),
            since_lines: 10,
            client_json: None,
        };
        collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let requests = server.finish();
        assert_eq!(
            requests.first(),
            Some(&ControlRequest::BeginCollection {
                ttl_ms: Some(COLLECT_SNAPSHOT_GRACE_MS)
            }),
            "requested TTL too short for snapshots is raised to duration + grace"
        );

        // A duration that cannot fit inside the maximum capture TTL is refused
        // before any control socket is contacted.
        let tmp2 = TempDir::new();
        let runtime2 = tmp2.path().join("runtime");
        let server2 = bind_server(&runtime2, off_status());
        let opts2 = CollectOptions {
            out: tmp2.path().join("bundle"),
            ttl_ms: None,
            duration_ms: Some(MAX_CAPTURE_TTL_MS),
            since_lines: 10,
            client_json: None,
        };
        let err = collect_with(&opts2, Some(&runtime2), |_| JournaldOutput::default())
            .expect_err("duration over supported collect window must fail");
        assert!(err.to_string().contains("maximum capture TTL"), "{err}");
        assert!(
            server2.finish().is_empty(),
            "validation must happen before enabling capture"
        );

        // Explicit TTL over the runtime maximum is refused too.
        let opts3 = CollectOptions {
            out: tmp2.path().join("bundle3"),
            ttl_ms: Some(MAX_CAPTURE_TTL_MS + 1),
            duration_ms: Some(0),
            since_lines: 10,
            client_json: None,
        };
        let err = collect_with(&opts3, None, |_| JournaldOutput::default())
            .expect_err("ttl over maximum must fail");
        assert!(err.to_string().contains("maximum capture TTL"), "{err}");
    }

    #[test]
    fn collect_timed_rejects_a_replacement_capture_or_daemon() {
        let data = serde_json::json!({
            "version": "9.9.9-test",
            "recent_traces": []
        });
        let replacement_generation = CaptureStatus {
            mode: Mode::Capture,
            window_start_ms: Some(2000),
            window_end_ms: Some(7000),
            generation: 99,
        };

        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let _server = bind_server_with_snapshot_capture(
            &runtime,
            off_status(),
            data.clone(),
            replacement_generation,
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: Some(5000),
            duration_ms: Some(0),
            since_lines: 10,
            client_json: None,
        };
        let err = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default())
            .expect_err("a replacement capture generation must be rejected");
        assert!(
            err.to_string()
                .contains("capture changed during timed collection"),
            "{err}"
        );
        assert!(!out.exists(), "no bundle is attributed to the replacement");

        let tmp2 = TempDir::new();
        let runtime2 = tmp2.path().join("runtime");
        let matching_capture = CaptureStatus {
            mode: Mode::Capture,
            window_start_ms: Some(1000),
            window_end_ms: Some(6000),
            generation: 1,
        };
        let _replacement = bind_server_with_replacement_instance(
            &runtime2,
            off_status(),
            data,
            matching_capture,
            2,
        );
        let out2 = tmp2.path().join("bundle");
        let opts2 = CollectOptions {
            out: out2.clone(),
            ttl_ms: Some(5000),
            duration_ms: Some(0),
            since_lines: 10,
            client_json: None,
        };
        let err = collect_with(&opts2, Some(&runtime2), |_| JournaldOutput::default())
            .expect_err("a replacement daemon instance must be rejected");
        assert!(
            err.to_string()
                .contains("diagnostics endpoint changed during timed collection"),
            "{err}"
        );
        assert!(!out2.exists(), "no bundle is attributed to the replacement");
    }

    #[test]
    fn collect_prefers_snapshot_response_capture_status() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server_with_snapshot_capture(
            &runtime,
            capture_status(),
            serde_json::json!({
                "version": "9.9.9-test",
                "recent_traces": []
            }),
            off_status(),
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: None,
        };
        let report = collect_with(&opts, Some(&runtime), |_| JournaldOutput::default()).unwrap();
        let requests = server.finish();
        assert!(requests.contains(&ControlRequest::Status));
        assert!(requests.contains(&ControlRequest::Snapshot));
        assert_eq!(
            report.capture.mode,
            Mode::Off,
            "snapshot response status overrides earlier status"
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.capture.mode, Mode::Off);
    }

    fn trace_client_sample(frame_seq: u32, input_echo: u32) -> Value {
        serde_json::json!({
            "frame_seq": frame_seq,
            "input_echo": input_echo,
            "echo_source": 0,
            "total_us": 1000,
            "server_us": 500,
            "stages": [300, 200],
            "captured_at_us": 1000,
            "presented_at_us": 2000,
            "hostname": "secret-host",
            "username": "secret-user",
            "keysym": 65,
            "coordinate": [1, 2]
        })
    }

    fn trace_server_record(frame_seq: u32, input_echo: u32) -> Value {
        serde_json::json!({
            "frame_seq": frame_seq,
            "input_echo": input_echo,
            "echo_source": 0,
            "capture_us": 123,
            "stages": [300, 200],
            "capture_done_us": 50,
            "analyze_us": 30,
            "encode_us": 90,
            "pack_us": 20,
            "send_us": 10,
            "bundle_seq": 7,
            "hostname": "secret-host"
        })
    }

    #[test]
    fn trace_record_parser_preserves_input_us() {
        let mut value = trace_server_record(42, 1000);
        value["input_us"] = serde_json::json!(12345);
        let (entry, skipped) = server_trace_entry_from_json(&value);
        assert_eq!(skipped, 0);
        assert_eq!(entry.expect("record parses").record.input_us, Some(12345));
        let without = trace_server_record(42, 1000);
        let (entry, skipped) = server_trace_entry_from_json(&without);
        assert_eq!(skipped, 0);
        assert_eq!(
            entry
                .expect("record without input_us parses")
                .record
                .input_us,
            None
        );
    }

    fn ack_event() -> ServerTraceEvent {
        ServerTraceEvent {
            kind: TraceEventKind::Ack,
            offset_us: 80,
            bundle_seq: Some(7),
            late: true,
            complete: true,
            ..Default::default()
        }
    }

    fn loss_event() -> ServerTraceEvent {
        ServerTraceEvent {
            kind: TraceEventKind::Loss,
            offset_us: 40,
            bundle_seq: Some(7),
            reason: Some(1),
            ..Default::default()
        }
    }

    fn entry_with_events(
        frame_seq: u32,
        input_echo: u32,
        events: Vec<ServerTraceEvent>,
    ) -> ServerTraceEntry {
        let record = ServerTraceRecord {
            frame_seq,
            input_echo,
            echo_source: 0,
            capture_us: 123,
            stages: [300, 200],
            ..Default::default()
        };
        ServerTraceEntry { record, events }
    }

    fn rich_entry_without_events(frame_seq: u32, input_echo: u32) -> ServerTraceEntry {
        ServerTraceEntry::new(ServerTraceRecord {
            frame_seq,
            input_echo,
            echo_source: 0,
            capture_us: 123,
            stages: [300, 200],
            capture_done_us: Some(50),
            analyze_us: Some(30),
            encode_us: Some(90),
            pack_us: Some(20),
            send_us: Some(10),
            bundle_seq: Some(7),
            input_us: Some(5),
        })
    }

    #[test]
    fn cli_parses_old_snapshots_and_merges_events_without_losing_a_richer_record() {
        let old = serde_json::json!({"frame_seq": 42, "input_echo": 1000, "stages": [300,200]});
        let old_array_of_one = serde_json::json!([old]);
        let (old_entries, skipped) = parse_server_trace_records_value(Some(&old_array_of_one));
        assert_eq!(skipped, 0);
        assert!(old_entries[0].events.is_empty());
        let new = entry_with_events(42, 1000, vec![ack_event(), loss_event()]);
        let mut target = vec![rich_entry_without_events(42, 1000)];
        merge_server_trace_records(&mut target, std::slice::from_ref(&new));
        assert_eq!(target[0].events.len(), 2);
        merge_server_trace_records(&mut target, std::slice::from_ref(&new));
        assert_eq!(
            target[0].events.len(),
            2,
            "duplicate events dedupe on merge"
        );
        assert_eq!(target[0].record.input_us, Some(5));
        // reverse order: incoming poorer record still adds its events and keeps richer fields
        let mut target2 = vec![new];
        merge_server_trace_records(&mut target2, &[rich_entry_without_events(42, 1000)]);
        assert_eq!(target2[0].events.len(), 2);
        assert!(target2[0].record.encode_us.is_some());
        // A record that differs only by input_us is richer and replaces fields.
        let with_input = rich_entry_without_events(42, 1000);
        assert_eq!(with_input.record.input_us, Some(5));
        let mut without_input = with_input.clone();
        without_input.record.input_us = None;
        let mut target3 = vec![without_input];
        merge_server_trace_records(&mut target3, &[with_input]);
        assert_eq!(target3[0].record.input_us, Some(5));
    }

    #[test]
    fn trace_event_parser_roundtrips_json_and_skips_malformed_events() {
        let mut value = trace_server_record(42, 1000);
        value["events"] = serde_json::json!([
            {"kind": "ack", "offset_us": 80, "bundle_seq": 7, "late": true, "complete": true},
            {"kind": "unknown", "offset_us": 1},
            {"kind": "loss", "offset_us": 4294967296u64},
            {"kind": "fec_repair", "offset_us": 90, "block_id": 3, "block_k": 8, "block_r": 2, "reason": 0}
        ]);
        let (entry, skipped) = server_trace_entry_from_json(&value);
        let entry = entry.expect("record with events parses");
        assert_eq!(skipped, 2, "each malformed event is skipped and counted");
        assert_eq!(entry.events.len(), 2);
        assert_eq!(
            serde_json::to_value(entry.events[0]).unwrap(),
            serde_json::json!({
                "kind": "ack",
                "offset_us": 80,
                "bundle_seq": 7,
                "late": true,
                "complete": true
            })
        );
        assert_eq!(entry.events[1].block_id, Some(3));
        assert_eq!(entry.events[1].block_k, Some(8));
        assert_eq!(entry.events[1].block_r, Some(2));
        assert_eq!(entry.events[1].reason, Some(0));
    }

    #[test]
    fn collect_assembles_client_anchored_traces_with_golden_arithmetic() {
        let salt = [0x5Au8; 16];
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server_with_data(
            &runtime,
            off_status(),
            serde_json::json!({
                "version": "9.9.9-test",
                "wire_epoch": 3,
                "recent_traces": [trace_server_record(42, 1000)]
            }),
        );
        let mut sample43 = trace_client_sample(43, 1001);
        sample43["total_us"] = serde_json::json!(800);
        sample43["server_us"] = serde_json::json!(100);
        sample43["stages"] = serde_json::json!([40, 60]);
        sample43["echo_source"] = serde_json::json!(1);
        let client = bind_client_with_data(
            &runtime,
            321,
            off_status(),
            serde_json::json!({
                "version": "9.9.9-test",
                "connected": true,
                "frames_presented": 2,
                "trace_samples": [trace_client_sample(42, 1000), sample43],
                "server_trace_records": [trace_server_record(42, 1000)]
            }),
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: None,
        };
        let report = collect_with_salt(
            &opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some(salt),
        )
        .unwrap();
        let _ = server.finish();
        let _ = client.finish();

        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("traces: 2")),
            "{:?}",
            report.notes
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert!(manifest.sources.contains(&"server".to_string()));
        assert!(manifest.sources.contains(&"client".to_string()));
        let expected_note = format!(
            "traces: 2 (joins: 1, client-only: 1, skipped server-only: 0; timeline is \
             client-anchored with each trace ending at bundle created_at_ms={})",
            manifest.created_at_ms
        );
        assert!(
            manifest.notes.contains(&expected_note),
            "{:?}",
            manifest.notes
        );

        let traces = fs::read_to_string(out.join("traces.otlp.jsonl")).unwrap();
        let parsed: Value = serde_json::from_str(traces.trim()).unwrap();
        let resource_spans = parsed["resourceSpans"].as_array().unwrap();
        assert_eq!(resource_spans.len(), 1);
        let resource_attrs = resource_spans[0]["resource"]["attributes"]
            .as_array()
            .unwrap();
        assert_eq!(resource_attrs[0]["key"], "service.name");
        assert_eq!(
            resource_attrs[0]["value"]["stringValue"],
            "ghostframe-client"
        );
        let spans = resource_spans[0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(
            resource_spans[0]["scopeSpans"][0]["scope"]["name"],
            "ghostframe"
        );

        let expected_id_42 = ghostframe_diagnostics::trace_id_for(salt, 42, 1000);
        let root42 = spans
            .iter()
            .find(|span| {
                span["name"] == "ghostframe.input_to_display"
                    && span["traceId"] == hex(&expected_id_42)
            })
            .expect("trace 42 root");
        assert_eq!(root42["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(root42["spanId"].as_str().unwrap().len(), 16);
        assert!(root42.get("parentSpanId").is_none());
        let anchor_ns = manifest.created_at_ms * 1_000_000;
        assert_eq!(
            root42["startTimeUnixNano"],
            (anchor_ns - 1_000_000).to_string()
        );
        assert_eq!(root42["endTimeUnixNano"], anchor_ns.to_string());
        for (key, expected_int) in [
            ("ghostframe.echo_source", 0),
            ("ghostframe.server_us", 500),
            ("ghostframe.network_client_us", 500),
            ("ghostframe.total_us", 1000),
            ("ghostframe.frame_seq", 42),
            ("ghostframe.input_echo", 1000),
        ] {
            assert_eq!(
                attr_value(root42, key).and_then(|v| v["intValue"].as_str()),
                Some(expected_int.to_string().as_str()),
                "attribute {key}"
            );
        }
        assert_eq!(
            attr_value(root42, "ghostframe.clock").and_then(|v| v["stringValue"].as_str()),
            Some("client_anchored")
        );
        let root42_span_id = root42["spanId"].as_str().unwrap();
        let children42: Vec<&Value> = spans
            .iter()
            .filter(|span| span["parentSpanId"] == root42_span_id)
            .collect();
        let names42: Vec<&str> = children42
            .iter()
            .map(|span| span["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names42,
            vec![
                "server.capture.wait",
                "server.frame.capture",
                "server.frame.analyze",
                "server.frame.encode",
                "server.frame.pack_send",
                "transport.gap"
            ]
        );
        let mut child_sum_us = 0u64;
        for child in &children42 {
            assert_eq!(child["traceId"], root42["traceId"]);
            let start: u64 = child["startTimeUnixNano"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let end: u64 = child["endTimeUnixNano"].as_str().unwrap().parse().unwrap();
            assert!(start >= anchor_ns - 1_000_000);
            assert!(end <= anchor_ns);
            assert!(end > start);
            child_sum_us += (end - start) / 1_000;
        }
        assert_eq!(child_sum_us, 1_000);
        let pack_send = children42
            .iter()
            .find(|span| span["name"] == "server.frame.pack_send")
            .unwrap();
        assert!(
            attr_value(pack_send, "ghostframe.bundle_seq").is_none(),
            "bundle_seq must stay out of emitted trace attributes"
        );
        let allowed_trace_attrs = [
            "ghostframe.clock",
            "ghostframe.echo_source",
            "ghostframe.server_us",
            "ghostframe.network_client_us",
            "ghostframe.total_us",
            "ghostframe.frame_seq",
            "ghostframe.input_echo",
            "ghostframe.stage",
        ];
        for span in spans {
            for attr in span["attributes"].as_array().unwrap() {
                let key = attr["key"].as_str().unwrap();
                assert!(
                    allowed_trace_attrs.contains(&key),
                    "unexpected trace attribute {key:?} in {span}"
                );
            }
        }

        let expected_id_43 = ghostframe_diagnostics::trace_id_for(salt, 43, 1001);
        let root43 = spans
            .iter()
            .find(|span| {
                span["name"] == "ghostframe.input_to_display"
                    && span["traceId"] == hex(&expected_id_43)
            })
            .expect("client-only trace 43 still built");
        assert_eq!(root43["endTimeUnixNano"], anchor_ns.to_string());
        assert_eq!(
            attr_value(root43, "ghostframe.echo_source").and_then(|v| v["intValue"].as_str()),
            Some("1")
        );
        assert_eq!(
            attr_value(root43, "ghostframe.server_us").and_then(|v| v["intValue"].as_str()),
            Some("100")
        );
        assert_eq!(
            attr_value(root43, "ghostframe.total_us").and_then(|v| v["intValue"].as_str()),
            Some("800")
        );
        let root43_span_id = root43["spanId"].as_str().unwrap();
        let names43: Vec<&str> = spans
            .iter()
            .filter(|span| span["parentSpanId"] == root43_span_id)
            .map(|span| span["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names43,
            vec![
                "server.capture.wait",
                "server.frame.capture",
                "transport.gap"
            ],
            "missing server record uses client echo stages only"
        );

        // Privacy: unknown sample/server fields never reach trace output.
        for leak in [
            "secret-host",
            "secret-user",
            "hostname",
            "username",
            "keysym",
            "coordinate",
        ] {
            assert!(!traces.contains(leak), "leaked {leak:?} in {traces}");
        }
    }

    #[test]
    fn collect_skips_server_only_traces_and_notes_missing_client_samples() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server_with_data(
            &runtime,
            off_status(),
            serde_json::json!({
                "version": "9.9.9-test",
                "recent_traces": [trace_server_record(42, 1000)]
            }),
        );
        let client = bind_client_with_data(
            &runtime,
            322,
            off_status(),
            serde_json::json!({
                "connected": true,
                "trace_samples": []
            }),
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: None,
        };
        let report = collect_with_salt(
            &opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some([7; 16]),
        )
        .unwrap();
        let _ = server.finish();
        let _ = client.finish();
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("clients_without_traces: 1")),
            "{:?}",
            report.notes
        );
        assert!(
            !report.notes.iter().any(|note| note.starts_with("traces:")),
            "no fake trace count for skipped server-only records: {:?}",
            report.notes
        );
        assert!(
            fs::read(out.join("traces.otlp.jsonl")).unwrap().is_empty(),
            "server-only record must not fabricate a trace"
        );
    }

    #[test]
    fn collect_does_not_join_unverified_server_snapshot_traces() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server_with_data(
            &runtime,
            off_status(),
            serde_json::json!({
                "version": "9.9.9-test",
                "recent_traces": [trace_server_record(42, 1000)]
            }),
        );
        let client = bind_client_with_data(
            &runtime,
            324,
            off_status(),
            serde_json::json!({
                "connected": true,
                "trace_samples": [trace_client_sample(42, 1000)],
                "server_trace_records": []
            }),
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: None,
        };
        let report = collect_with_salt(
            &opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some([0x33; 16]),
        )
        .unwrap();
        let _ = server.finish();
        let _ = client.finish();
        assert!(
            report.notes.iter().any(|note| {
                note.starts_with("traces: 1 (joins: 0, client-only: 1, skipped server-only: 1")
            }),
            "{:?}",
            report.notes
        );
        let traces = fs::read_to_string(out.join("traces.otlp.jsonl")).unwrap();
        let roots = parse_trace_roots(&traces);
        assert_eq!(roots.len(), 1);
        assert!(
            !traces.contains("server.frame.analyze"),
            "unverified server snapshot timings must not be attributed to the client session: {traces}"
        );
    }

    #[test]
    fn collect_keeps_native_and_browser_client_sources_separate() {
        let salt = [0x44u8; 16];
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let server = bind_server(&runtime, off_status());
        let client = bind_client_with_data(
            &runtime,
            325,
            off_status(),
            serde_json::json!({
                "connected": true,
                "trace_samples": [trace_client_sample(42, 1000)],
                "server_trace_records": []
            }),
        );
        let browser_json = tmp.path().join("browser.json");
        fs::write(
            &browser_json,
            serde_json::to_vec(&serde_json::json!({
                "traces": [trace_client_sample(42, 1000)],
                "server_trace_records": [trace_server_record(42, 1000)]
            }))
            .unwrap(),
        )
        .unwrap();
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: Some(browser_json),
        };
        let report = collect_with_salt(
            &opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some(salt),
        )
        .unwrap();
        let _ = server.finish();
        let _ = client.finish();
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("traces: 2")),
            "{:?}",
            report.notes
        );
        let traces = fs::read_to_string(out.join("traces.otlp.jsonl")).unwrap();
        let roots = parse_trace_roots(&traces);
        assert_eq!(
            roots.len(),
            2,
            "each client source contributes its own root"
        );
        let native_id = hex(&ghostframe_diagnostics::trace_id_for(salt, 42, 1000));
        assert!(
            roots
                .iter()
                .any(|root| root["traceId"] == native_id.as_str()),
            "first source keeps the bundle salt"
        );
        assert_ne!(roots[0]["traceId"], roots[1]["traceId"]);
        let analyze_count = traces.matches("server.frame.analyze").count();
        assert_eq!(
            analyze_count, 1,
            "only the source carrying its own server records joins them"
        );
    }

    #[test]
    fn collect_uses_client_snapshot_server_trace_records_when_server_absent() {
        let tmp = TempDir::new();
        let runtime = tmp.path().join("runtime");
        let client = bind_client_with_data(
            &runtime,
            323,
            off_status(),
            serde_json::json!({
                "connected": true,
                "trace_samples": [trace_client_sample(42, 1000)],
                "server_trace_records": [trace_server_record(42, 1000)]
            }),
        );
        let out = tmp.path().join("bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: None,
        };
        let report = collect_with_salt(
            &opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some([9; 16]),
        )
        .unwrap();
        let _ = client.finish();
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert!(manifest.sources.contains(&"client".to_string()));
        assert!(
            manifest
                .notes
                .iter()
                .any(|note| note.starts_with("traces: 1"))
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("server control"))
        );
        let traces = fs::read_to_string(out.join("traces.otlp.jsonl")).unwrap();
        let spans = parse_trace_roots(&traces);
        assert_eq!(spans.len(), 1);
        assert!(traces.contains("server.frame.analyze"));
        assert!(traces.contains("server.frame.pack_send"));
    }

    #[test]
    fn collect_merges_browser_client_json_and_rejects_malformed_or_oversized() {
        let salt = [0x11u8; 16];
        let tmp = TempDir::new();
        let browser_json = tmp.path().join("browser.json");
        let secret_path = synthetic_home_path("secret");
        let browser_data = serde_json::json!({
            "schema_version": 1,
            "source": "ghostframe-browser",
            "client_version": "9.9.9-test",
            "captured_at_ms": 1234,
            "capture": {"mode": "capture", "detail_entries": 1},
            "stats_line": {"drained": [0, 0, 0, 0], "latest_latency": null},
            "core_stats": {"samples_accepted": 1, "samples_rejected": 0},
            "capabilities": {"supports_h264": true},
            "recent_errors": [],
            "hostname": "secret-host",
            "path": secret_path,
            "traces": [trace_client_sample(42, 1000), {"frame_seq": "bad"}]
        });
        fs::write(&browser_json, serde_json::to_vec(&browser_data).unwrap()).unwrap();

        let out = tmp.path().join("browser-bundle");
        let opts = CollectOptions {
            out: out.clone(),
            ttl_ms: None,
            duration_ms: None,
            since_lines: 10,
            client_json: Some(browser_json.clone()),
        };
        let report =
            collect_with_salt(&opts, None, |_| JournaldOutput::default(), Some(salt)).unwrap();
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("ignored 1 malformed trace sample")),
            "{:?}",
            report.notes
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("browser diagnostics JSON merged: 1")),
            "{:?}",
            report.notes
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert!(manifest.sources.contains(&"client".to_string()));
        let traces = fs::read_to_string(out.join("traces.otlp.jsonl")).unwrap();
        let roots = parse_trace_roots(&traces);
        assert_eq!(roots.len(), 1);
        assert_eq!(
            roots[0]["traceId"],
            hex(&ghostframe_diagnostics::trace_id_for(salt, 42, 1000))
        );
        for leak in [
            "secret-host",
            secret_path.as_str(),
            "ghostframe-browser",
            "hostname",
        ] {
            assert!(!traces.contains(leak), "leaked {leak:?} in {traces}");
        }

        // `trace_samples` key is accepted too (native-style JSON export).
        let trace_samples_json = tmp.path().join("trace-samples.json");
        fs::write(
            &trace_samples_json,
            serde_json::to_vec(&serde_json::json!({
                "trace_samples": [trace_client_sample(43, 1001)]
            }))
            .unwrap(),
        )
        .unwrap();
        let out2 = tmp.path().join("trace-samples-bundle");
        let opts2 = CollectOptions {
            out: out2.clone(),
            client_json: Some(trace_samples_json),
            ..opts.clone()
        };
        collect_with_salt(&opts2, None, |_| JournaldOutput::default(), Some(salt)).unwrap();
        let traces2 = fs::read_to_string(out2.join("traces.otlp.jsonl")).unwrap();
        assert_eq!(parse_trace_roots(&traces2).len(), 1);
        assert!(traces2.contains("ghostframe.input_to_display"));

        // Malformed JSON fails cleanly before any capture side effects.
        let runtime = tmp.path().join("runtime-bad");
        let server = bind_server(&runtime, off_status());
        let bad = tmp.path().join("bad.json");
        fs::write(&bad, b"{not json").unwrap();
        let bad_out = tmp.path().join("bad-bundle");
        let bad_opts = CollectOptions {
            out: bad_out.clone(),
            ttl_ms: Some(5000),
            duration_ms: Some(0),
            since_lines: 10,
            client_json: Some(bad),
        };
        let error = collect_with_salt(
            &bad_opts,
            Some(&runtime),
            |_| JournaldOutput::default(),
            Some(salt),
        )
        .expect_err("malformed client JSON must be refused");
        assert!(
            error.to_string().contains("invalid diagnostics JSON"),
            "{error}"
        );
        assert!(!bad_out.join("manifest.json").exists());
        assert!(server.finish().is_empty(), "errors happen before enable");

        // Oversized JSON fails cleanly too.
        let big = tmp.path().join("big.json");
        fs::write(&big, vec![b' '; MAX_CLIENT_JSON_BYTES as usize + 1]).unwrap();
        let big_out = tmp.path().join("big-bundle");
        let big_opts = CollectOptions {
            out: big_out.clone(),
            client_json: Some(big),
            ..bad_opts
        };
        let error = collect_with_salt(&big_opts, None, |_| JournaldOutput::default(), Some(salt))
            .expect_err("oversized client JSON must be refused");
        assert!(error.to_string().contains("byte limit"), "{error}");
        assert!(!big_out.exists());

        // Non-object JSON is refused cleanly.
        let array_json = tmp.path().join("array.json");
        fs::write(&array_json, b"[]").unwrap();
        let array_opts = CollectOptions {
            client_json: Some(array_json),
            out: tmp.path().join("array-bundle"),
            ..opts.clone()
        };
        let error = collect_with_salt(&array_opts, None, |_| JournaldOutput::default(), Some(salt))
            .expect_err("non-object client JSON must be refused");
        assert!(error.to_string().contains("must be an object"), "{error}");
    }
    #[test]
    fn journald_scrubs_default_log_paths_hostnames_users_and_config_values() {
        let lines = vec![
            journald_line(
                "X11 capture connected to display width=1920 height=1080 path=/tmp/.X11-unix/X0",
            ),
            journald_line(
                "refused tailnet peer peer=100.64.0.2 login=bob@example.com \
                 node=workstation-42 tags=tag:ops via=quic",
            ),
            journald_line("refused tailnet peer login=barelogin node=bare-node-name"),
            journald_line(
                "effective LibConfig lib_config=LibConfig { transport: TransportConfig { \
                 openh264_lib: Some(\"/opt/libopenh264.so\"), vaapi_device: Some(\"/dev/dri/renderD128\") }, \
                 access: AccessConfig { allowed_logins: [\"bob@example.com\", \"barelogin\"], \
                 allowed_tags: [\"tag:ops\"] }, diagnostics_config: DiagnosticsConfig { \
                 dump_frame_path: Some(\"/var/tmp/frame.bgra\") } }",
            ),
            journald_line("state_dir=/var/lib/ghostframe/tsnet dir=/var/lib/ghostframe"),
        ];
        let mut tokens = TokenTable::default();
        let records = parse_journald_json(lines.into_iter(), &mut tokens);
        assert_eq!(records.len(), 5);
        let serialized = serde_json::to_string(&records).unwrap();
        for leak in [
            "/tmp/.X11-unix/X0",
            "/tmp",
            "100.64.0.2",
            "bob@example.com",
            "workstation-42",
            "barelogin",
            "bare-node-name",
            "tag:ops",
            "/opt/libopenh264.so",
            "/dev/dri/renderD128",
            "/var/tmp/frame.bgra",
            "/var/lib/ghostframe",
        ] {
            assert!(
                !serialized.contains(leak),
                "leaked {leak:?} in {serialized}"
            );
        }
        assert!(
            records[0].body.contains("width=1920"),
            "{:?}",
            records[0].body
        );
    }

    fn parsed_client_sample(frame_seq: u32, input_echo: u32) -> TraceSample {
        TraceSample {
            frame_seq,
            input_echo,
            echo_source: 0,
            total_us: 1_000,
            server_us: 500,
            stages: [300, 200],
            captured_at_us: 1_000,
            presented_at_us: 2_000,
            client: ghostframe_diagnostics::ClientStages::default(),
        }
    }

    #[test]
    fn legacy_snapshot_parses_without_client_stages_and_reports_new_fields() {
        let old = serde_json::json!({
            "frame_seq": 1, "input_echo": 2, "total_us": 30,
            "server_us": 10, "stages": [4, 5], "captured_at_us": 6,
            "presented_at_us": 36
        });
        let s = trace_sample_from_json(&old).unwrap();
        assert_eq!(
            s.client,
            ghostframe_diagnostics::ClientStages::default()
        );
        let new = serde_json::json!({
            "frame_seq": 1, "input_echo": 2, "total_us": 30, "server_us": 10,
            "stages": [4, 5], "captured_at_us": 6, "presented_at_us": 36,
            "client_receive_us": 7, "client_decode_queue_us": 8,
            "client_decode_us": 9, "client_render_us": 10, "client_present_us": 11,
            "client_present_latch_us": 12, "client_codec": "h264",
            "client_decoder": "ffmpeg"
        });
        let s = trace_sample_from_json(&new).unwrap();
        assert_eq!(s.client.receive_us, Some(7));
        assert_eq!(s.client.codec, TraceCodec::H264);
        assert_eq!(s.client.decoder, TraceDecoder::Ffmpeg);
        assert_eq!(
            trace_sample_from_json(&serde_json::json!({
                "frame_seq": 1, "input_echo": 2, "total_us": 30, "server_us": 10,
                "client_receive_us": "bad"
            })),
            None
        );
    }

    #[test]
    fn merge_trace_samples_keeps_richer_client_stages_for_same_key() {
        let mut target = vec![parsed_client_sample(42, 1000)];
        let mut richer = parsed_client_sample(42, 1000);
        richer.client.receive_us = Some(5);
        merge_trace_samples(&mut target, &[richer]);
        assert_eq!(target[0].client.receive_us, Some(5));
        let poorer = parsed_client_sample(42, 1000);
        merge_trace_samples(&mut target, &[poorer]);
        assert_eq!(
            target[0].client.receive_us,
            Some(5),
            "poorer must not erase stages"
        );
    }
}
