#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
#[path = "../common/mod.rs"]
mod common;

#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
use common::{MockResponse, StubRunner, ok};
#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, ListFilter, MutatingOp,
};
#[cfg(feature = "provider-obs")]
use rpmx_core::source::ObsProvider;
#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
use rpmx_core::source::SourceProvider;
#[cfg(feature = "provider-copr")]
use rpmx_core::source::{CoprProvider, normalize_copr_spec};

#[cfg(feature = "provider-copr")]
const COPR_LIST_OUT: &str = "\
copr.fedorainfracloud.org/atim/lazygit
copr.fedorainfracloud.org/solopasha/hyprland (disabled)
";

#[cfg(feature = "provider-copr")]
#[test]
fn copr_lists_and_searches_api() {
    let api_json = r#"{
      "items": [
        {
          "full_name": "atim/lazygit",
          "description": "Simple terminal UI for git commands"
        },
        {
          "name": "lazygit-fork",
          "ownername": "other",
          "description": null
        }
      ]
    }"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: ok(api_json),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: ok(r#"{"items":[{"name":"lazygit"}]}"#),
        },
    ]);

    let provider = CoprProvider::new(true, &runner);
    assert_eq!(provider.id(), "copr");

    let sources = provider.sources_list().expect("list copr sources");
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].id, "atim/lazygit");
    assert!(sources[0].enabled);
    assert_eq!(
        sources[0].uri.as_deref(),
        Some("https://copr.fedorainfracloud.org/coprs/atim/lazygit/")
    );
    assert_eq!(sources[1].id, "solopasha/hyprland");
    assert!(!sources[1].enabled);

    let hits = provider.search("lazygit").expect("copr search");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].name, "atim/lazygit");
    assert!(hits[0].installed);
    assert_eq!(hits[0].source, "copr");
    assert_eq!(hits[1].name, "other/lazygit-fork");
    assert!(!hits[1].installed);

    let info = provider.info("atim/lazygit").expect("local copr info");
    assert!(info.installed);
    assert_eq!(info.source, "copr");
    assert_eq!(info.repo.as_deref(), Some("copr.fedorainfracloud.org"));
    assert!(
        runner
            .calls()
            .iter()
            .any(|c| c.program == "curl" && c.args.iter().any(|a| a.contains("query=lazygit")))
    );
}

#[cfg(feature = "provider-copr")]
#[test]
fn copr_plans_and_applies_enable_disable_remove() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-y", "copr", "enable", "atim/lazygit"],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-y", "copr", "disable", "atim/lazygit"],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-y", "copr", "remove", "atim/lazygit"],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);

    let provider = CoprProvider::new(true, &runner);
    let add_op = MutatingOp::SourceAdd {
        name: "atim/lazygit".to_owned(),
        uri: None,
    };
    let plan = provider.plan(&add_op).expect("plan copr add");
    assert!(!plan.staged);
    let _ = provider.apply(&add_op).expect("apply copr add");

    let disable_op = MutatingOp::SourceDisable {
        name: "atim/lazygit".to_owned(),
    };
    let _ = provider.apply(&disable_op).expect("apply copr disable");

    let remove_op = MutatingOp::SourceRemove {
        name: "atim/lazygit".to_owned(),
    };
    let _ = provider.apply(&remove_op).expect("apply copr remove");

    assert!(
        provider
            .plan(&MutatingOp::SourceAdd {
                name: "-invalid".to_owned(),
                uri: None,
            })
            .is_err()
    );
}

#[cfg(feature = "provider-obs")]
const OBS_REPOS_XML: &str = r#"<?xml version='1.0'?>
<stream>
<repo-list>
<repo alias="repo-oss" name="openSUSE-Tumbleweed-Oss" enabled="1">
<url>http://download.opensuse.org/tumbleweed/repo/oss/</url>
</repo>
<repo alias="devel_tools" name="devel:tools (openSUSE_Tumbleweed)" enabled="1">
<url>https://download.opensuse.org/repositories/devel:/tools/openSUSE_Tumbleweed/</url>
</repo>
</repo-list>
</stream>"#;

