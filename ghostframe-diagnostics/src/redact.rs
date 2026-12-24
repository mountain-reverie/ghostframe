// SPDX-License-Identifier: MIT OR Apache-2.0
//! Deterministic redaction and tokenisation for diagnostics payloads.
//!
//! [`TokenTable::token`] maps a `(kind, value)` pair to a stable placeholder
//! such as `<PATH-1>`. [`TokenTable::scrub_text`] walks a line once, replacing
//! the known sensitive literal shapes (user paths, IPs, emails, URLs, tokens)
//! with placeholders from the same table while leaving ordinary numbers and
//! timing text untouched.

use std::collections::HashMap;

/// The kind of value a placeholder token stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Host,
    User,
    Ip,
    Path,
    Url,
    Token,
}

impl TokenKind {
    fn label(self) -> &'static str {
        match self {
            TokenKind::Host => "HOST",
            TokenKind::User => "USER",
            TokenKind::Ip => "IP",
            TokenKind::Path => "PATH",
            TokenKind::Url => "URL",
            TokenKind::Token => "TOKEN",
        }
    }
}

/// Stable per-table placeholder allocator.
#[derive(Clone, Debug, Default)]
pub struct TokenTable {
    entries: HashMap<TokenKind, HashMap<String, String>>,
    counts: HashMap<TokenKind, u64>,
}

struct SensitiveMatch {
    /// Bytes consumed from the match start.
    end: usize,
    /// Leading bytes kept verbatim (for `Bearer `).
    prefix: usize,
    kind: TokenKind,
}

impl TokenTable {
    /// Return the stable `<KIND-N>` placeholder for `(kind, value)`.
    pub fn token(&mut self, kind: TokenKind, value: &str) -> String {
        if let Some(existing) = self.entries.get(&kind).and_then(|m| m.get(value)) {
            return existing.clone();
        }
        let count = self.counts.entry(kind).or_insert(0);
        *count += 1;
        let token = format!("<{}-{}>", kind.label(), *count);
        self.entries
            .entry(kind)
            .or_default()
            .insert(value.to_owned(), token.clone());
        token
    }

