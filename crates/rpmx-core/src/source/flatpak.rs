//! Flatpak [`SourceProvider`] implementation (`--user` unprivileged / `--system` elevated).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked,
    validate_non_flag, validate_op, validate_query,
};
use crate::config::FlatpakScope;
use crate::events::PlannedChange;
use crate::source::SourceProvider;
use crate::state::{JournalEntry, NewJournalEntry, StateScope, StateStore};

/// Flatpak CLI provider supporting `--user` and `--system` installations.
pub struct FlatpakProvider<'r> {
    scope: FlatpakScope,
    runner: &'r dyn CommandRunner,
    state_store: Option<StateStore>,
}

impl<'r> FlatpakProvider<'r> {
    #[must_use]
    pub const fn new(scope: FlatpakScope, runner: &'r dyn CommandRunner) -> Self {
        Self {
            scope,
            runner,
            state_store: None,
        }
    }

    /// Overrides the split `SQLite` state store (useful for deterministic tests).
    #[must_use]
    pub fn with_state_store(mut self, store: StateStore) -> Self {
        self.state_store = Some(store);
        self
    }

    fn state_store(&self) -> StateStore {
        self.state_store
            .clone()
            .unwrap_or_else(StateStore::from_env)
    }

    const fn state_scope(&self) -> StateScope {
        match self.scope {
            FlatpakScope::User => StateScope::User,
            FlatpakScope::System => StateScope::System,
        }
    }

    fn validate_delete_data(&self, delete_data: bool) -> Result<(), BackendError> {
        if !delete_data {
            return Ok(());
        }
        if self.scope != FlatpakScope::User {
            return Err(BackendError::UnsupportedOp(
                "flatpak `--delete-data` is only supported for `--user` installations".to_owned(),
            ));
        }
        crate::source::ensure_unprivileged_for_data_cleanup()
    }

    fn scoped_args(&self, extra: &[&str]) -> Vec<String> {
        let mut args = Vec::with_capacity(1 + extra.len());
        args.push(self.scope.flag().to_owned());
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args
    }

    fn query_installed_commit(&self, app_id: &str) -> Option<String> {
        let args = self.scoped_args(&["info", "--show-commit", app_id]);
        let out = run_checked(self.runner, "flatpak", &args, false).ok()?;
        let commit = out.stdout.trim();
        is_valid_commit_ref(commit).then(|| commit.to_owned())
    }

    fn query_installed_commits_map(&self) -> HashMap<String, String> {
        let args = self.scoped_args(&["list", "--app", "--columns=application:f,commit:f"]);
        let Ok(out) = run_checked(self.runner, "flatpak", &args, false) else {
            return HashMap::new();
        };
        out.stdout
            .lines()
            .filter_map(|line| {
                let (app, commit) = line.trim().split_once('\t')?;
                let app = app.trim();
                let commit = commit.trim();
                if app.is_empty() || !is_valid_commit_ref(commit) {
                    return None;
                }
                Some((app.to_owned(), commit.to_owned()))
            })
            .collect()
    }

    fn resolve_rollback(
        &self,
        tx_id: Option<&str>,
    ) -> Result<(StateStore, JournalEntry, String), BackendError> {
        let parsed_id = crate::source::parse_rollback_id(tx_id, "flatpak")?;
        let store = self.state_store();
        let entry = store
            .find_journal(self.state_scope(), "flatpak", parsed_id)?
            .ok_or_else(|| {
                BackendError::NotFound(match parsed_id {
                    Some(id) => format!("flatpak rollback transaction `{id}`"),
                    None => "no rollbackable flatpak update recorded".to_owned(),
                })
            })?;
        validate_non_flag(&entry.target, "flatpak app ID")?;
        let prev_commit = entry
            .previous_ref
            .as_deref()
            .filter(|c| is_valid_commit_ref(c))
            .ok_or_else(|| {
                BackendError::UnsupportedOp(format!(
                    "flatpak transaction `{}` lacks a valid previous commit reference",
                    entry.id
                ))
            })?
            .to_owned();
        Ok((store, entry, prev_commit))
    }
}

