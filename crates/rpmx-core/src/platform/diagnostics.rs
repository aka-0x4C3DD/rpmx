//! Persistent redacted diagnostic logging, issue URL building, and diagnostic export bundles.

use std::env;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::adapter::is_effective_root;
use crate::config::{RpmxConfig, read_host_zypp_max_concurrent_connections};
use crate::distro::detect_host;
use crate::events::{format_unix_secs_rfc3339, unix_now_secs};
use crate::state::resolve_pkexec_user_identity;

/// Upstream GitHub repository URL used when constructing pre-filled issue links.
pub const DEFAULT_REPO_URL: &str = "https://github.com/aka-0x4C3DD/rpmx";

/// Default maximum size (in bytes) of the active `rpmx.log` file before rotation.
pub const DEFAULT_MAX_LOG_BYTES: u64 = 512 * 1024;

/// Upper bound (in bytes) for generated pre-filled GitHub issue URLs.
pub const MAX_GITHUB_URL_LEN: usize = 4096;

const LOCK_TIMEOUT_MS: u64 = 2000;
const STALE_LOCK_SECS: u64 = 30;

static PROCESS_LOG_MUTEX: Mutex<()> = Mutex::new(());

/// Ambient user/home metadata scrubbed from persisted logs and exported reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RedactionContext {
    pub username: Option<String>,
    pub home_dir: Option<String>,
}

impl RedactionContext {
    /// Captures username and home directory candidates from process environment variables.
    #[must_use]
    pub fn from_env() -> Self {
        let pkexec = resolve_pkexec_user_identity();
        let pkexec_user = pkexec.as_ref().map(|(u, _)| u.as_str());
        let pkexec_home = pkexec
            .as_ref()
            .map(|(_, h)| h.to_string_lossy().into_owned());
        let sudo_user = env::var("SUDO_USER").ok();
        let env_pkexec_user = env::var("PKEXEC_USER").ok();
        let user = env::var("USER").ok();
        let logname = env::var("LOGNAME").ok();
        let home = env::var("HOME").ok();
        Self::from_inputs(
            is_effective_root(),
            sudo_user.as_deref(),
            env_pkexec_user.as_deref().or(pkexec_user),
            user.as_deref(),
            logname.as_deref(),
            home.as_deref(),
            pkexec_home.as_deref(),
        )
    }

    /// Resolves caller username and home directory, preferring unprivileged caller identity under `pkexec`/`sudo`.
    #[must_use]
    pub fn from_inputs(
        effective_root: bool,
        sudo_user: Option<&str>,
        pkexec_user: Option<&str>,
        user: Option<&str>,
        logname: Option<&str>,
        home: Option<&str>,
        pkexec_home: Option<&str>,
    ) -> Self {
        let non_root = |val: Option<&str>| {
            val.map(str::trim)
                .filter(|v| !v.is_empty() && *v != "root")
                .map(str::to_owned)
        };
        let any_non_empty = |val: Option<&str>| {
            val.map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let username = non_root(pkexec_user)
            .or_else(|| non_root(sudo_user))
            .or_else(|| non_root(user))
            .or_else(|| non_root(logname))
            .or_else(|| any_non_empty(user))
            .or_else(|| any_non_empty(logname));
        let home_dir = if effective_root {
            any_non_empty(pkexec_home).or_else(|| any_non_empty(home))
        } else {
            any_non_empty(home).or_else(|| any_non_empty(pkexec_home))
        };
        Self { username, home_dir }
    }
}

/// Scrubs credentials, API tokens, user home paths, and local usernames from diagnostic text.
#[must_use]
pub fn redact_text(input: &str, ctx: &RedactionContext) -> String {
    let mut out = scrub_url_userinfo(input);
    out = scrub_url_sensitive_params_and_fragments(&out);
    out = scrub_auth_headers(&out);
    out = scrub_key_value_secrets(&out);
    out = scrub_known_token_prefixes(&out);

    if let Some(ref home) = ctx.home_dir {
        let trimmed = home.trim_end_matches('/');
        if trimmed.len() > 1 {
            out = out.replace(trimmed, "~");
        }
    }

    out = scrub_home_paths(&out, "/var/home/");
    out = scrub_home_paths(&out, "/home/");

    if let Some(ref user) = ctx.username {
        let u = user.trim();
        if u.len() >= 2 && u != "root" {
            out = replace_bounded_token(&out, u, "<USER>");
        }
    }
    out
}

fn scrub_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        let scheme_end = idx + 3;
        out.push_str(&rest[..scheme_end]);
        let after = &rest[scheme_end..];
        let auth_end = after
            .find(|c: char| {
                matches!(
                    c,
                    '/' | '?' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ')' | '>' | '<'
                )
            })
            .unwrap_or(after.len());
        let authority = &after[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<REDACTED>");
            out.push_str(&authority[at_pos..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[auth_end..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn is_url_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | '<')
}

pub(crate) fn find_url_scheme_start(lower: &str, scheme_sep_pos: usize) -> Option<usize> {
    let bytes = lower.as_bytes();
    let mut start = scheme_sep_pos;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.') {
            start -= 1;
        } else {
            break;
        }
    }
    if start == scheme_sep_pos || !bytes[start].is_ascii_lowercase() {
        return None;
    }
    let left_ok = start == 0
        || lower[..start]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
    left_ok.then_some(start)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_percent_once(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(input[i + 1]), hex_nibble(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(if input[i] == b'+' { b' ' } else { input[i] });
        i += 1;
    }
    out
}

fn decode_url_param_key_lower(raw_key: &str) -> String {
    let once = decode_percent_once(raw_key.as_bytes());
    let twice = decode_percent_once(&once);
    String::from_utf8_lossy(&twice).trim().to_ascii_lowercase()
}

fn is_sensitive_url_param(key_lower: &str) -> bool {
    matches!(
        key_lower,
        "sig"
            | "signature"
            | "x-amz-signature"
            | "x-amz-credential"
            | "x-amz-security-token"
            | "x-goog-signature"
            | "x-goog-credential"
            | "policy"
            | "key-pair-id"
            | "sas"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "session_token"
            | "private_token"
            | "client_secret"
            | "api_key"
            | "apikey"
            | "api-key"
            | "x-api-key"
            | "key"
            | "auth"
            | "jwt"
            | "password"
            | "passwd"
            | "secret"
            | "code"
    )
}

fn scrub_url_query_pairs(query: &str, depth: usize) -> String {
    let mut out = String::with_capacity(query.len());
    for (idx, pair) in query.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        let Some((key, val)) = pair.split_once('=') else {
            out.push_str(pair);
            continue;
        };
        let decoded_key = decode_url_param_key_lower(key);
        if !val.is_empty() && is_sensitive_url_param(&decoded_key) {
            out.push_str(key);
            out.push_str("=<REDACTED>");
        } else if depth < 8 && val.contains("://") {
            let scrubbed_val =
                scrub_url_sensitive_params_and_fragments_inner(&scrub_url_userinfo(val), depth + 1);
            out.push_str(key);
            out.push('=');
            out.push_str(&scrubbed_val);
        } else if depth < 8
            && let Some((prefix, nested_q)) = val.split_once('?')
        {
            out.push_str(key);
            out.push('=');
            out.push_str(prefix);
            out.push('?');
            out.push_str(&scrub_url_query_pairs(nested_q, depth + 1));
        } else {
            out.push_str(pair);
        }
    }
    out
}

fn scrub_url_sensitive_params_and_fragments(input: &str) -> String {
    scrub_url_sensitive_params_and_fragments_inner(input, 0)
}

fn emit_scrubbed_url_tail(out: &mut String, url_tail: &str, depth: usize) {
    let (before_frag, frag_opt) = url_tail
        .split_once('#')
        .map_or((url_tail, None), |(head, frag)| (head, Some(frag)));
    let (path_part, query_opt) = before_frag
        .split_once('?')
        .map_or((before_frag, None), |(path, query)| (path, Some(query)));

    out.push_str(path_part);
    if let Some(query) = query_opt {
        out.push('?');
        out.push_str(&scrub_url_query_pairs(query, depth));
    }
    if let Some(frag) = frag_opt {
        out.push('#');
        if !frag.is_empty() {
            out.push_str("<REDACTED>");
        }
    }
}

fn scrub_url_sensitive_params_and_fragments_inner(input: &str, depth: usize) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel) = lower[cursor..].find("://") {
        let sep_pos = cursor + rel;
        let scheme_end = sep_pos + 3;
        out.push_str(&input[cursor..scheme_end]);
        if find_url_scheme_start(&lower, sep_pos).is_none() {
            cursor = scheme_end;
            continue;
        }
        let after = &input[scheme_end..];
        let url_end_rel = after.find(is_url_boundary).unwrap_or(after.len());
        emit_scrubbed_url_tail(&mut out, &after[..url_end_rel], depth);
        cursor = scheme_end + url_end_rel;
    }
    out.push_str(&input[cursor..]);
    out
}

