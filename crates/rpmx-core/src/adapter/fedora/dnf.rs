//! Fedora mutable package adapter (`dnf` and `dnf5`).

use std::collections::{BTreeMap, HashSet};

use crate::adapter::dnf_solver::{
    DnfRemovePlan, format_dnf_remove_summary, parse_dnf_remove_output, parse_dnf_userinstalled,
};
use crate::adapter::protection::{ensure_all_unprotected, ensure_cascade_unprotected};
use crate::adapter::{
    ActionOutcome, BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter,
    HistoryRecord, ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, is_hms_time,
    is_iso_date, looks_like_not_found, op_action_and_changes, query_rpm_whatprovides,
    redacted_first_non_empty, reject_delete_data_if_requested, run_checked, strip_rpm_arch,
    validate_non_flag, validate_op, validate_query,
};
use crate::distro::PackageManager;
use crate::events::PlannedChange;

/// Adapter for Fedora `dnf` (dnf4) and `dnf5`.
pub struct DnfAdapter<'r> {
    use_dnf5: bool,
    max_parallel_downloads: Option<u8>,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> DnfAdapter<'r> {
    /// Creates a Fedora DNF (`dnf4` or `dnf5`) adapter backed by `runner`.
    #[must_use]
    pub const fn new(use_dnf5: bool, runner: &'r dyn CommandRunner) -> Self {
        Self {
            use_dnf5,
            max_parallel_downloads: None,
            offline: false,
            runner,
        }
    }

    /// Configures Fedora `--setopt=max_parallel_downloads=<N>` (`1..=20`) for downloads.
    #[must_use]
    pub const fn with_parallel_downloads(mut self, n: u8) -> Self {
        self.max_parallel_downloads = Some(if n == 0 {
            1
        } else if n > 20 {
            20
        } else {
            n
        });
        self
    }

    /// Enables offline cache-only (`-C`) query behavior and local RPM DB fallback.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    fn query_args(&self, base: &[&str]) -> Vec<String> {
        let mut args = Vec::with_capacity(base.len() + usize::from(self.offline));
        if self.offline {
            args.push("-C".to_owned());
        }
        args.extend(base.iter().map(|s| (*s).to_owned()));
        args
    }

    const fn program(&self) -> &'static str {
        if self.use_dnf5 { "dnf5" } else { "dnf" }
    }

    fn try_offline_provides(
        &self,
        target: &str,
    ) -> Result<Option<Vec<PackageSummary>>, BackendError> {
        if !self.offline {
            let cached = self.runner.run(&CommandRequest {
                program: self.program().to_owned(),
                args: vec![
                    "-C".to_owned(),
                    "provides".to_owned(),
                    "-q".to_owned(),
                    target.to_owned(),
                ],
                elevate: false,
            })?;
            if cached.exit_code == 0 {
                return Ok(Some(parse_dnf_provides(&cached.stdout)));
            }
        }
        Ok(query_rpm_whatprovides(self.runner, target))
    }

    fn handles_provides_error(
        &self,
        out: &CommandOutput,
        target: &str,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        let (combined, detail) = redacted_combined_output(out);
        if (self.offline || looks_like_metadata_offline_error(&combined))
            && let Some(items) = self.try_offline_provides(target)?
        {
            return Ok(items);
        }
        if looks_like_not_found(&combined) {
            return Ok(Vec::new());
        }
        Err(BackendError::CommandFailed {
            program: self.program().to_owned(),
            exit_code: out.exit_code,
            stderr: detail,
        })
    }

    fn build_source_add_args(
        &self,
        name: &str,
        uri: Option<&str>,
        dry_run: bool,
    ) -> Result<Vec<String>, BackendError> {
        validate_dnf_repo_id(name)?;
        let target_uri = uri.ok_or_else(|| {
            BackendError::UnsupportedOp("adding a Fedora repo requires a URI".to_owned())
        })?;
        validate_dnf_repo_uri(target_uri)?;
        if dry_run {
            return Ok(vec![
                "repolist".to_owned(),
                "--all".to_owned(),
                "-q".to_owned(),
            ]);
        }
        if !self.use_dnf5 {
            return Ok(vec![
                "config-manager".to_owned(),
                "--add-repo".to_owned(),
                target_uri.to_owned(),
            ]);
        }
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
        Ok(vec![
            "config-manager".to_owned(),
            "addrepo".to_owned(),
            format!("--id={name}"),
            format!("--set=baseurl={target_uri}"),
        ])
    }

    fn build_source_disable_args(
        &self,
        name: &str,
        dry_run: bool,
    ) -> Result<Vec<String>, BackendError> {
        validate_dnf_repo_id(name)?;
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
        Ok(vec![
            "config-manager".to_owned(),
            "--set-disabled".to_owned(),
            name.to_owned(),
        ])
    }

    fn build_mutating_args(
        &self,
        op: &MutatingOp,
        dry_run: bool,
    ) -> Result<Vec<String>, BackendError> {
        let confirm_flag = if dry_run { "--assumeno" } else { "-y" };
        let mut prefix_opts = self.parallel_prefix_opts(op);
        let args = match op {
            MutatingOp::Install { target } => vec!["install", confirm_flag, target.as_str()],
            MutatingOp::Remove { pkg, .. } => vec!["remove", confirm_flag, pkg.as_str()],
            MutatingOp::Update { pkg: Some(pkg) } => vec!["upgrade", confirm_flag, pkg.as_str()],
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                vec!["upgrade", confirm_flag]
            }
            MutatingOp::SourceAdd { name, uri } => {
                return self.build_source_add_args(name, uri.as_deref(), dry_run);
            }
            MutatingOp::SourceRemove { name } | MutatingOp::SourceDisable { name } => {
                return self.build_source_disable_args(name, dry_run);
            }
            MutatingOp::Rollback { tx_id } => {
                return Ok(build_dnf_rollback_args(tx_id.as_deref(), confirm_flag));
            }
        };
        prefix_opts.extend(args.into_iter().map(str::to_owned));
        Ok(prefix_opts)
    }

    fn parallel_prefix_opts(&self, op: &MutatingOp) -> Vec<String> {
        if let Some(parallel) = self.max_parallel_downloads.filter(|n| *n > 0)
            && matches!(
                op,
                MutatingOp::Install { .. } | MutatingOp::Update { .. } | MutatingOp::Upgrade
            )
        {
            return vec![format!("--setopt=max_parallel_downloads={parallel}")];
        }
        Vec::new()
    }

    fn run_remove_solver_preview(&self, pkgs: &[String]) -> Result<DnfRemovePlan, BackendError> {
        validate_dnf_remove_targets(pkgs)?;
        let mut args = vec!["remove".to_owned(), "--assumeno".to_owned()];
        args.extend(pkgs.iter().cloned());
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        let (combined, detail) = redacted_combined_output(&out);
        ensure_remove_matched_str(&combined, &detail)?;
        check_dnf_plan_status(self.program(), &out, &combined, &detail)?;
        parse_remove_preview_output(pkgs, &out)
    }

    fn run_autoremove_preview(&self) -> Result<(DnfRemovePlan, ActionOutcome), BackendError> {
        let args = vec!["autoremove".to_owned(), "--assumeno".to_owned()];
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        let (combined, detail) = redacted_combined_output(&out);
        check_dnf_plan_status(self.program(), &out, &combined, &detail)?;
        let mut parsed = parse_dnf_remove_output(&out.stdout);
        if parsed.changes.is_empty() && !out.stderr.trim().is_empty() {
            parsed = parse_dnf_remove_output(&out.stderr);
        }
        ensure_cascade_unprotected(&[], &parsed.changes)?;
        if parsed.changes.is_empty() {
            return Ok((
                parsed,
                ActionOutcome {
                    staged: false,
                    reboot_required: false,
                    summary: "No unused dependencies to remove".to_owned(),
                    changes: Vec::new(),
                },
            ));
        }
        let summary = format_dnf_autoremove_summary(&parsed);
        let outcome = ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes: parsed.changes.clone(),
        };
        Ok((parsed, outcome))
    }

    fn enrich_search_verified(&self, results: &mut [PackageSummary]) -> Result<(), BackendError> {
        let names = collect_unique_valid_package_names(results);
        if names.is_empty() {
            return Ok(());
        }

        let mut status_by_name: BTreeMap<String, Option<bool>> = BTreeMap::new();
        for chunk in names.chunks(250) {
            let mut args = self.query_args(&["repoquery", "-q", "--qf", "%{name}\t%{repoid}\n"]);
            args.push("--".to_owned());
            args.extend(chunk.iter().cloned());
            let out = match self.runner.run(&CommandRequest {
                program: self.program().to_owned(),
                args,
                elevate: false,
            }) {
                Ok(out) if out.exit_code == 0 => out,
                Err(BackendError::Cancelled(msg)) => return Err(BackendError::Cancelled(msg)),
                Ok(_) | Err(_) => break,
            };
            ingest_repoquery_verified_lines(&out.stdout, &mut status_by_name);
        }

        for item in results.iter_mut() {
            if let Some(&verified) = status_by_name.get(&item.name) {
                item.verified = verified;
            }
        }
        Ok(())
    }
}

