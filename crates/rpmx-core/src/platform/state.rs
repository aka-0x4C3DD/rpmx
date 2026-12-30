//! Split user and system `SQLite` state storage (`/var/lib/rpmx/state.db` and `$XDG_DATA_HOME/rpmx/state.db`).

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params};

use crate::adapter::{BackendError, HistoryRecord, is_effective_root};
use crate::events::format_unix_secs_rfc3339;

// Cross-process SQLite lock timeout; intra-process writers serialize via DB_WRITE_LOCKS first.
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);

const SCHEMA_VERSION: i64 = 1;

static DB_WRITE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

/// Canonicalizes the parent directory of `db` to form a stable in-process write-lock key.
fn normalize_lock_key(db: &Path) -> PathBuf {
    let parent = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let (Ok(canon_parent), Some(name)) = (fs::canonicalize(parent), db.file_name()) {
        canon_parent.join(name)
    } else {
        db.to_path_buf()
    }
}

/// Returns a per-database `Mutex` shared across threads in the current process.
fn acquire_in_process_write_lock(db: &Path) -> Arc<Mutex<()>> {
    let registry = DB_WRITE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = normalize_lock_key(db);
    let mut map = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    map.retain(|_, weak| weak.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    map.insert(key, Arc::downgrade(&lock));
    lock
}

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
);\
CREATE TABLE IF NOT EXISTS tx_journal (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  scope TEXT NOT NULL,\
  source TEXT NOT NULL,\
  op TEXT NOT NULL,\
  target TEXT NOT NULL,\
  previous_ref TEXT,\
  backup_dir TEXT,\
  metadata_json TEXT,\
  ts INTEGER NOT NULL,\
  rolled_back INTEGER NOT NULL DEFAULT 0\
);";

/// Target scope for split `SQLite` state storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateScope {
    #[default]
    User,
    System,
}

impl StateScope {
    /// Returns the lowercase string identifier (`"user"` or `"system"`) for this scope.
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

/// Resolves the invoking unprivileged user's `(username, home_dir)` from `/etc/passwd` when `PKEXEC_UID` is set.
#[must_use]
pub fn resolve_pkexec_user_identity() -> Option<(String, PathBuf)> {
    let uid = env::var("PKEXEC_UID").ok()?.trim().parse::<u32>().ok()?;
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    lookup_passwd_identity(&passwd, uid)
}

/// Resolves the invoking unprivileged user's home directory from `/etc/passwd` when `PKEXEC_UID` is set.
#[must_use]
pub fn resolve_pkexec_user_home() -> Option<PathBuf> {
    resolve_pkexec_user_identity().map(|(_, home)| home)
}

/// Parses an `/etc/passwd`-formatted string to find a non-root user's `(username, home_dir)`.
#[must_use]
pub fn lookup_passwd_identity(passwd_content: &str, uid: u32) -> Option<(String, PathBuf)> {
    if uid == 0 {
        return None;
    }
    passwd_content
        .lines()
        .find_map(|line| parse_passwd_entry(line, uid))
}

fn parse_passwd_entry(line: &str, uid: u32) -> Option<(String, PathBuf)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = trimmed.splitn(7, ':').collect();
    let [user, _, uid_raw, _, _, home, ..] = parts.as_slice() else {
        return None;
    };
    let user = user.trim();
    let home = home.trim();
    let ok = uid_raw.trim().parse::<u32>().ok() == Some(uid)
        && !user.is_empty()
        && home.starts_with('/');
    ok.then(|| (user.to_owned(), PathBuf::from(home)))
}

/// Parses an `/etc/passwd`-formatted string to find a non-root user's absolute home directory.
#[must_use]
pub fn lookup_passwd_home(passwd_content: &str, uid: u32) -> Option<PathBuf> {
    lookup_passwd_identity(passwd_content, uid).map(|(_, home)| home)
}

/// Resolves user and system state DB paths from process environment variables.
#[must_use]
pub fn resolve_state_paths() -> StatePaths {
    let user_override = env::var("RPMX_USER_STATE_DB").ok();
    let system_override = env::var("RPMX_SYSTEM_STATE_DB").ok();
    let xdg_data_home = env::var("XDG_DATA_HOME").ok();
    let pkexec_home = resolve_pkexec_user_home();
    let home = env::var("HOME").ok();
    let effective_home = if is_effective_root() {
        pkexec_home
            .as_deref()
            .and_then(|p| p.to_str())
            .map(str::to_owned)
            .or(home)
    } else {
        home
    };
    resolve_state_paths_with(
        user_override.as_deref(),
        system_override.as_deref(),
        xdg_data_home.as_deref(),
        effective_home.as_deref(),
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

/// Persisted rollbackable transaction journal entry in `SQLite`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub id: i64,
    pub scope: StateScope,
    pub source: String,
    pub op: String,
    pub target: String,
    pub previous_ref: Option<String>,
    pub backup_dir: Option<String>,
    pub metadata_json: Option<String>,
    pub ts: u64,
    pub rolled_back: bool,
}

/// Borrowed input payload for recording a new `tx_journal` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJournalEntry<'a> {
    pub source: &'a str,
    pub op: &'a str,
    pub target: &'a str,
    pub previous_ref: Option<&'a str>,
    pub backup_dir: Option<&'a str>,
    pub metadata_json: Option<&'a str>,
    pub ts: u64,
}

