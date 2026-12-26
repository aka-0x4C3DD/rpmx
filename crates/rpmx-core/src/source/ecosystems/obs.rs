//! openSUSE OBS [`SourceProvider`] wrapping `zypper ar`/`rr`/`mr` and optional XML search.

use std::env;

use crate::adapter::zypper::{
    extract_xml_tags, parse_zypper_repos, parse_zypper_solvables, run_zypper_command, xml_attr,
};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked,
    validate_non_flag, validate_query,
};
use crate::distro::{DistroInfo, UpgradeMode};
use crate::source::{SourceProvider, encode_query_component, is_http_url};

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
    /// Creates a new [`ObsProvider`] targeting the given openSUSE distribution directory.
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

    /// Executes `zypper` with this provider's `offline` setting and evaluates the exit code.
    fn run_zypper(&self, args: &[String], elevate: bool) -> Result<String, BackendError> {
        run_zypper_command(self.runner, self.offline, args, elevate)
    }

    fn query_repo_solvables(
        &self,
        repo_id: &str,
        query: &str,
        results: &mut Vec<PackageSummary>,
    ) -> Result<(), BackendError> {
        let args = vec![
            "--xmlout".to_owned(),
            "se".to_owned(),
            "-s".to_owned(),
            "-r".to_owned(),
            repo_id.to_owned(),
            query.to_owned(),
        ];
        match self.run_zypper(&args, false) {
            Ok(stdout) => {
                for mut item in parse_zypper_solvables(&stdout) {
                    "obs".clone_into(&mut item.source);
                    item.verified = Some(false);
                    results.push(item);
                }
                Ok(())
            }
            Err(BackendError::NotFound(_)) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn obs_search_url(offline: bool, raw_env: Option<&str>) -> Option<&str> {
    (!offline)
        .then_some(raw_env)
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl SourceProvider for ObsProvider<'_> {
    /// Returns `"obs"`.
    fn id(&self) -> &'static str {
        "obs"
    }

    /// Returns `true` because OBS repository mutations require elevated privileges.
    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    /// Searches enabled OBS repositories via `zypper` and optionally queries `RPMX_OBS_SEARCH_URL`.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let mut results = Vec::new();
        for repo in self.sources_list()?.into_iter().filter(|r| r.enabled) {
            self.query_repo_solvables(&repo.id, query, &mut results)?;
        }
        let raw_obs_url = env::var("RPMX_OBS_SEARCH_URL").ok();
        if let Some(api_url) = obs_search_url(self.offline, raw_obs_url.as_deref()) {
            let url = format!(
                "{}?match=contains(@name,{})",
                api_url,
                encode_query_component(&format!("'{}'", query.trim().replace('\'', "")))
            );
            let out = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false)?;
            results.extend(parse_obs_collection_xml(&out.stdout));
        }
        Ok(results)
    }

    /// Returns details for a configured OBS repository matching `pkg`.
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

    /// Returns [`BackendError::UnsupportedOp`] because OBS exposes repositories rather than package lists.
    fn list(&self, _filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "use `rpmx sources list --from obs` to list configured OBS repositories; OBS RPM packages appear in `native`"
                .to_owned(),
        ))
    }

    /// Lists configured `zypper` repositories that belong to OBS.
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

    /// Returns [`BackendError::UnsupportedOp`] because OBS transactions appear in `zypper` history.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "OBS repository transactions appear in native zypper history".to_owned(),
        ))
    }

    /// Validates an OBS repository mutation and checks `zypper lr` connectivity without applying changes.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_obs_mutating_op(op, &self.distro_target)?;
        let _ = self.run_zypper(&["--xmlout".to_owned(), "lr".to_owned()], false)?;
        Ok(obs_outcome(op, false))
    }

    /// Validates and applies an OBS repository add, disable, or remove operation via elevated `zypper`.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let zypper_args = validate_obs_mutating_op(op, &self.distro_target)?;
        let _ = self.run_zypper(&zypper_args, true)?;
        Ok(obs_outcome(op, true))
    }
}

