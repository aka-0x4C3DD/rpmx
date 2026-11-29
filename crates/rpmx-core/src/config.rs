//! Configuration loading and source priority routing (`config.toml`).

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;

/// Execution scope for Flatpak operations (`--user` unprivileged vs `--system` elevated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlatpakScope {
    #[default]
    User,
    System,
}

impl FlatpakScope {
    #[must_use]
    pub const fn flag(self) -> &'static str {
        match self {
            Self::User => "--user",
            Self::System => "--system",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }
}

/// User/system `config.toml` settings controlling source routing and provider defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpmxConfig {
    pub priority: Vec<String>,
    pub enabled: Vec<String>,
    pub flatpak_scope: FlatpakScope,
}

impl Default for RpmxConfig {
    fn default() -> Self {
        Self {
            priority: vec![
                "native".to_owned(),
                "flatpak".to_owned(),
                "copr".to_owned(),
                "obs".to_owned(),
                "appimage".to_owned(),
                "tarball".to_owned(),
            ],
            enabled: vec![
                "native".to_owned(),
                "flatpak".to_owned(),
                "appimage".to_owned(),
                "tarball".to_owned(),
            ],
            flatpak_scope: FlatpakScope::User,
        }
    }
}

impl RpmxConfig {
    /// Loads `config.toml` from `$RPMX_CONFIG`, `$XDG_CONFIG_HOME/rpmx/config.toml`,
    /// `~/.config/rpmx/config.toml`, or `/etc/rpmx/config.toml`, falling back to defaults.
    ///
    /// # Errors
    /// Returns a human-readable message if an explicit/existing config file is unreadable or malformed.
    pub fn load() -> Result<Self, String> {
        if let Some(explicit) = env::var_os("RPMX_CONFIG").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(explicit);
            let raw = fs::read_to_string(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            return Self::parse(&raw);
        }

        for candidate in default_config_paths() {
            if candidate.is_file() {
                let raw = fs::read_to_string(&candidate)
                    .map_err(|e| format!("failed to read {}: {e}", candidate.display()))?;
                return Self::parse(&raw);
            }
        }

        Ok(Self::default())
    }

    /// Parses `config.toml` text into an [`RpmxConfig`], supporting comments,
    /// multi-line arrays, and dotted/nested TOML table sections.
    ///
    /// # Errors
    /// Returns an error if a value or array syntax is malformed or invalid.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut section = String::new();

        for (stmt_idx, stmt) in collect_toml_statements(raw)?.into_iter().enumerate() {
            if let Some(inner) = stmt.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = normalize_section(inner);
                continue;
            }
            let Some((raw_k, raw_v)) = stmt.split_once('=') else {
                return Err(format!(
                    "invalid config statement {}: expected key = value",
                    stmt_idx + 1
                ));
            };
            let key = raw_k.trim().to_ascii_lowercase();
            let val = raw_v.trim();
            match (section.as_str(), key.as_str()) {
                ("" | "sources", "priority") => cfg.priority = parse_string_array(val)?,
                ("" | "sources", "enabled") => cfg.enabled = parse_string_array(val)?,
                ("" | "flatpak" | "sources.flatpak", "scope") | ("", "flatpak_scope") => {
                    let parsed = parse_string_scalar(val)?;
                    cfg.flatpak_scope = match parsed.to_ascii_lowercase().as_str() {
                        "user" => FlatpakScope::User,
                        "system" => FlatpakScope::System,
                        other => {
                            return Err(format!(
                                "invalid flatpak scope `{other}` (expected `user` or `system`)"
                            ));
                        }
                    };
                }
                _ => {}
            }
        }

        Ok(cfg)
    }

    /// Returns enabled source IDs ordered by `priority`, followed by any extra enabled sources.
    #[must_use]
    pub fn ordered_enabled_sources(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &self.priority {
            if self.is_enabled(p) && seen.insert(p.as_str()) {
                out.push(p.as_str());
            }
        }
        for e in &self.enabled {
            if seen.insert(e.as_str()) {
                out.push(e.as_str());
            }
        }
        out
    }

    /// Returns `true` if `source_id` appears in the `enabled` list.
    #[must_use]
    pub fn is_enabled(&self, source_id: &str) -> bool {
        self.enabled
            .iter()
            .any(|s| s.eq_ignore_ascii_case(source_id))
    }
}

fn default_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("rpmx/config.toml"));
    } else if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(home).join(".config/rpmx/config.toml"));
    }
    paths.push(PathBuf::from("/etc/rpmx/config.toml"));
    paths
}

fn normalize_section(raw: &str) -> String {
    raw.split('.')
        .map(|seg| seg.trim().trim_matches(|c| c == '"' || c == '\''))
        .collect::<Vec<_>>()
        .join(".")
        .to_ascii_lowercase()
}

fn collect_toml_statements(raw: &str) -> Result<Vec<String>, String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut bracket_depth: usize = 0;

    for raw_line in raw.lines() {
        let stripped = strip_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(stripped);
        bracket_depth = update_bracket_depth(bracket_depth, stripped)?;
        if bracket_depth == 0 {
            statements.push(std::mem::take(&mut current));
        }
    }

    if bracket_depth > 0 {
        return Err("unclosed `[` in config.toml".to_owned());
    }
    Ok(statements)
}

fn update_bracket_depth(mut depth: usize, slice: &str) -> Result<usize, String> {
    let mut in_quotes = false;
    let mut quote_char = '"';
    for ch in slice.chars() {
        match ch {
            '"' | '\'' => {
                if !in_quotes {
                    in_quotes = true;
                    quote_char = ch;
                } else if quote_char == ch {
                    in_quotes = false;
                }
            }
            '[' if !in_quotes => depth += 1,
            ']' if !in_quotes => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| "unexpected `]` in config.toml".to_owned())?;
            }
            _ => {}
        }
    }
    Ok(depth)
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut quote_char = '"';
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' | '\'' => {
                if !in_quotes {
                    in_quotes = true;
                    quote_char = ch;
                } else if quote_char == ch {
                    in_quotes = false;
                }
            }
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_string_scalar(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Ok(inner.to_owned());
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Ok(inner.to_owned());
    }
    Err(format!("expected quoted string, got `{trimmed}`"))
}

fn parse_string_array(raw: &str) -> Result<Vec<String>, String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected array `[...]`, got `{raw}`"))?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for part in inner.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let value = parse_string_scalar(token)?.to_ascii_lowercase();
        if !value.is_empty() && seen.insert(value.clone()) {
            items.push(value);
        }
    }
    Ok(items)
}