/// Embedded `SQLite` (`rusqlite`) split state store.
#[derive(Debug, Clone)]
pub struct StateStore {
    paths: StatePaths,
}

impl StateStore {
    /// Creates a [`StateStore`] using paths resolved from the environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            paths: resolve_state_paths(),
        }
    }

    /// Creates a [`StateStore`] bound to explicit DB paths (ideal for deterministic tests).
    #[must_use]
    pub const fn with_paths(user_db: PathBuf, system_db: PathBuf) -> Self {
        Self {
            paths: StatePaths { user_db, system_db },
        }
    }

    /// Returns the resolved `SQLite` database file path for `scope`.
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
    /// Returns [`BackendError`] if any field contains invalid bytes or `SQLite` fails.
    pub fn record_tarball(
        &self,
        pkg: &InstalledTarball,
        files: &[InstalledFileEntry],
    ) -> Result<(), BackendError> {
        check_no_nul(&pkg.source)?;
        check_no_nul(&pkg.name)?;
        check_no_nul(&pkg.version)?;
        check_no_nul(&pkg.prefix)?;
        if let Some(sha) = pkg.sha256.as_deref() {
            check_no_nul(sha)?;
        }
        if let Some(uri) = pkg.uri.as_deref() {
            check_no_nul(uri)?;
        }
        for file in files {
            check_no_nul(&file.path)?;
            check_no_nul(&file.sha256)?;
        }
        let installed_at = to_sqlite_i64(pkg.installed_at)?;

        self.with_write_tx(pkg.scope, |tx, db_path| {
            tx.execute(
                "DELETE FROM package_files WHERE scope = ?1 AND source = ?2 AND package_name = ?3",
                params![pkg.scope.as_str(), pkg.source, pkg.name],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;

            tx.execute(
                "INSERT OR REPLACE INTO packages \
                 (scope, source, name, version, prefix, sha256, uri, installed_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    pkg.scope.as_str(),
                    pkg.source,
                    pkg.name,
                    pkg.version,
                    pkg.prefix,
                    pkg.sha256,
                    pkg.uri,
                    installed_at,
                ],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;

            let mut stmt = tx
                .prepare(
                    "INSERT INTO package_files (scope, source, package_name, path, sha256) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| map_sqlite_err(db_path, &e))?;
            for file in files {
                stmt.execute(params![
                    pkg.scope.as_str(),
                    pkg.source,
                    pkg.name,
                    file.path,
                    file.sha256,
                ])
                .map_err(|e| map_sqlite_err(db_path, &e))?;
            }
            Ok(())
        })
    }

    /// Removes a recorded tarball package and its file manifest from the scoped DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` failure.
    pub fn remove_tarball(&self, scope: StateScope, name: &str) -> Result<(), BackendError> {
        self.remove_manifest_for_source(scope, "tarball", name)
    }

    /// Removes a recorded source package manifest and its files from the scoped DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` failure.
    pub fn remove_manifest_for_source(
        &self,
        scope: StateScope,
        source: &str,
        name: &str,
    ) -> Result<(), BackendError> {
        check_no_nul(source)?;
        check_no_nul(name)?;
        if !self.db_path(scope).is_file() {
            return Ok(());
        }
        self.with_write_tx(scope, |tx, db_path| {
            tx.execute(
                "DELETE FROM package_files WHERE scope = ?1 AND source = ?2 AND package_name = ?3",
                params![scope.as_str(), source, name],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            tx.execute(
                "DELETE FROM packages WHERE scope = ?1 AND source = ?2 AND name = ?3",
                params![scope.as_str(), source, name],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            Ok(())
        })
    }

    /// Records a history event in the scope-appropriate DB.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` failure.
    pub fn record_history(
        &self,
        scope: StateScope,
        source: &str,
        ts: u64,
        command: &str,
        summary: Option<&str>,
    ) -> Result<(), BackendError> {
        check_no_nul(source)?;
        check_no_nul(command)?;
        if let Some(sum) = summary {
            check_no_nul(sum)?;
        }
        let ts_i64 = to_sqlite_i64(ts)?;

        self.with_write_tx(scope, |tx, db_path| {
            tx.execute(
                "INSERT INTO history (scope, source, ts, command, summary) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![scope.as_str(), source, ts_i64, command, summary],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            Ok(())
        })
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
        self.list_manifests_for_source(scope, "tarball")
    }

    /// Lists recorded manifests for `source` across the requested scope(s).
    /// Read-only: missing DB files are skipped cleanly without creating directories or files.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` query failure.
    pub fn list_manifests_for_source(
        &self,
        scope: Option<StateScope>,
        source: &str,
    ) -> Result<Vec<InstalledTarball>, BackendError> {
        check_no_nul(source)?;
        let scopes: &[StateScope] = match scope {
            Some(StateScope::User) => &[StateScope::User],
            Some(StateScope::System) => &[StateScope::System],
            None => &[StateScope::User, StateScope::System],
        };
        let mut out = Vec::new();
        for sc in scopes {
            out.extend(self.list_manifests_in_scope(*sc, source)?);
        }
        Ok(out)
    }

    /// Executes a read-only `SQLite` query for `scope`, returning `Ok(Vec::new())` when absent.
    fn query_readonly_rows<T, P, F>(
        &self,
        scope: StateScope,
        sql: &str,
        query_params: P,
        map_row: F,
    ) -> Result<Vec<T>, BackendError>
    where
        P: rusqlite::Params,
        F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        let Some((conn, db_path)) = self.open_readonly(scope)? else {
            return Ok(Vec::new());
        };
        let mut stmt = match conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) if is_missing_table(&err) => return Ok(Vec::new()),
            Err(err) => return Err(map_sqlite_err(db_path, &err)),
        };
        stmt.query_map(query_params, map_row)
            .and_then(Iterator::collect::<rusqlite::Result<Vec<T>>>)
            .map_err(|e| map_sqlite_err(db_path, &e))
    }

    /// Queries all recorded package manifest rows for `source` within a single `scope`.
    fn list_manifests_in_scope(
        &self,
        scope: StateScope,
        source: &str,
    ) -> Result<Vec<InstalledTarball>, BackendError> {
        self.query_readonly_rows(
            scope,
            "SELECT source, name, version, prefix, sha256, uri, installed_at \
             FROM packages WHERE scope = ?1 AND source = ?2 \
             ORDER BY installed_at DESC, name ASC",
            params![scope.as_str(), source],
            |row| {
                Ok(InstalledTarball {
                    scope,
                    source: row.get(0)?,
                    name: row.get(1)?,
                    version: row.get(2)?,
                    prefix: row.get(3)?,
                    sha256: row.get(4)?,
                    uri: row.get(5)?,
                    installed_at: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                })
            },
        )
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
        self.find_manifest_for_source(scope, "tarball", name)
    }

    /// Finds a recorded manifest for `source` and its installed file entries in `scope`.
    /// Read-only: returns `Ok(None)` if the DB file does not exist or package is absent.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` query failure.
    pub fn find_manifest_for_source(
        &self,
        scope: StateScope,
        source: &str,
        name: &str,
    ) -> Result<Option<(InstalledTarball, Vec<InstalledFileEntry>)>, BackendError> {
        check_no_nul(source)?;
        check_no_nul(name)?;
        let Some(pkg) = self
            .list_manifests_in_scope(scope, source)?
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        else {
            return Ok(None);
        };
        let files = self.query_readonly_rows(
            scope,
            "SELECT path, sha256 FROM package_files \
             WHERE scope = ?1 AND source = ?2 AND package_name = ?3 \
             ORDER BY path ASC",
            params![scope.as_str(), source, pkg.name],
            |row| {
                Ok(InstalledFileEntry {
                    path: row.get(0)?,
                    sha256: row.get(1)?,
                })
            },
        )?;
        Ok(Some((pkg, files)))
    }

    /// Lists all recorded file paths for `source` in a single `scope` using one query.
    /// Read-only: returns `Ok(Vec::new())` if the DB file or table does not exist.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid input or `SQLite` query failure.
    pub fn list_manifest_files_for_source(
        &self,
        scope: StateScope,
        source: &str,
    ) -> Result<Vec<String>, BackendError> {
        check_no_nul(source)?;
        self.query_readonly_rows(
            scope,
            "SELECT path FROM package_files WHERE scope = ?1 AND source = ?2 ORDER BY path ASC",
            params![scope.as_str(), source],
            |row| row.get(0),
        )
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
                source: Some(row.source),
                rollback_id: None,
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
                source: Some(row.source),
                rollback_id: None,
            })
            .collect())
    }

    /// Reads raw history rows from the `SQLite` database for a single `scope`.
    fn read_history_in_scope(&self, scope: StateScope) -> Result<Vec<RawHistoryRow>, BackendError> {
        self.query_readonly_rows(
            scope,
            "SELECT id, ts, source, command, summary FROM history ORDER BY ts DESC, id DESC",
            [],
            |row| {
                Ok(RawHistoryRow {
                    id: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    ts: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    source: row.get(2)?,
                    command: row.get(3)?,
                    summary: row.get(4)?,
                })
            },
        )
    }

    /// Opens the scoped `SQLite` database read-only, returning `Ok(None)` when absent.
    fn open_readonly(
        &self,
        scope: StateScope,
    ) -> Result<Option<(Connection, &Path)>, BackendError> {
        let db = self.db_path(scope);
        // An unreadable database cannot establish that a file is unowned.
        let meta = match fs::symlink_metadata(db) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(BackendError::Io(format!(
                    "failed inspecting SQLite database `{}`: {e}",
                    db.display()
                )));
            }
        };
        ensure_safe_db_path(db)?;
        if !meta.is_file() {
            return Err(BackendError::Io(format!(
                "SQLite database `{}` must be a regular file",
                db.display()
            )));
        }
        // Default DELETE journal mode avoids requiring write permission for -shm/-wal in /var/lib/rpmx.
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| map_sqlite_err(db, &e))?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| map_sqlite_err(db, &e))?;
        Ok(Some((conn, db)))
    }

    /// Opens the scoped `SQLite` database read-write, ensures schema version, and runs `f` in a transaction.
    fn with_write_tx<T, F>(&self, scope: StateScope, f: F) -> Result<T, BackendError>
    where
        F: FnOnce(&Transaction<'_>, &Path) -> Result<T, BackendError>,
    {
        if scope == StateScope::User && is_effective_root() && env::var_os("PKEXEC_UID").is_some() {
            return Err(BackendError::UnsupportedOp(
                "refusing to write user state database as root under pkexec".to_owned(),
            ));
        }
        let db = self.db_path(scope);
        if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_dir_all_for_scope(parent, scope).map_err(|e| {
                BackendError::Io(format!(
                    "failed creating state directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        ensure_safe_db_path(db)?;
        let path_lock = acquire_in_process_write_lock(db);
        let _write_guard = path_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let db_existed = db.exists();
        let mut conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| map_sqlite_err(db, &e))?;
        // System state DB must remain world-readable (`0o644`) for unprivileged read-only queries.
        #[cfg(unix)]
        if scope == StateScope::System && !db_existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(db, fs::Permissions::from_mode(0o644)); // NOSONAR: FHS DB
        }
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| map_sqlite_err(db, &e))?;

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| map_sqlite_err(db, &e))?;
        let user_version: i64 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|e| map_sqlite_err(db, &e))?;
        if user_version < SCHEMA_VERSION {
            tx.execute_batch(&format!(
                "{SCHEMA_SQL}\nPRAGMA user_version = {SCHEMA_VERSION};"
            ))
            .map_err(|e| map_sqlite_err(db, &e))?;
        }
        let out = f(&tx, db)?;
        tx.commit().map_err(|e| map_sqlite_err(db, &e))?;
        drop(conn);
        Ok(out)
    }
}

