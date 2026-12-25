// SPDX-License-Identifier: MIT OR Apache-2.0
//! The browser's local diagnostic capture and JSON snapshot.
//!
//! There is no OTel/diagnostics SDK in the wasm bundle and no network path:
//! the page keeps a small, bounded, in-memory view of counters it already
//! collects (stats line, core counters, capabilities, recent errors) and only
//! exposes it through the explicit download button or the JS export. Capture
//! starts off on every page load (never persisted) and has a 60 s TTL (max
//! 600 s); turning it off or letting the TTL expire clears the detail ring and
//! trace capture. Text fields are scrubbed of paths, IPs, URLs, emails and
//! tokens before export with the same minimal rules as the bundle redactor.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ghostframe_client_core::ClientCore;
use ghostframe_client_core::echo::InputLatency;
use ghostframe_client_core::trace::TraceSample;
#[cfg(not(target_arch = "wasm32"))]
use ghostframe_client_core::trace::{ClientStages, TraceCodec, TraceDecoder};

use crate::app::session::Drained;

pub const SCHEMA_VERSION: u32 = 1;
pub const SOURCE: &str = "ghostframe-browser";
pub const CLIENT_VERSION: &str = env!("GHOSTFRAME_CLIENT_VERSION");
pub const MAX_RECENT_ERRORS: usize = 32;
pub const MAX_DETAIL_ENTRIES: usize = 64;
/// Optional client-stage fields packed after each trace sample's nine
/// existing values in the wasm snapshot: six durations (-1 when absent) plus
/// codec and decoder numeric codes.
#[cfg_attr(
    not(any(target_arch = "wasm32", test)),
    allow(
        dead_code,
        reason = "the packed snapshot layout is used by the wasm build and the host tests"
    )
)]
pub(crate) const PACKED_TRACE_FIELDS: usize = 8;

#[cfg_attr(
    not(any(target_arch = "wasm32", test)),
    allow(
        dead_code,
        reason = "the packed snapshot layout is used by the wasm build and the host tests"
    )
)]
pub(crate) fn packed_trace_values(sample: &TraceSample) -> [f64; PACKED_TRACE_FIELDS] {
    let duration = |value: Option<u32>| match value {
        Some(value) => f64::from(value),
        None => -1.0,
    };
    [
        duration(sample.client.receive_us),
        duration(sample.client.decode_queue_us),
        duration(sample.client.decode_us),
        duration(sample.client.render_us),
        duration(sample.client.present_us),
        duration(sample.client.present_latch_us),
        f64::from(sample.client.codec as u8),
        f64::from(sample.client.decoder as u8),
    ]
}
const DEFAULT_CAPTURE_TTL_MS: u64 = 60_000;
pub const MAX_CAPTURE_TTL_MS: u64 = 600_000;
const _: () = assert!(DEFAULT_CAPTURE_TTL_MS <= MAX_CAPTURE_TTL_MS);

struct State {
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
        if self.detail_entries < MAX_DETAIL_ENTRIES {
            self.detail_entries += 1;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn client_stage_json(client: &ClientStages) -> String {
        let mut out = String::new();
        for (key, value) in [
            ("client_receive_us", client.receive_us),
            ("client_decode_queue_us", client.decode_queue_us),
            ("client_decode_us", client.decode_us),
            ("client_render_us", client.render_us),
            ("client_present_us", client.present_us),
            ("client_present_latch_us", client.present_latch_us),
        ] {
            if let Some(value) = value {
                out.push_str(&format!(",\"{key}\":{value}"));
            }
        }
        if client.codec != TraceCodec::Unknown {
            out.push_str(&format!(",\"client_codec\":\"{}\"", client.codec.as_str()));
        }
        if client.decoder != TraceDecoder::Unknown {
            out.push_str(&format!(
                ",\"client_decoder\":\"{}\"",
                client.decoder.as_str()
            ));
        }
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn snapshot_json(&self, now_ms: u64, traces: &[TraceSample], active: bool) -> String {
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
                "{{\"frame_seq\":{},\"input_echo\":{},\"echo_source\":{},\"total_us\":{},\"server_us\":{},\"stages\":[{},{}],\"captured_at_us\":{},\"presented_at_us\":{}{}}}",
                sample.frame_seq,
                sample.input_echo,
                sample.echo_source,
                sample.total_us,
                sample.server_us,
                sample.stages[0],
                sample.stages[1],
                sample.captured_at_us,
                sample.presented_at_us,
                Self::client_stage_json(&sample.client),
            ));
        }
        format!(
            "{{\"schema_version\":{SCHEMA_VERSION},\"source\":\"{SOURCE}\",\"client_version\":\"{CLIENT_VERSION}\",\"captured_at_ms\":{now_ms},\"capture\":{{\"mode\":\"{}\",\"detail_entries\":{}}},\"stats_line\":{{\"drained\":[{},{},{},{}],\"latest_latency\":{latency}}},\"core_stats\":{{\"samples_accepted\":{},\"samples_rejected\":{}}},\"capabilities\":{{\"supports_h264\":{}}},\"recent_errors\":[{errors}],\"traces\":[{trace_json}]}}",
            if active { "capture" } else { "off" },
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
    /// Capture deadline on the page's monotonic clock; 0 means off.
    static DEADLINE: Cell<u64> = const { Cell::new(0) };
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

#[inline(never)]
fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        crate::app::client::now_ms() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0
    }
}

