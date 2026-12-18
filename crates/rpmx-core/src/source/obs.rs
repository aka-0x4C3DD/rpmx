//! openSUSE OBS [`SourceProvider`] wrapping `zypper ar`/`rr`/`mr` and optional XML search.

use std::env;

use crate::adapter::zypper::{
    extract_xml_tags, find_xml_tag_start, parse_zypper_repos, parse_zypper_solvables, xml_attr,
};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, HistoryRecord, ListFilter,
    MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty, looks_like_not_found,
    op_action_and_changes, run_checked, validate_non_flag, validate_query,
};
use crate::distro::{DistroInfo, UpgradeMode};
use crate::source::{SourceProvider, encode_query_component};

const DEFAULT_OBS_REPO_BASE: &str = "https://download.opensuse.org/repositories";

/// Maps detected openSUSE [`DistroInfo`] to its OBS repository target directory string.
#[must_use]
pub fn obs_distro_target(info: &DistroInfo) -> String {
    if matches!(
        info.id.as_str(),
        "opensuse-tumbleweed" | "opensuse-microos" | "opensuse-aeon" | "opensuse-kalpa"
    ) || info.upgrade_mode == UpgradeMode::Dup
    {
        return "openSUSE_Tumbleweed".to_owned();
    }
    info.version_id
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "15.6".to_owned())
}

/// openSUSE Build Service (OBS) repository provider backed by `zypper`.
pub struct ObsProvider<'r> {
    distro_target: String,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> ObsProvider<'r> {
    #[must_use]
    pub fn new(distro_target: impl Into<String>, runner: &'r dyn CommandRunner) -> Self {
        Self {
            distro_target: distro_target.into(),
            offline: false,
            runner,
        }
    }

    /// Enables `--no-refresh` for unprivileged `zypper` queries and skips optional OBS API search when offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    fn run_zypper(&self, args: &[String], elevate: bool) -> Result<String, BackendError> {
        let mut full = Vec::with_capacity(2 + args.len());
        full.push("--non-interactive".to_owned());
        if self.offline && !elevate && !args.iter().any(|a| a == "--no-refresh") {
            full.push("--no-refresh".to_owned());
        }
        full.extend(args.iter().cloned());
        let out = self.runner.run(&CommandRequest {
            program: "zypper".to_owned(),
            args: full,
            elevate,
        })?;
        // zypper exit 100 = updates available / info; 106 = uncached repo skipped when cached solvables returned.
        if out.exit_code == 0
            || out.exit_code == 100
            || (out.exit_code == 106 && find_xml_tag_start(&out.stdout, "solvable-list").is_some())
        {
            return Ok(out.stdout);
        }
        let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
        if out.exit_code == 104 || looks_like_not_found(&combined) {
            return Err(BackendError::NotFound(first_non_empty(
                &out.stderr,
                &out.stdout,
            )));
        }
        Err(BackendError::CommandFailed {
            program: "zypper".to_owned(),
            exit_code: out.exit_code,
            stderr: first_non_empty(&out.stderr, &out.stdout),
        })
    }
}

impl SourceProvider for ObsProvider<'_> {
    fn id(&self) -> &'static str {
        "obs"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let mut results = Vec::new();
        for repo in self.sources_list()?.into_iter().filter(|r| r.enabled) {
            let args = vec![
                "--xmlout".to_owned(),
                "se".to_owned(),
                "-s".to_owned(),
                "-r".to_owned(),
                repo.id,
                query.to_owned(),
            ];
            match self.run_zypper(&args, false) {
                Ok(stdout) => {
                    for mut item in parse_zypper_solvables(&stdout) {
                        "obs".clone_into(&mut item.source);
                        item.verified = Some(false);
                        results.push(item);
                    }
                }
                Err(BackendError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        if !self.offline
            && let Some(api_url) = env::var("RPMX_OBS_SEARCH_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        {
            let url = format!(
                "{}?match=contains(@name,{})",
                api_url.trim(),
                encode_query_component(&format!("'{}'", query.trim().replace('\'', "")))
            );
            let out = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false)?;
            results.extend(parse_obs_collection_xml(&out.stdout));
        }

        Ok(results)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "OBS repository")?;
        if let Some(repo) = self
            .sources_list()?
            .into_iter()
            .find(|r| r.id.eq_ignore_ascii_case(pkg) || r.name.eq_ignore_ascii_case(pkg))
        {
            return Ok(PackageDetails {
                name: repo.id,
                version: if repo.enabled {
                    "enabled".to_owned()
                } else {
                    "disabled".to_owned()
                },
                source: "obs".to_owned(),
                installed: repo.enabled,
                summary: repo.uri,
                description: Some(repo.name),
                arch: None,
                repo: Some("obs".to_owned()),
                license: None,
            });
        }
        Err(BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, _filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "use `rpmx sources list --from obs` to list configured OBS repositories; OBS RPM packages appear in `native`"
                .to_owned(),
        ))
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let stdout = self.run_zypper(&["--xmlout".to_owned(), "lr".to_owned()], false)?;
        Ok(parse_zypper_repos(&stdout)
            .into_iter()
            .filter(is_obs_repo)
            .map(|mut repo| {
                repo.source = Some("obs".to_owned());
                repo
            })
            .collect())
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "OBS repository transactions appear in native zypper history".to_owned(),
        ))
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_obs_mutating_op(op, &self.distro_target)?;
        let _ = self.run_zypper(&["--xmlout".to_owned(), "lr".to_owned()], false)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "obs");
        let summary = match op {
            MutatingOp::SourceAdd { name, .. } => format!("Add OBS repository {name}"),
            MutatingOp::SourceDisable { name } => format!("Disable OBS repository {name}"),
            MutatingOp::SourceRemove { name } => format!("Remove OBS repository {name}"),
            _ => base_summary,
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let zypper_args = validate_obs_mutating_op(op, &self.distro_target)?;
        let _ = self.run_zypper(&zypper_args, true)?;
        let (_action, base_summary, changes) = op_action_and_changes(op, "obs");
        let summary = match op {
            MutatingOp::SourceAdd { name, .. } => format!("Added OBS repository {name}"),
            MutatingOp::SourceDisable { name } => format!("Disabled OBS repository {name}"),
            MutatingOp::SourceRemove { name } => format!("Removed OBS repository {name}"),
            _ => base_summary,
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }
}