#[cfg(feature = "provider-obs")]
#[test]
fn obs_lists_and_searches_obs_repos() {
    let search_xml = r#"<?xml version='1.0'?>
<stream>
<search-result>
<solvable-list>
<solvable status="not-installed" name="fzf" edition="0.57.0-1.1" summary="Command-line fuzzy finder"/>
</solvable-list>
</search-result>
</stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(OBS_REPOS_XML),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(OBS_REPOS_XML),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "se",
                "-s",
                "-r",
                "devel_tools",
                "fzf",
            ],
            expect_elevate: Some(false),
            output: ok(search_xml),
        },
    ]);

    let provider = ObsProvider::new("openSUSE_Tumbleweed", &runner);
    assert_eq!(provider.id(), "obs");

    let sources = provider.sources_list().expect("obs sources list");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].id, "devel_tools");

    let hits = provider.search("fzf").expect("obs search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "fzf");
    assert_eq!(hits[0].source, "obs");
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_manages_zypper_repo_lifecycle() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "ar",
                "--check",
                "--refresh",
                "https://download.opensuse.org/repositories/devel:/tools/openSUSE_Tumbleweed/devel:tools.repo",
            ],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "ar",
                "--check",
                "--refresh",
                "https://download.opensuse.org/repositories/home:/bob/15.6/",
                "home:bob",
            ],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "mr", "-d", "devel_tools"],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "rr", "devel_tools"],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);

    let provider = ObsProvider::new("openSUSE_Tumbleweed", &runner);
    let _ = provider
        .apply(&MutatingOp::SourceAdd {
            name: "devel:tools".to_owned(),
            uri: None,
        })
        .expect("add obs project shorthand");
    let _ = provider
        .apply(&MutatingOp::SourceAdd {
            name: "home:bob".to_owned(),
            uri: Some("https://download.opensuse.org/repositories/home:/bob/15.6/".to_owned()),
        })
        .expect("add obs explicit url");
    let _ = provider
        .apply(&MutatingOp::SourceDisable {
            name: "devel_tools".to_owned(),
        })
        .expect("disable obs repo");
    let _ = provider
        .apply(&MutatingOp::SourceRemove {
            name: "devel_tools".to_owned(),
        })
        .expect("remove obs repo");
}

#[cfg(feature = "provider-copr")]
#[test]
fn copr_normalizes_browser_urls_and_lists_project_packages_in_info() {
    let pkg_api_json = r#"{
      "items": [
        { "name": "lazygit" },
        { "name": "lazygit-doc" }
      ]
    }"#;
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: ok(pkg_api_json),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-y", "copr", "enable", "atim/lazygit"],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);

    let provider = CoprProvider::new(true, &runner);
    let details = provider
        .info("https://copr.fedorainfracloud.org/coprs/atim/lazygit/")
        .expect("info from URL");
    assert_eq!(details.name, "atim/lazygit");
    assert!(
        details
            .description
            .as_deref()
            .is_some_and(|d| d.contains("lazygit") && d.contains("lazygit-doc")),
        "expected package list in description: {:?}",
        details.description
    );

    let add_op = MutatingOp::SourceAdd {
        name: "https://copr.fedorainfracloud.org/coprs/atim/lazygit/".to_owned(),
        uri: None,
    };
    let _ = provider.apply(&add_op).expect("normalized copr add");
    assert_eq!(
        rpmx_core::source::normalize_copr_spec(
            "https://copr.fedorainfracloud.org/coprs/g/hyprex/nightly/"
        )
        .expect("group link"),
        "@hyprex/nightly"
    );
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_normalizes_web_and_repo_urls_on_sources_add() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "zypper",
        expect_args_contain: &[
            "--non-interactive",
            "ar",
            "--check",
            "--refresh",
            "https://download.opensuse.org/repositories/home:/alice:/tools/openSUSE_Tumbleweed/home:alice:tools.repo",
        ],
        expect_elevate: Some(true),
        output: ok(""),
    }]);

    let obs = ObsProvider::new("openSUSE_Tumbleweed", &runner);
    let _ = obs
        .apply(&MutatingOp::SourceAdd {
            name: "https://build.opensuse.org/project/show/home:alice:tools".to_owned(),
            uri: None,
        })
        .expect("add OBS project from web URL");
}

