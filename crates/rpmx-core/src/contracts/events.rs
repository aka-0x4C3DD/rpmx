//! `v1` NDJSON event schema and process exit codes shared between `rpmx` and `rpmx-gui`.

use std::io::BufRead;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Frozen schema version tag emitted on every `v1` NDJSON line.
pub const SCHEMA_VERSION: &str = "v1";

/// Documented exit codes for `rpmx` (see `docs/specs/events.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    /// Command completed successfully.
    Ok = 0,
    /// Unclassified runtime error.
    GeneralError = 1,
    /// Invalid CLI arguments or flags.
    CliUsage = 2,
    /// Planning succeeded; awaiting `--yes` confirmation.
    ConfirmRequired = 10,
    /// Host OS is not a supported Fedora/openSUSE variant.
    UnsupportedDistro = 11,
    /// `pkexec`/polkit authentication failed or was cancelled.
    ElevationFailed = 12,
    /// Underlying package manager failed.
    BackendError = 13,
    /// Interrupted by `SIGINT`/`SIGTERM`.
    Cancelled = 14,
    /// Requested package or source was not found.
    NotFound = 15,
}

impl ExitCode {
    /// Returns the numeric process exit code.
    #[must_use]
    pub const fn code(self) -> i32 {
        self as i32
    }
}

/// A single package change proposed in a `confirm-required` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedChange {
    /// Action to perform (e.g. `"install"`, `"remove"`, `"upgrade"`).
    pub action: String,
    /// Package identifier.
    pub name: String,
    /// Target or current version, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Resolved source identifier (e.g. `"native"`, `"flatpak"`).
    pub source: String,
}

/// Top-level `v1` NDJSON event envelope serialized one object per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Event schema version (`"v1"`).
    pub event: String,
    /// UTC RFC 3339 timestamp.
    pub ts: String,
    /// Discriminated event payload (`"type"` + fields).
    #[serde(flatten)]
    pub payload: Event,
}

impl EventEnvelope {
    /// Wraps an [`Event`] in a `"v1"` envelope stamped with the current UTC time.
    #[must_use]
    pub fn now(payload: Event) -> Self {
        Self {
            event: SCHEMA_VERSION.to_owned(),
            ts: utc_rfc3339_now(),
            payload,
        }
    }

    /// Serializes this event to a single-line JSON string (without trailing newline).
    ///
    /// # Errors
    /// Returns an error if serialization fails.
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

// A future v1 event is ignorable. A malformed known event could hide a result or error.
fn is_unknown_v1_event(line: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    value["event"] == SCHEMA_VERSION
        && value["ts"].is_string()
        && value["type"].as_str().is_some_and(|kind| {
            !matches!(
                kind,
                "start" | "item" | "progress" | "confirm-required" | "warning" | "error" | "done"
            )
        })
}

struct V1StreamState {
    started: bool,
    confirmed: bool,
    valid: bool,
    terminal: Option<i32>,
}

impl V1StreamState {
    const fn new() -> Self {
        Self {
            started: false,
            confirmed: false,
            valid: true,
            terminal: None,
        }
    }

    fn record_done_transition(&mut self, ok: bool, exit_code: i32) {
        let expected = if self.confirmed {
            ExitCode::ConfirmRequired
        } else {
            ExitCode::Ok
        };
        self.valid &= ok && exit_code == expected.code();
        self.terminal = Some(exit_code);
    }

    fn record_payload_transition(&mut self, payload: &Event) {
        if let Event::Start { .. } = payload {
            if self.started {
                self.valid = false;
            } else {
                self.started = true;
            }
            return;
        }
        if !self.started || matches!(payload, Event::Error { .. }) {
            self.valid = false;
            return;
        }
        match payload {
            Event::ConfirmRequired { .. } => {
                self.valid &= !self.confirmed;
                self.confirmed = true;
            }
            Event::Done { ok, exit_code, .. } => self.record_done_transition(*ok, *exit_code),
            _ => {}
        }
    }

    fn process_line(&mut self, line: &[u8], emit: &mut impl FnMut(EventEnvelope)) {
        let Ok(env) = serde_json::from_slice::<EventEnvelope>(line) else {
            self.valid &= is_unknown_v1_event(line);
            return;
        };
        if env.event != SCHEMA_VERSION || self.terminal.is_some() {
            self.valid = false;
            return;
        }
        self.record_payload_transition(&env.payload);
        emit(env);
    }
}

/// Drain a CLI stream and return the successful terminal code, if any.
/// Forward known events as they arrive, including errors. Callers must compare the
/// result with the process status before treating a plan or command as successful.
pub fn read_v1_stdout(
    mut reader: impl BufRead,
    mut emit: impl FnMut(EventEnvelope),
) -> Option<i32> {
    let mut line = Vec::new();
    let mut state = V1StreamState::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if !line.iter().all(u8::is_ascii_whitespace) {
            state.process_line(&line, &mut emit);
        }
    }
    state.terminal.filter(|_| state.valid)
}

