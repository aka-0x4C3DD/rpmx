//! Read-only external `AppImage` discovery, `.desktop` launcher verification, and explicit adoption.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::adapter::{ActionOutcome, BackendError};
use crate::events::{PlannedChange, unix_now_secs};
use crate::source::appimage::{
    AppImageProvider, HomeExternalScan, derive_app_id, has_appimage_ext, validate_appimage_payload,
};
use crate::source::appimage_desktop::{
    collect_matching_desktop_launchers, scan_applications_for_external,
};
use crate::source::{
    canonical_non_symlink_dir, compute_sha256, ensure_unprivileged_for_data_cleanup,
    is_clean_absolute_dir_var, normalize_user_local_target, regular_file_exists,
    safe_single_component, verify_path_strictly_inside_roots,
};
use crate::state::{InstalledFileEntry, InstalledTarball, StateScope};

/// Discovered external user `AppImage` binary and its associated `.desktop` launchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAppImage {
    /// Derived application identifier (`<stem>`).
    pub id: String,
    /// Path to the existing regular non-symlink `.AppImage` binary.
    pub binary_path: PathBuf,
    /// Verified `.desktop` launchers in the user applications directory pointing to `binary_path`.
    pub desktop_paths: Vec<PathBuf>,
}

pub(super) type RootPair = (Option<PathBuf>, PathBuf);

pub(super) struct ExternalExclusions {
    managed_dir: PathBuf,
    canon_managed_dir: Option<PathBuf>,
    owned_paths: HashSet<PathBuf>,
}