#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
#[test]
fn copr_and_obs_search_always_mark_verified_false() {
    #[cfg(feature = "provider-copr")]
    {
        let runner = StubRunner::new(vec![
            MockResponse {
                expect_program: "dnf5",
                expect_args_contain: &["copr", "list"],
                expect_elevate: Some(false),
                output: ok(COPR_LIST_OUT),
            },
            MockResponse {
                expect_program: "curl",
                expect_args_contain: &["-fsSL"],
                expect_elevate: Some(false),
                output: ok(r#"{"items":[{"full_name":"atim/lazygit","description":"Git UI"}]}"#),
            },
        ]);
        let hits = CoprProvider::new(true, &runner)
            .search("lazygit")
            .expect("copr search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verified, Some(false));
    }

    #[cfg(feature = "provider-obs")]
    {
        let lr_xml = r#"<?xml version='1.0'?><stream><repo-list>
<repo alias="obs-tools" name="obs:tools" enabled="1"><url>https://download.opensuse.org/repositories/home:/tools/openSUSE_Tumbleweed/</url></repo>
</repo-list></stream>"#;
        let se_xml = r#"<?xml version='1.0'?><stream><search-result><solvable-list>
<solvable status="not-installed" name="starship" edition="1.21.0" repository="obs-tools" summary="Prompt"/>
</solvable-list></search-result></stream>"#;
        let runner = StubRunner::new(vec![
            MockResponse {
                expect_program: "zypper",
                expect_args_contain: &["--xmlout", "lr"],
                expect_elevate: Some(false),
                output: ok(lr_xml),
            },
            MockResponse {
                expect_program: "zypper",
                expect_args_contain: &["--xmlout", "se", "-s", "-r", "obs-tools", "starship"],
                expect_elevate: Some(false),
                output: ok(se_xml),
            },
        ]);
        let hits = ObsProvider::new("openSUSE_Tumbleweed", &runner)
            .search("starship")
            .expect("obs search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, "obs");
        assert_eq!(hits[0].verified, Some(false));
    }
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_offline_adds_no_refresh_to_unprivileged_ops_tolerates_106_and_omits_on_apply() {
    let lr_xml = concat!(
        r#"<?xml version='1.0'?><stream><repo-list>"#,
        r#"<repo alias="obs-tools" name="obs:tools" enabled="1">"#,
        r#"<url>https://download.opensuse.org/repositories/home:/tools/openSUSE_Tumbleweed/</url></repo>"#,
        r#"</repo-list></stream>"#,
    );
    let se_xml = concat!(
        r#"<?xml version='1.0'?><stream><search-result><solvable-list>"#,
        r#"<solvable status="not-installed" name="starship" edition="1.21.0" repository="obs-tools" summary="Prompt"/>"#,
        r#"</solvable-list></search-result></stream>"#,
    );
    let exit_106 = CommandOutput {
        exit_code: 106,
        stdout: se_xml.to_owned(),
        stderr: "Repository 'obs-tools' is not cached".to_owned(),
    };
    let lr_resp = |output: CommandOutput| MockResponse {
        expect_program: "zypper",
        expect_args_contain: &["--non-interactive", "--no-refresh", "--xmlout", "lr"],
        expect_elevate: Some(false),
        output,
    };

    let runner = StubRunner::new(vec![
        lr_resp(ok(lr_xml)),
        lr_resp(ok(lr_xml)),
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--no-refresh",
                "--xmlout",
                "se",
                "-s",
                "-r",
                "obs-tools",
                "starship",
            ],
            expect_elevate: Some(false),
            output: exit_106,
        },
        lr_resp(ok(lr_xml)),
        lr_resp(ok(lr_xml)),
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "ar",
                "--check",
                "--refresh",
                "https://download.opensuse.org/repositories/devel:/tools/openSUSE_Tumbleweed/devel:tools.repo",
            ],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);

    let provider = ObsProvider::new("openSUSE_Tumbleweed", &runner).with_offline(true);
    assert_eq!(
        provider.sources_list().expect("sources_list")[0].id,
        "obs-tools"
    );
    let hits = provider.search("starship").expect("search tolerating 106");
    assert_eq!(
        (hits.len(), hits[0].source.as_str(), hits[0].verified),
        (1, "obs", Some(false))
    );
    assert_eq!(provider.info("obs-tools").expect("info").name, "obs-tools");
    assert!(
        !provider
            .plan(&MutatingOp::SourceRemove {
                name: "obs-tools".to_owned()
            })
            .expect("plan")
            .staged
    );
    assert!(
        !provider
            .apply(&MutatingOp::SourceAdd {
                name: "devel:tools".to_owned(),
                uri: None
            })
            .expect("apply")
            .staged
    );

    let calls = runner.calls();
    assert_eq!(calls.len(), 6);
    for call in &calls[..5] {
        assert!(
            !call.elevate && call.args.iter().any(|a| a == "--no-refresh"),
            "{:?}",
            call.args
        );
    }
    assert!(
        calls[5].elevate && !calls[5].args.iter().any(|a| a == "--no-refresh"),
        "{:?}",
        calls[5].args
    );
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_search_tolerates_self_closing_solvable_list_on_exit_106() {
    let lr_xml = concat!(
        r#"<?xml version='1.0'?><stream><repo-list>"#,
        r#"<repo alias="obs-tools" name="obs:tools" enabled="1">"#,
        r#"<url>https://download.opensuse.org/repositories/home:/tools/openSUSE_Tumbleweed/</url></repo>"#,
        r#"</repo-list></stream>"#,
    );
    let exit_106 = CommandOutput {
        exit_code: 106,
        stdout: "<?xml version='1.0'?><stream><message type='warning'>Repository is out-of-date.</message><search-result version='0.0'><solvable-list/></search-result></stream>".to_owned(),
        stderr: "Repository 'obs-tools' is not cached".to_owned(),
    };
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--no-refresh", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--no-refresh",
                "--xmlout",
                "se",
                "-s",
                "-r",
                "obs-tools",
                "empty106",
            ],
            expect_elevate: Some(false),
            output: exit_106,
        },
    ]);

    let provider = ObsProvider::new("openSUSE_Tumbleweed", &runner).with_offline(true);
    let hits = provider
        .search("empty106")
        .expect("exit 106 with <solvable-list/> must succeed with empty results");
    assert_eq!(hits, Vec::new());
}

