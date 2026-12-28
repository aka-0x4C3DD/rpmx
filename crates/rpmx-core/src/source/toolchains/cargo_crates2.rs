//! Cargo `.crates2.json` / `.crates.toml` metadata parsing and safe fallback uninstall.

use std::collections::HashSet;
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};

use crate::adapter::{ActionOutcome, BackendError, MutatingOp, op_action_and_changes};
use crate::events::PlannedChange;
use crate::source::{ensure_unprivileged_for_data_cleanup, safe_single_component};

static CRATES2_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn crates_io(ctx: &str, path: &Path, err: impl Display) -> BackendError {
    BackendError::Io(format!("{ctx} `{}`: {err}", path.display()))
}

/// Parsed crate record extracted from `$CARGO_HOME/.crates2.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrateInstallRecord {
    pub key: String,
    pub name: String,
    pub version: String,
    pub bins: Vec<String>,
}

/// Parses `$CARGO_HOME/.crates2.json` entries (name, version, binaries), returning empty on missing/invalid files.
pub(crate) fn read_crates2_records(path: &Path) -> Vec<CrateInstallRecord> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(installs) = json.get("installs").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<CrateInstallRecord> = installs
        .iter()
        .filter_map(|(key, entry)| {
            let mut parts = key.split_whitespace();
            let (name, ver) = (parts.next()?, parts.next()?);
            let bins = entry
                .get("bins")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some(CrateInstallRecord {
                key: key.clone(),
                name: name.to_owned(),
                version: ver.to_owned(),
                bins,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Builds a `cargo-binstall` `Remove` outcome enriched with `$CARGO_HOME/bin/<bin>` paths when known.
pub(crate) fn format_cargo_remove_outcome(
    cargo_home: &Path,
    pkg: &str,
    op: &MutatingOp,
) -> ActionOutcome {
    let (_action, base_summary, mut changes) = op_action_and_changes(op, "cargo-binstall");
    let bin_dir = cargo_home.join("bin");
    let bins: Vec<String> = read_crates2_records(&cargo_home.join(".crates2.json"))
        .into_iter()
        .find(|rec| rec.name.eq_ignore_ascii_case(pkg))
        .map(|rec| {
            rec.bins
                .into_iter()
                .filter(|b| safe_single_component(b, "Cargo bin").is_ok())
                .map(|b| bin_dir.join(b).display().to_string())
                .collect()
        })
        .unwrap_or_default();
    changes.extend(bins.iter().map(|name| PlannedChange {
        action: "remove".to_owned(),
        name: name.clone(),
        version: None,
        source: "cargo-binstall".to_owned(),
    }));
    let summary = if bins.is_empty() {
        format!("{base_summary} (cargo-binstall)")
    } else {
        format!("{base_summary} [{}] (cargo-binstall)", bins.join(", "))
    };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

/// Safely removes `pkg` using `.crates2.json` binary manifests when `cargo` itself is absent.
pub(crate) fn fallback_remove_crate(cargo_home: &Path, pkg: &str) -> Result<(), BackendError> {
    ensure_unprivileged_for_data_cleanup()?;
    let crates2_path = cargo_home.join(".crates2.json");
    let mut json = read_verified_crates2_value(&crates2_path, pkg)?;
    let (matched_keys, bins_to_unlink) = collect_crate_unlink_plan(&json, pkg)?;
    let verified_paths = verify_bin_unlink_targets(&cargo_home.join("bin"), &bins_to_unlink)?;
    let crates_toml = cargo_home.join(".crates.toml");
    let has_toml = verify_optional_regular_file(&crates_toml, "Cargo .crates.toml")?;
    for path in &verified_paths {
        unlink_optional_regular_file(path)?;
    }
    persist_crates_removal(
        &crates2_path,
        &mut json,
        &matched_keys,
        has_toml.then_some(crates_toml.as_path()),
    )
}

fn unlink_optional_regular_file(path: &Path) -> Result<(), BackendError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(crates_io("failed removing Cargo binary", path, e)),
    }
}

fn persist_crates_removal(
    crates2_path: &Path,
    json: &mut Value,
    matched_keys: &[String],
    crates_toml: Option<&Path>,
) -> Result<(), BackendError> {
    if let Some(installs) = json.get_mut("installs").and_then(Value::as_object_mut) {
        for key in matched_keys {
            installs.remove(key);
        }
    }
    let rendered = serde_json::to_string_pretty(json)
        .map_err(|e| crates_io("failed serializing", crates2_path, e))?;
    write_atomic_sibling(crates2_path, format!("{rendered}\n").as_bytes())?;
    if let Some(toml_path) = crates_toml {
        prune_crates_toml_v1(toml_path, matched_keys)?;
    }
    Ok(())
}

fn verify_optional_regular_file(path: &Path, label: &str) -> Result<bool, BackendError> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(crates_io(&format!("failed inspecting {label}"), path, e)),
        Ok(m) => m,
    };
    // `symlink_metadata` uses `lstat`, so `is_file()` is false for symlinks.
    if !meta.is_file() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlinked/non-regular {label} `{}`",
            path.display()
        )));
    }
    Ok(true)
}

