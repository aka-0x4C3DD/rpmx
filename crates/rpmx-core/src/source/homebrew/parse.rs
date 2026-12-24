//! `Homebrew` `CLI` and formulas `API` `JSON` output parsing helpers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::adapter::{BackendError, PackageDetails, PackageSummary, RepoSource};

use super::paths::MAX_FORMULA_INDEX_BYTES;
use super::validate::{canonical_formula_key, canonical_tap_id, short_formula_name};

/// Maximum formula candidates returned per `search` query.
pub(super) const SEARCH_RESULT_LIMIT: usize = 50;

/// Returns `true` when a `curl -fsSL` exit-22 error reports an HTTP `404` status.
pub(super) fn is_curl_http_404(stderr: &str) -> bool {
    let trimmed = stderr.trim();
    trimmed == "404" || trimmed.contains(" 404")
}

/// Constructs a standardized [`PackageSummary`] for a `Homebrew` formula.
pub(super) fn homebrew_summary(
    name: String,
    version: Option<String>,
    installed: bool,
    summary: Option<String>,
) -> PackageSummary {
    PackageSummary {
        name,
        version,
        source: "homebrew".to_owned(),
        installed,
        summary,
        verified: Some(false),
        scope: installed.then(|| "user".to_owned()),
    }
}

/// Parses one `brew list --formula --versions` output line into `(formula, version)`.
fn parse_list_version_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    let name = parts.next()?;
    let ver = parts.last()?;
    Some((name.to_owned(), ver.to_owned()))
}

/// Parses `brew list --formula --versions` output into `(formula, version)` pairs.
pub(super) fn parse_brew_list_versions(stdout: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> =
        stdout.lines().filter_map(parse_list_version_line).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Yields non-header formula tokens from `brew search --formula` text output.
fn search_tokens(stdout: &str) -> impl Iterator<Item = &str> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("==>"))
        .flat_map(str::split_whitespace)
        .filter(|tok| !tok.starts_with("==>") && !tok.starts_with('('))
}

/// Parses `brew search --formula` text lines while skipping section headers.
pub(super) fn parse_brew_search_lines(
    stdout: &str,
    installed: &HashMap<String, String>,
) -> Vec<PackageSummary> {
    search_tokens(stdout)
        .take(SEARCH_RESULT_LIMIT)
        .map(|tok| {
            let inst_ver = installed.get(&canonical_formula_key(tok)).cloned();
            let is_inst = inst_ver.is_some();
            homebrew_summary(tok.to_owned(), inst_ver, is_inst, None)
        })
        .collect()
}

/// Merges deduplicated tap formula matches into `core_hits` up to [`SEARCH_RESULT_LIMIT`].
pub(super) fn merge_tap_search_hits(
    core_hits: &mut Vec<PackageSummary>,
    tap_hits: Vec<PackageSummary>,
) {
    let mut seen: HashSet<String> = core_hits
        .iter()
        .map(|pkg| canonical_formula_key(&pkg.name))
        .collect();
    for hit in tap_hits {
        if core_hits.len() >= SEARCH_RESULT_LIMIT {
            break;
        }
        if seen.insert(canonical_formula_key(&hit.name)) {
            core_hits.push(hit);
        }
    }
}

/// Builds a canonical formula-key to version lookup map from installed `(name, version)` pairs.
pub(super) fn build_installed_search_map(
    pairs: &[(String, String)],
    cellar: Option<&Path>,
) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(name, ver)| {
            let lc_name = name.to_ascii_lowercase();
            let tap = cellar
                .and_then(|c| read_cellar_tap(&c.join(name).join(ver)))
                .map(|t| canonical_tap_id(&t))
                .filter(|t| !t.is_empty() && t != "homebrew/core");
            let key = match tap {
                Some(t) => format!("{t}/{lc_name}"),
                None => lc_name,
            };
            (key, ver.clone())
        })
        .collect()
}

