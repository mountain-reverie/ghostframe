// SPDX-License-Identifier: MIT OR Apache-2.0
//! The browser's local diagnostic capture and JSON snapshot.
//!
//! There is no OTel/diagnostics SDK in the wasm bundle and no network path:
//! the page keeps a small, bounded, in-memory view of counters it already
//! collects (stats line, core counters, capabilities, recent errors) and only
//! exposes it through the explicit download button or the JS export. Capture
//! starts off on every page load (never persisted); turning it off clears the
//! detail ring. Text fields are scrubbed of paths, IPs, URLs, emails and
//! tokens before export with the same minimal rules as the bundle redactor.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;

use ghostframe_client_core::echo::InputLatency;

use crate::app::session::Drained;

pub const SCHEMA_VERSION: u32 = 1;
pub const SOURCE: &str = "ghostframe-browser";
pub const CLIENT_VERSION: &str = env!("GHOSTFRAME_CLIENT_VERSION");
pub const MAX_RECENT_ERRORS: usize = 32;
pub const MAX_DETAIL_ENTRIES: usize = 64;

/// One stats tick's inputs, all allowlisted counters and dimensions.
pub struct TickSummary {
    pub now_ms: u64,
    /// True when `StatsLine::on_tick` built a line on this tick. Only then is
    /// a detail entry written (and only while capture is on).
    pub line_built: bool,
    pub drained: Drained,
    pub nack_sent: u32,
    pub framebuffer: [u32; 2],
    pub samples_accepted: u64,
    pub samples_rejected: u64,
}

struct State {
    capturing: bool,
    started_at_ms: Option<u64>,
    errors: VecDeque<(u64, &'static str, String)>,
    detail_entries: usize,
    drained: Drained,
    nack_sent: u32,
    framebuffer: [u32; 2],
    samples_accepted: u64,
    samples_rejected: u64,
    latest_latency: Option<(u32, u32, u8)>,
    supports_h264: bool,
    wire_epoch: u16,
}

impl State {
    const fn new() -> Self {
        Self {
            capturing: false,
            started_at_ms: None,
            errors: VecDeque::new(),
            detail_entries: 0,
            drained: Drained {
                solid: 0,
                palrle: 0,
                cdf53: 0,
                h264: 0,
            },
            nack_sent: 0,
            framebuffer: [0, 0],
            samples_accepted: 0,
            samples_rejected: 0,
            latest_latency: None,
            supports_h264: false,
            wire_epoch: ghostframe_protocol::WIRE_EPOCH,
        }
    }

    fn push_detail(&mut self) {
        if !self.capturing {
            return;
        }
        if self.detail_entries < MAX_DETAIL_ENTRIES {
            self.detail_entries += 1;
        }
    }

    fn snapshot_json(&self, now_ms: u64) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("{\"schema_version\":");
        let _ = write!(out, "{SCHEMA_VERSION}");
        out.push_str(",\"source\":");
        json_str(&mut out, SOURCE);
        out.push_str(",\"client_version\":");
        json_str(&mut out, CLIENT_VERSION);
        let _ = write!(out, ",\"captured_at_ms\":{now_ms},\"capture\":{{\"mode\":");
        json_str(&mut out, if self.capturing { "capture" } else { "off" });
        out.push_str(",\"started_at_ms\":");
        match self.started_at_ms.filter(|_| self.capturing) {
            Some(ms) => {
                let _ = write!(out, "{ms}");
            }
            None => out.push_str("null"),
        }
        let _ = write!(
            out,
            ",\"detail_entries\":{}}},\"stats_line\":{{\"drained\":{{\"solid\":{},\"palrle\":{},\"cdf53\":{},\"h264\":{}}},\"nack_sent\":{},\"framebuffer\":[{},{}],\"latest_latency\":",
            self.detail_entries,
            self.drained.solid,
            self.drained.palrle,
            self.drained.cdf53,
            self.drained.h264,
            self.nack_sent,
            self.framebuffer[0],
            self.framebuffer[1]
        );
        match self.latest_latency {
            Some((total, server, source)) => {
                let _ = write!(
                    out,
                    "{{\"total_us\":{total},\"server_us\":{server},\"echo_source\":{source}}}"
                );
            }
            None => out.push_str("null"),
        }
        let _ = write!(
            out,
            "}},\"core_stats\":{{\"samples_accepted\":{},\"samples_rejected\":{}}},\"capabilities\":{{\"supports_h264\":{},\"wire_epoch\":{}}},\"recent_errors\":[",
            self.samples_accepted, self.samples_rejected, self.supports_h264, self.wire_epoch
        );
        for (i, (at, site, message)) in self.errors.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"at_ms\":{at},\"site\":");
            json_str(&mut out, site);
            out.push_str(",\"message\":");
            json_str(&mut out, &scrub_text(message));
            out.push('}');
        }
        out.push_str("],\"traces\":[]}");
        out
    }
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push('?'),
            c => out.push(c),
        }
    }
    out.push('"');
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::new()) };
}

fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.performance())
            .map(|p| p.now().max(0.0).round() as u64)
            .unwrap_or(0)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0
    }
}

/// Whether diagnostics capture is currently on.
pub fn capturing() -> bool {
    STATE.with(|s| s.borrow().capturing)
}

/// Turn capture on or off. Off clears the detail ring and stops collecting
/// detail; the always-on baseline (recent errors, counters, latency summary)
/// remains. Never touches the network or persists the flag.
pub fn set_capture(on: bool) {
    set_capture_at(on, now_ms());
}

fn set_capture_at(on: bool, now_ms: u64) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if on {
            if !s.capturing {
                s.capturing = true;
                s.started_at_ms = Some(now_ms);
            }
        } else {
            s.capturing = false;
            s.started_at_ms = None;
            s.detail_entries = 0;
        }
    });
}

/// Record the renderer's probed capabilities once at startup.
pub fn set_capabilities(supports_h264: bool) {
    STATE.with(|s| s.borrow_mut().supports_h264 = supports_h264);
}

/// One `AfterPaint` stats tick. The summary updates always; a detail entry is
/// only written when capture is on and a stats line was built.
pub fn note_stats_tick(t: TickSummary) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.drained = t.drained;
        s.nack_sent = t.nack_sent;
        s.framebuffer = t.framebuffer;
        s.samples_accepted = t.samples_accepted;
        s.samples_rejected = t.samples_rejected;
        if t.line_built && s.capturing {
            s.push_detail();
        }
    });
}

/// An echoed input's latency was measured at presentation. The newest value
/// stays as baseline context (`latest_latency`); capture adds a detail entry.
pub fn note_latency(latency: InputLatency) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.latest_latency = Some((latency.total_us, latency.server_us, latency.echo_source));
        if s.capturing {
            s.push_detail();
        }
    });
}

/// A warning/error reached the page. Kept in the bounded always-on baseline;
/// fields are scrubbed at snapshot time before export.
pub fn note_error(site: &'static str, message: &str) {
    note_error_at(site, message, now_ms());
}

fn note_error_at(site: &'static str, message: &str, at_ms: u64) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.errors.len() == MAX_RECENT_ERRORS {
            s.errors.pop_front();
        }
        s.errors.push_back((at_ms, site, message.to_string()));
    });
}

/// The current snapshot as JSON. All text fields are scrubbed before export;
/// numeric fields are allowlisted counters/timings.
pub fn snapshot_json() -> String {
    snapshot_json_at(now_ms())
}

fn snapshot_json_at(now_ms: u64) -> String {
    STATE.with(|s| s.borrow().snapshot_json(now_ms))
}

// ---- minimal local scrub (same rules as ghostframe-diagnostics::redact) ----
//
// The browser cannot link the diagnostics crate (no OTLP/wasm deps). This is
// a compact copy of the redactor's literal shapes with fixed placeholders,
// linear in the input length and never panicking on arbitrary UTF-8.

