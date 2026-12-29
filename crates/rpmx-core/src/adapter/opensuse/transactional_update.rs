//! openSUSE immutable/transactional package adapter (`transactional-update`).

use std::collections::HashSet;

use crate::adapter::protection::ensure_all_unprotected;
use crate::adapter::zypper::{ZypperAdapter, is_ascii_digits, parse_snapper_rows, suse_history};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, DistroAdapter, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty,
    looks_like_not_found, op_action_and_changes, reject_delete_data_if_requested, run_checked,
    upgrade_summary, validate_non_flag, validate_op,
};
use crate::distro::{PackageManager, UpgradeMode};
use crate::events::PlannedChange;

const REPO_OP_UNSUPPORTED_MSG: &str =
    "repository edits on transactional systems should be run via zypper";

/// Adapter for openSUSE Aeon, Kalpa, and `MicroOS` (`transactional-update`).
pub struct TransactionalUpdateAdapter<'r> {
    upgrade_mode: UpgradeMode,
    runner: &'r dyn CommandRunner,
    zypper: ZypperAdapter<'r>,
}

impl<'r> TransactionalUpdateAdapter<'r> {
    /// Creates a new [`TransactionalUpdateAdapter`] for the given upgrade mode and command runner.
    #[must_use]
    pub const fn new(upgrade_mode: UpgradeMode, runner: &'r dyn CommandRunner) -> Self {
        Self {
            upgrade_mode,
            runner,
            zypper: ZypperAdapter::new(upgrade_mode, runner),
        }
    }

    /// Enables `--no-refresh` propagation for delegated read-only `zypper` queries.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.zypper = self.zypper.with_offline(offline);
        self
    }

    fn append_op_apply_args(
        &self,
        op: &MutatingOp,
        args: &mut Vec<String>,
    ) -> Result<(), BackendError> {
        match op {
            MutatingOp::Install { target } => {
                args.extend(["pkg".into(), "install".into(), "-y".into(), target.clone()]);
            }
            MutatingOp::Remove { pkg, .. } => {
                args.extend(["pkg".into(), "remove".into(), "-y".into(), pkg.clone()]);
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                args.extend(["pkg".into(), "update".into(), "-y".into(), pkg.clone()]);
            }
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                let cmd = match self.upgrade_mode {
                    UpgradeMode::Dup => "dup",
                    UpgradeMode::Up | UpgradeMode::Upgrade => "up",
                };
                args.push(cmd.to_owned());
            }
            MutatingOp::Rollback { tx_id } => {
                let target = validate_rollback_target(tx_id.as_deref())?
                    .unwrap_or_else(|| "last".to_owned());
                args.extend(["rollback".into(), target]);
            }
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {
                return Err(BackendError::UnsupportedOp(REPO_OP_UNSUPPORTED_MSG.into()));
            }
        }
        Ok(())
    }

    fn build_apply_args(&self, op: &MutatingOp) -> Result<Vec<String>, BackendError> {
        let mut args = vec!["--non-interactive".to_owned()];
        if !matches!(op, MutatingOp::Rollback { .. })
            && !is_repo_mutating_op(op)
            && has_pending_unbooted_snapshot(self.runner)
        {
            args.push("--continue".to_owned());
        }
        self.append_op_apply_args(op, &mut args)?;
        Ok(args)
    }

    fn verify_remove_cascade_best_effort(
        &self,
        pkgs: &[String],
        has_pending: bool,
    ) -> Result<Option<ActionOutcome>, BackendError> {
        match self.zypper.plan_remove_many_outcome(pkgs) {
            Ok(outcome) => Ok(Some(mark_staged_outcome(outcome))),
            Err(BackendError::UnsupportedOp(msg)) => Err(BackendError::UnsupportedOp(msg)),
            Err(BackendError::NotFound(msg)) => {
                if is_missing_binary_not_found(&msg) || has_pending {
                    Ok(None)
                } else {
                    Err(BackendError::NotFound(msg))
                }
            }
            Err(other) => Err(other),
        }
    }
}

/// Checks `snapper --csvout list --columns number,active,default` for an unbooted pending default snapshot (`default > active`).
#[must_use]
pub fn has_pending_unbooted_snapshot(runner: &dyn CommandRunner) -> bool {
    let Ok(out) = runner.run(&CommandRequest {
        program: "snapper".to_owned(),
        args: vec![
            "--csvout".to_owned(),
            "list".to_owned(),
            "--columns".to_owned(),
            "number,active,default".to_owned(),
        ],
        elevate: false,
    }) else {
        return false;
    };
    if out.exit_code != 0 {
        return false;
    }
    parse_pending_unbooted_snapshot_csv(&out.stdout)
}

fn resolve_pending_csv_layout(cols: &[&str]) -> Option<(bool, (usize, usize, usize))> {
    if is_snapper_header_row(cols) {
        return resolve_pending_csv_columns(cols).map(|idx| (true, idx));
    }
    (cols.len() == 3).then_some((false, (0, 1, 2)))
}

