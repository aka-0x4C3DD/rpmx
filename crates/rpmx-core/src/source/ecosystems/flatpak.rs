//! Flatpak [`SourceProvider`] implementation (`--user` unprivileged / `--system` elevated).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, HistoryRecord, ListFilter,
    MutatingOp, PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked,
    validate_non_flag, validate_op, validate_query,
};
use crate::config::FlatpakScope;
use crate::events::PlannedChange;
use crate::source::SourceProvider;
use crate::state::{JournalEntry, NewJournalEntry, StateScope, StateStore};

/// Flatpak CLI provider supporting `--user` and `--system` installations.
pub struct FlatpakProvider<'r> {
    scope: FlatpakScope,
    offline: bool,
    runner: &'r dyn CommandRunner,
    state_store: Option<StateStore>,
    appstream_dirs: Option<Vec<PathBuf>>,
    repo_config_paths: Option<Vec<PathBuf>>,
}

impl<'r> FlatpakProvider<'r> {
    /// Creates a new Flatpak source provider for `scope` backed by `runner`.
    #[must_use]
    pub const fn new(scope: FlatpakScope, runner: &'r dyn CommandRunner) -> Self {
        Self {
            scope,
            offline: false,
            runner,
            state_store: None,
            appstream_dirs: None,
            repo_config_paths: None,
        }
    }

    /// Configures offline mode (disables online Flathub verification API fallback).
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Overrides the split `SQLite` state store (useful for deterministic tests).
    #[must_use]
    pub fn with_state_store(mut self, store: StateStore) -> Self {
        self.state_store = Some(store);
        self
    }

    /// Overrides Flathub `AppStream` XML directories (useful for deterministic tests).
    #[must_use]
    pub fn with_appstream_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.appstream_dirs = Some(dirs);
        self
    }

    /// Overrides ostree `repo/config` paths inspected for Flathub remote authenticity.
    #[must_use]
    pub fn with_repo_config_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.repo_config_paths = Some(paths);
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

    /// Previews unused Flatpak runtimes/extensions that `flatpak uninstall --unused` would remove.
    ///
    /// # Errors
    /// Returns [`BackendError`] when executing `flatpak` fails or reports an error without unused candidates.
    pub fn plan_remove_unused(&self) -> Result<ActionOutcome, BackendError> {
        let args = self.scoped_args(&["uninstall", "--unused"]);
        let out = self.runner.run_with_stdin(
            &CommandRequest {
                program: "flatpak".to_owned(),
                args,
                elevate: false,
            },
            b"n\n",
        )?;
        let mut refs = parse_unused_flatpak_refs(&out.stdout);
        if refs.is_empty() {
            refs = parse_unused_flatpak_refs(&out.stderr);
        }
        if out.exit_code != 0 && refs.is_empty() && !looks_like_nothing_unused(&out) {
            return Err(BackendError::CommandFailed {
                program: "flatpak".to_owned(),
                exit_code: out.exit_code,
                stderr: crate::adapter::redacted_first_non_empty(&out.stderr, &out.stdout),
            });
        }
        Ok(unused_outcome(self.scope, &refs, false))
    }

    /// Removes unused Flatpak runtimes/extensions (`flatpak [--user|--system] uninstall --noninteractive -y --unused`).
    ///
    /// # Errors
    /// Returns [`BackendError`] when `flatpak` execution or elevation fails.
    pub fn apply_remove_unused(&self) -> Result<ActionOutcome, BackendError> {
        let elevate = self.scope == FlatpakScope::System;
        let args = self.scoped_args(&["uninstall", "--noninteractive", "-y", "--unused"]);
        let out = run_checked(self.runner, "flatpak", &args, elevate)?;
        let refs = parse_unused_flatpak_refs(&out.stdout);
        Ok(unused_outcome(self.scope, &refs, true))
    }

    /// Plans uninstalling multiple Flatpak applications in a single preview step.
    ///
    /// # Errors
    /// Returns [`BackendError`] when `pkgs` is empty, contains invalid flags, or any target is not installed.
    pub fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        let clean = validate_batch_remove_pkgs(pkgs)?;
        let installed = self.list(ListFilter::Installed)?;
        let mut changes = Vec::with_capacity(clean.len());
        for pkg in &clean {
            let Some(hit) = installed.iter().find(|p| p.name.eq_ignore_ascii_case(pkg)) else {
                return Err(BackendError::NotFound(pkg.clone()));
            };
            changes.push(PlannedChange {
                action: "remove".to_owned(),
                name: hit.name.clone(),
                version: hit.version.clone(),
                source: "flatpak".to_owned(),
            });
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Remove {} Flatpak app(s) (flatpak {})",
                changes.len(),
                self.scope.as_str()
            ),
            changes,
        })
    }

    /// Uninstalls multiple Flatpak applications in a single `flatpak uninstall` transaction.
    ///
    /// # Errors
    /// Returns [`BackendError`] when `pkgs` is invalid or `flatpak` execution or elevation fails.
    pub fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        let clean = validate_batch_remove_pkgs(pkgs)?;
        let elevate = self.scope == FlatpakScope::System;
        let mut args = self.scoped_args(&["uninstall", "--noninteractive", "-y"]);
        args.extend(clean.iter().cloned());
        let _ = run_checked(self.runner, "flatpak", &args, elevate)?;
        let changes: Vec<PlannedChange> = clean
            .into_iter()
            .map(|name| PlannedChange {
                action: "remove".to_owned(),
                name,
                version: None,
                source: "flatpak".to_owned(),
            })
            .collect();
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Removed {} Flatpak app(s) (flatpak {})",
                changes.len(),
                self.scope.as_str()
            ),
            changes,
        })
    }
}

