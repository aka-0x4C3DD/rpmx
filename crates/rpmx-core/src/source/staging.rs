//! Private staging for downloaded applications and local archives.

use std::env;
use std::fs;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::adapter::BackendError;
use crate::state::StateScope;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Only the creator owns this directory. Never reuse or clean up a colliding path.
pub(super) struct ArchiveStage {
    pub(super) path: PathBuf,
}

impl ArchiveStage {
    pub(super) const PAYLOAD: &'static str = "payload";

    pub(super) fn new(scope: StateScope) -> Result<Self, BackendError> {
        let base = if scope == StateScope::System {
            PathBuf::from("/tmp")
        } else {
            env::temp_dir()
        };
        if !base.is_absolute() || base.to_str().is_none() {
            return Err(BackendError::UnsupportedOp(
                "archive staging requires an absolute UTF-8 temporary directory".to_owned(),
            ));
        }
        for _ in 0..64 {
            let id = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("rpmx-stage-{}-{id}", std::process::id()));
            match Self::create(path) {
                Ok(stage) => return Ok(stage),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(BackendError::Io(format!(
                        "failed creating archive stage: {e}"
                    )));
                }
            }
        }
        Err(BackendError::Io(
            "unable to reserve a private archive directory".to_owned(),
        ))
    }

    pub(super) fn create(path: PathBuf) -> std::io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&path)?;
        Ok(Self { path })
    }

    pub(super) fn payload(&self) -> PathBuf {
        self.path.join(Self::PAYLOAD)
    }

    pub(super) fn copy_local(&self, source: &Path) -> Result<(), BackendError> {
        let initial = regular_archive_metadata(source)?;
        let stage_error = |e| BackendError::Io(format!("failed staging {}: {e}", source.display()));
        let input = fs::File::open(source).map_err(stage_error)?;
        #[cfg(unix)]
        {
            let opened = input.metadata().map_err(stage_error)?;
            if (initial.dev(), initial.ino()) != (opened.dev(), opened.ino()) || opened.nlink() != 1
            {
                return Err(BackendError::UnsupportedOp(
                    "local archive changed while opening".to_owned(),
                ));
            }
        }
        let mut output = fs::File::create_new(self.payload()).map_err(stage_error)?;
        let size =
            std::io::copy(&mut input.take(initial.len()), &mut output).map_err(stage_error)?;
        if size != initial.len() {
            return Err(BackendError::Io(
                "local archive changed while copying".to_owned(),
            ));
        }
        Ok(())
    }
}

pub(super) fn regular_archive_metadata(path: &Path) -> Result<fs::Metadata, BackendError> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotFound(format!("source file not found: {}", path.display()))
        } else {
            BackendError::Io(format!("failed inspecting {}: {e}", path.display()))
        }
    })?;
    if !meta.is_file() {
        return Err(BackendError::UnsupportedOp(
            "archive must be a regular file, not a symlink or special file".to_owned(),
        ));
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Err(BackendError::UnsupportedOp(
            "refusing a hardlinked archive".to_owned(),
        ));
    }
    Ok(meta)
}

impl Drop for ArchiveStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