/// Creates `dir` and missing parents, setting `0o755` permissions for newly created system directories.
pub(crate) fn create_dir_all_for_scope(dir: &Path, scope: StateScope) -> Result<(), BackendError> {
    #[cfg(unix)]
    let missing_ancestors: Vec<PathBuf> = if scope == StateScope::System {
        let mut v = Vec::new();
        let mut cur = Some(dir);
        while let Some(p) = cur.filter(|p| !p.as_os_str().is_empty() && !p.exists()) {
            v.push(p.to_path_buf());
            cur = p.parent();
        }
        v
    } else {
        Vec::new()
    };
    fs::create_dir_all(dir)
        .map_err(|e| BackendError::Io(format!("failed creating {}: {e}", dir.display())))?;
    // Newly created system directories must be traversable (`0o755`) by unprivileged readers under umask 0077.
    #[cfg(unix)]
    if scope == StateScope::System {
        use std::os::unix::fs::PermissionsExt;
        for created in missing_ancestors.iter().rev() {
            let _ = fs::set_permissions(created, fs::Permissions::from_mode(0o755)); // NOSONAR
        }
    }
    Ok(())
}

struct RawHistoryRow {
    ts: u64,
    id: u64,
    source: String,
    command: String,
    summary: Option<String>,
}

/// Rejects symlinked `SQLite` database paths and unexpected `-wal` or `-shm` sibling files.
fn ensure_safe_db_path(db: &Path) -> Result<(), BackendError> {
    if let Ok(meta) = fs::symlink_metadata(db)
        && meta.file_type().is_symlink()
    {
        return Err(BackendError::Io(format!(
            "refusing to open symlinked SQLite database `{}`",
            db.display()
        )));
    }
    for suffix in ["-wal", "-shm"] {
        let mut sibling: OsString = db.as_os_str().to_os_string();
        sibling.push(suffix);
        if fs::symlink_metadata(Path::new(&sibling)).is_ok() {
            return Err(BackendError::Io(format!(
                "refusing to open SQLite database `{}` with unexpected `{suffix}` sibling file",
                db.display()
            )));
        }
    }
    Ok(())
}

