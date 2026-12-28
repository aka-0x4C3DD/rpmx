//! Freedesktop Trash specification helper (`$XDG_DATA_HOME/Trash`) for safe user-scoped deletions.

use std::fmt::{Display, Write as _};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::adapter::BackendError;
use crate::events::{format_unix_secs_rfc3339, unix_now_secs};
use crate::source::{
    ensure_unprivileged_for_data_cleanup, resolve_user_xdg_dirs, resolve_verified_xdg_base_canon,
    validate_xdg_base_root,
};

static TRASH_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

fn trash_io(ctx: &str, path: &Path, err: impl Display) -> BackendError {
    BackendError::Io(format!("{ctx} `{}`: {err}", path.display()))
}

fn remove_all_best_effort(paths: &[&Path]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

/// Moves `path` to the Freedesktop Trash (`$XDG_DATA_HOME/Trash`) when possible.
///
/// Uses `data_home_override` when supplied, otherwise resolves `$XDG_DATA_HOME` or `$HOME/.local/share`
/// without any `/tmp` fallback. Returns `Ok(None)` when `path` does not exist or no safe user XDG
/// data home is available. On cross-device `EXDEV` rename errors for regular files, falls back to
/// staging inside `Trash/files`, `sync_all`, atomic rename, and source unlink without leaving
/// orphaned `.trashinfo` files on failure.
///
/// # Errors
/// Returns [`BackendError`] when running as root/`pkexec`, when `path` or Trash directories are
/// unsafe/symlinked, or when filesystem operations fail.
pub fn move_to_xdg_trash(
    path: &Path,
    data_home_override: Option<&Path>,
) -> Result<Option<PathBuf>, BackendError> {
    move_to_xdg_trash_with_rename(path, data_home_override, |src, dst| fs::rename(src, dst))
}

fn move_to_xdg_trash_with_rename<F>(
    path: &Path,
    data_home_override: Option<&Path>,
    rename_fn: F,
) -> Result<Option<PathBuf>, BackendError>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let Some((path_meta, files_dir, info_dir)) = prepare_trash_dirs(path, data_home_override)?
    else {
        return Ok(None);
    };
    let (trash_file, trash_info) = reserve_trash_slot(path, &files_dir, &info_dir)?;
    match rename_fn(path, &trash_file) {
        Ok(()) => Ok(Some(trash_file)),
        Err(err) if err.kind() == ErrorKind::CrossesDevices => {
            cross_device_trash_move(path, &path_meta, &files_dir, &trash_file, &trash_info)
        }
        Err(err) => {
            remove_all_best_effort(&[&trash_info]);
            Err(trash_io("failed moving to Trash", path, err))
        }
    }
}

fn resolve_trash_data_home(override_dir: Option<&Path>) -> Result<Option<PathBuf>, BackendError> {
    let dir = override_dir
        .map(Path::to_path_buf)
        .or_else(|| resolve_user_xdg_dirs().data_home);
    if let Some(ref d) = dir {
        validate_xdg_base_root(d, None)?;
    }
    Ok(dir)
}

fn prepare_trash_dirs(
    path: &Path,
    data_home_override: Option<&Path>,
) -> Result<Option<(fs::Metadata, PathBuf, PathBuf)>, BackendError> {
    ensure_unprivileged_for_data_cleanup()?;
    let data_home_opt = resolve_trash_data_home(data_home_override)?;
    let Some(path_meta) = inspect_trash_source(path)? else {
        return Ok(None);
    };
    let Some(data_home) = data_home_opt else {
        return Ok(None);
    };
    let (files_dir, info_dir) = ensure_safe_trash_dirs(&data_home)?;
    Ok(Some((path_meta, files_dir, info_dir)))
}

fn ensure_safe_trash_source_syntax(path: &Path) -> Result<(), BackendError> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing unsafe path `{}`",
            path.display()
        )));
    }
    Ok(())
}

fn inspect_trash_source(path: &Path) -> Result<Option<fs::Metadata>, BackendError> {
    ensure_safe_trash_source_syntax(path)?;
    let meta = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(trash_io("failed inspecting Trash source", path, err)),
        Ok(m) => m,
    };
    // `symlink_metadata` uses `lstat`, so `is_file()` and `is_dir()` are false for symlinks.
    if !meta.is_file() && !meta.is_dir() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlink or non-regular `{}`",
            path.display()
        )));
    }
    Ok(Some(meta))
}

fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), BackendError> {
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.is_dir() => Err(BackendError::UnsupportedOp(format!(
            "refusing symlinked/non-dir {label} `{}`",
            dir.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut b = DirBuilder::new();
            #[cfg(unix)]
            b.mode(0o700);
            b.create(dir)
                .map_err(|err| trash_io(&format!("failed creating {label}"), dir, err))
        }
        Err(e) => Err(trash_io(&format!("failed inspecting {label}"), dir, e)),
    }
}

fn ensure_trash_subdir(subdir: &Path, canon_trash: &Path, label: &str) -> Result<(), BackendError> {
    ensure_private_dir(subdir, label)?;
    let canon_sub = fs::canonicalize(subdir)
        .map_err(|e| trash_io(&format!("failed canonicalizing {label}"), subdir, e))?;
    if canon_sub.parent() != Some(canon_trash) {
        return Err(BackendError::UnsupportedOp(format!(
            "{label} `{}` escapes Trash root",
            canon_sub.display()
        )));
    }
    Ok(())
}

fn ensure_verified_trash_root(data_home: &Path) -> Result<(PathBuf, PathBuf), BackendError> {
    if resolve_verified_xdg_base_canon(data_home)?.is_none() {
        fs::create_dir_all(data_home)
            .map_err(|e| trash_io("failed creating XDG data dir", data_home, e))?;
        let _ = resolve_verified_xdg_base_canon(data_home)?;
    }
    let trash_root = data_home.join("Trash");
    ensure_private_dir(&trash_root, "Trash root")?;
    let canon_trash = fs::canonicalize(&trash_root)
        .map_err(|e| trash_io("failed canonicalizing", &trash_root, e))?;
    validate_xdg_base_root(&trash_root, Some(&canon_trash))?;
    Ok((trash_root, canon_trash))
}

fn ensure_safe_trash_dirs(data_home: &Path) -> Result<(PathBuf, PathBuf), BackendError> {
    let (trash_root, canon_trash) = ensure_verified_trash_root(data_home)?;
    let (files_dir, info_dir) = (trash_root.join("files"), trash_root.join("info"));
    ensure_trash_subdir(&files_dir, &canon_trash, "Trash files")?;
    ensure_trash_subdir(&info_dir, &canon_trash, "Trash info")?;
    Ok((files_dir, info_dir))
}

fn create_new_private_file(path: &Path) -> io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

fn format_trash_candidate(name: &str, attempt: usize) -> String {
    let p = Path::new(name);
    let raw_stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let (stem, ext) = match p
        .extension()
        .and_then(|s| s.to_str())
        .filter(|e| !e.is_empty())
    {
        Some(e) => (raw_stem, Some(e)),
        None => (name, None),
    };
    match (attempt, ext) {
        (0, Some(e)) => format!("{stem}.{e}"),
        (0, None) => stem.to_owned(),
        (n, Some(e)) => format!("{stem}.{}.{e}", n + 1),
        (n, None) => format!("{stem}.{}", n + 1),
    }
}

fn percent_encode_trash_path(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let owned = path.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let bytes = owned.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn is_trash_slot_free(trash_file: &Path) -> Result<bool, BackendError> {
    match fs::symlink_metadata(trash_file) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(trash_io("failed checking Trash slot", trash_file, e)),
    }
}

fn try_reserve_info_file(info_path: &Path, body: &[u8]) -> Result<bool, BackendError> {
    let mut file = match create_new_private_file(info_path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(trash_io("failed creating", info_path, err)),
    };
    if let Err(err) = file.write_all(body).and_then(|()| file.sync_all()) {
        drop(file);
        remove_all_best_effort(&[info_path]);
        return Err(trash_io("failed writing", info_path, err));
    }
    Ok(true)
}

fn reserve_trash_slot(
    path: &Path,
    files_dir: &Path,
    info_dir: &Path,
) -> Result<(PathBuf, PathBuf), BackendError> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            BackendError::UnsupportedOp(format!("invalid filename `{}` for Trash", path.display()))
        })?;
    let del_date = format_unix_secs_rfc3339(unix_now_secs())
        .trim_end_matches('Z')
        .to_owned();
    let body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={del_date}\n",
        percent_encode_trash_path(path)
    );
    for attempt in 0..10_000_usize {
        let cand = format_trash_candidate(file_name, attempt);
        let (trash_file, trash_info) = (
            files_dir.join(&cand),
            info_dir.join(format!("{cand}.trashinfo")),
        );
        if is_trash_slot_free(&trash_file)? && try_reserve_info_file(&trash_info, body.as_bytes())?
        {
            return Ok((trash_file, trash_info));
        }
    }
    Err(BackendError::Io(
        "exhausted Trash collision attempts".to_owned(),
    ))
}

