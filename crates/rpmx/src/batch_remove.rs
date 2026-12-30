//! Multi-package batch `rpmx remove` execution across native, Flatpak, and per-package sources.

use std::collections::HashSet;
use std::sync::atomic::Ordering;

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
use rpmx_core::adapter::ListFilter;
use rpmx_core::adapter::{
    ActionOutcome, BackendError, MutatingOp, is_effective_root, validate_non_flag,
};
#[cfg(feature = "provider-tarball")]
use rpmx_core::adapter::{CommandOutput, CommandRequest, CommandRunner, SystemRunner};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::config::FlatpakScope;
use rpmx_core::events::ExitCode;
#[cfg(feature = "provider-tarball")]
use rpmx_core::events::PlannedChange;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;
use rpmx_core::source::SourceProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::TarballProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::state::StateScope;

use crate::batch_remove_scopes::{
    ExplicitScope, group_target_specs, merge_outcomes, run_per_pkg_group,
};
#[cfg(feature = "provider-flatpak")]
use crate::batch_remove_scopes::{exec_flatpak_batch, exec_flatpak_explicit_scope};
#[cfg(feature = "provider-tarball")]
use crate::batch_remove_scopes::{exec_tarball_batch_auto, exec_tarball_explicit_scope};
use crate::lifecycle_cmds::{PlanPromptMeta, emit_apply_result, emit_plan_or_confirm};
use crate::{
    Cli, DispatchCtx, exclude_homebrew_system_auto, fail_backend, filter_remove_scope_targets,
    probe_provider_by_state, select_providers, validate_delete_data_flag,
};
#[cfg(feature = "provider-tarball")]
use crate::{OutputFormat, build_elevated_worker_args_for, resolve_pkexec_worker_exe};

/// Executes multi-package `rpmx remove <pkgs...> [--target-spec ...]`.
pub(crate) fn run_batch_remove(
    ctx: &DispatchCtx<'_>,
    raw_pkgs: &[String],
    from: Option<&str>,
    target_specs: &[String],
    delete_data: bool,
) -> ExitCode {
    if !target_specs.is_empty() {
        return run_target_spec_remove(ctx, raw_pkgs, from, target_specs, delete_data);
    }
    let output = ctx.cli.output;
    let pkgs = match dedup_batch_pkgs(raw_pkgs) {
        Ok(list) => list,
        Err(err) => return fail_backend(output, &err),
    };
    let mut targets = match resolve_remove_candidates(ctx, &pkgs[0], from, delete_data) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let groups = group_batch_targets(ctx, &targets, &pkgs, from, delete_data);
    if let Err(code) = validate_batch_groups(ctx.cli, &groups, delete_data) {
        return code;
    }
    targets.clear();
    let apply = !ctx.cli.dry_run && ctx.cli.yes;
    if apply {
        ctx.stream_progress.store(true, Ordering::SeqCst);
    }
    let res: Result<Vec<(ActionOutcome, bool)>, BackendError> = groups
        .iter()
        .map(|(p, list)| exec_remove_group(ctx, *p, list, delete_data, apply))
        .collect();
    ctx.stream_progress.store(false, Ordering::SeqCst);
    let source_ids: Vec<&'static str> = groups.iter().map(|(p, _)| p.id()).collect();
    finish_batch_remove(ctx, &source_ids, apply, res)
}

fn run_target_spec_remove(
    ctx: &DispatchCtx<'_>,
    raw_pkgs: &[String],
    from: Option<&str>,
    target_specs: &[String],
    delete_data: bool,
) -> ExitCode {
    if from.is_some() {
        return fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "`--from` cannot be combined with `--target-spec`".to_owned(),
            ),
        );
    }
    if !raw_pkgs.is_empty() {
        return fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "positional package names cannot be combined with `--target-spec`".to_owned(),
            ),
        );
    }
    let groups = match group_target_specs(ctx, target_specs, delete_data) {
        Ok(g) => g,
        Err(code) => return code,
    };
    let apply = !ctx.cli.dry_run && ctx.cli.yes;
    if apply {
        ctx.stream_progress.store(true, Ordering::SeqCst);
    }
    let res: Result<Vec<(ActionOutcome, bool)>, BackendError> = groups
        .iter()
        .map(|(p, scope, list)| exec_spec_group(ctx, (*p, *scope, list), delete_data, apply))
        .collect();
    ctx.stream_progress.store(false, Ordering::SeqCst);
    let source_ids: Vec<&'static str> = groups.iter().map(|(p, _, _)| p.id()).collect();
    finish_batch_remove(ctx, &source_ids, apply, res)
}

