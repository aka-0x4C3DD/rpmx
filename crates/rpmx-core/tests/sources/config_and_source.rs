#[cfg(feature = "provider-flatpak")]
#[path = "../common/mod.rs"]
mod common;

use std::fs;
use std::path::PathBuf;

#[cfg(feature = "provider-flatpak")]
use common::{MockResponse, StubRunner, ok};
use rpmx_core::APP_ID;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::adapter::{BackendError, CommandOutput, ListFilter, MutatingOp};
use rpmx_core::config::{
    DownloadAccelerator, FlatpakScope, RpmxConfig, ScopeSetting, StartupTab, UiColorScheme,
    UiDensity, UiSurfaceStyle, UiTheme, parse_zypp_max_concurrent_connections,
};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::{FlatpakProvider, SourceProvider};

#[test]
fn parses_config_toml_priority_enabled_and_flatpak_scope() {
    let raw = r#"
# User preferences
[sources]
priority = ["flatpak", "native", "copr"]
enabled = ["native", "flatpak"]

[flatpak]
scope = "system"
"#;
    let cfg = RpmxConfig::parse(raw).expect("parse config");
    assert_eq!(cfg.priority, vec!["flatpak", "native", "copr"]);
    assert_eq!(cfg.enabled, vec!["native", "flatpak"]);
    assert_eq!(cfg.flatpak_scope, FlatpakScope::System);
    assert_eq!(cfg.ordered_enabled_sources(), vec!["flatpak", "native"]);
}

#[test]
fn rejects_invalid_config_scope() {
    let raw = r#"
[flatpak]
scope = "invalid"
"#;
    assert!(RpmxConfig::parse(raw).is_err());
}

#[test]
fn parses_multiline_arrays_and_nested_toml_tables() {
    let raw = r#"
[sources]
priority = [
  "flatpak", # prefer sandboxed desktop apps
  "native",
]
enabled = [
  "native",
  "flatpak",
]

[sources.flatpak]
scope = "system"

[sources.copr]
repos = ["user/project"]

[ui.appearance]
theme = "dark"
"#;
    let cfg = RpmxConfig::parse(raw).expect("parse nested/multiline config");
    assert_eq!(cfg.priority, vec!["flatpak", "native"]);
    assert_eq!(cfg.enabled, vec!["native", "flatpak"]);
    assert_eq!(cfg.flatpak_scope, FlatpakScope::System);
    assert_eq!(cfg.ordered_enabled_sources(), vec!["flatpak", "native"]);
}