fn validate_batch_remove_pkgs(pkgs: &[String]) -> Result<Vec<String>, BackendError> {
    if pkgs.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "no Flatpak packages specified for batch removal".to_owned(),
        ));
    }
    let mut seen = HashSet::new();
    let mut clean = Vec::with_capacity(pkgs.len());
    for raw in pkgs {
        validate_non_flag(raw, "package name")?;
        let trimmed = raw.trim().to_owned();
        if seen.insert(trimmed.to_ascii_lowercase()) {
            clean.push(trimmed);
        }
    }
    Ok(clean)
}

fn looks_like_nothing_unused(out: &crate::adapter::CommandOutput) -> bool {
    let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
    combined.contains("nothing unused")
}

fn unused_outcome(
    scope: FlatpakScope,
    refs: &[(String, Option<String>)],
    applied: bool,
) -> ActionOutcome {
    let changes: Vec<PlannedChange> = refs
        .iter()
        .map(|(name, version)| PlannedChange {
            action: "remove".to_owned(),
            name: name.clone(),
            version: version.clone(),
            source: "flatpak".to_owned(),
        })
        .collect();
    let summary = match (changes.len(), applied) {
        (0, false) => format!(
            "No unused Flatpak runtimes to remove (flatpak {})",
            scope.as_str()
        ),
        (0, true) => format!(
            "No unused Flatpak runtimes removed (flatpak {})",
            scope.as_str()
        ),
        (n, false) => format!(
            "Remove {n} unused Flatpak runtime(s) (flatpak {})",
            scope.as_str()
        ),
        (n, true) => format!(
            "Removed {n} unused Flatpak runtime(s) (flatpak {})",
            scope.as_str()
        ),
    };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

fn parse_unused_flatpak_refs(text: &str) -> Vec<(String, Option<String>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some((name, ver)) = parse_unused_flatpak_line(line)
            && seen.insert(name.clone())
        {
            out.push((name, ver));
        }
    }
    out
}

fn parse_unused_flatpak_line(raw: &str) -> Option<(String, Option<String>)> {
    let line = raw.trim();
    if line.is_empty() || is_unused_header_or_prose(line) {
        return None;
    }
    if let Some(rest) = strip_numbered_prefix(line) {
        return parse_numbered_unused_row(rest);
    }
    if line.contains(char::is_whitespace) || !line.contains('.') || line.ends_with('.') {
        return None;
    }
    let ver = line
        .contains('/')
        .then(|| {
            line.rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .flatten();
    Some((line.to_owned(), ver))
}

fn strip_numbered_prefix(line: &str) -> Option<&str> {
    let (num, rest) = line.split_once('.')?;
    (!num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && rest.starts_with(char::is_whitespace))
    .then_some(rest)
}

fn is_unused_header_or_prose(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.ends_with([':', '?'])
        || ["error:", "warning:", "info:", "proceed with these changes"]
            .iter()
            .any(|p| lower.starts_with(p))
}

fn parse_numbered_unused_row(rest: &str) -> Option<(String, Option<String>)> {
    let cols: Vec<&str> = rest.split_whitespace().collect();
    let name = (*cols.first()?).trim();
    if name.is_empty() || !name.contains('.') {
        return None;
    }
    let version = cols
        .get(1)
        .copied()
        .filter(|v| !matches!(*v, "r" | "uninstall" | "-"))
        .map(str::to_owned);
    Some((name.to_owned(), version))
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
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            query,
        ]);
        let out = run_checked(self.runner, "flatpak", &args, false)?;
        let mut entries = parse_flatpak_search_table(&out.stdout, false);
        if entries.is_empty() {
            // Fallback for remotes without AppStream search metadata (e.g. minimal/OCI repos).
            let ls_args = self.scoped_args(&[
                "remote-ls",
                "--app",
                "--columns=application:f,name:f,version:f,description:f,origin:f",
            ]);
            let Ok(ls_out) = run_checked(self.runner, "flatpak", &ls_args, false) else {
                return Ok(Vec::new());
            };
            let needle = query.trim().to_ascii_lowercase();
            entries = parse_flatpak_search_table(&ls_out.stdout, false)
                .into_iter()
                .filter(|(item, _)| {
                    needle.is_empty()
                        || item.name.to_ascii_lowercase().contains(&needle)
                        || item
                            .summary
                            .as_deref()
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
                })
                .collect();
        }
        self.enrich_flathub_verified(&mut entries)?;
        Ok(entries.into_iter().map(|(item, _)| item).collect())
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "package identifier")?;
        let args = self.scoped_args(&["info", pkg]);
        if let Ok(out) = run_checked(self.runner, "flatpak", &args, false)
            && let Some(details) = parse_flatpak_info(&out.stdout)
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
                Ok(parse_flatpak_table(&out.stdout, true)
                    .into_iter()
                    .map(|mut item| {
                        item.scope = Some(self.scope.as_str().to_owned());
                        item
                    })
                    .collect())
            }
            ListFilter::Updates => {
                let args = self.scoped_args(&[
                    "remote-ls",
                    "--updates",
                    "--app",
                    "--columns=application:f,name:f,version:f,description:f",
                ]);
                let out = run_checked(self.runner, "flatpak", &args, false)?;
                Ok(parse_flatpak_table(&out.stdout, false)
                    .into_iter()
                    .map(|mut item| {
                        item.scope = Some(self.scope.as_str().to_owned());
                        item
                    })
                    .collect())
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
        if let MutatingOp::Rollback { tx_id } = op {
            let (_store, entry, prev_commit) = self.resolve_rollback(tx_id.as_deref())?;
            return Ok(rollback_outcome(
                self.scope,
                entry.target,
                prev_commit,
                "Rollback",
            ));
        }
        self.validate_plan_target(op)?;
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
        let (pre_single, pre_all) = self.capture_pre_update_commits(op);
        let args = self.build_apply_args(op)?;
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
    fn validate_plan_target(&self, op: &MutatingOp) -> Result<(), BackendError> {
        match op {
            MutatingOp::Install { target } => self.validate_install_plan_target(target),
            MutatingOp::Remove { pkg, delete_data } => {
                self.validate_delete_data(*delete_data)?;
                let installed = self.list(ListFilter::Installed)?;
                if !installed.iter().any(|p| p.name.eq_ignore_ascii_case(pkg)) {
                    return Err(BackendError::NotFound(pkg.clone()));
                }
                Ok(())
            }
            MutatingOp::SourceAdd { uri: None, .. } => Err(BackendError::UnsupportedOp(
                "adding a flatpak remote requires a repository URL".to_owned(),
            )),
            _ => Ok(()),
        }
    }

    fn validate_install_plan_target(&self, target: &str) -> Result<(), BackendError> {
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
        Ok(())
    }

    fn capture_pre_update_commits<'a>(
        &self,
        op: &'a MutatingOp,
    ) -> (Option<(&'a str, String)>, HashMap<String, String>) {
        match op {
            MutatingOp::Update { pkg: Some(target) } => (
                self.query_installed_commit(target)
                    .map(|c| (target.as_str(), c)),
                HashMap::new(),
            ),
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                (None, self.query_installed_commits_map())
            }
            _ => (None, HashMap::new()),
        }
    }

    fn build_apply_args(&self, op: &MutatingOp) -> Result<Vec<String>, BackendError> {
        let mut args = vec![self.scope.flag().to_owned()];
        match op {
            MutatingOp::Install { target } => append_install_args(target, &mut args),
            MutatingOp::Remove { pkg, delete_data } => {
                self.append_remove_args(pkg, *delete_data, &mut args)?;
            }
            MutatingOp::Update { pkg } => {
                args.extend(["update", "--noninteractive", "-y"].map(str::to_owned));
                args.extend(pkg.iter().cloned());
            }
            MutatingOp::Upgrade => {
                args.extend(["update", "--noninteractive", "-y"].map(str::to_owned));
            }
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => append_remote_args(op, &mut args)?,
            MutatingOp::Rollback { .. } => unreachable!("handled above"),
        }
        Ok(args)
    }

    fn append_remove_args(
        &self,
        pkg: &str,
        delete_data: bool,
        args: &mut Vec<String>,
    ) -> Result<(), BackendError> {
        self.validate_delete_data(delete_data)?;
        args.extend(["uninstall", "--noninteractive", "-y"].map(str::to_owned));
        if delete_data {
            args.push("--delete-data".to_owned());
        }
        args.push(pkg.to_owned());
        Ok(())
    }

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

