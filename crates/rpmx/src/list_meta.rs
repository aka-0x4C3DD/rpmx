//! Additive `rpmx list --installed --include-meta` payload construction and text formatting.

use std::collections::HashSet;

use rpmx_core::adapter::{OstreeOverridesSummary, PackageSummary, is_protected_system_package};
use rpmx_core::events::ExitCode;
#[cfg(feature = "provider-appimage")]
use rpmx_core::source::AppImageProvider;
use serde::Serialize;
use serde_json::Value;

use crate::{
    DispatchCtx, emit_done, emit_items, emit_query_result, fail_backend, list_installed_packages,
};

/// Discovered external `AppImage` entry serialized inside `installed-meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalAppImageMeta {
    /// Derived application identifier.
    pub id: String,
    /// Absolute path to the external `.AppImage` binary.
    pub binary_path: String,
    /// Verified `.desktop` launcher file paths referencing `binary_path`.
    pub desktop_paths: Vec<String>,
}

/// Additive metadata item emitted after `package` items by `rpmx list --installed --include-meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstalledMeta {
    /// Whether `user_installed_native` was populated by the active native backend.
    pub user_installed_known: bool,
    /// Sorted list of explicitly user-installed native package names.
    pub user_installed_native: Vec<String>,
    /// Sorted list of installed native package names protected against removal.
    pub protected_native: Vec<String>,
    /// Discovered unadopted external user `AppImage` binaries.
    pub external_appimages: Vec<ExternalAppImageMeta>,
    /// Active Fedora Atomic (`rpm-ostree`) layered/override state, or `null`.
    pub ostree_overrides: Option<OstreeOverridesSummary>,
}

/// Dispatches `rpmx list`, optionally appending an `installed-meta` item after `package` items.
pub(crate) fn dispatch_list_command(
    ctx: &DispatchCtx<'_>,
    updates: bool,
    include_meta: bool,
) -> ExitCode {
    if updates {
        return emit_query_result(
            ctx.cli.output,
            "package",
            ctx.collect_updates(),
            "package(s)",
        );
    }
    emit_installed_with_meta(ctx, include_meta)
}

fn emit_installed_with_meta(ctx: &DispatchCtx<'_>, include_meta: bool) -> ExitCode {
    let items = match list_installed_packages(ctx) {
        Ok(items) => items,
        Err(err) => return fail_backend(ctx.cli.output, &err),
    };
    let pkg_count = items.len();
    if let Err(code) = emit_items(ctx.cli.output, "package", &items) {
        return code;
    }
    if include_meta {
        let meta = build_installed_meta(ctx, &items);
        if let Err(code) = emit_items(ctx.cli.output, "installed-meta", &[meta]) {
            return code;
        }
    }
    emit_done(
        ctx.cli.output,
        ExitCode::Ok,
        false,
        false,
        Some(format!("Listed {pkg_count} package(s)")),
    )
}

/// Collects installed metadata (`user_installed_native`, `protected_native`, external `AppImage`s, ostree overrides).
pub(crate) fn build_installed_meta(
    ctx: &DispatchCtx<'_>,
    items: &[PackageSummary],
) -> InstalledMeta {
    let native_enabled = ctx.ordered.iter().any(|p| p.id() == "native");
    let (user_installed_known, user_installed_native) = if native_enabled {
        sorted_user_installed(ctx.native_adapter.user_installed_packages())
    } else {
        (false, Vec::new())
    };
    let mut protected_native: Vec<String> = items
        .iter()
        .filter(|p| p.source == "native" && is_protected_system_package(&p.name))
        .map(|p| p.name.clone())
        .collect();
    protected_native.sort_unstable();
    protected_native.dedup();
    let ostree_overrides = native_enabled
        .then(|| ctx.native_adapter.ostree_overrides_summary())
        .flatten();
    InstalledMeta {
        user_installed_known,
        user_installed_native,
        protected_native,
        external_appimages: collect_external_appimage_meta(ctx),
        ostree_overrides,
    }
}

fn sorted_user_installed(opt: Option<HashSet<String>>) -> (bool, Vec<String>) {
    let Some(set) = opt else {
        return (false, Vec::new());
    };
    let mut names: Vec<String> = set.into_iter().collect();
    names.sort_unstable();
    (true, names)
}

fn collect_external_appimage_meta(ctx: &DispatchCtx<'_>) -> Vec<ExternalAppImageMeta> {
    #[cfg(feature = "provider-appimage")]
    {
        if ctx.cli.system || !ctx.ordered.iter().any(|p| p.id() == "appimage") {
            return Vec::new();
        }
        let provider = AppImageProvider::from_env(ctx.runner).with_appimage_config(
            ctx.config.appimage.dir.as_deref(),
            ctx.config.appimage.desktop_entry,
        );
        provider
            .discover_external_appimages()
            .unwrap_or_default()
            .into_iter()
            .map(|ext| ExternalAppImageMeta {
                id: ext.id,
                binary_path: ext.binary_path.to_string_lossy().into_owned(),
                desktop_paths: ext
                    .desktop_paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            })
            .collect()
    }
    #[cfg(not(feature = "provider-appimage"))]
    {
        let _ = ctx;
        Vec::new()
    }
}

/// Renders a concise text summary for `installed-meta` when external `AppImage`s or overrides exist.
pub(crate) fn format_installed_meta_text(data: &Value) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(arr) = data["external_appimages"].as_array()
        && !arr.is_empty()
    {
        lines.push(format!("External AppImages ({}):", arr.len()));
        for ext in arr {
            let id = ext["id"].as_str().unwrap_or("");
            let bin = ext["binary_path"].as_str().unwrap_or("");
            lines.push(format!("  {id}  {bin}"));
        }
    }
    if let Some(ov) = data["ostree_overrides"].as_object() {
        append_ostree_meta_lines(ov, &mut lines);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn append_ostree_meta_lines(ov: &serde_json::Map<String, Value>, lines: &mut Vec<String>) {
    let sections = [
        ("Layered", "layered_packages"),
        ("Base removals", "base_removals"),
        ("Local replacements", "base_local_replacements"),
        ("Remote replacements", "base_remote_replacements"),
    ];
    let mut body = Vec::new();
    for (label, key) in sections {
        push_override_csv(&mut body, label, ov.get(key));
    }
    if ov.get("staged_pending").and_then(Value::as_bool) == Some(true) {
        let msg = ov
            .get("staged_summary")
            .and_then(Value::as_str)
            .unwrap_or("Pending staged deployment (reboot required)");
        body.push(format!("  Staged: {msg}"));
    }
    if !body.is_empty() {
        lines.push("Ostree overrides:".to_owned());
        lines.extend(body);
    }
}

fn push_override_csv(body: &mut Vec<String>, label: &str, val: Option<&Value>) {
    let Some(arr) = val.and_then(Value::as_array) else {
        return;
    };
    let items: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
    if !items.is_empty() {
        body.push(format!("  {label}: {}", items.join(", ")));
    }
}