fn find_next_bounded(
    haystack: &str,
    mut start: usize,
    pattern: &str,
    pred: impl Fn(&str, usize) -> bool,
) -> Option<usize> {
    while start <= haystack.len()
        && let Some(rel) = haystack[start..].find(pattern)
    {
        let abs = start + rel;
        if pred(haystack, abs) {
            return Some(abs);
        }
        let step = haystack[abs..].chars().next().map_or(1, char::len_utf8);
        start = abs + step;
    }
    None
}

fn find_quoted_secret_end(inner: &str, quote: char) -> (usize, bool) {
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if ch == '\r' || ch == '\n' {
            return (idx, false);
        }
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return (idx, true);
        }
    }
    (inner.len(), false)
}

fn matching_auth_scheme(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    ["bearer ", "basic ", "token "]
        .into_iter()
        .find(|scheme| lower.starts_with(scheme))
}

fn emit_quoted_secret(out: &mut String, rest: &str, quote: char, check_scheme: bool) -> usize {
    let inner = &rest[1..];
    let (end_rel, has_close) = find_quoted_secret_end(inner, quote);
    let quoted_body = &inner[..end_rel];
    out.push(quote);
    let inner_consumed = if check_scheme && let Some(scheme) = matching_auth_scheme(quoted_body) {
        out.push_str(&quoted_body[..scheme.len()]);
        scheme.len()
    } else {
        0
    };
    if end_rel > inner_consumed {
        out.push_str("<REDACTED>");
    }
    if has_close {
        out.push(quote);
    }
    1 + end_rel + usize::from(has_close)
}

fn step_cookie_quote_state(
    ch: char,
    prev_ch: Option<char>,
    outer_quote: Option<char>,
    in_quote: &mut Option<char>,
) -> bool {
    if *in_quote == Some(ch) {
        *in_quote = None;
        return true;
    }
    if in_quote.is_none() && matches!(ch, '"' | '\'') {
        if prev_ch != Some('=') || outer_quote == Some(ch) {
            return false;
        }
        *in_quote = Some(ch);
    }
    true
}