impl AppImageProvider<'_> {
    /// Discovers existing external regular `.AppImage` binaries inside `$HOME` or configured external dirs.
    ///
    /// Strictly read-only: never moves, modifies, executes, chmods, or deletes discovered files.
    /// Excludes files inside `appimages_dir`, `github-releases` manifests, and already-adopted
    /// `appimage` manifests.
    ///
    /// # Errors
    /// Returns [`BackendError`] when running as root/`pkexec` or when state DB inspection fails.
    pub fn discover_external_appimages(&self) -> Result<Vec<ExternalAppImage>, BackendError> {
        ensure_unprivileged_for_data_cleanup()?;
        let roots = self.discovery_allowed_roots();
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let exclusions = self.build_external_exclusions()?;
        let mut by_canon = BTreeMap::new();
        for dir in self.external_scan_dirs() {
            scan_external_dir(&dir, &roots, &exclusions, &mut by_canon);
        }
        if self.external_dirs.is_some()
            || self.home_external_scan == HomeExternalScan::DefaultHomeDirs
        {
            scan_applications_for_external(
                &self.paths.applications_dir,
                &roots,
                &exclusions,
                &mut by_canon,
            );
        }
        Ok(sort_external_results(by_canon))
    }

    /// Adopts an external `.AppImage` binary into user `state.db` without moving or modifying it.
    ///
    /// Validates `target` is an existing regular non-symlink `.AppImage` strictly inside `$HOME`
    /// (or configured `external_dirs`), verifies its ELF/shebang header, computes SHA-256 read-only,
    /// discovers verified `.desktop` launchers in `applications_dir`, and records all verified paths
    /// under `source = "appimage"` when `dry_run == false`.
    ///
    /// # Errors
    /// Returns [`BackendError`] when running privileged, when `target` is missing/unsafe/unreadable,
    /// or when the target/ID collides with an existing managed or adopted package.
    pub fn adopt_external_appimage(
        &self,
        target: &Path,
        name_override: Option<&str>,
        dry_run: bool,
    ) -> Result<ActionOutcome, BackendError> {
        ensure_unprivileged_for_data_cleanup()?;
        let (abs_target, canon_target, id) = self.prepare_adopt_target(target, name_override)?;
        let bin_sha = compute_sha256(self.runner, &abs_target)?;
        let desktops =
            collect_matching_desktop_launchers(&self.paths.applications_dir, &canon_target);
        let entries =
            build_adopted_file_entries(self.runner, &abs_target, bin_sha.clone(), &desktops)?;
        if !dry_run {
            self.persist_adopted_appimage(&id, &abs_target, bin_sha, &entries)?;
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format_adopt_summary(&id, &entries, dry_run),
            changes: build_adopt_changes(&entries),
        })
    }

    fn prepare_adopt_target(
        &self,
        target: &Path,
        name_override: Option<&str>,
    ) -> Result<(PathBuf, PathBuf, String), BackendError> {
        let abs_target = verify_adopt_target_file(target)?;
        let canon_target = verify_path_strictly_inside_roots(
            &abs_target,
            &self.adoption_allowed_roots()?,
            "refusing target outside allowed `$HOME` or configured AppImage directories",
        )?;
        let id = derive_adopt_app_id(&abs_target, name_override)?;
        self.verify_adopt_availability(&canon_target, &id)?;
        Ok((abs_target, canon_target, id))
    }

    pub(super) fn persist_adopted_appimage(
        &self,
        id: &str,
        abs_target: &Path,
        bin_sha: String,
        entries: &[InstalledFileEntry],
    ) -> Result<(), BackendError> {
        let prefix = abs_target
            .parent()
            .map_or_else(String::new, |p| p.to_string_lossy().into_owned());
        let row = InstalledTarball {
            scope: StateScope::User,
            source: "appimage".to_owned(),
            name: id.to_owned(),
            version: "adopted".to_owned(),
            prefix,
            sha256: Some(bin_sha),
            uri: Some(abs_target.to_string_lossy().into_owned()),
            installed_at: unix_now_secs(),
        };
        self.state_store().record_tarball(&row, entries)?;
        self.record_history_best_effort(&format!("adopt {id}"), row.uri.as_deref());
        Ok(())
    }

    /// Reads adopted external `AppImage` manifests from user `state.db` outside `appimages_dir`.
    pub(super) fn adopted_external_records(
        &self,
    ) -> Result<Vec<(String, PathBuf, Vec<PathBuf>)>, BackendError> {
        let store = self.state_store();
        let rows = store.list_manifests_for_source(Some(StateScope::User), "appimage")?;
        let canon_managed = fs::canonicalize(&self.paths.appimages_dir).ok();
        let mut out = Vec::new();
        for row in rows {
            let Some((_, files)) =
                store.find_manifest_for_source(StateScope::User, "appimage", &row.name)?
            else {
                continue;
            };
            let Some(bin_entry) = files.iter().find(|f| has_appimage_ext(&f.path)) else {
                continue;
            };
            let bin_path = PathBuf::from(&bin_entry.path);
            if !is_inside_managed_dir(
                &bin_path,
                &self.paths.appimages_dir,
                canon_managed.as_deref(),
            ) {
                let desktops = files
                    .iter()
                    .filter(|f| f.path.ends_with(".desktop"))
                    .map(|f| PathBuf::from(&f.path))
                    .collect();
                out.push((row.name, bin_path, desktops));
            }
        }
        Ok(out)
    }

    fn discovery_allowed_roots(&self) -> Vec<RootPair> {
        let mut roots = Vec::new();
        if self.home_external_scan == HomeExternalScan::DefaultHomeDirs
            && let Some(ref home) = self.home_dir
        {
            push_non_symlink_root(&mut roots, home);
        }
        if let Some(ref ext) = self.external_dirs {
            for dir in ext {
                push_non_symlink_root(&mut roots, dir);
            }
        }
        roots
    }

    pub(super) fn adoption_allowed_roots(&self) -> Result<Vec<RootPair>, BackendError> {
        let mut roots = Vec::new();
        if let Some(ref home) = self.home_dir {
            push_non_symlink_root(&mut roots, home);
        } else if self.external_dirs.is_none()
            && let Some(home) = env::var_os("HOME").and_then(is_clean_absolute_dir_var)
        {
            push_non_symlink_root(&mut roots, &home);
        }
        if let Some(ref ext) = self.external_dirs {
            for dir in ext {
                push_non_symlink_root(&mut roots, dir);
            }
        }
        if roots.is_empty() {
            return Err(BackendError::UnsupportedOp(
                "cannot resolve allowed `$HOME` directory for adoption".to_owned(),
            ));
        }
        Ok(roots)
    }

    fn external_scan_dirs(&self) -> Vec<PathBuf> {
        if let Some(ref ext) = self.external_dirs {
            return ext.clone();
        }
        if self.home_external_scan == HomeExternalScan::DefaultHomeDirs
            && let Some(ref home) = self.home_dir
        {
            return vec![home.join("AppImages"), home.join("Applications")];
        }
        Vec::new()
    }

    fn build_external_exclusions(&self) -> Result<ExternalExclusions, BackendError> {
        let mut owned_paths = HashSet::new();
        for gh_path in self.github_owned_appimage_paths()? {
            insert_path_variants(&mut owned_paths, &gh_path);
        }
        for (_, adopted_bin, _) in self.adopted_external_records()? {
            insert_path_variants(&mut owned_paths, &adopted_bin);
        }
        Ok(ExternalExclusions {
            managed_dir: self.paths.appimages_dir.clone(),
            canon_managed_dir: fs::canonicalize(&self.paths.appimages_dir).ok(),
            owned_paths,
        })
    }

    fn verify_adopt_availability(&self, canon_target: &Path, id: &str) -> Result<(), BackendError> {
        let excl = self.build_external_exclusions()?;
        if is_excluded_path(canon_target, canon_target, &excl) {
            return Err(BackendError::UnsupportedOp(format!(
                "AppImage `{}` is already managed or adopted",
                canon_target.display()
            )));
        }
        if self
            .installed_images()?
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(id))
        {
            return Err(BackendError::UnsupportedOp(format!(
                "AppImage ID `{id}` is already managed"
            )));
        }
        Ok(())
    }
}

