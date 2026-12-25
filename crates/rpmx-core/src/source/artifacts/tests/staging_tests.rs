use std::cell::RefCell;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::*;
use crate::adapter::{CommandOutput, CommandRequest, SystemRunner};

struct ArchiveRunner {
    archive: PathBuf,
    inputs: RefCell<Vec<PathBuf>>,
}

impl ArchiveRunner {
    fn new(base: &Path) -> Self {
        let archive = base.join("demo.tar");
        fs::create_dir(base.join("bin")).unwrap();
        fs::write(base.join("bin/demo"), "#!/bin/sh\nexit 0\n").unwrap();
        assert!(
            Command::new("tar")
                .arg("-cf")
                .arg(&archive)
                .arg("-C")
                .arg(base)
                .arg("bin")
                .status()
                .unwrap()
                .success()
        );
        Self {
            archive,
            inputs: RefCell::default(),
        }
    }
}

impl CommandRunner for ArchiveRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        if req.program == "curl" {
            let output = req.args.iter().position(|s| s == "-o").unwrap() + 1;
            fs::copy(&self.archive, &req.args[output]).unwrap();
            return Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        let out = SystemRunner::default().run(req)?;
        if req.program == "sha256sum" && !req.args.last().unwrap().ends_with("/bin/demo") {
            self.inputs
                .borrow_mut()
                .push(req.args.last().unwrap().clone().into());
        } else if req.program == "tar" {
            let flag = req
                .args
                .iter()
                .position(|s| s == "-tvf" || s == "-xf")
                .unwrap();
            self.inputs
                .borrow_mut()
                .push(req.args[flag + 1].clone().into());
            if req.args[flag] == "-tvf" {
                // The original file is outside rpmX's control once listing has finished.
                fs::write(&self.archive, b"changed after listing").unwrap();
            }
        }
        Ok(out)
    }
}

fn paths(base: &Path) -> TarballPaths {
    TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("system.db"),
        },
    }
}

#[test]
fn private_directory_is_owner_only_and_never_reused() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    assert_eq!(fs::metadata(&dir.path).unwrap().mode() & 0o777, 0o700);
    let link = dir.path.join("existing");
    symlink(&dir.path, &link).unwrap();
    assert!(ArchiveStage::create(dir.path.clone()).is_err());
    assert!(ArchiveStage::create(link.clone()).is_err());
    assert!(link.is_symlink());
}

#[test]
fn hash_list_and_extract_one_snapshot_despite_source_changes() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    let runner = ArchiveRunner::new(&dir.path);
    let sys = SystemRunner::default();
    let sha = crate::source::compute_sha256(&sys, &runner.archive).unwrap();
    let provider =
        TarballProvider::with_paths(StateScope::User, paths(&dir.path), Some(sha), &runner);
    provider
        .apply(&MutatingOp::Install {
            target: runner.archive.display().to_string(),
        })
        .unwrap();
    assert!(dir.path.join("prefix/bin/demo").is_file());
    let inputs = runner.inputs.borrow();
    assert_eq!(inputs.len(), 3);
    assert!(inputs.iter().all(|input| *input == inputs[0]));
    assert_ne!(inputs[0], runner.archive);
    assert!(!inputs[0].exists());
}

#[test]
fn reject_linked_archive_inputs_in_plan_and_apply() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    let runner = ArchiveRunner::new(&dir.path);
    let sys = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths(&dir.path), None, &sys);
    let symlink_path = dir.path.join("symlink.tar");
    symlink(&runner.archive, &symlink_path).unwrap();
    let hardlink_path = dir.path.join("hardlink.tar");
    fs::hard_link(&runner.archive, &hardlink_path).unwrap();
    for path in [symlink_path, hardlink_path] {
        let op = MutatingOp::Install {
            target: path.display().to_string(),
        };
        assert!(matches!(
            provider.plan(&op),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            provider.apply(&op),
            Err(BackendError::UnsupportedOp(_))
        ));
    }
}

#[test]
fn reject_even_relative_symlinks_in_tar_listings() {
    assert!(
        validate_tar_listing_text("lrwxrwxrwx root/root 0 2026-01-01 00:00 bin/alias -> demo\n")
            .is_err()
    );
}

#[test]
fn reject_links_in_the_extracted_tree_even_when_the_listing_omits_them() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    let file = dir.path.join("demo");
    let link = dir.path.join("alias");
    fs::write(&file, "fixture").unwrap();
    verify_extracted_tree(&dir.path).unwrap();
    symlink("demo", &link).unwrap();
    assert!(verify_extracted_tree(&dir.path).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&file, &link).unwrap();
    assert!(verify_extracted_tree(&dir.path).is_err());
}

