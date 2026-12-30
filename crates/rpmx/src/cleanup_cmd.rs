//! `rpmx cleanup` execution across native autoremove/unneeded and Flatpak unused runtimes.

use std::sync::atomic::Ordering;

use rpmx_core::adapter::{ActionOutcome, BackendError, is_effective_root};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::config::FlatpakScope;
use rpmx_core::events::ExitCode;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;

use crate::lifecycle_cmds::{PlanPromptMeta, emit_apply_result, emit_plan_or_confirm};
use crate::{CleanupFlatpakScope, DispatchCtx, check_ambiguous_scope, emit_failure, fail_backend};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupTarget {
    Both,
    NativeOnly,
    #[cfg(feature = "provider-flatpak")]
    FlatpakOnly,
}

/// Runs `rpmx cleanup [--from <native|flatpak>] [--flatpak-scope <user|system>]`.
pub(crate) fn run_cleanup(
    ctx: &DispatchCtx<'_>,
    from: Option<&str>,
    flatpak_scope: Option<CleanupFlatpakScope>,
) -> ExitCode {
    let target = match parse_cleanup_target(ctx, from) {
        Ok(t) => t,
        Err(code) => return code,
    };
    if let Err(code) = check_flatpak_scope_conflicts(ctx, target, flatpak_scope) {
        return code;
    }
    let (use_native, use_flatpak) = resolve_cleanup_flags(ctx, target);
    let apply = !ctx.cli.dry_run && ctx.cli.yes;
    if let Err(code) = check_cleanup_apply_scope(ctx, use_flatpak, flatpak_scope, apply) {
        return code;
    }
    match execute_cleanup_backends(ctx, use_native, use_flatpak, flatpak_scope, apply) {
        Ok((outcome, _, _)) if apply => emit_apply_result(ctx.cli.output, Ok(outcome)),
        Ok((outcome, source, requires_elevation)) => {
            let meta = PlanPromptMeta {
                action: "cleanup",
                source,
                requires_elevation,
            };
            emit_plan_or_confirm(ctx.cli.output, ctx.cli.dry_run, &meta, outcome)
        }
        Err(err) => fail_backend(ctx.cli.output, &err),
    }
}

fn check_flatpak_scope_conflicts(
    ctx: &DispatchCtx<'_>,
    target: CleanupTarget,
    flatpak_scope: Option<CleanupFlatpakScope>,
) -> Result<(), ExitCode> {
    let Some(fp_scope) = flatpak_scope else {
        return Ok(());
    };
    if target == CleanupTarget::NativeOnly {
        return Err(fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "`--flatpak-scope` cannot be combined with `--from native`".to_owned(),
            ),
        ));
    }
    let conflict = (ctx.cli.user && fp_scope == CleanupFlatpakScope::System)
        || (ctx.cli.system && fp_scope == CleanupFlatpakScope::User);
    if conflict {
        return Err(fail_backend(
            ctx.cli.output,
            &BackendError::UnsupportedOp(
                "`--flatpak-scope` conflicts with `--user`/`--system`".to_owned(),
            ),
        ));
    }
    Ok(())
}

fn parse_cleanup_target(
    ctx: &DispatchCtx<'_>,
    from: Option<&str>,
) -> Result<CleanupTarget, ExitCode> {
    let output = ctx.cli.output;
    let Some(src) = from else {
        return Ok(CleanupTarget::Both);
    };
    if src.eq_ignore_ascii_case("native") {
        if ctx.cli.user {
            return Err(fail_backend(
                output,
                &BackendError::UnsupportedOp(
                    "native cleanup requires system scope; omit `--user`".to_owned(),
                ),
            ));
        }
        return Ok(CleanupTarget::NativeOnly);
    }
    if src.eq_ignore_ascii_case("flatpak") {
        #[cfg(not(feature = "provider-flatpak"))]
        return Err(fail_backend(
            output,
            &BackendError::UnsupportedOp("`flatpak` provider feature is disabled".to_owned()),
        ));
        #[cfg(feature = "provider-flatpak")]
        return Ok(CleanupTarget::FlatpakOnly);
    }
    if ctx
        .registry
        .iter()
        .any(|e| e.provider.id().eq_ignore_ascii_case(src))
    {
        return Err(fail_backend(
            output,
            &BackendError::UnsupportedOp(format!(
                "source `{src}` does not support `cleanup` (supported: native, flatpak)"
            )),
        ));
    }
    Err(emit_failure(
        output,
        ExitCode::NotFound,
        "unknown_source",
        &format!("Source `{src}` is not available on this host."),
        Some("Cleanup supports `native` and `flatpak`.".to_owned()),
    ))
}