fn push_non_symlink_root(roots: &mut Vec<RootPair>, dir: &Path) {
    if let Some(canon) = canonical_non_symlink_dir(dir)
        && !roots.iter().any(|(_, c)| c == &canon)
    {
        roots.push((Some(dir.to_path_buf()), canon));
    }
}

fn verify_adopt_target_file(target: &Path) -> Result<PathBuf, BackendError> {
    let abs_target = normalize_user_local_target(target)?;
    if !abs_target
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(has_appimage_ext)
    {
        return Err(BackendError::UnsupportedOp(format!(
            "target `{}` is not an .AppImage file",
            abs_target.display()
        )));
    }
    validate_appimage_payload(&abs_target)?;
    Ok(abs_target)
}

pub(super) fn parse_external_appimage_dirs_raw(raw: &std::ffi::OsStr) -> Option<Vec<PathBuf>> {
    if raw.is_empty() {
        return None;
    }
    let dirs: Vec<PathBuf> = env::split_paths(raw)
        .filter(|p| {
            p.is_absolute()
                && p != Path::new("/")
                && !p.components().any(|c| matches!(c, Component::ParentDir))
        })
        .collect();
    (!dirs.is_empty()).then_some(dirs)
}

pub(super) fn parse_external_appimage_dirs_env() -> Option<Vec<PathBuf>> {
    let raw = env::var_os("RPMX_EXTERNAL_APPIMAGE_DIRS")?;
    parse_external_appimage_dirs_raw(&raw)
}

fn sort_external_results(by_canon: BTreeMap<PathBuf, ExternalAppImage>) -> Vec<ExternalAppImage> {
    let mut out: Vec<ExternalAppImage> = by_canon
        .into_values()
        .map(|mut item| {
            item.desktop_paths.sort();
            item.desktop_paths.dedup();
            item
        })
        .collect();
    out.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.binary_path.cmp(&b.binary_path))
    });
    out
}

fn insert_path_variants(set: &mut HashSet<PathBuf>, path: &Path) {
    set.insert(path.to_path_buf());
    if let Ok(canon) = fs::canonicalize(path) {
        set.insert(canon);
    }
}

pub(super) fn is_inside_managed_dir(
    path: &Path,
    managed_dir: &Path,
    canon_managed: Option<&Path>,
) -> bool {
    path.starts_with(managed_dir)
        || canon_managed.is_some_and(|c| fs::canonicalize(path).is_ok_and(|cp| cp.starts_with(c)))
}