#[test]
fn polkit_policy_file_matches_app_id_and_rules() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/policies/io.github.aka_0x4C3DD.rpmx.policy");
    let xml = fs::read_to_string(&path).expect("read polkit policy");
    let expected_action = format!("{APP_ID}.pkexec");
    assert!(xml.contains(&format!(r#"<action id="{expected_action}">"#)));
    assert!(xml.contains("<allow_active>auth_admin_keep</allow_active>"));
    assert!(xml.contains(
        r#"<annotate key="org.freedesktop.policykit.exec.path">/usr/bin/rpmx</annotate>"#
    ));
    assert!(xml.contains(
        r#"<annotate key="org.freedesktop.policykit.exec.argv1">--elevated-worker</annotate>"#
    ));
}

fn assert_full_config_parsed_fields(cfg: &RpmxConfig) {
    assert_eq!(cfg.flatpak_scope_setting, ScopeSetting::Ask);
    assert_eq!(cfg.effective_flatpak_scope(), FlatpakScope::User);
    assert_eq!(cfg.tarball_scope_setting, ScopeSetting::System);
    assert_eq!(cfg.updates.check_interval, 120);
    assert!(!cfg.updates.notifications);
    assert_eq!(cfg.updates.ignored, vec!["kernel", "firefox"]);
    assert!(cfg.offline);
    assert_eq!(cfg.appimage.dir.as_deref(), Some("/opt/my-appimages"));
    assert!(!cfg.appimage.desktop_entry);
    assert_eq!(cfg.downloads.parallel, 12);
    assert_eq!(cfg.downloads.accelerator, DownloadAccelerator::Aria2c);
    assert!(!cfg.downloads.icons);
    assert!(cfg.security.require_sha256);
    assert!(!cfg.security.confirm_third_party_repos);
    assert!(!cfg.rollback.backup_on_overwrite);
    assert_eq!(cfg.rollback.max_backups, 4);
    assert_eq!(cfg.cache_ttl_minutes, 15);
    assert_eq!(cfg.logs.retention, 9);
    assert!(cfg.logs.verbose);
}

fn assert_full_config_mutations_and_layering(cfg: &mut RpmxConfig) {
    assert_eq!(cfg.get("downloads.parallel").expect("get"), "12");
    cfg.set("downloads.parallel", "8").expect("set parallel");
    assert_eq!(cfg.downloads.parallel, 8);
    assert!(
        cfg.set("downloads.parallel", "25").is_err(),
        "parallel max is 20"
    );
    assert!(
        cfg.set("downloads.parallel", "0").is_err(),
        "parallel min is 1"
    );

    let serialized = cfg.to_toml();
    let reparsed = RpmxConfig::parse(&serialized).expect("reparse saved config");
    assert_eq!(reparsed, *cfg);

    cfg.reset(Some("downloads.parallel")).expect("reset one");
    assert_eq!(cfg.downloads.parallel, 5);

    let system_base = "[downloads]\nparallel = 3\n[security]\nrequire_sha256 = true\n";
    let user_overlay = "[downloads]\nparallel = 9\n";
    let merged = RpmxConfig::parse_layered(Some(system_base), Some(user_overlay)).expect("merge");
    assert_eq!(merged.downloads.parallel, 9);
    assert!(merged.security.require_sha256);

    assert_eq!(
        parse_zypp_max_concurrent_connections(
            "# download.max_concurrent_connections = 5\ndownload.max_concurrent_connections = 10\n"
        ),
        Some(10)
    );
}

#[test]
fn full_config_schema_round_trips_merges_validates_and_parses_zypp_conf() {
    let raw = r#"
[sources]
priority = ["copr", "native", "flatpak"]
enabled = ["native", "copr", "flatpak"]

[flatpak]
scope = "ask"

[tarball]
scope = "system"

[updates]
check_interval = 120
notifications = false
ask_for_reboot = true
ignored = ["kernel", "firefox"]

[behavior]
offline = true

[appimage]
dir = "/opt/my-appimages"
desktop_entry = false
auto_update = false

[downloads]
parallel = 12
accelerator = "aria2c"
icons = false

[security]
require_sha256 = true
confirm_third_party_repos = false

[rollback]
backup_on_overwrite = false
max_backups = 4

[cache]
ttl_minutes = 15

[logs]
retention = 9
verbose = true
"#;

    let mut cfg = RpmxConfig::parse(raw).expect("parse full schema");
    assert_full_config_parsed_fields(&cfg);
    assert_full_config_mutations_and_layering(&mut cfg);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_user_provider_handles_search_info_remotes_history_and_unprivileged_install() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "search", "bitwarden"],
            expect_elevate: Some(false),
            output: ok(
                "com.bitwarden.desktop\tBitwarden\t2026.11.0\tPassword manager\n\
                 com.bitwarden.desktop\tBitwarden\t2026.11.0\tDuplicate remote entry\n",
            ),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "info", "com.bitwarden.desktop"],
            expect_elevate: Some(false),
            output: ok(
                "\nBitwarden - A secure and free password manager\n\n            ID: com.bitwarden.desktop\n          Arch: x86_64\n       Version: 2026.11.0\n       License: GPL-3.0\n        Origin: flathub\n  Installation: user\n",
            ),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "remotes", "--show-disabled"],
            expect_elevate: Some(false),
            output: ok("flathub\tFlathub\thttps://dl.flathub.org/repo/\tuser\n\
                 fedora\tFedora\toci+https://registry.fedoraproject.org\tuser,disabled\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "history", "--reverse"],
            expect_elevate: Some(false),
            output: ok("Nov 28 23:51:31\tdeploy update\tcom.bitwarden.desktop\tflathub\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "search", "com.bitwarden.desktop"],
            expect_elevate: Some(false),
            output: ok("com.bitwarden.desktop\tBitwarden\t2026.11.0\tPassword manager\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--user",
                "install",
                "--noninteractive",
                "-y",
                "com.bitwarden.desktop",
            ],
            expect_elevate: Some(false),
            output: ok(""),
        },
    ]);

    let provider = FlatpakProvider::new(FlatpakScope::User, &runner);
    assert_eq!(provider.id(), "flatpak");
    let install_op = MutatingOp::Install {
        target: "com.bitwarden.desktop".to_owned(),
    };
    assert!(!provider.requires_elevation_for(&install_op));

    let hits = provider.search("bitwarden").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source, "flatpak");

    let details = provider.info("com.bitwarden.desktop").expect("info");
    assert!(details.installed);
    assert_eq!(details.version, "2026.11.0");
    assert_eq!(details.repo.as_deref(), Some("flathub"));

    let remotes = provider.sources_list().expect("remotes");
    assert_eq!(remotes.len(), 2);
    assert!(remotes[0].enabled);
    assert!(!remotes[1].enabled);

    let history = provider.history().expect("history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].command, "deploy update com.bitwarden.desktop");

    let plan = provider.plan(&install_op).expect("plan");
    assert!(!plan.reboot_required);
    let applied = provider.apply(&install_op).expect("apply");
    assert!(!applied.staged);
    assert_eq!(runner.calls().len(), 6);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_list_supports_installed_and_updates() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "list", "--app"],
            expect_elevate: Some(false),
            output: ok("org.gnome.Calculator\tCalculator\t47.0\tPerform math\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "remote-ls", "--updates", "--app"],
            expect_elevate: Some(false),
            output: ok("org.gnome.Calculator\tCalculator\t47.1\tPerform math\n"),
        },
    ]);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner);
    let installed = provider.list(ListFilter::Installed).expect("installed");
    assert!(installed[0].installed);
    let updates = provider.list(ListFilter::Updates).expect("updates");
    assert!(!updates[0].installed);
    assert_eq!(updates[0].version.as_deref(), Some("47.1"));
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_system_provider_requires_elevation_for_mutations() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--system",
            "uninstall",
            "--noninteractive",
            "-y",
            "com.example.App",
        ],
        expect_elevate: Some(true),
        output: ok(""),
    }]);

    let provider = FlatpakProvider::new(FlatpakScope::System, &runner);
    let op = MutatingOp::Remove {
        pkg: "com.example.App".to_owned(),
        delete_data: false,
    };
    assert!(provider.requires_elevation_for(&op));
    let _ = provider.apply(&op).expect("system uninstall");
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_plan_falls_back_to_remote_ls_and_normalizes_dash_remote_title() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "remotes", "--show-disabled"],
            expect_elevate: Some(false),
            output: ok("smoke-remote\t-\tfile:///tmp/fp-repo\tno-gpg-verify\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "search", "org.example.Smoke"],
            expect_elevate: Some(false),
            output: ok("No matches found\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "remote-ls", "--app"],
            expect_elevate: Some(false),
            output: ok("org.example.Smoke\tSmoke\norg.other.Unrelated\tOther\n"),
        },
    ]);

    let provider = FlatpakProvider::new(FlatpakScope::User, &runner);
    let remotes = provider.sources_list().expect("remotes");
    assert_eq!(remotes[0].name, "smoke-remote");

    let plan = provider
        .plan(&MutatingOp::Install {
            target: "org.example.Smoke".to_owned(),
        })
        .expect("plan via remote-ls fallback");
    assert_eq!(plan.changes[0].name, "org.example.Smoke");
    assert_eq!(runner.calls().len(), 3);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_info_falls_back_to_installed_list_when_info_cmd_fails() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "info", "org.example.Smoke"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 134,
                stdout: String::new(),
                stderr: "flatpak assertion failure".to_owned(),
            },
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "list", "--app"],
            expect_elevate: Some(false),
            output: ok("org.example.Smoke\tSmoke\n"),
        },
    ]);

    let provider = FlatpakProvider::new(FlatpakScope::User, &runner);
    let details = provider
        .info("org.example.Smoke")
        .expect("installed via list fallback");
    assert!(details.installed);
    assert_eq!(details.name, "org.example.Smoke");
    assert_eq!(details.summary.as_deref(), Some("Smoke"));
}

