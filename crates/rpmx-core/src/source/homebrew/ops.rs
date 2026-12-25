//! Mutating operation translation and argument construction for `Homebrew`.

use crate::adapter::{
    ActionOutcome, BackendError, CommandOptions, CommandOutput, CommandRunner, MutatingOp,
    op_action_and_changes, run_checked_with_options,
};

use super::parse::parse_brew_taps;
use super::validate::{
    short_formula_name, validate_formula_name, validate_optional_tap_url, validate_tap_name,
};

/// Builds a standardized unprivileged [`ActionOutcome`] for a `Homebrew` operation.
pub(super) fn homebrew_outcome(op: &MutatingOp) -> ActionOutcome {
    let (_action, base_summary, changes) = op_action_and_changes(op, "homebrew");
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary: format!("{base_summary} (homebrew)"),
        changes,
    }
}

/// Validated `Homebrew` operation ready for two-phase planning or application.
#[derive(Debug)]
pub(super) enum PreparedOp {
    /// Install a validated formula target.
    Install(String),
    /// Upgrade one or more validated installed formulas.
    Update(Vec<String>),
    /// Uninstall a validated formula target.
    Remove(String),
    /// Tap a custom `Homebrew` repository with optional `HTTPS` `URL`.
    Tap {
        /// Canonical lowercase `owner/repo` tap identifier.
        name: String,
        /// Optional custom `https://` git clone `URL`.
        url: Option<String>,
    },
    /// Remove (`untap`) a validated non-core `Homebrew` repository.
    Untap(String),
}

impl PreparedOp {
    /// Returns dry-run `CLI` arguments for `brew` operations supporting `--dry-run`.
    pub(super) fn dry_run_args(&self) -> Option<Vec<String>> {
        match self {
            Self::Install(pkg) => Some(vec![
                "install".to_owned(),
                "--dry-run".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ]),
            Self::Update(pkgs) => {
                let mut args = vec![
                    "upgrade".to_owned(),
                    "--dry-run".to_owned(),
                    "--formula".to_owned(),
                    "--".to_owned(),
                ];
                args.extend(pkgs.iter().cloned());
                Some(args)
            }
            Self::Remove(_) | Self::Tap { .. } | Self::Untap(_) => None,
        }
    }

    /// Returns concrete `CLI` arguments for applying this operation via `brew`.
    pub(super) fn apply_args(&self) -> Vec<String> {
        match self {
            Self::Install(pkg) => vec![
                "install".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ],
            Self::Update(pkgs) => {
                let mut args = vec![
                    "upgrade".to_owned(),
                    "--formula".to_owned(),
                    "--".to_owned(),
                ];
                args.extend(pkgs.iter().cloned());
                args
            }
            Self::Remove(pkg) => vec![
                "uninstall".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ],
            Self::Tap { name, url } => {
                let mut args = vec!["tap".to_owned(), "--".to_owned(), name.clone()];
                args.extend(url.iter().cloned());
                args
            }
            Self::Untap(name) => vec!["untap".to_owned(), "--".to_owned(), name.clone()],
        }
    }
}

/// Validated container combining the planned [`PreparedOp`] and redacted `SQLite` history command.
#[derive(Debug)]
pub(super) struct PreparedAction {
    /// Concrete validated operation to dry-run or apply.
    pub(super) kind: PreparedOp,
    /// Summary command stored in the user `SQLite` history table.
    pub(super) history_cmd: String,
}

impl PreparedAction {
    /// Delegates to [`PreparedOp::dry_run_args`].
    pub(super) fn dry_run_args(&self) -> Option<Vec<String>> {
        self.kind.dry_run_args()
    }

    /// Delegates to [`PreparedOp::apply_args`].
    pub(super) fn apply_args(&self) -> Vec<String> {
        self.kind.apply_args()
    }
}

/// Returns `true` when `op` requires network access while `offline` mode is enabled.
const fn is_offline_blocked(offline: bool, op: &MutatingOp) -> bool {
    offline
        && matches!(
            op,
            MutatingOp::Install { .. } | MutatingOp::Update { .. } | MutatingOp::SourceAdd { .. }
        )
}

/// Validates and translates a `Homebrew` update operation (`Update { pkg }` or bulk update).
fn prepare_update_op(
    pkg: Option<&str>,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    let Some(target) = pkg else {
        return prepare_bulk_update(installed);
    };
    let clean = validate_formula_name(target)?;
    Ok(PreparedAction {
        history_cmd: format!("update {clean}"),
        kind: PreparedOp::Update(vec![clean]),
    })
}

/// Validates a formula removal target against locally installed `Homebrew` formulas.
fn prepare_remove_op(
    pkg: &str,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    let clean = validate_formula_name(pkg)?;
    let short = short_formula_name(&clean);
    if !installed
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(short))
    {
        return Err(BackendError::NotFound(format!(
            "Homebrew formula `{clean}` is not installed"
        )));
    }
    Ok(PreparedAction {
        history_cmd: format!("remove {clean}"),
        kind: PreparedOp::Remove(clean),
    })
}