impl StateStore {
    /// Returns the scope-isolated backup root directory for a source (`backups/<scope>/<source>`).
    #[must_use]
    pub fn backup_root(&self, scope: StateScope, source: &str) -> PathBuf {
        let base = self
            .db_path(scope)
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"));
        base.join("backups")
            .join(scope.as_str())
            .join(safe_source_segment(source))
    }

    /// Returns the backup directory path for a specific journal row inside `scope`.
    #[must_use]
    pub fn backup_dir_for(&self, scope: StateScope, source: &str, id: i64) -> PathBuf {
        self.backup_root(scope, source).join(id.to_string())
    }

    /// Derive the path from the transaction identity. Never use a journal string
    /// as the authority for which directory to create, restore or delete.
    pub(crate) fn checked_backup_dir(
        &self,
        scope: StateScope,
        source: &str,
        id: i64,
        recorded: Option<&Path>,
    ) -> Result<PathBuf, BackendError> {
        let dir = self.backup_dir_for(scope, source, id);
        if recorded.is_some_and(|path| path != dir) {
            return Err(BackendError::UnsupportedOp(format!(
                "backup directory does not match {source} transaction {id}"
            )));
        }
        // Check each component below the database directory, including the
        // source and scope. New backups may need to create missing directories.
        let base = self.db_path(scope).parent();
        for part in dir.ancestors().take_while(|part| Some(*part) != base) {
            match fs::symlink_metadata(part) {
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(BackendError::UnsupportedOp(format!(
                        "refusing symlink or non-directory backup path `{}`",
                        part.display()
                    )));
                }
                Err(e) => {
                    return Err(BackendError::Io(format!(
                        "failed inspecting backup path `{}`: {e}",
                        part.display()
                    )));
                }
            }
        }
        Ok(dir)
    }

    /// Records a rollbackable transaction entry into the scoped `tx_journal` table and returns its row ID.
    ///
    /// # Errors
    /// Returns [`BackendError`] if any field contains invalid bytes or `SQLite` fails.
    pub fn record_journal(
        &self,
        scope: StateScope,
        entry: &NewJournalEntry<'_>,
    ) -> Result<i64, BackendError> {
        check_no_nul(entry.source)?;
        check_no_nul(entry.op)?;
        check_no_nul(entry.target)?;
        if let Some(prev) = entry.previous_ref {
            check_no_nul(prev)?;
        }
        if let Some(backup) = entry.backup_dir {
            check_no_nul(backup)?;
        }
        if let Some(meta) = entry.metadata_json {
            check_no_nul(meta)?;
        }
        let ts = to_sqlite_i64(entry.ts)?;

        self.with_write_tx(scope, |tx, db_path| {
            tx.execute(
                "INSERT INTO tx_journal (scope, source, op, target, previous_ref, backup_dir, metadata_json, ts, rolled_back) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
                params![
                    scope.as_str(),
                    entry.source,
                    entry.op,
                    entry.target,
                    entry.previous_ref,
                    entry.backup_dir,
                    entry.metadata_json,
                    ts
                ],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            Ok(tx.last_insert_rowid())
        })
    }

    /// Updates `backup_dir` and `metadata_json` on an existing `tx_journal` row.
    ///
    /// # Errors
    /// Returns [`BackendError`] if any field contains NUL bytes or `SQLite` fails.
    pub fn update_journal_backup(
        &self,
        scope: StateScope,
        id: i64,
        backup_dir: Option<&str>,
        metadata_json: Option<&str>,
    ) -> Result<(), BackendError> {
        if let Some(dir) = backup_dir {
            check_no_nul(dir)?;
        }
        if let Some(meta) = metadata_json {
            check_no_nul(meta)?;
        }
        self.with_write_tx(scope, |tx, db_path| {
            tx.execute(
                "UPDATE tx_journal SET backup_dir = ?1, metadata_json = ?2 WHERE scope = ?3 AND id = ?4",
                params![backup_dir, metadata_json, scope.as_str(), id],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            Ok(())
        })
    }

    /// Lists journal entries from one or both state DBs, newest first, optionally filtered by `source`.
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB fails to open or parse.
    pub fn list_journal(
        &self,
        scope: Option<StateScope>,
        source: Option<&str>,
    ) -> Result<Vec<JournalEntry>, BackendError> {
        let scopes: &[StateScope] = match scope {
            Some(StateScope::User) => &[StateScope::User],
            Some(StateScope::System) => &[StateScope::System],
            None => &[StateScope::User, StateScope::System],
        };
        let mut entries = Vec::new();
        for sc in scopes {
            entries.extend(self.list_journal_in_scope(*sc, source)?);
        }
        entries.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));
        Ok(entries)
    }

    /// Queries `tx_journal` entries in a single `scope`, optionally filtered by `source`.
    fn list_journal_in_scope(
        &self,
        scope: StateScope,
        source: Option<&str>,
    ) -> Result<Vec<JournalEntry>, BackendError> {
        self.query_readonly_rows(
            scope,
            "SELECT id, source, op, target, previous_ref, backup_dir, metadata_json, ts, rolled_back \
             FROM tx_journal WHERE scope = ?1 AND (?2 IS NULL OR lower(source) = lower(?2)) \
             ORDER BY ts DESC, id DESC",
            params![scope.as_str(), source],
            |row| row_to_journal_entry(scope, row),
        )
    }

    /// Finds an active (not rolled back) journal entry for `source` by `id` or latest when `id` is `None`.
    ///
    /// # Errors
    /// Returns [`BackendError`] if an existing DB fails to open or parse.
    pub fn find_journal(
        &self,
        scope: StateScope,
        source: &str,
        id: Option<i64>,
    ) -> Result<Option<JournalEntry>, BackendError> {
        let Some((conn, db_path)) = self.open_readonly(scope)? else {
            return Ok(None);
        };
        let sql = "SELECT id, source, op, target, previous_ref, backup_dir, metadata_json, ts, rolled_back \
             FROM tx_journal WHERE scope = ?1 AND lower(source) = lower(?2) AND (?3 IS NULL OR id = ?3) AND rolled_back = 0 \
             ORDER BY id DESC LIMIT 1";
        let mut stmt = match conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) if is_missing_table(&err) => return Ok(None),
            Err(err) => return Err(map_sqlite_err(db_path, &err)),
        };
        let rows = stmt
            .query_map(params![scope.as_str(), source, id], |row| {
                row_to_journal_entry(scope, row)
            })
            .map_err(|e| map_sqlite_err(db_path, &e))?;

        rows.into_iter()
            .next()
            .transpose()
            .map_err(|e| map_sqlite_err(db_path, &e))
    }

    /// Marks a journal entry as rolled back so subsequent auto-rollbacks pick the prior entry.
    ///
    /// # Errors
    /// Returns [`BackendError`] if the write fails.
    pub fn mark_journal_rolled_back(&self, scope: StateScope, id: i64) -> Result<(), BackendError> {
        self.with_write_tx(scope, |tx, db_path| {
            tx.execute(
                "UPDATE tx_journal SET rolled_back = 1 WHERE scope = ?1 AND id = ?2",
                params![scope.as_str(), id],
            )
            .map_err(|e| map_sqlite_err(db_path, &e))?;
            Ok(())
        })
    }

    /// Prunes older backup directories for `source` in `scope`, retaining up to `max_backups` active entries.
    ///
    /// # Errors
    /// Returns [`BackendError`] if DB queries or safe directory deletion fail.
    pub fn prune_backup_dirs(
        &self,
        scope: StateScope,
        source: &str,
        max_backups: usize,
    ) -> Result<usize, BackendError> {
        if self.open_readonly(scope)?.is_none() {
            return Ok(0);
        }
        let to_prune = self.collect_prunable_backups(scope, source, max_backups)?;
        remove_pruned_backup_dirs(&to_prune)
    }

    fn collect_prunable_backups(
        &self,
        scope: StateScope,
        source: &str,
        max_backups: usize,
    ) -> Result<Vec<(i64, PathBuf)>, BackendError> {
        self.with_write_tx(scope, |tx, db_path| {
            let mut stmt = tx
                .prepare(
                    "SELECT id, backup_dir, rolled_back FROM tx_journal \
                     WHERE scope = ?1 AND lower(source) = lower(?2) AND backup_dir IS NOT NULL \
                     ORDER BY id DESC",
                )
                .map_err(|e| map_sqlite_err(db_path, &e))?;
            let rows = stmt
                .query_map(params![scope.as_str(), source], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)? != 0,
                    ))
                })
                .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
                .map_err(|e| map_sqlite_err(db_path, &e))?;
            let prune = self.select_backup_dirs_to_prune(scope, source, max_backups, &rows)?;
            clear_pruned_backup_columns(tx, scope, &prune, db_path)?;
            Ok(prune)
        })
    }

    fn select_backup_dirs_to_prune(
        &self,
        scope: StateScope,
        source: &str,
        max_backups: usize,
        rows: &[(i64, String, bool)],
    ) -> Result<Vec<(i64, PathBuf)>, BackendError> {
        let mut kept_active = 0usize;
        let mut prune = Vec::new();
        for &(id, ref dir, rolled_back) in rows {
            if !rolled_back && kept_active < max_backups {
                kept_active += 1;
            } else {
                let checked = self.checked_backup_dir(scope, source, id, Some(Path::new(dir)))?;
                prune.push((id, checked));
            }
        }
        Ok(prune)
    }

    /// Projects `tx_journal` entries into additive [`HistoryRecord`] items carrying `source` and `rollback_id`.
    ///
    /// # Errors
    /// Returns [`BackendError`] if reading the journal fails.
    pub fn history_from_journal(
        &self,
        scope: Option<StateScope>,
        source: Option<&str>,
    ) -> Result<Vec<HistoryRecord>, BackendError> {
        let entries = self.list_journal(scope, source)?;
        Ok(entries
            .into_iter()
            .map(|entry| {
                let has_rollback = !entry.rolled_back
                    && (entry.previous_ref.is_some() || entry.backup_dir.is_some());
                HistoryRecord {
                    id: entry.id.to_string(),
                    timestamp: Some(format_unix_secs_rfc3339(entry.ts)),
                    command: format!("{} {}", entry.op, entry.target),
                    summary: entry
                        .previous_ref
                        .as_ref()
                        .map(|prev| format!("previous: {prev}")),
                    source: Some(entry.source),
                    rollback_id: has_rollback.then(|| entry.id.to_string()),
                }
            })
            .collect())
    }
}