fn append_install_args(target: &str, args: &mut Vec<String>) {
    args.extend(["install", "--noninteractive", "-y"].map(str::to_owned));
    if target.ends_with(".flatpak") {
        args.push("--bundle".to_owned());
    } else if target.ends_with(".flatpakref") {
        args.push("--from".to_owned());
    }
    args.push(target.to_owned());
}

fn append_remote_args(op: &MutatingOp, args: &mut Vec<String>) -> Result<(), BackendError> {
    match op {
        MutatingOp::SourceAdd { name, uri } => {
            let target_uri = uri.as_deref().ok_or_else(|| {
                BackendError::UnsupportedOp(
                    "adding a flatpak remote requires a repository URL".to_owned(),
                )
            })?;
            args.extend(["remote-add", "--if-not-exists"].map(str::to_owned));
            args.push(name.clone());
            args.push(target_uri.to_owned());
        }
        MutatingOp::SourceDisable { name } => {
            args.extend(["remote-modify", "--disable"].map(str::to_owned));
            args.push(name.clone());
        }
        MutatingOp::SourceRemove { name } => {
            args.extend(["remote-delete", "--force"].map(str::to_owned));
            args.push(name.clone());
        }
        _ => unreachable!("non-remote op passed to append_remote_args"),
    }
    Ok(())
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

const MAX_FLATHUB_APPSTREAM_BYTES: u64 = 128 * 1024 * 1024;
// shortcut: caps online Flathub verification API lookups at 10 per search, upgrade with batch lookup if needed.
const MAX_FLATHUB_API_LOOKUPS: usize = 10;

impl FlatpakProvider<'_> {
    fn can_query_flathub_api(&self, name: &str, api_lookups: usize) -> bool {
        !self.offline && api_lookups < MAX_FLATHUB_API_LOOKUPS && is_safe_flathub_app_id(name)
    }

    fn apply_flathub_verification_for_entry(
        &self,
        pkg: &mut PackageSummary,
        remotes: &HashSet<String>,
        local_map: &HashMap<String, bool>,
        api_lookups: &mut usize,
    ) -> Result<(), BackendError> {
        let trusted_remotes =
            remotes.contains("flathub") && remotes.iter().all(|r| is_trusted_flathub_co_remote(r));
        if !trusted_remotes {
            return Ok(());
        }
        if let Some(&verified) = local_map.get(&pkg.name) {
            pkg.verified = Some(verified);
            return Ok(());
        }
        if !self.can_query_flathub_api(&pkg.name, *api_lookups) {
            return Ok(());
        }
        *api_lookups += 1;
        match self.query_flathub_verification_api(&pkg.name) {
            Ok(status) => pkg.verified = status,
            Err(BackendError::Cancelled(msg)) => return Err(BackendError::Cancelled(msg)),
            Err(_) => {}
        }
        Ok(())
    }

    fn enrich_flathub_verified(
        &self,
        entries: &mut [(PackageSummary, HashSet<String>)],
    ) -> Result<(), BackendError> {
        if !entries
            .iter()
            .any(|(_, remotes)| remotes.contains("flathub"))
        {
            return Ok(());
        }

        let repo_config_paths = self.repo_config_paths.clone().or_else(|| {
            env::var_os("MOCK_BACKEND")
                .is_none_or(|v| v.is_empty())
                .then(|| default_flatpak_repo_config_paths(self.scope))
        });
        let flathub_remote_trusted = repo_config_paths
            .as_deref()
            .is_none_or(flathub_remote_url_is_trusted);

        let mut target_ids: HashSet<String> = HashSet::new();
        for (pkg, remotes) in entries.iter_mut() {
            if !remotes.contains("flathub") {
                continue;
            }
            if !remotes.iter().all(|r| is_trusted_flathub_co_remote(r)) {
                pkg.verified = Some(false);
            } else if flathub_remote_trusted {
                target_ids.insert(pkg.name.clone());
            }
        }
        if target_ids.is_empty() || !flathub_remote_trusted {
            return Ok(());
        }

        let dirs = self
            .appstream_dirs
            .clone()
            .unwrap_or_else(default_flathub_appstream_dirs);
        let local_map = load_flathub_verification_map(&dirs, &target_ids);
        let mut api_lookups = 0usize;
        for (pkg, remotes) in entries.iter_mut() {
            self.apply_flathub_verification_for_entry(pkg, remotes, &local_map, &mut api_lookups)?;
        }
        Ok(())
    }

    fn query_flathub_verification_api(&self, app_id: &str) -> Result<Option<bool>, BackendError> {
        let base = env::var("RPMX_FLATHUB_API")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://flathub.org/api/v2".to_owned());
        let url = format!("{base}/verification/{app_id}/status");
        let out = self.runner.run(&CommandRequest {
            program: "curl".to_owned(),
            args: vec!["-fsSL".to_owned(), url],
            elevate: false,
        })?;
        if out.exit_code != 0 {
            return Ok(None);
        }
        let Ok(val) = serde_json::from_str::<Value>(&out.stdout) else {
            return Ok(None);
        };
        Ok(val.get("verified").and_then(Value::as_bool))
    }
}