/// Validates and translates a package-scoped [`MutatingOp`] into a [`PreparedAction`].
pub(super) fn prepare_homebrew_op(
    op: &MutatingOp,
    offline: bool,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    if is_offline_blocked(offline, op) {
        return Err(BackendError::UnsupportedOp(
            "Homebrew network operation blocked while offline mode is enabled".to_owned(),
        ));
    }
    match op {
        MutatingOp::Install { target } => {
            let pkg = validate_formula_name(target)?;
            Ok(PreparedAction {
                history_cmd: format!("install {pkg}"),
                kind: PreparedOp::Install(pkg),
            })
        }
        MutatingOp::Update { pkg } => prepare_update_op(pkg.as_deref(), installed),
        _ => prepare_remove_or_source_op(op, installed),
    }
}

/// Validates a `Homebrew` tap addition with optional custom `HTTPS` `URL`.
fn prepare_tap_add(name: &str, uri: Option<&str>) -> Result<PreparedAction, BackendError> {
    let tap = validate_tap_name(name)?;
    let url = validate_optional_tap_url(uri)?;
    Ok(PreparedAction {
        history_cmd: format!("tap {tap}"),
        kind: PreparedOp::Tap { name: tap, url },
    })
}

/// Validates removal and tap operations, delegating unsupported variants cleanly.
fn prepare_remove_or_source_op(
    op: &MutatingOp,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    match op {
        MutatingOp::Remove {
            pkg,
            delete_data: false,
        } => prepare_remove_op(pkg, installed),
        MutatingOp::Remove {
            pkg,
            delete_data: true,
        } => Err(BackendError::UnsupportedOp(format!(
            "`homebrew` does not support `--delete-data` removal for `{pkg}`"
        ))),
        MutatingOp::SourceAdd { name, uri } => prepare_tap_add(name, uri.as_deref()),
        MutatingOp::SourceRemove { name } => prepare_untap(name),
        _ => Err(unsupported_homebrew_op_error(op)),
    }
}

/// Maps unsupported [`MutatingOp`] variants to descriptive [`BackendError::UnsupportedOp`] errors.
pub(super) fn unsupported_homebrew_op_error(op: &MutatingOp) -> BackendError {
    match op {
        MutatingOp::Upgrade => BackendError::UnsupportedOp(
            "system upgrade does not target `homebrew`; use `rpmx update --from homebrew`"
                .to_owned(),
        ),
        MutatingOp::SourceDisable { .. } => BackendError::UnsupportedOp(
            "Homebrew taps cannot be disabled in place; use `rpmx sources remove --from homebrew <tap>`"
                .to_owned(),
        ),
        MutatingOp::Rollback { .. } => BackendError::UnsupportedOp(
            "Homebrew does not support automatic version rollback".to_owned(),
        ),
        _ => BackendError::UnsupportedOp(format!("unsupported Homebrew operation: {op:?}")),
    }
}

/// Validates and builds a [`PreparedAction`] for updating all installed formulas.
fn prepare_bulk_update(installed: &[(String, String)]) -> Result<PreparedAction, BackendError> {
    if installed.is_empty() {
        return Err(BackendError::NotFound(
            "no Homebrew formulae installed to update".to_owned(),
        ));
    }
    let pkgs: Result<Vec<String>, BackendError> = installed
        .iter()
        .map(|(n, _)| validate_formula_name(n))
        .collect();
    let list = pkgs?;
    Ok(PreparedAction {
        history_cmd: format!("update {}", list.join(" ")),
        kind: PreparedOp::Update(list),
    })
}

/// Validates tap removal while guarding the built-in `homebrew/core` index.
fn prepare_untap(name: &str) -> Result<PreparedAction, BackendError> {
    let tap = validate_tap_name(name)?;
    if tap == "homebrew/core" {
        return Err(BackendError::UnsupportedOp(
            "cannot remove core `homebrew/core` formula index".to_owned(),
        ));
    }
    Ok(PreparedAction {
        history_cmd: format!("untap {tap}"),
        kind: PreparedOp::Untap(tap),
    })
}

/// Executes `brew` with `HOMEBREW_NO_ANALYTICS=1` via [`run_checked_with_options`].
pub(super) fn run_brew_checked(
    runner: &dyn CommandRunner,
    brew: &str,
    args: &[String],
) -> Result<CommandOutput, BackendError> {
    let opts = CommandOptions {
        extra_env: vec![("HOMEBREW_NO_ANALYTICS".to_owned(), "1".to_owned())],
        allow_long_stdout_lines: false,
    };
    run_checked_with_options(runner, brew, args, false, &opts)
}

/// Verifies tap existence or `brew tap` availability for Phase-1 `plan()` calls without `--dry-run`.
pub(super) fn verify_tap_plan(
    runner: &dyn CommandRunner,
    brew: &str,
    kind: &PreparedOp,
) -> Result<(), BackendError> {
    let tap_args = ["tap".to_owned()];
    match kind {
        PreparedOp::Tap { .. } => {
            let _ = run_brew_checked(runner, brew, &tap_args)?;
            Ok(())
        }
        PreparedOp::Untap(tap) => {
            let out = run_brew_checked(runner, brew, &tap_args)?;
            if !parse_brew_taps(&out.stdout)
                .iter()
                .any(|t| t.id.eq_ignore_ascii_case(tap))
            {
                return Err(BackendError::NotFound(format!(
                    "Homebrew tap `{tap}` is not configured"
                )));
            }
            Ok(())
        }
        PreparedOp::Install(_) | PreparedOp::Update(_) | PreparedOp::Remove(_) => Ok(()),
    }
}