fn scan_cookie_value_end(token_tail: &str, outer_quote: Option<char>) -> usize {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_ch: Option<char> = None;
    for (idx, ch) in token_tail.char_indices() {
        if matches!(ch, '\r' | '\n') {
            return idx;
        }
        if std::mem::replace(&mut escaped, false) {
            prev_ch = Some(ch);
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if !step_cookie_quote_state(ch, prev_ch, outer_quote, &mut in_quote) {
            return idx;
        }
        prev_ch = Some(ch);
    }
    token_tail.len()
}

fn auth_header_colon_len(haystack: &str, abs: usize, name: &str) -> Option<(usize, bool)> {
    let prev_ok = abs == 0
        || haystack[..abs]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
    if !prev_ok {
        return None;
    }
    let after = &haystack[abs + name.len()..];
    if after.starts_with(':') {
        return Some((name.len() + 1, false));
    }
    let quote = haystack[..abs]
        .chars()
        .next_back()
        .filter(|c| *c == '"' || *c == '\'')?;
    let after_quote = after.strip_prefix(quote)?;
    let ws = after_quote
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    (after_quote.as_bytes().get(ws) == Some(&b':')).then_some((name.len() + 1 + ws + 1, true))
}

fn next_auth_header_match<'a>(
    lower: &str,
    cursor: usize,
    headers: &[&'a str],
) -> Option<(usize, &'a str, usize, bool)> {
    headers
        .iter()
        .filter_map(|header| {
            let abs = find_next_bounded(lower, cursor, header, |haystack, pos| {
                auth_header_colon_len(haystack, pos, header).is_some()
            })?;
            let (hlen, key_quoted) = auth_header_colon_len(lower, abs, header)?;
            Some((abs, *header, hlen, key_quoted))
        })
        .min_by_key(|m| m.0)
}

fn emit_unquoted_header_secret(
    out: &mut String,
    token_tail: &str,
    is_cookie: bool,
    outer_quote: Option<char>,
) -> usize {
    let end_rel = if is_cookie {
        scan_cookie_value_end(token_tail, outer_quote)
    } else {
        token_tail
            .find(|c: char| matches!(c, '\r' | '\n' | '\'' | '"' | ';' | ',') || c.is_whitespace())
            .unwrap_or(token_tail.len())
    };
    if end_rel > 0 {
        out.push_str("<REDACTED>");
    }
    end_rel
}

fn emit_scrubbed_header_value(
    out: &mut String,
    val_slice: &str,
    is_cookie: bool,
    outer_quote: Option<char>,
) -> usize {
    if let Some(quote) = val_slice.chars().next().filter(|c| *c == '"' || *c == '\'') {
        return emit_quoted_secret(out, val_slice, quote, !is_cookie);
    }
    let consumed = if is_cookie {
        0
    } else {
        matching_auth_scheme(val_slice).map_or(0, |scheme| {
            out.push_str(&val_slice[..scheme.len()]);
            scheme.len()
        })
    };
    let token_tail = &val_slice[consumed..];
    if let Some(quote) = token_tail
        .chars()
        .next()
        .filter(|c| *c == '"' || *c == '\'')
    {
        return consumed + emit_quoted_secret(out, token_tail, quote, false);
    }
    consumed + emit_unquoted_header_secret(out, token_tail, is_cookie, outer_quote)
}

fn scrub_auth_headers(input: &str) -> String {
    const HEADERS: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "private-token",
        "x-auth-token",
        "x-api-key",
        "cookie",
        "set-cookie",
    ];
    let mut out = String::with_capacity(input.len());
    let lower_buf = input.to_ascii_lowercase();
    let mut lower_rest = lower_buf.as_str();
    let mut rest = input;
    for _ in 0..=input.len() {
        let Some((pos, header, hlen, key_quoted)) = next_auth_header_match(lower_rest, 0, HEADERS)
        else {
            break;
        };
        let is_cookie = matches!(header, "cookie" | "set-cookie");
        let (prefix, from_header) = rest.split_at(pos);
        let (_, lower_from_header) = lower_rest.split_at(pos);
        let outer_quote = (!key_quoted)
            .then(|| {
                prefix
                    .chars()
                    .next_back()
                    .filter(|c| matches!(*c, '"' | '\''))
            })
            .flatten();
        let (header_and_colon, after_colon) = from_header.split_at(hlen);
        let (_, lower_after_colon) = lower_from_header.split_at(hlen);
        let ws_end = after_colon
            .find(|c: char| c != ' ' && c != '\t')
            .unwrap_or(after_colon.len());
        let (ws, val_slice) = after_colon.split_at(ws_end);
        let (_, lower_val) = lower_after_colon.split_at(ws_end);
        out.push_str(prefix);
        out.push_str(header_and_colon);
        out.push_str(ws);
        let val_consumed = emit_scrubbed_header_value(&mut out, val_slice, is_cookie, outer_quote);
        rest = &val_slice[val_consumed..];
        lower_rest = &lower_val[val_consumed..];
    }
    out.push_str(rest);
    out
}

fn is_token_boundary_before(haystack: &str, abs: usize) -> bool {
    abs == 0
        || haystack[..abs]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_')
}

fn find_earliest_bounded_prefix(
    haystack: &str,
    cursor: usize,
    prefixes: &[&str],
) -> Option<(usize, usize)> {
    prefixes
        .iter()
        .filter_map(|prefix| {
            find_next_bounded(haystack, cursor, prefix, is_token_boundary_before)
                .map(|abs| (abs, prefix.len()))
        })
        .min_by_key(|&(abs, len)| (abs, std::cmp::Reverse(len)))
}

const SECRET_KV_KEYS: &[&str] = &[
    "x-amz-security-token=",
    "x-amz-signature=",
    "x-amz-credential=",
    "x-goog-signature=",
    "x-goog-credential=",
    "key-pair-id=",
    "signature=",
    "access_token=",
    "refresh_token=",
    "session_token=",
    "private_token=",
    "auth_token=",
    "id_token=",
    "client_secret=",
    "password=",
    "passwd=",
    "proxy_password=",
    "proxy-password=",
    "api_key=",
    "apikey=",
    "api-key=",
    "x-api-key=",
    "secret=",
    "token=",
    "jwt=",
    "sas=",
];

fn emit_kv_secret_value(out: &mut String, rest: &str) -> usize {
    if let Some(quote) = rest.chars().next().filter(|c| matches!(*c, '"' | '\'')) {
        return emit_quoted_secret(out, rest, quote, false);
    }
    let val_end = rest
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '&' | '#' | '\'' | '"' | ')' | ']' | ',' | ';')
        })
        .unwrap_or(rest.len());
    if val_end > 0 {
        out.push_str("<REDACTED>");
    }
    val_end
}