#[test]
fn downloaded_package_and_backup_omit_url_secrets() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    let runner = ArchiveRunner::new(&dir.path);
    let provider = TarballProvider::with_paths(StateScope::User, paths(&dir.path), None, &runner)
        .with_accelerator(DownloadAccelerator::Curl, 1);
    let url = "https://user:pw@example.test/demo.tar?key=secret#fragment";
    provider
        .apply(&MutatingOp::Install {
            target: url.to_owned(),
        })
        .unwrap();
    let store = provider.state_store();
    let (mut row, files) = store
        .find_manifest_for_source(StateScope::User, "tarball", "demo")
        .unwrap()
        .unwrap();
    assert_eq!(row.uri.as_deref(), Some("https://example.test/demo.tar"));
    // Legacy manifests may still contain credentials.
    row.uri = Some(url.to_owned());
    provider
        .save_tarball_backup(&store, &row, &files, "remove")
        .unwrap();
    let backup = store
        .find_journal(StateScope::User, "tarball", None)
        .unwrap()
        .unwrap();
    let meta: TarballBackupMeta = serde_json::from_str(&backup.metadata_json.unwrap()).unwrap();
    assert_eq!(meta.uri.as_deref(), Some("https://example.test/demo.tar"));
    assert_eq!(
        derive_tarball_name_version("https://example.test/demo.tar#private")
            .unwrap()
            .0,
        "demo"
    );
}

fn install_demo(dir: &ArchiveStage, scope: StateScope) -> MutatingOp {
    let target = ArchiveRunner::new(&dir.path).archive.display().to_string();
    let install = MutatingOp::Install { target };
    TarballProvider::with_paths(scope, paths(&dir.path), None, &SystemRunner::default())
        .apply(&install)
        .unwrap();
    install
}

fn remove_demo() -> MutatingOp {
    MutatingOp::Remove {
        pkg: "demo".to_owned(),
        delete_data: false,
    }
}

#[test]
fn removal_preserves_existing_backup_and_installation() {
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    install_demo(&dir, StateScope::User);
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths(&dir.path), None, &runner);
    let backup = provider
        .state_store()
        .backup_dir_for(StateScope::User, "tarball", 1);
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("0.blob"), b"previous").unwrap();
    assert!(provider.apply(&remove_demo()).is_err());
    assert_eq!(fs::read(backup.join("0.blob")).unwrap(), b"previous");
    assert!(dir.path.join("prefix/bin/demo").is_file());
    assert!(matches!(
        provider.plan(&MutatingOp::Rollback { tx_id: None }),
        Err(BackendError::NotFound(_))
    ));
}

#[test]
fn corrupt_backup_blocks_removal_and_replacement() {
    struct CorruptBackup;
    impl CommandRunner for CorruptBackup {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            if let Some(blob) = req
                .args
                .iter()
                .find(|arg| Path::new(arg).ends_with("0.blob"))
            {
                fs::write(blob, b"damaged").unwrap();
            }
            SystemRunner::default().run(req)
        }
    }
    let dir = ArchiveStage::new(StateScope::User).unwrap();
    let install = install_demo(&dir, StateScope::User);
    let provider =
        TarballProvider::with_paths(StateScope::User, paths(&dir.path), None, &CorruptBackup);
    for op in [remove_demo(), install] {
        assert!(
            matches!(provider.apply(&op), Err(BackendError::Io(msg)) if msg.contains("SHA256"))
        );
        assert_eq!(
            fs::read(dir.path.join("prefix/bin/demo")).unwrap(),
            b"#!/bin/sh\nexit 0\n"
        );
        assert!(provider.info("demo").unwrap().installed);
        assert!(matches!(
            provider.plan(&MutatingOp::Rollback { tx_id: None }),
            Err(BackendError::NotFound(_))
        ));
    }
}

#[test]
fn backup_directory_modes_respect_user_and_system_scope() {
    for (scope, mode) in [(StateScope::User, 0o700), (StateScope::System, 0o755)] {
        let dir = ArchiveStage::new(StateScope::User).unwrap();
        install_demo(&dir, scope);
        let runner = SystemRunner::default();
        let provider = TarballProvider::with_paths(scope, paths(&dir.path), None, &runner);
        provider.apply(&remove_demo()).unwrap();
        let backup = provider.state_store().backup_dir_for(scope, "tarball", 1);
        assert_eq!(fs::metadata(backup).unwrap().mode() & 0o777, mode);
        provider
            .plan(&MutatingOp::Rollback { tx_id: None })
            .unwrap();
    }
}