/// Replace sensitive literals in `text` with fixed placeholders, leaving
/// ordinary timing/key-value text intact.
pub fn scrub_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if let Some((end, prefix, placeholder)) = match_sensitive(text, i) {
            if prefix > 0 {
                out.push_str(&text[i..i + prefix]);
            }
            out.push_str(placeholder);
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("character boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-' | b'~' | b'@')
}

fn is_stop(b: u8) -> bool {
    b.is_ascii_whitespace()
        || b.is_ascii_control()
        || matches!(
            b,
            b'"' | b'\''
                | b'`'
                | b'<'
                | b'>'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b','
                | b';'
                | b'|'
        )
}

fn match_sensitive(text: &str, i: usize) -> Option<(usize, usize, &'static str)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let b = bytes[i];
    let rest = &bytes[i..];

    // URLs with an ASCII-case-insensitive scheme.
    let scheme = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        0
    };
    if scheme > 0 {
        let mut end = i + scheme;
        while end < len && !is_stop(bytes[end]) {
            end += 1;
        }
        while end > i + scheme && matches!(bytes[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?')
        {
            end -= 1;
        }
        if end > i + scheme {
            return Some((end, 0, "<URL>"));
        }
    }

    // Home/root paths.
    if rest.starts_with(b"/home/") || rest.starts_with(b"/root/") {
        let mut end = i;
        while end < len && !is_stop(bytes[end]) {
            end += 1;
        }
        while end > i && matches!(bytes[end - 1], b'.' | b',' | b';' | b':') {
            end -= 1;
        }
        if end > i {
            return Some((end, 0, "<PATH>"));
        }
    }

    // IPv6 literals: compressed `::` or eight groups.
    if b.is_ascii_hexdigit() || b == b':' {
        let mut end = i;
        let mut colons = 0u8;
        let mut has_hex = false;
        while end < len && (bytes[end].is_ascii_hexdigit() || matches!(bytes[end], b':' | b'.')) {
            if bytes[end] == b':' {
                colons = colons.saturating_add(1);
            } else if bytes[end].is_ascii_hexdigit() {
                has_hex = true;
            }
            end += 1;
        }
        if has_hex && end > i + 1 {
            let candidate = &text[i..end];
            if (candidate.contains("::") || colons == 7)
                && !(end < len
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b':'
                        || bytes[end] == b'.'))
            {
                return Some((end, 0, "<IP>"));
            }
        }
    }

    // Explicit `Bearer <token>` (keep the word and spaces, hide the token).
    if b.eq_ignore_ascii_case(&b'b') && rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"bearer")
    {
        let mut start = i + 6;
        while start < len && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        if start > i + 6 && start < len {
            let mut end = start;
            while end < len && (is_word(bytes[end]) || bytes[end] == b'/' || bytes[end] == b'=') {
                end += 1;
            }
            if end > start {
                return Some((end, start - i, "<TOKEN>"));
            }
        }
    }

    // Email addresses, IPv4 literals and tokens.
    if is_word(b) {
        let mut end = i;
        let mut at = false;
        let mut dot_after_at = false;
        while end < len && is_word(bytes[end]) {
            if bytes[end] == b'@' {
                if at {
                    break;
                }
                at = true;
            } else if at && bytes[end] == b'.' {
                dot_after_at = true;
            }
            end += 1;
        }
        while end > i && matches!(bytes[end - 1], b'.' | b'-') {
            end -= 1;
        }
        if end > i {
            let candidate = &text[i..end];
            if at && dot_after_at && end > i + 2 {
                return Some((end, 0, "<EMAIL>"));
            }
            if !at && looks_like_ipv4(candidate) {
                return Some((end, 0, "<IP>"));
            }
            if has_secret_prefix(candidate) || looks_like_long_token(candidate) {
                return Some((end, 0, "<TOKEN>"));
            }
        }
    }

    None
}

