//! Wave 2 lifecycle CLI commands: adoption, ostree overrides, and dispatch routing.

use std::path::Path;
use std::sync::atomic::Ordering;

use clap::Subcommand;
use rpmx_core::adapter::{ActionOutcome, BackendError, OstreeOverrideOp, is_effective_root};
use rpmx_core::events::{Event, ExitCode};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::source::{AdoptPaths, apply_adopt_target_with_paths, plan_adopt_target_with_paths};

use crate::batch_remove::run_batch_remove;
use crate::cleanup_cmd::run_cleanup;
use crate::{Command, DispatchCtx, OutputFormat, emit_done, emit_event, fail_backend};

/// Subcommands for `rpmx ostree-override`.
#[derive(Debug, Subcommand)]
pub enum OstreeOverrideAction {
    /// Remove one or more base-image packages (`rpm-ostree override remove <pkgs...>`).
    Remove {
        /// Base package name(s) to override-remove.
        #[arg(required = true, num_args = 1..)]
        pkgs: Vec<String>,
    },
    /// Replace a base-image package with a local `.rpm` (`rpm-ostree override replace <rpm_path>`).
    Replace {
        /// Path to the local `.rpm` package file.
        rpm_path: String,
    },
    /// Reset active base removals or replacements (`rpm-ostree override reset <pkgs...>`).
    Reset {
        /// Package name(s) whose active base override should be reset.
        #[arg(required = true, num_args = 1..)]
        pkgs: Vec<String>,
    },
}

pub(crate) struct PlanPromptMeta<'a> {
    pub(crate) action: &'a str,
    pub(crate) source: &'a str,
    pub(crate) requires_elevation: bool,
}

/// Dispatches Wave 2 lifecycle commands (`remove` batch, `adopt`, `cleanup`, `ostree-override`).
pub(crate) fn dispatch_lifecycle_command(ctx: &DispatchCtx<'_>) -> ExitCode {
    match &ctx.cli.command {
        Command::Remove {
            pkgs,
            from,
            target_specs,
            delete_data,
        } => run_batch_remove(ctx, pkgs, from.as_deref(), target_specs, *delete_data),
        Command::Adopt { path, name, github } => {
            run_adopt(ctx, path, name.as_deref(), github.as_deref())
        }
        Command::Cleanup {
            from,
            flatpak_scope,
        } => run_cleanup(ctx, from.as_deref(), *flatpak_scope),
        Command::OstreeOverride { action } => run_ostree_override(ctx, action),
        _ => unreachable!("non-lifecycle command routed to dispatch_lifecycle_command"),
    }
}

pub(crate) fn emit_plan_or_confirm(
    output: OutputFormat,
    dry_run: bool,
    meta: &PlanPromptMeta<'_>,
    outcome: ActionOutcome,
) -> ExitCode {
    if dry_run {
        return emit_done(
            output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(format!("[dry-run] {}", outcome.summary)),
        );
    }
    emit_event(
        output,
        Event::ConfirmRequired {
            action: meta.action.to_owned(),
            source: meta.source.to_owned(),
            requires_elevation: meta.requires_elevation,
            reboot_required: outcome.reboot_required,
            summary: outcome.summary,
            changes: outcome.changes,
        },
    );
    emit_done(
        output,
        ExitCode::ConfirmRequired,
        false,
        outcome.reboot_required,
        None,
    )
}

pub(crate) fn emit_apply_result(
    output: OutputFormat,
    res: Result<ActionOutcome, BackendError>,
) -> ExitCode {
    match res {
        Ok(outcome) => emit_done(
            output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(outcome.summary),
        ),
        Err(err) => fail_backend(output, &err),
    }
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn execute_adopt(
    ctx: &DispatchCtx<'_>,
    path: &Path,
    name: Option<&str>,
    github: Option<&str>,
) -> ExitCode {
    let output = ctx.cli.output;
    let adopt_paths =
        AdoptPaths::from_env().with_appimage_dir_config(ctx.config.appimage.dir.as_deref());
    if ctx.cli.dry_run || !ctx.cli.yes {
        let outcome =
            match plan_adopt_target_with_paths(&adopt_paths, path, name, github, ctx.runner) {
                Ok(out) => out,
                Err(err) => return fail_backend(output, &err),
            };
        let source = outcome
            .changes
            .first()
            .map_or("appimage", |c| c.source.as_str())
            .to_owned();
        let meta = PlanPromptMeta {
            action: "adopt",
            source: &source,
            requires_elevation: false,
        };
        return emit_plan_or_confirm(output, ctx.cli.dry_run, &meta, outcome);
    }
    emit_apply_result(
        output,
        apply_adopt_target_with_paths(&adopt_paths, path, name, github, ctx.runner),
    )
}

fn run_adopt(
    ctx: &DispatchCtx<'_>,
    path: &Path,
    name: Option<&str>,
    github: Option<&str>,
) -> ExitCode {
    if ctx.cli.system {
        return fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "`adopt` only supports user-scoped targets; omit `--system`".to_owned(),
            ),
        );
    }
    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    {
        execute_adopt(ctx, path, name, github)
    }
    #[cfg(not(any(feature = "provider-appimage", feature = "provider-tarball")))]
    {
        let _ = (path, name, github);
        fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "adoption requires `provider-appimage` or `provider-tarball` feature".to_owned(),
            ),
        )
    }
}

fn to_ostree_op(action: &OstreeOverrideAction) -> (OstreeOverrideOp, &'static str) {
    match action {
        OstreeOverrideAction::Remove { pkgs } => (
            OstreeOverrideOp::Remove(pkgs.clone()),
            "ostree-override-remove",
        ),
        OstreeOverrideAction::Replace { rpm_path } => (
            OstreeOverrideOp::Replace(rpm_path.clone()),
            "ostree-override-replace",
        ),
        OstreeOverrideAction::Reset { pkgs } => (
            OstreeOverrideOp::Reset(pkgs.clone()),
            "ostree-override-reset",
        ),
    }
}

fn run_ostree_override(ctx: &DispatchCtx<'_>, action: &OstreeOverrideAction) -> ExitCode {
    let output = ctx.cli.output;
    if ctx.cli.user {
        return fail_backend(
            output,
            &BackendError::UnsupportedOp(
                "`ostree-override` requires system scope; omit `--user`".to_owned(),
            ),
        );
    }
    let (op, label) = to_ostree_op(action);
    if ctx.cli.dry_run || !ctx.cli.yes {
        let outcome = match ctx.native_adapter.plan_ostree_override(&op) {
            Ok(out) => out,
            Err(err) => return fail_backend(output, &err),
        };
        let meta = PlanPromptMeta {
            action: label,
            source: "native",
            requires_elevation: !is_effective_root(),
        };
        return emit_plan_or_confirm(output, ctx.cli.dry_run, &meta, outcome);
    }
    ctx.stream_progress.store(true, Ordering::SeqCst);
    let res = ctx.native_adapter.apply_ostree_override(&op);
    ctx.stream_progress.store(false, Ordering::SeqCst);
    emit_apply_result(output, res)
}