fn is_trusted_flathub_co_remote(remote: &str) -> bool {
    matches!(
        remote,
        "flathub" | "flathub-beta" | "fedora" | "fedora-testing"
    )
}

fn default_flatpak_repo_config_paths(scope: FlatpakScope) -> Vec<PathBuf> {
    match scope {
        FlatpakScope::User => {
            if let Some(xdg_data) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                vec![PathBuf::from(xdg_data).join("flatpak/repo/config")]
            } else if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
                vec![PathBuf::from(home).join(".local/share/flatpak/repo/config")]
            } else {
                Vec::new()
            }
        }
        FlatpakScope::System => vec![PathBuf::from("/var/lib/flatpak/repo/config")],
    }
}

fn is_flathub_remote_section(section: &str) -> bool {
    let trimmed = section.trim();
    let Some(rest) = trimmed
        .get(..6)
        .filter(|p| p.eq_ignore_ascii_case("remote"))
        .and_then(|_| trimmed.get(6..))
    else {
        return false;
    };
    if !rest.starts_with(|c: char| c.is_whitespace() || c == '"') {
        return false;
    }
    let name = rest.trim();
    name.eq_ignore_ascii_case("\"flathub\"") || name.eq_ignore_ascii_case("flathub")
}

fn is_valid_flathub_dns_label(label: &str) -> bool {
    !label.is_empty()
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn validate_flathub_host(host_raw: &str) -> bool {
    let host = host_raw
        .strip_suffix('.')
        .unwrap_or(host_raw)
        .to_ascii_lowercase();
    let valid_labels = !host.is_empty() && host.split('.').all(is_valid_flathub_dns_label);
    if !valid_labels {
        return false;
    }
    host == "dl.flathub.org" || host == "flathub.org" || host.ends_with(".flathub.org")
}

fn is_trusted_flathub_repo_url(url: &str) -> bool {
    let trimmed = url.trim();
    let Some((scheme, after_scheme)) = (!trimmed.chars().any(char::is_whitespace))
        .then(|| trimmed.split_once("://"))
        .flatten()
    else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("oci+https") {
        return false;
    }
    let authority = after_scheme
        .split_once(['/', '?', '#'])
        .map_or(after_scheme, |(a, _)| a);
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return false;
    }
    let host_raw = match authority.split_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok() =>
        {
            host
        }
        Some(_) => return false,
        None => authority,
    };
    validate_flathub_host(host_raw)
}

fn step_flathub_repo_line(
    trimmed: &str,
    found_flathub_section: &mut bool,
    in_flathub_section: &mut bool,
    section_has_trusted_endpoint: &mut bool,
) -> bool {
    if let Some(section) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if *in_flathub_section && !*section_has_trusted_endpoint {
            return false;
        }
        *in_flathub_section = is_flathub_remote_section(section);
        *found_flathub_section |= *in_flathub_section;
        *section_has_trusted_endpoint = false;
        return true;
    }
    if *in_flathub_section
        && let Some((key, val)) = trimmed.split_once('=')
        && matches!(key.trim().to_ascii_lowercase().as_str(), "url" | "metalink")
    {
        if !is_trusted_flathub_repo_url(val) {
            return false;
        }
        *section_has_trusted_endpoint = true;
    }
    true
}

fn check_flathub_repo_config_file(path: &Path) -> Option<bool> {
    let contents = fs::read_to_string(path).ok()?;
    let mut found_flathub_section = false;
    let mut in_flathub_section = false;
    let mut section_has_trusted_endpoint = false;
    for raw_line in contents.lines() {
        if !step_flathub_repo_line(
            raw_line.trim(),
            &mut found_flathub_section,
            &mut in_flathub_section,
            &mut section_has_trusted_endpoint,
        ) {
            return None;
        }
    }
    (!in_flathub_section || section_has_trusted_endpoint).then_some(found_flathub_section)
}