#[test]
fn config_supports_ui_and_startup_update_preferences() {
    let defaults = RpmxConfig::default();
    assert!(defaults.updates.check_on_startup);
    assert_eq!(defaults.ui.startup_tab, StartupTab::Dashboard);
    assert_eq!(defaults.ui.density, UiDensity::Comfortable);
    assert_eq!(defaults.ui.color_scheme, UiColorScheme::System);
    assert!(defaults.ui.browse_suggestions);

    let raw = r#"
[updates]
check_on_startup = false

[ui]
startup_tab = "updates"
density = "compact"
color_scheme = "dark"
browse_suggestions = false
"#;
    let mut cfg = RpmxConfig::parse(raw).expect("parse ui preferences");
    assert!(!cfg.updates.check_on_startup);
    assert_eq!(cfg.ui.startup_tab, StartupTab::Updates);
    assert_eq!(cfg.ui.density, UiDensity::Compact);
    assert_eq!(cfg.ui.color_scheme, UiColorScheme::Dark);
    assert!(!cfg.ui.browse_suggestions);

    let alias_cfg = RpmxConfig::parse("[browse]\nsuggestions = false\n").expect("browse alias");
    assert!(!alias_cfg.ui.browse_suggestions);

    assert_eq!(cfg.get("ui.density").expect("get density"), "compact");
    assert!(cfg.set("ui.startup_tab", "bogus").is_err());
    assert!(cfg.set("ui.density", "wide").is_err());
    assert!(cfg.set("ui.color_scheme", "neon").is_err());

    let serialized = cfg.to_toml();
    let reparsed = RpmxConfig::parse(&serialized).expect("reparse ui preferences");
    assert_eq!(reparsed, cfg);

    cfg.reset(Some("ui.density")).expect("reset density");
    assert_eq!(cfg.ui.density, UiDensity::Comfortable);
}

#[test]
fn config_supports_ui_theme_surface_and_accent_color() {
    let defaults = RpmxConfig::default();
    assert_eq!(UiTheme::default(), UiTheme::System);
    assert_eq!(UiTheme::ALL[0], UiTheme::System);
    assert_eq!(defaults.ui.theme, UiTheme::System);
    assert_eq!(defaults.ui.surface, UiSurfaceStyle::Subtle);
    assert_eq!(defaults.ui.accent_color, None);

    let raw = r##"
[ui]
theme = "catppuccin"
surface = "vivid"
accent_color = "#3584E4"
"##;
    let mut cfg = RpmxConfig::parse(raw).expect("parse theme preferences");
    assert_eq!(cfg.ui.theme, UiTheme::Catppuccin);
    assert_eq!(cfg.ui.surface, UiSurfaceStyle::Vivid);
    assert_eq!(cfg.ui.accent_color.as_deref(), Some("#3584e4"));

    for preset in [
        ("distro", UiTheme::Distro),
        ("system", UiTheme::System),
        ("cobalt", UiTheme::Cobalt),
        ("sage", UiTheme::Sage),
        ("nord", UiTheme::Nord),
        ("catppuccin", UiTheme::Catppuccin),
        ("sunset", UiTheme::Sunset),
        ("graphite", UiTheme::Graphite),
    ] {
        cfg.set("ui.theme", preset.0).expect("set theme preset");
        assert_eq!(cfg.ui.theme, preset.1);
        assert_eq!(cfg.get("ui.theme").expect("get theme"), preset.0);
    }

    assert!(cfg.set("ui.theme", "ultraviolet").is_err());
    assert!(cfg.set("ui.surface", "glossy").is_err());
    assert!(cfg.set("ui.accent_color", "not-a-color").is_err());
    assert!(cfg.set("ui.accent_color", "#12345").is_err());
    assert!(cfg.set("ui.accent_color", "#GGGGGG").is_err());

    let serialized = cfg.to_toml();
    let reparsed = RpmxConfig::parse(&serialized).expect("reparse theme config");
    assert_eq!(reparsed, cfg);

    cfg.reset(Some("ui.theme")).expect("reset theme");
    cfg.reset(Some("ui.surface")).expect("reset surface");
    cfg.reset(Some("ui.accent_color")).expect("reset accent");
    assert_eq!(cfg.ui.theme, UiTheme::System);
    assert_eq!(cfg.ui.surface, UiSurfaceStyle::Subtle);
    assert_eq!(cfg.ui.accent_color, None);
}

