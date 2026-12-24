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

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ghostframe_client_core::ClientCore;
use ghostframe_client_core::echo::InputLatency;
#[cfg(not(target_arch = "wasm32"))]
use ghostframe_client_core::trace::TraceSample;

use crate::app::session::Drained;

pub const SCHEMA_VERSION: u32 = 1;
pub const SOURCE: &str = "ghostframe-browser";
pub const CLIENT_VERSION: &str = env!("GHOSTFRAME_CLIENT_VERSION");
pub const MAX_RECENT_ERRORS: usize = 32;
pub const MAX_DETAIL_ENTRIES: usize = 64;

struct State {
    capturing: bool,
    errors: Vec<String>,
    detail_entries: usize,
    drained: Drained,
    samples_accepted: u64,
    samples_rejected: u64,
    latest_latency: Option<(u32, u32)>,
}

impl State {
    const fn new() -> Self {
        Self {
            capturing: false,
            errors: Vec::new(),
            detail_entries: 0,
            drained: Drained {
                solid: 0,
                palrle: 0,
                cdf53: 0,
                h264: 0,
            },
            samples_accepted: 0,
            samples_rejected: 0,
            latest_latency: None,
        }
    }

    fn push_detail(&mut self) {
        if self.capturing && self.detail_entries < MAX_DETAIL_ENTRIES {
            self.detail_entries += 1;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn snapshot_json(&self, now_ms: u64, traces: &[TraceSample]) -> String {
        let latency = match self.latest_latency {
            Some((total, server)) => {
                format!("{{\"total_us\":{total},\"server_us\":{server}}}")
            }
            None => "null".to_string(),
        };
        let mut errors = String::new();
        for message in &self.errors {
            if !errors.is_empty() {
                errors.push(',');
            }
            errors.push_str(&format!(
                "{{\"message\":\"{}\"}}",
                json_escape(&scrub_text(message))
            ));
        }
        let mut trace_json = String::new();
        for sample in traces {
            if !trace_json.is_empty() {
                trace_json.push(',');
            }
            trace_json.push_str(&format!(
                "{{\"frame_seq\":{},\"input_echo\":{},\"echo_source\":{},\"total_us\":{},\"server_us\":{},\"stages\":[{},{}],\"captured_at_us\":{},\"presented_at_us\":{}}}",
                sample.frame_seq,
                sample.input_echo,
                sample.echo_source,
                sample.total_us,
                sample.server_us,
                sample.stages[0],
                sample.stages[1],
                sample.captured_at_us,
                sample.presented_at_us,
            ));
        }
        format!(
            "{{\"schema_version\":{SCHEMA_VERSION},\"source\":\"{SOURCE}\",\"client_version\":\"{CLIENT_VERSION}\",\"captured_at_ms\":{now_ms},\"capture\":{{\"mode\":\"{}\",\"detail_entries\":{}}},\"stats_line\":{{\"drained\":[{},{},{},{}],\"latest_latency\":{latency}}},\"core_stats\":{{\"samples_accepted\":{},\"samples_rejected\":{}}},\"capabilities\":{{\"supports_h264\":{}}},\"recent_errors\":[{errors}],\"traces\":[{trace_json}]}}",
            if self.capturing { "capture" } else { "off" },
            self.detail_entries,
            self.drained.solid,
            self.drained.palrle,
            self.drained.cdf53,
            self.drained.h264,
            self.samples_accepted,
            self.samples_rejected,
            CAP.with(|c| c.get())
        )
    }
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::new()) };
    static CAP: Cell<bool> = const { Cell::new(false) };
    /// The live browser core, so capture toggles and snapshots can reach its
    /// bounded trace sample ring. Null before a session exists; the pointed-to
    /// core is kept alive for the page lifetime by the attached `Rc`.
    static CORE: Cell<*const RefCell<ClientCore>> = const { Cell::new(std::ptr::null()) };
}

/// Register the active core; its capture flag follows the current page state.
#[cfg_attr(
    not(any(target_arch = "wasm32", test)),
    allow(
        dead_code,
        reason = "called by the wasm app::client; host lib builds compile the caller out and only host tests call it"
    )
)]
pub(crate) fn attach_core(core: Rc<RefCell<ClientCore>>) {
    core.borrow_mut().set_trace_capture(capturing());
    let ptr = Rc::into_raw(core);
    CORE.with(|slot| slot.set(ptr));
}