fn flathub_remote_url_is_trusted(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut found_flathub_section = false;
    for path in paths {
        match check_flathub_repo_config_file(path) {
            Some(found_here) => found_flathub_section |= found_here,
            None => return false,
        }
    }
    found_flathub_section
}

fn is_safe_flathub_app_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn default_flathub_appstream_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(mock_dir) = env::var_os("MOCK_BACKEND").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(mock_dir).join("appstream").join("flathub"));
        if let Some(xdg_data) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(xdg_data).join("flatpak/appstream/flathub"));
        }
        return dirs;
    }
    if let Some(xdg_data) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(xdg_data).join("flatpak/appstream/flathub"));
    } else if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/flatpak/appstream/flathub"));
    }
    dirs.push(PathBuf::from("/var/lib/flatpak/appstream/flathub"));
    dirs
}

fn path_has_flathub_segment(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case("flathub"))
}

fn load_flathub_verification_map(
    dirs: &[PathBuf],
    target_ids: &HashSet<String>,
) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for dir in dirs {
        let in_flathub = path_has_flathub_segment(dir);
        scan_flathub_appstream_dir(dir, 0, in_flathub, target_ids, &mut out);
    }
    out
}

fn parse_flathub_appstream_file(
    path: &Path,
    target_ids: &HashSet<String>,
) -> Option<HashMap<String, bool>> {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
    {
        return fs::File::open(path)
            .ok()
            .and_then(|file| stream_flathub_appstream(file, target_ids));
    }
    let is_xml_gz = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".xml.gz"));
    if is_xml_gz {
        return read_gzip_appstream_verified(path, target_ids);
    }
    None
}

fn merge_flathub_appstream_file(
    path: &Path,
    target_ids: &HashSet<String>,
    out: &mut HashMap<String, bool>,
) {
    if let Some(map) = parse_flathub_appstream_file(path, target_ids) {
        for (k, v) in map {
            out.entry(k).and_modify(|e| *e |= v).or_insert(v);
        }
    }
}

fn scan_flathub_appstream_dir(
    dir: &Path,
    depth: u8,
    in_flathub: bool,
    target_ids: &HashSet<String>,
    out: &mut HashMap<String, bool>,
) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            let child_flathub = in_flathub || path_has_flathub_segment(&path);
            scan_flathub_appstream_dir(&path, depth + 1, child_flathub, target_ids, out);
        } else if in_flathub {
            merge_flathub_appstream_file(&path, target_ids, out);
        }
    }
}

fn read_gzip_appstream_verified(
    path: &Path,
    target_ids: &HashSet<String>,
) -> Option<HashMap<String, bool>> {
    let mut child = Command::new("gzip")
        .arg("-dc")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let parsed = stream_flathub_appstream(stdout, target_ids);
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    parsed
}

fn consume_appstream_component_block(
    buf: &mut Vec<u8>,
    target_ids: &HashSet<String>,
    out: &mut HashMap<String, bool>,
) -> bool {
    const OPEN: &[u8] = b"<component";
    const CLOSE: &[u8] = b"</component>";
    let Some(open_idx) = find_component_open(buf) else {
        let keep = buf.len().min(OPEN.len().saturating_sub(1));
        buf.drain(..buf.len() - keep);
        return false;
    };
    let after_open = &buf[open_idx..];
    let Some(gt_rel) = after_open.iter().position(|&b| b == b'>') else {
        buf.drain(..open_idx);
        return false;
    };
    let body_start_rel = gt_rel + 1;
    let body_start = open_idx + body_start_rel;
    if after_open[..gt_rel].trim_ascii_end().ends_with(b"/") {
        buf.drain(..body_start);
        return true;
    }
    let Some(close_rel) = find_subslice(&buf[body_start..], CLOSE) else {
        buf.drain(..open_idx);
        return false;
    };
    let body_end = body_start + close_rel;
    let block = String::from_utf8_lossy(&buf[body_start..body_end]);
    let verified = extract_flathub_verified_flag(&block);
    for id in extract_component_candidate_ids(&block)
        .into_iter()
        .filter(|id| target_ids.contains(id))
    {
        out.entry(id)
            .and_modify(|v| *v |= verified)
            .or_insert(verified);
    }
    buf.drain(..body_end + CLOSE.len());
    true
}

fn stream_flathub_appstream<R: Read>(
    mut reader: R,
    target_ids: &HashSet<String>,
) -> Option<HashMap<String, bool>> {
    let mut out = HashMap::new();
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0_u8; 64 * 1024];
    let mut total_bytes: u64 = 0;

    loop {
        let n = reader.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total_bytes > MAX_FLATHUB_APPSTREAM_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        for _ in 0..=buf.len() {
            if !consume_appstream_component_block(&mut buf, target_ids, &mut out) {
                break;
            }
        }
    }

    Some(out)
}

fn extract_component_candidate_ids(block: &str) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(id) = extract_first_tag_text(block, "id") {
        if let Some(stripped) = id.strip_suffix(".desktop")
            && stripped.contains('.')
        {
            ids.push(stripped.to_owned());
        }
        ids.push(id);
    }
    if let Some(bundle) = extract_first_tag_text(block, "bundle")
        && let Some(rest) = bundle.strip_prefix("app/")
        && let Some((app_id, _)) = rest.split_once('/')
    {
        let trimmed = app_id.trim();
        if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
            ids.push(trimmed.to_owned());
        }
    }
    ids
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_component_open(haystack: &[u8]) -> Option<usize> {
    let needle = b"<component";
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&haystack[pos..], needle) {
        let abs = pos + rel;
        let after = abs + needle.len();
        match haystack.get(after) {
            Some(&b) if b == b'>' || b.is_ascii_whitespace() => return Some(abs),
            Some(_) => pos = after,
            None => return Some(abs),
        }
    }
    None
}