#[test]
fn config_supports_rollback_auto_snapshot_and_network_timeout() {
    let defaults = RpmxConfig::default();
    assert!(defaults.rollback.auto_snapshot);
    assert_eq!(defaults.network.timeout_secs, 120);

    let raw = r"
[rollback]
auto_snapshot = false

[network]
timeout_secs = 45
";
    let mut cfg = RpmxConfig::parse(raw).expect("parse network/rollback");
    assert!(!cfg.rollback.auto_snapshot);
    assert_eq!(cfg.network.timeout_secs, 45);
    assert_eq!(cfg.get("network.timeout_secs").expect("get"), "45");
    assert_eq!(cfg.get("rollback.auto_snapshot").expect("get"), "false");

    assert!(cfg.set("network.timeout_secs", "2").is_err());
    assert!(cfg.set("network.timeout_secs", "9999").is_err());
    cfg.reset(Some("network.timeout_secs"))
        .expect("reset timeout");
    assert_eq!(cfg.network.timeout_secs, 120);

    let reparsed = RpmxConfig::parse(&cfg.to_toml()).expect("roundtrip");
    assert_eq!(reparsed, cfg);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_update_records_previous_commit_and_rollback_reverts_commit() {
    use rpmx_core::adapter::{CommandOutput, CommandRequest, CommandRunner, MutatingOp};
    use rpmx_core::state::StateStore;

    struct RollbackMock {
        calls: std::sync::Mutex<Vec<(&'static str, Vec<String>, bool)>>,
        responses: std::sync::Mutex<std::collections::VecDeque<CommandOutput>>,
    }

    impl CommandRunner for RollbackMock {
        fn run(
            &self,
            req: &CommandRequest,
        ) -> Result<CommandOutput, rpmx_core::adapter::BackendError> {
            self.calls.lock().expect("lock").push((
                if req.program == "flatpak" {
                    "flatpak"
                } else {
                    "other"
                },
                req.args.clone(),
                req.elevate,
            ));
            Ok(self
                .responses
                .lock()
                .expect("lock")
                .pop_front()
                .expect("expected flatpak mock response"))
        }
    }

    let base = std::env::temp_dir().join(format!("rpmx-fp-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir");
    let store = StateStore::with_paths(base.join("user.db"), base.join("system.db"));

    let ok_out = |s: &str| CommandOutput {
        exit_code: 0,
        stdout: s.to_owned(),
        stderr: String::new(),
    };
    let prev_commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    let runner = RollbackMock {
        calls: std::sync::Mutex::new(Vec::new()),
        responses: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            ok_out(prev_commit),
            ok_out(""),
            ok_out("Dec 02 22:00:00\tdeploy update\torg.example.App\tflathub\n"),
            ok_out(""),
        ])),
    };

    let provider =
        FlatpakProvider::new(FlatpakScope::User, &runner).with_state_store(store.clone());
    provider
        .apply(&MutatingOp::Update {
            pkg: Some("org.example.App".to_owned()),
        })
        .expect("flatpak update records previous commit");

    let hist = provider.history().expect("flatpak history");
    assert!(
        hist.iter().any(
            |h| h.source.as_deref() == Some("flatpak") && h.rollback_id.as_deref() == Some("1")
        ),
        "expected rollback_id in flatpak history: {hist:?}"
    );

    let plan = provider
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("flatpak rollback plan");
    assert_eq!(plan.changes[0].version.as_deref(), Some(prev_commit));

    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("flatpak rollback applies --commit");

    let calls = runner.calls.lock().expect("lock").clone();
    let rollback_call = calls.last().expect("rollback invocation");
    assert_eq!(rollback_call.0, "flatpak");
    assert!(!rollback_call.2);
    assert!(rollback_call.1.contains(&format!("--commit={prev_commit}")));
    assert!(rollback_call.1.contains(&"org.example.App".to_owned()));

    let second = provider.plan(&MutatingOp::Rollback { tx_id: None });
    assert!(matches!(
        second,
        Err(rpmx_core::adapter::BackendError::NotFound(_))
    ));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn config_includes_v0_2_stretch_sources_in_priority() {
    let mut cfg = RpmxConfig::default();
    assert!(cfg.priority.iter().any(|s| s == "cargo-binstall"));
    assert!(cfg.priority.iter().any(|s| s == "github-releases"));
    assert!(!cfg.is_enabled("cargo-binstall"));
    assert!(!cfg.is_enabled("github-releases"));

    cfg.set(
        "sources.enabled",
        "native,flatpak,cargo-binstall,github-releases",
    )
    .expect("enable stretch providers");
    assert!(cfg.is_enabled("cargo-binstall"));
    assert!(cfg.is_enabled("github-releases"));
    assert!(cfg.ordered_enabled_sources().contains(&"cargo-binstall"));
    assert!(cfg.ordered_enabled_sources().contains(&"github-releases"));
}

#[test]
fn native_and_repo_providers_reject_delete_data_and_report_unsupported() {
    use rpmx_core::adapter::DistroAdapter as _;
    use rpmx_core::source::SourceProvider as _;

    struct NoopRunner;
    impl rpmx_core::adapter::CommandRunner for NoopRunner {
        fn run(
            &self,
            _req: &rpmx_core::adapter::CommandRequest,
        ) -> Result<rpmx_core::adapter::CommandOutput, rpmx_core::adapter::BackendError> {
            panic!("should reject delete_data before spawning backend");
        }
    }

    let runner = NoopRunner;
    let adapter = rpmx_core::adapter::DnfAdapter::new(true, &runner);
    let native = rpmx_core::source::NativeSourceProvider(&adapter);
    assert!(!native.supports_delete_data());

    let bad_remove = rpmx_core::adapter::MutatingOp::Remove {
        pkg: "ripgrep".to_owned(),
        delete_data: true,
    };
    assert!(matches!(
        adapter.plan(&bad_remove),
        Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        adapter.apply(&bad_remove),
        Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        native.plan(&bad_remove),
        Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        native.apply(&bad_remove),
        Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
    ));

    #[cfg(feature = "provider-copr")]
    {
        let copr = rpmx_core::source::CoprProvider::new(true, &runner);
        assert!(!copr.supports_delete_data());
        assert!(matches!(
            copr.plan(&bad_remove),
            Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
        ));
    }

    #[cfg(feature = "provider-obs")]
    {
        let obs = rpmx_core::source::ObsProvider::new("openSUSE_Tumbleweed", &runner);
        assert!(!obs.supports_delete_data());
        assert!(matches!(
            obs.plan(&bad_remove),
            Err(rpmx_core::adapter::BackendError::UnsupportedOp(_))
        ));
    }
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_delete_data_supports_user_only_passes_flag_without_unused_and_preserves_plan_changes() {
    let user_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "list", "--app"],
            expect_elevate: Some(false),
            output: ok("com.example.App\tExample\t1.0\tApp\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "list", "--app"],
            expect_elevate: Some(false),
            output: ok("com.example.App\tExample\t1.0\tApp\n"),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--user",
                "uninstall",
                "--noninteractive",
                "-y",
                "com.example.App",
            ],
            expect_elevate: Some(false),
            output: ok(""),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--user",
                "uninstall",
                "--noninteractive",
                "-y",
                "--delete-data",
                "com.example.App",
            ],
            expect_elevate: Some(false),
            output: ok(""),
        },
    ]);

    let user_fp = FlatpakProvider::new(FlatpakScope::User, &user_runner);
    assert!(user_fp.supports_delete_data());

    let default_op = MutatingOp::Remove {
        pkg: "com.example.App".to_owned(),
        delete_data: false,
    };
    let delete_op = MutatingOp::Remove {
        pkg: "com.example.App".to_owned(),
        delete_data: true,
    };

    let plan_default = user_fp.plan(&default_op).expect("plan default");
    let plan_delete = user_fp.plan(&delete_op).expect("plan delete_data");
    assert_eq!(plan_default.changes, plan_delete.changes);
    assert_ne!(plan_default.summary, plan_delete.summary);

    user_fp.apply(&default_op).expect("apply default");
    user_fp.apply(&delete_op).expect("apply delete_data");

    let calls = user_runner.calls();
    assert!(
        !calls[2]
            .args
            .iter()
            .any(|a| a == "--delete-data" || a == "--unused"),
        "default flatpak uninstall must not pass --delete-data or --unused: {:?}",
        calls[2].args
    );
    assert!(
        calls[3].args.iter().any(|a| a == "--delete-data")
            && !calls[3].args.iter().any(|a| a == "--unused"),
        "opt-in flatpak uninstall must pass --delete-data and never --unused: {:?}",
        calls[3].args
    );

    let sys_runner = StubRunner::new(vec![]);
    let sys_fp = FlatpakProvider::new(FlatpakScope::System, &sys_runner);
    assert!(!sys_fp.supports_delete_data());
    assert!(matches!(
        sys_fp.plan(&delete_op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        sys_fp.apply(&delete_op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_eq!(sys_runner.calls(), []);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_requests_remotes_and_verifies_appstream_xml_and_gz() {
    use std::process::Command;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!("rpmx-fp-xml-{}-{nanos}", std::process::id()));
    let flathub_dir = base.join("flathub/x86_64/active");
    fs::create_dir_all(&flathub_dir).expect("mkdir appstream");

    let xml_plain = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flatpak">
  <component type="desktop-application">
    <id>org.mozilla.firefox</id>
    <name>Firefox</name>
    <provides><id>firefox.desktop</id></provides>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>org.example.Unverified</id>
    <name>Unverified</name>
  </component>
</components>"#;
    fs::write(flathub_dir.join("appstream.xml"), xml_plain).expect("write plain xml");

    let xml_gz_src = flathub_dir.join("extra.xml");
    fs::write(
        &xml_gz_src,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flatpak">
  <component type="desktop-application">
    <id>org.gimp.GIMP</id>
    <name>GIMP</name>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>org.example.FalseFlag</id>
    <name>FalseFlag</name>
    <custom><value key="flathub::verification::verified">false</value></custom>
  </component>
</components>"#,
    )
    .expect("write extra xml");
    let gz_status = Command::new("gzip")
        .arg("-f")
        .arg(&xml_gz_src)
        .status()
        .expect("gzip");
    assert!(gz_status.success());

    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "search",
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            "app",
        ],
        expect_elevate: Some(false),
        output: ok("\
org.mozilla.firefox\tFirefox\t132.0\tBrowser\tfedora,flathub
org.mozilla.Firefox\tFirefox Fedora\t132.0\tFedora build\tfedora
org.gimp.GIMP\tGIMP\t2.10\tImage editor\tflathub
org.example.Unverified\tUnverified\t1.0\tUnverified\tflathub
org.example.FalseFlag\tFalseFlag\t1.0\tExplicit false\tflathub
org.gimp.GIMP\tGIMP\t2.10\tBeta\tflathub-beta
org.beta.Only\tBetaOnly\t1.0\tBeta only\tflathub-beta
"),
    }]);

    let repo_cfg = write_trusted_flathub_repo_config(&base);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(true)
        .with_appstream_dirs(vec![base.join("flathub")])
        .with_repo_config_paths(vec![repo_cfg]);
    let hits = provider.search("app").expect("search");
    let by_id: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_id["org.mozilla.firefox"], Some(true));
    assert_eq!(by_id["org.mozilla.Firefox"], None);
    assert_eq!(by_id["org.gimp.GIMP"], Some(true));
    assert_eq!(by_id["org.example.Unverified"], Some(false));
    assert_eq!(by_id["org.example.FalseFlag"], Some(false));
    assert_eq!(by_id["org.beta.Only"], None);

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_verifies_via_api_fallback_only_when_online_and_appstream_missing() {
    let online_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "search", "signal"],
            expect_elevate: Some(false),
            output: ok("org.signal.Signal\tSignal\t7.0\tMessenger\tflathub\n"),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: ok(r#"{"verified":true}"#),
        },
    ]);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!("rpmx-fp-api-{}-{nanos}", std::process::id()));
    let repo_cfg = write_trusted_flathub_repo_config(&base);
    let online = FlatpakProvider::new(FlatpakScope::User, &online_runner)
        .with_offline(false)
        .with_appstream_dirs(Vec::new())
        .with_repo_config_paths(vec![repo_cfg.clone()]);
    let hits = online.search("signal").expect("online fallback");
    assert_eq!(hits[0].verified, Some(true));

    let offline_runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &["--user", "search", "signal"],
        expect_elevate: Some(false),
        output: ok("org.signal.Signal\tSignal\t7.0\tMessenger\tflathub\n"),
    }]);
    let offline = FlatpakProvider::new(FlatpakScope::User, &offline_runner)
        .with_offline(true)
        .with_appstream_dirs(Vec::new())
        .with_repo_config_paths(vec![repo_cfg]);
    let offline_hits = offline.search("signal").expect("offline fallback");
    assert_eq!(offline_hits[0].verified, None);
    assert_eq!(offline_runner.calls().len(), 1);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_degrades_gracefully_on_corrupt_or_truncated_appstream_and_curl_error() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!("rpmx-fp-bad-{}-{nanos}", std::process::id()));
    let flathub_dir = base.join("flathub");
    fs::create_dir_all(&flathub_dir).expect("mkdir");
    fs::write(flathub_dir.join("appstream.xml.gz"), b"not-valid-gzip").expect("corrupt gz");
    fs::write(
        flathub_dir.join("truncated.xml"),
        "<components><component><id>org.mozilla.firefox</id><custom><value key=\"flathub::verification::verified\">true</value>",
    )
    .expect("truncated xml");

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &["--user", "search", "firefox"],
            expect_elevate: Some(false),
            output: ok("org.mozilla.firefox\tFirefox\t132.0\tBrowser\tflathub\n"),
        },
        MockResponse {
            expect_program: "curl",
            expect_args_contain: &["-fsSL"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 22,
                stdout: String::new(),
                stderr: "HTTP 500".to_owned(),
            },
        },
    ]);
    let repo_cfg = write_trusted_flathub_repo_config(&base);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(false)
        .with_appstream_dirs(vec![flathub_dir])
        .with_repo_config_paths(vec![repo_cfg]);
    let hits = provider.search("firefox").expect("degrades cleanly");
    assert_eq!(hits[0].verified, None);

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_handles_self_closing_value_and_id_tags_before_verified_flag() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base =
        std::env::temp_dir().join(format!("rpmx-fp-selfclose-{}-{nanos}", std::process::id()));
    let flathub_dir = base.join("flathub/x86_64/active");
    fs::create_dir_all(&flathub_dir).expect("mkdir appstream");

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flatpak">
  <component type="addon"/>
  <component type="desktop-application">
    <id>org.kde.arianna</id>
    <name>Arianna</name>
    <custom>
      <value key="KDE::mastodon">https://kde.social/@arianna</value>
      <value key="KDE::supporters"/>
      <value key="flathub::verification::verified">true</value>
    </custom>
  </component>
  <component type="desktop-application">
    <id>org.example.SpacedSelfClose</id>
    <name>SpacedSelfClose</name>
    <custom>
      <value key="other" />
      <value key="flathub::verification::verified">true</value>
    </custom>
  </component>
  <component type="desktop-application">
    <id type="empty"/>
    <id>org.example.SelfClosingId</id>
    <name>SelfClosingId</name>
    <custom>
      <value key="flathub::verification::verified">true</value>
    </custom>
  </component>
  <component type="desktop-application">
    <id>org.example.SelfClosingVerified</id>
    <name>SelfClosingVerified</name>
    <custom>
      <value key="flathub::verification::verified"/>
    </custom>
  </component>
