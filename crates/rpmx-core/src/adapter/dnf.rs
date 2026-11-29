//! Fedora mutable package adapter (`dnf` and `dnf5`).

use std::collections::BTreeMap;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, DistroAdapter, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty,
    looks_like_not_found, op_action_and_changes, run_checked, strip_rpm_arch, validate_op,
};
use crate::distro::PackageManager;

/// Adapter for Fedora `dnf` (dnf4) and `dnf5`.
pub struct DnfAdapter<'r> {
    use_dnf5: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> DnfAdapter<'r> {
    #[must_use]
    pub const fn new(use_dnf5: bool, runner: &'r dyn CommandRunner) -> Self {
        Self { use_dnf5, runner }
    }

    const fn program(&self) -> &'static str {
        if self.use_dnf5 { "dnf5" } else { "dnf" }
    }

    fn build_mutating_args(
        &self,
        op: &MutatingOp,
        dry_run: bool,
    ) -> Result<Vec<String>, BackendError> {
        let confirm_flag = if dry_run { "--assumeno" } else { "-y" };
        let args = match op {
            MutatingOp::Install { target } => vec!["install", confirm_flag, target.as_str()],
            MutatingOp::Remove { pkg } => vec!["remove", confirm_flag, pkg.as_str()],
            MutatingOp::Update { pkg: Some(pkg) } => {
                vec!["upgrade", confirm_flag, pkg.as_str()]
            }
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                vec!["upgrade", confirm_flag]
            }
            MutatingOp::SourceAdd { name, uri } => {
                if dry_run {
                    return Ok(vec![
                        "repolist".to_owned(),
                        "--all".to_owned(),
                        "-q".to_owned(),
                    ]);
                }
                let target_uri = uri.as_deref().ok_or_else(|| {
                    BackendError::UnsupportedOp("adding a Fedora repo requires a URI".to_owned())
                })?;
                if self.use_dnf5 {
                    if std::path::Path::new(target_uri)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("repo"))
                    {
                        return Ok(vec![
                            "config-manager".to_owned(),
                            "addrepo".to_owned(),
                            format!("--from-repofile={target_uri}"),
                        ]);
                    }
                    return Ok(vec![
                        "config-manager".to_owned(),
                        "addrepo".to_owned(),
                        format!("--id={name}"),
                        format!("--set=baseurl={target_uri}"),
                    ]);
                }
                return Ok(vec![
                    "config-manager".to_owned(),
                    "--add-repo".to_owned(),
                    target_uri.to_owned(),
                ]);
            }
            MutatingOp::SourceRemove { name } => {
                if dry_run {
                    return Ok(vec![
                        "repolist".to_owned(),
                        "--all".to_owned(),
                        "-q".to_owned(),
                    ]);
                }
                if self.use_dnf5 {
                    return Ok(vec![
                        "config-manager".to_owned(),
                        "setopt".to_owned(),
                        format!("{name}.enabled=0"),
                    ]);
                }
                return Ok(vec![
                    "config-manager".to_owned(),
                    "--set-disabled".to_owned(),
                    name.clone(),
                ]);
            }
            MutatingOp::Rollback { tx_id } => {
                let id = tx_id.as_deref().unwrap_or("last");
                return Ok(vec![
                    "history".to_owned(),
                    "rollback".to_owned(),
                    confirm_flag.to_owned(),
                    id.to_owned(),
                ]);
            }
        };
        Ok(args.into_iter().map(str::to_owned).collect())
    }
}

impl DistroAdapter for DnfAdapter<'_> {
    fn backend(&self) -> PackageManager {
        if self.use_dnf5 {
            PackageManager::Dnf5
        } else {
            PackageManager::Dnf
        }
    }

    fn is_immutable(&self) -> bool {
        false
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        let args = vec!["search".to_owned(), "-q".to_owned(), query.to_owned()];
        let out = run_checked(self.runner, self.program(), &args, false)?;
        Ok(parse_dnf_search(&out.stdout))
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let args = vec!["info".to_owned(), "-q".to_owned(), pkg.to_owned()];
        let out = run_checked(self.runner, self.program(), &args, false)?;
        parse_dnf_info(&out.stdout).ok_or_else(|| BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => {
                let args = vec!["list".to_owned(), "--installed".to_owned(), "-q".to_owned()];
                let out = run_checked(self.runner, self.program(), &args, false)?;
                Ok(parse_dnf_package_table(&out.stdout, true))
            }
            ListFilter::Updates => {
                let args = vec!["check-update".to_owned(), "-q".to_owned()];
                let out = self.runner.run(&CommandRequest {
                    program: self.program().to_owned(),
                    args,
                    elevate: false,
                })?;
                // `dnf check-update` exits 100 when updates are available, 0 when up to date.
                if out.exit_code == 0 {
                    return Ok(Vec::new());
                }
                if out.exit_code == 100 {
                    return Ok(parse_dnf_package_table(&out.stdout, false));
                }
                Err(BackendError::CommandFailed {
                    program: self.program().to_owned(),
                    exit_code: out.exit_code,
                    stderr: first_non_empty(&out.stderr, &out.stdout),
                })
            }
        }
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let args = vec!["repolist".to_owned(), "--all".to_owned(), "-q".to_owned()];
        let out = run_checked(self.runner, self.program(), &args, false)?;
        Ok(parse_dnf_repolist(&out.stdout))
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let args = vec!["history".to_owned(), "list".to_owned(), "-q".to_owned()];
        let out = run_checked(self.runner, self.program(), &args, false)?;
        Ok(parse_dnf_history(&out.stdout))
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let args = self.build_mutating_args(op, true)?;
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
        if out.exit_code != 0 {
            if looks_like_not_found(&combined) {
                return Err(BackendError::NotFound(first_non_empty(
                    &out.stderr,
                    &out.stdout,
                )));
            }
            // `dnf --assumeno` normally exits 1 when aborting at the confirmation prompt.
            let is_expected_abort = combined.contains("aborted")
                || combined.contains("installing:")
                || combined.contains("removing:")
                || combined.contains("upgrading:")
                || combined.contains("transaction summary");
            if !is_expected_abort {
                return Err(BackendError::CommandFailed {
                    program: self.program().to_owned(),
                    exit_code: out.exit_code,
                    stderr: first_non_empty(&out.stderr, &out.stdout),
                });
            }
        }
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let args = self.build_mutating_args(op, false)?;
        let _out = run_checked(self.runner, self.program(), &args, true)?;
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }
}