fn collect_unique_valid_package_names(results: &[PackageSummary]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for item in results {
        if validate_non_flag(&item.name, "package name").is_ok() && seen.insert(item.name.clone()) {
            names.push(item.name.clone());
        }
    }
    names
}

fn ingest_repoquery_verified_lines(
    stdout: &str,
    status_by_name: &mut BTreeMap<String, Option<bool>>,
) {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((raw_name, raw_repoid)) = trimmed
            .split_once('\t')
            .or_else(|| trimmed.split_once("\\t"))
        else {
            continue;
        };
        let name = strip_rpm_arch(raw_name.trim());
        if name.is_empty() {
            continue;
        }
        let classified = classify_fedora_repoid(raw_repoid);
        merge_verified_status(status_by_name.entry(name).or_insert(None), classified);
    }
}

fn validate_dnf_repo_id(name: &str) -> Result<(), BackendError> {
    let valid_chars = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'));
    if name.is_empty() || name.len() > 128 || name.starts_with(['-', '.']) || !valid_chars {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Fedora repository ID `{name}`"
        )));
    }
    Ok(())
}

fn validate_dnf_repo_uri(uri: &str) -> Result<(), BackendError> {
    validate_non_flag(uri, "source URI")?;
    if uri.chars().any(char::is_whitespace) {
        return Err(BackendError::UnsupportedOp(
            "source URI must not contain whitespace".to_owned(),
        ));
    }
    Ok(())
}

