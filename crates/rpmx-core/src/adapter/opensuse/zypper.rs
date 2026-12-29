//! openSUSE mutable package adapter (`zypper`).

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;

use crate::adapter::protection::{ensure_all_unprotected, ensure_cascade_unprotected};
use crate::adapter::zypper_solver::{
    ZypperRemovePlan, format_zypper_remove_summary, parse_zypper_remove_xml,
    parse_zypper_unneeded_xml, parse_zypper_user_installed, rpm_fallback_remove_plan,
};
use crate::adapter::{
    ActionOutcome, BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter,
    HistoryRecord, ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource,
    first_non_empty, looks_like_not_found, op_action_and_changes, reject_delete_data_if_requested,
    run_checked, upgrade_summary, validate_non_flag, validate_op, validate_query,
};
use crate::distro::{PackageManager, UpgradeMode};
use crate::events::PlannedChange;

/// Evaluates `zypper` exit status and maps non-success outputs to [`BackendError`].
fn eval_zypper_output(out: CommandOutput) -> Result<String, BackendError> {
    // zypper exit 100 = updates available / info; 106 = uncached repo skipped when cached solvables returned.
    match out.exit_code {
        0 | 100 => return Ok(out.stdout),
        106 if find_xml_tag_start(&out.stdout, "solvable-list").is_some() => {
            return Ok(out.stdout);
        }
        _ => {}
    }
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    if out.exit_code == 104 || looks_like_not_found(&combined) {
        return Err(BackendError::NotFound(first_non_empty(
            &out.stderr,
            &out.stdout,
        )));
    }
    Err(BackendError::CommandFailed {
        program: "zypper".to_owned(),
        exit_code: out.exit_code,
        stderr: first_non_empty(&out.stderr, &out.stdout),
    })
}

/// Runs `zypper --non-interactive` (adding `--no-refresh` when unprivileged and offline).
///
/// # Errors
/// Returns [`BackendError`] when execution fails or `zypper` exits with a non-success code.
pub(crate) fn run_zypper_command(
    runner: &dyn CommandRunner,
    offline: bool,
    args: &[String],
    elevate: bool,
) -> Result<String, BackendError> {
    let mut full = Vec::with_capacity(2 + args.len());
    full.push("--non-interactive".to_owned());
    if offline && !elevate && !args.iter().any(|a| a == "--no-refresh") {
        full.push("--no-refresh".to_owned());
    }
    full.extend(args.iter().cloned());
    let out = runner.run(&CommandRequest {
        program: "zypper".to_owned(),
        args: full,
        elevate,
    })?;
    eval_zypper_output(out)
}

