//! Scope-partitioned batch removal helpers and `--target-spec` parsing for `rpmx remove`.

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
use rpmx_core::adapter::ListFilter;
#[cfg(feature = "provider-tarball")]
use rpmx_core::adapter::is_effective_root;
use rpmx_core::adapter::{ActionOutcome, BackendError, MutatingOp, validate_non_flag};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::config::FlatpakScope;
#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
use rpmx_core::config::ScopeSetting;
use rpmx_core::events::{ExitCode, PlannedChange};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;
use rpmx_core::source::SourceProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::TarballProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::state::StateScope;

#[cfg(feature = "provider-tarball")]
use crate::batch_remove::run_elevated_tarball_worker_step;
use crate::{
    DispatchCtx, emit_failure, fail_backend, homebrew_system_scope_error, validate_delete_data_flag,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExplicitScope {
    User,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedTargetSpec {
    pub(crate) source: String,
    pub(crate) scope: Option<ExplicitScope>,
    pub(crate) pkg: String,
}

pub(crate) type SpecGroup<'a> = (&'a dyn SourceProvider, Option<ExplicitScope>, Vec<String>);

fn parse_explicit_scope(raw_scope: &str) -> Result<ExplicitScope, BackendError> {
    if raw_scope.eq_ignore_ascii_case("user") {
        Ok(ExplicitScope::User)
    } else if raw_scope.eq_ignore_ascii_case("system") {
        Ok(ExplicitScope::System)
    } else {
        Err(BackendError::UnsupportedOp(format!(
            "invalid target scope `{raw_scope}` (expected `user` or `system`)"
        )))
    }
}

pub(crate) fn parse_target_spec(raw: &str) -> Result<ParsedTargetSpec, BackendError> {
    let Some((lhs, pkg_raw)) = raw.split_once('=') else {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid `--target-spec` `{raw}` (expected `SOURCE[:SCOPE]=PKG`)"
        )));
    };
    let pkg = pkg_raw.trim();
    validate_non_flag(pkg, "package name")?;
    let (src_raw, scope) = match lhs.split_once(':') {
        Some((s, sc)) => (s.trim(), Some(parse_explicit_scope(sc.trim())?)),
        None => (lhs.trim(), None),
    };
    if src_raw.is_empty() {
        return Err(BackendError::UnsupportedOp(format!(
            "missing source in `--target-spec` `{raw}`"
        )));
    }
    Ok(ParsedTargetSpec {
        source: src_raw.to_ascii_lowercase(),
        scope,
        pkg: pkg.to_owned(),
    })
}

fn find_registry_provider<'a>(
    ctx: &DispatchCtx<'a>,
    source: &str,
) -> Result<&'a dyn SourceProvider, ExitCode> {
    if let Some(entry) = ctx
        .registry
        .iter()
        .find(|e| e.provider.id().eq_ignore_ascii_case(source))
    {
        return Ok(entry.provider.as_ref());
    }
    let available: Vec<&str> = ctx.registry.iter().map(|e| e.provider.id()).collect();
    Err(emit_failure(
        ctx.cli.output,
        ExitCode::NotFound,
        "unknown_source",
        &format!("Source `{source}` is not available on this host."),
        Some(format!("Available sources: {}", available.join(", "))),
    ))
}

fn spec_conflicts_with_cli_scope(cli: &crate::Cli, scope: Option<ExplicitScope>) -> bool {
    (cli.user && scope == Some(ExplicitScope::System))
        || (cli.system && scope == Some(ExplicitScope::User))
}

fn check_spec_cli_scope_conflict(
    cli: &crate::Cli,
    provider: &dyn SourceProvider,
    spec: &ParsedTargetSpec,
) -> Result<(), ExitCode> {
    if spec_conflicts_with_cli_scope(cli, spec.scope) {
        return Err(fail_backend(
            cli.output,
            &BackendError::UnsupportedOp(format!(
                "`--target-spec` scope for `{}` conflicts with `--user`/`--system`",
                spec.pkg
            )),
        ));
    }
    if provider.id() == "homebrew" && (cli.system || spec.scope == Some(ExplicitScope::System)) {
        return Err(fail_backend(cli.output, &homebrew_system_scope_error()));
    }
    Ok(())
}