fn classify_fedora_repoid(repoid: &str) -> Option<bool> {
    let trimmed = repoid.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_official = matches!(
        lower.as_str(),
        "fedora"
            | "updates"
            | "updates-testing"
            | "fedora-cisco-openh264"
            | "fedora-modular"
            | "updates-modular"
            | "updates-testing-modular"
            | "rawhide"
            | "rawhide-modular"
    );
    Some(is_official)
}

fn merge_verified_status(slot: &mut Option<bool>, next: Option<bool>) {
    match (*slot, next) {
        (Some(false), _) | (_, Some(false)) => *slot = Some(false),
        (None, Some(true)) => *slot = Some(true),
        _ => {}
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
        validate_query(query)?;
        let args = self.query_args(&["search", "-q", query]);
        let out = run_checked(self.runner, self.program(), &args, false)?;
        let mut results = parse_dnf_search(&out.stdout);
        if !results.is_empty() {
            self.enrich_search_verified(&mut results)?;
        }
        Ok(results)
    }

    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_non_flag(target, "provides target")?;
        let args = self.query_args(&["provides", "-q", target]);
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        if out.exit_code == 0 {
            return Ok(parse_dnf_provides(&out.stdout));
        }
        self.handles_provides_error(&out, target)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "package name")?;
        let args = self.query_args(&["info", "-q", pkg]);
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        if out.exit_code != 0 {
            let (combined, detail) = redacted_combined_output(&out);
            // `dnf5 info -q` exits 1 with empty output when no package matches.
            if (out.exit_code == 1 && detail.is_empty()) || looks_like_not_found(&combined) {
                return Err(BackendError::NotFound(pkg.to_owned()));
            }
            return Err(BackendError::CommandFailed {
                program: self.program().to_owned(),
                exit_code: out.exit_code,
                stderr: detail,
            });
        }
        parse_dnf_info(&out.stdout).ok_or_else(|| BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => {
                let args = self.query_args(&["list", "--installed", "-q"]);
                let out = run_checked(self.runner, self.program(), &args, false)?;
                Ok(parse_dnf_package_table(&out.stdout, true))
            }
            ListFilter::Updates => {
                let args = self.query_args(&["check-update", "-q"]);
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
                    stderr: redacted_first_non_empty(&out.stderr, &out.stdout),
                })
            }
        }
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let args = self.query_args(&["repolist", "--all", "-q"]);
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
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.plan_remove_many(std::slice::from_ref(pkg));
        }
        let args = self.build_mutating_args(op, true)?;
        let out = self.runner.run(&CommandRequest {
            program: self.program().to_owned(),
            args,
            elevate: false,
        })?;
        let (combined, detail) = redacted_combined_output(&out);
        check_dnf_plan_status(self.program(), &out, &combined, &detail)?;
        Ok(dnf_outcome(op))
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.apply_remove_many(std::slice::from_ref(pkg));
        }
        let args = self.build_mutating_args(op, false)?;
        let _ = run_checked(self.runner, self.program(), &args, true)?;
        Ok(dnf_outcome(op))
    }

    fn user_installed_packages(&self) -> Option<HashSet<String>> {
        let args = self.query_args(&["repoquery", "--userinstalled", "--qf", "%{name}\n"]);
        let out = self
            .runner
            .run(&CommandRequest {
                program: self.program().to_owned(),
                args,
                elevate: false,
            })
            .ok()?;
        if out.exit_code != 0 {
            return None;
        }
        parse_dnf_userinstalled(&out.stdout)
    }

    fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        let plan = self.run_remove_solver_preview(pkgs)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format_dnf_remove_summary(pkgs, &plan),
            changes: plan.changes,
        })
    }

    fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        let plan = self.run_remove_solver_preview(pkgs)?;
        let mut args = vec!["remove".to_owned(), "-y".to_owned()];
        args.extend(pkgs.iter().cloned());
        let out = run_checked(self.runner, self.program(), &args, true)?;
        let (combined, detail) = redacted_combined_output(&out);
        ensure_remove_matched_str(&combined, &detail)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format_dnf_remove_summary(pkgs, &plan),
            changes: plan.changes,
        })
    }

    fn plan_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        let (_, outcome) = self.run_autoremove_preview()?;
        Ok(outcome)
    }

    fn apply_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        let (plan, outcome) = self.run_autoremove_preview()?;
        if outcome.changes.is_empty() {
            return Ok(outcome);
        }
        let args = vec!["autoremove".to_owned(), "-y".to_owned()];
        let _ = run_checked(self.runner, self.program(), &args, true)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format_dnf_autoremove_summary(&plan),
            changes: plan.changes,
        })
    }
}