fn scrub_key_value_secrets(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    for _ in 0..=input.len() {
        let Some((pos, klen)) = find_earliest_bounded_prefix(&lower, cursor, SECRET_KV_KEYS) else {
            break;
        };
        if pos < cursor {
            break;
        }
        out.push_str(&input[cursor..pos + klen]);
        let consumed = emit_kv_secret_value(&mut out, &input[pos + klen..]);
        let next_cursor = pos + klen + consumed;
        if next_cursor == cursor {
            break;
        }
        cursor = next_cursor;
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_known_token_prefixes(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "glpat-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "rpmx_",
    ];
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    for _ in 0..=input.len() {
        let Some((pos, plen)) = find_earliest_bounded_prefix(input, cursor, PREFIXES) else {
            break;
        };
        if pos < cursor {
            break;
        }
        let tail = &input[pos + plen..];
        let tok_len = tail
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(*c, '_' | '-'))
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        let next_cursor = if tok_len >= 8 {
            out.push_str(&input[cursor..pos]);
            out.push_str("<REDACTED_TOKEN>");
            pos + plen + tok_len
        } else {
            out.push_str(&input[cursor..pos + plen]);
            pos + plen
        };
        if next_cursor == cursor {
            break;
        }
        cursor = next_cursor;
    }
    out.push_str(&input[cursor..]);
    out
}

fn home_username_seg_len(after: &str) -> usize {
    after
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '/' | ':' | '"' | '\'' | ')' | ']' | ',' | ';' | '@')
        })
        .unwrap_or(after.len())
}

fn scrub_home_paths(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(pos) = find_next_bounded(input, cursor, prefix, |haystack, abs| {
        let prev_ok = abs == 0
            || haystack[..abs].ends_with("://")
            || haystack[..abs].ends_with("://localhost")
            || haystack[..abs].chars().next_back().is_some_and(|c| {
                c.is_whitespace() || matches!(c, '=' | ':' | '"' | '\'' | '(' | '[' | ',' | ';')
            });
        prev_ok && home_username_seg_len(&haystack[abs + prefix.len()..]) > 0
    }) {
        let seg_len = home_username_seg_len(&input[pos + prefix.len()..]);
        out.push_str(&input[cursor..pos + prefix.len()]);
        out.push_str("<USER>");
        cursor = pos + prefix.len() + seg_len;
    }
    out.push_str(&input[cursor..]);
    out
}

fn replace_bounded_token(input: &str, token: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    for (pos, matched) in input.match_indices(token) {
        if pos < cursor {
            continue;
        }
        let prev_ok = input[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_pos = pos + matched.len();
        let next_ok = input[after_pos..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if prev_ok && next_ok {
            out.push_str(&input[cursor..pos]);
            out.push_str(replacement);
            cursor = after_pos;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

/// Resolves the persistent log directory from explicit test/env inputs.
#[must_use]
pub fn resolve_log_dir_with_inputs(
    explicit_override: Option<&str>,
    effective_root: bool,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
) -> PathBuf {
    if effective_root {
        return PathBuf::from("/var/log/rpmx");
    }
    if let Some(dir) = explicit_override.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(state_home) = xdg_state_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(state_home).join("rpmx").join("logs");
    }
    if let Some(home_dir) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("rpmx")
            .join("logs");
    }
    env::temp_dir().join("rpmx-logs")
}

/// Resolves the host log directory safely without creating root-owned paths inside `$HOME`.
#[must_use]
pub fn resolve_log_dir() -> PathBuf {
    let explicit = env::var("RPMX_LOG_DIR").ok();
    let xdg_state = env::var("XDG_STATE_HOME").ok();
    let home = env::var("HOME").ok();
    resolve_log_dir_with_inputs(
        explicit.as_deref(),
        is_effective_root(),
        xdg_state.as_deref(),
        home.as_deref(),
    )
}

/// Lock-safe, size-rotated persistent file logger scrubbing secrets automatically.
#[derive(Debug, Clone)]
pub struct DiagnosticLogger {
    dir: PathBuf,
    retention: u32,
    max_bytes: u64,
    redactor: RedactionContext,
}

impl DiagnosticLogger {
    /// Builds a logger targeting `dir` with `retention` maximum files and `max_bytes` per file.
    #[must_use]
    pub const fn new(
        dir: PathBuf,
        retention: u32,
        max_bytes: u64,
        redactor: RedactionContext,
    ) -> Self {
        Self {
            dir,
            retention,
            max_bytes,
            redactor,
        }
    }

    /// Builds a logger from `$RPMX_LOG_DIR` / XDG state path (or `/var/log/rpmx` when root).
    #[must_use]
    pub fn from_env(retention: u32) -> Self {
        Self::new(
            resolve_log_dir(),
            retention,
            DEFAULT_MAX_LOG_BYTES,
            RedactionContext::from_env(),
        )
    }

    /// Returns the directory containing rotated `rpmx.log` diagnostic files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Appends one redacted UTC-timestamped line to `rpmx.log`, rotating older files under lock.
    ///
    /// # Errors
    /// Returns an error message if log directory creation, lock acquisition, or writing fails.
    pub fn append(&self, level: &str, message: &str) -> Result<(), String> {
        if self.retention == 0 {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("failed to create log dir {}: {e}", self.dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        }

        let _proc_guard = PROCESS_LOG_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _file_guard = acquire_file_lock(&self.dir.join("rpmx.log.lock"))?;

        let scrubbed = redact_text(message, &self.redactor).replace(['\r', '\n'], " ");
        let line = format!(
            "[{}] [{}] {}\n",
            format_unix_secs_rfc3339(unix_now_secs()),
            level.trim().to_ascii_uppercase(),
            scrubbed.trim()
        );

        let active = self.dir.join("rpmx.log");
        if fs::symlink_metadata(&active).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "refusing to write diagnostic log symlink {}",
                active.display()
            ));
        }
        let cur_len = fs::metadata(&active).map_or(0, |m| m.len());
        let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if cur_len > 0 && cur_len.saturating_add(line_len) > self.max_bytes {
            rotate_files(&self.dir, self.retention);
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&active)
            .map_err(|e| format!("failed to open {}: {e}", active.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&active, fs::Permissions::from_mode(0o600));
        }

        file.write_all(line.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", active.display()))
    }

    /// Lists existing rotated log files (`rpmx.log`, `rpmx.log.1`, ...) newest-first.
    #[must_use]
    pub fn list_log_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let active = self.dir.join("rpmx.log");
        if active.is_file() {
            files.push(active);
        }
        for idx in 1..self.retention.max(1) {
            let rotated = self.dir.join(format!("rpmx.log.{idx}"));
            if rotated.is_file() {
                files.push(rotated);
            }
        }
        files
    }

    /// Reads up to `max_lines` most recent redacted lines across active and previous rotated logs.
    #[must_use]
    pub fn read_recent_lines(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 {
            return Vec::new();
        }
        let mut collected = Vec::new();
        let rotated = self.dir.join("rpmx.log.1");
        if let Ok(prev) = fs::read_to_string(&rotated) {
            for line in prev.lines() {
                collected.push(redact_text(line, &self.redactor));
            }
        }
        let active = self.dir.join("rpmx.log");
        if let Ok(cur) = fs::read_to_string(&active) {
            for line in cur.lines() {
                collected.push(redact_text(line, &self.redactor));
            }
        }
        if collected.len() > max_lines {
            collected.drain(0..collected.len() - max_lines);
        }
        collected
    }
}

struct LockFileGuard(PathBuf);

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_file_lock(lock_path: &Path) -> Result<LockFileGuard, String> {
    let start = SystemTime::now();
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(_) => return Ok(LockFileGuard(lock_path.to_path_buf())),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::metadata(lock_path)
                    && let Ok(modified) = meta.modified()
                    && SystemTime::now()
                        .duration_since(modified)
                        .is_ok_and(|age| age > Duration::from_secs(STALE_LOCK_SECS))
                {
                    let _ = fs::remove_file(lock_path);
                    continue;
                }
                if SystemTime::now()
                    .duration_since(start)
                    .is_ok_and(|elapsed| elapsed > Duration::from_millis(LOCK_TIMEOUT_MS))
                {
                    return Err(format!(
                        "timed out waiting for log lock {}",
                        lock_path.display()
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                return Err(format!(
                    "failed acquiring log lock {}: {e}",
                    lock_path.display()
                ));
            }
        }
    }
}

fn rotate_files(dir: &Path, retention: u32) {
    let active = dir.join("rpmx.log");
    let max_backups = retention.saturating_sub(1);
    if max_backups == 0 {
        let _ = fs::remove_file(&active);
        return;
    }

    let oldest = dir.join(format!("rpmx.log.{max_backups}"));
    let _ = fs::remove_file(&oldest);
    for idx in (1..max_backups).rev() {
        let from = dir.join(format!("rpmx.log.{idx}"));
        let to = dir.join(format!("rpmx.log.{}", idx + 1));
        if from.exists() {
            let _ = fs::rename(from, to);
        }
    }
    if active.exists() {
        let _ = fs::rename(&active, dir.join("rpmx.log.1"));
    }
}

/// GitHub Issue template variants matched by `.github/ISSUE_TEMPLATE/*.yml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueTemplate {
    BugReport,
    FeatureRequest,
    Feedback,
}

