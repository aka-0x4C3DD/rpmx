//! openSUSE immutable/transactional package adapter (`transactional-update`).

use crate::adapter::zypper::{ZypperAdapter, suse_history};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, DistroAdapter, HistoryRecord, ListFilter,
    MutatingOp, PackageDetails, PackageSummary, RepoSource, op_action_and_changes,
    reject_delete_data_if_requested, run_checked, upgrade_summary, validate_op,
};
use crate::distro::{PackageManager, UpgradeMode};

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
                args.extend([
                    "rollback".to_owned(),
                    tx_id.as_deref().unwrap_or("last").to_owned(),
                ]);
            }
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {
                return Err(BackendError::UnsupportedOp(
                    "repository edits on transactional systems should be run via zypper".to_owned(),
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
        Ok(suse_history(self.runner))
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if matches!(op, MutatingOp::Rollback { .. }) {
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
        let _ = run_checked(self.runner, "transactional-update", &args, true)?;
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