    /// Replace known-sensitive literals in `text` with stable placeholders.
    ///
    /// The scan is linear in the input length and never panics on arbitrary
    /// UTF-8 input. Ordinary timing/key-value text such as `total_us=1234` is
    /// preserved verbatim.
    pub fn scrub_text(&mut self, text: &str) -> String {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;
        while i < len {
            if let Some(matched) = match_sensitive(text, i) {
                if matched.prefix > 0 {
                    out.push_str(&text[i..i + matched.prefix]);
                }
                let value = &text[i + matched.prefix..i + matched.end];
                let token = self.token(matched.kind, value);
                out.push_str(&token);
                i += matched.end;
                continue;
            }
            let ch = text[i..]
                .chars()
                .next()
                .expect("scan index is always a character boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }
}

fn match_sensitive(text: &str, i: usize) -> Option<SensitiveMatch> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let prev = i.checked_sub(1).map(|p| bytes[p]);
    let b = bytes[i];
    let matched = |end: usize, kind: TokenKind| SensitiveMatch {
        end: end - i,
        prefix: 0,
        kind,
    };

    // Structured log/config fields whose value is a path, host, user or
    // token: tracing and Debug output print bare values (`node=host`,
    // `login=alice`, `path=/tmp/...`, `allowed_logins: [...]`) that no
    // literal-shape rule below can recognize.
    if !prev.is_some_and(is_field_name_char)
        && let Some(m) = match_field(bytes, i)
    {
        return Some(m);
    }

    // URLs (http/https, scheme matched ASCII-case-insensitively), including
    // query strings.
    let rest = &bytes[i..];
    let scheme_len = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        0
    };
    if scheme_len > 0 && !prev.is_some_and(|p| p.is_ascii_alphanumeric()) {
        let mut end = i + scheme_len;
        while end < len && !is_url_stop(bytes[end]) {
            end += 1;
        }
        while end > i + scheme_len
            && matches!(bytes[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?')
        {
            end -= 1;
        }
        if end > i + scheme_len {
            return Some(matched(end, TokenKind::Url));
        }
    }

    // Absolute paths beyond /home and /root too (e.g. /tmp/.X11-unix/X0,
    // /usr/bin/ghostframe, state directories): any leading slash at a token
    // boundary whose next byte can start a path. Ratios like `1/2` and
    // ordinary `a/b` words are not at a boundary and stay untouched.
    if b == b'/'
        && i + 1 < len
        && !matches!(bytes[i + 1], b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'\0')
        && !prev.is_some_and(|p| p == b'/' || p.is_ascii_alphanumeric() || p == b'_')
    {
        let mut end = i;
        while end < len && !is_path_stop(bytes[end]) {
            end += 1;
        }
        while end > i && matches!(bytes[end - 1], b'.' | b',' | b';' | b':') {
            end -= 1;
        }
        if end > i + 1 {
            return Some(matched(end, TokenKind::Path));
        }
    }

    // Email addresses.
    if b.is_ascii_alphanumeric()
        && !prev.is_some_and(is_email_local_char)
        && let Some(end) = parse_email_len(bytes, i)
    {
        return Some(matched(i + end, TokenKind::User));
    }

    // IPv4 literals.
    if b.is_ascii_digit()
        && !prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == b'.')
        && let Some(end) = parse_ipv4_len(bytes, i)
    {
        return Some(matched(i + end, TokenKind::Ip));
    }

    // IPv6 literals.
    if (b.is_ascii_hexdigit() || b == b':')
        && !prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == b':' || p == b'.' || p == b'_')
        && let Some(end) = parse_ipv6_len(bytes, i)
    {
        return Some(matched(i + end, TokenKind::Ip));
    }

    // Explicit `Bearer <token>` forms (preserve the word, hide the token).
    if b.eq_ignore_ascii_case(&b'b')
        && !prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == b'_')
        && len - i >= 7
        && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
        && bytes[i + 6].is_ascii_whitespace()
    {
        let mut value_start = i + 6;
        while value_start < len && bytes[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        let mut value_end = value_start;
        while value_end < len && is_bearer_char(bytes[value_end]) {
            value_end += 1;
        }
        while value_end > value_start && bytes[value_end - 1] == b'.' {
            value_end -= 1;
        }
        if value_end > value_start {
            return Some(SensitiveMatch {
                end: value_end - i,
                prefix: value_start - i,
                kind: TokenKind::Token,
            });
        }
    }

    // Long bearer-looking tokens and known secret prefixes.
    if is_token_char(b) && !prev.is_some_and(is_token_char) {
        let mut end = i;
        while end < len && is_token_char(bytes[end]) {
            end += 1;
        }
        while end > i && bytes[end - 1] == b'.' {
            end -= 1;
        }
        if end > i {
            let candidate = &text[i..end];
            if has_secret_prefix(candidate) || looks_like_long_token(candidate) {
                return Some(matched(end, TokenKind::Token));
            }
        }
    }

    None
}

fn is_url_stop(b: u8) -> bool {
    b.is_ascii_whitespace()
        || b.is_ascii_control()
        || matches!(
            b,
            b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';' | b'|'
        )
}

fn is_path_stop(b: u8) -> bool {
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

fn is_email_local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'@' | b':' | b'%')
}