fn is_excluded_path(raw: &Path, canon: &Path, excl: &ExternalExclusions) -> bool {
    excl.owned_paths.contains(raw)
        || excl.owned_paths.contains(canon)
        || is_inside_managed_dir(canon, &excl.managed_dir, excl.canon_managed_dir.as_deref())
}

pub(super) fn verified_external_appimage(
    path: &Path,
    roots: &[RootPair],
    excl: &ExternalExclusions,
) -> Option<(PathBuf, String)> {
    let fname = path.file_name().and_then(|s| s.to_str())?;
    if !has_appimage_ext(fname) || regular_file_exists(path) != Ok(true) {
        return None;
    }
    let canon_bin = verify_path_strictly_inside_roots(path, roots, "outside root").ok()?;
    if is_excluded_path(path, &canon_bin, excl) {
        return None;
    }
    derive_app_id(fname).ok().map(|id| (canon_bin, id))
}

fn scan_external_dir(
    dir: &Path,
    roots: &[RootPair],
    excl: &ExternalExclusions,
    by_canon: &mut BTreeMap<PathBuf, ExternalAppImage>,
) {
    if canonical_non_symlink_dir(dir).is_none() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .map(|e| e.path())
    {
        if let Some((canon_bin, id)) = verified_external_appimage(&path, roots, excl) {
            by_canon
                .entry(canon_bin)
                .or_insert_with(|| ExternalAppImage {
                    id,
                    binary_path: path,
                    desktop_paths: Vec::new(),
                });
        }
    }
}

fn derive_adopt_app_id(
    abs_target: &Path,
    name_override: Option<&str>,
) -> Result<String, BackendError> {
    let id = match name_override {
        Some(raw) => derive_app_id(raw)?,
        None => derive_app_id(&abs_target.to_string_lossy())?,
    };
    safe_single_component(&id, "AppImage ID")?;
    Ok(id)
}

pub(super) fn build_adopted_file_entries(
    runner: &dyn crate::adapter::CommandRunner,
    abs_target: &Path,
    bin_sha: String,
    desktop_paths: &[PathBuf],
) -> Result<Vec<InstalledFileEntry>, BackendError> {
    let mut entries = vec![InstalledFileEntry {
        path: abs_target.to_string_lossy().into_owned(),
        sha256: bin_sha,
    }];
    for dp in desktop_paths {
        entries.push(InstalledFileEntry {
            path: dp.to_string_lossy().into_owned(),
            sha256: compute_sha256(runner, dp)?,
        });
    }
    Ok(entries)
}

fn build_adopt_changes(entries: &[InstalledFileEntry]) -> Vec<PlannedChange> {
    entries
        .iter()
        .map(|entry| PlannedChange {
            action: "adopt".to_owned(),
            name: entry.path.clone(),
            version: Some("adopted".to_owned()),
            source: "appimage".to_owned(),
        })
        .collect()
}