impl SourceProvider for FlatpakProvider<'_> {
    fn id(&self) -> &'static str {
        "flatpak"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        self.scope == FlatpakScope::System
    }

    fn supports_delete_data(&self) -> bool {
        self.scope == FlatpakScope::User
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let args = self.scoped_args(&[
            "search",
            "--columns=application:f,name:f,version:f,description:f",
            query,
        ]);
        let out = run_checked(self.runner, "flatpak", &args, false)?;
        let hits = parse_flatpak_table(&out.stdout, false);
        if !hits.is_empty() {
            return Ok(hits);
        }
        // Fallback for remotes without AppStream search metadata (e.g. minimal/OCI repos).
        let ls_args = self.scoped_args(&[
            "remote-ls",
            "--app",
            "--columns=application:f,name:f,version:f,description:f",
        ]);
        let Ok(ls_out) = run_checked(self.runner, "flatpak", &ls_args, false) else {
            return Ok(Vec::new());
        };
        let needle = query.trim().to_ascii_lowercase();
        Ok(parse_flatpak_table(&ls_out.stdout, false)
            .into_iter()
            .filter(|item| {
                needle.is_empty()
                    || item.name.to_ascii_lowercase().contains(&needle)
                    || item
                        .summary
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
            })
            .collect())
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "package identifier")?;
        let args = self.scoped_args(&["info", pkg]);
        if let Ok(out) = run_checked(self.runner, "flatpak", &args, false)
            && let Some(details) = parse_flatpak_info(&out.stdout, pkg)
        {
            return Ok(details);
        }
        if let Ok(installed) = self.list(ListFilter::Installed)
            && let Some(hit) = installed.iter().find(|h| h.name.eq_ignore_ascii_case(pkg))
        {
            return Ok(details_from_summary(hit, true));
        }
        let hits = self.search(pkg)?;
        if let Some(hit) = hits
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(pkg))
            .or_else(|| hits.first().filter(|_| hits.len() == 1))
        {
            return Ok(details_from_summary(hit, false));
        }
        Err(BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => {
                let args = self.scoped_args(&[
                    "list",
                    "--app",
                    "--columns=application:f,name:f,version:f,description:f",
                ]);
                let out = run_checked(self.runner, "flatpak", &args, false)?;
                Ok(parse_flatpak_table(&out.stdout, true))
            }
            ListFilter::Updates => {
                let args = self.scoped_args(&[
                    "remote-ls",
                    "--updates",
                    "--app",
                    "--columns=application:f,name:f,version:f,description:f",
                ]);
                let out = run_checked(self.runner, "flatpak", &args, false)?;
                Ok(parse_flatpak_table(&out.stdout, false))
            }
        }
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let args = self.scoped_args(&[
            "remotes",
            "--show-disabled",
            "--columns=name:f,title:f,url:f,options:f",
        ]);
        let out = run_checked(self.runner, "flatpak", &args, false)?;
        Ok(parse_flatpak_remotes(&out.stdout))
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let mut records = self
            .state_store()
            .history_from_journal(Some(self.state_scope()), Some("flatpak"))?;
        let args = self.scoped_args(&[
            "history",
            "--reverse",
            "--columns=time:f,change:f,application:f,remote:f",
        ]);
        match run_checked(self.runner, "flatpak", &args, false) {
            Ok(out) => records.extend(parse_flatpak_history(&out.stdout)),
            Err(_) if !records.is_empty() => {}
            Err(err) => return Err(err),
        }
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => {
                let is_bundle = looks_like_flatpak_file(target);
                if is_bundle && !Path::new(target).is_file() {
                    return Err(BackendError::NotFound(format!(
                        "local flatpak file not found: {target}"
                    )));
                }
                if !is_bundle && self.search(target)?.is_empty() {
                    return Err(BackendError::NotFound(format!(
                        "flatpak app not found in configured remotes: {target}"
                    )));
                }
            }
            MutatingOp::Remove { pkg, delete_data } => {
                self.validate_delete_data(*delete_data)?;
                let installed = self.list(ListFilter::Installed)?;
                if !installed.iter().any(|p| p.name.eq_ignore_ascii_case(pkg)) {
                    return Err(BackendError::NotFound(pkg.clone()));
                }
            }
            MutatingOp::Update { .. }
            | MutatingOp::Upgrade
            | MutatingOp::SourceAdd { uri: Some(_), .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {}
            MutatingOp::SourceAdd { uri: None, .. } => {
                return Err(BackendError::UnsupportedOp(
                    "adding a flatpak remote requires a repository URL".to_owned(),
                ));
            }
            MutatingOp::Rollback { tx_id } => {
                let (_store, entry, prev_commit) = self.resolve_rollback(tx_id.as_deref())?;
                return Ok(rollback_outcome(
                    self.scope,
                    entry.target,
                    prev_commit,
                    "Rollback",
                ));
            }
        }
        let (_action, base_summary, changes) = op_action_and_changes(op, "flatpak");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (flatpak {})", self.scope.as_str()),
            changes,
        })
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let elevate = self.requires_elevation_for(op);
        if let MutatingOp::Rollback { tx_id } = op {
            return self.apply_rollback(tx_id.as_deref(), elevate);
        }
        let pre_single = match op {
            MutatingOp::Update { pkg: Some(target) } => self
                .query_installed_commit(target)
                .map(|c| (target.as_str(), c)),
            _ => None,
        };
        let pre_all = match op {
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                self.query_installed_commits_map()
            }
            _ => HashMap::new(),
        };
        let mut args = vec![self.scope.flag().to_owned()];
        match op {
            MutatingOp::Install { target } => {
                args.extend([
                    "install".to_owned(),
                    "--noninteractive".to_owned(),
                    "-y".to_owned(),
                ]);
                if target.ends_with(".flatpak") {
                    args.push("--bundle".to_owned());
                } else if target.ends_with(".flatpakref") {
                    args.push("--from".to_owned());
                }
                args.push(target.clone());
            }
            MutatingOp::Remove { pkg, delete_data } => {
                self.validate_delete_data(*delete_data)?;
                args.extend([
                    "uninstall".to_owned(),
                    "--noninteractive".to_owned(),
                    "-y".to_owned(),
                ]);
                if *delete_data {
                    args.push("--delete-data".to_owned());
                }
                args.push(pkg.clone());
            }
            MutatingOp::Update { pkg } => {
                args.extend([
                    "update".to_owned(),
                    "--noninteractive".to_owned(),
                    "-y".to_owned(),
                ]);
                if let Some(target) = pkg {
                    args.push(target.clone());
                }
            }
            MutatingOp::Upgrade => {
                args.extend([
                    "update".to_owned(),
                    "--noninteractive".to_owned(),
                    "-y".to_owned(),
                ]);
            }
            MutatingOp::SourceAdd { name, uri } => {
                let target_uri = uri.as_deref().ok_or_else(|| {
                    BackendError::UnsupportedOp(
                        "adding a flatpak remote requires a repository URL".to_owned(),
                    )
                })?;
                args.extend([
                    "remote-add".to_owned(),
                    "--if-not-exists".to_owned(),
                    name.clone(),
                    target_uri.to_owned(),
                ]);
            }
            MutatingOp::SourceDisable { name } => {
                args.extend([
                    "remote-modify".to_owned(),
                    "--disable".to_owned(),
                    name.clone(),
                ]);
            }
            MutatingOp::SourceRemove { name } => {
                args.extend([
                    "remote-delete".to_owned(),
                    "--force".to_owned(),
                    name.clone(),
                ]);
            }
            MutatingOp::Rollback { .. } => unreachable!("handled above"),
        }
        let _ = run_checked(self.runner, "flatpak", &args, elevate)?;
        self.record_update_journal(pre_single, pre_all)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "flatpak");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (flatpak {})", self.scope.as_str()),
            changes,
        })
    }
}