/// Event variants carried inside [`EventEnvelope`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Event {
    /// Emitted once at the beginning of a command invocation.
    Start {
        command: String,
        dry_run: bool,
        elevated: bool,
    },
    /// Streamed result item for query/listing commands.
    Item { kind: String, data: Value },
    /// Progress update during long-running operations.
    Progress {
        stage: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        percent: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cancellable: Option<bool>,
    },
    /// Two-phase confirmation request emitted when `--yes` was omitted.
    ConfirmRequired {
        action: String,
        source: String,
        requires_elevation: bool,
        reboot_required: bool,
        summary: String,
        changes: Vec<PlannedChange>,
    },
    /// Non-fatal diagnostic warning.
    Warning { code: String, message: String },
    /// Operation-aborting error.
    Error {
        code: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
    },
    /// Final event emitted before process exit.
    Done {
        ok: bool,
        exit_code: i32,
        staged: bool,
        reboot_required: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
}

/// Returns the current Unix epoch timestamp in seconds.
#[must_use]
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn utc_rfc3339_now() -> String {
    format_unix_secs_rfc3339(unix_now_secs())
}

/// Formats Unix epoch seconds as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn format_unix_secs_rfc3339(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days conversion (proleptic Gregorian).
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year_base = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year_base + 1 } else { year_base };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unix_epoch_and_known_date() {
        assert_eq!(format_unix_secs_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_secs_rfc3339(1_795_931_700),
            "2026-11-29T05:55:00Z"
        );
    }

    #[test]
    fn serializes_confirm_required_with_v1_envelope() {
        let env = EventEnvelope::now(Event::ConfirmRequired {
            action: "install".to_owned(),
            source: "native".to_owned(),
            requires_elevation: true,
            reboot_required: false,
            summary: "Install 1 package".to_owned(),
            changes: vec![PlannedChange {
                action: "install".to_owned(),
                name: "ripgrep".to_owned(),
                version: Some("14.1.1".to_owned()),
                source: "native".to_owned(),
            }],
        });

        let json = env.to_json_line().expect("serialize");
        let parsed: Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["event"], "v1");
        assert_eq!(parsed["type"], "confirm-required");
        assert_eq!(parsed["requires_elevation"], true);
        assert_eq!(parsed["changes"][0]["name"], "ripgrep");
    }

    #[test]
    fn deserializes_ignoring_unknown_fields() {
        let raw = r#"{"event":"v1","ts":"2026-11-29T00:00:00Z","type":"done","ok":true,"exit_code":0,"staged":true,"reboot_required":true,"future_field":"ignored"}"#;
        let env: EventEnvelope = serde_json::from_str(raw).expect("round-trip");
        assert_eq!(env.event, "v1");
        assert!(matches!(
            env.payload,
            Event::Done {
                ok: true,
                exit_code: 0,
                staged: true,
                reboot_required: true,
                summary: None
            }
        ));
    }

    #[test]
    fn progress_cancellable_is_additive_and_backward_compatible() {
        let old_json = r#"{"event":"v1","ts":"2026-11-29T00:00:00Z","type":"progress","stage":"download","message":"Downloading...","percent":50.0}"#;
        let parsed: EventEnvelope = serde_json::from_str(old_json).expect("old progress parses");
        assert!(matches!(
            parsed.payload,
            Event::Progress {
                percent: Some(_),
                cancellable: None,
                ..
            }
        ));

        let commit_env = EventEnvelope::now(Event::Progress {
            stage: "dnf5".to_owned(),
            message: "Running transaction".to_owned(),
            percent: Some(80.0),
            cancellable: Some(false),
        });
        let serialized = commit_env.to_json_line().expect("serialize");
        let val: Value = serde_json::from_str(&serialized).expect("json");
        assert_eq!(val["cancellable"], false);
    }

    #[test]
    fn package_summary_verified_is_additive_and_omits_none() {
        use crate::adapter::PackageSummary;

        let none_pkg = PackageSummary {
            name: "ripgrep".to_owned(),
            version: Some("14.1.1".to_owned()),
            source: "native".to_owned(),
            installed: false,
            summary: Some("Search tool".to_owned()),
            verified: None,
            scope: None,
        };
        let none_val = serde_json::to_value(&none_pkg).expect("serialize none");
        assert!(
            none_val.get("verified").is_none(),
            "verified: None must omit key: {none_val}"
        );
        assert!(
            none_val.get("scope").is_none(),
            "scope: None must omit key: {none_val}"
        );

        let true_pkg = PackageSummary {
            verified: Some(true),
            scope: Some("user".to_owned()),
            ..none_pkg.clone()
        };
        let true_val = serde_json::to_value(&true_pkg).expect("serialize true");
        assert_eq!(true_val["verified"], Value::Bool(true));
        assert_eq!(true_val["scope"], Value::String("user".to_owned()));

        let false_pkg = PackageSummary {
            verified: Some(false),
            ..none_pkg
        };
        let false_val = serde_json::to_value(&false_pkg).expect("serialize false");
        assert_eq!(false_val["verified"], Value::Bool(false));

        let legacy_json =
            r#"{"name":"fd","version":"10.0","source":"native","installed":true,"summary":"Find"}"#;
        let parsed: PackageSummary =
            serde_json::from_str(legacy_json).expect("legacy PackageSummary deserializes");
        assert_eq!(parsed.verified, None);
        assert_eq!(parsed.scope, None);
    }
}
