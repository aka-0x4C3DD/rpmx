//! Unit tests for `Homebrew` binary, `Cellar`, `API`, and cache path resolution.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;

use crate::source::SourceProvider;
use crate::state::{StatePaths, resolve_state_paths};

use super::HomebrewProvider;
use super::ops_tests::StubRunner;
use super::paths::{
    DEFAULT_HOMEBREW_API, HomebrewPaths, find_prefixed_brew_bin, find_system_brew_bin,
    formula_index_cache_path_with, homebrew_api_base, homebrew_api_base_with, is_executable_file,
    rename_atomic_cache, resolve_cellar_dir, resolve_homebrew_paths, resolve_homebrew_paths_with,
    scan_cellar_formulae,
};

/// Creates an isolated temporary fixture root and returns `(root, HomebrewPaths)`.
pub(super) fn test_paths(suffix: &str, with_brew: bool) -> (PathBuf, HomebrewPaths) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .join("target")
        .join("rpmx-test-tmp")
        .join(format!("rpmx-brew-unit-{}-{suffix}", process::id()));
    let _ = fs::remove_dir_all(&root);
    let cellar = root.join("Cellar");
    fs::create_dir_all(&cellar).expect("create mock cellar");
    let state = StatePaths {
        user_db: root.join("user.db"),
        system_db: root.join("system.db"),
    };
    let paths = HomebrewPaths {
        brew_bin: with_brew.then(|| "brew".to_owned()),
        cellar_dir: Some(cellar),
        formula_cache: None,
        state,
    };
    (root, paths)
}

/// Creates a file at `path` with the given `Unix` mode bits.
pub(super) fn write_mode_file(path: &Path, body: &str, mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write fixture file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod fixture");
}

/// Builds a closure resolving environment keys from `pairs`.
fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let map: HashMap<String, OsString> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
        .collect();
    move |key| map.get(key).cloned()
}