fn is_field_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Field names whose values are sensitive regardless of literal shape.
/// Longest names first so `state_dir` is not shadowed by `dir` etc. (the
/// boundary check already prevents suffix matches).
const SENSITIVE_FIELDS: &[(&str, TokenKind)] = &[
    ("allowed_logins", TokenKind::User),
    ("allowed_users", TokenKind::User),
    ("allowed_tags", TokenKind::Token),
    ("dump_frame_path", TokenKind::Path),
    ("openh264_lib", TokenKind::Path),
    ("vaapi_device", TokenKind::Path),
    ("web_origins", TokenKind::Host),
    ("owner_login", TokenKind::User),
    ("server_cert_sha256", TokenKind::Token),
    ("cert_hashes", TokenKind::Token),
    ("state_dir", TokenKind::Path),
    ("unit_path", TokenKind::Path),
    ("username", TokenKind::User),
    ("hostname", TokenKind::Host),
    ("ts_hostname", TokenKind::Host),
    ("node_name", TokenKind::Host),
    ("auth_key", TokenKind::Token),
    ("authkey", TokenKind::Token),
    ("password", TokenKind::Token),
    ("cert_hash", TokenKind::Token),
    ("fingerprint", TokenKind::Token),
    ("secret", TokenKind::Token),
    ("token", TokenKind::Token),
    ("logins", TokenKind::User),
    ("login", TokenKind::User),
    ("paths", TokenKind::Path),
    ("path", TokenKind::Path),
    ("home", TokenKind::Path),
    ("node", TokenKind::Host),
    ("host", TokenKind::Host),
    ("user", TokenKind::User),
    ("tags", TokenKind::Token),
    ("tag", TokenKind::Token),
    ("dir", TokenKind::Path),
    ("cwd", TokenKind::Path),
    ("rejected", TokenKind::Token),
];

fn match_field(bytes: &[u8], i: usize) -> Option<SensitiveMatch> {
    let len = bytes.len();
    for &(name, kind) in SENSITIVE_FIELDS {
        let name_end = i + name.len();
        if name_end > len || &bytes[i..name_end] != name.as_bytes() {
            continue;
        }
        if name_end < len && is_field_name_char(bytes[name_end]) {
            continue;
        }
        let mut j = name_end;
        while j < len && bytes[j] == b' ' {
            j += 1;
        }
        if j >= len || !matches!(bytes[j], b'=' | b':') {
            continue;
        }
        j += 1;
        while j < len && bytes[j] == b' ' {
            j += 1;
        }
        let mut value_start = j;
        if value_start >= len
            || matches!(
                bytes[value_start],
                b'\r' | b'\n' | b'<' | b',' | b')' | b']' | b'}'
            )
        {
            continue;
        }
        // Debug wrappers keep their prefix and tokenize only the payload.
        let wrapped = if bytes[value_start..].starts_with(b"Some(") {
            value_start += 5;
            true
        } else if bytes[value_start..].starts_with(b"Ok(") {
            value_start += 3;
            true
        } else {
            false
        };
        if wrapped {
            while value_start < len && bytes[value_start] == b' ' {
                value_start += 1;
            }
        }
        if value_start >= len {
            continue;
        }
        let first = bytes[value_start];
        if matches!(first, b'\r' | b'\n' | b'<' | b',' | b')' | b']' | b'}') {
            continue;
        }
        let mut value_end;
        if first == b'[' {
            let Some(rel) = bytes[value_start..].iter().position(|&b| b == b']') else {
                continue;
            };
            value_end = value_start + rel + 1;
            if value_end == value_start + 2 {
                continue; // empty list
            }
        } else if first == b'"' || first == b'\'' {
            let quote = first;
            let mut k = value_start + 1;
            let mut escaped = false;
            let mut closed = false;
            while k < len {
                let c = bytes[k];
                k += 1;
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == quote {
                    closed = true;
                    break;
                }
            }
            if !closed {
                continue;
            }
            value_end = k;
        } else {
            value_end = value_start;
            while value_end < len
                && !bytes[value_end].is_ascii_whitespace()
                && !bytes[value_end].is_ascii_control()
                && !matches!(bytes[value_end], b',' | b';' | b')' | b']' | b'}')
            {
                value_end += 1;
            }
        }
        let value = &bytes[value_start..value_end];
        if value.is_empty()
            || value.starts_with(b"<")
            || matches!(value, b"None" | b"null" | b"true" | b"false")
            || value == b"[]"
        {
            continue;
        }
        // Keep field name, separator and any wrapper prefix verbatim.
        return Some(SensitiveMatch {
            end: value_end - i,
            prefix: value_start - i,
            kind,
        });
    }
    None
}

fn is_bearer_char(b: u8) -> bool {
    is_token_char(b) || b == b'/' || b == b'='
}