fn resolve_cleanup_flags(ctx: &DispatchCtx<'_>, target: CleanupTarget) -> (bool, bool) {
    let use_native = match target {
        CleanupTarget::Both => ctx.ordered.iter().any(|p| p.id() == "native") && !ctx.cli.user,
        CleanupTarget::NativeOnly => true,
        #[cfg(feature = "provider-flatpak")]
        CleanupTarget::FlatpakOnly => false,
    };
    let use_flatpak = match target {
        CleanupTarget::Both => {
            cfg!(feature = "provider-flatpak") && ctx.ordered.iter().any(|p| p.id() == "flatpak")
        }
        #[cfg(feature = "provider-flatpak")]
        CleanupTarget::FlatpakOnly => true,
        CleanupTarget::NativeOnly => false,
    };
    (use_native, use_flatpak)
}

fn cleanup_flatpak(
    ctx: &DispatchCtx<'_>,
    flatpak_scope: Option<CleanupFlatpakScope>,
    apply: bool,
) -> (Result<ActionOutcome, BackendError>, bool) {
    #[cfg(feature = "provider-flatpak")]
    {
        let scope = flatpak_scope
            .map(FlatpakScope::from)
            .or_else(|| ctx.cli.scope_override())
            .unwrap_or(ctx.config.effective_flatpak_scope());
        let fp = FlatpakProvider::new(scope, ctx.runner).with_offline(ctx.config.offline);
        let res = if apply {
            fp.apply_remove_unused()
        } else {
            fp.plan_remove_unused()
        };
        (res, scope == FlatpakScope::System)
    }
    #[cfg(not(feature = "provider-flatpak"))]
    {
        let _ = (ctx, flatpak_scope, apply);
        (
            Err(BackendError::UnsupportedOp(
                "`flatpak` provider feature is disabled".to_owned(),
            )),
            false,
        )
    }
}

fn cleanup_summary_text(native: &ActionOutcome, flatpak: &ActionOutcome, apply: bool) -> String {
    match (!native.changes.is_empty(), !flatpak.changes.is_empty()) {
        (true, false) => native.summary.clone(),
        (false, true) => flatpak.summary.clone(),
        (true, true) => format!("{}; {}", native.summary, flatpak.summary),
        (false, false) if apply => {
            "No unused native packages or Flatpak runtimes removed".to_owned()
        }
        (false, false) => "No unused native packages or Flatpak runtimes to remove".to_owned(),
    }
}

fn cleanup_source_tag(n_non_empty: bool, f_non_empty: bool) -> &'static str {
    if n_non_empty == f_non_empty {
        "mixed"
    } else if n_non_empty {
        "native"
    } else {
        "flatpak"
    }
}

fn combine_cleanup_pair(
    native: ActionOutcome,
    flatpak: ActionOutcome,
    flatpak_sys: bool,
    apply: bool,
) -> (ActionOutcome, &'static str, bool) {
    let n_non_empty = !native.changes.is_empty();
    let f_non_empty = !flatpak.changes.is_empty();
    let summary = cleanup_summary_text(&native, &flatpak, apply);
    let source = cleanup_source_tag(n_non_empty, f_non_empty);
    let mut changes = native.changes;
    changes.extend(flatpak.changes);
    let fp_elev = flatpak_sys && f_non_empty;
    let elevates = (n_non_empty || fp_elev) && !is_effective_root();
    let outcome = ActionOutcome {
        staged: native.staged || flatpak.staged,
        reboot_required: native.reboot_required || flatpak.reboot_required,
        summary,
        changes,
    };
    (outcome, source, elevates)
}

fn is_optional_cleanup_unsupported(err: &BackendError) -> bool {
    let BackendError::UnsupportedOp(msg) = err else {
        return false;
    };
    !msg.contains("protected")
        && (msg.contains("does not support orphan package cleanup")
            || msg.contains("is not compiled in"))
}

