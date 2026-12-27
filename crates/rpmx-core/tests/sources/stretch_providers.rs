#![cfg(any(
    feature = "provider-cargo-binstall",
    feature = "provider-github-releases",
    feature = "provider-homebrew"
))]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, ListFilter, MutatingOp,
};
use rpmx_core::source::SourceProvider;
use rpmx_core::state::StatePaths;

#[cfg(feature = "provider-github-releases")]
use rpmx_core::source::{
    AppImagePaths, AppImageProvider, GithubReleasePaths, GithubReleasesProvider, TarballPaths,
    normalize_github_repo,
};
#[cfg(feature = "provider-cargo-binstall")]
use rpmx_core::source::{CargoBinstallPaths, CargoBinstallProvider};
#[cfg(feature = "provider-homebrew")]
use rpmx_core::source::{HomebrewPaths, HomebrewProvider};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir temp_dir");
    dir
}

struct MockRunner {
    responses: RefCell<VecDeque<Result<CommandOutput, BackendError>>>,
    calls: RefCell<Vec<CommandRequest>>,
    copy_download: Option<(String, PathBuf)>,
}

impl MockRunner {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            responses: RefCell::new(responses.into_iter().map(Ok).collect()),
            calls: RefCell::new(Vec::new()),
            copy_download: None,
        }
    }

    fn with_download_fixture(mut self, target_url_substr: &str, payload: PathBuf) -> Self {
        self.copy_download = Some((target_url_substr.to_owned(), payload));
        self
    }

    fn calls(&self) -> Vec<CommandRequest> {
        self.calls.borrow().clone()
    }
}