fn build_dnf_rollback_args(tx_id: Option<&str>, confirm_flag: &str) -> Vec<String> {
    let id = tx_id.unwrap_or("last");
    vec![
        "history".to_owned(),
        "rollback".to_owned(),
        confirm_flag.to_owned(),
        id.to_owned(),
    ]
}

fn parse_remove_preview_output(
    pkgs: &[String],
    out: &CommandOutput,
) -> Result<DnfRemovePlan, BackendError> {
    let mut parsed = parse_dnf_remove_output(&out.stdout);
    if parsed.changes.is_empty() && !out.stderr.trim().is_empty() {
        parsed = parse_dnf_remove_output(&out.stderr);
    }
    if parsed.changes.is_empty() {
        parsed.changes = fallback_remove_changes(pkgs);
    } else {
        ensure_cascade_unprotected(pkgs, &parsed.changes)?;
    }
    Ok(parsed)
}

fn validate_dnf_remove_targets(pkgs: &[String]) -> Result<(), BackendError> {
    if pkgs.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "remove requires at least one package name".to_owned(),
        ));
    }
    for pkg in pkgs {
        validate_non_flag(pkg, "package name")?;
    }
    ensure_all_unprotected(pkgs)
}

fn fallback_remove_changes(pkgs: &[String]) -> Vec<PlannedChange> {
    pkgs.iter()
        .map(|name| PlannedChange {
            action: "remove".to_owned(),
            name: name.clone(),
            version: None,
            source: "native".to_owned(),
        })
        .collect()
}

fn format_dnf_autoremove_summary(plan: &DnfRemovePlan) -> String {
    let base = format!("Remove {} unused dependencies", plan.changes.len());
    match &plan.freed_space {
        Some(space) => format!("{base} (frees {space})"),
        None => base,
    }
}

fn check_dnf_plan_status(
    program: &str,
    out: &CommandOutput,
    combined: &str,
    detail: &str,
) -> Result<(), BackendError> {
    if out.exit_code == 0 {
        return Ok(());
    }
    if looks_like_not_found(combined) {
        return Err(BackendError::NotFound(detail.to_owned()));
    }
    // `dnf --assumeno` normally exits 1 when aborting at the confirmation prompt.
    if out.exit_code == 1 && is_expected_dnf_dry_run_abort(combined) {
        return Ok(());
    }
    Err(BackendError::CommandFailed {
        program: program.to_owned(),
        exit_code: out.exit_code,
        stderr: detail.to_owned(),
    })
}

fn ensure_remove_matched_str(
    lower_combined: &str,
    redacted_detail: &str,
) -> Result<(), BackendError> {
    if lower_combined.contains("no packages to remove") {
        return Err(BackendError::NotFound(redacted_detail.to_owned()));
    }
    Ok(())
}

fn redacted_combined_output(out: &CommandOutput) -> (String, String) {
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    let detail = redacted_first_non_empty(&out.stderr, &out.stdout);
    (combined, detail)
}