/// Matches `spec` against installed `(name, version)` pairs, verifying `Cellar` tap receipts when qualified.
pub(super) fn find_installed_for_spec(
    spec: &str,
    pairs: &[(String, String)],
    cellar: Option<&Path>,
) -> Option<(String, String)> {
    let short = short_formula_name(spec);
    let (name, ver) = pairs.iter().find(|(n, _)| n.eq_ignore_ascii_case(short))?;
    if let Some((want_tap, _)) = spec.rsplit_once('/') {
        let c = cellar?;
        let actual =
            read_cellar_tap(&c.join(name).join(ver)).unwrap_or_else(|| "homebrew/core".to_owned());
        if canonical_tap_id(&actual) != canonical_tap_id(want_tap) {
            return None;
        }
    }
    Some((name.clone(), ver.clone()))
}

/// Computes match rank (`0` = exact/empty, `1` = prefix, `2` = name or description substring).
fn rank_formula_match(lc_name: &str, desc: Option<&str>, needle: &str) -> Option<u8> {
    (needle.is_empty() || lc_name == needle)
        .then_some(0)
        .or_else(|| lc_name.starts_with(needle).then_some(1))
        .or_else(|| {
            let in_desc = desc.is_some_and(|d| d.to_ascii_lowercase().contains(needle));
            (lc_name.contains(needle) || in_desc).then_some(2)
        })
}