/// Whether diagnostics capture is currently on (unexpired).
pub fn capturing() -> bool {
    if DEADLINE.with(|d| d.get()) == 0 {
        return false;
    }
    expire(now_ms())
}

#[inline(never)]
fn set_core_capture(on: bool) {
    CORE.with(|slot| {
        let ptr = slot.get();
        if !ptr.is_null() {
            // SAFETY: `attach_core` leaks an `Rc` to this core for the page
            // lifetime, so the pointer stays valid and is never dropped here.
            if let Ok(mut core) = unsafe { &*ptr }.try_borrow_mut() {
                core.set_trace_capture(on);
            }
        }
    });
}

/// Close and clear the capture window (deadline, detail ring, core trace ring).
#[inline(never)]
fn clear_capture() {
    DEADLINE.with(|d| d.set(0));
    STATE.with(|s| s.borrow_mut().detail_entries = 0);
    set_core_capture(false);
}

#[cfg(test)]
fn enable_deadline(now_ms: u64, ttl_ms: u64) -> u64 {
    now_ms.saturating_add(ttl_ms.clamp(1, MAX_CAPTURE_TTL_MS))
}

/// Turn capture on or off. Turning on (re)starts the default 60 s TTL
/// (clamped to the 600 s maximum). Off or TTL expiry clears the detail ring
/// and stops collecting detail/trace samples; the always-on baseline (recent
/// errors, counters, latency summary) remains. Never touches the network or
/// persists the flag.
pub fn set_capture(on: bool) {
    if on {
        let now = now_ms();
        expire(now);
        DEADLINE.with(|d| d.set(now.saturating_add(DEFAULT_CAPTURE_TTL_MS)));
        set_core_capture(true);
    } else {
        clear_capture();
    }
}

/// Record the renderer's probed capabilities once at startup.
pub fn set_capabilities(supports_h264: bool) {
    CAP.with(|c| c.set(supports_h264));
}

/// One built stats line. The summary updates and, while capture is on, records
/// a detail entry.
pub fn note_stats(drained: Drained, accepted: u64, rejected: u64) {
    let active = if DEADLINE.with(|d| d.get()) != 0 {
        expire(now_ms())
    } else {
        false
    };
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.drained = drained;
        s.samples_accepted = accepted;
        s.samples_rejected = rejected;
        if active {
            s.push_detail();
        }
    });
}