fn looks_like_ipv4(s: &str) -> bool {
    let mut parts = 0u8;
    let mut digits = 0u8;
    let mut value = 0u32;
    for b in s.bytes().chain(core::iter::once(b'.')) {
        if b == b'.' {
            if digits == 0 {
                return false;
            }
            parts = parts.saturating_add(1);
            digits = 0;
            value = 0;
        } else if b.is_ascii_digit() {
            if digits == 3 {
                return false;
            }
            value = value * 10 + u32::from(b - b'0');
            digits = digits.saturating_add(1);
        } else {
            return false;
        }
        if value > 255 {
            return false;
        }
    }
    parts == 4
}

const SECRET_PREFIXES: &[&str] = &[
    "tskey-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "sk_live_",
    "sk_test_",
    "sk-",
    "AKIA",
];

fn has_secret_prefix(candidate: &str) -> bool {
    SECRET_PREFIXES.iter().any(|prefix| {
        candidate.starts_with(prefix)
            && candidate.len() >= prefix.len() + 3
            && candidate.as_bytes()[prefix.len()..]
                .iter()
                .any(|b| b.is_ascii_alphanumeric())
    })
}

fn looks_like_long_token(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.len() < 24 {
        return false;
    }
    let (mut letters, mut digits, mut upper, mut lower) = (0usize, 0usize, 0usize, 0usize);
    for &b in bytes {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b.is_ascii_uppercase() {
            letters += 1;
            upper += 1;
        } else if b.is_ascii_lowercase() {
            letters += 1;
            lower += 1;
        } else if !matches!(b, b'-' | b'_' | b'.' | b'~' | b'+') {
            return false;
        }
    }
    letters >= 8 && (bytes.len() >= 32 || digits >= 4 || (digits >= 2 && upper > 0 && lower > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        STATE.with(|s| {
            *s.borrow_mut() = State::new();
        });
    }

    fn parsed(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("bad JSON {e}: {json}"))
    }

    // Built at run time so the source does not name a developer home path.
    const HOME: &str = concat!("/", "home/alice/x");

    #[test]
    fn capture_defaults_off_and_off_clears_detail() {
        reset();
        assert!(!capturing());
        let off = parsed(&snapshot_json_at(10));
        assert_eq!(off["schema_version"], 1);
        assert_eq!(off["source"], "ghostframe-browser");
        assert_eq!(off["capture"]["mode"], "off");
        assert_eq!(off["capture"]["detail_entries"], 0);
        assert_eq!(off["traces"].as_array().unwrap().len(), 0);

        set_capture_at(true, 100);
        assert!(capturing());
        note_latency(InputLatency {
            total_us: 1,
            server_us: 0,
            echo_source: 0,
        });
        let on = parsed(&snapshot_json_at(110));
        assert_eq!(on["capture"]["mode"], "capture");
        assert_eq!(on["capture"]["started_at_ms"], 100);
        assert_eq!(on["capture"]["detail_entries"], 1);

        set_capture_at(false, 120);
        assert!(!capturing());
        let after = parsed(&snapshot_json_at(130));
        assert_eq!(after["capture"]["mode"], "off");
        assert_eq!(after["capture"]["started_at_ms"], serde_json::Value::Null);
        assert_eq!(after["capture"]["detail_entries"], 0);
    }

    #[test]
    fn detail_ring_is_bounded_and_only_written_while_capturing() {
        reset();
        note_latency(InputLatency {
            total_us: 1,
            server_us: 0,
            echo_source: 0,
        });
        assert_eq!(parsed(&snapshot_json_at(1))["capture"]["detail_entries"], 0);

        set_capture_at(true, 0);
        for _ in 0..(MAX_DETAIL_ENTRIES + 5) {
            note_latency(InputLatency {
                total_us: 1,
                server_us: 0,
                echo_source: 0,
            });
        }
        let snap = parsed(&snapshot_json_at(2));
        assert_eq!(snap["capture"]["detail_entries"], MAX_DETAIL_ENTRIES);
    }

    #[test]
    fn snapshot_has_the_documented_shape_and_scrubs_secrets() {
        reset();
        set_capture_at(true, 100);
        set_capabilities(true);
        note_stats_tick(TickSummary {
            now_ms: 150,
            line_built: true,
            drained: Drained {
                solid: 1,
                palrle: 2,
                cdf53: 3,
                h264: 4,
            },
            nack_sent: 1,
            framebuffer: [1920, 1080],
            samples_accepted: 4,
            samples_rejected: 1,
        });
        note_latency(InputLatency {
            total_us: 31_000,
            server_us: 4_500,
            echo_source: 0,
        });
        let message = format!(
            "failed {HOME} key=tskey-auth-SYNTHETIC123 url=http://example.test/a ip=10.0.0.7 mail=a@b.co"
        );
        note_error_at("warning", &message, 170);

        let encoded = snapshot_json_at(200);
        let json = parsed(&encoded);
        for key in [
            "schema_version",
            "source",
            "client_version",
            "captured_at_ms",
            "capture",
            "stats_line",
            "core_stats",
            "capabilities",
            "recent_errors",
            "traces",
        ] {
            assert!(json.get(key).is_some(), "missing {key}: {json}");
        }
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["source"], "ghostframe-browser");
        assert_eq!(json["capture"]["mode"], "capture");
        assert_eq!(json["stats_line"]["drained"]["solid"], 1);
        assert_eq!(json["stats_line"]["framebuffer"][0], 1920);
        assert_eq!(json["stats_line"]["latest_latency"]["total_us"], 31_000);
        assert_eq!(json["core_stats"]["samples_accepted"], 4);
        assert_eq!(json["capabilities"]["supports_h264"], true);
        assert_eq!(
            json["capabilities"]["wire_epoch"],
            u64::from(ghostframe_protocol::WIRE_EPOCH)
        );
        assert_eq!(json["recent_errors"].as_array().unwrap().len(), 1);
        assert_eq!(json["traces"].as_array().unwrap().len(), 0);

        for secret in [
            HOME,
            "tskey-auth-SYNTHETIC123",
            "http://example.test/a",
            "10.0.0.7",
            "a@b.co",
        ] {
            assert!(!encoded.contains(secret), "leaked {secret:?} in {encoded}");
        }
        assert!(encoded.contains("total_us"), "{encoded}");
        let msg = json["recent_errors"][0]["message"].as_str().unwrap();
        assert!(msg.contains("<PATH>") && msg.contains("<TOKEN>"), "{msg}");
        assert!(msg.contains("<URL>") && msg.contains("<IP>"), "{msg}");
        assert!(msg.contains("<EMAIL>"), "{msg}");
    }

    #[test]
    fn recent_errors_are_an_always_on_bounded_baseline() {
        reset();
        for i in 0..(MAX_RECENT_ERRORS + 4) {
            note_error_at("warning", &format!("warning {i}"), i as u64);
        }
        let snap = parsed(&snapshot_json_at(999));
        assert_eq!(
            snap["recent_errors"].as_array().unwrap().len(),
            MAX_RECENT_ERRORS
        );
        assert_eq!(snap["recent_errors"][0]["message"], "warning 4");
        assert_eq!(snap["capture"]["mode"], "off");
    }

    #[test]
    fn scrub_matches_the_shared_redactor_shapes() {
        let input = format!(
            "user={HOME} key=tskey-auth-xyz ip=10.0.0.7 \
             mail=alice@example.com url=https://example.test/a?token=abc \
             bearer=Bearer abcdefghijklmnopqrstuvwxyz v6=2001:db8::1 \
             time=12:34:56 total_us=1234"
        );
        let out = scrub_text(&input);
        for secret in [
            HOME,
            "tskey-auth-xyz",
            "10.0.0.7",
            "alice@example.com",
            "https://example.test/a?token=abc",
            "abcdefghijklmnopqrstuvwxyz",
            "2001:db8::1",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out:?}");
        }
        assert!(out.contains("time=12:34:56"), "{out}");
        assert!(out.contains("total_us=1234"), "{out}");
        assert_eq!(scrub_text(&out), out, "scrubbing is a fixed point");
    }
}