/// Adapter for openSUSE Leap/Tumbleweed `zypper`.
pub struct ZypperAdapter<'r> {
    upgrade_mode: UpgradeMode,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> ZypperAdapter<'r> {
    /// Creates a new [`ZypperAdapter`] with the given upgrade mode and command runner.
    #[must_use]
    pub const fn new(upgrade_mode: UpgradeMode, runner: &'r dyn CommandRunner) -> Self {
        Self {
            upgrade_mode,
            offline: false,
            runner,
        }
    }

    /// Enables `--no-refresh` for unprivileged queries when running offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Executes `zypper` with this adapter's `offline` setting and evaluates the exit code.
    pub(crate) fn run_zypper(
        &self,
        args: &[String],
        elevate: bool,
    ) -> Result<String, BackendError> {
        run_zypper_command(self.runner, self.offline, args, elevate)
    }

    /// Builds `zypper` CLI arguments for a mutating operation in dry-run or apply mode.
    fn build_mutating_args(
        &self,
        op: &MutatingOp,
        dry_run: bool,
    ) -> Result<Vec<String>, BackendError> {
        let confirm_flag = if dry_run { "--dry-run" } else { "-y" };
        let mut args = vec!["--non-interactive".to_owned()];
        match op {
            MutatingOp::Install { target } => {
                args.extend(["in".to_owned(), confirm_flag.to_owned(), target.clone()]);
            }
            MutatingOp::Remove { pkg, .. } => {
                args.extend(["rm".to_owned(), confirm_flag.to_owned(), pkg.clone()]);
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                args.extend(["up".to_owned(), confirm_flag.to_owned(), pkg.clone()]);
            }
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                args.extend([
                    self.upgrade_subcommand().to_owned(),
                    confirm_flag.to_owned(),
                ]);
            }
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {
                append_source_mutating_args(op, dry_run, &mut args)?;
            }
            MutatingOp::Rollback { .. } => {
                return Err(BackendError::UnsupportedOp(
                    "mutable zypper systems use snapper rollback when configured".to_owned(),
                ));
            }
        }
        Ok(args)
    }

    const fn upgrade_subcommand(&self) -> &'static str {
        match self.upgrade_mode {
            UpgradeMode::Dup => "dup",
            UpgradeMode::Up | UpgradeMode::Upgrade => "up",
        }
    }

    fn run_zypper_mutation(
        &self,
        args: &[String],
        elevate: bool,
        ignore_unprivileged_dry_run: bool,
    ) -> Result<(String, bool), BackendError> {
        match run_checked(self.runner, "zypper", args, elevate) {
            Ok(out) => Ok((out.stdout, false)),
            Err(BackendError::CommandFailed {
                exit_code: 104,
                stderr,
                ..
            }) => Err(BackendError::NotFound(stderr)),
            // `zypper in/rm/up/dup --dry-run` exits 5 when unprivileged; fall back cleanly to
            // the validated confirmation plan and enforce real elevation during `apply()`.
            Err(BackendError::CommandFailed {
                exit_code: 5,
                ref stderr,
                ..
            }) if ignore_unprivileged_dry_run
                && stderr
                    .to_ascii_lowercase()
                    .contains("root privileges are required") =>
            {
                Ok((String::new(), true))
            }
            Err(err) => Err(err),
        }
    }

    fn resolve_remove_outcome(
        &self,
        pkgs: &[String],
        stdout: &str,
        hit_unpriv_exit5: bool,
    ) -> Result<ActionOutcome, BackendError> {
        let parsed = parse_zypper_remove_xml(stdout);
        if !parsed.changes.is_empty() {
            ensure_cascade_unprotected(pkgs, &parsed.changes)?;
            return Ok(ActionOutcome {
                staged: false,
                reboot_required: false,
                summary: format_zypper_remove_summary(pkgs, &parsed),
                changes: parsed.changes,
            });
        }
        if hit_unpriv_exit5
            && let Some(fallback_plan) = rpm_fallback_remove_plan(self.runner, pkgs)?
        {
            ensure_cascade_unprotected(pkgs, &fallback_plan.changes)?;
            return Ok(ActionOutcome {
                staged: false,
                reboot_required: false,
                summary: format_zypper_remove_summary(pkgs, &fallback_plan),
                changes: fallback_plan.changes,
            });
        }
        Ok(fallback_zypper_remove_outcome(pkgs))
    }

    /// Validates targets, runs `zypper --xmlout rm --dry-run`, and checks reverse-dep cascades.
    pub(crate) fn plan_remove_many_outcome(
        &self,
        pkgs: &[String],
    ) -> Result<ActionOutcome, BackendError> {
        validate_zypper_remove_targets(pkgs)?;
        let mut args = vec!["--non-interactive".to_owned()];
        if self.offline {
            args.push("--no-refresh".to_owned());
        }
        args.extend([
            "--xmlout".to_owned(),
            "rm".to_owned(),
            "--dry-run".to_owned(),
        ]);
        args.extend(pkgs.iter().cloned());

        let (stdout, hit_unpriv_exit5) = self.run_zypper_mutation(&args, false, true)?;
        self.resolve_remove_outcome(pkgs, &stdout, hit_unpriv_exit5)
    }

    fn query_unneeded_targets(&self) -> Result<(Vec<String>, ActionOutcome), BackendError> {
        let stdout = self.run_zypper(
            &[
                "--xmlout".to_owned(),
                "packages".to_owned(),
                "--unneeded".to_owned(),
            ],
            false,
        )?;
        let unneeded = parse_zypper_unneeded_xml(&stdout);
        if unneeded.is_empty() {
            return Ok((
                Vec::new(),
                ActionOutcome {
                    staged: false,
                    reboot_required: false,
                    summary: "No unneeded packages to remove".to_owned(),
                    changes: Vec::new(),
                },
            ));
        }
        ensure_cascade_unprotected(&[], &unneeded)?;
        let names: Vec<String> = unneeded.into_iter().map(|c| c.name).collect();
        let outcome = self.plan_remove_many_outcome(&names)?;
        Ok((names, outcome))
    }

    fn annotate_opensuse_repo_verification(
        &self,
        pairs: &mut [(PackageSummary, Option<String>)],
    ) -> Result<(), BackendError> {
        if !pairs
            .iter()
            .any(|(_, repo)| annotatable_repo_key(repo.as_deref()).is_some())
        {
            return Ok(());
        }
        let repos = match self.sources_list() {
            Ok(repos) => repos,
            Err(BackendError::Cancelled(msg)) => return Err(BackendError::Cancelled(msg)),
            Err(_) => return Ok(()),
        };
        for (pkg, repo_ref) in pairs {
            if let Some(repo_key) = annotatable_repo_key(repo_ref.as_deref())
                && let Some(uri) =
                    find_matching_repo(&repos, repo_key).and_then(|r| r.uri.as_deref())
            {
                pkg.verified = classify_opensuse_repo_url(uri);
            }
        }
        Ok(())
    }

    fn prepare_op_or_rollback(
        &self,
        op: &MutatingOp,
        execute_rollback: bool,
    ) -> Result<Option<ActionOutcome>, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        let MutatingOp::Rollback { tx_id } = op else {
            return Ok(None);
        };
        let range = resolve_snapper_undo_range(self.runner, tx_id.as_deref())?;
        if execute_rollback {
            let _ = run_checked(
                self.runner,
                "snapper",
                &["undochange".to_owned(), range.clone()],
                true,
            )?;
            return Ok(Some(snapper_rollback_outcome(
                format!("Rolled back snapper snapshot range {range}"),
                range,
            )));
        }
        Ok(Some(snapper_rollback_outcome(
            format!("Plan: snapper undochange {range}"),
            range,
        )))
    }
}

fn append_source_mutating_args(
    op: &MutatingOp,
    dry_run: bool,
    args: &mut Vec<String>,
) -> Result<(), BackendError> {
    if let MutatingOp::SourceAdd { uri: None, .. } = op {
        return Err(BackendError::UnsupportedOp(
            "adding a zypper repo requires a URI".to_owned(),
        ));
    }
    if dry_run {
        args.push("lr".to_owned());
        return Ok(());
    }
    match op {
        MutatingOp::SourceAdd {
            name,
            uri: Some(uri),
        } => {
            args.extend(["ar".to_owned(), uri.clone(), name.clone()]);
        }
        MutatingOp::SourceDisable { name } => {
            args.extend(["mr".to_owned(), "-d".to_owned(), name.clone()]);
        }
        MutatingOp::SourceRemove { name } => {
            args.extend(["rr".to_owned(), name.clone()]);
        }
        _ => {}
    }
    Ok(())
}

fn annotatable_repo_key(repo_ref: Option<&str>) -> Option<&str> {
    repo_ref
        .map(str::trim)
        .filter(|r| !r.is_empty() && !r.starts_with('@'))
}

fn find_matching_repo<'a>(repos: &'a [RepoSource], key: &str) -> Option<&'a RepoSource> {
    repos
        .iter()
        .find(|r| r.id == key || r.name == key)
        .or_else(|| {
            repos
                .iter()
                .find(|r| r.id.eq_ignore_ascii_case(key) || r.name.eq_ignore_ascii_case(key))
        })
}