impl FlatpakProvider<'_> {
    fn apply_rollback(
        &self,
        tx_id: Option<&str>,
        elevate: bool,
    ) -> Result<ActionOutcome, BackendError> {
        let (store, entry, prev_commit) = self.resolve_rollback(tx_id)?;
        let args = self.scoped_args(&[
            "update",
            "--noninteractive",
            "-y",
            &format!("--commit={prev_commit}"),
            &entry.target,
        ]);
        let _ = run_checked(self.runner, "flatpak", &args, elevate)?;
        store.mark_journal_rolled_back(self.state_scope(), entry.id)?;
        Ok(rollback_outcome(
            self.scope,
            entry.target,
            prev_commit,
            "Rolled back",
        ))
    }

    fn record_update_journal(
        &self,
        pre_single: Option<(&str, String)>,
        pre_all: HashMap<String, String>,
    ) -> Result<(), BackendError> {
        let ts = now_unix_secs();
        if let Some((target, prev_commit)) = pre_single {
            let _ = self.state_store().record_journal(
                self.state_scope(),
                &NewJournalEntry {
                    source: "flatpak",
                    op: "update",
                    target,
                    previous_ref: Some(&prev_commit),
                    backup_dir: None,
                    metadata_json: None,
                    ts,
                },
            )?;
            return Ok(());
        }
        if !pre_all.is_empty() {
            let post_all = self.query_installed_commits_map();
            let store = self.state_store();
            for (app, prev_commit) in pre_all {
                if post_all.get(&app).is_some_and(|cur| cur != &prev_commit) {
                    let _ = store.record_journal(
                        self.state_scope(),
                        &NewJournalEntry {
                            source: "flatpak",
                            op: "update",
                            target: &app,
                            previous_ref: Some(&prev_commit),
                            backup_dir: None,
                            metadata_json: None,
                            ts,
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn rollback_outcome(
    scope: FlatpakScope,
    target: String,
    prev_commit: String,
    verb: &str,
) -> ActionOutcome {
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary: format!(
            "{verb} flatpak `{target}` to commit {} ({})",
            &prev_commit[..prev_commit.len().min(12)],
            scope.as_str()
        ),
        changes: vec![PlannedChange {
            action: "rollback".to_owned(),
            name: target,
            version: Some(prev_commit),
            source: "flatpak".to_owned(),
        }],
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_valid_commit_ref(commit: &str) -> bool {
    let trimmed = commit.trim();
    (4..=128).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn looks_like_flatpak_file(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.ends_with(".flatpak") || lower.ends_with(".flatpakref")
}

fn non_empty_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn details_from_summary(hit: &PackageSummary, installed: bool) -> PackageDetails {
    PackageDetails {
        name: hit.name.clone(),
        version: hit.version.clone().unwrap_or_default(),
        source: "flatpak".to_owned(),
        installed,
        summary: hit.summary.clone(),
        description: None,
        arch: None,
        repo: None,
        license: None,
    }
}

fn parse_flatpak_table(stdout: &str, installed: bool) -> Vec<PackageSummary> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() || !line.contains('\t') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let app_id = cols[0].trim();
        if app_id.is_empty() || !seen.insert(app_id.to_owned()) {
            continue;
        }
        let display_name = cols.get(1).and_then(|s| non_empty_opt(s));
        let version = cols.get(2).and_then(|s| non_empty_opt(s));
        let description = cols.get(3).and_then(|s| non_empty_opt(s));
        let summary = match (display_name, description) {
            (Some(n), Some(d)) if !d.eq_ignore_ascii_case(&n) => Some(d),
            (Some(n), _) => Some(n),
            (None, d) => d,
        };
        items.push(PackageSummary {
            name: app_id.to_owned(),
            version,
            source: "flatpak".to_owned(),
            installed,
            summary,
        });
    }
    items
}

fn parse_flatpak_info(stdout: &str, requested: &str) -> Option<PackageDetails> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut headline_summary = None;

    for raw in stdout.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((raw_k, raw_v)) = trimmed.split_once(':') {
            let key = raw_k.trim().to_ascii_lowercase();
            if !key.is_empty() && !trimmed.contains(" - ") {
                fields.insert(key, raw_v.trim().to_owned());
                continue;
            }
        }
        if headline_summary.is_none() && fields.is_empty() {
            headline_summary = trimmed
                .split_once(" - ")
                .map_or_else(|| Some(trimmed.to_owned()), |(_, desc)| non_empty_opt(desc));
        }
    }

    let id = fields.get("id")?.clone();
    if id.is_empty() {
        return None;
    }
    Some(PackageDetails {
        name: if id.is_empty() {
            requested.to_owned()
        } else {
            id
        },
        version: fields.get("version").cloned().unwrap_or_default(),
        source: "flatpak".to_owned(),
        installed: true,
        summary: headline_summary,
        description: None,
        arch: fields.get("arch").cloned(),
        repo: fields.get("origin").cloned(),
        license: fields.get("license").cloned(),
    })
}

fn parse_flatpak_remotes(stdout: &str) -> Vec<RepoSource> {
    let mut repos = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() || !line.contains('\t') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let id = cols[0].trim();
        if id.is_empty() || id.eq_ignore_ascii_case("name") {
            continue;
        }
        let name = cols
            .get(1)
            .and_then(|s| non_empty_opt(s))
            .filter(|s| s != "-")
            .unwrap_or_else(|| id.to_owned());
        let uri = cols.get(2).and_then(|s| non_empty_opt(s));
        let disabled = cols
            .get(3)
            .is_some_and(|opts| opts.split(',').any(|o| o.trim() == "disabled"));
        repos.push(RepoSource {
            id: id.to_owned(),
            name,
            enabled: !disabled,
            uri,
            source: Some("flatpak".to_owned()),
        });
    }
    repos
}

fn parse_flatpak_history(stdout: &str) -> Vec<HistoryRecord> {
    let mut records = Vec::new();
    for (idx, raw) in stdout.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || !line.contains('\t') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let ts = non_empty_opt(cols[0]);
        let change = cols.get(1).map_or("", |s| s.trim());
        let app = cols.get(2).map_or("", |s| s.trim());
        let remote = cols.get(3).and_then(|s| non_empty_opt(s));
        records.push(HistoryRecord {
            id: (idx + 1).to_string(),
            timestamp: ts,
            command: format!("{change} {app}").trim().to_owned(),
            summary: remote,
            source: Some("flatpak".to_owned()),
            rollback_id: None,
        });
    }
    records
}