fn extract_first_tag_text(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut cursor = block;
    while let Some(idx) = cursor.find(&open) {
        let after = &cursor[idx + open.len()..];
        let first_ch = after.chars().next()?;
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            cursor = after;
            continue;
        }
        let gt_idx = after.find('>')?;
        if after[..gt_idx].trim_end().ends_with('/') {
            cursor = &after[gt_idx + 1..];
            continue;
        }
        let inner_start = &after[gt_idx + 1..];
        let close_idx = inner_start.find(&close)?;
        let text = unescape_xml(inner_start[..close_idx].trim());
        return (!text.is_empty()).then_some(text);
    }
    None
}

fn extract_flathub_verified_flag(block: &str) -> bool {
    let mut cursor = block;
    while let Some(idx) = cursor.find("<value") {
        let after = &cursor[idx + "<value".len()..];
        let Some(first_ch) = after.chars().next() else {
            break;
        };
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            cursor = after;
            continue;
        }
        let Some(gt_idx) = after.find('>') else {
            break;
        };
        let open_attrs = &after[..gt_idx];
        let inner = &after[gt_idx + 1..];
        if open_attrs.trim_end().ends_with('/') {
            cursor = inner;
            continue;
        }
        let Some(close_idx) = inner.find("</value>") else {
            break;
        };
        if open_attrs.contains("key=\"flathub::verification::verified\"")
            || open_attrs.contains("key='flathub::verification::verified'")
        {
            return inner[..close_idx].trim().eq_ignore_ascii_case("true");
        }
        cursor = &inner[close_idx + "</value>".len()..];
    }
    false
}

fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn parse_remote_tokens(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|tok| !tok.is_empty() && *tok != "-")
        .map(str::to_ascii_lowercase)
        .collect()
}

fn parse_flatpak_search_table(
    stdout: &str,
    installed: bool,
) -> Vec<(PackageSummary, HashSet<String>)> {
    let mut seen_idx: HashMap<String, usize> = HashMap::new();
    let mut items: Vec<(PackageSummary, HashSet<String>)> = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim_matches(['\r', '\n']);
        if line.trim().is_empty() || !line.contains('\t') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let app_id = cols[0].trim();
        if app_id.is_empty() {
            continue;
        }
        let remotes = parse_remote_tokens(cols.get(4).copied().unwrap_or(""));
        if let Some(&idx) = seen_idx.get(app_id) {
            items[idx].1.extend(remotes);
            continue;
        }
        seen_idx.insert(app_id.to_owned(), items.len());
        let display_name = cols.get(1).and_then(|s| non_empty_opt(s));
        let version = cols.get(2).and_then(|s| non_empty_opt(s));
        let description = cols.get(3).and_then(|s| non_empty_opt(s));
        let summary = match (display_name, description) {
            (Some(n), Some(d)) if !d.eq_ignore_ascii_case(&n) => Some(d),
            (Some(n), _) => Some(n),
            (None, d) => d,
        };
        items.push((
            PackageSummary {
                name: app_id.to_owned(),
                version,
                source: "flatpak".to_owned(),
                installed,
                summary,
                verified: None,
                scope: None,
            },
            remotes,
        ));
    }
    items
}

fn parse_flatpak_table(stdout: &str, installed: bool) -> Vec<PackageSummary> {
    parse_flatpak_search_table(stdout, installed)
        .into_iter()
        .map(|(item, _)| item)
        .collect()
}

fn ingest_flatpak_info_line(
    trimmed: &str,
    fields: &mut BTreeMap<String, String>,
    headline_summary: &mut Option<String>,
) {
    if let Some((raw_k, raw_v)) = trimmed.split_once(':') {
        let key = raw_k.trim().to_ascii_lowercase();
        if !key.is_empty() && !trimmed.contains(" - ") {
            fields.insert(key, raw_v.trim().to_owned());
            return;
        }
    }
    if headline_summary.is_none() && fields.is_empty() {
        *headline_summary = trimmed
            .split_once(" - ")
            .map_or_else(|| Some(trimmed.to_owned()), |(_, desc)| non_empty_opt(desc));
    }
}