/// Parses `snapper --csvout list` CSV output and returns `true` only when `default > active`.
#[must_use]
pub fn parse_pending_unbooted_snapshot_csv(csv: &str) -> bool {
    let mut active_num: Option<u64> = None;
    let mut default_num: Option<u64> = None;
    let mut col_idx: Option<(usize, usize, usize)> = None;

    for raw in csv.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if col_idx.is_none() {
            let Some((skip_row, idx)) = resolve_pending_csv_layout(&cols) else {
                return false;
            };
            col_idx = Some(idx);
            if skip_row {
                continue;
            }
        }
        if let Some(idx) = col_idx {
            ingest_pending_snapshot_row(&cols, idx, &mut active_num, &mut default_num);
        }
    }
    matches!((active_num, default_num), (Some(a), Some(d)) if d > a)
}

fn is_snapper_header_row(cols: &[&str]) -> bool {
    cols.iter().any(|c| {
        matches!(
            c.to_ascii_lowercase().as_str(),
            "number" | "#" | "active" | "default" | "config" | "subvolume"
        )
    })
}

fn resolve_pending_csv_columns(cols: &[&str]) -> Option<(usize, usize, usize)> {
    let num_i = cols
        .iter()
        .position(|c| matches!(c.to_ascii_lowercase().as_str(), "number" | "#"))?;
    let act_i = cols.iter().position(|c| c.eq_ignore_ascii_case("active"))?;
    let def_i = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("default"))?;
    Some((num_i, act_i, def_i))
}

fn is_snapper_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "yes" | "true" | "1" | "*" | "+"
    )
}

fn ingest_pending_snapshot_row(
    cols: &[&str],
    idx: (usize, usize, usize),
    active_num: &mut Option<u64>,
    default_num: &mut Option<u64>,
) {
    let Some(num) = cols.get(idx.0).and_then(|s| s.parse::<u64>().ok()) else {
        return;
    };
    if cols.get(idx.1).is_some_and(|v| is_snapper_truthy(v)) {
        *active_num = Some(active_num.map_or(num, |prev| prev.max(num)));
    }
    if cols.get(idx.2).is_some_and(|v| is_snapper_truthy(v)) {
        *default_num = Some(default_num.map_or(num, |prev| prev.max(num)));
    }
}

fn is_missing_binary_not_found(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("mock backend binary not found") || lower.contains("executable not found")
}

fn mark_staged_outcome(mut outcome: ActionOutcome) -> ActionOutcome {
    outcome.staged = true;
    outcome.reboot_required = true;
    if !outcome.summary.contains("reboot required") {
        outcome.summary.push_str(" (staged; reboot required)");
    }
    outcome
}

impl DistroAdapter for TransactionalUpdateAdapter<'_> {
    fn backend(&self) -> PackageManager {
        PackageManager::TransactionalUpdate
    }

    fn is_immutable(&self) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.zypper.search(query)
    }

    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.zypper.search_provides(target)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        self.zypper.info(pkg)
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        self.zypper.list(filter)
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        self.zypper.sources_list()
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let records = suse_history(self.runner)
            .into_iter()
            .map(|mut rec| {
                if rec.rollback_id.is_some() {
                    rec.rollback_id = Some(rec.id.clone());
                }
                rec.source = Some("transactional-update".to_owned());
                rec
            })
            .collect();
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if is_repo_mutating_op(op) {
            return Err(BackendError::UnsupportedOp(
                REPO_OP_UNSUPPORTED_MSG.to_owned(),
            ));
        }
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.plan_remove_many(std::slice::from_ref(pkg));
        }
        if let MutatingOp::Rollback { tx_id } = op {
            return self.plan_rollback(tx_id.as_deref(), op);
        }
        Ok(mark_staged_outcome(self.zypper.plan(op)?))
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.apply_remove_many(std::slice::from_ref(pkg));
        }
        let args = self.build_apply_args(op)?;
        let out = self.runner.run(&CommandRequest {
            program: "transactional-update".to_owned(),
            args,
            elevate: true,
        })?;
        check_tu_command_result(&out, false)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "native");
        let summary = if matches!(op, MutatingOp::Upgrade) {
            upgrade_summary(self.upgrade_mode, true).to_owned()
        } else {
            format!("{base_summary} (staged; reboot required)")
        };
        Ok(ActionOutcome {
            staged: true,
            reboot_required: true,
            summary,
            changes,
        })
    }

    fn user_installed_packages(&self) -> Option<HashSet<String>> {
        self.zypper.user_installed_packages()
    }

    fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        Ok(mark_staged_outcome(
            self.zypper.plan_remove_many_outcome(pkgs)?,
        ))
    }

    fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        validate_tu_remove_targets(pkgs)?;
        let has_pending = has_pending_unbooted_snapshot(self.runner);
        let preview = self.verify_remove_cascade_best_effort(pkgs, has_pending)?;
        let mut args = vec!["--non-interactive".to_owned()];
        if has_pending {
            args.push("--continue".to_owned());
        }
        args.extend(["pkg".to_owned(), "remove".to_owned(), "-y".to_owned()]);
        args.extend(pkgs.iter().cloned());
        let out = self.runner.run(&CommandRequest {
            program: "transactional-update".to_owned(),
            args,
            elevate: true,
        })?;
        check_tu_command_result(&out, true)?;
        Ok(preview.unwrap_or_else(|| fallback_tu_remove_outcome(pkgs)))
    }

    fn plan_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        Ok(mark_staged_outcome(self.zypper.plan_autoremove()?))
    }

    fn apply_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        let plan = self.plan_autoremove()?;
        if plan.changes.is_empty() {
            return Ok(plan);
        }
        let targets: Vec<String> = plan.changes.iter().map(|c| c.name.clone()).collect();
        self.apply_remove_many(&targets)
    }
}