#[cfg(not(target_arch = "wasm32"))]
fn trace_samples() -> Vec<TraceSample> {
    CORE.with(|slot| {
        let ptr = slot.get();
        if ptr.is_null() {
            return Vec::new();
        }
        // SAFETY: see `attach_core`; the core outlives the page/test.
        unsafe { &*ptr }
            .try_borrow()
            .map(|core| core.trace_samples().to_vec())
            .unwrap_or_default()
    })
}

fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        crate::app::client::now_ms().max(0.0).round() as u64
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
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.capturing = on;
        if !on {
            s.detail_entries = 0;
        }
    });
    CORE.with(|slot| {
        let ptr = slot.get();
        if !ptr.is_null() {
            // SAFETY: `attach_core` leaks an `Rc` to this core for the page
            // lifetime, so the pointer stays valid and is never dropped here.
            unsafe { &*ptr }.borrow_mut().set_trace_capture(on);
        }
    });
}

/// Record the renderer's probed capabilities once at startup.
pub fn set_capabilities(supports_h264: bool) {
    CAP.with(|c| c.set(supports_h264));
}

/// One built stats line. The summary updates and, while capture is on, records
/// a detail entry.
pub fn note_stats(drained: Drained, accepted: u64, rejected: u64) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.drained = drained;
        s.samples_accepted = accepted;
        s.samples_rejected = rejected;
        s.push_detail();
    });
}

/// An echoed input's latency was measured at presentation. The newest value
/// stays as baseline context (`latest_latency`); capture adds a detail entry.
pub fn note_latency(latency: InputLatency) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.latest_latency = Some((latency.total_us, latency.server_us));
        s.push_detail();
    });
}

/// A warning/error reached the page. Kept in the bounded always-on baseline;
/// fields are scrubbed at snapshot time before export.
pub fn note_error(message: &str) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.errors.len() == MAX_RECENT_ERRORS {
            s.errors.remove(0);
        }
        s.errors.push(message.to_string());
    });
}

/// The current snapshot as JSON. All text fields are scrubbed before export;
/// numeric fields are allowlisted counters/timings.
pub fn snapshot_json() -> String {
    snapshot_json_at(now_ms())
}

#[cfg(not(target_arch = "wasm32"))]
fn snapshot_json_at(now_ms: u64) -> String {
    let traces = trace_samples();
    STATE.with(|s| s.borrow().snapshot_json(now_ms, &traces))
}