fn validate_obs_mutating_op(
    op: &MutatingOp,
    distro_target: &str,
) -> Result<Vec<String>, BackendError> {
    match op {
        MutatingOp::SourceAdd { name, uri } => {
            let (norm_name, derived_uri) = normalize_obs_add_target(name, uri.as_deref(), distro_target)?;
            let mut args = vec![
                "ar".to_owned(),
                "--check".to_owned(),
                "--refresh".to_owned(),
                derived_uri.clone(),
            ];
            if !derived_uri.to_ascii_lowercase().ends_with(".repo") {
                args.push(norm_name);
            }
            Ok(args)
        }
        MutatingOp::SourceDisable { name } => {
            let norm = normalize_obs_alias(name)?;
            Ok(vec!["mr".to_owned(), "-d".to_owned(), norm])
        }
        MutatingOp::SourceRemove { name } => {
            let norm = normalize_obs_alias(name)?;
            Ok(vec!["rr".to_owned(), norm])
        }
        _ => Err(BackendError::UnsupportedOp(
            "OBS manages repositories (`rpmx sources add|disable|remove --from obs`); install RPM packages via `native`"
                .to_owned(),
        )),
    }
}

fn normalize_obs_alias(raw: &str) -> Result<String, BackendError> {
    if let Some(project) = parse_obs_web_project(raw) {
        return Ok(project);
    }
    validate_obs_token(raw, "OBS repository alias")?;
    Ok(raw.to_owned())
}

fn normalize_obs_add_target(
    name: &str,
    uri: Option<&str>,
    distro_target: &str,
) -> Result<(String, String), BackendError> {
    if let Some(raw_uri) = uri {
        let alias = normalize_obs_alias(name)?;
        validate_obs_token(raw_uri, "OBS repository URI")?;
        return Ok((alias, raw_uri.to_owned()));
    }
    if let Some(project) = parse_obs_web_project(name) {
        let repo_url = derive_obs_repo_url(&project, distro_target)?;
        return Ok((project, repo_url));
    }
    if name.starts_with("https://download.opensuse.org/repositories/") {
        validate_obs_token(name, "OBS repository URL")?;
        let alias = name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("obs-repo")
            .trim_end_matches(".repo")
            .to_owned();
        return Ok((alias, name.to_owned()));
    }
    validate_obs_token(name, "OBS repository alias/project")?;
    let repo_url = derive_obs_repo_url(name, distro_target)?;
    Ok((name.to_owned(), repo_url))
}

fn parse_obs_web_project(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://build.opensuse.org/project/show/")
        .or_else(|| trimmed.strip_prefix("https://software.opensuse.org/download.html?project="))?;
    let project = rest.split(['/', '&', '#']).next()?.trim();
    if project.is_empty()
        || project.starts_with('-')
        || project.contains(char::is_whitespace)
        || project.contains('\0')
        || project.contains("..")
    {
        return None;
    }
    Some(project.to_owned())
}

fn validate_obs_token(token: &str, label: &str) -> Result<(), BackendError> {
    let trimmed = token.trim();
    if trimmed.is_empty()
        || trimmed != token
        || trimmed.starts_with('-')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains('\0')
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {label}: `{token}`"
        )));
    }
    Ok(())
}

fn derive_obs_repo_url(project: &str, distro_target: &str) -> Result<String, BackendError> {
    if project.starts_with("http://") || project.starts_with("https://") {
        return Ok(project.to_owned());
    }
    if project.contains('/') || project.contains("..") {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid OBS project name `{project}` (expected e.g. `devel:tools` or explicit URI)"
        )));
    }
    let base = env::var("RPMX_OBS_REPO_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OBS_REPO_BASE.to_owned());
    let escaped_project = project.replace(':', ":/");
    Ok(format!(
        "{}/{escaped_project}/{distro_target}/{project}.repo",
        base.trim_end_matches('/')
    ))
}

fn is_obs_repo(repo: &RepoSource) -> bool {
    let uri_matches = repo.uri.as_deref().is_some_and(|u| {
        let lower = u.to_ascii_lowercase();
        lower.contains("download.opensuse.org/repositories/") || lower.contains("obs.")
    });
    uri_matches
        || repo.id.to_ascii_lowercase().starts_with("obs:")
        || repo.name.to_ascii_lowercase().starts_with("obs:")
}

fn parse_obs_collection_xml(xml: &str) -> Vec<PackageSummary> {
    extract_xml_tags(xml, "package")
        .into_iter()
        .filter_map(|tag| {
            let name = xml_attr(tag, "name")?;
            let project = xml_attr(tag, "project");
            Some(PackageSummary {
                name,
                version: None,
                source: "obs".to_owned(),
                installed: false,
                summary: project.map(|p| format!("OBS project {p}")),
                verified: Some(false),
                scope: None,
            })
        })
        .collect()
}