fn snapper_rollback_outcome(summary: String, range: String) -> ActionOutcome {
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes: vec![PlannedChange {
            action: "rollback".to_owned(),
            name: format!("snapper:{range}"),
            version: Some(range),
            source: "native".to_owned(),
        }],
    }
}

impl DistroAdapter for ZypperAdapter<'_> {
    /// Returns [`PackageManager::Zypper`].
    fn backend(&self) -> PackageManager {
        PackageManager::Zypper
    }

    /// Returns `false` because `zypper` targets mutable openSUSE systems.
    fn is_immutable(&self) -> bool {
        false
    }

    /// Searches packages via `zypper --xmlout se -s` and annotates verified openSUSE repositories.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let stdout = self.run_zypper(
            &[
                "--xmlout".to_owned(),
                "se".to_owned(),
                "-s".to_owned(),
                query.to_owned(),
            ],
            false,
        )?;
        let mut pairs = parse_zypper_solvables_with_repos(&stdout);
        self.annotate_opensuse_repo_verification(&mut pairs)?;
        Ok(pairs.into_iter().map(|(pkg, _)| pkg).collect())
    }

    /// Searches packages providing an exact file or capability via `zypper se --provides`.
    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_non_flag(target, "provides target")?;
        let stdout = self.run_zypper(
            &[
                "--xmlout".to_owned(),
                "se".to_owned(),
                "--provides".to_owned(),
                "--match-exact".to_owned(),
                target.to_owned(),
            ],
            false,
        )?;
        Ok(parse_zypper_solvables(&stdout))
    }

    /// Fetches package details via `zypper info`.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "package name")?;
        let stdout = self.run_zypper(&["info".to_owned(), pkg.to_owned()], false)?;
        parse_zypper_info(&stdout).ok_or_else(|| BackendError::NotFound(pkg.to_owned()))
    }

    /// Lists installed packages or available updates via `zypper --xmlout`.
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => {
                let stdout = self.run_zypper(
                    &["--xmlout".to_owned(), "se".to_owned(), "-i".to_owned()],
                    false,
                )?;
                Ok(parse_zypper_solvables(&stdout))
            }
            ListFilter::Updates => {
                let stdout = self.run_zypper(&["--xmlout".to_owned(), "lu".to_owned()], false)?;
                Ok(parse_zypper_updates(&stdout))
            }
        }
    }

    /// Lists configured `zypper` repositories via `zypper --xmlout lr`.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let stdout = self.run_zypper(&["--xmlout".to_owned(), "lr".to_owned()], false)?;
        Ok(parse_zypper_repos(&stdout))
    }

    /// Returns history from `snapper` snapshots or falls back to `/var/log/zypp/history`.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        Ok(suse_history(self.runner))
    }

    /// Plans a `zypper` mutation with `--dry-run` or resolves a `snapper` rollback range.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        if let Some(outcome) = self.prepare_op_or_rollback(op, false)? {
            return Ok(outcome);
        }
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.plan_remove_many(std::slice::from_ref(pkg));
        }
        let mut args = self.build_mutating_args(op, true)?;
        if self.offline && !args.iter().any(|a| a == "--no-refresh") {
            args.insert(1, "--no-refresh".to_owned());
        }
        let _ = self.run_zypper_mutation(&args, false, true)?;
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    /// Applies a `zypper` mutation or executes `snapper undochange` for rollbacks.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        if let Some(outcome) = self.prepare_op_or_rollback(op, true)? {
            return Ok(outcome);
        }
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.apply_remove_many(std::slice::from_ref(pkg));
        }
        let args = self.build_mutating_args(op, false)?;
        let _ = self.run_zypper_mutation(&args, true, false)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "native");
        let summary = if matches!(op, MutatingOp::Upgrade) {
            upgrade_summary(self.upgrade_mode, false).to_owned()
        } else {
            base_summary
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    /// Queries explicitly user-installed packages (`i+`) from `zypper packages --installed-only`.
    fn user_installed_packages(&self) -> Option<HashSet<String>> {
        let out = self
            .runner
            .run(&CommandRequest {
                program: "zypper".to_owned(),
                args: vec![
                    "--non-interactive".to_owned(),
                    "--no-refresh".to_owned(),
                    "packages".to_owned(),
                    "--installed-only".to_owned(),
                ],
                elevate: false,
            })
            .ok()?;
        if out.exit_code != 0 {
            return None;
        }
        parse_zypper_user_installed(&out.stdout)
    }

    /// Plans a multi-package `zypper --xmlout rm --dry-run` transaction with cascade protection.
    fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        self.plan_remove_many_outcome(pkgs)
    }

    /// Validates solver cascades and removes multiple packages via `zypper rm -y`.
    fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        let plan = self.plan_remove_many_outcome(pkgs)?;
        let mut args = vec![
            "--non-interactive".to_owned(),
            "rm".to_owned(),
            "-y".to_owned(),
        ];
        args.extend(pkgs.iter().cloned());
        let _ = self.run_zypper_mutation(&args, true, false)?;
        Ok(plan)
    }

    /// Plans cleanup of unneeded orphan packages via `zypper --xmlout packages --unneeded`.
    fn plan_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        let (_, outcome) = self.query_unneeded_targets()?;
        Ok(outcome)
    }

    /// Removes unneeded orphan packages validated via `zypper --xmlout packages --unneeded`.
    fn apply_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        let (names, outcome) = self.query_unneeded_targets()?;
        if names.is_empty() {
            return Ok(outcome);
        }
        let mut args = vec![
            "--non-interactive".to_owned(),
            "rm".to_owned(),
            "-y".to_owned(),
        ];
        args.extend(names);
        let _ = self.run_zypper_mutation(&args, true, false)?;
        Ok(outcome)
    }
}