fn is_expected_dnf_dry_run_abort(lower_combined: &str) -> bool {
    [
        "aborted",
        "installing:",
        "removing:",
        "removing dependent packages:",
        "removing unused dependencies:",
        "upgrading:",
        "transaction summary",
    ]
    .iter()
    .any(|phrase| lower_combined.contains(phrase))
}

fn dnf_outcome(op: &MutatingOp) -> ActionOutcome {
    let (_action, summary, changes) = op_action_and_changes(op, "native");
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

fn parse_dnf_search(stdout: &str) -> Vec<PackageSummary> {
    let mut seen = HashSet::new();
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
            if seen.insert(name.clone()) {
                results.push(PackageSummary {
                    name,
                    version: None,
                    source: "native".to_owned(),
                    installed: false,
                    summary: Some(summary.trim().to_owned()),
                    verified: None,
                    scope: None,
                });
            }
        }
    }
    results
}

fn parse_dnf_provides(stdout: &str) -> Vec<PackageSummary> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in stdout.lines() {
        if raw_line.starts_with(' ') || raw_line.trim().is_empty() {
            continue;
        }
        let Some((lhs, summary)) = raw_line.split_once(" : ") else {
            continue;
        };
        let key = lhs.trim();
        if matches!(
            key.to_ascii_lowercase().as_str(),
            "repo" | "matched from" | "filename" | "provide" | "other"
        ) {
            continue;
        }
        let without_arch = strip_rpm_arch(key);
        let (name, version) = split_rpm_nvra(&without_arch);
        if seen.insert((name.clone(), version.clone())) {
            results.push(PackageSummary {
                name,
                version,
                source: "native".to_owned(),
                installed: false,
                summary: Some(summary.trim().to_owned()),
                verified: None,
                scope: None,
            });
        }
    }
    results
}

fn split_rpm_nvra(nevra: &str) -> (String, Option<String>) {
    if let Some((nv, rel)) = nevra.rsplit_once('-')
        && let Some((name, ver)) = nv.rsplit_once('-')
        && ver.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return (name.to_owned(), Some(format!("{ver}-{rel}")));
    }
    (nevra.to_owned(), None)
}

fn append_dnf_continuation(
    fields: &mut BTreeMap<String, String>,
    last_key: Option<&str>,
    trimmed: &str,
) {
    let Some(key) = last_key else {
        return;
    };
    let Some(existing) = fields.get_mut(key) else {
        return;
    };
    let cont = trimmed.strip_prefix(':').map_or(trimmed, str::trim);
    if cont.is_empty() {
        return;
    }
    if !existing.is_empty() {
        existing.push(' ');
    }
    existing.push_str(cont);
}

fn classify_dnf_section_header(trimmed: &str) -> Option<bool> {
    if trimmed.eq_ignore_ascii_case("installed packages") {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("available packages") {
        Some(false)
    } else {
        None
    }
}

fn collect_dnf_info_line(
    raw_line: &str,
    fields: &mut BTreeMap<String, String>,
    last_key: &mut Option<String>,
    section_installed: &mut Option<bool>,
) -> bool {
    let trimmed = raw_line.trim();
    if let Some(is_inst) = classify_dnf_section_header(trimmed) {
        if fields.contains_key("name") {
            return false;
        }
        *section_installed = Some(is_inst);
        *last_key = None;
        return true;
    }
    if raw_line.starts_with(' ') {
        append_dnf_continuation(fields, last_key.as_deref(), trimmed);
        return true;
    }
    if let Some((raw_k, raw_v)) = raw_line.split_once(':') {
        let key = raw_k.trim().to_ascii_lowercase();
        if key == "name" && fields.contains_key("name") {
            return false;
        }
        if !key.is_empty() {
            fields.insert(key.clone(), raw_v.trim().to_owned());
            *last_key = Some(key);
        }
    }
    true
}

fn collect_dnf_info_fields(stdout: &str) -> (BTreeMap<String, String>, Option<bool>) {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    let mut section_installed: Option<bool> = None;

    for raw_line in stdout.lines() {
        if !collect_dnf_info_line(raw_line, &mut fields, &mut last_key, &mut section_installed) {
            break;
        }
    }
    (fields, section_installed)
}

fn parse_dnf_info(stdout: &str) -> Option<PackageDetails> {
    let (fields, section_installed) = collect_dnf_info_fields(stdout);

    let name = fields.get("name")?.clone();
    let base_ver = fields.get("version").cloned().unwrap_or_default();
    let version = match fields.get("release") {
        Some(rel) if !rel.is_empty() => format!("{base_ver}-{rel}"),
        _ => base_ver,
    };
    let repo = fields
        .get("repository")
        .or_else(|| fields.get("from repository"))
        .cloned();
    let installed = section_installed.unwrap_or_else(|| {
        repo.as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("@System") || r.starts_with('@'))
    });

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
            verified: None,
            scope: None,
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
            source: Some("native".to_owned()),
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
                let tx_id = cols[0].to_owned();
                entries.push(HistoryRecord {
                    id: tx_id.clone(),
                    command: cols[1].to_owned(),
                    timestamp: Some(cols[2].to_owned()),
                    summary: cols.get(4).map(|s| (*s).to_owned()),
                    source: Some("dnf".to_owned()),
                    rollback_id: Some(tx_id),
                });
            }
            continue;
        }
        if let Some(record) = parse_dnf5_history_row(line) {
            entries.push(record);
        }
    }
    entries
}