impl IssueTemplate {
    /// Parses CLI `--template` values (`bug`, `feature`, `feedback`).
    ///
    /// # Errors
    /// Returns an error message on unknown template identifiers.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bug" | "bug_report" | "bug-report" => Ok(Self::BugReport),
            "feature" | "feature_request" | "feature-request" => Ok(Self::FeatureRequest),
            "feedback" => Ok(Self::Feedback),
            other => Err(format!(
                "unknown issue template `{other}` (expected `bug`, `feature`, or `feedback`)"
            )),
        }
    }

    /// Returns the GitHub issue template filename for this template variant.
    #[must_use]
    pub const fn filename(self) -> &'static str {
        match self {
            Self::BugReport => "bug_report.yml",
            Self::FeatureRequest => "feature_request.yml",
            Self::Feedback => "feedback.yml",
        }
    }

    /// Returns the GitHub issue label associated with this template variant.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BugReport => "bug",
            Self::FeatureRequest => "enhancement",
            Self::Feedback => "feedback",
        }
    }
}

/// Sanitized host, configuration, and log snapshot for support & bug reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub app_version: String,
    pub distro: String,
    pub package_manager: String,
    pub upgrade_mode: String,
    pub is_immutable: bool,
    pub enabled_sources: Vec<String>,
    pub priority: Vec<String>,
    pub parallel_downloads: u8,
    pub download_accelerator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zypp_max_concurrent_connections: Option<u32>,
    pub log_dir: String,
    pub log_files: Vec<String>,
    pub recent_logs: Vec<String>,
    pub redacted_config: String,
}

impl DiagnosticReport {
    /// Formats a clean Markdown diagnostic bundle safe to attach to GitHub issues.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut out = format!(
            "# YAPA Diagnostics Report\n\n\
             - **rpmx version:** `{}`\n\
             - **Distro:** {}\n\
             - **Package manager:** `{}` (upgrade: `{}`, immutable: `{}`)\n\
             - **Enabled sources:** `{}`\n\
             - **Priority order:** `{}`\n\
             - **Downloads:** parallel=`{}`, accelerator=`{}`\n",
            self.app_version,
            self.distro,
            self.package_manager,
            self.upgrade_mode,
            self.is_immutable,
            self.enabled_sources.join(", "),
            self.priority.join(", "),
            self.parallel_downloads,
            self.download_accelerator
        );
        if let Some(n) = self.zypp_max_concurrent_connections {
            let _ = writeln!(
                out,
                "- **openSUSE zypp.conf `download.max_concurrent_connections`:** `{n}`"
            );
        }
        let _ = writeln!(out, "- **Log directory:** `{}`", self.log_dir);
        out.push_str("\n## Redacted Config\n\n```toml\n");
        out.push_str(self.redacted_config.trim_end());
        out.push_str("\n```\n\n## Recent Logs (Redacted)\n\n```text\n");
        if self.recent_logs.is_empty() {
            out.push_str("(no log entries recorded yet)\n");
        } else {
            for line in &self.recent_logs {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push_str("```\n");
        out
    }
}