fn parse_email_len(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;
    while i < len && is_email_local_char(bytes[i]) {
        i += 1;
    }
    if i == start || i >= len || bytes[i] != b'@' {
        return None;
    }
    let local = &bytes[start..i];
    if local[0] == b'.' || local[local.len() - 1] == b'.' || local.windows(2).any(|w| w == b"..") {
        return None;
    }
    i += 1;
    let domain_start = i;
    while i < len && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'-')) {
        i += 1;
    }
    let mut domain_end = i;
    while domain_end > domain_start && bytes[domain_end - 1] == b'.' {
        domain_end -= 1;
    }
    if domain_end == domain_start {
        return None;
    }
    if domain_end < len
        && (bytes[domain_end].is_ascii_alphanumeric()
            || matches!(bytes[domain_end], b'_' | b'-' | b'@'))
    {
        return None;
    }
    let domain = &bytes[domain_start..domain_end];
    let mut labels = 0usize;
    for label in domain.split(|&b| b == b'.') {
        labels += 1;
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if !label[0].is_ascii_alphanumeric() || !label[label.len() - 1].is_ascii_alphanumeric() {
            return None;
        }
        if !label
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
    }
    if labels < 2 {
        return None;
    }
    Some(domain_end - start)
}

fn parse_ipv4_len(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;
    for part in 0..4 {
        let begin = i;
        let mut value = 0u32;
        while i < len && bytes[i].is_ascii_digit() && i - begin < 3 {
            value = value * 10 + u32::from(bytes[i] - b'0');
            i += 1;
        }
        if i == begin || i < len && bytes[i].is_ascii_digit() || value > 255 {
            return None;
        }
        if part < 3 {
            if i >= len || bytes[i] != b'.' {
                return None;
            }
            i += 1;
        }
    }
    if i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
        return None;
    }
    Some(i - start)
}

fn parse_ipv6_len(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    // IPv6 text is at most 45 bytes (including an IPv4-mapped tail); cap the
    // scan so a long colon-heavy string stays linear.
    let scan_limit = (start + 45).min(len);
    let mut end = start;
    while end < scan_limit
        && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':' || bytes[end] == b'.')
    {
        end += 1;
    }
    if end == start {
        return None;
    }
    if end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b':' || bytes[end] == b'.')
    {
        return None;
    }
    let mut candidate_end = end;
    while candidate_end > start {
        if let Ok(candidate) = std::str::from_utf8(&bytes[start..candidate_end])
            && valid_ipv6(candidate)
        {
            return Some(candidate_end - start);
        }
        // Trim sentence punctuation that the scan over-includes.
        let last = bytes[candidate_end - 1];
        if last != b'.' && last != b':' {
            break;
        }
        candidate_end -= 1;
    }
    None
}