/// Verifies `is_executable_file` rejects missing paths, directories, and `0o644` files.
#[test]
fn checks_executable_file_permissions_and_non_files() {
    let (root, _) = test_paths("exec-perms", false);
    let dir_exec = root.join("exec_dir");
    fs::create_dir_all(&dir_exec).unwrap();
    fs::set_permissions(&dir_exec, fs::Permissions::from_mode(0o755)).unwrap();
    let (file_ro, file_exec) = (root.join("brew-ro"), root.join("brew-exec"));
    write_mode_file(&file_ro, "#!/bin/sh\n", 0o644);
    write_mode_file(&file_exec, "#!/bin/sh\n", 0o755);

    assert!(!is_executable_file(&root.join("missing")));
    assert!(!is_executable_file(&dir_exec));
    assert!(!is_executable_file(&file_ro));
    assert!(is_executable_file(&file_exec));
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `brew` discovery honors `MOCK_BACKEND`, `RPMX_BREW_BIN`, and full `PATH` resolution.
#[test]
fn resolves_brew_bin_across_mock_explicit_and_path() {
    let (root, _) = test_paths("brew-bin-1", false);
    let (mock_dir, explicit, path_ro, path_ok) = (
        root.join("mock"),
        root.join("explicit/brew"),
        root.join("path_ro"),
        root.join("path_ok/bin"),
    );
    fs::create_dir_all(&mock_dir).unwrap();
    write_mode_file(&explicit, "", 0o755);
    write_mode_file(&path_ro.join("brew"), "", 0o644);
    write_mode_file(&path_ok.join("brew"), "", 0o755);
    let exp_s = explicit.to_string_lossy().into_owned();
    let mock_s = mock_dir.to_string_lossy().into_owned();
    let path_s = format!("{}:{}", path_ro.display(), path_ok.display());

    assert_eq!(
        find_system_brew_bin(
            &map_env(&[("MOCK_BACKEND", &mock_s), ("RPMX_BREW_BIN", &exp_s)]),
            &[]
        ),
        None
    );
    write_mode_file(&mock_dir.join("brew"), "", 0o755);
    assert_eq!(
        find_system_brew_bin(&map_env(&[("MOCK_BACKEND", &mock_s)]), &[]).as_deref(),
        Some("brew")
    );
    assert_eq!(
        find_system_brew_bin(
            &map_env(&[("MOCK_BACKEND", ""), ("RPMX_BREW_BIN", &exp_s)]),
            &[]
        )
        .as_deref(),
        Some(exp_s.as_str())
    );
    let ro_brew = path_ro.join("brew").to_string_lossy().into_owned();
    let expected = path_ok.join("brew").to_string_lossy().into_owned();
    assert_eq!(
        find_system_brew_bin(
            &map_env(&[("RPMX_BREW_BIN", &ro_brew), ("PATH", &path_s)]),
            &[]
        )
        .as_deref(),
        Some(expected.as_str())
    );
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `find_prefixed_brew_bin` order across env prefixes, `LINUXBREW_PREFIXES`, and `$HOME`.
#[test]
fn resolves_prefixed_brew_bin_priority_order() {
    let (root, _) = test_paths("brew-bin-2", false);
    let (rpmx_p, brew_p, sys_p, home_p) = (
        root.join("rpmx_p"),
        root.join("brew_p"),
        root.join("sys_p"),
        root.join("home"),
    );
    write_mode_file(&rpmx_p.join("bin/brew"), "", 0o755);
    write_mode_file(&brew_p.join("bin/brew"), "", 0o755);
    write_mode_file(&sys_p.join("bin/brew"), "", 0o755);
    write_mode_file(&home_p.join(".linuxbrew/bin/brew"), "", 0o755);
    let (sys_s, home_s) = (
        sys_p.to_string_lossy().into_owned(),
        home_p.to_string_lossy().into_owned(),
    );
    let prefixes = [sys_s.as_str()];
    let check = |pairs: &[(&str, &str)], prefs: &[&str], exp: Option<PathBuf>| {
        assert_eq!(
            find_prefixed_brew_bin(&map_env(pairs), prefs),
            exp.map(|p| p.join("bin/brew").to_string_lossy().into_owned())
        );
    };
    check(&[("HOME", &home_s)], &[], Some(home_p.join(".linuxbrew")));
    check(&[("HOME", &home_s)], &prefixes, Some(sys_p));
    check(
        &[("HOMEBREW_PREFIX", &brew_p.to_string_lossy())],
        &prefixes,
        Some(brew_p.clone()),
    );
    check(
        &[
            ("RPMX_HOMEBREW_PREFIX", &rpmx_p.to_string_lossy()),
            ("HOMEBREW_PREFIX", &brew_p.to_string_lossy()),
        ],
        &prefixes,
        Some(rpmx_p.clone()),
    );
    check(&[], &[], None);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `resolve_cellar_dir` prefers `RPMX_HOMEBREW_CELLAR` and `HOMEBREW_CELLAR` env overrides.
#[test]
fn resolves_cellar_dir_env_overrides() {
    let (root, _) = test_paths("cellar-env", false);
    let (c1, c2) = (root.join("c1"), root.join("c2"));
    fs::create_dir_all(&c1).unwrap();
    fs::create_dir_all(&c2).unwrap();
    let (c1_s, c2_s) = (
        c1.to_string_lossy().into_owned(),
        c2.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[("RPMX_HOMEBREW_CELLAR", &c1_s)]), None, &[]),
        Some(c1.clone())
    );
    assert_eq!(
        resolve_cellar_dir(
            &map_env(&[("RPMX_HOMEBREW_CELLAR", &c1_s), ("MOCK_BACKEND", "/tmp/m")]),
            None,
            &[],
        ),
        Some(c1)
    );
    assert_eq!(
        resolve_cellar_dir(
            &map_env(&[("HOMEBREW_CELLAR", &c2_s), ("MOCK_BACKEND", "/tmp/m")]),
            None,
            &[],
        ),
        Some(c2)
    );
    let _ = fs::remove_dir_all(&root);
}

/// Verifies path-qualified `brew_bin` resolves `<prefix>/Cellar` strictly without fallback leakage.
#[test]
fn resolves_cellar_dir_strict_prefix_and_symlink() {
    let (root, _) = test_paths("cellar-strict", false);
    let (sys_p, home_d) = (root.join("sys"), root.join("home"));
    let (bin_dir, bin_cellar) = (
        root.join("bin_prefix/bin/brew"),
        root.join("bin_prefix/Cellar"),
    );
    let (no_cellar_bin, link_bin) = (root.join("isolated/bin/brew"), root.join("sym/bin/brew"));
    fs::create_dir_all(&bin_cellar).unwrap();
    fs::create_dir_all(sys_p.join("Cellar")).unwrap();
    fs::create_dir_all(home_d.join(".linuxbrew/Cellar")).unwrap();
    fs::create_dir_all(link_bin.parent().unwrap()).unwrap();
    write_mode_file(&bin_dir, "", 0o755);
    write_mode_file(&no_cellar_bin, "", 0o755);
    std::os::unix::fs::symlink(&bin_dir, &link_bin).unwrap();

    let (sys_s, home_s) = (
        sys_p.to_string_lossy().into_owned(),
        home_d.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[]), Some(&bin_dir.to_string_lossy()), &[]),
        Some(bin_cellar.clone())
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[]), Some(&link_bin.to_string_lossy()), &[]),
        Some(bin_cellar)
    );
    assert_eq!(
        resolve_cellar_dir(
            &map_env(&[("HOME", &home_s)]),
            Some(&no_cellar_bin.to_string_lossy()),
            &[&sys_s]
        ),
        None
    );
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `resolve_cellar_dir` probes `LINUXBREW_PREFIXES` and `$HOME` for bare `"brew"` or `None`.
#[test]
fn resolves_cellar_dir_prefix_and_home_fallbacks() {
    let (root, _) = test_paths("cellar-pref", false);
    let (sys_p, home_d) = (root.join("sys"), root.join("home"));
    fs::create_dir_all(sys_p.join("Cellar")).unwrap();
    fs::create_dir_all(home_d.join(".linuxbrew/Cellar")).unwrap();
    let (sys_s, home_s) = (
        sys_p.to_string_lossy().into_owned(),
        home_d.to_string_lossy().into_owned(),
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[("HOME", &home_s)]), None, &[&sys_s]),
        Some(sys_p.join("Cellar"))
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[("HOME", &home_s)]), Some("brew"), &[&sys_s]),
        Some(sys_p.join("Cellar"))
    );
    assert_eq!(
        resolve_cellar_dir(&map_env(&[("HOME", &home_s)]), None, &[]),
        Some(home_d.join(".linuxbrew/Cellar"))
    );
    assert_eq!(resolve_cellar_dir(&map_env(&[]), None, &[]), None);
    assert_eq!(
        resolve_cellar_dir(
            &map_env(&[("HOME", &home_s), ("MOCK_BACKEND", "/tmp/m")]),
            None,
            &[&sys_s]
        ),
        None
    );
    assert_eq!(
        resolve_cellar_dir(
            &map_env(&[("HOME", &home_s), ("MOCK_BACKEND", "")]),
            None,
            &[&sys_s]
        ),
        Some(sys_p.join("Cellar"))
    );
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `resolve_homebrew_paths_with` preserves `PATH` prefix `Cellar` and disables cache on overrides.
#[test]
fn resolves_homebrew_paths_cache_toggle_and_path_cellar() {
    let (root, paths) = test_paths("path-overrides", false);
    let (xdg, custom_bin, custom_cellar) = (
        root.join("xdg"),
        root.join("custom/bin"),
        root.join("custom/Cellar"),
    );
    write_mode_file(&custom_bin.join("brew"), "", 0o755);
    fs::create_dir_all(&custom_cellar).unwrap();
    let (xdg_s, bin_dir_s) = (
        xdg.to_string_lossy().into_owned(),
        custom_bin.to_string_lossy().into_owned(),
    );
    let resolved = resolve_homebrew_paths_with(
        &map_env(&[("XDG_CACHE_HOME", &xdg_s), ("PATH", &bin_dir_s)]),
        &[],
        paths.state.clone(),
        false,
    );
    assert_eq!(
        resolved.brew_bin.as_deref(),
        Some(custom_bin.join("brew").to_string_lossy().as_ref())
    );
    assert_eq!(resolved.cellar_dir, Some(custom_cellar));
    assert_eq!(
        resolved.formula_cache,
        Some(xdg.join("rpmx/homebrew-formulae.json"))
    );
    let cache_for = |pairs: &[(&str, &str)], root_uid: bool| {
        resolve_homebrew_paths_with(&map_env(pairs), &[], paths.state.clone(), root_uid)
    };
    let api_ov = cache_for(
        &[("XDG_CACHE_HOME", &xdg_s), ("RPMX_HOMEBREW_API", "x")],
        false,
    );
    assert_eq!(api_ov.formula_cache, None);
    let mock_ov = cache_for(
        &[("XDG_CACHE_HOME", &xdg_s), ("MOCK_BACKEND", "/tmp/m")],
        false,
    );
    assert_eq!((mock_ov.formula_cache, mock_ov.cellar_dir), (None, None));
    let root_ov = cache_for(&[("XDG_CACHE_HOME", &xdg_s)], true);
    assert_eq!(root_ov.formula_cache, None);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `homebrew_api_base_with` and `formula_index_cache_path_with` edge cases.
#[test]
fn resolves_api_base_and_cache_paths() {
    assert_eq!(homebrew_api_base_with(&map_env(&[])), DEFAULT_HOMEBREW_API);
    assert_eq!(
        homebrew_api_base_with(&map_env(&[("RPMX_HOMEBREW_API", "   ")])),
        DEFAULT_HOMEBREW_API
    );
    let mirror = map_env(&[("RPMX_HOMEBREW_API", "https://mirror.test/api")]);
    assert_eq!(homebrew_api_base_with(&mirror), "https://mirror.test/api");
    let xdg_env = map_env(&[("XDG_CACHE_HOME", "/tmp/xc")]);
    let exp = Some(PathBuf::from("/tmp/xc/rpmx/homebrew-formulae.json"));
    assert_eq!(formula_index_cache_path_with(&xdg_env, false), exp);
    assert_eq!(formula_index_cache_path_with(&xdg_env, true), None);
    for key in ["PKEXEC_UID", "SUDO_UID"] {
        let p_set = [("XDG_CACHE_HOME", "/tmp/xc"), (key, "1000")];
        let p_empty = [("XDG_CACHE_HOME", "/tmp/xc"), (key, "")];
        assert_eq!(formula_index_cache_path_with(&map_env(&p_set), false), None);
        assert_eq!(
            formula_index_cache_path_with(&map_env(&p_empty), false),
            exp
        );
    }
    let home_env = map_env(&[("XDG_CACHE_HOME", ""), ("HOME", "/tmp/h")]);
    assert_eq!(
        formula_index_cache_path_with(&home_env, false),
        Some(PathBuf::from("/tmp/h/.cache/rpmx/homebrew-formulae.json"))
    );
    assert_eq!(formula_index_cache_path_with(&map_env(&[]), false), None);
}

/// Verifies process-environment wrappers match injected `env::var_os` lookups.
#[test]
fn env_wrappers_read_process_environment() {
    /// Standard `Linuxbrew` prefixes mirrored for wrapper parity verification.
    const PREFIXES: [&str; 2] = [
        "/home/linuxbrew/.linuxbrew",
        "/var/home/linuxbrew/.linuxbrew",
    ];
    assert_eq!(
        homebrew_api_base(),
        homebrew_api_base_with(&|k| env::var_os(k))
    );
    assert_eq!(
        resolve_homebrew_paths(),
        resolve_homebrew_paths_with(
            &|k| env::var_os(k),
            &PREFIXES,
            resolve_state_paths(),
            crate::adapter::is_effective_root(),
        )
    );
    let runner = StubRunner::new(Vec::new());
    let provider = HomebrewProvider::from_env(&runner).with_offline(true);
    assert_eq!(provider.id(), "homebrew");

    let missing_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rpmx-test-tmp")
        .join(format!("rpmx-hb-missing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&missing_dir);
    assert_eq!(scan_cellar_formulae(&missing_dir), Vec::new());
    rename_atomic_cache(&missing_dir.join("formulae.json"), "{}");
    assert!(!missing_dir.join("formulae.json").exists());
}