fn validate_zypper_remove_targets(pkgs: &[String]) -> Result<(), BackendError> {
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

fn fallback_zypper_remove_outcome(pkgs: &[String]) -> ActionOutcome {
    let empty_plan = ZypperRemovePlan::default();
    let changes = pkgs
        .iter()
        .map(|name| PlannedChange {
            action: "remove".to_owned(),
            name: name.clone(),
            version: None,
            source: "native".to_owned(),
        })
        .collect();
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary: format_zypper_remove_summary(pkgs, &empty_plan),
        changes,
    }
}

/// Parses `zypper --xmlout` `<solvable>` elements paired with their optional repository key.
fn parse_zypper_solvables_with_repos(xml: &str) -> Vec<(PackageSummary, Option<String>)> {
    extract_xml_tags(xml, "solvable")
        .into_iter()
        .filter_map(|tag| {
            let name = xml_attr(tag, "name")?;
            let status = xml_attr(tag, "status").unwrap_or_default();
            let repo = xml_attr(tag, "repository");
            Some((
                PackageSummary {
                    name,
                    version: xml_attr(tag, "edition"),
                    source: "native".to_owned(),
                    installed: status == "installed",
                    summary: xml_attr(tag, "summary"),
                    verified: None,
                    scope: None,
                },
                repo,
            ))
        })
        .collect()
}

/// Parses `zypper --xmlout` `<solvable>` elements into [`PackageSummary`] records.
pub(crate) fn parse_zypper_solvables(xml: &str) -> Vec<PackageSummary> {
    parse_zypper_solvables_with_repos(xml)
        .into_iter()
        .map(|(pkg, _)| pkg)
        .collect()
}

fn has_safe_opensuse_repo_path(path: &str) -> bool {
    if path.contains('\\') || path.contains("%2e") || path.contains("%2f") || path.contains("%5c") {
        return false;
    }
    !path
        .split('/')
        .any(|seg| matches!(seg, "." | ".." | "repositories"))
}

/// Classifies whether a repository `URI` points to an official openSUSE host and channel.
fn is_official_opensuse_host_and_path(host: &str, path: &str) -> bool {
    if !has_safe_opensuse_repo_path(path) {
        return false;
    }
    if matches!(host, "download.opensuse.org" | "cdn.opensuse.org") {
        return ["/tumbleweed/", "/distribution/", "/update/", "/slowroll/"]
            .iter()
            .any(|prefix| path.starts_with(prefix));
    }
    host == "codecs.opensuse.org" && path.starts_with("/openh264/")
}

fn classify_opensuse_repo_url(uri: &str) -> Option<bool> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(after_scheme) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return Some(false);
    };
    let clean = after_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let (host_port, path_raw) = clean.split_once('/').map_or((clean, "/"), |(h, p)| (h, p));
    if host_port.contains('@') || host_port.contains("%40") || host_port.contains('\\') {
        return Some(false);
    }
    let (host, port_opt) = host_port
        .split_once(':')
        .map_or((host_port, None), |(h, p)| (h, Some(p)));
    if port_opt.is_some_and(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return Some(false);
    }
    let path = if path_raw.starts_with('/') {
        path_raw.to_owned()
    } else {
        format!("/{path_raw}")
    };
    Some(is_official_opensuse_host_and_path(host, &path))
}

/// Parses `zypper --xmlout lu` `<update>` elements, falling back to `<solvable>` entries.
fn parse_zypper_updates(xml: &str) -> Vec<PackageSummary> {
    let from_updates: Vec<PackageSummary> = extract_xml_tags(xml, "update")
        .into_iter()
        .filter_map(|tag| {
            Some(PackageSummary {
                name: xml_attr(tag, "name")?,
                version: xml_attr(tag, "edition"),
                source: "native".to_owned(),
                installed: false,
                summary: xml_attr(tag, "summary"),
                verified: None,
                scope: None,
            })
        })
        .collect();
    if from_updates.is_empty() {
        return parse_zypper_solvables(xml);
    }
    from_updates
}

fn extract_xml_elem_text(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let rest = body.split_once(&open)?.1;
    let raw = rest.split_once(&close)?.0.trim();
    (!raw.is_empty()).then(|| unescape_xml(raw))
}

fn parse_zypper_repo_entry(after: &str) -> Option<(Option<RepoSource>, &str)> {
    let (open_inner, after_gt) = after.split_once('>')?;
    let id = xml_attr(open_inner, "alias").unwrap_or_default();
    let name = xml_attr(open_inner, "name").unwrap_or_else(|| id.clone());
    let enabled = xml_attr(open_inner, "enabled").is_none_or(|v| v == "1" || v == "true");

    let (uri, next_cursor) = if open_inner.ends_with('/') {
        (None, after_gt)
    } else if let Some((body, rest)) = after_gt.split_once("</repo>") {
        (extract_xml_elem_text(body, "url"), rest)
    } else {
        (None, after_gt)
    };

    let repo = (!id.is_empty()).then_some(RepoSource {
        id,
        name,
        enabled,
        uri,
        source: Some("native".to_owned()),
    });
    Some((repo, next_cursor))
}

/// Parses `zypper --xmlout lr` `<repo>` entries into [`RepoSource`] items.
pub(crate) fn parse_zypper_repos(xml: &str) -> Vec<RepoSource> {
    let mut repos = Vec::new();
    let mut cursor = xml;
    while let Some(start) = find_xml_tag_start(cursor, "repo") {
        let after = &cursor[start..];
        let Some((repo, next)) = parse_zypper_repo_entry(after) else {
            break;
        };
        if let Some(item) = repo {
            repos.push(item);
        }
        cursor = next;
    }
    repos
}