fn valid_ipv6(candidate: &str) -> bool {
    if !candidate.bytes().any(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let colons = candidate.bytes().filter(|&b| b == b':').count();
    if colons < 2 {
        return false;
    }
    let mut parts = candidate.split("::");
    let left = parts.next().unwrap_or("");
    let right = parts.next();
    if parts.next().is_some() {
        return false;
    }
    match right {
        Some(right) => {
            let mut groups = 0;
            for side in [left, right] {
                if side.is_empty() {
                    continue;
                }
                match count_ipv6_side(side) {
                    Some(n) => groups += n,
                    None => return false,
                }
            }
            groups < 8
        }
        None => matches!(count_ipv6_side(candidate), Some(8)),
    }
}

/// Validate one side of an IPv6 literal; the last group may be an embedded
/// IPv4 dotted quad (`::ffff:10.0.0.7`, `2001:db8::192.0.2.1`), which counts
/// as two 16-bit groups.
fn count_ipv6_side(side: &str) -> Option<usize> {
    let groups: Vec<&str> = side.split(':').collect();
    let mut count = 0;
    for (idx, group) in groups.iter().enumerate() {
        if group.contains('.') {
            if idx + 1 != groups.len() || parse_ipv4_len(group.as_bytes(), 0) != Some(group.len()) {
                return None;
            }
            count += 2;
        } else if valid_hex_group(group) {
            count += 1;
        } else {
            return None;
        }
    }
    Some(count)
}

fn valid_hex_group(group: &str) -> bool {
    !group.is_empty() && group.len() <= 4 && group.bytes().all(|b| b.is_ascii_hexdigit())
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
    let (mut letters, mut digits, mut upper, mut lower, mut separators) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for &b in bytes {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b.is_ascii_uppercase() {
            letters += 1;
            upper += 1;
        } else if b.is_ascii_lowercase() {
            letters += 1;
            lower += 1;
        } else if matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'@' | b':' | b'%') {
            separators += 1;
        } else {
            return false;
        }
    }
    if letters < 8 {
        return false;
    }
    // snake_case identifiers with a version digit are not bearer tokens.
    if separators > 2 && !(upper > 0 && lower > 0 && digits >= 4) {
        return false;
    }
    if digits == 0 {
        return bytes.len() >= 32 || (upper > 0 && lower > 0);
    }
    if digits >= 4 {
        return true;
    }
    upper > 0 && lower > 0 && digits >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_stable_per_kind_and_value() {
        let mut t = TokenTable::default();
        let a1 = t.token(TokenKind::Host, "laptop.local");
        let a2 = t.token(TokenKind::Host, "laptop.local");
        let b = t.token(TokenKind::Host, "desktop.local");
        let c = t.token(TokenKind::Ip, "laptop.local");
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert_ne!(a1, c);
        assert_eq!(a1, "<HOST-1>");
        assert_eq!(b, "<HOST-2>");
        assert_eq!(c, "<IP-1>");
        assert_eq!(t.token(TokenKind::User, "alice"), "<USER-1>");
        assert_eq!(t.token(TokenKind::Path, "/x"), "<PATH-1>");
        assert_eq!(t.token(TokenKind::Url, "http://x"), "<URL-1>");
        assert_eq!(t.token(TokenKind::Token, "secret"), "<TOKEN-1>");
        let mut clone = t.clone();
        assert_eq!(clone.token(TokenKind::Host, "laptop.local"), a1);
    }

    #[test]
    fn scrub_text_hides_sensitive_literals_and_keeps_timings() {
        let mut t = TokenTable::default();
        let home_secret = concat!("/home", "/alice/secret");
        let input = format!(
            "user={home_secret} ip=10.0.0.7 mail=alice@example.com \
             key=tskey-auth-xyz url=https://example.test/a?token=abc \
             v6=2001:db8::1 total_us=1234"
        );
        let out = t.scrub_text(&input);
        for secret in [
            home_secret,
            "10.0.0.7",
            "alice@example.com",
            "tskey-auth-xyz",
            "https://example.test/a?token=abc",
            "2001:db8::1",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out:?}");
        }
        assert!(out.contains("total_us=1234"), "timing lost in {out:?}");
        // Consistent across repeated occurrences and calls.
        let again = t.scrub_text(&input);
        assert_eq!(out, again);
        let repeated = t.scrub_text("ip=10.0.0.7 again=10.0.0.7");
        assert_eq!(repeated.matches("<IP-").count(), 2);
        let values: Vec<&str> = repeated
            .split_whitespace()
            .map(|field| field.split('=').nth(1).unwrap())
            .collect();
        assert_eq!(values[0], values[1]);
        assert_eq!(values[0], "<IP-1>");
        // Scrubbing our own tokens is a no-op.
        assert_eq!(t.scrub_text(&out), out);
    }

    #[test]
    fn scrub_text_variants_and_boundaries() {
        let mut t = TokenTable::default();
        let root = t.scrub_text("<root?>(/root/.ssh/id_ed25519)");
        assert!(!root.contains("/root/.ssh/id_ed25519"), "{root}");
        assert!(root.contains("(<PATH-1>)"), "{root}");

        let home_pic = concat!("/home", "/bob/pic.png");
        let raw = t.scrub_text(&format!("GET {home_pic} HTTP/1.1"));
        assert!(!raw.contains(home_pic), "{raw}");
        assert!(raw.contains("GET <PATH-"), "{raw}");
        assert!(raw.contains("HTTP/1.1"), "{raw}");

        let bearer = t.scrub_text("Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345");
        assert!(
            !bearer.contains("abcdefghijklmnopqrstuvwxyz012345"),
            "{bearer}"
        );

        let long = t.scrub_text("token=sk_live_0123456789abcdefABCDEF");
        assert!(!long.contains("sk_live_0123456789abcdefABCDEF"), "{long}");

        let email = t.scrub_text("contact first.last+tag@sub.example.co.uk.");
        assert!(
            !email.contains("first.last+tag@sub.example.co.uk"),
            "{email}"
        );
        assert!(email.ends_with('.'), "{email}");

        let v6 = t.scrub_text("addr [fe80::1ff:fe00:1] port 443");
        assert!(!v6.contains("fe80::1ff:fe00:1"), "{v6}");
        assert!(v6.contains("port 443"), "{v6}");

        let not_ip = t.scrub_text("version 1.2.3 and time 12:34:56 ok");
        assert!(not_ip.contains("1.2.3"), "{not_ip}");
        assert!(not_ip.contains("12:34:56"), "{not_ip}");
    }

    #[test]
    fn scrub_text_hides_uppercase_and_mixed_case_url_schemes() {
        let mut t = TokenTable::default();
        for input in [
            "HTTPS://example.test/a?token=secret123",
            "HtTpS://example.test/a?token=secret123",
            "HTTP://example.test/a?token=secret123",
            "HtTp://example.test/a?token=secret123",
        ] {
            let out = t.scrub_text(input);
            assert!(
                !out.contains("example.test") && !out.contains("secret123"),
                "uppercase URL leaked: {out:?}"
            );
            assert!(out.starts_with("<URL-"), "expected URL token in {out:?}");
            assert_eq!(t.scrub_text(input), out);
        }
        let out = t.scrub_text("HTTPS://example.test/a?token=secret123");
        assert_eq!(
            out,
            t.scrub_text("HTTPS://example.test/a?token=secret123"),
            "repeated uppercase URL should keep its token"
        );
    }

    #[test]
    fn scrub_text_edge_inputs_do_not_panic() {
        let mut t = TokenTable::default();
        for input in [
            "",
            "/",
            "/home",
            "/home/",
            "/root",
            "/root/",
            "@",
            "a@",
            "@b",
            ":",
            "::::",
            "::",
            "1.2.3",
            "1.2.3.4.5",
            "http://",
            "https://?",
            "tskey-",
            "\u{1f600} /home/\u{00e9}/x 10.0.0.7\u{00e9}",
            concat!("line1\n", "/home", "/alice/a\n10.0.0.1\n"),
        ] {
            let out = t.scrub_text(input);
            let _ = t.scrub_text(&out);
        }
        let long = "a".repeat(10_000);
        let _ = t.scrub_text(&long);
        let long_dots = "1.".repeat(5_000);
        let _ = t.scrub_text(&long_dots);
        let long_colons = "a:".repeat(5_000);
        let _ = t.scrub_text(&long_colons);
        let long_slash = "/home/".repeat(2_000);
        let _ = t.scrub_text(&long_slash);
    }
    #[test]
    fn scrub_text_mirrors_the_wasm_secret_matrix_and_mapped_ipv6() {
        let mut t = TokenTable::default();
        let home = concat!("/home", "/alice/x");
        let input = format!(
            "user={home} key=tskey-auth-xyz key2=sk-secret12345 ip=10.0.0.7 \
             mail=alice@example.com url=https://example.test/a?token=abc \
             gh=ghp_short123 gho=gho_short123 ghx=ghu_short123 ghz=ghs_short123 \
             pat=github_pat_short123 xb=xoxb-abc xp=xoxp-abc xa=xoxa-abc \
             live=sk_live_abc test=sk_test_abc sk=sk-abc akia=AKIA12345 \
             punct=ghp_short+secretPLUS123 skp=sk-abc~secretTILDE456 \
             at=ghp_short@secretAT789 colon=tskey-auth:secretCOLON012 \
             pct=sk-abc%secretPCT345 \
             bearer=Bearer abc123 v6=2001:db8::1 full=2001:db8:0:0:0:0:0:1 \
             mapped=::ffff:10.0.0.7 mapped2=2001:db8::192.0.2.1 \
             mapped3=2001:db8:0:0:0:0:192.0.2.1 \
             time=12:34:56 total_us=1234"
        );
        let out = t.scrub_text(&input);
        for secret in [
            home,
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
            "::ffff:10.0.0.7",
            "10.0.0.7",
            "2001:db8::192.0.2.1",
            "2001:db8:0:0:0:0:192.0.2.1",
            "192.0.2.1",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out:?}");
        }
        assert!(out.contains("Bearer <TOKEN-"), "{out}");
        assert!(out.contains("total_us=1234"), "{out}");
        assert!(out.contains("time=12:34:56"), "{out}");
        assert_eq!(t.scrub_text(&out), out, "scrubbing is a fixed point");
    }

    #[test]
    fn scrub_text_hides_concrete_default_log_paths_hosts_users_and_config() {
        let mut t = TokenTable::default();
        let x11_path = concat!("/tmp", "/.X11-unix/X0");
        let x11 =
            format!("X11 capture connected to display width=1920 height=1080 path={x11_path}");
        let out = t.scrub_text(&x11);
        assert!(!out.contains(x11_path), "{out}");
        assert!(!out.contains("/tmp"), "{out}");
        assert!(out.contains("width=1920"), "{out}");

        let peer = "refused tailnet peer peer=100.64.0.2 login=bob@example.com \
                    node=workstation-42 tags=tag:ops via=quic";
        let out = t.scrub_text(peer);
        for secret in ["100.64.0.2", "bob@example.com", "workstation-42", "tag:ops"] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out}");
        }

        let bare = "refused tailnet peer login=barelogin node=bare-node-name";
        let out = t.scrub_text(bare);
        assert!(!out.contains("barelogin"), "{out}");
        assert!(!out.contains("bare-node-name"), "{out}");

        let state_dir = concat!("/var", "/lib/ghostframe/tsnet");
        let command = "run unit state_dir=/var/lib/ghostframe/tsnet dir=/var/lib/ghostframe";
        let out = t.scrub_text(command);
        assert!(!out.contains("/var"), "{out}");
        assert!(!out.contains(state_dir), "{out}");

        let lib_config = "effective LibConfig lib_config=LibConfig { classifier: ClassifierConfig { \
             force_frame_mode: None }, transport: TransportConfig { openh264_lib: Some(\
             \"/opt/libopenh264.so\"), vaapi_device: Some(\"/dev/dri/renderD128\") }, \
             diagnostics_config: DiagnosticsConfig { dump_frame_path: Some(\
             \"/var/tmp/frame.bgra\") }, access: AccessConfig { allowed_logins: [\
             \"bob@example.com\", \"barelogin\"], allowed_tags: [\"tag:ops\"], rejected: \
             [\"bad login\"], web_origins: [\"https://admin.example.test\"] } }";
        let out = t.scrub_text(lib_config);
        for secret in [
            "/opt/libopenh264.so",
            "/dev/dri/renderD128",
            "/var/tmp/frame.bgra",
            "bob@example.com",
            "barelogin",
            "tag:ops",
            "bad login",
            "https://admin.example.test",
            "admin.example.test",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out}");
        }
        assert_eq!(t.scrub_text(&out), out, "config scrub is a fixed point");

        let startup = "tailnet access: admitting peers of this node's owner, plus the \
             listed users and tags owner_login=owner@example.com \
             logins=[\"bob@example.com\", \"bob@github\", \"barelogin\"] \
             tags=[\"tag:ops\"]";
        let out = t.scrub_text(startup);
        for secret in [
            "owner@example.com",
            "bob@example.com",
            "bob@github",
            "barelogin",
            "tag:ops",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in {out}");
        }
        assert!(out.contains("logins="), "{out}");
        assert_eq!(t.scrub_text(&out), out, "startup scrub is a fixed point");
    }
}