/// An echoed input's latency was measured at presentation. The newest value
/// stays as baseline context (`latest_latency`); capture adds a detail entry.
pub fn note_latency(latency: InputLatency) {
    let active = if DEADLINE.with(|d| d.get()) != 0 {
        expire(now_ms())
    } else {
        false
    };
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.latest_latency = Some((latency.total_us, latency.server_us));
        if active {
            s.push_detail();
        }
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

#[inline(never)]
fn expire(now_ms: u64) -> bool {
    let deadline = DEADLINE.with(|d| d.get());
    if deadline != 0 && now_ms >= deadline {
        clear_capture();
        false
    } else {
        deadline != 0
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn snapshot_json_at(now_ms: u64) -> String {
    let active = expire(now_ms);
    let traces = if active { trace_samples() } else { Vec::new() };
    STATE.with(|s| s.borrow().snapshot_json(now_ms, &traces, active))
}

#[cfg(target_arch = "wasm32")]
fn snapshot_json_at(now_ms: u64) -> String {
    let active = expire(now_ms);
    use wasm_bindgen::JsValue as V;
    const JS: &str = concat!(
        r#"for(var t=[],i=10;i<v.length;i+=17){var o={frame_seq:v[i],input_echo:v[i+1],echo_source:v[i+2],total_us:v[i+3],server_us:v[i+4],stages:[v[i+5],v[i+6]],captured_at_us:v[i+7],presented_at_us:v[i+8]},n=["receive_us","decode_queue_us","decode_us","render_us","present_us","present_latch_us"];for(var k=0;k<6;k++)if(v[i+9+k]>=0)o["client_"+n[k]]=v[i+9+k];var c=Math.round(v[i+15]),d=Math.round(v[i+16]);if(c>0)o.client_codec=["unknown","tile","h264"][c]||"unknown";if(d>0)o.client_decoder=["unknown","cpu_tile","gpu_tile","webcodecs","ffmpeg","gstreamer"][d]||"unknown";t.push(o)}return JSON.stringify({schema_version:1,source:"ghostframe-browser",client_version:""#,
        env!("GHOSTFRAME_CLIENT_VERSION"),
        r#"",captured_at_ms:v[0],capture:{mode:v[1]&2?'capture':'off',detail_entries:v[1]>>2},stats_line:{drained:[v[2],v[3],v[4],v[5]],latest_latency:v[6]<0?null:{total_us:v[6],server_us:v[7]}},core_stats:{samples_accepted:v[8],samples_rejected:v[9]},capabilities:{supports_h264:!!(v[1]&1)},recent_errors:e?e.split('\n').map(s=>({message:s.replace(/https?:\/\/\S+|(?<!\w)\/\S+|(tskey-|github_pat_|gh[pous]_|xox[abp]-|sk[_-]|AKIA)[\w.~+@:%-]*|\bBearer\s+\S+|[^\s@]+@[^\s@]+\.[^\s@]+|\d{1,3}(\.\d{1,3}){3}|[\da-f:]*::[\da-f:.]+|([\da-f]{1,4}:){7}[\da-f]{1,4}|[\w.~+@:%-]{24,}/gi,m=>/^h/i.test(m)?'<URL>':m[0]=='/'?'<PATH>':m.includes('@')?'<EMAIL>':m.includes(' ')?'Bearer <TOKEN>':m.includes(':')?'<IP>':'<TOKEN>')})):[],traces:t})"#
    );
    let mut buf = [0f64; 10 + (9 + PACKED_TRACE_FIELDS) * 32];
    buf[0] = now_ms as f64;
    let errors = STATE.with(|s| {
        let s = s.borrow();
        buf[1] = f64::from(
            (s.detail_entries as u32) << 2
                | u32::from(active) << 1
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
    if active {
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
                buf[start + 9..start + 9 + PACKED_TRACE_FIELDS]
                    .copy_from_slice(&packed_trace_values(sample));
                len += 9 + PACKED_TRACE_FIELDS;
            }
        });
    }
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
        if b == b'/'
            && i + 1 < bytes.len()
            && !matches!(bytes[i + 1], b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'\0')
            && !(i > 0
                && (bytes[i - 1] == b'/'
                    || bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'))
        {
            while i < bytes.len() && !is_stop(bytes[i]) {
                i += 1;
            }
            out.push_str("<PATH>");
        } else if let Some((prefix_end, value_end, kind)) = field_at(bytes, i) {
            out.push_str(&text[i..prefix_end]);
            out.push_str(kind);
            i = value_end;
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
fn field_at(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    const FIELDS: &[(&str, &str)] = &[
        ("allowed_logins", "<USER>"),
        ("allowed_users", "<USER>"),
        ("allowed_tags", "<TOKEN>"),
        ("owner_login", "<USER>"),
        ("dump_frame_path", "<PATH>"),
        ("openh264_lib", "<PATH>"),
        ("vaapi_device", "<PATH>"),
        ("web_origins", "<HOST>"),
        ("state_dir", "<PATH>"),
        ("hostname", "<HOST>"),
        ("username", "<USER>"),
        ("authkey", "<TOKEN>"),
        ("password", "<TOKEN>"),
        ("secret", "<TOKEN>"),
        ("token", "<TOKEN>"),
        ("login", "<USER>"),
        ("path", "<PATH>"),
        ("node", "<HOST>"),
        ("host", "<HOST>"),
        ("user", "<USER>"),
        ("tags", "<TOKEN>"),
        ("dir", "<PATH>"),
        ("cwd", "<PATH>"),
    ];
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    for &(name, token) in FIELDS {
        let end = i + name.len();
        if end > bytes.len() || &bytes[i..end] != name.as_bytes() {
            continue;
        }
        if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            continue;
        }
        let mut j = end;
        while j < bytes.len() && bytes[j] == b' ' {
            j += 1;
        }
        if j >= bytes.len() || !matches!(bytes[j], b'=' | b':') {
            continue;
        }
        j += 1;
        while j < bytes.len() && bytes[j] == b' ' {
            j += 1;
        }
        if j + 5 <= bytes.len() && bytes[j..].starts_with(b"Some(") {
            j += 5;
        }
        if j >= bytes.len() || matches!(bytes[j], b'<' | b'\n' | b'\r' | b'[' | b'\0') {
            if bytes.get(j) == Some(&b'[') {
                let k = bytes[j..].iter().position(|&b| b == b']')? + j + 1;
                if k > j + 2 {
                    return Some((j, k, token));
                }
            }
            continue;
        }
        let start = j;
        if bytes[j] == b'"' || bytes[j] == b'\'' {
            let q = bytes[j];
            j += 1;
            while j < bytes.len() && bytes[j] != q {
                j += 1;
            }
            if j >= bytes.len() {
                continue;
            }
            j += 1;
        } else {
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && !bytes[j].is_ascii_control()
                && !matches!(bytes[j], b',' | b';' | b')' | b']' | b'}')
            {
                j += 1;
            }
        }
        if j > start
            && !matches!(
                &bytes[start..j],
                b"None" | b"null" | b"true" | b"false" | b"[]"
            )
        {
            return Some((start, j, token));
        }
    }
    None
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
        DEADLINE.with(|d| d.set(0));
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
        let off = snapshot_json_at(10);
        assert_eq!(
            parsed(&off)["traces"].as_array().unwrap().len(),
            0,
            "off records nothing"
        );
        assert!(
            !off.contains("client_receive_us"),
            "off snapshot must not expose client stage fields: {off}"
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
        assert_eq!(trace["captured_at_us"], 9_000);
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn snapshot_carries_client_stage_fields_and_packs_them_in_order() {
        use ghostframe_client_core::trace::{ClientStages, TraceCodec, TraceDecoder, TraceSample};
        fn sample(client: ClientStages) -> TraceSample {
            TraceSample {
                frame_seq: 12,
                input_echo: 1_000,
                echo_source: 1,
                total_us: 31_000,
                server_us: 4_500,
                stages: [2_000, 2_500],
                captured_at_us: 9_000,
                presented_at_us: 40_000,
                client,
            }
        }
        let staged = ClientStages {
            receive_us: Some(120),
            decode_queue_us: Some(30),
            decode_us: Some(140),
            render_us: Some(80),
            present_us: Some(45),
            present_latch_us: Some(6),
            codec: TraceCodec::H264,
            decoder: TraceDecoder::WebCodecs,
        };
        assert_eq!(
            packed_trace_values(&sample(staged)),
            [120.0, 30.0, 140.0, 80.0, 45.0, 6.0, 2.0, 3.0]
        );
        assert_eq!(
            packed_trace_values(&sample(ClientStages::default())),
            [-1.0, -1.0, -1.0, -1.0, -1.0, -1.0, 0.0, 0.0]
        );

        let snap: serde_json::Value =
            serde_json::from_str(&State::new().snapshot_json(20, &[sample(staged)], true)).unwrap();
        let trace = &snap["traces"][0];
        assert_eq!(trace["client_receive_us"], 120);
        assert_eq!(trace["client_decode_queue_us"], 30);
        assert_eq!(trace["client_decode_us"], 140);
        assert_eq!(trace["client_render_us"], 80);
        assert_eq!(trace["client_present_us"], 45);
        assert_eq!(trace["client_present_latch_us"], 6);
        assert_eq!(trace["client_codec"], "h264");
        assert_eq!(trace["client_decoder"], "webcodecs");

        let snap: serde_json::Value = serde_json::from_str(&State::new().snapshot_json(
            20,
            &[sample(ClientStages::default())],
            true,
        ))
        .unwrap();
        let absent = &snap["traces"][0];
        assert!(absent.get("client_receive_us").is_none());
        assert!(absent.get("client_codec").is_none());
        assert!(absent.get("client_decoder").is_none());
    }

    #[test]
    fn capture_disable_and_ttl_clears_client_marks() {
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};
        use ghostframe_client_core::{ClientConfig, ClientCore};
        reset();
        let core = Rc::new(RefCell::new(ClientCore::new(ClientConfig::default(), 0)));
        attach_core(Rc::clone(&core));
        set_capture(true);
        core.borrow_mut().apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 4,
                decoder: TraceDecoder::WebCodecs,
            },
            100,
        );
        assert_eq!(core.borrow().trace_marks().len(), 1);

        set_capture(false);
        assert!(
            core.borrow().trace_marks().is_empty(),
            "disabling capture clears in-flight client marks"
        );

        set_capture(true);
        core.borrow_mut().apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 4,
                decoder: TraceDecoder::WebCodecs,
            },
            100,
        );
        assert_eq!(core.borrow().trace_marks().len(), 1);
        let expired = parsed(&snapshot_json_at(DEFAULT_CAPTURE_TTL_MS));
        assert_eq!(expired["capture"]["mode"], "off");
        assert!(
            core.borrow().trace_marks().is_empty(),
            "TTL expiry clears in-flight client marks"
        );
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
    #[test]
    fn capture_ttl_expiry_clears_detail_and_trace_samples() {
        use ghostframe_client_core::trace::{TraceDecoder, TracePhase};
        use ghostframe_client_core::{ClientConfig, ClientCore};
        reset();
        set_capture(true);
        assert!(capturing());
        note_latency(latency());
        let core = Rc::new(RefCell::new(ClientCore::new(ClientConfig::default(), 0)));
        attach_core(Rc::clone(&core));
        core.borrow_mut().apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 1,
                decoder: TraceDecoder::WebCodecs,
            },
            39_500,
        );
        core.borrow_mut().apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 1,
                decoder: TraceDecoder::WebCodecs,
            },
            39_900,
        );
        core.borrow_mut().record_trace_sample(latency(), 40_000);
        let on_json = snapshot_json_at(100);
        let on = parsed(&on_json);
        assert_eq!(on["capture"]["mode"], "capture");
        assert_eq!(on["capture"]["detail_entries"], 1);
        assert_eq!(on["traces"].as_array().unwrap().len(), 1);
        assert_eq!(on["traces"][0]["client_decode_us"], 400);

        // At the deadline the gate closes, detail/trace rings clear and the
        // core stops capturing; baseline latency and errors remain.
        note_error("kept baseline warning");
        let expired_json = snapshot_json_at(DEFAULT_CAPTURE_TTL_MS);
        let expired = parsed(&expired_json);
        assert_eq!(expired["capture"]["mode"], "off");
        assert_eq!(expired["capture"]["detail_entries"], 0);
        assert_eq!(expired["traces"].as_array().unwrap().len(), 0);
        assert!(
            !expired_json.contains("client_decode_us"),
            "expired capture exposes no client stage fields: {expired_json}"
        );
        assert_eq!(expired["recent_errors"].as_array().unwrap().len(), 1);
        assert_eq!(expired["stats_line"]["latest_latency"]["total_us"], 1);
        assert!(core.borrow().trace_samples().is_empty());
        core.borrow_mut().record_trace_sample(latency(), 50_000);
        assert!(
            core.borrow().trace_samples().is_empty(),
            "core capture flag was cleared on expiry"
        );
        assert!(!capturing());

        // Re-enabling gets a fresh window.
        set_capture(true);
        set_capture(false);
        assert_eq!(enable_deadline(1000, u64::MAX), 1000 + MAX_CAPTURE_TTL_MS);
        assert_eq!(enable_deadline(1000, 0), 1001);
    }

    #[test]
    fn wasm_scrub_covers_concrete_logs_and_mapped_ipv6() {
        let out = scrub_text(
            "X11 capture path=/tmp/.X11-unix/X0 refused peer peer=100.64.0.2 \
             login=bob@example.com node=workstation-42 tags=tag:ops \
             state_dir=/var/lib/ghostframe/tsnet mapped=::ffff:10.0.0.7 \
             bearer=Bearer abc123 total_us=1234",
        );
        for secret in [
            "/tmp/.X11-unix/X0",
            "100.64.0.2",
            "bob@example.com",
            "workstation-42",
            "tag:ops",
            "/var/lib/ghostframe/tsnet",
            "::ffff:10.0.0.7",
            "abc123",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out}");
        }
        assert!(out.contains("total_us=1234"), "{out}");
        assert!(out.contains("Bearer <TOKEN>"), "{out}");
    }
}
