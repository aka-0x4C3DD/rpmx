//! Split user and system `SQLite` state storage (`/var/lib/rpmx/state.db` and `$XDG_DATA_HOME/rpmx/state.db`).

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapter::{BackendError, CommandRequest, CommandRunner, HistoryRecord, run_checked};
use crate::events::format_unix_secs_rfc3339;

const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS packages (\
  scope TEXT NOT NULL,\
  source TEXT NOT NULL,\
  name TEXT NOT NULL,\
  version TEXT NOT NULL,\
  prefix TEXT NOT NULL,\
  sha256 TEXT,\
  uri TEXT,\
  installed_at INTEGER NOT NULL,\
  PRIMARY KEY (scope, source, name)\
);\
CREATE TABLE IF NOT EXISTS package_files (\
  scope TEXT NOT NULL,\
  source TEXT NOT NULL,\
  package_name TEXT NOT NULL,\
  path TEXT NOT NULL,\
  sha256 TEXT NOT NULL,\
  PRIMARY KEY (scope, source, package_name, path)\
);\
CREATE TABLE IF NOT EXISTS history (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  scope TEXT NOT NULL,\
  source TEXT NOT NULL,\
  ts INTEGER NOT NULL,\
  command TEXT NOT NULL,\
  summary TEXT\
);";

/// Target scope for split `SQLite` state storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateScope {
    #[default]
    User,
    System,
}

impl StateScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }
}

/// Resolved user and system `SQLite` database file paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatePaths {
    pub user_db: PathBuf,
    pub system_db: PathBuf,
}

/// Persisted package manifest row (used by tarball and local artifact providers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledTarball {
    pub scope: StateScope,
    pub source: String,
    pub name: String,
    pub version: String,
    pub prefix: String,
    pub sha256: Option<String>,
    pub uri: Option<String>,
    pub installed_at: u64,
}

/// Persisted installed file entry inside a package manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledFileEntry {
    pub path: String,
    pub sha256: String,
}

/// Resolves user and system state DB paths from process environment variables.
#[must_use]
pub fn resolve_state_paths() -> StatePaths {
    let user_override = env::var("RPMX_USER_STATE_DB").ok();
    let system_override = env::var("RPMX_SYSTEM_STATE_DB").ok();
    let xdg_data_home = env::var("XDG_DATA_HOME").ok();
    let home = env::var("HOME").ok();
    resolve_state_paths_with(
        user_override.as_deref(),
        system_override.as_deref(),
        xdg_data_home.as_deref(),
        home.as_deref(),
    )
}

/// Pure path resolver helper for split user/system `SQLite` state paths.
#[must_use]
pub fn resolve_state_paths_with(
    user_override: Option<&str>,
    system_override: Option<&str>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> StatePaths {
    let user_db = if let Some(custom) = user_override.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(custom)
    } else if let Some(xdg) = xdg_data_home.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(xdg).join("rpmx/state.db")
    } else if let Some(h) = home.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(h).join(".local/share/rpmx/state.db")
    } else {
        PathBuf::from("/tmp/rpmx-user-state.db")
    };

    let system_db = system_override
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| PathBuf::from("/var/lib/rpmx/state.db"), PathBuf::from);

    StatePaths { user_db, system_db }
}

/// `SQLite` CLI-backed split state store.
pub struct StateStore<'r> {
    paths: StatePaths,
    runner: &'r dyn CommandRunner,
}