fn ingest_zypper_info_line(
    raw_line: &str,
    fields: &mut BTreeMap<String, String>,
    last_key: &mut Option<String>,
) {
    let trimmed = raw_line.trim();
    if raw_line.starts_with(' ') {
        if let Some(existing) = last_key.as_deref().and_then(|k| fields.get_mut(k))
            && !trimmed.is_empty()
        {
            if !existing.is_empty() {
                existing.push(' ');
            }
            existing.push_str(trimmed);
        }
        return;
    }
    if let Some((raw_k, raw_v)) = raw_line.split_once(':') {
        let key = raw_k.trim().to_ascii_lowercase();
        if !key.is_empty() {
            fields.insert(key.clone(), raw_v.trim().to_owned());
            *last_key = Some(key);
        }
    }
}

/// Parses key-value output from `zypper info` into [`PackageDetails`].
fn parse_zypper_info(stdout: &str) -> Option<PackageDetails> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    for raw_line in stdout.lines() {
        ingest_zypper_info_line(raw_line, &mut fields, &mut last_key);
    }
    let name = fields.get("name")?.clone();
    let installed = fields
        .get("installed")
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("yes"));
    Some(PackageDetails {
        name,
        version: fields.get("version").cloned().unwrap_or_default(),
        source: "native".to_owned(),
        installed,
        summary: fields.get("summary").cloned(),
        description: fields.get("description").cloned(),
        arch: fields.get("arch").cloned(),
        repo: fields.get("repository").cloned(),
        license: fields.get("license").cloned(),
    })
}

/// Reads openSUSE history from `snapper --csvout list`, falling back to `libzypp` logs.
pub(crate) fn suse_history(runner: &dyn CommandRunner) -> Vec<HistoryRecord> {
    if let Ok(out) = run_checked(
        runner,
        "snapper",
        &["--csvout".to_owned(), "list".to_owned()],
        false,
    ) {
        let records = parse_snapper_csv(&out.stdout);
        if !records.is_empty() {
            return records;
        }
    }

    let path = env::var_os("RPMX_ZYPP_HISTORY")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/var/log/zypp/history"), PathBuf::from);
    fs::read_to_string(path).map_or_else(|_| Vec::new(), |raw| parse_zypp_history(&raw))
}

/// Parses pipe-delimited `/var/log/zypp/history` records into [`HistoryRecord`] items.
fn parse_zypp_history(content: &str) -> Vec<HistoryRecord> {
    let mut records = Vec::new();
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('|').collect();
        if cols.len() < 4 {
            continue;
        }
        let timestamp = cols[0].trim().to_owned();
        let kind = cols[1].trim();
        let id = (idx + 1).to_string();
        match kind {
            "command" => records.push(HistoryRecord {
                id,
                timestamp: Some(timestamp),
                command: cols[3].trim().to_owned(),
                summary: None,
                source: Some("zypper".to_owned()),
                rollback_id: None,
            }),
            "install" | "remove" | "radd" | "rremove" => {
                let pkg = cols[2].trim();
                let ver = cols.get(3).map(|s| s.trim()).filter(|s| !s.is_empty());
                records.push(HistoryRecord {
                    id,
                    timestamp: Some(timestamp),
                    command: format!("{kind} {pkg}"),
                    summary: ver.map(str::to_owned),
                    source: Some("zypper".to_owned()),
                    rollback_id: None,
                });
            }
            _ => {}
        }
    }
    records
}

/// Parsed row from `snapper --csvout list` including an optional `pre` snapshot ID.
pub(crate) struct SnapperCsvRow {
    pub(crate) record: HistoryRecord,
    pre_number: Option<String>,
}

#[derive(Clone, Copy)]
struct SnapperCsvLayout {
    id: usize,
    snap_type: usize,
    pre_number: usize,
    timestamp: usize,
    summary: usize,
    command: usize,
}

impl Default for SnapperCsvLayout {
    fn default() -> Self {
        Self {
            id: 1,
            snap_type: 1,
            pre_number: 2,
            timestamp: 4,
            summary: 5,
            command: 6,
        }
    }
}

impl SnapperCsvLayout {
    fn from_header(cols: &[&str]) -> Option<Self> {
        let is_header = cols.iter().enumerate().any(|(idx, c)| {
            let col = c.trim().to_ascii_lowercase();
            matches!(
                col.as_str(),
                "config" | "subvolume" | "pre-number" | "pre-#" | "userdata"
            ) || (idx <= 1 && matches!(col.as_str(), "number" | "#"))
        });
        if !is_header {
            return None;
        }
        let find_col = |names: &[&str]| {
            cols.iter()
                .position(|c| names.iter().any(|n| c.trim().eq_ignore_ascii_case(n)))
        };
        Some(Self {
            id: find_col(&["number", "#"]).unwrap_or(1),
            snap_type: find_col(&["type"]).unwrap_or(usize::MAX),
            pre_number: find_col(&["pre-number", "pre-#", "pre"]).unwrap_or(usize::MAX),
            timestamp: find_col(&["date", "pre-date"]).unwrap_or(4),
            summary: find_col(&["cleanup"]).unwrap_or(5),
            command: find_col(&["description"]).unwrap_or(6),
        })
    }

    fn parse_row(self, cols: &[&str]) -> Option<SnapperCsvRow> {
        let id = non_empty_csv_cell(cols, self.id)?;
        let snap_type = cols.get(self.snap_type).map_or("", |s| s.trim());
        let allow_pre = self.snap_type == usize::MAX || snap_type.eq_ignore_ascii_case("post");
        let pre_number = non_empty_csv_cell(cols, self.pre_number)
            .filter(|s| allow_pre && s != "0" && is_ascii_digits(s));
        let rollback_id = (id != "0").then(|| {
            pre_number
                .as_deref()
                .map_or_else(|| id.clone(), |pre| format!("{pre}..{id}"))
        });
        Some(SnapperCsvRow {
            record: HistoryRecord {
                id,
                timestamp: non_empty_csv_cell(cols, self.timestamp),
                command: cols.get(self.command).map_or("", |s| s.trim()).to_owned(),
                summary: non_empty_csv_cell(cols, self.summary),
                source: Some("zypper".to_owned()),
                rollback_id,
            },
            pre_number,
        })
    }
}