fn check_spec_provider_scope(
    cli: &crate::Cli,
    provider: &dyn SourceProvider,
    scope: Option<ExplicitScope>,
    op: &MutatingOp,
) -> Result<(), ExitCode> {
    let Some(scope) = scope else {
        return Ok(());
    };
    if matches!(provider.id(), "flatpak" | "tarball") {
        return Ok(());
    }
    let wants_sys = scope == ExplicitScope::System;
    if provider.requires_elevation_for(op) != wants_sys {
        return Err(fail_backend(
            cli.output,
            &BackendError::UnsupportedOp(format!(
                "source `{}` does not support `{}` scope removal",
                provider.id(),
                if wants_sys { "system" } else { "user" }
            )),
        ));
    }
    Ok(())
}

fn validate_spec_scope_against_cli(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    spec: &ParsedTargetSpec,
    delete_data: bool,
) -> Result<(), ExitCode> {
    check_spec_cli_scope_conflict(ctx.cli, provider, spec)?;
    let op = MutatingOp::Remove {
        pkg: spec.pkg.clone(),
        delete_data,
    };
    check_spec_provider_scope(ctx.cli, provider, spec.scope, &op)?;
    validate_spec_delete_data(ctx, provider, spec.scope, &op)
}

fn validate_spec_delete_data(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    scope: Option<ExplicitScope>,
    op: &MutatingOp,
) -> Result<(), ExitCode> {
    let MutatingOp::Remove {
        delete_data: true, ..
    } = op
    else {
        return Ok(());
    };
    if matches!(provider.id(), "flatpak" | "tarball") {
        if scope == Some(ExplicitScope::System) || (scope.is_none() && ctx.cli.system) {
            return Err(fail_backend(
                ctx.cli.output,
                &BackendError::UnsupportedOp(format!(
                    "`{}` `--delete-data` is only supported for `--user` installations",
                    provider.id()
                )),
            ));
        }
        return Ok(());
    }
    validate_delete_data_flag(ctx.cli, provider, op)
}

pub(crate) fn group_target_specs<'a>(
    ctx: &DispatchCtx<'a>,
    raw_specs: &[String],
    delete_data: bool,
) -> Result<Vec<SpecGroup<'a>>, ExitCode> {
    let mut seen = std::collections::HashSet::new();
    let mut groups: Vec<SpecGroup<'a>> = Vec::new();
    for raw in raw_specs {
        let spec = parse_target_spec(raw).map_err(|e| fail_backend(ctx.cli.output, &e))?;
        let provider = find_registry_provider(ctx, &spec.source)?;
        validate_spec_scope_against_cli(ctx, provider, &spec, delete_data)?;
        let dedup_key = (
            provider.id(),
            spec.scope.map(|s| matches!(s, ExplicitScope::System)),
            spec.pkg.to_ascii_lowercase(),
        );
        if !seen.insert(dedup_key) {
            continue;
        }
        if let Some((_, _, list)) = groups
            .iter_mut()
            .find(|(p, sc, _)| p.id() == provider.id() && *sc == spec.scope)
        {
            list.push(spec.pkg);
        } else {
            groups.push((provider, spec.scope, vec![spec.pkg]));
        }
    }
    Ok(groups)
}

pub(crate) fn merge_outcomes(outcomes: Vec<ActionOutcome>) -> ActionOutcome {
    let mut staged = false;
    let mut reboot_required = false;
    let mut changes: Vec<PlannedChange> = Vec::new();
    let mut summaries = Vec::new();
    for out in outcomes {
        staged |= out.staged;
        reboot_required |= out.reboot_required;
        changes.extend(out.changes);
        if !out.summary.trim().is_empty() {
            summaries.push(out.summary);
        }
    }
    ActionOutcome {
        staged,
        reboot_required,
        summary: summaries.join("; "),
        changes,
    }
}