fn write_stage_copy(
    src: &Path,
    src_meta: &fs::Metadata,
    stage: &Path,
    mut out: fs::File,
) -> Result<(), BackendError> {
    let res = fs::File::open(src)
        .and_then(|mut r| io::copy(&mut r, &mut out).map(|_| ()))
        .and_then(|()| fs::set_permissions(stage, src_meta.permissions()))
        .and_then(|()| out.sync_all());
    drop(out);
    if let Err(err) = res {
        remove_all_best_effort(&[stage]);
        return Err(trash_io("failed staging cross-device Trash copy", src, err));
    }
    Ok(())
}

fn copy_stage_to_trash(
    src: &Path,
    src_meta: &fs::Metadata,
    files_dir: &Path,
) -> Result<PathBuf, BackendError> {
    for _ in 0..128 {
        let seq = TRASH_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage = files_dir.join(format!(".rpmx-trash-tmp.{}.{seq}", std::process::id()));
        match create_new_private_file(&stage) {
            Ok(out) => {
                write_stage_copy(src, src_meta, &stage, out)?;
                return Ok(stage);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(trash_io("failed creating Trash stage", &stage, e)),
        }
    }
    Err(BackendError::Io(
        "exhausted Trash staging filenames".to_owned(),
    ))
}

fn cross_device_trash_move(
    src_path: &Path,
    src_meta: &fs::Metadata,
    files_dir: &Path,
    trash_file: &Path,
    trash_info: &Path,
) -> Result<Option<PathBuf>, BackendError> {
    if !src_meta.is_file() {
        remove_all_best_effort(&[trash_info]);
        return Ok(None);
    }
    let stage = copy_stage_to_trash(src_path, src_meta, files_dir)
        .inspect_err(|_| remove_all_best_effort(&[trash_info]))?;
    if let Err(err) = fs::rename(&stage, trash_file) {
        remove_all_best_effort(&[&stage, trash_info]);
        return Err(trash_io(
            "failed placing staged Trash file",
            trash_file,
            err,
        ));
    }
    if let Err(err) = fs::remove_file(src_path) {
        remove_all_best_effort(&[trash_file, trash_info]);
        return Err(trash_io(
            "failed unlinking source after Trash copy",
            src_path,
            err,
        ));
    }
    Ok(Some(trash_file.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trash_test_root(tag: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .join("target/rpmx-test-tmp")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mkdir");
        fs::canonicalize(&root).expect("canon")
    }

    #[test]
    fn exdev_fallback_stages_and_cleans_up_source() {
        let root = trash_test_root("rpmx-trash-exdev");
        let (data_home, src) = (root.join("data"), root.join("Tool #1.AppImage"));
        fs::write(&src, b"payload-bytes").expect("write");
        let moved = move_to_xdg_trash_with_rename(&src, Some(&data_home), |_, _| {
            Err(io::Error::new(ErrorKind::CrossesDevices, "EXDEV"))
        })
        .expect("exdev")
        .expect("moved");
        assert!(!src.exists() && fs::read(&moved).expect("read") == b"payload-bytes");
        let info = fs::read_to_string(data_home.join("Trash/info/Tool #1.AppImage.trashinfo"))
            .expect("info");
        assert!(
            info.contains("Tool%20%231.AppImage")
                && info.contains("DeletionDate=")
                && !info.ends_with("Z\n")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_covers_extensionless_collisions() {
        let root = trash_test_root("rpmx-trash-extless");
        let (data_home, src_dir) = (root.join("fresh-data"), root.join("src"));
        fs::create_dir_all(&src_dir).expect("mkdir src");
        for payload in [b"one".as_slice(), b"two".as_slice()] {
            let p = src_dir.join("ToolBin");
            fs::write(&p, payload).expect("write");
            move_to_xdg_trash(&p, Some(&data_home)).expect("trash extensionless");
        }
        assert!(data_home.join("Trash/files/ToolBin").is_file());
        assert!(data_home.join("Trash/files/ToolBin.2").is_file());
        fs::write(data_home.join("Trash/info/ToolBin.3.trashinfo"), b"orphan")
            .expect("orphan info");
        let bin3 = src_dir.join("ToolBin");
        fs::write(&bin3, b"four").expect("write 4");
        let moved4 = move_to_xdg_trash(&bin3, Some(&data_home))
            .expect("trash 4")
            .expect("some 4");
        assert_eq!(
            moved4.file_name().and_then(|s| s.to_str()),
            Some("ToolBin.4")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_covers_non_exdev_and_dir_exdev_errors() {
        let root = trash_test_root("rpmx-trash-errors");
        let (data_home, src_dir) = (root.join("fresh-data"), root.join("src"));
        fs::create_dir_all(&src_dir).expect("mkdir src");

        let perm = src_dir.join("perm.bin");
        fs::write(&perm, b"perm").expect("write perm");
        let err = move_to_xdg_trash_with_rename(&perm, Some(&data_home), |_, _| {
            Err(io::Error::new(ErrorKind::PermissionDenied, "denied"))
        });
        assert!(matches!(err, Err(BackendError::Io(_))));
        assert!(!data_home.join("Trash/info/perm.bin.trashinfo").exists());

        let dir_src = src_dir.join("folder");
        fs::create_dir_all(&dir_src).expect("mkdir folder");
        let dir_res = move_to_xdg_trash_with_rename(&dir_src, Some(&data_home), |_, _| {
            Err(io::Error::new(ErrorKind::CrossesDevices, "EXDEV"))
        })
        .expect("dir exdev");
        assert_eq!(dir_res, None);
        assert!(!data_home.join("Trash/info/folder.trashinfo").exists());

        let gone = src_dir.join("vanish.bin");
        fs::write(&gone, b"bye").expect("write vanish");
        let gone_clone = gone.clone();
        let gone_err = move_to_xdg_trash_with_rename(&gone, Some(&data_home), move |_, _| {
            let _ = fs::remove_file(&gone_clone);
            Err(io::Error::new(ErrorKind::CrossesDevices, "EXDEV"))
        });
        assert!(matches!(gone_err, Err(BackendError::Io(_))));
        assert!(!data_home.join("Trash/info/vanish.bin.trashinfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_internal_io_and_stage_collision_guards() {
        let root = trash_test_root("rpmx-trash-io");
        let reg = root.join("notdir");
        let files_dir = root.join("files");
        fs::write(&reg, b"x").expect("write reg");
        fs::create_dir_all(&files_dir).expect("mkdir files");
        let meta = fs::symlink_metadata(&reg).expect("meta");
        assert!(inspect_trash_source(&reg.join("c")).is_err());
        assert!(
            ensure_private_dir(&reg.join("c"), "l")
                .unwrap_err()
                .to_string()
                .contains("failed inspecting")
        );
        assert!(is_trash_slot_free(&reg.join("c")).is_err());
        assert!(try_reserve_info_file(&reg.join("c.trashinfo"), b"x").is_err());
        assert!(
            copy_stage_to_trash(&reg, &meta, &reg)
                .unwrap_err()
                .to_string()
                .contains("failed creating Trash stage")
        );

        let next = TRASH_STAGE_SEQ.load(Ordering::Relaxed);
        fs::write(
            files_dir.join(format!(".rpmx-trash-tmp.{}.{next}", std::process::id())),
            b"busy",
        )
        .expect("occupy slot");
        let staged = copy_stage_to_trash(&reg, &meta, &files_dir).expect("stage advances");
        assert!(staged.is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