fn clear_pruned_backup_columns(
    tx: &rusqlite::Transaction<'_>,
    scope: StateScope,
    prune: &[(i64, PathBuf)],
    db_path: &Path,
) -> Result<(), BackendError> {
    for (id, _) in prune {
        tx.execute(
            "UPDATE tx_journal SET backup_dir = NULL WHERE scope = ?1 AND id = ?2",
            params![scope.as_str(), id],
        )
        .map_err(|e| map_sqlite_err(db_path, &e))?;
    }
    Ok(())
}

fn remove_pruned_backup_dirs(to_prune: &[(i64, PathBuf)]) -> Result<usize, BackendError> {
    let mut pruned = 0usize;
    for (_, dir_path) in to_prune {
        match fs::remove_dir_all(dir_path) {
            Ok(()) => pruned += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BackendError::Io(format!(
                    "failed to prune backup dir {}: {e}",
                    dir_path.display()
                )));
            }
        }
    }
    Ok(pruned)
}

/// Maps a `rusqlite` `tx_journal` query row into a [`JournalEntry`].
fn row_to_journal_entry(
    scope: StateScope,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<JournalEntry> {
    Ok(JournalEntry {
        id: row.get(0)?,
        scope,
        source: row.get(1)?,
        op: row.get(2)?,
        target: row.get(3)?,
        previous_ref: row.get(4)?,
        backup_dir: row.get(5)?,
        metadata_json: row.get(6)?,
        ts: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        rolled_back: row.get::<_, i64>(8)? != 0,
    })
}

/// Sanitizes `source` into an `ASCII` identifier safe for backup directory path segments.
fn safe_source_segment(source: &str) -> String {
    let sanitized: String = source
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unknown".to_owned()
    } else {
        sanitized
    }
}