fn format_adopt_summary(id: &str, entries: &[InstalledFileEntry], dry_run: bool) -> String {
    let verb = if dry_run { "Adopt" } else { "Adopted" };
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    format!("{verb} external AppImage {id} ({})", paths.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    static EXT_UNIT_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn external_appimage_dir_env_parser_and_root_helpers_enforce_guards() {
        assert_eq!(parse_external_appimage_dirs_raw(&OsString::from("")), None);
        let bad = std::env::join_paths(["/", "rel/path", "/opt/../bad"]).expect("join bad");
        assert_eq!(parse_external_appimage_dirs_raw(&bad), None);
        let mixed = std::env::join_paths(["/", "/opt/ext1", "rel", "/opt/ext2"]).expect("join");
        assert_eq!(
            parse_external_appimage_dirs_raw(&mixed),
            Some(vec![PathBuf::from("/opt/ext1"), PathBuf::from("/opt/ext2")])
        );

        let seq = EXT_UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("ext-unit-{}-{seq}", std::process::id()));
        let managed = dir.join("managed");
        fs::create_dir_all(&managed).expect("mkdir managed");
        let mut roots = Vec::new();
        push_non_symlink_root(&mut roots, &managed);
        push_non_symlink_root(&mut roots, &managed);
        assert_eq!(roots.len(), 1);
        assert!(is_inside_managed_dir(
            &managed.join("Foo.AppImage"),
            &managed,
            None
        ));
        assert!(!is_inside_managed_dir(
            &dir.join("other/Foo.AppImage"),
            &managed,
            fs::canonicalize(&managed).ok().as_deref()
        ));
        let entries = [InstalledFileEntry {
            path: "/tmp/Foo.AppImage".to_owned(),
            sha256: "a".to_owned(),
        }];
        assert!(format_adopt_summary("Foo", &entries, true).starts_with("Adopt external"));
        assert!(format_adopt_summary("Foo", &entries, false).starts_with("Adopted external"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_external_appimage_dirs_env_reads_subprocess_env() {
        if let Some(mode) = std::env::var_os("RPMX_CHILD_EXT_ENV_CASE") {
            if mode == "set" {
                assert_eq!(
                    parse_external_appimage_dirs_env(),
                    Some(vec![
                        PathBuf::from("/opt/ext-a"),
                        PathBuf::from("/opt/ext-b")
                    ])
                );
            } else {
                assert_eq!(parse_external_appimage_dirs_env(), None);
            }
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let mod_rel = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, r)| r);
        let filter = format!("{mod_rel}::parse_external_appimage_dirs_env_reads_subprocess_env");
        let st1 = std::process::Command::new(&exe)
            .args(["--exact", &filter])
            .env("RPMX_EXTERNAL_APPIMAGE_DIRS", "/opt/ext-a:/opt/ext-b")
            .env("RPMX_CHILD_EXT_ENV_CASE", "set")
            .status()
            .expect("spawn set");
        assert!(st1.success());
        let st2 = std::process::Command::new(&exe)
            .args(["--exact", &filter])
            .env_remove("RPMX_EXTERNAL_APPIMAGE_DIRS")
            .env("RPMX_CHILD_EXT_ENV_CASE", "unset")
            .status()
            .expect("spawn unset");
        assert!(st2.success());
    }

    #[test]
    fn exclusion_and_scan_dir_guards_cover_all_branches() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("ext-excl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root_dir = dir.join("root");
        let managed = root_dir.join("managed");
        let outer = dir.join("outer");
        for d in [&managed, &outer] {
            fs::create_dir_all(d).expect("mkdir");
        }
        fs::write(managed.join("InManaged.AppImage"), b"\x7fELF").expect("write");
        fs::write(outer.join("Out.AppImage"), b"\x7fELF").expect("write");
        let mut excl = ExternalExclusions {
            managed_dir: managed.clone(),
            canon_managed_dir: fs::canonicalize(&managed).ok(),
            owned_paths: HashSet::from([PathBuf::from("/raw/Only.AppImage")]),
        };
        assert!(is_excluded_path(
            Path::new("/raw/Only.AppImage"),
            Path::new("/c/Other.AppImage"),
            &excl
        ));
        excl.owned_paths = HashSet::from([PathBuf::from("/canon/Only.AppImage")]);
        assert!(is_excluded_path(
            Path::new("/raw/Other.AppImage"),
            Path::new("/canon/Only.AppImage"),
            &excl
        ));
        excl.owned_paths.clear();
        assert!(is_excluded_path(
            Path::new("/raw/Other.AppImage"),
            &managed.join("X.AppImage"),
            &excl
        ));
        assert!(!is_excluded_path(
            Path::new("/raw/Other.AppImage"),
            &outer.join("X.AppImage"),
            &excl
        ));
        let mut roots = Vec::new();
        push_non_symlink_root(&mut roots, &root_dir);
        let mut by_canon = BTreeMap::new();
        scan_external_dir(&managed, &roots, &excl, &mut by_canon);
        scan_external_dir(&outer, &roots, &excl, &mut by_canon);
        assert!(by_canon.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