fn parse_dnf_search(stdout: &str) -> Vec<PackageSummary> {
    let mut results = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('=')
            || line.starts_with("Matched fields:")
            || line.starts_with("No matches")
        {
            continue;
        }
        let parsed = line.split_once(" : ").or_else(|| line.split_once('\t'));
        if let Some((pkg_token, summary)) = parsed {
            let name = strip_rpm_arch(pkg_token.trim());
            results.push(PackageSummary {
                name,
                version: None,
                source: "native".to_owned(),
                installed: false,
                summary: Some(summary.trim().to_owned()),
            });
        }
    }
    results
}

fn parse_dnf_info(stdout: &str) -> Option<PackageDetails> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;

    for line in stdout.lines() {
        if let Some((raw_k, raw_v)) = line.split_once(':') {
            let key = raw_k.trim().to_ascii_lowercase();
            if !key.is_empty() && !key.contains(' ') {
                let val = raw_v.trim().to_owned();
                fields.insert(key.clone(), val);
                last_key = Some(key);
                continue;
            }
        }
        if line.starts_with(' ') {
            if let Some(ref key) = last_key {
                if let Some(existing) = fields.get_mut(key) {
                    let cont = line.trim();
                    if !cont.is_empty() {
                        if !existing.is_empty() {
                            existing.push(' ');
                        }
                        existing.push_str(cont);
                    }
                }
            }
        }
    }

    let name = fields.get("name")?.clone();
    let version = fields.get("version").cloned().unwrap_or_default();
    let repo = fields.get("repository").cloned();
    let installed = repo
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case("@System") || r.starts_with('@'));

    Some(PackageDetails {
        name,
        version,
        source: "native".to_owned(),
        installed,
        summary: fields.get("summary").cloned(),
        description: fields.get("description").cloned(),
        arch: fields.get("architecture").cloned(),
        repo,
        license: fields.get("license").cloned(),
    })
}

fn parse_dnf_package_table(stdout: &str, installed: bool) -> Vec<PackageSummary> {
    let mut items = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("Installed packages")
            || line.starts_with("Available packages")
            || line.starts_with("Last metadata")
        {
            continue;
        }
        let mut cols = line.split_whitespace();
        let (Some(pkg_token), Some(version)) = (cols.next(), cols.next()) else {
            continue;
        };
        items.push(PackageSummary {
            name: strip_rpm_arch(pkg_token),
            version: Some(version.to_owned()),
            source: "native".to_owned(),
            installed,
            summary: None,
        });
    }
    items
}

fn parse_dnf_repolist(stdout: &str) -> Vec<RepoSource> {
    let mut repos = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("repo id") {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let id = cols[0].to_owned();
        let last = cols[cols.len() - 1];
        let (enabled, name_end) = if last.eq_ignore_ascii_case("disabled") {
            (false, cols.len() - 1)
        } else if last.eq_ignore_ascii_case("enabled") {
            (true, cols.len() - 1)
        } else {
            (true, cols.len())
        };
        let name = if name_end > 1 {
            cols[1..name_end].join(" ")
        } else {
            id.clone()
        };
        repos.push(RepoSource {
            id,
            name,
            enabled,
            uri: None,
        });
    }
    repos
}

fn parse_dnf_history(stdout: &str) -> Vec<HistoryRecord> {
    let mut entries = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("ID") || line.starts_with('-') {
            continue;
        }
        if line.contains('|') {
            let cols: Vec<&str> = line.split('|').map(str::trim).collect();
            if cols.len() >= 3 && cols[0].chars().all(|c| c.is_ascii_digit()) {
                entries.push(HistoryRecord {
                    id: cols[0].to_owned(),
                    command: cols[1].to_owned(),
                    timestamp: Some(cols[2].to_owned()),
                    summary: cols.get(4).map(|s| (*s).to_owned()),
                });
            }
            continue;
        }
        let mut cols = line.split_whitespace();
        let (Some(id), Some(cmd)) = (cols.next(), cols.next()) else {
            continue;
        };
        if id.chars().all(|c| c.is_ascii_digit()) {
            let rest: Vec<&str> = cols.collect();
            entries.push(HistoryRecord {
                id: id.to_owned(),
                command: cmd.to_owned(),
                timestamp: rest.first().map(|s| (*s).to_owned()),
                summary: None,
            });
        }
    }
    entries
}