/// Rejects strings containing embedded `NUL` bytes before writing to `SQLite`.
fn check_no_nul(raw: &str) -> Result<(), BackendError> {
    if raw.contains('\0') {
        return Err(BackendError::UnsupportedOp(
            "SQLite state field must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(())
}

/// Converts an unsigned 64-bit timestamp into a signed `SQLite` `i64` integer.
fn to_sqlite_i64(val: u64) -> Result<i64, BackendError> {
    i64::try_from(val).map_err(|_| {
        BackendError::UnsupportedOp(
            "SQLite timestamp exceeds signed 64-bit integer range".to_owned(),
        )
    })
}

/// Returns `true` when `err` indicates a missing `SQLite` table on an older or empty DB.
fn is_missing_table(err: &rusqlite::Error) -> bool {
    err.to_string()
        .to_ascii_lowercase()
        .contains("no such table")
}

/// Converts a `rusqlite` error into a contextual [`BackendError::Io`] message.
fn map_sqlite_err(path: &Path, err: &rusqlite::Error) -> BackendError {
    match err {
        rusqlite::Error::SqliteFailure(ffi, msg) => match ffi.code {
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt => BackendError::Io(format!(
                "corrupt state database {}: {}",
                path.display(),
                msg.as_deref().unwrap_or("invalid SQLite file")
            )),
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => BackendError::Io(format!(
                "state database {} is busy/locked: {}",
                path.display(),
                msg.as_deref().unwrap_or("lock timed out")
            )),
            _ => BackendError::Io(format!("SQLite error on {}: {err}", path.display())),
        },
        _ => BackendError::Io(format!("SQLite error on {}: {err}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("state-ut-{label}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir scratch");
        dir
    }

    #[test]
    fn sqlite_helpers_validate_inputs_and_passwd() {
        assert_eq!(safe_source_segment(""), "unknown");
        assert_eq!(safe_source_segment("a/b:c_1-2"), "a_b_c_1-2");
        assert!(check_no_nul("clean").is_ok());
        assert!(matches!(
            check_no_nul("bad\0id"),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert_eq!(to_sqlite_i64(i64::MAX as u64).ok(), Some(i64::MAX));
        assert!(matches!(
            to_sqlite_i64(u64::MAX),
            Err(BackendError::UnsupportedOp(_))
        ));

        let non_existent = Path::new("/nonexistent-rpmx-parent-dir/state.db");
        assert_eq!(normalize_lock_key(non_existent), non_existent);
        assert_eq!(
            lookup_passwd_identity("root:x:0:0:root:/root:/bin/sh\n", 0),
            None
        );
        assert_eq!(
            lookup_passwd_identity(
                "# comment\n# alice:x:1000:1000:Alice:/home/alice:/bin/bash\n\nbadline\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\n",
                1000
            ),
            Some(("alice".to_owned(), PathBuf::from("/home/alice")))
        );
        assert_eq!(
            lookup_passwd_identity("# alice:x:1000:1000:Alice:/home/alice:/bin/bash\n", 1000),
            None
        );
    }

    #[test]
    fn sqlite_error_mapper_covers_sqlite_failure_codes() {
        let fake_db = Path::new("/tmp/fake-state.db");
        let ffi_err = |code: ErrorCode, msg: Option<&str>| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code,
                    extended_code: std::num::NonZero::new(1).expect("non-zero"),
                },
                msg.map(str::to_owned),
            )
        };
        let assert_io_contains = |err: BackendError, needle: &str| match err {
            BackendError::Io(msg) => {
                assert!(msg.contains(needle), "expected `{needle}` inside `{msg}`");
            }
            other => panic!("expected BackendError::Io, got {other:?}"),
        };
        assert_io_contains(
            map_sqlite_err(fake_db, &ffi_err(ErrorCode::NotADatabase, Some("bad"))),
            "corrupt state database",
        );
        assert_io_contains(
            map_sqlite_err(fake_db, &ffi_err(ErrorCode::DatabaseCorrupt, None)),
            "invalid SQLite file",
        );
        assert_io_contains(
            map_sqlite_err(fake_db, &ffi_err(ErrorCode::DatabaseBusy, None)),
            "busy/locked",
        );
        assert_io_contains(
            map_sqlite_err(fake_db, &ffi_err(ErrorCode::DatabaseLocked, Some("held"))),
            "held",
        );
        assert_io_contains(
            map_sqlite_err(fake_db, &ffi_err(ErrorCode::ConstraintViolation, None)),
            "SQLite error on",
        );
        assert_io_contains(
            map_sqlite_err(fake_db, &rusqlite::Error::InvalidQuery),
            "SQLite error on",
        );
        assert!(is_missing_table(&ffi_err(
            ErrorCode::Unknown,
            Some("no such table: history")
        )));
    }

    #[test]
    fn state_store_handles_missing_and_corrupt_db_paths() {
        let base = scratch_dir("errors");
        let user_db = base.join("user.db");
        let store = StateStore::with_paths(user_db.clone(), base.join("sys.db"));

        assert_eq!(
            store
                .prune_backup_dirs(StateScope::User, "tarball", 1)
                .unwrap(),
            0
        );
        assert!(
            store
                .remove_manifest_for_source(StateScope::User, "tarball", "demo")
                .is_ok()
        );
        assert_eq!(
            store.list_tarballs(Some(StateScope::User)).unwrap(),
            Vec::new()
        );
        assert!(matches!(
            store.record_history(StateScope::User, "tar\0", 1, "cmd", None),
            Err(BackendError::UnsupportedOp(_))
        ));

        fs::create_dir_all(&user_db).expect("create dir db");
        assert!(matches!(
            store.list_tarballs(Some(StateScope::User)),
            Err(BackendError::Io(msg)) if msg.contains("regular file")
        ));
        fs::remove_dir_all(&user_db).expect("remove dir db");

        fs::write(&user_db, b"not-a-sqlite-database").expect("write corrupt db");
        assert!(matches!(
            store.list_tarballs(Some(StateScope::User)),
            Err(BackendError::Io(msg)) if msg.contains("corrupt")
        ));
        let _ = fs::remove_dir_all(&base);
    }

    fn seed_backup_journal_dir(
        store: &StateStore,
        op_ts: u64,
        meta: Option<&str>,
        create_dir: bool,
    ) -> PathBuf {
        let id = store
            .record_journal(
                StateScope::User,
                &NewJournalEntry {
                    source: "tarball",
                    op: "install",
                    target: "demo",
                    previous_ref: Some("v1"),
                    backup_dir: None,
                    metadata_json: meta,
                    ts: op_ts,
                },
            )
            .expect("seed journal");
        let dir = store.backup_dir_for(StateScope::User, "tarball", id);
        if create_dir {
            fs::create_dir_all(&dir).expect("mkdir backup");
        }
        store
            .update_journal_backup(StateScope::User, id, Some(&dir.to_string_lossy()), meta)
            .expect("set backup");
        if meta.is_none() {
            store
                .mark_journal_rolled_back(StateScope::User, id)
                .expect("mark rolled back");
        }
        dir
    }

    #[test]
    fn state_store_prune_backup_dirs_deletes_active_and_skips_missing() {
        let base = scratch_dir("prune");
        let store = StateStore::with_paths(base.join("user.db"), base.join("sys.db"));
        let b1 = seed_backup_journal_dir(&store, 10, Some("{\"v\":1}"), true);
        let _b2 = seed_backup_journal_dir(&store, 20, None, false);
        assert_eq!(
            store
                .prune_backup_dirs(StateScope::User, "tarball", 0)
                .unwrap(),
            1
        );
        assert!(!b1.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn state_store_prune_backup_dirs_clears_columns_and_rejects_non_dir() {
        let base = scratch_dir("prune-col");
        let store = StateStore::with_paths(base.join("user.db"), base.join("sys.db"));
        let b1 = seed_backup_journal_dir(&store, 10, Some("{\"v\":1}"), true);
        let b2 = seed_backup_journal_dir(&store, 20, Some("{\"v\":1}"), true);
        assert_eq!(
            store
                .prune_backup_dirs(StateScope::User, "tarball", 1)
                .unwrap(),
            1
        );
        assert!(!b1.exists() && b2.exists());
        let rows = store
            .list_journal(Some(StateScope::User), Some("tarball"))
            .unwrap();
        assert!(
            rows.iter()
                .find(|r| r.ts == 10)
                .unwrap()
                .backup_dir
                .is_none()
        );
        assert!(
            rows.iter()
                .find(|r| r.ts == 20)
                .unwrap()
                .backup_dir
                .is_some()
        );

        let bad_path = seed_backup_journal_dir(&store, 5, Some("{\"v\":1}"), true);
        fs::write(bad_path.join("locked"), b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(matches!(
                store.prune_backup_dirs(StateScope::User, "tarball", 0),
                Err(BackendError::Io(_))
            ));
            fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = fs::remove_dir_all(&base);
    }
}