#[cfg(feature = "provider-copr")]
#[test]
fn copr_offline_skips_curl_in_search_and_info() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(COPR_LIST_OUT),
        },
    ]);

    let provider = CoprProvider::new(true, &runner).with_offline(true);
    let hits = provider.search("lazygit").expect("offline copr search");
    assert_eq!(hits, Vec::new());

    let local_info = provider
        .info("atim/lazygit")
        .expect("offline local copr info");
    assert_eq!(local_info.name, "atim/lazygit");
    assert!(local_info.installed);

    let missing = provider.info("other/nonexistent");
    assert!(matches!(missing, Err(BackendError::NotFound(_))));

    assert_eq!(runner.calls().len(), 2);
    assert!(
        !runner.calls().iter().any(|c| c.program == "curl"),
        "offline CoprProvider must never invoke curl: {:?}",
        runner.calls()
    );
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_parses_multiline_repo_and_solvable_tags() {
    let lr_xml = "<?xml version='1.0'?><stream><repo-list>\n\
<repo\n  alias=\"obs-tools\"\n  name=\"obs:tools\"\n  enabled=\"1\"><url>https://download.opensuse.org/repositories/home:/tools/openSUSE_Tumbleweed/</url></repo>\n\
</repo-list></stream>";
    let se_xml = "<?xml version='1.0'?><stream><search-result><solvable-list>\n\
<solvable\n  status=\"not-installed\"\n  name=\"starship\"\n  edition=\"1.21.0\"\n  repository=\"obs-tools\"\n  summary=\"Prompt\"/>\n\
</solvable-list></search-result></stream>";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--xmlout", "se", "-s", "-r", "obs-tools", "starship"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
    ]);

    let hits = ObsProvider::new("openSUSE_Tumbleweed", &runner)
        .search("starship")
        .expect("multiline obs search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "starship");
    assert_eq!(hits[0].source, "obs");
    assert_eq!(hits[0].verified, Some(false));
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_distro_target_maps_kalpa_even_with_non_dup_upgrade_mode() {
    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};
    use rpmx_core::source::obs_distro_target;

    let kalpa = DistroInfo {
        id: "opensuse-kalpa".to_owned(),
        variant: None,
        version_id: Some("20261205".to_owned()),
        pretty_name: "openSUSE Kalpa".to_owned(),
        logo: None,
        family: DistroFamily::OpenSuse,
        package_manager: PackageManager::TransactionalUpdate,
        upgrade_mode: UpgradeMode::Up,
        is_immutable: true,
        supports_rollback: true,
    };
    assert_eq!(obs_distro_target(&kalpa), "openSUSE_Tumbleweed");
}

