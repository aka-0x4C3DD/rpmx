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

fn scrub_auth_headers(input: &str) -> String {
    const HEADERS: &[&str] = &[
        "authorization:",
        "proxy-authorization:",
        "private-token:",
        "x-auth-token:",
    ];
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while cursor < input.len() {
        let mut next_match: Option<(usize, usize)> = None;
        for header in HEADERS {
            if let Some(rel) = lower[cursor..].find(header) {
                let abs = cursor + rel;
                let prev_ok = abs == 0
                    || lower[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '-');
                if prev_ok && next_match.is_none_or(|(best, _)| abs < best) {
                    next_match = Some((abs, header.len()));
                }
            }
        }
        let Some((pos, hlen)) = next_match else {
            out.push_str(&input[cursor..]);
            break;
        };

        out.push_str(&input[cursor..pos + hlen]);
        let after_colon = &input[pos + hlen..];
        let ws_len = after_colon
            .char_indices()
            .take_while(|(_, c)| *c == ' ' || *c == '\t')
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        out.push_str(&after_colon[..ws_len]);

        let val_slice = &after_colon[ws_len..];
        let val_lower = val_slice.to_ascii_lowercase();
        let mut consumed = 0usize;
        for scheme in ["bearer ", "basic ", "token "] {
            if val_lower.starts_with(scheme) {
                out.push_str(&val_slice[..scheme.len()]);
                consumed = scheme.len();
                break;
            }
        }
        let token_tail = &val_slice[consumed..];
        let end_rel = token_tail
            .find(|c: char| matches!(c, '\r' | '\n' | '\'' | '"' | ';' | ',') || c.is_whitespace())
            .unwrap_or(token_tail.len());
        if end_rel > 0 {
            out.push_str("<REDACTED>");
        }
        cursor = pos + hlen + ws_len + consumed + end_rel;
    }
    out
}

fn scrub_key_value_secrets(input: &str) -> String {
    const KEYS: &[&str] = &[
        "access_token=",
        "client_secret=",
        "password=",
        "passwd=",
        "api_key=",
        "apikey=",
        "secret=",
        "token=",
    ];
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while cursor < input.len() {
        let mut next_match: Option<(usize, usize)> = None;
        for key in KEYS {
            if let Some(rel) = lower[cursor..].find(key) {
                let abs = cursor + rel;
                let prev_ok = abs == 0
                    || lower[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
                if prev_ok && next_match.is_none_or(|(best, _)| abs < best) {
                    next_match = Some((abs, key.len()));
                }
            }
        }
        let Some((pos, klen)) = next_match else {
            out.push_str(&input[cursor..]);
            break;
        };

        out.push_str(&input[cursor..pos + klen]);
        let rest = &input[pos + klen..];
        let val_end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '&' | '#' | '\'' | '"' | ')' | ']' | ',' | ';')
            })
            .unwrap_or(rest.len());
        if val_end > 0 {
            out.push_str("<REDACTED>");
        }
        cursor = pos + klen + val_end;
    }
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

    while cursor < input.len() {
        let mut next_match: Option<(usize, usize)> = None;
        for prefix in PREFIXES {
            if let Some(rel) = input[cursor..].find(prefix) {
                let abs = cursor + rel;
                let prev_ok = abs == 0
                    || input[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
                if prev_ok && next_match.is_none_or(|(best, _)| abs < best) {
                    next_match = Some((abs, prefix.len()));
                }
            }
        }
        let Some((pos, plen)) = next_match else {
            out.push_str(&input[cursor..]);
            break;
        };

        let tail = &input[pos + plen..];
        let tok_len = tail
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if tok_len >= 8 {
            out.push_str(&input[cursor..pos]);
            out.push_str("<REDACTED_TOKEN>");
            cursor = pos + plen + tok_len;
        } else {
            out.push_str(&input[cursor..pos + plen]);
            cursor = pos + plen;
        }
    }
    out
}

fn scrub_home_paths(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(prefix) {
        let pos = cursor + rel;
        let prev_ok = pos == 0
            || input[..pos].chars().next_back().is_some_and(|c| {
                c.is_whitespace() || matches!(c, '=' | ':' | '"' | '\'' | '(' | '[')
            });
        let after = &input[pos + prefix.len()..];
        let seg_len = after
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '/' | ':' | '"' | '\'' | ')' | ']' | ',' | ';' | '@')
            })
            .unwrap_or(after.len());
        if prev_ok && seg_len > 0 {
            out.push_str(&input[cursor..pos + prefix.len()]);
            out.push_str("<USER>");
            cursor = pos + prefix.len() + seg_len;
        } else {
            out.push_str(&input[cursor..pos + prefix.len()]);
            cursor = pos + prefix.len();
        }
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
    if let Some(dir) = explicit_override.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if effective_root {
        return PathBuf::from("/var/log/rpmx");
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
        let cur_len = fs::metadata(&active).map_or(0, |m| m.len());
        let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if cur_len > 0 && cur_len.saturating_add(line_len) > self.max_bytes {
            rotate_files(&self.dir, self.retention);
        }

        let is_new = !active.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active)
            .map_err(|e| format!("failed to open {}: {e}", active.display()))?;
        #[cfg(unix)]
        if is_new {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&active, fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        let _ = is_new;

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

    #[must_use]
    pub const fn filename(self) -> &'static str {
        match self {
            Self::BugReport => "bug_report.yml",
            Self::FeatureRequest => "feature_request.yml",
            Self::Feedback => "feedback.yml",
        }
    }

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
    let tmp = path.with_extension("md.tmp");
    let body = report.to_markdown();
    fs::write(&tmp, body.as_bytes())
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

/// Builds a browser-safe (`<= 4096` byte) pre-filled GitHub new-issue URL for the selected template.
#[must_use]
pub fn build_github_issue_url(
    repo_url: &str,
    template: IssueTemplate,
    report: &DiagnosticReport,
) -> String {
    let base = format!(
        "{}/issues/new?template={}&labels={}&rpmx_version={}&distro={}",
        repo_url.trim_end_matches('/'),
        url_encode(template.filename()),
        url_encode(template.label()),
        url_encode(&report.app_version),
        url_encode(&report.distro),
    );
    if !matches!(template, IssueTemplate::BugReport) {
        return clamp_utf8_len(&base, MAX_GITHUB_URL_LEN);
    }

    let snippet_header = "&diagnostics=";
    let tail_joined = report
        .recent_logs
        .iter()
        .rev()
        .take(20)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let full_diag = format!(
        "backend={} ({}, immutable={})\nsources={}\n{}\n",
        report.package_manager,
        report.upgrade_mode,
        report.is_immutable,
        report.enabled_sources.join(","),
        tail_joined
    );

    let budget = MAX_GITHUB_URL_LEN
        .saturating_sub(base.len())
        .saturating_sub(snippet_header.len());
    let encoded_diag = encode_up_to(&full_diag, budget);
    format!("{base}{snippet_header}{encoded_diag}")
}

fn clamp_utf8_len(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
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