fn read_verified_crates2_value(crates2_path: &Path, pkg: &str) -> Result<Value, BackendError> {
    if !verify_optional_regular_file(crates2_path, "Cargo .crates2.json")? {
        return Err(BackendError::NotFound(pkg.to_owned()));
    }
    let raw = fs::read_to_string(crates2_path)
        .map_err(|e| crates_io("failed reading", crates2_path, e))?;
    serde_json::from_str::<Value>(&raw)
        .map_err(|e| crates_io("invalid Cargo metadata", crates2_path, e))
}

fn collect_crate_unlink_plan(
    json: &Value,
    pkg: &str,
) -> Result<(Vec<String>, Vec<String>), BackendError> {
    let installs = json
        .get("installs")
        .and_then(Value::as_object)
        .ok_or_else(|| BackendError::NotFound(pkg.to_owned()))?;
    let mut matched_keys: Vec<String> = installs
        .keys()
        .filter(|k| k.split_whitespace().next() == Some(pkg))
        .cloned()
        .collect();
    if matched_keys.is_empty() {
        matched_keys = installs
            .keys()
            .filter(|k| {
                k.split_whitespace()
                    .next()
                    .is_some_and(|n| n.eq_ignore_ascii_case(pkg))
            })
            .cloned()
            .collect();
    }
    if matched_keys.is_empty() {
        return Err(BackendError::NotFound(pkg.to_owned()));
    }
    let matched_set: HashSet<&str> = matched_keys.iter().map(String::as_str).collect();
    let target_bins = extract_validated_bins(installs, &matched_keys, pkg)?;
    let shared_bins = collect_other_crate_bins(installs, &matched_set);
    Ok((
        matched_keys.clone(),
        target_bins
            .into_iter()
            .filter(|b| !shared_bins.contains(b.as_str()))
            .collect(),
    ))
}

fn extract_validated_bins(
    installs: &Map<String, Value>,
    matched_keys: &[String],
    pkg: &str,
) -> Result<Vec<String>, BackendError> {
    let mut out = Vec::new();
    for key in matched_keys {
        let Some(arr) = installs
            .get(key)
            .and_then(|v| v.get("bins"))
            .and_then(Value::as_array)
        else {
            return Err(BackendError::UnsupportedOp(format!(
                "cannot uninstall `{pkg}` without `cargo`: no `bins` manifest"
            )));
        };
        for item in arr {
            let bin = item.as_str().ok_or_else(|| {
                BackendError::UnsupportedOp(format!("invalid bin entry for `{pkg}`"))
            })?;
            safe_single_component(bin, "Cargo binary name")?;
            if !out.iter().any(|existing| existing == bin) {
                out.push(bin.to_owned());
            }
        }
    }
    if out.is_empty() {
        return Err(BackendError::UnsupportedOp(format!(
            "cannot uninstall `{pkg}` without `cargo`: empty `bins` list"
        )));
    }
    Ok(out)
}

fn collect_other_crate_bins<'a>(
    installs: &'a Map<String, Value>,
    matched_set: &HashSet<&str>,
) -> HashSet<&'a str> {
    let mut shared = HashSet::new();
    for (key, val) in installs {
        if !matched_set.contains(key.as_str())
            && let Some(arr) = val.get("bins").and_then(Value::as_array)
        {
            shared.extend(arr.iter().filter_map(Value::as_str));
        }
    }
    shared
}