impl<'r> StateStore<'r> {
    /// Creates a [`StateStore`] using paths resolved from the environment.
    #[must_use]
    pub fn from_env(runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths: resolve_state_paths(),
            runner,
        }
    }

    /// Creates a [`StateStore`] bound to explicit DB paths (ideal for deterministic tests).
    #[must_use]
    pub const fn with_paths(
        user_db: PathBuf,
        system_db: PathBuf,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        Self {
            paths: StatePaths { user_db, system_db },
            runner,
        }
    }

    #[must_use]
    pub fn db_path(&self, scope: StateScope) -> &Path {
        match scope {
            StateScope::User => &self.paths.user_db,
            StateScope::System => &self.paths.system_db,
        }
    }

    /// Records a tarball manifest and all installed files atomically into the scoped `SQLite` DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] if any field contains invalid bytes or `sqlite3` fails.
    pub fn record_tarball(
        &self,
        pkg: &InstalledTarball,
        files: &[InstalledFileEntry],
    ) -> Result<(), BackendError> {
        let mut sql = String::from("BEGIN IMMEDIATE;");
        sql.push_str(SCHEMA_SQL);

        let scope = sql_quote(pkg.scope.as_str())?;
        let source = sql_quote(&pkg.source)?;
        let name = sql_quote(&pkg.name)?;
        let version = sql_quote(&pkg.version)?;
        let prefix = sql_quote(&pkg.prefix)?;
        let sha256 = sql_opt(pkg.sha256.as_deref())?;
        let uri = sql_opt(pkg.uri.as_deref())?;

        let _ = write!(
            sql,
            "DELETE FROM package_files WHERE scope={scope} AND source={source} AND package_name={name};\
             INSERT OR REPLACE INTO packages (scope, source, name, version, prefix, sha256, uri, installed_at) \
             VALUES ({scope}, {source}, {name}, {version}, {prefix}, {sha256}, {uri}, {});",
            pkg.installed_at
        );

        for file in files {
            let path_q = sql_quote(&file.path)?;
            let fsha_q = sql_quote(&file.sha256)?;
            let _ = write!(
                sql,
                "INSERT INTO package_files (scope, source, package_name, path, sha256) \
                 VALUES ({scope}, {source}, {name}, {path_q}, {fsha_q});"
            );
        }

        sql.push_str("COMMIT;");
        self.exec_write(pkg.scope, &sql)
    }

    /// Removes a recorded tarball package and its file manifest from the scoped DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `sqlite3` failure.
    pub fn remove_tarball(&self, scope: StateScope, name: &str) -> Result<(), BackendError> {
        let path = self.db_path(scope);
        if !path.is_file() {
            return Ok(());
        }
        let scope_q = sql_quote(scope.as_str())?;
        let name_q = sql_quote(name)?;
        let sql = format!(
            "BEGIN IMMEDIATE;\
             DELETE FROM package_files WHERE scope={scope_q} AND source='tarball' AND package_name={name_q};\
             DELETE FROM packages WHERE scope={scope_q} AND source='tarball' AND name={name_q};\
             COMMIT;"
        );
        self.exec_write(scope, &sql)
    }

    /// Records a history event in the scope-appropriate DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `sqlite3` failure.
    pub fn record_history(
        &self,
        scope: StateScope,
        source: &str,
        ts: u64,
        command: &str,
        summary: Option<&str>,
    ) -> Result<(), BackendError> {
        let scope_q = sql_quote(scope.as_str())?;
        let source_q = sql_quote(source)?;
        let cmd_q = sql_quote(command)?;
        let sum_q = sql_opt(summary)?;
        let sql = format!(
            "BEGIN IMMEDIATE;{SCHEMA_SQL}\
             INSERT INTO history (scope, source, ts, command, summary) \
             VALUES ({scope_q}, {source_q}, {ts}, {cmd_q}, {sum_q});\
             COMMIT;"
        );
        self.exec_write(scope, &sql)
    }

    /// Lists recorded tarball packages for one scope, or across both user and system DBs (`None`).
    /// Read-only: missing DB files are skipped cleanly without creating directories or files.
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB cannot be queried.
    pub fn list_tarballs(
        &self,
        scope: Option<StateScope>,
    ) -> Result<Vec<InstalledTarball>, BackendError> {
        let scopes: &[StateScope] = match scope {
            Some(StateScope::User) => &[StateScope::User],
            Some(StateScope::System) => &[StateScope::System],
            None => &[StateScope::User, StateScope::System],
        };
        let mut out = Vec::new();
        for sc in scopes {
            out.extend(self.list_tarballs_in_scope(*sc)?);
        }
        Ok(out)
    }

    fn list_tarballs_in_scope(
        &self,
        scope: StateScope,
    ) -> Result<Vec<InstalledTarball>, BackendError> {
        let scope_q = sql_quote(scope.as_str())?;
        let sql = format!(
            "SELECT hex(CAST(source AS BLOB)), hex(CAST(name AS BLOB)), hex(CAST(version AS BLOB)), \
             hex(CAST(prefix AS BLOB)), \
             CASE WHEN sha256 IS NULL THEN '-' ELSE hex(CAST(sha256 AS BLOB)) END, \
             CASE WHEN uri IS NULL THEN '-' ELSE hex(CAST(uri AS BLOB)) END, \
             installed_at \
             FROM packages WHERE scope={scope_q} AND source='tarball' \
             ORDER BY installed_at DESC, name ASC;"
        );
        let stdout = self.exec_readonly(scope, &sql)?;
        let mut out = Vec::new();
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 7 {
                continue;
            }
            out.push(InstalledTarball {
                scope,
                source: decode_hex_utf8(cols[0])?,
                name: decode_hex_utf8(cols[1])?,
                version: decode_hex_utf8(cols[2])?,
                prefix: decode_hex_utf8(cols[3])?,
                sha256: decode_nullable_hex(cols[4])?,
                uri: decode_nullable_hex(cols[5])?,
                installed_at: cols[6].trim().parse::<u64>().unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Finds a recorded tarball and its installed file manifest in `scope`.
    /// Read-only: returns `Ok(None)` if the DB file does not exist or package is absent.
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB cannot be queried.
    pub fn find_tarball(
        &self,
        scope: StateScope,
        name: &str,
    ) -> Result<Option<(InstalledTarball, Vec<InstalledFileEntry>)>, BackendError> {
        let Some(pkg) = self
            .list_tarballs_in_scope(scope)?
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        else {
            return Ok(None);
        };

        let scope_q = sql_quote(scope.as_str())?;
        let name_q = sql_quote(&pkg.name)?;
        let sql = format!(
            "SELECT hex(CAST(path AS BLOB)), hex(CAST(sha256 AS BLOB)) \
             FROM package_files \
             WHERE scope={scope_q} AND source='tarball' AND package_name={name_q} \
             ORDER BY path ASC;"
        );
        let stdout = self.exec_readonly(scope, &sql)?;
        let mut files = Vec::new();
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let Some((path_hex, sha_hex)) = line.split_once('\t') else {
                continue;
            };
            files.push(InstalledFileEntry {
                path: decode_hex_utf8(path_hex)?,
                sha256: decode_hex_utf8(sha_hex)?,
            });
        }
        Ok(Some((pkg, files)))
    }

    /// Reads and merges user and system DB history read-only, newest first, without creating DBs.
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB fails to open or parse.
    pub fn read_merged_history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let mut raw_rows = Vec::new();
        for scope in [StateScope::User, StateScope::System] {
            raw_rows.extend(self.read_history_in_scope(scope)?);
        }
        raw_rows.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));
        Ok(raw_rows
            .into_iter()
            .map(|row| HistoryRecord {
                id: format!("{}-{}", row.source, row.id),
                timestamp: Some(format_unix_secs_rfc3339(row.ts)),
                command: row.command,
                summary: row.summary,
            })
            .collect())
    }

    /// Reads history entries scoped to a single source tag (e.g., `"appimage"` or `"tarball"`).
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB fails to open or parse.
    pub fn read_source_history(&self, source: &str) -> Result<Vec<HistoryRecord>, BackendError> {
        let mut raw_rows = Vec::new();
        for scope in [StateScope::User, StateScope::System] {
            raw_rows.extend(self.read_history_in_scope(scope)?);
        }
        raw_rows.retain(|row| row.source.eq_ignore_ascii_case(source));
        raw_rows.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));
        Ok(raw_rows
            .into_iter()
            .map(|row| HistoryRecord {
                id: row.id.to_string(),
                timestamp: Some(format_unix_secs_rfc3339(row.ts)),
                command: row.command,
                summary: row.summary,
            })
            .collect())
    }

    fn read_history_in_scope(&self, scope: StateScope) -> Result<Vec<RawHistoryRow>, BackendError> {
        let sql = "SELECT id, ts, hex(CAST(source AS BLOB)), hex(CAST(command AS BLOB)), \
             CASE WHEN summary IS NULL THEN '-' ELSE hex(CAST(summary AS BLOB)) END \
             FROM history ORDER BY ts DESC, id DESC;";
        let stdout = self.exec_readonly(scope, sql)?;
        let mut out = Vec::new();
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 5 {
                continue;
            }
            let id = cols[0].trim().parse::<u64>().unwrap_or(0);
            let ts = cols[1].trim().parse::<u64>().unwrap_or(0);
            let source = decode_hex_utf8(cols[2])?;
            let command = decode_hex_utf8(cols[3])?;
            let summary = decode_nullable_hex(cols[4])?;
            out.push(RawHistoryRow {
                ts,
                id,
                source,
                command,
                summary,
            });
        }
        Ok(out)
    }

    fn exec_readonly(&self, scope: StateScope, sql: &str) -> Result<String, BackendError> {
        let db = self.db_path(scope);
        if !db.is_file() {
            return Ok(String::new());
        }
        let args = vec![
            "-readonly".to_owned(),
            "-batch".to_owned(),
            "-noheader".to_owned(),
            "-separator".to_owned(),
            "\t".to_owned(),
            db.to_string_lossy().into_owned(),
            sql.to_owned(),
        ];
        match self.runner.run(&CommandRequest {
            program: "sqlite3".to_owned(),
            args,
            elevate: false,
        }) {
            Ok(out) if out.exit_code == 0 => Ok(out.stdout),
            Ok(out) if out.stderr.to_ascii_lowercase().contains("no such table") => {
                Ok(String::new())
            }
            Ok(out) => Err(BackendError::CommandFailed {
                program: "sqlite3".to_owned(),
                exit_code: out.exit_code,
                stderr: out.stderr.trim().to_owned(),
            }),
            Err(err) => Err(err),
        }
    }

    fn exec_write(&self, scope: StateScope, sql: &str) -> Result<(), BackendError> {
        let db = self.db_path(scope);
        if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| {
                BackendError::Io(format!(
                    "failed creating state directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        let args = vec![
            "-batch".to_owned(),
            "-noheader".to_owned(),
            db.to_string_lossy().into_owned(),
            sql.to_owned(),
        ];
        run_checked(self.runner, "sqlite3", &args, false).map(|_| ())
    }
}

struct RawHistoryRow {
    ts: u64,
    id: u64,
    source: String,
    command: String,
    summary: Option<String>,
}

fn sql_quote(raw: &str) -> Result<String, BackendError> {
    if raw.contains('\0') {
        return Err(BackendError::UnsupportedOp(
            "SQLite state field must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(format!("'{}'", raw.replace('\'', "''")))
}

fn sql_opt(raw: Option<&str>) -> Result<String, BackendError> {
    raw.map_or_else(|| Ok("NULL".to_owned()), sql_quote)
}

fn decode_nullable_hex(raw: &str) -> Result<Option<String>, BackendError> {
    let trimmed = raw.trim();
    if trimmed == "-" {
        Ok(None)
    } else {
        Ok(Some(decode_hex_utf8(trimmed)?))
    }
}

fn decode_hex_utf8(hex: &str) -> Result<String, BackendError> {
    let trimmed = hex.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() % 2 != 0 {
        return Err(BackendError::Io(format!(
            "invalid odd-length SQLite hex value: `{trimmed}`"
        )));
    }
    let mut bytes = Vec::with_capacity(trimmed.len() / 2);
    for pair in trimmed.as_bytes().chunks_exact(2) {
        let s = std::str::from_utf8(pair)
            .map_err(|_| BackendError::Io("invalid ASCII hex byte from sqlite3".to_owned()))?;
        let b = u8::from_str_radix(s, 16)
            .map_err(|e| BackendError::Io(format!("invalid hex byte `{s}`: {e}")))?;
        bytes.push(b);
    }
    String::from_utf8(bytes)
        .map_err(|e| BackendError::Io(format!("non-UTF-8 state field from sqlite3: {e}")))
}