</components>"#;
    fs::write(flathub_dir.join("appstream.xml"), xml).expect("write appstream xml");

    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "search",
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            "kde",
        ],
        expect_elevate: Some(false),
        output: ok("\
org.kde.arianna\tArianna\t24.08\tEPub reader\tflathub
org.example.SpacedSelfClose\tSpacedSelfClose\t1.0\tSpaced self close\tflathub
org.example.SelfClosingId\tSelfClosingId\t1.0\tSelf closing id\tflathub
org.example.SelfClosingVerified\tSelfClosingVerified\t1.0\tSelf closing verified\tflathub
"),
    }]);

    let repo_cfg = write_trusted_flathub_repo_config(&base);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(true)
        .with_appstream_dirs(vec![base.join("flathub")])
        .with_repo_config_paths(vec![repo_cfg]);
    let hits = provider.search("kde").expect("search");
    let by_id: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_id["org.kde.arianna"], Some(true));
    assert_eq!(by_id["org.example.SpacedSelfClose"], Some(true));
    assert_eq!(by_id["org.example.SelfClosingId"], Some(true));
    assert_eq!(by_id["org.example.SelfClosingVerified"], Some(false));

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_gates_verification_on_flathub_remote_and_matches_desktop_bundle_ids() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!("rpmx-fp-gate-{}-{nanos}", std::process::id()));
    let flathub_dir = base.join("flathub/x86_64/active");
    let spoof_dir = base.join("thirdparty-remote/x86_64/active");
    fs::create_dir_all(&flathub_dir).expect("mkdir flathub");
    fs::create_dir_all(&spoof_dir).expect("mkdir spoof");

    let fh_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flathub">
  <component type="desktop-application">
    <id>com.github.hluk.copyq.desktop</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
    <bundle type="flatpak">app/com.github.hluk.copyq/x86_64/stable</bundle>
  </component>
  <component type="desktop-application">
    <id>com.bitwarden.desktop</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