#[cfg(target_arch = "wasm32")]
fn snapshot_json_at(now_ms: u64) -> String {
    use wasm_bindgen::JsValue as V;
    const JS: &str = concat!(
        r#"const sc=s=>({message:s.replace(/https?:\/\/\S+|\/(?:home|root)\/\S+|\b(?:tskey-|github_pat_|gh[pous]_|xox[abp]-|sk[_-]|AKIA)[\w.~+@:%-]*|\bBearer\s+\S+|[^\s@]+@[^\s@]+\.[^\s@]+|\d{1,3}(?:\.\d{1,3}){3}|[0-9a-f:]*::[0-9a-f:.]+|(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}|[\w.~+@:%-]{24,}/gi,m=>/^h/i.test(m)?'<URL>':m[0]=='/'?'<PATH>':m.includes('@')?'<EMAIL>':m.includes(' ')?'Bearer <TOKEN>':m.includes(':')?'<IP>':'<TOKEN>')});const tr=[];for(let i=10;i<v.length;i+=9)tr.push({frame_seq:v[i],input_echo:v[i+1],echo_source:v[i+2],total_us:v[i+3],server_us:v[i+4],stages:[v[i+5],v[i+6]],captured_at_us:v[i+7],presented_at_us:v[i+8]});return JSON.stringify({schema_version:1,source:"ghostframe-browser",client_version:""#,
        env!("GHOSTFRAME_CLIENT_VERSION"),
        r#"",captured_at_ms:v[0],capture:{mode:v[1]&2?'capture':'off',detail_entries:v[1]>>2},stats_line:{drained:[v[2],v[3],v[4],v[5]],latest_latency:v[6]<0?null:{total_us:v[6],server_us:v[7]}},core_stats:{samples_accepted:v[8],samples_rejected:v[9]},capabilities:{supports_h264:!!(v[1]&1)},recent_errors:e?e.split('\n').map(sc):[],traces:tr})"#
    );
    let mut buf = [0f64; 10 + 9 * 32];
    buf[0] = now_ms as f64;
    let errors = STATE.with(|s| {
        let s = s.borrow();
        buf[1] = f64::from(
            (s.detail_entries as u32) << 2
                | u32::from(s.capturing) << 1
                | u32::from(CAP.with(|c| c.get())),
        );
        buf[2] = f64::from(s.drained.solid);
        buf[3] = f64::from(s.drained.palrle);
        buf[4] = f64::from(s.drained.cdf53);
        buf[5] = f64::from(s.drained.h264);
        let (lt, ls) = match s.latest_latency {
            Some((total, server)) => (i64::from(total), i64::from(server)),
            None => (-1, -1),
        };
        buf[6] = lt as f64;
        buf[7] = ls as f64;
        buf[8] = s.samples_accepted as f64;
        buf[9] = s.samples_rejected as f64;
        s.errors.join("\n")
    });
    let mut len = 10;
    CORE.with(|slot| {
        let ptr = slot.get();
        if ptr.is_null() {
            return;
        }
        // SAFETY: see `attach_core`; the core outlives the page.
        let core = unsafe { &*ptr }.borrow();
        for sample in core.trace_samples().iter().take(32) {
            let start = len;
            buf[start] = f64::from(sample.frame_seq);
            buf[start + 1] = f64::from(sample.input_echo);
            buf[start + 2] = f64::from(sample.echo_source);
            buf[start + 3] = f64::from(sample.total_us);
            buf[start + 4] = f64::from(sample.server_us);
            buf[start + 5] = f64::from(sample.stages[0]);
            buf[start + 6] = f64::from(sample.stages[1]);
            buf[start + 7] = sample.captured_at_us as f64;
            buf[start + 8] = sample.presented_at_us as f64;
            len += 9;
        }
    });
    let numbers = js_sys::Float64Array::new_from_slice(&buf[..len]);
    js_sys::Function::new_with_args("v,e", JS)
        .call2(&V::NULL, &numbers, &V::from_str(&errors))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

// ---- minimal local scrub (same rules as ghostframe-diagnostics::redact) ----
//
// The browser cannot link the diagnostics crate (no OTLP/wasm deps). This is
// a compact copy of the redactor's literal shapes with fixed placeholders,
// linear in the input length and never panicking on arbitrary UTF-8.

/// Replace sensitive literals in `text` with fixed placeholders, leaving
/// ordinary timing/key-value text intact.
#[inline(never)]
#[cfg(any(not(target_arch = "wasm32"), test))]
pub fn scrub_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let b = bytes[i];
        if bytes[i..].starts_with(b"/home/") || bytes[i..].starts_with(b"/root/") {
            while i < bytes.len() && !is_stop(bytes[i]) {
                i += 1;
            }
            out.push_str("<PATH>");
        } else if is_http(&bytes[i..]) {
            while i < bytes.len() && !is_stop(bytes[i]) {
                i += 1;
            }
            out.push_str("<URL>");
        } else if i + 6 < bytes.len()
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && bytes[i + 6].is_ascii_whitespace()
        {
            out.push_str(&text[i..i + 6]);
            i += 6;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                out.push(bytes[i] as char);
                i += 1;
            }
            let start = i;
            while i < bytes.len() && (is_tok(bytes[i]) || bytes[i] == b'/' || bytes[i] == b'=') {
                i += 1;
            }
            if i > start {
                out.push_str("<TOKEN>");
            }
        } else if is_tok(b) {
            let start = i;
            while i < bytes.len() && is_tok(bytes[i]) {
                i += 1;
            }
            let tok = &text[start..i];
            if tok.bytes().any(|b| b == b'@') && tok.bytes().any(|b| b == b'.') {
                out.push_str("<EMAIL>");
            } else if looks_like_ip(tok) {
                out.push_str("<IP>");
            } else if has_secret_prefix(tok) || looks_like_long_token(tok) {
                out.push_str("<TOKEN>");
            } else {
                out.push_str(tok);
            }
        } else {
            let ch = rest.chars().next().expect("character boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[cfg(any(not(target_arch = "wasm32"), test))]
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

#[cfg(any(not(target_arch = "wasm32"), test))]
fn is_tok(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-' | b'~' | b'@' | b':')
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn is_http(rest: &[u8]) -> bool {
    (rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://"))
        || (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://"))
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn looks_like_ip(tok: &str) -> bool {
    let colons = tok.bytes().filter(|&b| b == b':').count();
    if colons == 0 {
        let mut parts = 0;
        for part in tok.split('.') {
            if part.is_empty()
                || part.len() > 3
                || !part.bytes().all(|b| b.is_ascii_digit())
                || part.bytes().fold(0u32, |v, b| v * 10 + u32::from(b - b'0')) > 255
            {
                return false;
            }
            parts += 1;
        }
        return parts == 4;
    }
    (tok.as_bytes().windows(2).any(|w| w == b"::") || colons == 7)
        && tok
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn has_secret_prefix(tok: &str) -> bool {
    const PREFIXES: &[&str] = &[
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
    PREFIXES.iter().any(|prefix| {
        tok.starts_with(prefix)
            && tok.len() >= prefix.len() + 3
            && tok.as_bytes()[prefix.len()..]
                .iter()
                .any(|b| b.is_ascii_alphanumeric())
    })
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn looks_like_long_token(tok: &str) -> bool {
    tok.len() >= 24 && tok.bytes().any(|b| b.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        STATE.with(|s| {
            *s.borrow_mut() = State::new();
        });
        CORE.with(|c| {
            c.set(std::ptr::null());
        });
    }

    fn latency() -> InputLatency {
        InputLatency {
            total_us: 1,
            server_us: 0,
            echo_source: 0,
            frame_seq: 1,
            input_echo: 2,
            stages: [0, 0],
        }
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

        set_capture(true);
        assert!(capturing());
        note_latency(latency());
        let on = parsed(&snapshot_json_at(110));
        assert_eq!(on["capture"]["mode"], "capture");
        assert_eq!(on["capture"]["detail_entries"], 1);

        set_capture(false);
        assert!(!capturing());
        let after = parsed(&snapshot_json_at(130));
        assert_eq!(after["capture"]["mode"], "off");
        assert_eq!(after["capture"]["detail_entries"], 0);
    }

    #[test]
    fn detail_ring_is_bounded_and_only_written_while_capturing() {
        reset();
        note_latency(latency());
        assert_eq!(parsed(&snapshot_json_at(1))["capture"]["detail_entries"], 0);

        set_capture(true);
        for _ in 0..(MAX_DETAIL_ENTRIES + 5) {
            note_latency(latency());
        }
        let snap = parsed(&snapshot_json_at(2));
        assert_eq!(snap["capture"]["detail_entries"], MAX_DETAIL_ENTRIES);
    }

    #[test]
    fn snapshot_has_the_documented_shape_and_scrubs_secrets() {
        reset();
        set_capture(true);
        set_capabilities(true);
        note_stats(
            Drained {
                solid: 1,
                palrle: 2,
                cdf53: 3,
                h264: 4,
            },
            4,
            1,
        );
        note_latency(InputLatency {
            total_us: 31_000,
            server_us: 4_500,
            echo_source: 0,
            frame_seq: 10,
            input_echo: 1_000,
            stages: [2_000, 2_500],
        });
        let message = format!(
            "failed {HOME} key=tskey-auth-SYNTHETIC123 url=http://example.test/a ip=10.0.0.7 mail=a@b.co"
        );
        note_error(&message);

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
        assert_eq!(json["stats_line"]["drained"][0], 1);
        assert_eq!(json["stats_line"]["latest_latency"]["total_us"], 31_000);
        assert_eq!(json["core_stats"]["samples_accepted"], 4);
        assert_eq!(json["capabilities"]["supports_h264"], true);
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
    fn trace_samples_are_in_snapshot_only_while_capturing() {
        use ghostframe_client_core::{ClientConfig, ClientCore};
        reset();
        let core = Rc::new(RefCell::new(ClientCore::new(ClientConfig::default(), 0)));
        attach_core(Rc::clone(&core));
        let sample = InputLatency {
            total_us: 31_000,
            server_us: 4_500,
            echo_source: 1,
            frame_seq: 12,
            input_echo: 1_000,
            stages: [2_000, 2_500],
        };
        core.borrow_mut().record_trace_sample(sample, 40_000);
        assert_eq!(
            parsed(&snapshot_json_at(10))["traces"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "off records nothing"
        );

        set_capture(true);
        core.borrow_mut().record_trace_sample(sample, 40_000);
        let snap = parsed(&snapshot_json_at(20));
        assert_eq!(snap["traces"].as_array().unwrap().len(), 1);
        let trace = &snap["traces"][0];
        assert_eq!(trace["frame_seq"], 12);
        assert_eq!(trace["input_echo"], 1_000);
        assert_eq!(trace["echo_source"], 1);
        assert_eq!(trace["total_us"], 31_000);
        assert_eq!(trace["server_us"], 4_500);
        assert_eq!(trace["stages"][0], 2_000);
        assert_eq!(trace["stages"][1], 2_500);
        assert_eq!(trace["captured_at_us"], 1_000);
        assert_eq!(trace["presented_at_us"], 40_000);

        set_capture(false);
        assert_eq!(
            parsed(&snapshot_json_at(30))["traces"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "turning capture off clears the trace ring"
        );
        assert!(core.borrow().trace_samples().is_empty());
    }

    #[test]
    fn recent_errors_are_an_always_on_bounded_baseline() {
        reset();
        for i in 0..(MAX_RECENT_ERRORS + 4) {
            note_error(&format!("warning {i}"));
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
            "user={HOME} key=tskey-auth-xyz key2=sk-secret12345 ip=10.0.0.7 \
             mail=alice@example.com url=https://example.test/a?token=abc \
             gh=ghp_short123 gho=gho_short123 ghx=ghu_short123 ghz=ghs_short123 \
             pat=github_pat_short123 xb=xoxb-abc xp=xoxp-abc xa=xoxa-abc \
             live=sk_live_abc test=sk_test_abc sk=sk-abc akia=AKIA12345 \
             punct=ghp_short+secretPLUS123 skp=sk-abc~secretTILDE456 \
             at=ghp_short@secretAT789 colon=tskey-auth:secretCOLON012 \
             pct=sk-abc%secretPCT345 \
             bearer=Bearer abc123 v6=2001:db8::1 full=2001:db8:0:0:0:0:0:1 \
             time=12:34:56 total_us=1234"
        );
        let out = scrub_text(&input);
        for secret in [
            HOME,
            "tskey-auth-xyz",
            "sk-secret12345",
            "10.0.0.7",
            "alice@example.com",
            "https://example.test/a?token=abc",
            "ghp_short123",
            "gho_short123",
            "ghu_short123",
            "ghs_short123",
            "github_pat_short123",
            "xoxb-abc",
            "xoxp-abc",
            "xoxa-abc",
            "sk_live_abc",
            "sk_test_abc",
            "sk-abc",
            "AKIA12345",
            "ghp_short+secretPLUS123",
            "secretPLUS123",
            "sk-abc~secretTILDE456",
            "secretTILDE456",
            "ghp_short@secretAT789",
            "secretAT789",
            "tskey-auth:secretCOLON012",
            "secretCOLON012",
            "sk-abc%secretPCT345",
            "secretPCT345",
            "abc123",
            "2001:db8::1",
            "2001:db8:0:0:0:0:0:1",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out:?}");
        }
        assert!(out.contains("Bearer <TOKEN>"), "{out}");
        assert!(out.contains("time=12:34:56"), "{out}");
        assert!(out.contains("total_us=1234"), "{out}");
        assert_eq!(scrub_text(&out), out, "scrubbing is a fixed point");
    }
}