fn parse_dnf5_history_row(line: &str) -> Option<HistoryRecord> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 2 || !tokens[0].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let id = tokens[0].to_owned();
    let ts_pos = (1..tokens.len().saturating_sub(1))
        .find(|&idx| is_iso_date(tokens[idx]) && is_hms_time(tokens[idx + 1]));

    if let Some(pos) = ts_pos {
        let command = tokens[1..pos].join(" ");
        let timestamp = format!("{} {}", tokens[pos], tokens[pos + 1]);
        let tail = &tokens[pos + 2..];
        let summary = (!tail.is_empty()).then(|| tail.join(" "));
        return Some(HistoryRecord {
            id: id.clone(),
            timestamp: Some(timestamp),
            command,
            summary,
            source: Some("dnf".to_owned()),
            rollback_id: Some(id),
        });
    }

    Some(HistoryRecord {
        id: id.clone(),
        timestamp: tokens.get(2).map(|s| (*s).to_owned()),
        command: tokens[1].to_owned(),
        summary: None,
        source: Some("dnf".to_owned()),
        rollback_id: Some(id),
    })
}

fn looks_like_metadata_offline_error(lower_combined: &str) -> bool {
    [
        "failed to download metadata",
        "cache-only enabled",
        "cannot prepare internal mirrorlist",
        "could not resolve host",
        "download failed: curl error",
    ]
    .iter()
    .any(|phrase| lower_combined.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::CommandOutput;

    struct StubRunner {
        output: CommandOutput,
    }

    impl CommandRunner for StubRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Ok(self.output.clone())
        }
    }

    #[test]
    fn validate_dnf_repo_id_enforces_length_prefix_and_charset() {
        assert!(validate_dnf_repo_id("").is_err());
        assert!(validate_dnf_repo_id(&"a".repeat(128)).is_ok());
        assert!(validate_dnf_repo_id(&"a".repeat(129)).is_err());
        assert!(validate_dnf_repo_id("-repo").is_err());
        assert!(validate_dnf_repo_id(".repo").is_err());
        assert!(validate_dnf_repo_id("fedora_41-updates.1").is_ok());
        assert!(validate_dnf_repo_id("copr:copr.fedorainfracloud.org:atim:lazygit").is_ok());
        assert!(validate_dnf_repo_id("bad/id").is_err());
        assert!(validate_dnf_repo_id("bad=1").is_err());
    }

    #[test]
    fn plan_handles_no_packages_to_remove_and_expected_exit_1_aborts() {
        let remove_op = MutatingOp::Remove {
            pkg: "demo".to_owned(),
            delete_data: false,
        };
        let install_op = MutatingOp::Install {
            target: "demo".to_owned(),
        };
        let no_rm = StubRunner {
            output: CommandOutput {
                exit_code: 0,
                stdout: "No packages to remove".to_owned(),
                stderr: String::new(),
            },
        };
        let adapter = DnfAdapter::new(true, &no_rm);
        assert!(matches!(
            adapter.plan(&remove_op),
            Err(BackendError::NotFound(_))
        ));
        assert!(adapter.plan(&install_op).is_ok());

        for phrase in [
            "Operation aborted.",
            "Installing:",
            "Removing:",
            "Upgrading:",
            "Transaction Summary",
        ] {
            let runner = StubRunner {
                output: CommandOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: phrase.to_owned(),
                },
            };
            assert!(
                DnfAdapter::new(true, &runner).plan(&install_op).is_ok(),
                "expected exit 1 with {phrase:?} to be treated as expected abort"
            );
        }
    }

    #[test]
    fn plan_rejects_exit_2_abort_and_unrelated_exit_1_failures() {
        let install_op = MutatingOp::Install {
            target: "demo".to_owned(),
        };
        let exit2 = StubRunner {
            output: CommandOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "Operation aborted.".to_owned(),
            },
        };
        assert!(matches!(
            DnfAdapter::new(true, &exit2).plan(&install_op),
            Err(BackendError::CommandFailed { exit_code: 2, .. })
        ));
        let other = StubRunner {
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Fatal repository failure".to_owned(),
            },
        };
        assert!(matches!(
            DnfAdapter::new(true, &other).plan(&install_op),
            Err(BackendError::CommandFailed { exit_code: 1, .. })
        ));
    }

    #[test]
    fn apply_maps_no_packages_to_remove_only_for_remove_op() {
        let runner = StubRunner {
            output: CommandOutput {
                exit_code: 0,
                stdout: "No packages to remove".to_owned(),
                stderr: String::new(),
            },
        };
        let adapter = DnfAdapter::new(true, &runner);
        assert!(matches!(
            adapter.apply(&MutatingOp::Remove {
                pkg: "demo".to_owned(),
                delete_data: false,
            }),
            Err(BackendError::NotFound(_))
        ));
        assert!(
            adapter
                .apply(&MutatingOp::Install {
                    target: "demo".to_owned(),
                })
                .is_ok()
        );

        let dnf4_args = DnfAdapter::new(false, &runner)
            .build_source_add_args("r", Some("https://example.org/r.repo"), false)
            .expect("dnf4 source add");
        assert_eq!(
            dnf4_args,
            vec!["config-manager", "--add-repo", "https://example.org/r.repo"]
        );

        let fail_runner = StubRunner {
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "err".to_owned(),
            },
        };
        let mut results = vec![
            PackageSummary {
                name: "okpkg".to_owned(),
                version: None,
                source: "native".to_owned(),
                installed: false,
                summary: None,
                verified: None,
                scope: None,
            },
            PackageSummary {
                name: "-flagpkg".to_owned(),
                version: None,
                source: "native".to_owned(),
                installed: false,
                summary: None,
                verified: None,
                scope: None,
            },
        ];
        DnfAdapter::new(true, &fail_runner)
            .enrich_search_verified(&mut results)
            .expect("non-zero repoquery does not abort search");
        assert_eq!(results[0].verified, None);

        let non_zero_with_lines = StubRunner {
            output: CommandOutput {
                exit_code: 1,
                stdout: "okpkg\tfedora\n".to_owned(),
                stderr: "err".to_owned(),
            },
        };
        DnfAdapter::new(true, &non_zero_with_lines)
            .enrich_search_verified(&mut results)
            .expect("non-zero repoquery ignores stdout");
        assert_eq!(results[0].verified, None);

        let mut dup_results = results.clone();
        dup_results.push(PackageSummary {
            name: "okpkg".to_owned(),
            version: None,
            source: "native".to_owned(),
            installed: false,
            summary: None,
            verified: None,
            scope: None,
        });
        assert_eq!(
            collect_unique_valid_package_names(&dup_results),
            vec!["okpkg".to_owned()]
        );
    }

    struct DnfSeqRunner(std::cell::RefCell<std::collections::VecDeque<CommandOutput>>);

    impl DnfSeqRunner {
        fn new(items: Vec<CommandOutput>) -> Self {
            Self(std::cell::RefCell::new(items.into()))
        }
    }

    impl CommandRunner for DnfSeqRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Ok(self.0.borrow_mut().pop_front().unwrap_or(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
        }
    }

    fn dnf_cmd_out(exit_code: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            exit_code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    #[test]
    fn dnf_parallel_bounds_and_rollback_args_cover_dnf4_and_dnf5() {
        let runner = DnfSeqRunner::new(vec![]);
        for (input, expected) in [(0, 1), (99, 20), (8, 8)] {
            assert_eq!(
                DnfAdapter::new(true, &runner)
                    .with_parallel_downloads(input)
                    .max_parallel_downloads,
                Some(expected)
            );
        }
        let dnf5 = DnfAdapter::new(true, &runner);
        assert_eq!(
            dnf5.build_mutating_args(
                &MutatingOp::Rollback {
                    tx_id: Some("12".into())
                },
                false
            )
            .unwrap(),
            vec!["history", "rollback", "-y", "12"]
        );
        let mut zero_bypass = DnfAdapter::new(true, &runner);
        zero_bypass.max_parallel_downloads = Some(0);
        assert_eq!(
            zero_bypass.parallel_prefix_opts(&MutatingOp::Install {
                target: "fd".into()
            }),
            Vec::<String>::new()
        );
        assert_eq!(
            zero_bypass
                .build_mutating_args(
                    &MutatingOp::Install {
                        target: "fd".into()
                    },
                    false
                )
                .unwrap(),
            vec!["install", "-y", "fd"]
        );
    }

    #[test]
    fn dnf_source_args_cover_dnf4_and_dnf5() {
        let runner = DnfSeqRunner::new(vec![]);
        let dnf5 = DnfAdapter::new(true, &runner);
        assert!(dnf5.build_source_add_args("r", None, false).is_err());
        assert_eq!(
            dnf5.build_source_add_args("r", Some("https://e.org/r.repo"), true)
                .unwrap(),
            vec!["repolist", "--all", "-q"]
        );
        assert_eq!(
            dnf5.build_source_add_args("r", Some("https://e.org/r.repo"), false)
                .unwrap(),
            vec![
                "config-manager",
                "addrepo",
                "--from-repofile=https://e.org/r.repo"
            ]
        );
        assert_eq!(
            dnf5.build_source_add_args("r", Some("https://e.org/repo/"), false)
                .unwrap(),
            vec![
                "config-manager",
                "addrepo",
                "--id=r",
                "--set=baseurl=https://e.org/repo/"
            ]
        );
        assert_eq!(
            dnf5.build_source_disable_args("r", true).unwrap(),
            vec!["repolist", "--all", "-q"]
        );
        assert_eq!(
            dnf5.build_source_disable_args("r", false).unwrap(),
            vec!["config-manager", "setopt", "r.enabled=0"]
        );
        let dnf4 = DnfAdapter::new(false, &runner);
        assert_eq!(
            dnf4.build_source_disable_args("r", false).unwrap(),
            vec!["config-manager", "--set-disabled", "r"]
        );
    }

    #[test]
    fn dnf_provides_covers_offline_cache_rpm_fallback_and_errors() {
        let provides_runner = DnfSeqRunner::new(vec![
            dnf_cmd_out(1, "", "Cannot prepare internal mirrorlist"),
            dnf_cmd_out(0, "ripgrep-0:14.1.0-1.fc41.x86_64 : search", ""),
            dnf_cmd_out(1, "", "Cache-only enabled but no cache"),
            dnf_cmd_out(1, "", ""),
            dnf_cmd_out(0, "bash\n", ""),
            dnf_cmd_out(1, "", "No matches found"),
            dnf_cmd_out(2, "", "Database locked"),
        ]);
        let p_adapter = DnfAdapter::new(true, &provides_runner);
        assert_eq!(p_adapter.search_provides("/usr/bin/rg").unwrap().len(), 1);
        assert_eq!(
            p_adapter.search_provides("/bin/sh").unwrap()[0].name,
            "bash"
        );
        assert_eq!(p_adapter.search_provides("missing").unwrap(), Vec::new());
        assert!(matches!(
            p_adapter.search_provides("err"),
            Err(BackendError::CommandFailed { exit_code: 2, .. })
        ));
    }

    #[test]
    fn dnf_info_and_updates_cover_edge_branches() {
        let list_runner = DnfSeqRunner::new(vec![
            dnf_cmd_out(1, "", ""),
            dnf_cmd_out(2, "", "fatal"),
            dnf_cmd_out(0, "", ""),
            dnf_cmd_out(100, "bat.x86_64 0.25.0-1.fc41 updates\n", ""),
            dnf_cmd_out(1, "", "bad check-update"),
        ]);
        let l_adapter = DnfAdapter::new(true, &list_runner).with_offline(true);
        assert!(matches!(
            l_adapter.info("nope"),
            Err(BackendError::NotFound(_))
        ));
        assert!(matches!(
            l_adapter.info("err"),
            Err(BackendError::CommandFailed { exit_code: 2, .. })
        ));
        assert_eq!(l_adapter.list(ListFilter::Updates).unwrap(), Vec::new());
        assert_eq!(l_adapter.list(ListFilter::Updates).unwrap()[0].name, "bat");
        assert!(matches!(
            l_adapter.list(ListFilter::Updates),
            Err(BackendError::CommandFailed { exit_code: 1, .. })
        ));
    }

    #[test]
    fn dnf_repolist_and_history_parsers_cover_edges() {
        let repos = parse_dnf_repolist(
            "repo id repo name status\nupdates Fedora Updates enabled\ndisabled_r Disabled Repo disabled\nsingleton\n",
        );
        assert_eq!(repos.len(), 2);
        assert!(repos[0].enabled);
        assert!(!repos[1].enabled);

        let hist = parse_dnf_history(
            "ID | Command | Date | Action | Altered\n---\n42 | dnf install bat | 2026-11-29 12:00 | Install | 1\n43 install fd 2026-11-29 12:01:00\nbadrow\n",
        );
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].id, "42");
        assert_eq!(hist[1].id, "43");
    }
}