</components>"#;
    fs::write(flathub_dir.join("appstream.xml"), fh_xml).expect("write flathub xml");

    let spoof_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="thirdparty-remote">
  <component type="desktop-application">
    <id>org.spoof.Evil</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>com.bitwarden.desktop</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
</components>"#;
    fs::write(spoof_dir.join("appstream.xml"), spoof_xml).expect("write spoof xml");

    let search_out = concat!(
        "\tMalformedLeadingTab\t1.0\tShould be skipped\tflathub\n",
        "com.github.hluk.copyq\tCopyQ\t9.1.0\tClipboard manager\tfedora,Flathub\n",
        "com.bitwarden.desktop\tBitwarden Mirror\t2026.11.0\tThird-party mirror\tthirdparty-remote\n",
        "org.spoof.Evil\tSpoof App\t1.0\tSpoofed xml\tflathub\n",
    );
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "search",
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            "app",
        ],
        expect_elevate: Some(false),
        output: ok(search_out),
    }]);

    // Pass parent `base` containing both `flathub/` and `thirdparty-remote/` to ensure
    // non-flathub directories cannot poison Flathub verification maps either.
    let repo_cfg = write_trusted_flathub_repo_config(&base);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(true)
        .with_appstream_dirs(vec![base.clone()])
        .with_repo_config_paths(vec![repo_cfg]);
    let hits = provider.search("app").expect("search");
    let by_id: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert!(!by_id.contains_key("MalformedLeadingTab"));
    assert_eq!(by_id["com.github.hluk.copyq"], Some(true));
    assert_eq!(by_id["com.bitwarden.desktop"], None);
    assert_eq!(by_id["org.spoof.Evil"], None);

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_fails_closed_when_untrusted_co_remote_present() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!("rpmx-fp-co-{}-{nanos}", std::process::id()));
    let flathub_dir = base.join("flathub/x86_64/active");
    fs::create_dir_all(&flathub_dir).expect("mkdir flathub");

    let fh_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flathub">
  <component type="desktop-application">
    <id>com.example.DualA</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>com.example.DualB</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>com.example.Comma</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>org.mozilla.firefox</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>org.gimp.GIMP</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
</components>"#;
    fs::write(flathub_dir.join("appstream.xml"), fh_xml).expect("write flathub xml");

    let search_out = "\
com.example.DualA\tDualA\t1.0\tThird-party first\tthirdparty-remote
com.example.DualA\tDualA\t1.0\tFlathub second\tflathub
com.example.DualB\tDualB\t1.0\tFlathub first\tflathub
com.example.DualB\tDualB\t1.0\tThird-party second\tthirdparty-remote
com.example.Comma\tComma\t1.0\tComma-joined\tthirdparty-remote,flathub
org.mozilla.firefox\tFirefox\t132.0\tBrowser\tfedora,flathub
org.gimp.GIMP\tGIMP\t2.10\tImage editor\tflathub
org.gimp.GIMP\tGIMP\t2.10\tBeta\tflathub-beta
";
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "search",
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            "app",
        ],
        expect_elevate: Some(false),
        output: ok(search_out),
    }]);

    let repo_cfg = base.join("trusted.config");
    fs::write(
        &repo_cfg,
        "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\n",
    )
    .expect("write trusted repo config");
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(true)
        .with_appstream_dirs(vec![base.join("flathub")])
        .with_repo_config_paths(vec![repo_cfg]);
    let hits = provider.search("app").expect("search");
    let by_id: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_id["com.example.DualA"], Some(false));
    assert_eq!(by_id["com.example.DualB"], Some(false));
    assert_eq!(by_id["com.example.Comma"], Some(false));
    assert_eq!(by_id["org.mozilla.firefox"], Some(true));
    assert_eq!(by_id["org.gimp.GIMP"], Some(true));

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
fn write_trusted_flathub_repo_config(base: &std::path::Path) -> std::path::PathBuf {
    fs::create_dir_all(base).expect("mkdir base");
    let cfg = base.join("trusted-flathub.config");
    fs::write(
        &cfg,
        "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\n",
    )
    .expect("write trusted flathub repo config");
    cfg
}

