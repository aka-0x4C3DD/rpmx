//! openSUSE immutable/transactional package adapter (`transactional-update`).

use crate::adapter::zypper::{ZypperAdapter, is_ascii_digits, parse_snapper_rows, suse_history};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, DistroAdapter, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty,
    looks_like_not_found, op_action_and_changes, reject_delete_data_if_requested, run_checked,
    upgrade_summary, validate_op,
};
use crate::distro::{PackageManager, UpgradeMode};

const REPO_OP_UNSUPPORTED_MSG: &str =
    "repository edits on transactional systems should be run via zypper";

/// Adapter for openSUSE Aeon, Kalpa, and `MicroOS` (`transactional-update`).
pub struct TransactionalUpdateAdapter<'r> {
    upgrade_mode: UpgradeMode,
    runner: &'r dyn CommandRunner,
    zypper: ZypperAdapter<'r>,
}

impl<'r> TransactionalUpdateAdapter<'r> {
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

    fn build_apply_args(&self, op: &MutatingOp) -> Result<Vec<String>, BackendError> {
        let mut args = vec!["--non-interactive".to_owned()];
        match op {
            MutatingOp::Install { target } => {
                args.extend([
                    "pkg".to_owned(),
                    "install".to_owned(),
                    "-y".to_owned(),
                    target.clone(),
                ]);
            }
            MutatingOp::Remove { pkg, .. } => {
                args.extend([
                    "pkg".to_owned(),
                    "remove".to_owned(),
                    "-y".to_owned(),
                    pkg.clone(),
                ]);
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                args.extend([
                    "pkg".to_owned(),
                    "update".to_owned(),
                    "-y".to_owned(),
                    pkg.clone(),
                ]);
            }
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                args.push(match self.upgrade_mode {
                    UpgradeMode::Dup => "dup".to_owned(),
                    UpgradeMode::Up | UpgradeMode::Upgrade => "up".to_owned(),
                });
            }
            MutatingOp::Rollback { tx_id } => {
                let target = validate_rollback_target(tx_id.as_deref())?
                    .unwrap_or_else(|| "last".to_owned());
                args.extend(["rollback".to_owned(), target]);
            }
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {
                return Err(BackendError::UnsupportedOp(
                    REPO_OP_UNSUPPORTED_MSG.to_owned(),
                ));
            }
        }
        Ok(args)
    }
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
        if matches!(
            op,
            MutatingOp::SourceAdd { .. }
                | MutatingOp::SourceDisable { .. }
                | MutatingOp::SourceRemove { .. }
        ) {
            return Err(BackendError::UnsupportedOp(
                REPO_OP_UNSUPPORTED_MSG.to_owned(),
            ));
        }
        if let MutatingOp::Rollback { tx_id } = op {
            let target = validate_rollback_target(tx_id.as_deref())?;
            validate_snapper_target(self.runner, target.as_deref())?;
            let (_action, summary, changes) = op_action_and_changes(op, "native");
            return Ok(ActionOutcome {
                staged: true,
                reboot_required: true,
                summary: format!("{summary} (staged; reboot required)"),
                changes,
            });
        }
        let mut outcome = self.zypper.plan(op)?;
        outcome.staged = true;
        outcome.reboot_required = true;
        if !outcome.summary.contains("reboot required") {
            outcome.summary.push_str(" (staged; reboot required)");
        }
        Ok(outcome)
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        let args = self.build_apply_args(op)?;
        let out = self.runner.run(&CommandRequest {
            program: "transactional-update".to_owned(),
            args,
            elevate: true,
        })?;
        let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
        if out.exit_code == 0 {
            if matches!(op, MutatingOp::Remove { .. })
                && (looks_like_not_found(&combined)
                    || (combined.contains("nothing to do") && !combined.contains("reboot")))
            {
                return Err(BackendError::NotFound(first_non_empty(
                    &out.stderr,
                    &out.stdout,
                )));
            }
        } else if looks_like_tu_not_found(out.exit_code, &combined) {
            return Err(BackendError::NotFound(first_non_empty(
                &out.stderr,
                &out.stdout,
            )));
        } else {
            return Err(BackendError::CommandFailed {
                program: "transactional-update".to_owned(),
                exit_code: out.exit_code,
                stderr: first_non_empty(&out.stderr, &out.stdout),
            });
        }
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
