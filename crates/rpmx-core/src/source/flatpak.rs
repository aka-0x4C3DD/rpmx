//! Flatpak [`SourceProvider`] implementation (`--user` unprivileged / `--system` elevated).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked,
    validate_non_flag, validate_op, validate_query,
};
use crate::config::FlatpakScope;
use crate::source::SourceProvider;

/// Flatpak CLI provider supporting `--user` and `--system` installations.
pub struct FlatpakProvider<'r> {
    scope: FlatpakScope,
    runner: &'r dyn CommandRunner,
}

impl<'r> FlatpakProvider<'r> {
    #[must_use]
    pub const fn new(scope: FlatpakScope, runner: &'r dyn CommandRunner) -> Self {
        Self { scope, runner }
    }

    fn scoped_args(&self, extra: &[&str]) -> Vec<String> {
        let mut args = Vec::with_capacity(1 + extra.len());
        args.push(self.scope.flag().to_owned());
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args
    }
}

impl SourceProvider for FlatpakProvider<'_> {
    fn id(&self) -> &'static str {
        "flatpak"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        self.scope == FlatpakScope::System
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
        let args = self.scoped_args(&[
            "history",
            "--reverse",
            "--columns=time:f,change:f,application:f,remote:f",
        ]);
        let out = run_checked(self.runner, "flatpak", &args, false)?;
        Ok(parse_flatpak_history(&out.stdout))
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
            MutatingOp::Remove { pkg } => {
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
            MutatingOp::Rollback { .. } => {
                return Err(BackendError::UnsupportedOp(
                    "flatpak commit rollback arrives in Phase 4".to_owned(),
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
            MutatingOp::Remove { pkg } => {
                args.extend([
                    "uninstall".to_owned(),
                    "--noninteractive".to_owned(),
                    "-y".to_owned(),
                    pkg.clone(),
                ]);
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
            MutatingOp::Rollback { .. } => {
                return Err(BackendError::UnsupportedOp(
                    "flatpak commit rollback arrives in Phase 4".to_owned(),
                ));
            }
        }
        let _ = run_checked(self.runner, "flatpak", &args, elevate)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "flatpak");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (flatpak {})", self.scope.as_str()),
            changes,
        })
    }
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
        });
    }
    records
}