impl TransactionalUpdateAdapter<'_> {
    fn plan_rollback(
        &self,
        tx_id: Option<&str>,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let target = validate_rollback_target(tx_id)?;
        validate_snapper_target(self.runner, target.as_deref())?;
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(mark_staged_outcome(ActionOutcome {
            staged: true,
            reboot_required: true,
            summary,
            changes,
        }))
    }
}

fn is_repo_mutating_op(op: &MutatingOp) -> bool {
    matches!(
        op,
        MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. }
    )
}

fn validate_tu_remove_targets(pkgs: &[String]) -> Result<(), BackendError> {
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

fn check_tu_command_result(
    out: &crate::adapter::CommandOutput,
    is_remove: bool,
) -> Result<(), BackendError> {
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    if out.exit_code == 0 {
        if is_remove
            && (looks_like_not_found(&combined)
                || (combined.contains("nothing to do") && !combined.contains("reboot")))
        {
            return Err(BackendError::NotFound(first_non_empty(
                &out.stderr,
                &out.stdout,
            )));
        }
        return Ok(());
    }
    if looks_like_tu_not_found(out.exit_code, &combined) {
        return Err(BackendError::NotFound(first_non_empty(
            &out.stderr,
            &out.stdout,
        )));
    }
    Err(BackendError::CommandFailed {
        program: "transactional-update".to_owned(),
        exit_code: out.exit_code,
        stderr: first_non_empty(&out.stderr, &out.stdout),
    })
}

fn fallback_tu_remove_outcome(pkgs: &[String]) -> ActionOutcome {
    let summary = if pkgs.len() == 1 {
        format!("Remove {} (staged; reboot required)", pkgs[0])
    } else {
        format!(
            "Remove {} packages ({}) (staged; reboot required)",
            pkgs.len(),
            pkgs.join(", ")
        )
    };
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
        staged: true,
        reboot_required: true,
        summary,
        changes,
    }
}

fn looks_like_tu_not_found(exit_code: i32, lower_text: &str) -> bool {
    exit_code == 104
        || looks_like_not_found(lower_text)
        || [
            "error code 104",
            "exit code 104",
            "return code 104",
            "status 104",
        ]
        .iter()
        .any(|needle| lower_text.contains(needle))
}

fn validate_rollback_target(tx_id: Option<&str>) -> Result<Option<String>, BackendError> {
    let Some(raw) = tx_id else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("last") {
        return Ok(Some("last".to_owned()));
    }
    if is_ascii_digits(trimmed) && trimmed.bytes().any(|b| b != b'0') {
        return Ok(Some(trimmed.to_owned()));
    }
    Err(BackendError::UnsupportedOp(format!(
        "invalid transactional-update snapshot ID `{trimmed}`"
    )))
}

fn is_snapper_permission_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "accessdenied",
        "access denied",
        "no permissions",
        "permission denied",
        "root privileges",
        "operation not permitted",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn validate_snapper_target(
    runner: &dyn CommandRunner,
    target: Option<&str>,
) -> Result<(), BackendError> {
    let out = match run_checked(
        runner,
        "snapper",
        &["--csvout".to_owned(), "list".to_owned()],
        false,
    ) {
        Ok(out) => out,
        // Minimal/mock hosts without snapper or unprivileged MicroOS (`ALLOW_USERS=""`)
        // cannot list snapshots ahead of pkexec; defer snapshot lookup to apply().
        Err(BackendError::NotFound(_)) => return Ok(()),
        Err(BackendError::CommandFailed { ref stderr, .. })
            if is_snapper_permission_error(stderr) =>
        {
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    let candidates: Vec<_> = parse_snapper_rows(&out.stdout)
        .into_iter()
        .filter(|row| row.record.id != "0")
        .collect();
    if candidates.is_empty() {
        return Err(BackendError::NotFound(
            "no snapper snapshots available for rollback".to_owned(),
        ));
    }
    if let Some(id) = target
        && !id.eq_ignore_ascii_case("last")
        && !candidates.iter().any(|r| r.record.id == id)
    {
        return Err(BackendError::NotFound(format!("snapper snapshot `{id}`")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_staged_outcome_is_idempotent_on_summary() {
        let once = mark_staged_outcome(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: "Remove bat".to_owned(),
            changes: Vec::new(),
        });
        let twice = mark_staged_outcome(once.clone());
        assert_eq!(once.summary, "Remove bat (staged; reboot required)");
        assert_eq!(once, twice);
    }
}