fn non_empty_csv_cell(cols: &[&str], idx: usize) -> Option<String> {
    cols.get(idx)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parses modern and legacy `snapper --csvout list` output into [`SnapperCsvRow`] entries.
pub(crate) fn parse_snapper_rows(csv: &str) -> Vec<SnapperCsvRow> {
    let mut rows = Vec::new();
    let mut layout = SnapperCsvLayout::default();
    let mut header_checked = false;
    for line in csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').collect();
        if !header_checked {
            header_checked = true;
            if let Some(parsed_layout) = SnapperCsvLayout::from_header(&cols) {
                layout = parsed_layout;
                continue;
            }
        }
        if let Some(row) = layout.parse_row(&cols) {
            rows.push(row);
        }
    }
    rows
}

/// Parses `snapper --csvout list` output directly into [`HistoryRecord`] entries.
pub(crate) fn parse_snapper_csv(csv: &str) -> Vec<HistoryRecord> {
    parse_snapper_rows(csv)
        .into_iter()
        .map(|row| row.record)
        .collect()
}

/// Returns `true` when `raw` is non-empty and consists only of `ASCII` digits.
pub(crate) fn is_ascii_digits(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit())
}

fn format_snapper_row_range(row: &SnapperCsvRow) -> String {
    row.pre_number.as_deref().map_or_else(
        || format!("{}..0", row.record.id),
        |pre| format!("{pre}..{}", row.record.id),
    )
}

fn resolve_explicit_snapper_range(
    candidates: &[SnapperCsvRow],
    raw_id: &str,
) -> Result<String, BackendError> {
    let trimmed = raw_id.trim();
    if let Some((start, end)) = trimmed.split_once("..") {
        if !is_ascii_digits(start) || !is_ascii_digits(end) {
            return Err(BackendError::UnsupportedOp(format!(
                "invalid snapper snapshot range `{trimmed}`"
            )));
        }
        let has_both = candidates.iter().any(|r| r.record.id == start)
            && candidates.iter().any(|r| r.record.id == end);
        if !has_both {
            return Err(BackendError::NotFound(format!(
                "snapper snapshot range `{trimmed}`"
            )));
        }
        return Ok(format!("{start}..{end}"));
    }
    if !is_ascii_digits(trimmed) {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid snapper snapshot ID `{trimmed}`"
        )));
    }
    candidates
        .iter()
        .find(|r| r.record.id == trimmed)
        .map(format_snapper_row_range)
        .ok_or_else(|| BackendError::NotFound(format!("snapper snapshot `{trimmed}`")))
}

/// Validates and resolves a `snapper undochange` snapshot range for rollback.
fn resolve_snapper_undo_range(
    runner: &dyn CommandRunner,
    tx_id: Option<&str>,
) -> Result<String, BackendError> {
    let out = run_checked(
        runner,
        "snapper",
        &["--csvout".to_owned(), "list".to_owned()],
        false,
    )?;
    let candidates: Vec<SnapperCsvRow> = parse_snapper_rows(&out.stdout)
        .into_iter()
        .filter(|row| row.record.id != "0")
        .collect();
    if candidates.is_empty() {
        return Err(BackendError::NotFound(
            "no snapper snapshots available for rollback".to_owned(),
        ));
    }
    if let Some(raw_id) = tx_id {
        return resolve_explicit_snapper_range(&candidates, raw_id);
    }
    let latest = candidates
        .iter()
        .max_by_key(|row| row.record.id.parse::<u64>().unwrap_or(0))
        .ok_or_else(|| {
            BackendError::NotFound("no snapper snapshots available for rollback".to_owned())
        })?;
    Ok(format_snapper_row_range(latest))
}

/// Finds the byte offset of the first opening `XML` tag matching `tag_name`.
pub(crate) fn find_xml_tag_start(xml: &str, tag_name: &str) -> Option<usize> {
    let prefix = format!("<{tag_name}");
    let mut offset = 0;
    while let Some(rel) = xml[offset..].find(&prefix) {
        let pos = offset + rel;
        let after = pos + prefix.len();
        if xml
            .as_bytes()
            .get(after)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            return Some(pos);
        }
        offset = after;
    }
    None
}

/// Extracts all opening/self-closing `XML` tag slices matching `tag_name`.
pub(crate) fn extract_xml_tags<'a>(xml: &'a str, tag_name: &str) -> Vec<&'a str> {
    let mut tags = Vec::new();
    let mut rest = xml;
    while let Some(pos) = find_xml_tag_start(rest, tag_name) {
        let slice = &rest[pos..];
        let Some(end) = slice.find('>') else {
            break;
        };
        tags.push(&slice[..=end]);
        rest = &slice[end + 1..];
    }
    tags
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

fn scan_xml_token_end(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&c) = bytes.get(i) {
        if c.is_ascii_whitespace() || matches!(c, b'>' | b'/' | b'=') {
            break;
        }
        i += 1;
    }
    i
}

fn xml_attr_body_start(bytes: &[u8]) -> usize {
    let mut i = bytes.iter().position(|&b| b == b'<').map_or(0, |p| p + 1);
    i = skip_ws(bytes, i);
    scan_xml_token_end(bytes, i)
}

fn read_xml_quoted_value<'a>(
    tag: &'a str,
    bytes: &[u8],
    i: usize,
) -> Option<(Option<&'a str>, usize)> {
    let &quote = bytes.get(i)?;
    if quote != b'"' && quote != b'\'' {
        return Some((None, scan_xml_token_end(bytes, i)));
    }
    let val_start = i + 1;
    let end_rel = bytes[val_start..].iter().position(|&c| c == quote)?;
    let quote_pos = val_start + end_rel;
    Some((Some(&tag[val_start..quote_pos]), quote_pos + 1))
}