#[cfg(feature = "provider-copr")]
#[test]
fn normalize_copr_spec_and_provider_handle_disabled_info_and_plan() {
    assert_eq!(
        normalize_copr_spec("https://copr.fedorainfracloud.org/coprs/g/sig/proj/").unwrap(),
        "@sig/proj"
    );
    assert_eq!(
        normalize_copr_spec("https://my.copr.example/coprs/owner/pkg/?foo=1").unwrap(),
        "my.copr.example/owner/pkg"
    );
    for bad in [
        "http://copr.fedorainfracloud.org/coprs/a/b",
        "https://copr.fedorainfracloud.org",
        "https://copr.fedorainfracloud.org/about",
        "https://copr.fedorainfracloud.org/coprs/onlyone",
        "owner/..",
    ] {
        assert!(normalize_copr_spec(bad).is_err(), "expected err: {bad}");
    }

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok("copr.fedorainfracloud.org/alice/tool (disabled)\n"),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: ok(r#"{"items":[{"name":"tool-bin"}]}"#),
        },
    ]);
    let provider = CoprProvider::new(false, &runner);
    assert!(provider.requires_elevation_for(&MutatingOp::SourceDisable {
        name: "alice/tool".into(),
    }));
    assert!(matches!(
        provider.list(ListFilter::Installed),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        provider.history(),
        Err(BackendError::UnsupportedOp(_))
    ));
    let info = provider.info("alice/tool").expect("disabled repo info");
    assert_eq!(info.version, "disabled");
    assert!(!info.installed);
    assert!(info.description.unwrap_or_default().contains("tool-bin"));

    let offline = CoprProvider::new(true, &runner).with_offline(true);
    assert_eq!(
        offline.search("alice").expect("offline search empty"),
        Vec::new()
    );

    let runner_plan = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(""),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["copr", "list"],
            expect_elevate: Some(false),
            output: ok(""),
        },
    ]);
    let p2 = CoprProvider::new(true, &runner_plan);
    let dis = p2
        .plan(&MutatingOp::SourceDisable {
            name: "alice/tool".into(),
        })
        .expect("plan disable");
    assert!(dis.summary.contains("Disable"));
    let rem = p2
        .plan(&MutatingOp::SourceRemove {
            name: "alice/tool".into(),
        })
        .expect("plan remove");
    assert!(rem.summary.contains("Remove"));
}

#[cfg(feature = "provider-obs")]
struct ObsSeqRunner(
    std::cell::RefCell<std::collections::VecDeque<Result<CommandOutput, BackendError>>>,
);

#[cfg(feature = "provider-obs")]
impl CommandRunner for ObsSeqRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.0
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(ok("")))
    }
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_provider_ops_cover_elevation_disabled_info_not_found_and_apply() {
    let xml = r#"<stream><repo-list><repo alias="obs:x" name="obs:x" enabled="0" url="https://download.opensuse.org/repositories/home:/x/15.6/"/></repo-list></stream>"#;
    let runner = ObsSeqRunner(std::cell::RefCell::new(
        vec![Ok(ok(xml)), Ok(ok(xml)), Ok(ok(xml)), Ok(ok(""))].into(),
    ));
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

    let xml_repos = r#"<stream><repo-list><repo alias="obs:tools" name="obs:tools" enabled="1" url="https://download.opensuse.org/repositories/devel:/tools/15.6/"/></repo-list></stream>"#;
    let nf_runner = ObsSeqRunner(std::cell::RefCell::new(
        vec![
            Ok(ok(xml_repos)),
            Err(BackendError::NotFound("no match in repo".to_owned())),
        ]
        .into(),
    ));
    let nf_provider = ObsProvider::new("15.6", &nf_runner).with_offline(true);
    assert_eq!(
        nf_provider.search("ripgrep").expect("offline search"),
        Vec::new()
    );

    let apply_runner = ObsSeqRunner(std::cell::RefCell::new(Vec::new().into()));
    let apply_provider = ObsProvider::new("15.6", &apply_runner).with_offline(true);
    for (op, expected) in [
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
    ] {
        assert!(
            apply_provider
                .apply(&op)
                .expect("apply")
                .summary
                .contains(expected)
        );
    }
}