fn obs_outcome(op: &MutatingOp, applied: bool) -> ActionOutcome {
    let (_action, base_summary, changes) = op_action_and_changes(op, "obs");
    let (add_verb, dis_verb, rem_verb) = if applied {
        ("Added", "Disabled", "Removed")
    } else {
        ("Add", "Disable", "Remove")
    };
    let summary = match op {
        MutatingOp::SourceAdd { name, .. } => format!("{add_verb} OBS repository {name}"),
        MutatingOp::SourceDisable { name } => format!("{dis_verb} OBS repository {name}"),
        MutatingOp::SourceRemove { name } => format!("{rem_verb} OBS repository {name}"),
        _ => base_summary,
    };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

/// Validates an OBS repository mutation and returns its `zypper` subcommand arguments.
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

/// Normalizes an OBS web `URL` or raw alias into a validated `zypper` repository alias.
fn normalize_obs_alias(raw: &str) -> Result<String, BackendError> {
    if let Some(project) = parse_obs_web_project(raw) {
        return Ok(project);
    }
    validate_obs_token(raw, "OBS repository alias")?;
    Ok(raw.to_owned())
}

/// Resolves an OBS add target into `(alias, repo_url)` from a `URI`, web `URL`, or project name.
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

fn has_invalid_obs_token_chars(s: &str) -> bool {
    s.is_empty() || s.starts_with('-') || s.contains(char::is_whitespace) || s.contains('\0')
}

/// Extracts a validated OBS project name from `build.opensuse.org` or `software.opensuse.org` `URL`s.
fn parse_obs_web_project(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://build.opensuse.org/project/show/")
        .or_else(|| trimmed.strip_prefix("https://software.opensuse.org/download.html?project="))?;
    let project = rest.split(['/', '&', '#']).next()?.trim();
    if has_invalid_obs_token_chars(project) || project.contains("..") {
        return None;
    }
    Some(project.to_owned())
}

/// Rejects empty, padded, flag-like, whitespace-containing, or `NUL`-containing OBS tokens.
fn validate_obs_token(token: &str, label: &str) -> Result<(), BackendError> {
    let trimmed = token.trim();
    if trimmed != token || has_invalid_obs_token_chars(trimmed) {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {label}: `{token}`"
        )));
    }
    Ok(())
}