fn verify_bin_dir_canon(bin_dir: &Path) -> Result<Option<PathBuf>, BackendError> {
    let meta = match fs::symlink_metadata(bin_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crates_io("failed inspecting Cargo bin dir", bin_dir, e)),
        Ok(m) => m,
    };
    // `symlink_metadata` uses `lstat`, so `is_dir()` is false for symlinks.
    if !meta.is_dir() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlinked Cargo bin dir `{}`",
            bin_dir.display()
        )));
    }
    fs::canonicalize(bin_dir)
        .map(Some)
        .map_err(|e| crates_io("failed canonicalizing Cargo bin dir", bin_dir, e))
}

fn verify_single_bin_target(
    bin_dir: &Path,
    canon_dir: &Path,
    bin: &str,
) -> Result<Option<PathBuf>, BackendError> {
    let cand = bin_dir.join(bin);
    if !verify_optional_regular_file(&cand, "Cargo binary")? {
        return Ok(None);
    }
    let canon = fs::canonicalize(&cand)
        .map_err(|e| crates_io("failed canonicalizing Cargo binary", &cand, e))?;
    if canon.parent() != Some(canon_dir) {
        return Err(BackendError::UnsupportedOp(format!(
            "Cargo binary `{}` escapes bin dir",
            canon.display()
        )));
    }
    Ok(Some(cand))
}

fn verify_bin_unlink_targets(
    bin_dir: &Path,
    bins: &[String],
) -> Result<Vec<PathBuf>, BackendError> {
    if bins.is_empty() {
        return Ok(Vec::new());
    }
    let Some(canon_dir) = verify_bin_dir_canon(bin_dir)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for bin in bins {
        if let Some(cand) = verify_single_bin_target(bin_dir, &canon_dir, bin)? {
            out.push(cand);
        }
    }
    Ok(out)
}

fn should_drop_crates_toml_line(in_v1: &mut bool, line: &str, matched_keys: &[String]) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        *in_v1 = trimmed == "[v1]";
        return false;
    }
    *in_v1
        && trimmed
            .strip_prefix('"')
            .and_then(|r| r.split_once('"'))
            .is_some_and(|(k, _)| matched_keys.iter().any(|m| m == k))
}

fn prune_crates_toml_v1(path: &Path, matched_keys: &[String]) -> Result<(), BackendError> {
    let raw = fs::read_to_string(path).map_err(|e| crates_io("failed reading", path, e))?;
    let (mut in_v1, mut changed, mut kept) = (false, false, Vec::new());
    for line in raw.lines() {
        if should_drop_crates_toml_line(&mut in_v1, line, matched_keys) {
            changed = true;
        } else {
            kept.push(line);
        }
    }
    if changed {
        let suffix = if raw.ends_with('\n') { "\n" } else { "" };
        write_atomic_sibling(path, format!("{}{suffix}", kept.join("\n")).as_bytes())?;
    }
    Ok(())
}

fn write_atomic_sibling(dest: &Path, bytes: &[u8]) -> Result<(), BackendError> {
    let parent = dest.parent().ok_or_else(|| {
        BackendError::UnsupportedOp(format!("cannot rewrite `{}`", dest.display()))
    })?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("crates.tmp");
    let seq = CRATES2_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| crates_io("failed creating", &tmp, e))?;
    if let Err(err) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(crates_io("failed writing", &tmp, err));
    }
    drop(f);
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        crates_io("failed replacing", dest, e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlink_and_verify_helpers_handle_not_found_vs_not_dir_io_errors() {
        let seq = CRATES2_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("crates2-unit-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let reg = dir.join("notdir");
        fs::write(&reg, b"x").expect("write reg");
        assert!(unlink_optional_regular_file(&dir.join("absent")).is_ok());
        assert!(unlink_optional_regular_file(&reg.join("child")).is_err());
        assert!(verify_optional_regular_file(&reg.join("child"), "lbl").is_err());
        assert!(verify_bin_dir_canon(&reg.join("child")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