/// Scores and extracts one `formula.json` object against `needle`.
fn match_formula_index_entry(
    item: &Value,
    needle: &str,
    installed: &HashMap<String, String>,
) -> Option<(u8, PackageSummary)> {
    if item.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let name = item.get("name").and_then(Value::as_str)?;
    let lc_name = name.to_ascii_lowercase();
    let desc = item
        .get("desc")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned());
    let rank = rank_formula_match(&lc_name, desc.as_deref(), needle)?;
    let inst_ver = installed.get(&lc_name).cloned();
    let ver = inst_ver.clone().or_else(|| {
        item.get("versions")
            .and_then(|v| v.get("stable"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    Some((
        rank,
        homebrew_summary(name.to_owned(), ver, inst_ver.is_some(), desc),
    ))
}

/// Filters `formulae.brew.sh/api/formula.json` entries against `query` cleanly and deterministically.
pub(super) fn filter_formula_index_json(
    stdout: &str,
    query: &str,
    installed: &HashMap<String, String>,
) -> Result<Vec<PackageSummary>, BackendError> {
    if stdout.len() > MAX_FORMULA_INDEX_BYTES {
        return Err(BackendError::Io(
            "Homebrew formula index exceeds maximum 32 MiB safety cap".to_owned(),
        ));
    }
    let arr: Vec<Value> = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid Homebrew formula index JSON: {e}")))?;
    let needle = query.trim().to_ascii_lowercase();
    let mut ranked: Vec<(u8, PackageSummary)> = arr
        .iter()
        .filter_map(|item| match_formula_index_entry(item, &needle, installed))
        .collect();
    ranked.sort_by_key(|a| a.0);
    Ok(ranked
        .into_iter()
        .take(SEARCH_RESULT_LIMIT)
        .map(|(_, pkg)| pkg)
        .collect())
}

/// Builds offline [`PackageDetails`] from `Cellar` or returns [`BackendError::NotFound`].
pub(super) fn offline_formula_details(
    spec: &str,
    installed: Option<(String, String)>,
    cellar: Option<&Path>,
) -> Result<PackageDetails, BackendError> {
    let Some((inst_name, version)) = installed else {
        return Err(BackendError::NotFound(spec.to_owned()));
    };
    let receipt_source = cellar
        .and_then(|c| read_cellar_tap(&c.join(&inst_name).join(&version)))
        .unwrap_or_else(|| "homebrew/core".to_owned());
    Ok(PackageDetails {
        name: inst_name,
        version,
        source: "homebrew".to_owned(),
        installed: true,
        summary: Some("Installed Homebrew formula".to_owned()),
        description: None,
        arch: None,
        repo: Some(receipt_source),
        license: None,
    })
}

/// Reads the `source.tap` field from a formula's `INSTALL_RECEIPT.json` when present.
fn read_cellar_tap(version_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(version_dir.join("INSTALL_RECEIPT.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("source")
        .and_then(|s| s.get("tap"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Extracts the stable or installed version string from a formula `JSON` object.
fn formula_version_str(obj: &Value) -> String {
    obj.get("versions")
        .and_then(|v| v.get("stable"))
        .and_then(Value::as_str)
        .or_else(|| {
            obj.get("installed")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|e| e.get("version"))
                .and_then(Value::as_str)
        })
        .unwrap_or("latest")
        .to_owned()
}

/// Extracts [`PackageDetails`] from one formula `JSON` object (`brew info --json=v2` or `API`).
pub(super) fn formula_value_to_details(
    obj: &Value,
    installed_local: bool,
) -> Option<PackageDetails> {
    let name = obj.get("name").and_then(Value::as_str)?.to_owned();
    let installed_in_json = obj
        .get("installed")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let desc = obj
        .get("desc")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned());
    let repo = obj
        .get("homepage")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| obj.get("tap").and_then(Value::as_str).map(str::to_owned));
    let license = obj
        .get("license")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(PackageDetails {
        name,
        version: formula_version_str(obj),
        source: "homebrew".to_owned(),
        installed: installed_local || installed_in_json,
        summary: desc.clone(),
        description: desc,
        arch: None,
        repo,
        license,
    })
}

/// Parses `brew info --json=v2 --formula` output into [`PackageDetails`].
pub(super) fn parse_brew_info_v2(
    stdout: &str,
    installed_local: bool,
) -> Result<Option<PackageDetails>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid brew info JSON: {e}")))?;
    let first = val
        .get("formulae")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    Ok(first.and_then(|obj| formula_value_to_details(obj, installed_local)))
}

/// Parses `https://formulae.brew.sh/api/formula/<pkg>.json` output into [`PackageDetails`].
pub(super) fn parse_single_formula_api_json(
    stdout: &str,
    spec: &str,
    installed_local: bool,
) -> Result<PackageDetails, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid Homebrew formula JSON: {e}")))?;
    formula_value_to_details(&val, installed_local)
        .ok_or_else(|| BackendError::NotFound(spec.to_owned()))
}

/// Parses one element from `brew outdated --json=v2 --formula` into a [`PackageSummary`].
fn parse_outdated_entry(item: &Value) -> Option<PackageSummary> {
    let name = item.get("name").and_then(Value::as_str)?;
    let current = item
        .get("installed_versions")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(Value::as_str);
    let latest = item.get("current_version").and_then(Value::as_str);
    let ver = match (current, latest) {
        (Some(c), Some(l)) => Some(format!("{c} -> {l}")),
        (None, Some(l)) => Some(l.to_owned()),
        _ => None,
    };
    Some(homebrew_summary(
        name.to_owned(),
        ver,
        true,
        Some("Homebrew formula update available".to_owned()),
    ))
}

/// Parses `brew outdated --json=v2 --formula` output into update [`PackageSummary`] rows.
pub(super) fn parse_brew_outdated_v2(stdout: &str) -> Result<Vec<PackageSummary>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid brew outdated JSON: {e}")))?;
    let Some(items) = val.get("formulae").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    Ok(items.iter().filter_map(parse_outdated_entry).collect())
}

/// Maps a normalized tap name to its canonical repository `URL`.
pub(super) fn tap_uri(tap: &str) -> String {
    if tap == "homebrew/core" {
        return "https://formulae.brew.sh".to_owned();
    }
    let Some((owner, repo)) = tap.split_once('/') else {
        return "https://formulae.brew.sh".to_owned();
    };
    let trimmed = repo.strip_prefix("homebrew-").unwrap_or(repo);
    format!("https://github.com/{owner}/homebrew-{trimmed}")
}

/// Constructs an enabled [`RepoSource`] entry from a normalized tap name.
fn brew_tap_source(norm: String) -> RepoSource {
    let uri = tap_uri(&norm);
    RepoSource {
        id: norm.clone(),
        name: norm,
        enabled: true,
        uri: Some(uri),
        source: Some("homebrew".to_owned()),
    }
}

/// Parses `brew tap` output while ensuring `homebrew/core` is always surfaced first.
pub(super) fn parse_brew_taps(stdout: &str) -> Vec<RepoSource> {
    let mut seen: HashSet<String> = HashSet::new();
    std::iter::once("homebrew/core")
        .chain(stdout.lines())
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|norm| !norm.is_empty() && seen.insert(norm.clone()))
        .map(brew_tap_source)
        .collect()
}