#[cfg(feature = "provider-flatpak")]
fn run_flathub_repo_config_probe(
    base: &std::path::Path,
    file_stem: &str,
    contents: &str,
) -> std::collections::HashMap<String, Option<bool>> {
    let search_out = "\
org.gimp.GIMP\tGIMP\t2.10\tImage editor\tflathub
com.example.Mixed\tMixed\t1.0\tUntrusted co-remote\tthirdparty-remote,flathub
";
    let cfg_path = base.join(format!("{file_stem}.config"));
    fs::write(&cfg_path, contents).expect("write repo config");
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "search",
            "--columns=application:f,name:f,version:f,description:f,remotes:f",
            "gimp",
        ],
        expect_elevate: Some(false),
        output: ok(search_out),
    }]);
    let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
        .with_offline(true)
        .with_appstream_dirs(vec![base.join("flathub")])
        .with_repo_config_paths(vec![cfg_path]);
    provider
        .search("gimp")
        .expect("search")
        .into_iter()
        .map(|p| (p.name, p.verified))
        .collect()
}

#[cfg(feature = "provider-flatpak")]
fn setup_flathub_repo_config_fixture(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base = std::env::temp_dir().join(format!(
        "rpmx-fp-cfg-{label}-{}-{nanos}",
        std::process::id()
    ));
    let flathub_dir = base.join("flathub/x86_64/active");
    fs::create_dir_all(&flathub_dir).expect("mkdir flathub");

    let fh_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flathub">
  <component type="desktop-application">
    <id>org.gimp.GIMP</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
  <component type="desktop-application">
    <id>com.example.Mixed</id>
    <custom><value key="flathub::verification::verified">true</value></custom>
  </component>
</components>"#;
    fs::write(flathub_dir.join("appstream.xml"), fh_xml).expect("write flathub xml");
    base
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_rejects_untrusted_flathub_repo_configs() {
    let base = setup_flathub_repo_config_fixture("untrusted");
    let untrusted_configs = [
        (
            "evil-host",
            "[remote \"flathub\"]\nurl=https://evil.example/repo/\n",
        ),
        (
            "subdomain-spoof",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org.evil.example/repo/\n",
        ),
        (
            "userinfo",
            "[remote \"flathub\"]\nurl=https://user@dl.flathub.org/repo/\n",
        ),
        (
            "file-scheme",
            "[remote \"flathub\"]\nurl=file:///tmp/spoof\n",
        ),
        (
            "http-scheme",
            "[remote \"flathub\"]\nurl=http://dl.flathub.org/repo/\n",
        ),
        (
            "host-whitespace",
            "[remote \"flathub\"]\nurl=https://evil.example .flathub.org/repo/\n",
        ),
        (
            "trailing-url-whitespace",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/ https://evil.example/repo/\n",
        ),
        (
            "percent-encoded-host",
            "[remote \"flathub\"]\nurl=https://evil.example%2f.flathub.org/repo/\n",
        ),
        (
            "metalink-only",
            "[remote \"flathub\"]\nmetalink=https://evil.example/metalink.xml\n",
        ),
        (
            "metalink-override",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\nmetalink=https://evil.example/metalink.xml\n",
        ),
        (
            "missing-endpoint",
            "[remote \"flathub\"]\ngpg-verify=true\n",
        ),
        (
            "no-space-section",
            "[remote\"flathub\"]\nurl=https://evil.example/repo/\n",
        ),
        (
            "duplicate-url-keys",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\nurl=https://evil.example/repo/\n",
        ),
        (
            "multiple-sections",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\n[remote \"flathub\"]\nurl=https://evil.example/repo/\n",
        ),
    ];
    for (idx, (label, contents)) in untrusted_configs.iter().enumerate() {
        let by_id = run_flathub_repo_config_probe(&base, &format!("untrusted-{idx}"), contents);
        assert_eq!(by_id["org.gimp.GIMP"], None, "expected None for {label}");
        assert_eq!(
            by_id["com.example.Mixed"],
            Some(false),
            "untrusted co-remote must remain Some(false) for {label}"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_accepts_trusted_flathub_repo_configs() {
    let base = setup_flathub_repo_config_fixture("trusted");
    let trusted_configs = [
        (
            "dl-flathub",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\n",
        ),
        (
            "dl-flathub-port",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org:443/repo/\n",
        ),
        (
            "flathub-root",
            "[remote \"flathub\"]\nurl=https://flathub.org/repo\n",
        ),
        (
            "oci-https",
            "[remote \"flathub\"]\nurl=oci+https://dl.flathub.org/repo/\n",
        ),
        (
            "trusted-url-and-metalink",
            "[remote \"flathub\"]\nurl=https://dl.flathub.org/repo/\nmetalink=https://dl.flathub.org/summary.idx\n",
        ),
    ];
    for (idx, (label, contents)) in trusted_configs.iter().enumerate() {
        let by_id = run_flathub_repo_config_probe(&base, &format!("trusted-{idx}"), contents);
        assert_eq!(
            by_id["org.gimp.GIMP"],
            Some(true),
            "expected Some(true) for {label}"
        );
        assert_eq!(by_id["com.example.Mixed"], Some(false));
    }
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_custom_appstream_dirs_enforces_default_xdg_repo_config() {
    if let Some(base_os) = std::env::var_os("RPMX_FP_XDG_CHILD") {
        let runner = StubRunner::new(vec![MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--user",
                "search",
                "--columns=application:f,name:f,version:f,description:f,remotes:f",
                "gimp",
            ],
            expect_elevate: Some(false),
            output: ok("org.gimp.GIMP\tGIMP\t2.10\tImage editor\tflathub\n"),
        }]);
        let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
            .with_offline(true)
            .with_appstream_dirs(vec![std::path::PathBuf::from(base_os).join("flathub")]);
        let hits = provider.search("gimp").expect("search");
        assert_eq!(hits[0].verified, None);
        return;
    }

    let base = setup_flathub_repo_config_fixture("xdg-default");
    let xdg_repo = base.join("xdg/flatpak/repo");
    fs::create_dir_all(&xdg_repo).expect("mkdir xdg flatpak repo");
    fs::write(
        xdg_repo.join("config"),
        "[remote \"flathub\"]\nurl=https://evil.example/repo/\n",
    )
    .expect("write untrusted default repo config");

    let exe = std::env::current_exe().expect("current test binary");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "flatpak_custom_appstream_dirs_enforces_default_xdg_repo_config",
            "--nocapture",
        ])
        .env("RPMX_FP_XDG_CHILD", &base)
        .env("XDG_DATA_HOME", base.join("xdg"))
        .env_remove("MOCK_BACKEND")
        .output()
        .expect("run child test process");
    let _ = fs::remove_dir_all(&base);
    assert!(
        output.status.success(),
        "child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_search_fails_closed_on_missing_unreadable_or_sectionless_repo_config() {
    let base = setup_flathub_repo_config_fixture("fail-closed");
    let search_out = "org.gimp.GIMP\tGIMP\t2.10\tImage editor\tflathub\n";

    let missing_path = base.join("nonexistent.config");
    let unreadable_path = base.join("unreadable-dir.config");
    fs::create_dir_all(&unreadable_path).expect("mkdir unreadable config sentinel");
    let sectionless_path = base.join("sectionless.config");
    fs::write(
        &sectionless_path,
        "[core]\nrepo_version=1\n[remote \"fedora\"]\nurl=oci+https://registry.fedoraproject.org\n",
    )
    .expect("write sectionless config");

    for (label, cfg_path) in [
        ("missing", missing_path),
        ("unreadable-dir", unreadable_path),
        ("sectionless", sectionless_path),
    ] {
        let runner = StubRunner::new(vec![MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--user",
                "search",
                "--columns=application:f,name:f,version:f,description:f,remotes:f",
                "gimp",
            ],
            expect_elevate: Some(false),
            output: ok(search_out),
        }]);
        let provider = FlatpakProvider::new(FlatpakScope::User, &runner)
            .with_offline(true)
            .with_appstream_dirs(vec![base.join("flathub")])
            .with_repo_config_paths(vec![cfg_path]);
        let hits = provider.search("gimp").expect("search");
        assert_eq!(
            hits[0].verified, None,
            "expected None for {label} repo config"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_remove_unused_parses_table_and_applies_user_and_system() {
    use rpmx_core::config::FlatpakScope;

    let runner_plan = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &["--user", "uninstall", "--unused"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: "\n        ID                             Branch        Op\n 1.     org.freedesktop.Platform       24.08         r\n 2.     org.gnome.Platform             47            r\n\nProceed with these changes to the user installation? [Y/n]: ".to_owned(),
            stderr: String::new(),
        },
    }]);
    let user_provider = FlatpakProvider::new(FlatpakScope::User, &runner_plan);
    let unused_plan = user_provider.plan_remove_unused().expect("plan unused");
    assert_eq!(unused_plan.changes.len(), 2);
    assert_eq!(unused_plan.changes[0].name, "org.freedesktop.Platform");
    assert_eq!(unused_plan.changes[1].name, "org.gnome.Platform");

    let runner_none = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &["--user", "uninstall", "--unused"],
        expect_elevate: Some(false),
        output: ok("Nothing unused to uninstall.\n"),
    }]);
    let none_plan = FlatpakProvider::new(FlatpakScope::User, &runner_none)
        .plan_remove_unused()
        .expect("nothing unused");
    assert_eq!(none_plan.changes, Vec::new());

    let runner_err = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &["--user", "uninstall", "--unused"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "error: database lock failed".to_owned(),
        },
    }]);
    assert!(matches!(
        FlatpakProvider::new(FlatpakScope::User, &runner_err).plan_remove_unused(),
        Err(BackendError::CommandFailed { .. })
    ));

    let runner_sys = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &["--system", "uninstall", "-y", "--unused"],
        expect_elevate: Some(true),
        output: ok("Uninstall complete.\n"),
    }]);
    let sys_unused = FlatpakProvider::new(FlatpakScope::System, &runner_sys)
        .apply_remove_unused()
        .expect("apply unused system");
    assert!(sys_unused.summary.contains("flatpak system"));
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_remove_many_validates_deduplicates_and_batches() {
    use rpmx_core::config::FlatpakScope;

    let empty_runner = StubRunner::new(vec![]);
    let empty_provider = FlatpakProvider::new(FlatpakScope::User, &empty_runner);
    assert!(matches!(
        empty_provider.plan_remove_many(&[]),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        empty_provider.apply_remove_many(&["--user".to_owned()]),
        Err(BackendError::UnsupportedOp(_))
    ));

    let list_missing_runner = StubRunner::new(vec![MockResponse {
        expect_program: "flatpak",
        expect_args_contain: &[
            "--user",
            "list",
            "--app",
            "--columns=application:f,name:f,version:f,description:f",
        ],
        expect_elevate: Some(false),
        output: ok("org.mozilla.firefox\tFirefox\t132\tWeb browser\n"),
    }]);
    assert!(matches!(
        FlatpakProvider::new(FlatpakScope::User, &list_missing_runner)
            .plan_remove_many(&["org.gimp.GIMP".to_owned()]),
        Err(BackendError::NotFound(_))
    ));

    let batch_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--system",
                "list",
                "--app",
                "--columns=application:f,name:f,version:f,description:f",
            ],
            expect_elevate: Some(false),
            output: ok(
                "org.mozilla.firefox\tFirefox\t132\tBrowser\norg.gimp.GIMP\tGIMP\t2.10\tEditor\n",
            ),
        },
        MockResponse {
            expect_program: "flatpak",
            expect_args_contain: &[
                "--system",
                "uninstall",
                "--noninteractive",
                "-y",
                "org.mozilla.firefox",
                "org.gimp.GIMP",
            ],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);
    let batch_provider = FlatpakProvider::new(FlatpakScope::System, &batch_runner);
    let batch_plan = batch_provider
        .plan_remove_many(&[
            "org.mozilla.firefox".to_owned(),
            "org.mozilla.firefox".to_owned(),
            "org.gimp.GIMP".to_owned(),
        ])
        .expect("plan batch remove");
    assert_eq!(batch_plan.changes.len(), 2);
    let batch_outcome = batch_provider
        .apply_remove_many(&[
            "org.mozilla.firefox".to_owned(),
            "org.mozilla.firefox".to_owned(),
            "org.gimp.GIMP".to_owned(),
        ])
        .expect("batch remove");
    assert_eq!(batch_outcome.changes.len(), 2);
}
