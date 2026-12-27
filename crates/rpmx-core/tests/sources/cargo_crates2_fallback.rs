use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rpmx_core::adapter::{BackendError, CommandOutput, CommandRequest, CommandRunner, MutatingOp};
use rpmx_core::source::{CargoBinstallPaths, CargoBinstallProvider, SourceProvider};
use rpmx_core::state::StatePaths;

static CRATES2_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct ResultRunner(RefCell<VecDeque<Result<CommandOutput, BackendError>>>);

impl ResultRunner {
    fn new(responses: Vec<Result<CommandOutput, BackendError>>) -> Self {
        Self(RefCell::new(VecDeque::from(responses)))
    }
}

impl CommandRunner for ResultRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.0
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(BackendError::Io("unexpected command".to_owned())))
    }
}

fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn cargo_tmp(prefix: &str) -> (PathBuf, CargoBinstallPaths) {
    let seq = CRATES2_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .join("target/rpmx-test-tmp")
        .join(format!("{prefix}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let cargo_home = base.join("cargo-home");
    fs::create_dir_all(cargo_home.join("bin")).expect("mkdir cargo bin");
    let paths = CargoBinstallPaths {
        cargo_home,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    (base, paths)
}

#[test]
fn cargo_binstall_plan_includes_bins_and_fallback_handles_missing_cargo_safely() {
    let (base, paths) = cargo_tmp("rpmx-crates2-fallback");
    let bin_dir = paths.cargo_home.join("bin");
    for name in ["tool-a", "tool-b", "shared-cli", "other-only"] {
        fs::write(bin_dir.join(name), b"bin").expect("write bin");
    }
    let crates2 = r#"{
  "installs": {
    "my-crate 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)": {
      "version_req": null,
      "bins": ["tool-a", "tool-b", "shared-cli"]
    },
    "other-crate 0.2.0 (registry+https://github.com/rust-lang/crates.io-index)": {
      "version_req": null,
      "bins": ["shared-cli", "other-only"]
    }
  }
}"#;
    fs::write(paths.cargo_home.join(".crates2.json"), crates2).expect("write .crates2.json");
    fs::write(
        paths.cargo_home.join(".crates.toml"),
        "[v1]\n\"my-crate 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"tool-a\", \"tool-b\"]\n\"other-crate 0.2.0 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"shared-cli\", \"other-only\"]\n",
    )
    .expect("write .crates.toml");

    // plan(Remove) enriches changes & summary with $CARGO_HOME/bin/<bin> while preserving changes[0].
    let noop_runner = ResultRunner::new(vec![]);
    let provider = CargoBinstallProvider::with_paths(paths.clone(), &noop_runner);
    let plan = provider
        .plan(&MutatingOp::Remove {
            pkg: "my-crate".to_owned(),
            delete_data: false,
        })
        .expect("plan remove");
    assert_eq!(plan.changes[0].name, "my-crate");
    assert!(plan.changes.iter().any(|c| c.name.ends_with("/bin/tool-a")));
    assert!(plan.summary.contains("/bin/tool-a"));

    // When `cargo` IS available (`cargo uninstall` succeeds), fallback never touches .crates2.json directly.
    let happy_runner = ResultRunner::new(vec![Ok(ok(""))]);
    let happy_provider = CargoBinstallProvider::with_paths(paths.clone(), &happy_runner);
    happy_provider
        .apply(&MutatingOp::Remove {
            pkg: "my-crate".to_owned(),
            delete_data: false,
        })
        .expect("happy cargo uninstall");
    assert!(bin_dir.join("tool-a").exists());

    // When `cargo` binary is absent (NotFound), fallback unlinks exclusive bins, keeps shared bin,
    // atomically removes only `my-crate` from `.crates2.json`, and prunes `.crates.toml` `[v1]`.
    let missing_cargo_runner = ResultRunner::new(vec![Err(BackendError::NotFound(
        "cargo missing".to_owned(),
    ))]);
    let fallback_provider = CargoBinstallProvider::with_paths(paths.clone(), &missing_cargo_runner);
    let outcome = fallback_provider
        .apply(&MutatingOp::Remove {
            pkg: "my-crate".to_owned(),
            delete_data: false,
        })
        .expect("fallback remove");
    assert!(outcome.summary.contains("tool-a"));
    assert!(!bin_dir.join("tool-a").exists());
    assert!(!bin_dir.join("tool-b").exists());
    assert!(
        bin_dir.join("shared-cli").exists(),
        "shared bin must remain"
    );
    assert!(bin_dir.join("other-only").exists());

    let updated_json =
        fs::read_to_string(paths.cargo_home.join(".crates2.json")).expect("read .crates2.json");
    assert!(!updated_json.contains("my-crate 1.0.0"));
    assert!(updated_json.contains("other-crate 0.2.0"));

    let updated_toml =
        fs::read_to_string(paths.cargo_home.join(".crates.toml")).expect("read .crates.toml");
    assert!(!updated_toml.contains("my-crate 1.0.0"));
    assert!(updated_toml.contains("other-crate 0.2.0"));

    // Non-NotFound cargo failures propagate cleanly instead of falling back.
    let err_runner = ResultRunner::new(vec![Err(BackendError::CommandFailed {
        program: "cargo".to_owned(),
        exit_code: 101,
        stderr: "boom".to_owned(),
    })]);
    let err_provider = CargoBinstallProvider::with_paths(paths, &err_runner);
    assert!(matches!(
        err_provider.apply(&MutatingOp::Remove {
            pkg: "other-crate".to_owned(),
            delete_data: false,
        }),
        Err(BackendError::CommandFailed { .. })
    ));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cargo_binstall_fallback_rejects_missing_bins_path_escape_and_symlinks() {
    let (base, paths) = cargo_tmp("rpmx-crates2-guards");
    let bin_dir = paths.cargo_home.join("bin");

    // 1. Crate missing from .crates2.json returns NotFound.
    fs::write(paths.cargo_home.join(".crates2.json"), r#"{"installs":{}}"#)
        .expect("write empty .crates2.json");
    let runner_nf = ResultRunner::new(vec![Err(BackendError::NotFound("cargo".to_owned()))]);
    let p_nf = CargoBinstallProvider::with_paths(paths.clone(), &runner_nf);
    assert!(matches!(
        p_nf.apply(&MutatingOp::Remove {
            pkg: "absent".to_owned(),
            delete_data: false,
        }),
        Err(BackendError::NotFound(_))
    ));

    // 2. Crate without `bins` or with traversal bin entry is rejected.
    fs::write(
        paths.cargo_home.join(".crates2.json"),
        r#"{"installs":{"nobins 1.0.0":{},"badbin 1.0.0":{"bins":["../outside"]}}}"#,
    )
    .expect("write invalid entries");
    for pkg in ["nobins", "badbin"] {
        let runner = ResultRunner::new(vec![Err(BackendError::NotFound("cargo".to_owned()))]);
        let provider = CargoBinstallProvider::with_paths(paths.clone(), &runner);
        assert!(matches!(
            provider.apply(&MutatingOp::Remove {
                pkg: pkg.to_owned(),
                delete_data: false,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
    }

    // 3. Symlinked binary in bin/ or symlinked .crates2.json is rejected.
    #[cfg(unix)]
    {
        let real = base.join("outside.bin");
        fs::write(&real, b"keep").expect("write outside");
        symlink(&real, bin_dir.join("symbin")).expect("symlink bin");
        fs::write(
            paths.cargo_home.join(".crates2.json"),
            r#"{"installs":{"symcrate 1.0.0":{"bins":["symbin"]}}}"#,
        )
        .expect("write symcrate");
        let runner = ResultRunner::new(vec![Err(BackendError::NotFound("cargo".to_owned()))]);
        let provider = CargoBinstallProvider::with_paths(paths.clone(), &runner);
        assert!(matches!(
            provider.apply(&MutatingOp::Remove {
                pkg: "symcrate".to_owned(),
                delete_data: false,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(real.exists());

        let (base2, paths2) = cargo_tmp("rpmx-crates2-symlink-meta");
        let real_json = base2.join("real.json");
        fs::write(
            &real_json,
            r#"{"installs":{"demo 1.0.0":{"bins":["demo"]}}}"#,
        )
        .expect("write");
        symlink(&real_json, paths2.cargo_home.join(".crates2.json")).expect("symlink json");
        let runner2 = ResultRunner::new(vec![Err(BackendError::NotFound("cargo".to_owned()))]);
        let provider2 = CargoBinstallProvider::with_paths(paths2, &runner2);
        assert!(matches!(
            provider2.apply(&MutatingOp::Remove {
                pkg: "demo".to_owned(),
                delete_data: false,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        let _ = fs::remove_dir_all(&base2);
    }

    let _ = fs::remove_dir_all(&base);
}
