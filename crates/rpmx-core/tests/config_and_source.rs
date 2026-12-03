#[cfg(feature = "provider-flatpak")]
use std::cell::RefCell;
#[cfg(feature = "provider-flatpak")]
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;

use rpmx_core::APP_ID;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, ListFilter, MutatingOp,
};
use rpmx_core::config::{
    DownloadAccelerator, FlatpakScope, RpmxConfig, ScopeSetting, StartupTab, UiColorScheme,
    UiDensity, parse_zypp_max_concurrent_connections,
};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::{FlatpakProvider, SourceProvider};

#[cfg(feature = "provider-flatpak")]
struct MockResponse {
    expect_program: &'static str,
    expect_args_contain: &'static [&'static str],
    expect_elevate: Option<bool>,
    output: CommandOutput,
}

#[cfg(feature = "provider-flatpak")]
struct StubRunner {
    responses: RefCell<VecDeque<MockResponse>>,
    recorded: RefCell<Vec<CommandRequest>>,
}

#[cfg(feature = "provider-flatpak")]
impl StubRunner {
    fn new(responses: Vec<MockResponse>) -> Self {
        Self {
            responses: RefCell::new(VecDeque::from(responses)),
            recorded: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<CommandRequest> {
        self.recorded.borrow().clone()
    }
}

#[cfg(feature = "provider-flatpak")]
impl CommandRunner for StubRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.recorded.borrow_mut().push(req.clone());
        let expected = self
            .responses
            .borrow_mut()
            .pop_front()
            .expect("unexpected command call");
        assert_eq!(req.program, expected.expect_program);
        for arg in expected.expect_args_contain {
            assert!(
                req.args.iter().any(|a| a == arg),
                "expected arg `{arg}` in {:?} for {}",
                req.args,
                req.program
            );
        }
        if let Some(elevate) = expected.expect_elevate {
            assert_eq!(req.elevate, elevate);
        }
        Ok(expected.output)
    }
}

#[cfg(feature = "provider-flatpak")]
fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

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
        .join("../../dist/polkit/io.github.aka_0x4C3DD.rpmx.policy");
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
    assert_eq!(reparsed, cfg);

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