fn collect_cleanup_part(
    res: Result<ActionOutcome, BackendError>,
    source: &'static str,
    elev_capable: bool,
    parts: &mut Vec<(&'static str, ActionOutcome, bool)>,
    first_unsup: &mut Option<BackendError>,
) -> Result<(), BackendError> {
    match res {
        Ok(out) => parts.push((source, out, elev_capable)),
        Err(err) if is_optional_cleanup_unsupported(&err) => {
            if first_unsup.is_none() {
                *first_unsup = Some(err);
            }
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

fn finish_cleanup_parts(
    mut parts: Vec<(&'static str, ActionOutcome, bool)>,
    first_unsup: Option<BackendError>,
    apply: bool,
) -> Result<(ActionOutcome, &'static str, bool), BackendError> {
    if parts.is_empty() {
        if let Some(err) = first_unsup {
            return Err(err);
        }
        return Ok((
            ActionOutcome {
                staged: false,
                reboot_required: false,
                summary: "No cleanup-capable sources enabled in this scope".to_owned(),
                changes: Vec::new(),
            },
            "mixed",
            false,
        ));
    }
    if parts.len() == 1 {
        let (src, out, elev_capable) = parts.remove(0);
        let elev = elev_capable && !out.changes.is_empty() && !is_effective_root();
        return Ok((out, src, elev));
    }
    let (_, n, _) = parts.remove(0);
    let (_, f, fp_sys) = parts.remove(0);
    Ok(combine_cleanup_pair(n, f, fp_sys, apply))
}

fn check_cleanup_apply_scope(
    ctx: &DispatchCtx<'_>,
    use_flatpak: bool,
    flatpak_scope: Option<CleanupFlatpakScope>,
    apply: bool,
) -> Result<(), ExitCode> {
    if apply
        && use_flatpak
        && flatpak_scope.is_none()
        && let Some(code) = check_ambiguous_scope(ctx.cli, ctx.config, "flatpak")
    {
        return Err(code);
    }
    Ok(())
}

fn execute_cleanup_backends(
    ctx: &DispatchCtx<'_>,
    use_native: bool,
    use_flatpak: bool,
    flatpak_scope: Option<CleanupFlatpakScope>,
    apply: bool,
) -> Result<(ActionOutcome, &'static str, bool), BackendError> {
    if apply {
        ctx.stream_progress.store(true, Ordering::SeqCst);
    }
    let mut parts = Vec::new();
    let mut first_unsup = None;
    let mut res = Ok(());
    if use_native {
        let n_res = if apply {
            ctx.native_adapter.apply_autoremove()
        } else {
            ctx.native_adapter.plan_autoremove()
        };
        res = collect_cleanup_part(n_res, "native", true, &mut parts, &mut first_unsup);
    }
    if res.is_ok() && use_flatpak {
        let (f_res, fp_sys) = cleanup_flatpak(ctx, flatpak_scope, apply);
        res = collect_cleanup_part(f_res, "flatpak", fp_sys, &mut parts, &mut first_unsup);
    }
    ctx.stream_progress.store(false, Ordering::SeqCst);
    res?;
    finish_cleanup_parts(parts, first_unsup, apply)
}

#[cfg(test)]
mod tests {
    use rpmx_core::events::PlannedChange;

    use super::*;

    fn dummy_outcome(changes: usize, staged: bool, reboot: bool, summary: &str) -> ActionOutcome {
        ActionOutcome {
            staged,
            reboot_required: reboot,
            summary: summary.to_owned(),
            changes: (0..changes)
                .map(|i| PlannedChange {
                    action: "remove".to_owned(),
                    name: format!("pkg-{i}"),
                    version: None,
                    source: "native".to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn cleanup_tags_pairs_and_single_part_elevation_work_accurately() {
        assert_eq!(cleanup_source_tag(false, false), "mixed");
        assert_eq!(cleanup_source_tag(true, true), "mixed");
        assert_eq!(cleanup_source_tag(true, false), "native");
        assert_eq!(cleanup_source_tag(false, true), "flatpak");

        let (out_fp, src_fp, elev_fp) = combine_cleanup_pair(
            dummy_outcome(0, true, false, ""),
            dummy_outcome(1, false, true, "Removed unused runtime"),
            false,
            false,
        );
        assert_eq!(src_fp, "flatpak");
        assert!(!elev_fp);
        assert!(out_fp.staged && out_fp.reboot_required);

        let (_, src_nat, elev_nat) = combine_cleanup_pair(
            dummy_outcome(1, false, false, "Removed orphan"),
            dummy_outcome(0, false, false, ""),
            false,
            false,
        );
        assert_eq!(src_nat, "native");
        assert_eq!(elev_nat, !is_effective_root());

        assert!(!is_optional_cleanup_unsupported(
            &BackendError::UnsupportedOp(
                "protected package does not support orphan package cleanup".to_owned()
            )
        ));
        assert!(is_optional_cleanup_unsupported(
            &BackendError::UnsupportedOp("host does not support orphan package cleanup".to_owned())
        ));

        let (_, _, s_elev_off) = finish_cleanup_parts(
            vec![("flatpak", dummy_outcome(1, false, false, "x"), false)],
            None,
            false,
        )
        .unwrap();
        assert!(!s_elev_off);
        let (_, _, s_empty) = finish_cleanup_parts(
            vec![("native", dummy_outcome(0, false, false, "x"), true)],
            None,
            false,
        )
        .unwrap();
        assert!(!s_empty);
    }
}