/// Extracts and decodes the value of attribute `name` from an `XML` tag slice.
pub(crate) fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut i = xml_attr_body_start(bytes);
    while bytes.get(i).is_some() {
        let ws_start = i;
        i = skip_ws(bytes, i);
        if i == ws_start {
            break;
        }
        let name_end = scan_xml_token_end(bytes, i);
        if name_end == i {
            break;
        }
        let attr_name = &tag[i..name_end];
        i = skip_ws(bytes, name_end);
        if bytes.get(i) != Some(&b'=') {
            break;
        }
        i = skip_ws(bytes, i + 1);
        let (val_opt, next_idx) = read_xml_quoted_value(tag, bytes, i)?;
        i = next_idx;
        if let Some(val) = val_opt
            && attr_name == name
        {
            return Some(unescape_xml(val));
        }
    }
    None
}

/// Replaces standard `XML` character entities with their literal characters.
fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that both modern and legacy `snapper` `CSV` headers parse accurately.
    #[test]
    fn parses_real_and_legacy_snapper_csv_headers() {
        let modern = "\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
42,pre,,2026-11-29 05:10:00,root,1.2 MiB,number,transactional-update dup,important=yes
";
        let records = parse_snapper_csv(modern);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].id, "42");
        assert_eq!(records[1].timestamp.as_deref(), Some("2026-11-29 05:10:00"));
        assert_eq!(records[1].summary.as_deref(), Some("number"));
        assert_eq!(records[1].command, "transactional-update dup");

        let legacy = "\
config,number,type,pre,date,cleanup,description
root,7,pre,0,2026-11-29 04:00:00,number,zypper in tree
";
        let legacy_records = parse_snapper_csv(legacy);
        assert_eq!(legacy_records.len(), 1);
        assert_eq!(legacy_records[0].id, "7");
        assert_eq!(legacy_records[0].command, "zypper in tree");
    }

    /// Verifies `eval_zypper_output` maps exit `0`, `100`, `106`, `104`, and error fallbacks.
    #[test]
    fn eval_zypper_output_maps_success_106_104_and_errors() {
        for (code, out, err, expected) in [
            (0, "ok", "", Some("ok")),
            (100, "updates", "", Some("updates")),
            (
                106,
                "<stream><solvable-list/></stream>",
                "",
                Some("<stream><solvable-list/></stream>"),
            ),
            (
                106,
                "<stream><error>repo failed</error></stream>",
                "Repository failure",
                None,
            ),
            (104, "", "zypper aborted", None),
            (1, "", "Package 'foo' not found.", None),
            (1, "", "zypper unexpected internal failure", None),
        ] {
            let got = eval_zypper_output(zypper_out(code, out, err));
            match expected {
                Some(exp) => assert_eq!(got.ok().as_deref(), Some(exp)),
                None => assert!(got.is_err()),
            }
        }
        assert!(matches!(
            eval_zypper_output(zypper_out(104, "", "zypper aborted")),
            Err(BackendError::NotFound(_))
        ));
    }

    #[test]
    fn opensuse_url_classification_repo_parser_and_xml_attr_cover_edge_cases() {
        for (url, exp) in [
            (
                "https://codecs.opensuse.org/openh264/openSUSE_Tumbleweed/",
                Some(true),
            ),
            ("https://codecs.opensuse.org/other/", Some(false)),
            ("https://mirror.example/openh264/", Some(false)),
        ] {
            assert_eq!(classify_opensuse_repo_url(url), exp);
        }
        let repos = parse_zypper_repos(
            r#"<stream><repo-list><repo alias="sc" enabled="1"/><repo alias="unclosed"><url>https://download.opensuse.org/x</url></repo-list></stream>"#,
        );
        assert_eq!(
            (repos.len(), repos[0].id.as_str(), repos[1].id.as_str()),
            (2, "sc", "unclosed")
        );
        assert!(repos[0].uri.is_none() && repos[1].uri.is_none());
        for (tag, key, exp) in [
            ("notag name=\"v\" ", "name", Some("v")),
            ("junk <repo name=\"ok\"/>", "name", Some("ok")),
            ("<repo a='foo' b='bar'/>", "b", Some("bar")),
            ("< repo name=\"v\"/>", "name", Some("v")),
            ("<repo bare name='x'/>", "name", None),
            ("<repo a='1'b='2'/>", "b", None),
            ("<repo a='1'>", "missing", None),
            ("<repo a='1'/>", "missing", None),
        ] {
            assert_eq!(xml_attr(tag, key).as_deref(), exp);
        }
    }

    struct ZypperSeqRunner(
        std::cell::RefCell<std::collections::VecDeque<Result<CommandOutput, BackendError>>>,
    );

    impl ZypperSeqRunner {
        fn new(items: Vec<Result<CommandOutput, BackendError>>) -> Self {
            Self(std::cell::RefCell::new(items.into()))
        }
    }

    impl CommandRunner for ZypperSeqRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            self.0
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(zypper_out(0, "", "")))
        }
    }

    fn zypper_out(exit_code: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            exit_code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    #[test]
    fn parse_zypp_history_parses_command_install_and_remove_rows() {
        let zypp = concat!(
            "# comment\nshort|row\n",
            "2026-11-29 10:00:00|command|root@host|zypper in bat\n",
            "2026-11-29 10:01:00|install|bat|0.25.0|x86_64|root@host|oss\n",
            "2026-11-29 10:02:00|remove|oldpkg|1.0|noarch|root@host\n",
            "2026-11-29 10:03:00|other|ignored|0\n",
        );
        let got: Vec<_> = parse_zypp_history(zypp)
            .into_iter()
            .map(|r| (r.command, r.summary))
            .collect();
        assert_eq!(
            got,
            vec![
                ("zypper in bat".into(), None),
                ("install bat".into(), Some("0.25.0".into())),
                ("remove oldpkg".into(), Some("1.0".into())),
            ]
        );
    }

    #[test]
    fn zypper_build_mutating_args_rejects_rollback_fallback() {
        let runner = ZypperSeqRunner::new(vec![]);
        let up = ZypperAdapter::new(UpgradeMode::Up, &runner);
        assert!(
            up.build_mutating_args(&MutatingOp::Rollback { tx_id: None }, false)
                .is_err()
        );
    }

    const SNAPPER_CSV: &str = "\
number,type,pre-number,date,cleanup,description
0,single,,2026-11-29 01:00:00,,current
7,single,,2026-11-29 02:00:00,number,single-only
9,pre,,2026-11-29 03:00:00,number,pre-snap
10,post,9,2026-11-29 03:05:00,number,post-snap
";

    #[test]
    fn snapper_range_resolution_handles_explicit_and_missing_pairs() {
        let mut responses = vec![Ok(zypper_out(0, "number,type\n0,single\n", ""))];
        responses.extend((0..3).map(|_| Ok(zypper_out(0, SNAPPER_CSV, ""))));
        let runner = ZypperSeqRunner::new(responses);
        assert!(matches!(
            resolve_snapper_undo_range(&runner, None),
            Err(BackendError::NotFound(_))
        ));
        assert_eq!(
            resolve_snapper_undo_range(&runner, Some("9..10")).unwrap(),
            "9..10"
        );
        assert!(matches!(
            resolve_snapper_undo_range(&runner, Some("bad..10")),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            resolve_snapper_undo_range(&runner, Some("99..100")),
            Err(BackendError::NotFound(_))
        ));
    }

    #[test]
    fn snapper_range_resolution_handles_single_id_and_latest_default() {
        let runner =
            ZypperSeqRunner::new((0..4).map(|_| Ok(zypper_out(0, SNAPPER_CSV, ""))).collect());
        assert!(matches!(
            resolve_snapper_undo_range(&runner, Some("abc")),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert_eq!(
            resolve_snapper_undo_range(&runner, Some("7")).unwrap(),
            "7..0"
        );
        assert!(matches!(
            resolve_snapper_undo_range(&runner, Some("999")),
            Err(BackendError::NotFound(_))
        ));
        assert_eq!(resolve_snapper_undo_range(&runner, None).unwrap(), "9..10");
    }

    #[test]
    fn zypper_repo_verification_skips_special_and_blank_repos() {
        let skip_runner =
            ZypperSeqRunner::new(vec![Err(BackendError::Cancelled("unexpected".into()))]);
        let mut skipped = parse_zypper_solvables_with_repos(
            r#"<solvable name="a" repository="   "/><solvable name="b" repository="@System"/><solvable name="c"/>"#,
        );
        ZypperAdapter::new(UpgradeMode::Up, &skip_runner)
            .annotate_opensuse_repo_verification(&mut skipped)
            .expect("skip special repos");
    }

    #[test]
    fn zypper_repo_verification_prefers_exact_matches_over_case_fallback() {
        let repos_xml = concat!(
            r#"<stream><repo-list>"#,
            r#"<repo alias="official" name="MainUnofficial" enabled="1"><url>https://mirror.example/unofficial/</url></repo>"#,
            r#"<repo alias="Official" name="MainOfficial" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>"#,
            r#"<repo alias="@System" name="System" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>"#,
            r#"</repo-list></stream>"#,
        );
        let lookup_runner = ZypperSeqRunner::new(vec![Ok(zypper_out(0, repos_xml, ""))]);
        let mut mixed = parse_zypper_solvables_with_repos(
            r#"<solvable name="vim" repository="Official"/><solvable name="sys" repository="@System"/><solvable name="blank" repository="  "/>"#,
        );
        ZypperAdapter::new(UpgradeMode::Up, &lookup_runner)
            .annotate_opensuse_repo_verification(&mut mixed)
            .expect("annotate mixed repos");
        assert_eq!(mixed[0].0.verified, Some(true));
        assert_eq!((mixed[1].0.verified, mixed[2].0.verified), (None, None));
    }

    const TYPED_SNAPPER_CSV: &str = "\
number,type,pre-number,date,cleanup,description
7,single,5,2026-11-29 02:00:00,number,single-with-pre
8,post,0,2026-11-29 02:30:00,number,zero-pre
9,post,abc,2026-11-29 02:45:00,number,bad-pre
10,post,9,2026-11-29 03:05:00,number,good-post
";

    #[test]
    fn parse_snapper_rows_filters_typeless_and_invalid_pre_numbers() {
        let typeless =
            "number,pre-number,date,cleanup,description\n10,9,2026-11-29 03:05:00,number,update\n";
        let typeless_rows = parse_snapper_rows(typeless);
        assert_eq!(typeless_rows.len(), 1);
        assert_eq!(
            (
                typeless_rows[0].pre_number.as_deref(),
                typeless_rows[0].record.rollback_id.as_deref()
            ),
            (Some("9"), Some("9..10"))
        );

        let rows = parse_snapper_rows(TYPED_SNAPPER_CSV);
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.pre_number.as_deref(), r.record.rollback_id.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                (None, Some("7")),
                (None, Some("8")),
                (None, Some("9")),
                (Some("9"), Some("9..10"))
            ]
        );
    }

    #[test]
    fn resolve_explicit_snapper_range_enforces_endpoint_checks() {
        let rows = parse_snapper_rows(TYPED_SNAPPER_CSV);
        assert_eq!(
            resolve_explicit_snapper_range(&rows[2..4], "9..10").unwrap(),
            "9..10"
        );
        assert_eq!(
            resolve_explicit_snapper_range(&rows[0..1], "7..7").unwrap(),
            "7..7"
        );
        for missing in ["9..99", "99..10", "99..100"] {
            assert!(matches!(
                resolve_explicit_snapper_range(&rows[2..4], missing),
                Err(BackendError::NotFound(_))
            ));
        }
    }
}