impl CommandRunner for MockRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.calls.borrow_mut().push(req.clone());
        if matches!(req.program.as_str(), "tar" | "sha256sum") {
            let out = Command::new(&req.program)
                .args(&req.args)
                .output()
                .map_err(|e| BackendError::Io(format!("failed spawning {}: {e}", req.program)))?;
            return Ok(CommandOutput {
                exit_code: out.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        if let Some((ref needle, ref payload)) = self.copy_download
            && req.program == "curl"
            && req.args.iter().any(|a| a.contains(needle))
            && let Some(pos) = req.args.iter().position(|a| a == "-o")
            && let Some(dest) = req.args.get(pos + 1)
        {
            fs::copy(payload, dest).expect("copy mock archive download");
        }
        self.responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }
}

fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

#[cfg(feature = "provider-github-releases")]
fn build_tar_gz_and_sha(stage_root: &Path, dest_archive: &Path) -> String {
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(dest_archive)
        .args(["-C"])
        .arg(stage_root)
        .arg(".")
        .status()
        .expect("tar create archive");
    assert!(status.success(), "tar archive creation failed");
    let out = Command::new("sha256sum")
        .arg(dest_archive)
        .output()
        .expect("sha256sum");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("digest")
        .to_owned()
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn cargo_binstall_searches_inspects_lists_installs_updates_and_removes() {
    let base = temp_dir("rpmx-binstall-test");
    let cargo_home = base.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo_home");
    fs::write(
        cargo_home.join(".crates2.json"),
        r#"{"installs":{"ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)":{"version_req":null,"bins":["rg"],"features":[]}}}"#,
    )
    .expect("write .crates2.json");

    let paths = CargoBinstallPaths {
        cargo_home,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let search_json = r#"{"crates":[{"id":"ripgrep","max_stable_version":"14.1.0","description":"Fast grep tool"},{"id":"bat","max_stable_version":"0.24.0","description":"Cat clone with wings"}]}"#;
    let info_json = r#"{"crate":{"id":"bat","max_stable_version":"0.24.0","description":"A cat(1) clone with syntax highlighting.","repository":"https://github.com/sharkdp/bat"},"versions":[{"num":"0.24.0","license":"MIT OR Apache-2.0"}]}"#;

    let runner = MockRunner::new(vec![
        ok(search_json),
        ok(info_json),
        ok("Dry-run resolved bat v0.24.0 binary\n"),
        ok("Installed package bat v0.24.0\n"),
        ok("Updated bat\n"),
        ok("Removing bat\n"),
    ]);

    let provider = CargoBinstallProvider::with_paths(paths, &runner);
    assert_eq!(provider.id(), "cargo-binstall");
    assert!(!provider.requires_elevation_for(&MutatingOp::Install {
        target: "bat".to_owned()
    }));
    assert!(
        provider
            .plan(&MutatingOp::Install {
                target: "--bad-flag".to_owned()
            })
            .is_err()
    );
    assert!(
        provider
            .plan(&MutatingOp::Install {
                target: "../escape".to_owned()
            })
            .is_err()
    );

    let hits = provider.search("bat").expect("cargo search");
    assert_eq!(hits.len(), 2);
    assert!(hits[0].installed);
    assert!(!hits[1].installed);
    assert_eq!(hits[1].source, "cargo-binstall");

    let installed = provider
        .list(ListFilter::Installed)
        .expect("list installed");
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].name, "ripgrep");
    assert_eq!(installed[0].version.as_deref(), Some("14.1.0"));

    let details = provider.info("bat").expect("cargo info");
    assert_eq!(details.version, "0.24.0");
    assert_eq!(details.license.as_deref(), Some("MIT OR Apache-2.0"));

    let plan = provider
        .plan(&MutatingOp::Install {
            target: "bat".to_owned(),
        })
        .expect("binstall plan");
    assert_eq!(plan.changes.len(), 1);
    assert_ne!(plan.summary, "");

    provider
        .apply(&MutatingOp::Install {
            target: "bat".to_owned(),
        })
        .expect("binstall apply");
    provider
        .apply(&MutatingOp::Update {
            pkg: Some("bat".to_owned()),
        })
        .expect("binstall update");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "bat".to_owned(),
            delete_data: false,
        })
        .expect("cargo uninstall");

    let hist = provider.history().expect("cargo-binstall history");
    assert!(hist.iter().any(|h| h.command.contains("install bat")));
    let calls = runner.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.program == "cargo-binstall" && !c.elevate)
    );
    assert!(
        calls
            .iter()
            .any(|c| c.program == "cargo" && c.args.iter().any(|a| a == "uninstall"))
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
fn setup_gh_fixture(base: &Path) -> (GithubReleasePaths, PathBuf, String, String, String) {
    let stage = base.join("stage/mygh-1.2");
    fs::create_dir_all(stage.join("bin")).expect("mkdir bin");
    let bin = stage.join("bin/mygh");
    fs::write(&bin, "#!/bin/sh\necho mygh-1.2\n").expect("write bin");
    #[cfg(unix)]
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let archive = base.join("mygh-1.2-x86_64-unknown-linux-gnu.tar.gz");
    let real_sha = build_tar_gz_and_sha(&base.join("stage"), &archive);

    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    };
    let asset_url =
        format!("https://github.com/acme/mygh/releases/download/v1.2.0/mygh-1.2-{arch_tag}.tar.gz");
    let search_json = r#"{"items":[{"full_name":"acme/mygh","description":"Release tool"}]}"#;
    let release_json = format!(
        r#"{{"tag_name":"v1.2.0","body":"Fast GitHub CLI binary.","assets":[{{"name":"mygh-1.2-windows.zip","browser_download_url":"https://github.com/acme/mygh/releases/download/v1.2.0/mygh.zip"}},{{"name":"mygh-1.2-{arch_tag}.tar.gz","browser_download_url":"{asset_url}"}}]}}"#
    );
    let paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        },
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
    };
    (
        paths,
        archive,
        real_sha,
        search_json.to_owned(),
        release_json,
    )
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_rejects_bad_repo_checksum_or_untrusted_host() {
    assert_eq!(
        normalize_github_repo("sharkdp/fd").expect("slug"),
        "sharkdp/fd"
    );
    assert_eq!(
        normalize_github_repo("https://github.com/sharkdp/fd/").expect("url"),
        "sharkdp/fd"
    );
    assert!(normalize_github_repo("-bad/repo").is_err());
    assert!(normalize_github_repo("http://github.com/sharkdp/fd").is_err());
    assert!(normalize_github_repo("sharkdp/../etc").is_err());

    let base = temp_dir("rpmx-gh-sec-test");
    let (paths, archive, _real_sha, _search_json, release_json) = setup_gh_fixture(&base);
    let bad_runner =
        MockRunner::new(vec![ok(&release_json), ok("")]).with_download_fixture("mygh-1.2", archive);
    let bad_provider =
        GithubReleasesProvider::with_paths(paths.clone(), Some("0".repeat(64)), &bad_runner);
    assert!(
        bad_provider
            .apply(&MutatingOp::Install {
                target: "acme/mygh".to_owned()
            })
            .is_err(),
        "SHA256 mismatch must abort github-releases install"
    );
    assert!(!base.join("prefix/bin/mygh").exists());

    let evil_release = r#"{"tag_name":"v1.0.0","assets":[{"name":"mygh-linux-x86_64.tar.gz","browser_download_url":"https://evil.example.net/x.tar.gz"}]}"#;
    let evil_runner = MockRunner::new(vec![ok(evil_release)]);
    let evil_provider = GithubReleasesProvider::with_paths(paths, None, &evil_runner);
    assert!(
        evil_provider
            .plan(&MutatingOp::Install {
                target: "acme/mygh".to_owned()
            })
            .is_err(),
        "non-GitHub asset URL must be rejected"
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_normalizes_repos_installs_verified_tarball_and_removes() {
    let base = temp_dir("rpmx-gh-release-test");
    let (paths, archive, real_sha, search_json, release_json) = setup_gh_fixture(&base);
    let runner = MockRunner::new(vec![
        ok(&search_json),
        ok(&release_json),
        ok(&release_json),
        ok(&release_json),
        ok(""),
    ])
    .with_download_fixture("mygh-1.2", archive);

    let provider = GithubReleasesProvider::with_paths(paths, Some(real_sha), &runner);
    assert_eq!(provider.id(), "github-releases");
    assert!(!provider.requires_elevation_for(&MutatingOp::Install {
        target: "acme/mygh".to_owned()
    }));

    let hits = provider.search("mygh").expect("gh search");
    assert_eq!(hits[0].name, "acme/mygh");
    assert_eq!(hits[0].source, "github-releases");

    let info = provider.info("acme/mygh").expect("gh info");
    assert_eq!(info.version, "v1.2.0");

    let plan = provider
        .plan(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("gh plan");
    assert_eq!(plan.changes.len(), 1);
    assert_ne!(plan.summary, "");

    provider
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("gh apply");
    assert!(base.join("prefix/bin/mygh").is_file());

    let listed = provider.list(ListFilter::Installed).expect("gh list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].source, "github-releases");
    assert_eq!(listed[0].name, "acme/mygh");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "acme/mygh".to_owned(),
            delete_data: false,
        })
        .expect("gh remove");
    assert!(!base.join("prefix/bin/mygh").exists());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn cargo_binstall_reports_no_delete_data_and_rejects_delete_data_remove() {
    let base = temp_dir("rpmx-cargo-no-del");
    let paths = CargoBinstallPaths {
        cargo_home: base.join("cargo-home"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = MockRunner::new(vec![]);
    let provider = CargoBinstallProvider::with_paths(paths, &runner);
    assert!(!provider.supports_delete_data());
    let op = MutatingOp::Remove {
        pkg: "bat".to_owned(),
        delete_data: true,
    };
    assert!(matches!(
        provider.plan(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        provider.apply(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_eq!(runner.calls(), []);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_delete_data_uses_repo_only_and_never_touches_owner_or_generic_dirs() {
    let base = temp_dir("rpmx-gh-xdg-del");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let (paths, archive, real_sha, _search_json, release_json) = setup_gh_fixture(&base);
    let runner = MockRunner::new(vec![ok(&release_json), ok("")])
        .with_download_fixture("mygh-1.2", archive.clone());

    let provider = GithubReleasesProvider::with_paths(paths.clone(), Some(real_sha), &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));
    assert!(provider.supports_delete_data());

    provider
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("gh install");

    fs::create_dir_all(data_home.join("acme")).expect("owner dir");
    fs::create_dir_all(data_home.join("mygh")).expect("repo data");
    fs::create_dir_all(cache_home.join("mygh")).expect("repo cache");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "acme/mygh".to_owned(),
            delete_data: true,
        })
        .expect("gh remove --delete-data");

    assert!(
        data_home.join("acme").is_dir(),
        "must never delete owner directory"
    );
    assert!(!data_home.join("mygh").exists());
    assert!(!cache_home.join("mygh").exists());

    // Generic repo name `acme/app` must never touch `$XDG_DATA_HOME/app`
    let generic_release = release_json.replace("acme/mygh", "acme/app");
    let gen_runner = MockRunner::new(vec![ok(&generic_release), ok("")])
        .with_download_fixture("mygh-1.2", archive);
    let gen_provider = GithubReleasesProvider::with_paths(paths, None, &gen_runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home));
    gen_provider
        .apply(&MutatingOp::Install {
            target: "acme/app".to_owned(),
        })
        .expect("install generic repo");
    fs::create_dir_all(data_home.join("app")).expect("generic app dir");
    gen_provider
        .apply(&MutatingOp::Remove {
            pkg: "acme/app".to_owned(),
            delete_data: true,
        })
        .expect("remove generic repo");
    assert!(
        data_home.join("app").is_dir(),
        "generic `app` XDG directory must never be deleted"
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs() {
    let base = temp_dir("rpmx-gh-nonxdg-pres");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let config_home = base.join("xdg-config");
    let state_home = base.join("xdg-state");
    let fake_home = base.join("home");
    let (paths, archive, real_sha, _search_json, release_json) = setup_gh_fixture(&base);

    let runner =
        MockRunner::new(vec![ok(&release_json), ok("")]).with_download_fixture("mygh-1.2", archive);
    let provider = GithubReleasesProvider::with_paths(paths, Some(real_sha), &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));

    provider
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("gh install");

    fs::create_dir_all(data_home.join("mygh")).expect("repo xdg data");
    fs::create_dir_all(cache_home.join("mygh")).expect("repo xdg cache");
    fs::create_dir_all(config_home.join("mygh")).expect("repo xdg config");
    fs::create_dir_all(state_home.join("mygh")).expect("repo xdg state");
    fs::create_dir_all(fake_home.join(".mygh")).expect("non-xdg dotfolder");
    fs::create_dir_all(fake_home.join(".ssh")).expect("ssh dotfolder");
    fs::write(config_home.join("mygh/settings.toml"), "keep = true\n").expect("cfg file");
    fs::write(state_home.join("mygh/state.log"), "keep\n").expect("state file");
    fs::write(fake_home.join(".mygh/profile.json"), "{}").expect("dotfolder file");
    fs::write(fake_home.join(".ssh/id_ed25519"), "key").expect("ssh file");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "acme/mygh".to_owned(),
            delete_data: true,
        })
        .expect("gh remove --delete-data");

    assert!(!data_home.join("mygh").exists());
    assert!(!cache_home.join("mygh").exists());
    assert!(config_home.join("mygh/settings.toml").is_file());
    assert!(state_home.join("mygh/state.log").is_file());
    assert!(fake_home.join(".mygh/profile.json").is_file());
    assert!(fake_home.join(".ssh/id_ed25519").is_file());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
fn setup_gh_appimage_fixture(base: &Path) -> (GithubReleasePaths, PathBuf, String, String, String) {
    let appimage_payload = base.join("MyGhApp-1.0-x86_64.AppImage");
    fs::write(&appimage_payload, b"\x7fELF\x02\x01\x01gh-appimage").expect("write appimage");
    let sha_out = Command::new("sha256sum")
        .arg(&appimage_payload)
        .output()
        .expect("sha256sum");
    assert!(sha_out.status.success());
    let real_sha = String::from_utf8_lossy(&sha_out.stdout)
        .split_whitespace()
        .next()
        .expect("digest")
        .to_owned();

    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        _ => "x86_64",
    };
    let asset_name = format!("MyGhApp-1.0-{arch_tag}.AppImage");
    let asset_url =
        format!("https://github.com/acme/myghapp/releases/download/v1.0.0/{asset_name}");
    let release_json = format!(
        r#"{{"tag_name":"v1.0.0","body":"AppImage release.","assets":[{{"name":"{asset_name}","browser_download_url":"{asset_url}"}}]}}"#
    );
    let paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        },
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
    };
    (paths, appimage_payload, real_sha, asset_name, release_json)
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_appimage_asset_verifies_sha256_lists_removes_and_rolls_back() {
    let base = temp_dir("rpmx-gh-appimage-test");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let (paths, appimage_payload, real_sha, asset_name, release_json) =
        setup_gh_appimage_fixture(&base);

    // 1. Wrong SHA256 must abort before installing AppImage
    let bad_runner = MockRunner::new(vec![ok(&release_json), ok("")])
        .with_download_fixture("MyGhApp-1.0", appimage_payload.clone());
    let bad_provider =
        GithubReleasesProvider::with_paths(paths.clone(), Some("0".repeat(64)), &bad_runner);
    assert!(
        bad_provider
            .apply(&MutatingOp::Install {
                target: "acme/myghapp".to_owned(),
            })
            .is_err(),
        "SHA256 mismatch must abort github-releases AppImage install"
    );
    assert!(!paths.appimages_dir.exists());

    // 2. Valid SHA256 installs, lists, reports installed in info(), and removes with --delete-data
    let runner = MockRunner::new(vec![ok(&release_json), ok(""), ok(&release_json)])
        .with_download_fixture("MyGhApp-1.0", appimage_payload);
    let provider = GithubReleasesProvider::with_paths(paths.clone(), Some(real_sha), &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));

    provider
        .apply(&MutatingOp::Install {
            target: "acme/myghapp".to_owned(),
        })
        .expect("gh appimage install");

    let expected_bin = paths.appimages_dir.join(&asset_name);
    let stem = asset_name.strip_suffix(".AppImage").expect("appimage ext");
    let expected_desktop = paths
        .applications_dir
        .join(format!("rpmx-appimage-{stem}.desktop"));
    assert!(expected_bin.is_file());
    assert!(expected_desktop.is_file());
    assert_eq!(provider.list(ListFilter::Installed).expect("list").len(), 1);
    assert!(provider.info("acme/myghapp").expect("info").installed);

    fs::create_dir_all(data_home.join("myghapp")).expect("repo data");
    fs::create_dir_all(cache_home.join("myghapp")).expect("repo cache");
    fs::create_dir_all(data_home.join("acme")).expect("owner dir");

    let remove = MutatingOp::Remove {
        pkg: "acme/myghapp".to_owned(),
        delete_data: true,
    };
    let plan = provider.plan(&remove).expect("plan remove gh appimage");
    assert!(plan.summary.contains("user data/cache"));

    let original = fs::read(&expected_bin).expect("read installed appimage");
    fs::write(&expected_bin, "local changes").expect("replace installed appimage");
    assert!(matches!(
        provider.apply(&remove),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(expected_desktop.is_file());
    assert!(data_home.join("myghapp").exists());
    assert!(cache_home.join("myghapp").exists());
    fs::write(&expected_bin, original).expect("restore installed appimage");
    provider.apply(&remove).expect("remove gh appimage");

    assert!(!expected_bin.exists());
    assert!(!expected_desktop.exists());
    assert!(!data_home.join("myghapp").exists());
    assert!(!cache_home.join("myghapp").exists());
    assert!(data_home.join("acme").is_dir());
    assert_eq!(
        provider.list(ListFilter::Installed).expect("empty"),
        Vec::new()
    );

    // 3. Rollback restores the removed AppImage + desktop entry + manifest
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback removed gh appimage");
    assert!(expected_bin.is_file());
    assert!(expected_desktop.is_file());
    assert_eq!(provider.list(ListFilter::Installed).expect("list").len(), 1);

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn appimage_provider_refuses_to_overwrite_or_rollback_over_github_releases_appimage() {
    let base = temp_dir("rpmx-ai-gh-collision");
    let (paths, gh_payload, real_sha, asset_name, release_json) = setup_gh_appimage_fixture(&base);
    let gh_runner =
        MockRunner::new(vec![ok(&release_json)]).with_download_fixture("MyGhApp-1.0", gh_payload);
    let gh = GithubReleasesProvider::with_paths(paths.clone(), Some(real_sha), &gh_runner);
    gh.apply(&MutatingOp::Install {
        target: "acme/myghapp".to_owned(),
    })
    .expect("gh appimage install");

    let dest_bin = paths.appimages_dir.join(&asset_name);
    let stem = asset_name.strip_suffix(".AppImage").expect("appimage ext");
    let desktop_path = paths
        .applications_dir
        .join(format!("rpmx-appimage-{stem}.desktop"));
    let orig_bytes = fs::read(&dest_bin).expect("read gh appimage");
    let orig_desktop = fs::read_to_string(&desktop_path).expect("read gh desktop");

    // Local AppImage with identical filename must be rejected in both plan() and apply()
    let local_dir = base.join("local");
    fs::create_dir_all(&local_dir).expect("mkdir local");
    let local_appimage = local_dir.join(&asset_name);
    fs::write(&local_appimage, b"\x7fELF\x02\x01\x01local-clobber").expect("write local");
    let ai_paths = AppImagePaths {
        appimages_dir: paths.appimages_dir.clone(),
        applications_dir: paths.applications_dir.clone(),
        state: paths.tarball.state.clone(),
    };
    let ai_runner = MockRunner::new(vec![]);
    let ai = AppImageProvider::with_paths(ai_paths.clone(), false, &ai_runner);

    let plan_err = ai
        .plan(&MutatingOp::Install {
            target: local_appimage.to_string_lossy().into_owned(),
        })
        .expect_err("AppImageProvider::plan must refuse overwriting github-releases AppImage");
    assert!(matches!(plan_err, BackendError::Io(_)));

    let apply_err = ai
        .apply(&MutatingOp::Install {
            target: local_appimage.to_string_lossy().into_owned(),
        })
        .expect_err("AppImageProvider::apply must refuse overwriting github-releases AppImage");
    assert!(matches!(apply_err, BackendError::Io(_)));

    assert_eq!(fs::read(&dest_bin).expect("gh bytes intact"), orig_bytes);
    assert_eq!(
        fs::read_to_string(&desktop_path).expect("gh desktop intact"),
        orig_desktop
    );

    // Removing and rolling back github-releases AppImage succeeds cleanly
    gh.apply(&MutatingOp::Remove {
        pkg: "acme/myghapp".to_owned(),
        delete_data: false,
    })
    .expect("gh remove");
    gh.apply(&MutatingOp::Rollback { tx_id: None })
        .expect("gh rollback");
    assert_eq!(fs::read(&dest_bin).expect("restored gh"), orig_bytes);

    // Reverse 1: appimage install -> remove -> github-releases install -> appimage rollback refuses
    gh.apply(&MutatingOp::Remove {
        pkg: "acme/myghapp".to_owned(),
        delete_data: false,
    })
    .expect("gh remove before reverse");
    ai.apply(&MutatingOp::Install {
        target: local_appimage.to_string_lossy().into_owned(),
    })
    .expect("ai install");
    ai.apply(&MutatingOp::Remove {
        pkg: stem.to_owned(),
        delete_data: false,
    })
    .expect("ai remove creates backup");

    let gh_runner_2 = MockRunner::new(vec![ok(&release_json)])
        .with_download_fixture("MyGhApp-1.0", base.join("MyGhApp-1.0-x86_64.AppImage"));
    let gh2 = GithubReleasesProvider::with_paths(paths.clone(), None, &gh_runner_2);
    gh2.apply(&MutatingOp::Install {
        target: "acme/myghapp".to_owned(),
    })
    .expect("gh install after ai remove");

    let ai_rb_plan = ai
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect_err("AppImageProvider::plan(Rollback) must refuse overwriting github-releases");
    assert!(matches!(ai_rb_plan, BackendError::Io(_)));
    let ai_rb_apply = ai
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect_err("AppImageProvider::apply(Rollback) must refuse overwriting github-releases");
    assert!(matches!(ai_rb_apply, BackendError::Io(_)));
    assert_eq!(fs::read(&dest_bin).expect("gh still intact"), orig_bytes);

    // Reverse 2: github-releases remove -> appimage install -> github-releases rollback refuses
    gh2.apply(&MutatingOp::Remove {
        pkg: "acme/myghapp".to_owned(),
        delete_data: false,
    })
    .expect("gh2 remove creates backup");
    ai.apply(&MutatingOp::Install {
        target: local_appimage.to_string_lossy().into_owned(),
    })
    .expect("ai reinstall");
    let gh_rb_err = gh2
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect_err("github-releases rollback must refuse overwriting appimage-owned file");
    assert!(matches!(gh_rb_err, BackendError::Io(_)));
    assert_eq!(
        fs::read(&dest_bin).expect("local appimage intact"),
        b"\x7fELF\x02\x01\x01local-clobber"
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_appimage_upgrade_and_rollback_cleans_stale_binaries_and_desktops() {
    let base = temp_dir("rpmx-gh-ai-upgrade-rb");
    let (paths, payload_v1, sha_v1, asset_v1, release_v1) = setup_gh_appimage_fixture(&base);

    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        _ => "x86_64",
    };
    let asset_v2 = format!("MyGhApp-2.0-{arch_tag}.AppImage");
    let payload_v2 = base.join(&asset_v2);
    fs::write(&payload_v2, b"\x7fELF\x02\x01\x01gh-appimage-v2").expect("write v2");
    let sha_v2_out = Command::new("sha256sum")
        .arg(&payload_v2)
        .output()
        .expect("sha256sum v2");
    assert!(sha_v2_out.status.success());
    let sha_v2 = String::from_utf8_lossy(&sha_v2_out.stdout)
        .split_whitespace()
        .next()
        .expect("digest v2")
        .to_owned();
    let url_v2 = format!("https://github.com/acme/myghapp/releases/download/v2.0.0/{asset_v2}");
    let release_v2 = format!(
        r#"{{"tag_name":"v2.0.0","body":"v2","assets":[{{"name":"{asset_v2}","browser_download_url":"{url_v2}"}}]}}"#
    );

    let r1 =
        MockRunner::new(vec![ok(&release_v1)]).with_download_fixture("MyGhApp-1.0", payload_v1);
    GithubReleasesProvider::with_paths(paths.clone(), Some(sha_v1), &r1)
        .apply(&MutatingOp::Install {
            target: "acme/myghapp".to_owned(),
        })
        .expect("install v1");

    let bin_v1 = paths.appimages_dir.join(&asset_v1);
    let stem_v1 = asset_v1.strip_suffix(".AppImage").expect("ext");
    let desk_v1 = paths
        .applications_dir
        .join(format!("rpmx-appimage-{stem_v1}.desktop"));
    assert!(bin_v1.is_file());
    assert!(desk_v1.is_file());

    // Upgrade v1 -> v2 with new filename
    let r2 =
        MockRunner::new(vec![ok(&release_v2)]).with_download_fixture("MyGhApp-2.0", payload_v2);
    GithubReleasesProvider::with_paths(paths.clone(), Some(sha_v2), &r2)
        .apply(&MutatingOp::Update {
            pkg: Some("acme/myghapp".to_owned()),
        })
        .expect("upgrade to v2");

    let bin_v2 = paths.appimages_dir.join(&asset_v2);
    let stem_v2 = asset_v2.strip_suffix(".AppImage").expect("ext");
    let desk_v2 = paths
        .applications_dir
        .join(format!("rpmx-appimage-{stem_v2}.desktop"));
    assert!(bin_v2.is_file());
    assert!(desk_v2.is_file());
    assert!(
        !bin_v1.exists(),
        "stale v1 AppImage binary must be removed after v2 upgrade"
    );
    assert!(
        !desk_v1.exists(),
        "stale v1 .desktop file must be removed after v2 upgrade"
    );

    // Rollback v2 -> v1 must remove v2 binary + v2 .desktop and restore v1 binary + v1 .desktop
    let r3 = MockRunner::new(vec![]);
    GithubReleasesProvider::with_paths(paths.clone(), None, &r3)
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback v2 -> v1");

    assert!(bin_v1.is_file(), "v1 binary restored");
    assert!(desk_v1.is_file(), "v1 .desktop restored");
    assert!(!bin_v2.exists(), "v2 binary removed on rollback");
    assert!(!desk_v2.exists(), "v2 .desktop must be removed on rollback");
    let desk_v1_body = fs::read_to_string(&desk_v1).expect("read restored v1 desktop");
    assert!(desk_v1_body.contains("v1.0.0"));

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_same_filename_appimage_rollback_refreshes_desktop_origin() {
    let base = temp_dir("rpmx-gh-ai-same-name");
    let (paths, _payload, _sha, _asset, _rel) = setup_gh_appimage_fixture(&base);
    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        _ => "x86_64",
    };
    let same_asset = format!("SameApp-{arch_tag}.AppImage");
    let same_stem = same_asset.strip_suffix(".AppImage").expect("ext");
    let same_desk = paths
        .applications_dir
        .join(format!("rpmx-appimage-{same_stem}.desktop"));
    let same_p1 = base.join("same-v1.AppImage");
    let same_p2 = base.join("same-v2.AppImage");
    fs::write(&same_p1, b"\x7fELF\x02\x01\x01same-v1").expect("same v1");
    fs::write(&same_p2, b"\x7fELF\x02\x01\x01same-v2").expect("same v2");
    let same_rel_1 = format!(
        r#"{{"tag_name":"v1.0.0","assets":[{{"name":"{same_asset}","browser_download_url":"https://github.com/acme/sameapp/releases/download/v1.0.0/{same_asset}"}}]}}"#
    );
    let same_rel_2 = format!(
        r#"{{"tag_name":"v2.0.0","assets":[{{"name":"{same_asset}","browser_download_url":"https://github.com/acme/sameapp/releases/download/v2.0.0/{same_asset}"}}]}}"#
    );

    let sr1 = MockRunner::new(vec![ok(&same_rel_1)]).with_download_fixture("v1.0.0", same_p1);
    GithubReleasesProvider::with_paths(paths.clone(), None, &sr1)
        .apply(&MutatingOp::Install {
            target: "acme/sameapp".to_owned(),
        })
        .expect("same v1 install");
    assert!(
        fs::read_to_string(&same_desk)
            .expect("d1")
            .contains("X-Rpmx-Origin=https://github.com/acme/sameapp/releases/download/v1.0.0/")
    );

    let sr2 = MockRunner::new(vec![ok(&same_rel_2)]).with_download_fixture("v2.0.0", same_p2);
    GithubReleasesProvider::with_paths(paths.clone(), None, &sr2)
        .apply(&MutatingOp::Install {
            target: "acme/sameapp".to_owned(),
        })
        .expect("same v2 install");
    assert!(
        fs::read_to_string(&same_desk)
            .expect("d2")
            .contains("X-Rpmx-Origin=https://github.com/acme/sameapp/releases/download/v2.0.0/")
    );

    let sr3 = MockRunner::new(vec![]);
    GithubReleasesProvider::with_paths(paths, None, &sr3)
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("same rollback");
    let restored_same_desk = fs::read_to_string(&same_desk).expect("d1 restored");
    assert!(
        restored_same_desk
            .contains("X-Rpmx-Origin=https://github.com/acme/sameapp/releases/download/v1.0.0/"),
        "rollback must refresh X-Rpmx-Origin back to v1 URL, got:\n{restored_same_desk}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_tarball_upgrade_and_rollback_cleans_stale_files() {
    let base = temp_dir("rpmx-gh-tar-upgrade-rb");
    let paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        },
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
    };
    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    };

    let st1 = base.join("st1/mygh-1.0");
    fs::create_dir_all(st1.join("bin")).expect("bin1");
    fs::create_dir_all(st1.join("share/doc/mygh")).expect("doc1");
    fs::write(st1.join("bin/mygh"), "#!/bin/sh\necho v1\n").expect("b1");
    #[cfg(unix)]
    fs::set_permissions(st1.join("bin/mygh"), fs::Permissions::from_mode(0o755)).expect("chmod1");
    fs::write(st1.join("share/doc/mygh/v1.txt"), "one").expect("doc1");
    let tar1 = base.join("mygh-1.0.tar.gz");
    let sha1 = build_tar_gz_and_sha(&base.join("st1"), &tar1);

    let st2 = base.join("st2/mygh-2.0");
    fs::create_dir_all(st2.join("bin")).expect("bin2");
    fs::create_dir_all(st2.join("share/doc/mygh")).expect("doc2");
    fs::write(st2.join("bin/mygh"), "#!/bin/sh\necho v2\n").expect("b2");
    #[cfg(unix)]
    fs::set_permissions(st2.join("bin/mygh"), fs::Permissions::from_mode(0o755)).expect("chmod2");
    fs::write(st2.join("share/doc/mygh/v2.txt"), "two").expect("doc2");
    let tar2 = base.join("mygh-2.0.tar.gz");
    let sha2 = build_tar_gz_and_sha(&base.join("st2"), &tar2);

    let rel1 = format!(
        r#"{{"tag_name":"v1.0.0","assets":[{{"name":"mygh-1.0-{arch_tag}.tar.gz","browser_download_url":"https://github.com/acme/mygh/releases/download/v1.0.0/mygh-1.0-{arch_tag}.tar.gz"}}]}}"#
    );
    let rel2 = format!(
        r#"{{"tag_name":"v2.0.0","assets":[{{"name":"mygh-2.0-{arch_tag}.tar.gz","browser_download_url":"https://github.com/acme/mygh/releases/download/v2.0.0/mygh-2.0-{arch_tag}.tar.gz"}}]}}"#
    );

    let r1 = MockRunner::new(vec![ok(&rel1)]).with_download_fixture("v1.0.0", tar1);
    GithubReleasesProvider::with_paths(paths.clone(), Some(sha1), &r1)
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("install v1 tarball");
    assert!(paths.tarball.prefix.join("share/doc/mygh/v1.txt").is_file());

    let r2 = MockRunner::new(vec![ok(&rel2)]).with_download_fixture("v2.0.0", tar2);
    GithubReleasesProvider::with_paths(paths.clone(), Some(sha2), &r2)
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("upgrade v2 tarball");
    assert!(
        !paths.tarball.prefix.join("share/doc/mygh/v1.txt").exists(),
        "stale v1.txt must be removed on github-releases tarball upgrade"
    );
    assert!(paths.tarball.prefix.join("share/doc/mygh/v2.txt").is_file());
    assert_eq!(
        fs::read_to_string(paths.tarball.prefix.join("bin/mygh")).expect("v2 bin"),
        "#!/bin/sh\necho v2\n"
    );

    let r3 = MockRunner::new(vec![]);
    GithubReleasesProvider::with_paths(paths.clone(), None, &r3)
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback v2 -> v1 tarball");
    assert!(
        !paths.tarball.prefix.join("share/doc/mygh/v2.txt").exists(),
        "v2.txt must be removed on rollback"
    );
    assert!(paths.tarball.prefix.join("share/doc/mygh/v1.txt").is_file());
    assert_eq!(
        fs::read_to_string(paths.tarball.prefix.join("bin/mygh")).expect("v1 bin"),
        "#!/bin/sh\necho v1\n"
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_rollback_invalid_tx_id_reports_github_releases_source() {
    let base = temp_dir("rpmx-gh-bad-tx");
    let (paths, _payload, _sha, _asset, _rel) = setup_gh_appimage_fixture(&base);
    let runner = MockRunner::new(vec![]);
    let provider = GithubReleasesProvider::with_paths(paths, None, &runner);
    let err = provider
        .plan(&MutatingOp::Rollback {
            tx_id: Some("bad".to_owned()),
        })
        .expect_err("invalid tx_id must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("invalid github-releases rollback transaction ID"),
        "expected github-releases source in error, got: {msg}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cargo_binstall_and_github_releases_search_always_mark_verified_false() {
    #[cfg(feature = "provider-cargo-binstall")]
    {
        let base = temp_dir("rpmx-binstall-verified");
        let paths = CargoBinstallPaths {
            cargo_home: base.join("cargo"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        };
        let runner = MockRunner::new(vec![ok(
            r#"{"crates":[{"id":"starship","max_stable_version":"1.21.0","description":"Prompt"}]}"#,
        )]);
        let hits = CargoBinstallProvider::with_paths(paths, &runner)
            .search("starship")
            .expect("cargo-binstall search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verified, Some(false));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(feature = "provider-github-releases")]
    {
        let base = temp_dir("rpmx-gh-verified");
        let (paths, _payload, _sha, _asset, _rel) = setup_gh_appimage_fixture(&base);
        let runner = MockRunner::new(vec![ok(
            r#"{"items":[{"full_name":"starship/starship","description":"Prompt"}]}"#,
        )]);
        let hits = GithubReleasesProvider::with_paths(paths, None, &runner)
            .search("starship")
            .expect("github-releases search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verified, Some(false));
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn github_releases_offline_skips_curl_in_search_and_info() {
    let base = temp_dir("rpmx-gh-offline");
    let (paths, archive, real_sha, _search_json, release_json) = setup_gh_fixture(&base);

    // Seed one installed GitHub release first.
    let setup_runner =
        MockRunner::new(vec![ok(&release_json)]).with_download_fixture("mygh-1.2", archive);
    GithubReleasesProvider::with_paths(paths.clone(), Some(real_sha), &setup_runner)
        .apply(&MutatingOp::Install {
            target: "acme/mygh".to_owned(),
        })
        .expect("seed github-releases install");

    let runner = MockRunner::new(vec![]);
    let provider = GithubReleasesProvider::with_paths(paths, None, &runner).with_offline(true);

    let hits = provider.search("mygh").expect("offline gh search match");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "acme/mygh");
    assert!(hits[0].installed);
    assert_eq!(hits[0].source, "github-releases");
    assert_eq!(hits[0].verified, Some(false));

    let empty = provider
        .search("nonexistent")
        .expect("offline gh search miss");
    assert_eq!(empty, Vec::new());

    let local_info = provider
        .info("acme/mygh")
        .expect("offline gh info for installed release");
    assert_eq!(local_info.name, "acme/mygh");
    assert!(local_info.installed);
    assert_eq!(local_info.source, "github-releases");

    let missing = provider.info("acme/nonexistent");
    assert!(matches!(missing, Err(BackendError::NotFound(_))));

    assert!(
        runner.calls().is_empty(),
        "offline GithubReleasesProvider must never invoke curl or external commands: {:?}",
        runner.calls()
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn cargo_binstall_offline_skips_curl_in_search_and_info() {
    let base = temp_dir("rpmx-binstall-offline");
    let cargo_home = base.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo_home");
    fs::write(
        cargo_home.join(".crates2.json"),
        r#"{"installs":{"ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)":{"version_req":null,"bins":["rg"],"features":[]}}}"#,
    )
    .expect("write .crates2.json");

    let paths = CargoBinstallPaths {
        cargo_home,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = MockRunner::new(vec![]);
    let provider = CargoBinstallProvider::with_paths(paths, &runner).with_offline(true);

    let hits = provider.search("rip").expect("offline cargo search match");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "ripgrep");
    assert_eq!(hits[0].version.as_deref(), Some("14.1.0"));
    assert!(hits[0].installed);
    assert_eq!(hits[0].source, "cargo-binstall");
    assert_eq!(hits[0].verified, Some(false));

    let empty = provider
        .search("nonexistent")
        .expect("offline cargo search miss");
    assert_eq!(empty, Vec::new());

    let local_info = provider
        .info("ripgrep")
        .expect("offline cargo info for installed crate");
    assert_eq!(local_info.name, "ripgrep");
    assert_eq!(local_info.version, "14.1.0");
    assert!(local_info.installed);
    assert_eq!(local_info.source, "cargo-binstall");

    let missing = provider.info("nonexistent");
    assert!(matches!(missing, Err(BackendError::NotFound(_))));

    assert!(
        runner.calls().is_empty(),
        "offline CargoBinstallProvider must never invoke curl or external commands: {:?}",
        runner.calls()
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-homebrew")]
/// Builds a `HomebrewPaths` fixture with an installed `bat` receipt inside `base/Cellar`.
fn setup_homebrew_fixture(base: &Path) -> HomebrewPaths {
    let cellar = base.join("Cellar");
    let bat_dir = cellar.join("bat/0.24.0");
    fs::create_dir_all(&bat_dir).expect("mkdir bat cellar");
    fs::write(
        bat_dir.join("INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"homebrew/core"}}"#,
    )
    .expect("write receipt");
    HomebrewPaths {
        brew_bin: Some("brew".to_owned()),
        cellar_dir: Some(cellar),
        formula_cache: None,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    }
}

#[cfg(feature = "provider-homebrew")]
/// Verifies `HomebrewProvider` offline `Cellar` scan, online API/outdated flows, `--delete-data` guard, and two-phase history.
#[test]
fn homebrew_offline_cellar_and_online_two_phase_work() {
    let base = temp_dir("rpmx-homebrew-stretch");
    let paths = setup_homebrew_fixture(&base);
    let offline_runner = MockRunner::new(vec![]);
    let offline = HomebrewProvider::with_paths(paths.clone(), &offline_runner).with_offline(true);
    let inst = offline.list(ListFilter::Installed).expect("offline list");
    assert_eq!(inst.len(), 1);
    assert_eq!(inst[0].name, "bat");
    assert_eq!(inst[0].verified, Some(false));
    assert_eq!(offline_runner.calls(), Vec::new());

    let runner = MockRunner::new(vec![
        ok(r#"[{"name":"jq","versions":{"stable":"1.7.1"},"desc":"JSON processor"}]"#),
        ok(""),
        ok(
            r#"{"formulae":[{"name":"bat","installed_versions":["0.24.0"],"current_version":"0.25.0"}]}"#,
        ),
        ok("Would install jq\n"),
        ok("Installed jq\n"),
    ]);
    let provider = HomebrewProvider::with_paths(paths, &runner);
    assert!(matches!(
        provider.plan(&MutatingOp::Remove {
            pkg: "bat".to_owned(),
            delete_data: true,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_eq!(provider.search("jq").expect("search").len(), 1);
    assert_eq!(
        provider.list(ListFilter::Updates).expect("outdated")[0]
            .version
            .as_deref(),
        Some("0.24.0 -> 0.25.0")
    );
    let op = MutatingOp::Install {
        target: "jq".to_owned(),
    };
    let _ = provider.plan(&op).expect("plan jq");
    let _ = provider.apply(&op).expect("apply jq");
    assert_eq!(provider.history().expect("brew history").len(), 1);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-cargo-binstall")]
fn binstall_test_paths(label: &str) -> (PathBuf, CargoBinstallPaths) {
    let base = temp_dir(&format!("rpmx-binstall-{label}"));
    let cargo_home = base.join("cargo");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo_home");
    let paths = CargoBinstallPaths {
        cargo_home,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    (base, paths)
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn binstall_offline_search_info_list_sources_and_empty_update_plan() {
    let (base, paths) = binstall_test_paths("offline");
    fs::write(
        paths.cargo_home.join(".crates2.json"),
        r#"{"installs":{"bat 0.25.0 (registry+https://github.com/rust-lang/crates.io-index)":{},"malformed":{}}}"#,
    )
    .expect("write .crates2.json");

    let runner = MockRunner::new(vec![]);
    let provider = CargoBinstallProvider::with_paths(paths, &runner).with_offline(true);
    assert_eq!(provider.id(), "cargo-binstall");
    assert!(!provider.requires_elevation_for(&MutatingOp::Upgrade));
    assert_eq!(provider.search("bat").expect("offline search").len(), 1);
    assert_eq!(provider.search("nonexistent").expect("miss"), Vec::new());
    assert_eq!(
        provider.info("bat").expect("offline info").version,
        "0.25.0"
    );
    assert!(matches!(
        provider.info("missing"),
        Err(BackendError::NotFound(_))
    ));
    assert_eq!(
        provider
            .list(ListFilter::Installed)
            .expect("installed")
            .len(),
        1
    );
    assert_eq!(
        provider.list(ListFilter::Updates).expect("updates"),
        Vec::new()
    );
    assert_eq!(provider.sources_list().expect("sources")[0].id, "crates-io");
    let _ = fs::remove_dir_all(&base);

    let (empty_base, empty_paths) = binstall_test_paths("empty");
    let empty_provider = CargoBinstallProvider::with_paths(empty_paths, &runner);
    assert!(matches!(
        empty_provider.plan(&MutatingOp::Update { pkg: None }),
        Err(BackendError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&empty_base);
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn binstall_online_search_and_info_parse_crates_io_metadata() {
    let (base, paths) = binstall_test_paths("ops-query");
    fs::write(
        paths.cargo_home.join(".crates2.json"),
        r#"{"installs":{"fd-find 10.0.0":{}}}"#,
    )
    .expect("write .crates2.json");

    let search_json = r#"{"crates":[{"id":"fd-find","max_version":"10.2.0","description":" fast finder "},{"no_id":1}]}"#;
    let info_json = r#"{"crate":{"id":"ripgrep","max_version":"14.1.0","homepage":"https://example.invalid/rg","description":" grep "},"versions":[{"license":"MIT"}]}"#;
    let runner = MockRunner::new(vec![ok(search_json), ok(info_json)]);
    let provider = CargoBinstallProvider::with_paths(paths, &runner);

    let found = provider.search("fd").expect("online search");
    assert_eq!(found.len(), 1);
    assert!(found[0].installed);
    let details = provider.info("ripgrep").expect("online info");
    assert_eq!(details.version, "14.1.0");
    assert_eq!(details.license.as_deref(), Some("MIT"));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn binstall_online_apply_and_plan_cover_supported_mutations_and_reject_unsupported() {
    let (base, paths) = binstall_test_paths("ops-mutate");
    fs::write(
        paths.cargo_home.join(".crates2.json"),
        r#"{"installs":{"fd-find 10.0.0":{}}}"#,
    )
    .expect("write .crates2.json");
    let runner = MockRunner::new(vec![ok(""), ok(""), ok(""), ok(""), ok("")]);
    let provider = CargoBinstallProvider::with_paths(paths, &runner);

    let plan = provider
        .plan(&MutatingOp::Install {
            target: "ripgrep".into(),
        })
        .expect("plan install");
    assert!(plan.summary.contains("cargo-binstall"));
    for op in [
        MutatingOp::Install {
            target: "ripgrep".into(),
        },
        MutatingOp::Update { pkg: None },
        MutatingOp::Update {
            pkg: Some("fd-find".into()),
        },
        MutatingOp::Remove {
            pkg: "fd-find".into(),
            delete_data: false,
        },
    ] {
        provider.apply(&op).expect("apply supported op");
    }
    assert!(matches!(
        provider.apply(&MutatingOp::Remove {
            pkg: "fd-find".into(),
            delete_data: true,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        provider.apply(&MutatingOp::Upgrade),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_ne!(provider.history().expect("history"), Vec::new());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-cargo-binstall")]
mod cargo_crates2_fallback;