fn parse_flatpak_info(stdout: &str) -> Option<PackageDetails> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut headline_summary = None;

    for trimmed in stdout.lines().map(str::trim).filter(|s| !s.is_empty()) {
        ingest_flatpak_info_line(trimmed, &mut fields, &mut headline_summary);
    }

    let id = fields.get("id")?.clone();
    if id.is_empty() {
        return None;
    }
    Some(PackageDetails {
        name: id,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flathub_url_trust_and_repo_config_handle_ports_comments_and_sections() {
        assert!(is_trusted_flathub_repo_url(
            "https://dl.flathub.org:443/repo/"
        ));
        assert!(is_trusted_flathub_repo_url(
            "oci+https://hub.flathub.org/repo"
        ));
        assert!(!is_trusted_flathub_repo_url(
            "https://dl.flathub.org:/repo/"
        ));
        assert!(!is_trusted_flathub_repo_url(
            "https://dl.flathub.org:abc/repo/"
        ));
        assert!(!is_trusted_flathub_repo_url(
            "https://dl.flathub.org:99999/repo/"
        ));
        assert!(!is_trusted_flathub_repo_url("http://dl.flathub.org/repo/"));

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-fp-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let trusted_ini = dir.join("ok.repo");
        fs::write(
            &trusted_ini,
            "[remote \"flathub\"]\n# url=https://evil.example/r\n; metalink=https://evil.example/m\nurl=https://dl.flathub.org/repo/\n\n[remote \"fedora\"]\nurl=https://pkgs.fedoraproject.org/\n",
        )
        .unwrap();
        assert_eq!(check_flathub_repo_config_file(&trusted_ini), Some(true));

        let missing_url_ini = dir.join("no-url.repo");
        fs::write(
            &missing_url_ini,
            "[remote \"flathub\"]\nenabled=true\n[remote \"other\"]\nurl=https://example.org/\n",
        )
        .unwrap();
        assert_eq!(check_flathub_repo_config_file(&missing_url_ini), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn appstream_component_streamer_handles_chunk_boundaries_self_closing_and_verify_merge() {
        let xml = concat!(
            "garbage<components><componentX/><component id=\"skip\"/>",
            "<component><id>org.demo.App</id></component>",
            "<component><id>org.demo.App</id><custom><value key=\"flathub::verification::verified\">true</value></custom></component>",
            "</components>"
        );
        let targets = HashSet::from(["org.demo.App".to_owned()]);
        // Read 3 bytes at a time to force split tags and open-tag partial drains.
        let mut out = HashMap::new();
        let mut buf = Vec::new();
        for chunk in xml.as_bytes().chunks(3) {
            buf.extend_from_slice(chunk);
            for _ in 0..=buf.len() {
                if !consume_appstream_component_block(&mut buf, &targets, &mut out) {
                    break;
                }
            }
        }
        assert_eq!(out.get("org.demo.App"), Some(&true));

        let mut self_closing = b"<component />".to_vec();
        assert!(consume_appstream_component_block(
            &mut self_closing,
            &targets,
            &mut out
        ));
        assert_eq!(self_closing, b"");
    }

    #[test]
    fn flathub_stream_reader_and_verification_entry_cover_all_guards() {
        struct ChunkedReader<'a>(&'a [u8], usize);
        impl Read for ChunkedReader<'_> {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                let take = dst.len().min(self.1).min(self.0.len());
                dst[..take].copy_from_slice(&self.0[..take]);
                self.0 = &self.0[take..];
                Ok(take)
            }
        }

        let stream_xml = concat!(
            "<component></component>",
            "<component/>",
            "<component type=\"desktop\"><id>org.a.One</id>",
            "<custom><value key=\"flathub::verification::verified\">true</value></custom></component>",
            "<component><id>org.b.Two</id></component>",
            "tail</components>"
        );
        let stream_targets = HashSet::from(["org.a.One".to_owned(), "org.b.Two".to_owned()]);
        let streamed =
            stream_flathub_appstream(ChunkedReader(stream_xml.as_bytes(), 5), &stream_targets)
                .expect("streamed appstream");
        assert_eq!(streamed.get("org.a.One"), Some(&true));
        assert_eq!(streamed.get("org.b.Two"), Some(&false));
    }

    fn make_flatpak_pkg(id: &str) -> PackageSummary {
        PackageSummary {
            name: id.to_owned(),
            version: None,
            source: "flatpak".to_owned(),
            installed: false,
            summary: None,
            verified: None,
            scope: Some("user".to_owned()),
        }
    }

    #[test]
    fn flathub_verification_entry_enforces_trust_allowlist_and_api_budget() {
        let runner = crate::source::ScriptedRunner::from_ok(&[
            r#"{"verification_verified":true}"#,
            r#"{"verification_verified":false}"#,
        ]);
        let fp = FlatpakProvider::new(FlatpakScope::User, &runner);
        let local_map = HashMap::new();
        let mut lookups = 0usize;

        for (id, remotes) in [
            ("org.a.One", vec!["flathub", "untrusted"]),
            ("org.a.One", vec!["fedora"]),
            ("../bad", vec!["flathub"]),
        ] {
            let mut pkg = make_flatpak_pkg(id);
            let set: HashSet<String> = remotes.into_iter().map(str::to_owned).collect();
            fp.apply_flathub_verification_for_entry(&mut pkg, &set, &local_map, &mut lookups)
                .unwrap();
            assert_eq!(pkg.verified, None);
            assert_eq!(lookups, 0);
        }
    }

    #[test]
    fn flathub_verification_entry_enforces_api_lookup_cap() {
        let runner = crate::source::ScriptedRunner::from_ok(&[
            r#"{"verification_verified":true}"#,
            r#"{"verification_verified":false}"#,
        ]);
        let fp = FlatpakProvider::new(FlatpakScope::User, &runner);
        let local_map = HashMap::new();
        let mut lookups = 0usize;

        let flathub_only = HashSet::from(["flathub".to_owned()]);
        let mut pkg1 = make_flatpak_pkg("org.a.One");
        fp.apply_flathub_verification_for_entry(&mut pkg1, &flathub_only, &local_map, &mut lookups)
            .unwrap();
        assert_eq!(lookups, 1);

        let mut pkg2 = make_flatpak_pkg("org.b.Two");
        fp.apply_flathub_verification_for_entry(&mut pkg2, &flathub_only, &local_map, &mut lookups)
            .unwrap();
        assert_eq!(lookups, 2);

        let mut capped = MAX_FLATHUB_API_LOOKUPS;
        let mut pkg3 = make_flatpak_pkg("org.c.Three");
        fp.apply_flathub_verification_for_entry(&mut pkg3, &flathub_only, &local_map, &mut capped)
            .unwrap();
        assert_eq!(capped, MAX_FLATHUB_API_LOOKUPS);
    }

    #[test]
    fn flatpak_plan_validates_source_add_uri_and_bundle_paths() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-fp-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let existing = dir.join("app.flatpak");
        fs::write(&existing, b"bundle").expect("write bundle");
        let missing = dir.join("missing.flatpak");
        let runner = crate::source::ScriptedRunner::from_ok(&[]);
        let fp = FlatpakProvider::new(FlatpakScope::User, &runner);

        assert!(matches!(
            fp.plan(&MutatingOp::SourceAdd {
                name: "flathub".into(),
                uri: None,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            fp.plan(&MutatingOp::Install {
                target: missing.to_string_lossy().into_owned(),
            }),
            Err(BackendError::NotFound(_))
        ));
        assert!(
            fp.plan(&MutatingOp::Install {
                target: existing.to_string_lossy().into_owned(),
            })
            .is_ok()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flatpak_append_remote_args_builds_add_disable_and_remove_commands() {
        let mut add = Vec::new();
        append_remote_args(
            &MutatingOp::SourceAdd {
                name: "flathub".into(),
                uri: Some("https://flathub.org/repo".into()),
            },
            &mut add,
        )
        .unwrap();
        assert_eq!(
            add,
            [
                "remote-add",
                "--if-not-exists",
                "flathub",
                "https://flathub.org/repo"
            ]
        );
        let mut dis = Vec::new();
        append_remote_args(
            &MutatingOp::SourceDisable {
                name: "flathub".into(),
            },
            &mut dis,
        )
        .unwrap();
        assert_eq!(dis, ["remote-modify", "--disable", "flathub"]);
        let mut rem = Vec::new();
        append_remote_args(
            &MutatingOp::SourceRemove {
                name: "flathub".into(),
            },
            &mut rem,
        )
        .unwrap();
        assert_eq!(rem, ["remote-delete", "--force", "flathub"]);
        assert!(
            append_remote_args(
                &MutatingOp::SourceAdd {
                    name: "r".into(),
                    uri: None
                },
                &mut Vec::new()
            )
            .is_err()
        );
    }

    #[test]
    fn flathub_appstream_dir_scan_merges_verified_and_respects_depth_limit() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-fp-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("flathub/sub");
        let deep = root.join("d1/d2/d3/d4/d5/flathub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::create_dir_all(&deep).expect("mkdir deep");
        fs::write(
            root.join("flathub/a.xml"),
            "<components><component><id>org.x.App</id></component></components>",
        )
        .unwrap();
        fs::write(
            sub.join("b.xml"),
            "<components><component><id>org.x.App</id><custom><value key=\"flathub::verification::verified\">true</value></custom></component></components>",
        )
        .unwrap();
        fs::write(
            deep.join("c.xml"),
            "<components><component><id>org.x.Deep</id><custom><value key=\"flathub::verification::verified\">true</value></custom></component></components>",
        )
        .unwrap();
        let targets = HashSet::from(["org.x.App".to_owned(), "org.x.Deep".to_owned()]);
        let mut out = HashMap::new();
        scan_flathub_appstream_dir(&root, 0, false, &targets, &mut out);
        assert_eq!(out.get("org.x.App"), Some(&true));
        assert!(!out.contains_key("org.x.Deep"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unused_parser_handles_headers_numbered_rows_and_edge_lines() {
        let sample = "\
\n\
Error: unrelated notice\n\
Info: ignoring header\n\
Warning:org.skip.Me\n\
org.prompt.Header?\n\
1.org.unnumbered.Ref\n\
ID\tBranch\tOp\n\
ID   Branch\n\
These runtimes in installation 'user' are pinned:\n\
1. org.kde.Platform/x86_64/6.7 6.7 r\n\
2. runtimewithoutdot x86_64\n\
org.gnome.Sdk/x86_64/47\n\
org.example.Bare/\n\
org.example.TrailingDot.\n\
some prose without dot\n\
org.two words\n";
        let refs = parse_unused_flatpak_refs(sample);
        assert_eq!(
            refs,
            vec![
                ("1.org.unnumbered.Ref".to_owned(), None),
                (
                    "org.kde.Platform/x86_64/6.7".to_owned(),
                    Some("6.7".to_owned())
                ),
                ("org.gnome.Sdk/x86_64/47".to_owned(), Some("47".to_owned())),
                ("org.example.Bare/".to_owned(), None),
            ]
        );
        assert!(looks_like_nothing_unused(&crate::adapter::CommandOutput {
            exit_code: 0,
            stdout: "Nothing unused to uninstall".to_owned(),
            stderr: String::new(),
        }));
        assert!(!looks_like_nothing_unused(&crate::adapter::CommandOutput {
            exit_code: 0,
            stdout: "1. org.kde.Platform".to_owned(),
            stderr: String::new(),
        }));
    }

    #[test]
    fn plan_remove_unused_pipes_decline_stdin_and_parses_aborted_prompt() {
        struct StdinCaptureRunner(std::cell::RefCell<Option<Vec<u8>>>);
        impl CommandRunner for StdinCaptureRunner {
            fn run(
                &self,
                _req: &CommandRequest,
            ) -> Result<crate::adapter::CommandOutput, BackendError> {
                panic!("plan_remove_unused must use run_with_stdin, not run");
            }
            fn run_with_stdin(
                &self,
                req: &CommandRequest,
                stdin_bytes: &[u8],
            ) -> Result<crate::adapter::CommandOutput, BackendError> {
                assert_eq!(req.program, "flatpak");
                assert!(!req.elevate);
                assert!(req.args.contains(&"uninstall".to_owned()));
                assert!(req.args.contains(&"--unused".to_owned()));
                assert!(
                    !req.args
                        .iter()
                        .any(|a| a == "-y" || a == "--noninteractive")
                );
                *self.0.borrow_mut() = Some(stdin_bytes.to_vec());
                Ok(crate::adapter::CommandOutput {
                    exit_code: 1,
                    stdout: " 1.\t   \torg.test.Unused\t1.0\tr\nProceed with these changes to the user installation? [Y/n]: n\n".to_owned(),
                    stderr: String::new(),
                })
            }
        }
        let runner = StdinCaptureRunner(std::cell::RefCell::new(None));
        let fp = FlatpakProvider::new(FlatpakScope::User, &runner);
        let plan = fp
            .plan_remove_unused()
            .expect("aborted unused preview succeeds");
        assert_eq!(runner.0.borrow().as_deref(), Some(b"n\n".as_slice()));
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].name, "org.test.Unused");
        assert_eq!(plan.changes[0].version.as_deref(), Some("1.0"));
    }
}