/// Collects non-elevated, auto-redacted host diagnostics and recent log lines.
#[must_use]
pub fn collect_diagnostics(
    config: &RpmxConfig,
    logger: &DiagnosticLogger,
    tail_lines: usize,
) -> DiagnosticReport {
    let ctx = &logger.redactor;
    let (distro, package_manager, upgrade_mode, is_immutable) = match detect_host() {
        Ok(info) => (
            redact_text(&info.pretty_name, ctx),
            info.package_manager.as_str().to_owned(),
            info.upgrade_mode.as_str().to_owned(),
            info.is_immutable,
        ),
        Err(err) => (
            redact_text(&format!("unavailable ({err})"), ctx),
            "unknown".to_owned(),
            "unknown".to_owned(),
            false,
        ),
    };

    DiagnosticReport {
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        distro,
        package_manager,
        upgrade_mode,
        is_immutable,
        enabled_sources: config.enabled.clone(),
        priority: config.priority.clone(),
        parallel_downloads: config.downloads.parallel,
        download_accelerator: config.downloads.accelerator.as_str().to_owned(),
        zypp_max_concurrent_connections: read_host_zypp_max_concurrent_connections(),
        log_dir: redact_text(&logger.dir().to_string_lossy(), ctx),
        log_files: logger
            .list_log_files()
            .into_iter()
            .map(|p| {
                p.file_name()
                    .map_or_else(String::new, |f| f.to_string_lossy().into_owned())
            })
            .collect(),
        recent_logs: logger.read_recent_lines(tail_lines),
        redacted_config: redact_text(&config.to_toml(), ctx),
    }
}

/// Writes an exported Markdown diagnostic report atomically with owner-only `0o600` permissions.
///
/// # Errors
/// Returns an error message if creating parent directories or writing fails.
pub fn export_report(path: &Path, report: &DiagnosticReport) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create export dir {}: {e}", parent.display()))?;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "refusing to overwrite symlink export target {}",
            path.display()
        ));
    }
    let tmp = path.with_extension("md.tmp");
    if fs::symlink_metadata(&tmp).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write symlink temp export file {}",
            tmp.display()
        ));
    }
    let body = report.to_markdown();
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("failed creating {}: {e}", tmp.display()))?;
    file.write_all(body.as_bytes())
        .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed finalizing {}: {e}", path.display())
    })
}

fn build_github_base_url(
    repo_url: &str,
    template: IssueTemplate,
    report: &DiagnosticReport,
) -> Option<String> {
    let base_prefix = format!(
        "{}/issues/new?template={}&labels={}&rpmx_version={}&distro=",
        repo_url.trim_end_matches('/'),
        url_encode(template.filename()),
        url_encode(template.label()),
        url_encode(&report.app_version),
    );
    let encoded_distro = url_encode(&report.distro);
    if base_prefix.len() + encoded_distro.len() <= MAX_GITHUB_URL_LEN {
        Some(format!("{base_prefix}{encoded_distro}"))
    } else if base_prefix.len() <= MAX_GITHUB_URL_LEN {
        let distro_budget = MAX_GITHUB_URL_LEN - base_prefix.len();
        Some(format!(
            "{base_prefix}{}",
            encode_up_to(&report.distro, distro_budget)
        ))
    } else {
        None
    }
    .or_else(|| Some(clamp_percent_encoded_len(&base_prefix, MAX_GITHUB_URL_LEN)))
}

fn encode_bounded_tail_logs(recent_logs: &[String], rem_budget: usize) -> String {
    let mut tail_lines: Vec<&str> = recent_logs
        .iter()
        .rev()
        .take(20)
        .map(String::as_str)
        .collect();
    tail_lines.reverse();

    let encoded_lines: Vec<String> = tail_lines
        .iter()
        .map(|line| url_encode(&format!("{line}\n")))
        .collect();
    if encoded_lines.iter().map(String::len).sum::<usize>() <= rem_budget {
        return encoded_lines.concat();
    }

    let marker = url_encode("...[truncated]\n");
    if marker.len() >= rem_budget {
        return String::new();
    }
    let lines_budget = rem_budget - marker.len();
    let mut kept_rev = Vec::new();
    let mut used = 0usize;
    for enc in encoded_lines.iter().rev() {
        if used + enc.len() > lines_budget {
            break;
        }
        used += enc.len();
        kept_rev.push(enc.as_str());
    }
    if !kept_rev.is_empty() {
        kept_rev.reverse();
        return format!("{marker}{}", kept_rev.concat());
    }

    let newest = tail_lines.last().copied().unwrap_or("");
    let mut tail_rev = Vec::new();
    let mut tail_used = 0usize;
    for ch in newest.chars().rev() {
        let mut buf = [0u8; 4];
        let enc = url_encode(ch.encode_utf8(&mut buf));
        if tail_used + enc.len() > lines_budget {
            break;
        }
        tail_used += enc.len();
        tail_rev.push(enc);
    }
    tail_rev.reverse();
    format!("{marker}{}", tail_rev.concat())
}

/// Builds a browser-safe (`<= 4096` byte) pre-filled GitHub new-issue URL for the selected template.
#[must_use]
pub fn build_github_issue_url(
    repo_url: &str,
    template: IssueTemplate,
    report: &DiagnosticReport,
) -> String {
    let base = build_github_base_url(repo_url, template, report).unwrap_or_default();
    if !matches!(template, IssueTemplate::BugReport) {
        return base;
    }

    let snippet_header = "&diagnostics=";
    let budget = MAX_GITHUB_URL_LEN
        .saturating_sub(base.len())
        .saturating_sub(snippet_header.len());
    if budget == 0 {
        return base;
    }

    let header = format!(
        "backend={} ({}, immutable={})\nsources={}\n",
        report.package_manager,
        report.upgrade_mode,
        report.is_immutable,
        report.enabled_sources.join(","),
    );
    let encoded_header = url_encode(&header);
    if encoded_header.len() >= budget {
        return format!("{base}{snippet_header}{}", encode_up_to(&header, budget));
    }

    let rem_budget = budget - encoded_header.len();
    let tail_encoded = encode_bounded_tail_logs(&report.recent_logs, rem_budget);
    format!("{base}{snippet_header}{encoded_header}{tail_encoded}")
}

