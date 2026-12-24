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

    // Home/root paths.
    if (bytes[i..].starts_with(b"/home/") || bytes[i..].starts_with(b"/root/"))
        && !prev.is_some_and(|p| p == b'/' || p.is_ascii_alphanumeric() || p == b'_')
    {
        let mut end = i;
        while end < len && !is_path_stop(bytes[end]) {
            end += 1;
        }
        while end > i && matches!(bytes[end - 1], b'.' | b',' | b';' | b':') {
            end -= 1;
        }
        if end > i {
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
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+')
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
    let mut end = start;
    while end < len && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':') {
        end += 1;
    }
    if end == start {
        return None;
    }
    if end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b':' || bytes[end] == b'.')
    {
        return None;
    }
    let candidate = std::str::from_utf8(&bytes[start..end]).ok()?;
    if !valid_ipv6(candidate) {
        return None;
    }
    Some(end - start)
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
                for group in side.split(':') {
                    if !valid_hex_group(group) {
                        return false;
                    }
                    groups += 1;
                }
            }
            groups < 8
        }
        None => {
            if colons != 7 {
                return false;
            }
            let mut groups = 0;
            for group in candidate.split(':') {
                if !valid_hex_group(group) {
                    return false;
                }
                groups += 1;
            }
            groups == 8
        }
    }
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
        } else if matches!(b, b'-' | b'_' | b'.' | b'~' | b'+') {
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
}