/// Builds the OBS `.repo` `URL` for `project` and `distro_target` using `RPMX_OBS_REPO_BASE` if set.
fn derive_obs_repo_url(project: &str, distro_target: &str) -> Result<String, BackendError> {
    if is_http_url(project) {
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

/// Returns `true` when `repo` points to an OBS `URI` or carries an `obs:` prefix.
fn is_obs_repo(repo: &RepoSource) -> bool {
    let uri_matches = repo.uri.as_deref().is_some_and(|u| {
        let lower = u.to_ascii_lowercase();
        lower.contains("download.opensuse.org/repositories/") || lower.contains("obs.")
    });
    uri_matches
        || repo.id.to_ascii_lowercase().starts_with("obs:")
        || repo.name.to_ascii_lowercase().starts_with("obs:")
}

/// Parses OBS search collection `XML` `<package>` elements into [`PackageSummary`] items.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::ScriptedRunner;

    fn sample_opensuse_distro(id: &str, version_id: &str) -> crate::distro::DistroInfo {
        crate::distro::DistroInfo {
            id: id.to_owned(),
            family: crate::distro::DistroFamily::OpenSuse,
            variant: None,
            version_id: Some(version_id.to_owned()),
            pretty_name: "openSUSE".to_owned(),
            logo: None,
            is_immutable: false,
            package_manager: crate::distro::PackageManager::Zypper,
            upgrade_mode: crate::distro::UpgradeMode::Up,
            supports_rollback: true,
        }
    }

    fn ok_cmd_out(stdout: &str) -> crate::adapter::CommandOutput {
        crate::adapter::CommandOutput {
            exit_code: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    #[test]
    fn obs_target_validation_and_provider_ops_cover_edge_branches() {
        assert_eq!(
            obs_distro_target(&sample_opensuse_distro("opensuse-leap", "15.6")),
            "15.6"
        );
        assert!(validate_obs_mutating_op(&MutatingOp::Upgrade, "openSUSE_Tumbleweed").is_err());
        let (alias, uri) = normalize_obs_add_target(
            "https://build.opensuse.org/project/show/home:alice",
            Some("https://download.opensuse.org/repositories/home:/alice/openSUSE_Tumbleweed/home:alice.repo"),
            "openSUSE_Tumbleweed",
        )
        .expect("web + explicit uri");
        assert_eq!(alias, "home:alice");
        assert!(
            std::path::Path::new(&uri)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("repo"))
        );

        let (dl_alias, dl_uri) = normalize_obs_add_target(
            "https://download.opensuse.org/repositories/home:/bob/openSUSE_Tumbleweed/home:bob.repo",
            None,
            "openSUSE_Tumbleweed",
        )
        .expect("direct download .repo URL");
        assert_eq!(dl_alias, "home:bob");
        assert!(
            std::path::Path::new(&dl_uri)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("repo"))
        );

        assert!(normalize_obs_alias("https://build.opensuse.org/project/show/devel:tools").is_ok());
        assert!(parse_obs_web_project("https://build.opensuse.org/project/show/..").is_none());
        assert!(derive_obs_repo_url("bad/name", "15.6").is_err());
    }

    #[test]
    fn obs_provider_ops_cover_elevation_and_disabled_info() {
        let xml = r#"<stream><repo-list><repo alias="obs:x" name="obs:x" enabled="0" url="https://download.opensuse.org/repositories/home:/x/15.6/"/></repo-list></stream>"#;
        let runner = ScriptedRunner::from_ok(&[xml, xml, xml, ""]);
        let p = ObsProvider::new("15.6", &runner);
        assert!(p.requires_elevation_for(&MutatingOp::SourceAdd {
            name: "home:x".into(),
            uri: None,
        }));
        assert!(matches!(
            p.list(ListFilter::Installed),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(p.history(), Err(BackendError::UnsupportedOp(_))));
        assert_eq!(p.info("obs:x").expect("disabled obs").version, "disabled");
        assert!(matches!(
            p.info("missing:obs"),
            Err(BackendError::NotFound(_))
        ));
        let plan_rm = p
            .plan(&MutatingOp::SourceRemove {
                name: "obs:x".into(),
            })
            .expect("plan rm");
        assert!(plan_rm.summary.contains("Remove"));
    }

    struct ObsSeqRunner(
        std::cell::RefCell<
            std::collections::VecDeque<Result<crate::adapter::CommandOutput, BackendError>>,
        >,
    );

    impl CommandRunner for ObsSeqRunner {
        fn run(
            &self,
            _req: &crate::adapter::CommandRequest,
        ) -> Result<crate::adapter::CommandOutput, BackendError> {
            self.0
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(ok_cmd_out("")))
        }
    }

    #[test]
    fn obs_target_normalization_and_distro_fallback_cover_urls() {
        assert_eq!(
            obs_distro_target(&sample_opensuse_distro("opensuse", "")),
            "15.6"
        );
        let (sw_alias, sw_uri) = normalize_obs_add_target(
            "https://software.opensuse.org/download.html?project=shells:zsh&package=zsh",
            None,
            "openSUSE_Tumbleweed",
        )
        .expect("software.opensuse.org project");
        assert_eq!(sw_alias, "shells:zsh");
        assert!(sw_uri.contains("shells:/zsh/openSUSE_Tumbleweed/shells:zsh.repo"));
        assert!(validate_obs_token(" padded ", "repo").is_err());

        let parsed = parse_obs_collection_xml(
            r#"<collection><package name="ripgrep" project="devel:tools"/></collection>"#,
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "ripgrep");
        assert_eq!(
            parsed[0].summary.as_deref(),
            Some("OBS project devel:tools")
        );
    }

    #[test]
    fn obs_search_ignores_not_found_in_repo() {
        let xml_repos = r#"<stream><repo-list><repo alias="obs:tools" name="obs:tools" enabled="1" url="https://download.opensuse.org/repositories/devel:/tools/15.6/"/></repo-list></stream>"#;
        let runner = ObsSeqRunner(std::cell::RefCell::new(
            vec![
                Ok(ok_cmd_out(xml_repos)),
                Err(BackendError::NotFound("no match in repo".to_owned())),
            ]
            .into(),
        ));
        let provider = ObsProvider::new("15.6", &runner).with_offline(true);
        assert_eq!(
            provider.search("ripgrep").expect("offline search"),
            Vec::new()
        );
    }

    #[test]
    fn obs_apply_covers_source_add_disable_and_remove() {
        let runner = ScriptedRunner::from_ok(&["", "", ""]);
        let provider = ObsProvider::new("15.6", &runner).with_offline(true);
        let cases = [
            (
                MutatingOp::SourceAdd {
                    name: "devel:tools".into(),
                    uri: None,
                },
                "Added OBS repository",
            ),
            (
                MutatingOp::SourceDisable {
                    name: "devel:tools".into(),
                },
                "Disabled OBS repository",
            ),
            (
                MutatingOp::SourceRemove {
                    name: "devel:tools".into(),
                },
                "Removed OBS repository",
            ),
        ];
        for (op, expected) in cases {
            assert!(
                provider
                    .apply(&op)
                    .expect("apply")
                    .summary
                    .contains(expected)
            );
        }
    }

    #[test]
    fn obs_search_url_respects_offline_flag() {
        assert_eq!(
            obs_search_url(false, Some(" https://obs.example/search ")),
            Some("https://obs.example/search")
        );
        assert_eq!(
            obs_search_url(true, Some("https://obs.example/search")),
            None
        );
        assert_eq!(obs_search_url(false, Some("   ")), None);
        assert_eq!(obs_search_url(false, None), None);
    }
}