fn decode_percent_byte_at(bytes: &[u8], triplet_start: usize) -> Option<u8> {
    if bytes.get(triplet_start) != Some(&b'%') {
        return None;
    }
    let hi = hex_nibble(*bytes.get(triplet_start + 1)?)?;
    let lo = hex_nibble(*bytes.get(triplet_start + 2)?)?;
    Some(hi * 16 + lo)
}

fn trim_incomplete_utf8_percent_tail(bytes: &[u8], end: usize) -> usize {
    let mut seq_start = end;
    while seq_start >= 3 {
        let Some(val) = decode_percent_byte_at(bytes, seq_start - 3) else {
            break;
        };
        if (val & 0xC0) == 0x80 {
            seq_start -= 3;
            continue;
        }
        if val >= 0xC0 {
            let expected = val.leading_ones() as usize;
            let actual = (end - (seq_start - 3)) / 3;
            if actual < expected {
                return seq_start - 3;
            }
        }
        break;
    }
    end
}

fn clamp_percent_encoded_len(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = s.as_bytes();
    if end >= 1 && bytes[end - 1] == b'%' {
        end -= 1;
    } else if end >= 2 && bytes[end - 2] == b'%' {
        end -= 2;
    }
    let clamped = trim_incomplete_utf8_percent_tail(bytes, end);
    s[..clamped].to_owned()
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0x0F));
        }
    }
    out
}

fn encode_up_to(raw: &str, max_encoded_bytes: usize) -> String {
    let suffix = url_encode("\n...[truncated]");
    let mut out = String::with_capacity(max_encoded_bytes.min(raw.len() * 3));
    for ch in raw.chars() {
        let mut buf = [0u8; 4];
        let encoded = url_encode(ch.encode_utf8(&mut buf));
        if out.len() + encoded.len() + suffix.len() > max_encoded_bytes {
            if out.len() + suffix.len() <= max_encoded_bytes {
                out.push_str(&suffix);
            }
            break;
        }
        out.push_str(&encoded);
    }
    out
}

const fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_auth_headers_handles_quotes_schemes_newlines_and_match_ordering() {
        let multiline = [
            "Set-Cookie: a=1\n",
            "Authorization: Bearer \"sec\\",
            "ret\"\n",
            "X-Api-Key: 'unclosed\n",
            "X-Next: visible\n",
            "Authorization: \n",
            "'Cookie': s=2",
        ]
        .concat();
        let scrubbed = scrub_auth_headers(&multiline);
        assert!(scrubbed.contains("Set-Cookie: <REDACTED>"));
        assert!(scrubbed.contains("Authorization: Bearer \"<REDACTED>\""));
        assert!(scrubbed.contains("X-Api-Key: '<REDACTED>\nX-Next: visible"));
        assert!(scrubbed.contains("Authorization: \n"));
        assert!(scrubbed.contains("'Cookie': <REDACTED>"));
        assert!(!scrubbed.contains("sec"));
        assert!(!scrubbed.contains("unclosed"));
        assert!(!scrubbed.contains("s=2"));

        let empty_quoted = "Authorization: Bearer \"\"";
        assert_eq!(
            scrub_auth_headers(empty_quoted),
            "Authorization: Bearer \"\""
        );
        assert_eq!(
            scrub_auth_headers("curl -H \"Cookie: sid=123; a=b\" tail"),
            "curl -H \"Cookie: <REDACTED>\" tail"
        );
        assert_eq!(
            scrub_auth_headers("curl -H 'Cookie: sid=123; a=b' tail"),
            "curl -H 'Cookie: <REDACTED>' tail"
        );
        assert_eq!(
            scrub_auth_headers("\"Cookie\": s=\"a b\"\nend"),
            "\"Cookie\": <REDACTED>\nend"
        );
        assert_eq!(
            scrub_auth_headers("\"Cookie\": s=\"a b\"'end"),
            "\"Cookie\": <REDACTED>'end"
        );
    }

    fn sample_github_issue_report(distro: &str) -> DiagnosticReport {
        DiagnosticReport {
            app_version: "0.1.5".to_owned(),
            distro: distro.to_owned(),
            package_manager: "dnf5".to_owned(),
            upgrade_mode: "Transactional".to_owned(),
            is_immutable: false,
            enabled_sources: Vec::new(),
            priority: Vec::new(),
            parallel_downloads: 4,
            download_accelerator: "None".to_owned(),
            zypp_max_concurrent_connections: None,
            log_dir: "/tmp/logs".to_owned(),
            log_files: Vec::new(),
            recent_logs: Vec::new(),
            redacted_config: "ok".to_owned(),
        }
    }

    #[test]
    fn build_github_issue_url_respects_len_bounds_on_extreme_distro_and_repo() {
        let report = sample_github_issue_report(&"Fedora-".repeat(900));
        let url_long_distro = build_github_issue_url(
            "https://github.com/example/rpmx",
            IssueTemplate::BugReport,
            &report,
        );
        assert!(url_long_distro.len() > 4000 && url_long_distro.len() <= MAX_GITHUB_URL_LEN);

        let report_med =
            sample_github_issue_report("Fedora Linux 42 Workstation Edition x86_64 Desktop");
        let url_med = build_github_issue_url(
            "https://github.com/example/rpmx",
            IssueTemplate::BugReport,
            &report_med,
        );
        assert!(
            url_med.contains("Workstation%20Edition%20x86_64%20Desktop")
                && url_med.len() <= MAX_GITHUB_URL_LEN
        );
    }

    #[test]
    fn build_github_issue_url_covers_long_repo_feature_template_and_exact_fit() {
        let report = sample_github_issue_report("");
        let url_long_repo = build_github_issue_url(
            &format!("https://github.com/{}/rpmx", "o".repeat(4200)),
            IssueTemplate::BugReport,
            &report,
        );
        assert!(url_long_repo.len() <= MAX_GITHUB_URL_LEN);

        let feat = build_github_issue_url(
            "https://github.com/example/rpmx",
            IssueTemplate::FeatureRequest,
            &report,
        );
        assert!(feat.contains("template=feature_request.yml"));
        assert!(!feat.contains("&diagnostics="));

        let mut report_empty_distro = report;
        let prefix_len = build_github_base_url(
            "https://github.com/example/rpmx",
            IssueTemplate::BugReport,
            &report_empty_distro,
        )
        .unwrap()
        .len();
        report_empty_distro.distro = "a".repeat(MAX_GITHUB_URL_LEN - prefix_len);
        let exact_fit = build_github_base_url(
            "https://github.com/example/rpmx",
            IssueTemplate::BugReport,
            &report_empty_distro,
        )
        .unwrap();
        assert_eq!(exact_fit.len(), MAX_GITHUB_URL_LEN);
        assert!(exact_fit.ends_with(&"a".repeat(64)));
    }

    #[test]
    fn find_earliest_bounded_prefix_and_scrubbers_handle_ties_and_empty_input() {
        assert_eq!(
            find_earliest_bounded_prefix("ab", 0, &["ab", "a"]),
            Some((0, 2))
        );
        assert_eq!(
            find_earliest_bounded_prefix("ab", 0, &["a", "ab"]),
            Some((0, 2))
        );
        assert_eq!(
            find_earliest_bounded_prefix("x a ab", 0, &["ab", "a"]),
            Some((2, 1))
        );
        assert_eq!(
            find_earliest_bounded_prefix("x ab", 1, &["ab", "a"]),
            Some((2, 2))
        );
        assert_eq!(find_earliest_bounded_prefix("none", 0, &["ab", "a"]), None);

        assert_eq!(scrub_key_value_secrets(""), "");
        assert_eq!(scrub_key_value_secrets("plain text"), "plain text");
        assert_eq!(
            scrub_key_value_secrets(&["token", "=\"1234\" ", "token", "='5678'"].concat()),
            "token=\"<REDACTED>\" token='<REDACTED>'"
        );
        assert_eq!(
            scrub_key_value_secrets(&["a ", "token", "=alpha&", "secret", "=beta"].concat()),
            "a token=<REDACTED>&secret=<REDACTED>"
        );
        assert_eq!(scrub_known_token_prefixes(""), "");
        assert_eq!(scrub_known_token_prefixes("rpmx_short"), "rpmx_short");
        let dynamic_tok = ["rpmx", "_abcdefgh1234"].concat();
        assert_eq!(scrub_known_token_prefixes(&dynamic_tok), "<REDACTED_TOKEN>");
        assert_eq!(
            scrub_known_token_prefixes(&format!("id={dynamic_tok}")),
            "id=<REDACTED_TOKEN>"
        );
    }

    #[test]
    fn decode_percent_and_utf8_tail_handle_partial_triplets() {
        for (bytes, start, expected) in [
            (b"%00".as_slice(), 0, Some(0x00)),
            (b"%01".as_slice(), 0, Some(0x01)),
            (b"abc%A59".as_slice(), 3, Some(0xA5)),
            (b"abc%A5".as_slice(), 0, None),
            (b"abc%ZZ".as_slice(), 3, None),
            (b"abc%A".as_slice(), 3, None),
            (b"abc%".as_slice(), 3, None),
        ] {
            assert_eq!(decode_percent_byte_at(bytes, start), expected);
        }

        for (bytes, end, expected) in [
            (b"a%41".as_slice(), 4, 4),
            (b"abcdef%C3%A9".as_slice(), 12, 12),
            (b"abcdef%C3".as_slice(), 9, 6),
            (b"%C3".as_slice(), 3, 0),
            (b"abc%E2%82%AC".as_slice(), 12, 12),
            (b"abc%E2%82".as_slice(), 9, 3),
            (b"abc%F0%9F%98%80".as_slice(), 15, 15),
            (b"abc%F0%9F%98".as_slice(), 12, 3),
            (b"x%98".as_slice(), 4, 4),
        ] {
            assert_eq!(trim_incomplete_utf8_percent_tail(bytes, end), expected);
        }
    }

    #[test]
    fn clamp_percent_encoded_len_and_long_multibyte_github_url_preserve_utf8() {
        for (raw, max_bytes, expected) in [
            ("abc", 3, "abc"),
            ("ab%C3%A9", 3, "ab"),
            ("ab%C3%A9", 4, "ab"),
            ("ab%C3%A9", 5, "ab"),
            ("ab%C3%A9", 8, "ab%C3%A9"),
            ("é%F0%9F%98%80", 1, ""),
            ("é%F0%9F%98%80", 11, "é"),
        ] {
            assert_eq!(clamp_percent_encoded_len(raw, max_bytes), expected);
        }

        let mut multibyte_report = sample_github_issue_report("");
        multibyte_report.app_version = "é".repeat(700);
        let clamped_url = build_github_issue_url(
            "https://github.com/example/rpmx",
            IssueTemplate::BugReport,
            &multibyte_report,
        );
        assert!(clamped_url.len() <= MAX_GITHUB_URL_LEN);
        assert!(clamped_url.len() > MAX_GITHUB_URL_LEN - 6);
        assert!(clamped_url.starts_with("https://github.com/example/rpmx/issues/new?"));
        assert!(clamped_url.ends_with("%C3%A9"));
    }

    #[test]
    fn scrub_key_value_secrets_preserves_empty_values() {
        assert_eq!(scrub_key_value_secrets("token= "), "token= ");
        assert_eq!(scrub_key_value_secrets("token="), "token=");
        assert_eq!(scrub_key_value_secrets("token=abc"), "token=<REDACTED>");
    }
}
