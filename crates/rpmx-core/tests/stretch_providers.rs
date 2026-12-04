#![cfg(any(
    feature = "provider-cargo-binstall",
    feature = "provider-github-releases"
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

#[cfg(feature = "provider-cargo-binstall")]
use rpmx_core::source::{CargoBinstallPaths, CargoBinstallProvider};
#[cfg(feature = "provider-github-releases")]
use rpmx_core::source::{
    GithubReleasePaths, GithubReleasesProvider, TarballPaths, normalize_github_repo,
};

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