pub(crate) fn apply_single_pkg_remove(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
) -> Result<ActionOutcome, BackendError> {
    #[cfg(feature = "provider-tarball")]
    if provider.id() == "tarball" && provider.requires_elevation_for(op) && !is_effective_root() {
        return run_elevated_tarball_worker_step(ctx.cli, op, ctx.runner);
    }
    #[cfg(not(feature = "provider-tarball"))]
    let _ = ctx;
    provider.apply(op)
}

pub(crate) fn run_per_pkg_group(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<ActionOutcome, BackendError> {
    let mut outcomes = Vec::with_capacity(pkgs.len());
    for pkg in pkgs {
        let op = MutatingOp::Remove {
            pkg: pkg.clone(),
            delete_data,
        };
        let out = if apply {
            apply_single_pkg_remove(ctx, provider, &op)?
        } else {
            provider.plan(&op)?
        };
        outcomes.push(out);
    }
    Ok(merge_outcomes(outcomes))
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
fn is_installed_match(list: &[rpmx_core::adapter::PackageSummary], needle: &str) -> bool {
    list.iter()
        .any(|p| p.installed && p.name.eq_ignore_ascii_case(needle))
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
fn classify_pkg_scope(
    pkg: &str,
    in_user: bool,
    in_sys: bool,
    default_setting: ScopeSetting,
    source_label: &str,
) -> Result<bool, BackendError> {
    match (in_user, in_sys, default_setting) {
        (true, true, ScopeSetting::Ask) => Err(BackendError::UnsupportedOp(format!(
            "{source_label} `{pkg}` is installed in both user and system scopes; pass --user or --system"
        ))),
        (true, true, ScopeSetting::System)
        | (false, true, _)
        | (false, false, ScopeSetting::System) => Ok(false),
        _ => Ok(true),
    }
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
pub(crate) fn partition_by_scope_membership(
    pkgs: &[String],
    user_list: &[rpmx_core::adapter::PackageSummary],
    sys_list: &[rpmx_core::adapter::PackageSummary],
    default_setting: ScopeSetting,
    source_label: &str,
) -> Result<(Vec<String>, Vec<String>), BackendError> {
    let mut user_pkgs = Vec::new();
    let mut sys_pkgs = Vec::new();
    for pkg in pkgs {
        let needle = pkg.trim();
        let is_user = classify_pkg_scope(
            pkg,
            is_installed_match(user_list, needle),
            is_installed_match(sys_list, needle),
            default_setting,
            source_label,
        )?;
        if is_user {
            user_pkgs.push(pkg.clone());
        } else {
            sys_pkgs.push(pkg.clone());
        }
    }
    Ok((user_pkgs, sys_pkgs))
}

#[cfg(feature = "provider-flatpak")]
fn run_flatpak_scoped_group(
    ctx: &DispatchCtx<'_>,
    scope: FlatpakScope,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<ActionOutcome, BackendError> {
    let fp = FlatpakProvider::new(scope, ctx.runner).with_offline(ctx.config.offline);
    if delete_data {
        if scope != FlatpakScope::User {
            return Err(BackendError::UnsupportedOp(
                "flatpak `--delete-data` is only supported for `--user` installations".to_owned(),
            ));
        }
        return run_per_pkg_group(ctx, &fp, pkgs, true, apply);
    }
    if apply {
        fp.apply_remove_many(pkgs)
    } else {
        fp.plan_remove_many(pkgs)
    }
}

#[cfg(feature = "provider-flatpak")]
pub(crate) fn exec_flatpak_explicit_scope(
    ctx: &DispatchCtx<'_>,
    scope: FlatpakScope,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    let out = run_flatpak_scoped_group(ctx, scope, pkgs, delete_data, apply)?;
    Ok((out, scope == FlatpakScope::System))
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
fn run_user_and_system_groups<F>(
    user_pkgs: &[String],
    sys_pkgs: &[String],
    delete_data: bool,
    delete_err: &str,
    mut run_group: F,
) -> Result<(ActionOutcome, bool), BackendError>
where
    F: FnMut(bool, &[String]) -> Result<ActionOutcome, BackendError>,
{
    let has_sys = !sys_pkgs.is_empty();
    if delete_data && has_sys {
        return Err(BackendError::UnsupportedOp(delete_err.to_owned()));
    }
    let mut outs = Vec::new();
    if !user_pkgs.is_empty() {
        outs.push(run_group(false, user_pkgs)?);
    }
    if has_sys {
        outs.push(run_group(true, sys_pkgs)?);
    }
    Ok((merge_outcomes(outs), has_sys))
}

#[cfg(feature = "provider-flatpak")]
pub(crate) fn exec_flatpak_batch(
    ctx: &DispatchCtx<'_>,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    if let Some(scope) = ctx.cli.scope_override() {
        return exec_flatpak_explicit_scope(ctx, scope, pkgs, delete_data, apply);
    }
    let user_fp =
        FlatpakProvider::new(FlatpakScope::User, ctx.runner).with_offline(ctx.config.offline);
    let sys_fp =
        FlatpakProvider::new(FlatpakScope::System, ctx.runner).with_offline(ctx.config.offline);
    let user_list = user_fp.list(ListFilter::Installed)?;
    let sys_list = sys_fp.list(ListFilter::Installed)?;
    let (user_pkgs, sys_pkgs) = partition_by_scope_membership(
        pkgs,
        &user_list,
        &sys_list,
        ctx.config.flatpak_scope_setting,
        "flatpak",
    )?;
    run_user_and_system_groups(
        &user_pkgs,
        &sys_pkgs,
        delete_data,
        "flatpak `--delete-data` is only supported for `--user` installations",
        |is_sys, group| {
            let scope = if is_sys {
                FlatpakScope::System
            } else {
                FlatpakScope::User
            };
            run_flatpak_scoped_group(ctx, scope, group, delete_data, apply)
        },
    )
}

#[cfg(feature = "provider-tarball")]
fn configured_tarball_provider<'a>(
    ctx: &DispatchCtx<'a>,
    scope: StateScope,
) -> TarballProvider<'a> {
    TarballProvider::from_env(scope, None, ctx.runner)
        .with_accelerator(
            ctx.config.downloads.accelerator,
            ctx.config.downloads.parallel,
        )
        .with_backup_policy(
            ctx.config.rollback.backup_on_overwrite,
            usize::try_from(ctx.config.rollback.max_backups).unwrap_or(usize::MAX),
        )
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn exec_tarball_explicit_scope(
    ctx: &DispatchCtx<'_>,
    scope: StateScope,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    let tb = configured_tarball_provider(ctx, scope);
    let elev = scope == StateScope::System;
    run_per_pkg_group(ctx, &tb, pkgs, delete_data, apply).map(|o| (o, elev))
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn exec_tarball_batch_auto(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    pkgs: &[String],
    delete_data: bool,
    apply: bool,
) -> Result<(ActionOutcome, bool), BackendError> {
    if ctx.cli.user || ctx.cli.system {
        let elev = provider.requires_elevation_for(&MutatingOp::Remove {
            pkg: pkgs[0].clone(),
            delete_data,
        });
        return run_per_pkg_group(ctx, provider, pkgs, delete_data, apply).map(|o| (o, elev));
    }
    let user_tb = configured_tarball_provider(ctx, StateScope::User);
    let sys_tb = configured_tarball_provider(ctx, StateScope::System);
    let user_list = user_tb.list(ListFilter::Installed)?;
    let sys_list = sys_tb.list(ListFilter::Installed)?;
    let (user_pkgs, sys_pkgs) = partition_by_scope_membership(
        pkgs,
        &user_list,
        &sys_list,
        ctx.config.tarball_scope_setting,
        "tarball",
    )?;
    run_user_and_system_groups(
        &user_pkgs,
        &sys_pkgs,
        delete_data,
        "`tarball` `--delete-data` is only supported for user-scope installations",
        |is_sys, group| {
            let tb = if is_sys { &sys_tb } else { &user_tb };
            run_per_pkg_group(ctx, tb, group, delete_data, apply)
        },
    )
}