fn exec_spec_group(
    ctx: &DispatchCtx<'_>,
    (provider, scope, list): (&dyn SourceProvider, Option<ExplicitScope>, &Vec<String>),
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    match (provider.id(), scope) {
        #[cfg(feature = "provider-flatpak")]
        ("flatpak", Some(sc)) => {
            let fp_scope = match sc {
                ExplicitScope::User => FlatpakScope::User,
                ExplicitScope::System => FlatpakScope::System,
            };
            exec_flatpak_explicit_scope(ctx, fp_scope, list, delete_data, apply)
        }
        #[cfg(feature = "provider-tarball")]
        ("tarball", Some(sc)) => {
            let tb_scope = match sc {
                ExplicitScope::User => StateScope::User,
                ExplicitScope::System => StateScope::System,
            };
            exec_tarball_explicit_scope(ctx, tb_scope, list, delete_data, apply)
        }
        _ => exec_remove_group(ctx, provider, list, delete_data, apply),
    }
}

fn batch_source_label(source_ids: &[&'static str]) -> &'static str {
    let Some(&first) = source_ids.first() else {
        return "mixed";
    };
    if source_ids.iter().all(|id| *id == first) {
        first
    } else {
        "mixed"
    }
}

fn finish_batch_remove(
    ctx: &DispatchCtx<'_>,
    source_ids: &[&'static str],
    apply: bool,
    res: Result<Vec<(ActionOutcome, bool)>, BackendError>,
) -> ExitCode {
    let output = ctx.cli.output;
    match res {
        Ok(outs) if !apply => emit_batch_plan(ctx, source_ids, outs),
        Ok(outs) => {
            let combined = merge_outcomes(outs.into_iter().map(|(o, _)| o).collect());
            emit_apply_result(output, Ok(combined))
        }
        Err(err) => fail_backend(output, &err),
    }
}

fn emit_batch_plan(
    ctx: &DispatchCtx<'_>,
    source_ids: &[&'static str],
    outs: Vec<(ActionOutcome, bool)>,
) -> ExitCode {
    let elev = !is_effective_root() && outs.iter().any(|(_, req_elev)| *req_elev);
    let combined = merge_outcomes(outs.into_iter().map(|(o, _)| o).collect());
    let meta = PlanPromptMeta {
        action: "remove",
        source: batch_source_label(source_ids),
        requires_elevation: elev,
    };
    emit_plan_or_confirm(ctx.cli.output, ctx.cli.dry_run, &meta, combined)
}

fn resolve_remove_candidates<'a>(
    ctx: &DispatchCtx<'a>,
    first_pkg: &str,
    from: Option<&str>,
    delete_data: bool,
) -> Result<Vec<&'a dyn SourceProvider>, ExitCode> {
    let mut targets = select_providers(ctx.cli.output, from, ctx.ordered, ctx.registry)?;
    let sample = MutatingOp::Remove {
        pkg: first_pkg.to_owned(),
        delete_data,
    };
    exclude_homebrew_system_auto(ctx.cli, from, &mut targets)?;
    filter_remove_scope_targets(ctx.cli, &sample, &mut targets)?;
    Ok(targets)
}

fn dedup_batch_pkgs(pkgs: &[String]) -> Result<Vec<String>, BackendError> {
    let mut seen = HashSet::new();
    let mut clean = Vec::with_capacity(pkgs.len());
    for pkg in pkgs {
        validate_non_flag(pkg, "package name")?;
        if seen.insert(pkg.clone()) {
            clean.push(pkg.clone());
        }
    }
    Ok(clean)
}

fn group_batch_targets<'a>(
    ctx: &DispatchCtx<'_>,
    targets: &[&'a dyn SourceProvider],
    pkgs: &[String],
    from: Option<&str>,
    delete_data: bool,
) -> Vec<(&'a dyn SourceProvider, Vec<String>)> {
    if from.is_some() {
        return vec![(targets[0], pkgs.to_vec())];
    }
    let mut groups: Vec<(&'a dyn SourceProvider, Vec<String>)> = Vec::new();
    for pkg in pkgs {
        let probe = MutatingOp::Remove {
            pkg: pkg.clone(),
            delete_data,
        };
        let provider =
            probe_batch_provider_by_state(ctx, targets, pkg, &probe).unwrap_or(targets[0]);
        if let Some((_, list)) = groups.iter_mut().find(|(p, _)| p.id() == provider.id()) {
            list.push(pkg.clone());
        } else {
            groups.push((provider, vec![pkg.clone()]));
        }
    }
    groups
}

fn is_cross_scope_installed(ctx: &DispatchCtx<'_>, provider_id: &str, trimmed: &str) -> bool {
    #[cfg(feature = "provider-flatpak")]
    if provider_id == "flatpak" {
        let sys_fp =
            FlatpakProvider::new(FlatpakScope::System, ctx.runner).with_offline(ctx.config.offline);
        let usr_fp =
            FlatpakProvider::new(FlatpakScope::User, ctx.runner).with_offline(ctx.config.offline);
        return list_contains_installed(&sys_fp, trimmed)
            || list_contains_installed(&usr_fp, trimmed);
    }
    #[cfg(feature = "provider-tarball")]
    if provider_id == "tarball" {
        let sys_tb = TarballProvider::from_env(StateScope::System, None, ctx.runner);
        let usr_tb = TarballProvider::from_env(StateScope::User, None, ctx.runner);
        return list_contains_installed(&sys_tb, trimmed)
            || list_contains_installed(&usr_tb, trimmed);
    }
    let _ = (ctx, provider_id, trimmed);
    false
}

fn probe_batch_provider_by_state<'a>(
    ctx: &DispatchCtx<'_>,
    targets: &[&'a dyn SourceProvider],
    pkg: &str,
    probe: &MutatingOp,
) -> Option<&'a dyn SourceProvider> {
    if let Some(hit) = probe_provider_by_state(targets, probe) {
        return Some(hit);
    }
    if ctx.cli.user || ctx.cli.system {
        return None;
    }
    let trimmed = pkg.trim();
    targets
        .iter()
        .copied()
        .find(|p| is_cross_scope_installed(ctx, p.id(), trimmed))
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
fn list_contains_installed(provider: &dyn SourceProvider, trimmed: &str) -> bool {
    provider.list(ListFilter::Installed).is_ok_and(|items| {
        items
            .iter()
            .any(|item| item.installed && item.name.eq_ignore_ascii_case(trimmed))
    })
}

fn validate_batch_groups(
    cli: &Cli,
    groups: &[(&dyn SourceProvider, Vec<String>)],
    delete_data: bool,
) -> Result<(), ExitCode> {
    for (provider, list) in groups {
        if !cli.user && !cli.system && matches!(provider.id(), "flatpak" | "tarball") {
            continue;
        }
        let sample = MutatingOp::Remove {
            pkg: list[0].clone(),
            delete_data,
        };
        validate_delete_data_flag(cli, *provider, &sample)?;
    }
    Ok(())
}

fn exec_native_batch(
    ctx: &DispatchCtx<'_>,
    pkgs: &[String],
    apply: bool,
) -> Result<ActionOutcome, BackendError> {
    if apply {
        ctx.native_adapter.apply_remove_many(pkgs)
    } else {
        ctx.native_adapter.plan_remove_many(pkgs)
    }
}

fn exec_remove_group(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    match provider.id() {
        "native" => exec_native_batch(ctx, pkgs, apply).map(|o| (o, true)),
        #[cfg(feature = "provider-flatpak")]
        "flatpak" => exec_flatpak_batch(ctx, pkgs, delete_data, apply),
        #[cfg(feature = "provider-tarball")]
        "tarball" => exec_tarball_batch_auto(ctx, provider, pkgs, delete_data, apply),
        _ => {
            let elev = provider.requires_elevation_for(&MutatingOp::Remove {
                pkg: pkgs[0].clone(),
                delete_data,
            });
            run_per_pkg_group(ctx, provider, pkgs, delete_data, apply).map(|o| (o, elev))
        }
    }
}

#[cfg(feature = "provider-tarball")]
fn worker_exit_to_backend_error(exit_code: i32, detail: String) -> BackendError {
    match exit_code {
        12 => BackendError::ElevationFailed(detail),
        14 => BackendError::Cancelled(detail),
        15 => BackendError::NotFound(detail),
        _ => BackendError::CommandFailed {
            program: "rpmx".to_owned(),
            exit_code,
            stderr: detail,
        },
    }
}

#[cfg(feature = "provider-tarball")]
fn parse_worker_step_output(
    out: &CommandOutput,
    pkg_name: &str,
) -> Result<ActionOutcome, BackendError> {
    let mut staged = false;
    let mut reboot_required = false;
    let mut summary = None;
    let mut error_msg = None;
    for val in out
        .stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    {
        if val["type"] == "done" {
            staged = val["staged"].as_bool().unwrap_or(false);
            reboot_required = val["reboot_required"].as_bool().unwrap_or(false);
            summary = val["summary"].as_str().map(str::to_owned);
        } else if val["type"] == "error" {
            error_msg = val["message"].as_str().map(str::to_owned);
        }
    }
    if out.exit_code != 0 {
        let detail = error_msg.unwrap_or_else(|| out.stderr.trim().to_owned());
        return Err(worker_exit_to_backend_error(out.exit_code, detail));
    }
    Ok(ActionOutcome {
        staged,
        reboot_required,
        summary: summary.unwrap_or_else(|| format!("Removed {pkg_name} via tarball")),
        changes: vec![PlannedChange {
            action: "remove".to_owned(),
            name: pkg_name.to_owned(),
            version: None,
            source: "tarball".to_owned(),
        }],
    })
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn run_elevated_tarball_worker_step(
    cli: &Cli,
    op: &MutatingOp,
    runner: &SystemRunner,
) -> Result<ActionOutcome, BackendError> {
    let exe = resolve_pkexec_worker_exe()?;
    let args = build_elevated_worker_args_for(OutputFormat::Json, cli, op).map_err(|_| {
        BackendError::UnsupportedOp("invalid elevated tarball operation".to_owned())
    })?;
    let mut child_runner = runner.clone();
    child_runner.progress_sink = None;
    child_runner.raw_v1_sink = None;
    let out = child_runner.run(&CommandRequest {
        program: exe.to_string_lossy().into_owned(),
        args,
        elevate: true,
    })?;
    let pkg_name = match op {
        MutatingOp::Remove { pkg, .. } => pkg.as_str(),
        _ => "tarball",
    };
    parse_worker_step_output(&out, pkg_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch_remove_scopes::parse_target_spec;

    #[test]
    fn merge_outcomes_and_spec_parser_handle_edge_cases() {
        let merged = merge_outcomes(vec![
            ActionOutcome {
                staged: true,
                reboot_required: false,
                summary: "alpha".to_owned(),
                changes: Vec::new(),
            },
            ActionOutcome {
                staged: false,
                reboot_required: true,
                summary: "   ".to_owned(),
                changes: Vec::new(),
            },
            ActionOutcome {
                staged: false,
                reboot_required: false,
                summary: "beta".to_owned(),
                changes: Vec::new(),
            },
        ]);
        assert!(merged.staged && merged.reboot_required);
        assert_eq!(merged.summary, "alpha; beta");
        assert_eq!(batch_source_label(&["flatpak", "flatpak"]), "flatpak");
        assert_eq!(batch_source_label(&["native", "flatpak"]), "mixed");
        assert!(parse_target_spec("no-equals").is_err());
        assert!(parse_target_spec("=pkg").is_err());
        assert!(parse_target_spec("native:bad=pkg").is_err());
        assert!(parse_target_spec("native=-flag").is_err());
        let parsed = parse_target_spec("flatpak:system=org.example.App").expect("valid spec");
        assert_eq!(parsed.source, "flatpak");
        assert_eq!(parsed.scope, Some(ExplicitScope::System));
        assert_eq!(parsed.pkg, "org.example.App");
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn worker_output_parser_handles_done_and_error_lines() {
        let ok_out = CommandOutput {
            exit_code: 0,
            stdout: concat!(
                "{\"type\":\"progress\",\"percent\":50}\n",
                "{\"type\":\"done\",\"staged\":true,\"reboot_required\":true,\"summary\":\"Removed foo ok\"}\n"
            )
            .to_owned(),
            stderr: String::new(),
        };
        let parsed = parse_worker_step_output(&ok_out, "foo").expect("parse ok");
        assert!(parsed.staged && parsed.reboot_required);
        assert_eq!(parsed.summary, "Removed foo ok");

        let ignored_err_json = CommandOutput {
            exit_code: 1,
            stdout: "{\"type\":\"info\",\"message\":\"not an error\"}\n".to_owned(),
            stderr: "raw stderr fallback".to_owned(),
        };
        let err = parse_worker_step_output(&ignored_err_json, "foo").unwrap_err();
        assert!(err.to_string().contains("raw stderr fallback"));
    }
}
