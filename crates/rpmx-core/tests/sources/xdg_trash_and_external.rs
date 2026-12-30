#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::fs;
#[cfg(all(unix, feature = "provider-appimage"))]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::path::{Path, PathBuf};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "provider-appimage")]
use rpmx_core::adapter::ListFilter;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, MutatingOp, SystemRunner,
};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::source::{
    AdoptPaths, SourceProvider as _, apply_adopt_target_with_paths, plan_adopt_target_with_paths,
};
#[cfg(feature = "provider-appimage")]
use rpmx_core::source::{AppImagePaths, AppImageProvider, move_to_xdg_trash};
#[cfg(all(feature = "provider-tarball", feature = "provider-github-releases"))]
use rpmx_core::source::{GithubReleasePaths, GithubReleasesProvider};
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::{TarballPaths, TarballProvider};
#[cfg(feature = "provider-appimage")]
use rpmx_core::state::{InstalledFileEntry, InstalledTarball};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::state::{StatePaths, StateScope, StateStore};

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
static EXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn workspace_tmp(prefix: &str) -> PathBuf {
    let seq = EXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .join("target/rpmx-test-tmp")
        .join(format!("{prefix}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir workspace_tmp");
    dir
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
struct ShaRunner;

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
impl ShaRunner {
    fn new() -> Self {
        Self
    }
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
impl CommandRunner for ShaRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        if req.program == "sha256sum" {
            let target = req.args.last().map_or("file", String::as_str);
            let bytes = fs::read(target).unwrap_or_else(|_| target.as_bytes().to_vec());
            let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
            let mut h2: u64 = 0x9e37_79b9_7f4a_7c15;
            for b in bytes {
                h1 = (h1 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
                h2 = h2.rotate_left(7) ^ u64::from(b).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            }
            let hex = format!(
                "{h1:016x}{h2:016x}{:016x}{:016x}",
                h1 ^ h2,
                h1.wrapping_add(h2)
            );
            return Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{hex}  {target}\n"),
                stderr: String::new(),
            });
        }
        Err(BackendError::UnsupportedOp(format!(
            "unexpected command {} in adopt test",
            req.program
        )))
    }
}

#[cfg(feature = "provider-appimage")]
fn write_elf_appimage(path: &Path, label: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir appimage parent");
    }
    let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    bytes.extend_from_slice(label.as_bytes());
    fs::write(path, bytes).expect("write fake ELF AppImage");
}

#[cfg(feature = "provider-appimage")]
#[test]
fn xdg_trash_moves_file_encodes_path_and_handles_collisions() {
    let base = workspace_tmp("rpmx-xdg-trash-spec");
    let data_home = base.join("xdg-data");

    assert_eq!(
        move_to_xdg_trash(&base.join("absent.AppImage"), Some(&data_home)).expect("absent ok"),
        None
    );
    assert!(!data_home.join("Trash").exists());

    let src_dir = base.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    let first = src_dir.join("My App #1.AppImage");
    fs::write(&first, b"v1").expect("write v1");
    let trashed_1 = move_to_xdg_trash(&first, Some(&data_home))
        .expect("trash 1")
        .expect("moved 1");
    assert!(!first.exists());
    assert_eq!(fs::read(&trashed_1).expect("read 1"), b"v1");
    #[cfg(unix)]
    {
        let files_mode = fs::metadata(data_home.join("Trash/files"))
            .expect("files meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(files_mode, 0o700);
    }
    let info_1 = fs::read_to_string(data_home.join("Trash/info/My App #1.AppImage.trashinfo"))
        .expect("info1");
    assert!(info_1.starts_with("[Trash Info]\n"));
    let path_line = info_1
        .lines()
        .find(|l| l.starts_with("Path="))
        .expect("Path");
    assert!(path_line.ends_with("/My%20App%20%231.AppImage"));
    let stamp = info_1
        .lines()
        .find(|l| l.starts_with("DeletionDate="))
        .expect("DeletionDate")
        .trim_start_matches("DeletionDate=");
    assert_eq!(stamp.len(), 19);
    assert!(!stamp.ends_with('Z'));

    fs::write(
        data_home.join("Trash/files/My App #1.2.AppImage"),
        b"orphan",
    )
    .expect("write orphan collision");
    let second = src_dir.join("My App #1.AppImage");
    fs::write(&second, b"v2").expect("write v2");
    let trashed_2 = move_to_xdg_trash(&second, Some(&data_home))
        .expect("trash 2")
        .expect("moved 2");
    assert_eq!(
        trashed_2.file_name().and_then(|s| s.to_str()),
        Some("My App #1.3.AppImage")
    );
    assert!(
        data_home
            .join("Trash/info/My App #1.3.AppImage.trashinfo")
            .exists()
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn xdg_trash_rejects_unsafe_paths_forbidden_bases_and_symlinks() {
    let base = workspace_tmp("rpmx-xdg-trash-guards");
    let data_home = base.join("xdg-data");
    let src_dir = base.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");

    let existing = src_dir.join("a.AppImage");
    fs::write(&existing, b"elf").expect("write a.AppImage");
    for bad in [
        move_to_xdg_trash(Path::new("rel.AppImage"), Some(&data_home)),
        move_to_xdg_trash(&base.join("sub/../a.AppImage"), Some(&data_home)),
        move_to_xdg_trash(&base.join("missing.AppImage"), Some(Path::new("/tmp"))),
        move_to_xdg_trash(&existing, Some(Path::new("/tmp"))),
    ] {
        assert!(matches!(bad, Err(BackendError::UnsupportedOp(_))));
    }

    #[cfg(unix)]
    {
        let link_target = src_dir.join("real.txt");
        fs::write(&link_target, b"x").expect("write target");
        let link_path = src_dir.join("link.txt");
        symlink(&link_target, &link_path).expect("symlink src");
        assert!(matches!(
            move_to_xdg_trash(&link_path, Some(&data_home)),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(link_target.exists());

        let bad_data = base.join("bad-xdg");
        fs::create_dir_all(bad_data.join("Trash/files")).expect("mkdir files");
        symlink(base.join("escape"), bad_data.join("Trash/info")).expect("symlink trash info");
        assert!(matches!(
            move_to_xdg_trash(&link_target, Some(&bad_data)),
            Err(BackendError::UnsupportedOp(_))
        ));
    }
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
struct ExternalFixture {
    base: PathBuf,
    home: PathBuf,
    appimages_dir: PathBuf,
    apps_dir: PathBuf,
    xdg_data: PathBuf,
    xdg_cache: PathBuf,
    state: StatePaths,
    obsidian_bin: PathBuf,
    krita_bin: PathBuf,
    outside_bin: PathBuf,
    krita_desktop_1: PathBuf,
    krita_desktop_2: PathBuf,
}

#[cfg(feature = "provider-appimage")]
fn seed_external_launchers(
    apps_dir: &Path,
    krita_bin: &Path,
    obsidian_bin: &Path,
    outside_bin: &Path,
) -> (PathBuf, PathBuf) {
    let krita_desktop_1 = apps_dir.join("krita.desktop");
    let krita_desktop_2 = apps_dir.join("krita-alt.desktop");
    let files = [
        (
            &krita_desktop_1,
            format!(
                "[Desktop Entry]\nType=Application\nName=Krita\nExec=env QT_SCALE=1 \"{}\" %U\n",
                krita_bin.display()
            ),
        ),
        (
            &krita_desktop_2,
            format!(
                "[Desktop Entry]\nName=Krita Alt\nExec='{}' --new-instance\n",
                krita_bin.display()
            ),
        ),
        (
            &apps_dir.join("rpmx-appimage-Ignore.desktop"),
            format!("[Desktop Entry]\nExec=\"{}\"\n", obsidian_bin.display()),
        ),
        (
            &apps_dir.join("link-only.desktop"),
            format!(
                "[Desktop Entry]\nType=Link\nExec=\"{}\"\n",
                krita_bin.display()
            ),
        ),
        (
            &apps_dir.join("relative.desktop"),
            "[Desktop Entry]\nType=Application\nExec=Krita-5.2.AppImage\n".to_owned(),
        ),
        (
            &apps_dir.join("outside.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nExec={}\n",
                outside_bin.display()
            ),
        ),
    ];
    for (p, body) in files {
        fs::write(p, body).expect("write desktop fixture");
    }
    (krita_desktop_1, krita_desktop_2)
}

#[cfg(feature = "provider-appimage")]
fn setup_external_fixture(tag: &str) -> ExternalFixture {
    let base = workspace_tmp(tag);
    let home = base.join("home");
    let appimages_dir = base.join("managed-appimages");
    let apps_dir = home.join(".local/share/applications");
    let (gear_dir, user_apps_dir) = (home.join("AppImages"), home.join("Applications"));
    let (custom_dir, xdg_data, xdg_cache) = (
        home.join("Downloads/Portable"),
        home.join(".local/share"),
        home.join(".cache"),
    );
    for d in [
        &appimages_dir,
        &apps_dir,
        &gear_dir,
        &user_apps_dir,
        &custom_dir,
        &xdg_data,
        &xdg_cache,
    ] {
        fs::create_dir_all(d).expect("mkdir test tree");
    }
    let (obsidian_bin, tool_bin, krita_bin) = (
        gear_dir.join("Obsidian.AppImage"),
        user_apps_dir.join("Tool-1.0.AppImage"),
        custom_dir.join("Krita-5.2.AppImage"),
    );
    let (gh_bin, managed_bin, outside_bin) = (
        gear_dir.join("GhOwned.AppImage"),
        appimages_dir.join("Managed.AppImage"),
        base.join("outside/Outside.AppImage"),
    );
    for (p, label) in [
        (&obsidian_bin, "obs"),
        (&tool_bin, "tool"),
        (&krita_bin, "krita"),
        (&gh_bin, "gh"),
        (&managed_bin, "managed"),
        (&outside_bin, "outside"),
    ] {
        write_elf_appimage(p, label);
    }
    fs::write(gear_dir.join("readme.txt"), b"ignore").expect("write txt");
    let (krita_desktop_1, krita_desktop_2) =
        seed_external_launchers(&apps_dir, &krita_bin, &obsidian_bin, &outside_bin);
    #[cfg(unix)]
    {
        symlink(&obsidian_bin, gear_dir.join("Symlinked.AppImage")).expect("symlink appimage");
        symlink(&krita_desktop_1, apps_dir.join("sym.desktop")).expect("symlink desktop");
    }
    let state = StatePaths {
        user_db: base.join("user.db"),
        system_db: base.join("system.db"),
    };
    StateStore::with_paths(state.user_db.clone(), state.system_db.clone())
        .record_tarball(
            &InstalledTarball {
                scope: StateScope::User,
                source: "github-releases".to_owned(),
                name: "owner/gh".to_owned(),
                version: "1.0".to_owned(),
                prefix: gear_dir.to_string_lossy().into_owned(),
                sha256: Some("a".repeat(64)),
                uri: None,
                installed_at: 1,
            },
            &[InstalledFileEntry {
                path: gh_bin.to_string_lossy().into_owned(),
                sha256: "a".repeat(64),
            }],
        )
        .expect("record gh manifest");
    ExternalFixture {
        base,
        home,
        appimages_dir,
        apps_dir,
        xdg_data,
        xdg_cache,
        state,
        obsidian_bin,
        krita_bin,
        outside_bin,
        krita_desktop_1,
        krita_desktop_2,
    }
}

#[cfg(feature = "provider-appimage")]
#[test]
fn external_appimage_discovers_read_only_and_guards_unadopted_remove() {
    let fx = setup_external_fixture("rpmx-ext-discover");
    let runner = ShaRunner::new();
    let provider = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: fx.appimages_dir.clone(),
            applications_dir: fx.apps_dir.clone(),
            state: fx.state.clone(),
        },
        false,
        &runner,
    )
    .with_home_dir(fx.home.clone())
    .with_xdg_dirs(Some(fx.xdg_data.clone()), Some(fx.xdg_cache.clone()));

    let discovered = provider.discover_external_appimages().expect("discover");
    let ids: Vec<&str> = discovered.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec!["Krita-5.2", "Obsidian", "Tool-1.0"]);
    assert_eq!(
        discovered[0].desktop_paths,
        vec![fx.krita_desktop_2.clone(), fx.krita_desktop_1.clone()]
    );

    let listed = provider.list(ListFilter::Installed).expect("list");
    let ext_row = listed
        .iter()
        .find(|p| p.name == "Krita-5.2")
        .expect("Krita");
    assert_eq!(ext_row.scope.as_deref(), Some("external"));
    assert!(
        ext_row
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("External AppImage")
    );

    for res in [
        provider.plan(&MutatingOp::Remove {
            pkg: "Obsidian".to_owned(),
            delete_data: false,
        }),
        provider.apply(&MutatingOp::Remove {
            pkg: "Obsidian".to_owned(),
            delete_data: false,
        }),
    ] {
        match res {
            Err(BackendError::UnsupportedOp(msg)) => {
                assert!(
                    msg.contains("Manage with YAPA") && msg.contains("rpmx adopt"),
                    "{msg}"
                );
            }
            other => panic!("expected UnsupportedOp guard, got {other:?}"),
        }
    }
    assert!(matches!(
        provider.plan(&MutatingOp::Remove {
            pkg: "NoSuchPkg".to_owned(),
            delete_data: false,
        }),
        Err(BackendError::NotFound(_))
    ));
    assert!(matches!(
        provider.info("NoSuchPkg"),
        Err(BackendError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&fx.base);
}

#[cfg(feature = "provider-appimage")]
fn external_provider<'r>(fx: &ExternalFixture, runner: &'r ShaRunner) -> AppImageProvider<'r> {
    AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: fx.appimages_dir.clone(),
            applications_dir: fx.apps_dir.clone(),
            state: fx.state.clone(),
        },
        false,
        runner,
    )
    .with_home_dir(fx.home.clone())
    .with_xdg_dirs(Some(fx.xdg_data.clone()), Some(fx.xdg_cache.clone()))
}

#[cfg(feature = "provider-appimage")]
#[test]
fn external_appimage_adoption_and_validation_guards() {
    let fx = setup_external_fixture("rpmx-ext-adopt");
    let store = StateStore::with_paths(fx.state.user_db.clone(), fx.state.system_db.clone());
    let runner = ShaRunner::new();
    let provider = external_provider(&fx, &runner);

    let dry = provider
        .adopt_external_appimage(&fx.krita_bin, None, true)
        .expect("dry adopt");
    assert_eq!(dry.changes.len(), 3);
    assert!(
        store
            .find_manifest_for_source(StateScope::User, "appimage", "Krita-5.2")
            .expect("lookup")
            .is_none()
    );

    let adopted = provider
        .adopt_external_appimage(&fx.krita_bin, None, false)
        .expect("apply adopt");
    assert_eq!(adopted.changes.len(), 3);
    assert!(fx.krita_bin.exists());
    assert!(
        !provider
            .discover_external_appimages()
            .expect("discover after")
            .iter()
            .any(|e| e.id == "Krita-5.2")
    );
    let listed_after = provider.list(ListFilter::Installed).expect("list after");
    let matches: Vec<_> = listed_after
        .iter()
        .filter(|p| p.name == "Krita-5.2")
        .collect();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].scope.as_deref(), Some("user"));

    let bad_payload = fx.home.join("AppImages/Empty.AppImage");
    fs::write(&bad_payload, b"not-elf").expect("write bad payload");
    for bad_call in [
        provider.adopt_external_appimage(&fx.krita_bin, None, false),
        provider.adopt_external_appimage(&fx.outside_bin, None, false),
        provider.adopt_external_appimage(&bad_payload, None, false),
        provider.adopt_external_appimage(&fx.obsidian_bin, Some("Managed"), false),
    ] {
        assert!(matches!(bad_call, Err(BackendError::UnsupportedOp(_))));
    }
    assert!(matches!(
        provider.adopt_external_appimage(&fx.home.join("AppImages/NoSuch.AppImage"), None, false),
        Err(BackendError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&fx.base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn external_appimage_plan_and_trash_removal_preserve_data() {
    let fx = setup_external_fixture("rpmx-ext-remove");
    let store = StateStore::with_paths(fx.state.user_db.clone(), fx.state.system_db.clone());
    let runner = ShaRunner::new();
    let provider = external_provider(&fx, &runner);

    provider
        .adopt_external_appimage(&fx.krita_bin, None, false)
        .expect("adopt krita");

    let plan_keep = provider
        .plan(&MutatingOp::Remove {
            pkg: "Krita-5.2".to_owned(),
            delete_data: false,
        })
        .expect("plan keep");
    let plan_del = provider
        .plan(&MutatingOp::Remove {
            pkg: "Krita-5.2".to_owned(),
            delete_data: true,
        })
        .expect("plan del");
    assert_eq!(plan_keep.changes[0].name, "Krita-5.2");
    assert_eq!(plan_keep.changes, plan_del.changes);
    assert_ne!(plan_keep.summary, plan_del.summary);
    assert!(
        plan_keep
            .summary
            .contains(&fx.krita_bin.display().to_string())
    );
    assert!(
        plan_keep
            .summary
            .contains(&fx.krita_desktop_1.display().to_string())
    );

    let (data_dir, cache_dir) = (fx.xdg_data.join("krita"), fx.xdg_cache.join("krita"));
    fs::create_dir_all(&data_dir).expect("mkdir data");
    fs::create_dir_all(&cache_dir).expect("mkdir cache");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Krita-5.2".to_owned(),
            delete_data: false,
        })
        .expect("apply remove adopted");
    assert!(!fx.krita_bin.exists() && !fx.krita_desktop_1.exists() && !fx.krita_desktop_2.exists());
    assert!(fx.xdg_data.join("Trash/files/Krita-5.2.AppImage").exists());
    assert!(fx.xdg_data.join("Trash/files/krita.desktop").exists());
    assert!(fx.xdg_data.join("Trash/files/krita-alt.desktop").exists());
    assert!(data_dir.exists() && cache_dir.exists());
    assert!(
        store
            .find_manifest_for_source(StateScope::User, "appimage", "Krita-5.2")
            .expect("lookup deleted")
            .is_none()
    );
    let _ = fs::remove_dir_all(&fx.base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn external_appimage_extra_dirs_and_delete_data_work_without_appimages_dir() {
    let base = workspace_tmp("rpmx-ext-nodir");
    let home = base.join("home");
    let appimages_dir = base.join("absent-appimages");
    let apps_dir = home.join(".local/share/applications");
    let (xdg_data, xdg_cache) = (home.join(".local/share"), home.join(".cache"));
    let extra_dir = base.join("extra-ext");
    for d in [&apps_dir, &xdg_data, &xdg_cache, &extra_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }
    let extra_bin = extra_dir.join("Blender.AppImage");
    write_elf_appimage(&extra_bin, "blender");

    let runner = ShaRunner::new();
    let provider = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir,
            applications_dir: apps_dir,
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        },
        false,
        &runner,
    )
    .with_external_dirs(vec![extra_dir])
    .with_xdg_dirs(Some(xdg_data.clone()), Some(xdg_cache));

    assert_eq!(
        provider.discover_external_appimages().expect("scan").len(),
        1
    );
    provider
        .adopt_external_appimage(&extra_bin, None, false)
        .expect("adopt");
    let blender_data = xdg_data.join("blender");
    fs::create_dir_all(&blender_data).expect("mkdir blender data");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Blender".to_owned(),
            delete_data: true,
        })
        .expect("remove with delete_data");
    assert!(!blender_data.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
fn build_adopt_paths(base: &Path, home: &Path) -> AdoptPaths {
    AdoptPaths {
        home_dir: Some(home.to_path_buf()),
        user_prefix: home.join(".local"),
        appimages_dir: home.join(".local/share/rpmx/appimages"),
        applications_dir: home.join(".local/share/applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
        external_appimage_dirs: Vec::new(),
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn adopt_target_with_paths_handles_user_binaries_and_tarball_removal() {
    let base = workspace_tmp("rpmx-adopt-tar");
    let home = base.join("home");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let paths = build_adopt_paths(&base, &home);
    let env_paths = AdoptPaths::from_env();
    assert!(!env_paths.user_prefix.as_os_str().is_empty());
    assert!(!env_paths.appimages_dir.as_os_str().is_empty());
    let runner = ShaRunner::new();

    let tool = bin_dir.join("mytool");
    fs::write(&tool, b"#!/bin/sh\necho hi\n").expect("write tool");
    let dry = plan_adopt_target_with_paths(&paths, &tool, None, None, &runner).expect("dry adopt");
    assert!(dry.summary.contains("tarball") && dry.changes[0].name == "mytool");

    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    assert!(
        store
            .find_manifest_for_source(StateScope::User, "tarball", "mytool")
            .expect("lookup")
            .is_none()
    );

    let applied =
        apply_adopt_target_with_paths(&paths, &tool, None, None, &runner).expect("apply adopt");
    assert_eq!(applied.changes[0].source, "tarball");
    let (row, files) = store
        .find_manifest_for_source(StateScope::User, "tarball", "mytool")
        .expect("find tarball")
        .expect("tarball manifest recorded");
    assert_eq!(row.prefix, paths.user_prefix.to_string_lossy());
    assert_eq!(files[0].path, tool.to_string_lossy());

    let tar_provider = TarballProvider::with_paths(
        StateScope::User,
        TarballPaths {
            prefix: paths.user_prefix,
            state: paths.state,
        },
        None,
        &runner,
    );
    let tar_remove = tar_provider
        .apply(&MutatingOp::Remove {
            pkg: "mytool".to_owned(),
            delete_data: false,
        })
        .expect("tarball remove adopted binary");
    assert_eq!(tar_remove.changes[0].name, "mytool");
    assert!(!tool.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn adopt_target_with_paths_validates_guards_appimages_and_github_releases() {
    let base = workspace_tmp("rpmx-adopt-guards");
    let home = base.join("home");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(home.join(".local/share/applications")).expect("mkdir apps");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();

    let tool2 = bin_dir.join("custom-bin");
    fs::write(&tool2, b"binary").expect("write tool2");
    apply_adopt_target_with_paths(&paths, &tool2, Some("my-cli"), None, &runner).expect("adopt 2");

    let outside = base.join("outside.bin");
    fs::write(&outside, b"x").expect("write outside");
    let no_home = AdoptPaths {
        home_dir: None,
        ..paths.clone()
    };
    for bad in [
        apply_adopt_target_with_paths(&paths, &tool2, Some("other"), None, &runner),
        plan_adopt_target_with_paths(&paths, Path::new("/etc/hosts"), None, None, &runner),
        plan_adopt_target_with_paths(&paths, &outside, None, None, &runner),
        plan_adopt_target_with_paths(&no_home, &tool2, Some("z"), None, &runner),
    ] {
        assert!(matches!(bad, Err(BackendError::UnsupportedOp(_))));
    }
    assert!(matches!(
        apply_adopt_target_with_paths(&paths, &bin_dir.join("absent"), None, None, &runner),
        Err(BackendError::NotFound(_))
    ));

    #[cfg(feature = "provider-appimage")]
    {
        let appimg = home.join("AppImages/Sample.AppImage");
        write_elf_appimage(&appimg, "sample");
        assert!(matches!(
            plan_adopt_target_with_paths(&paths, &appimg, None, Some("a/b"), &runner),
            Err(BackendError::UnsupportedOp(_))
        ));
        let ai_res =
            apply_adopt_target_with_paths(&paths, &appimg, None, None, &runner).expect("adopt ai");
        assert_eq!(ai_res.changes[0].source, "appimage");
    }

    #[cfg(feature = "provider-github-releases")]
    {
        let gh_tool = bin_dir.join("rg");
        fs::write(&gh_tool, b"rg-bin").expect("write rg");
        let gh_res = apply_adopt_target_with_paths(
            &paths,
            &gh_tool,
            None,
            Some("https://github.com/BurntSushi/ripgrep"),
            &runner,
        )
        .expect("adopt github-releases");
        assert_eq!(gh_res.changes[0].source, "github-releases");
        let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db);
        let (gh_row, _) = store
            .find_manifest_for_source(StateScope::User, "github-releases", "BurntSushi/ripgrep")
            .expect("find gh")
            .expect("gh manifest present");
        assert_eq!(
            gh_row.uri.as_deref(),
            Some("https://github.com/BurntSushi/ripgrep")
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(feature = "provider-appimage", not(feature = "provider-tarball")))]
#[test]
fn adopt_target_with_paths_supports_appimage_standalone_when_tarball_disabled() {
    let base = workspace_tmp("rpmx-adopt-ai-only");
    let home = base.join("home");
    let appimg = home.join("AppImages/Solo.AppImage");
    write_elf_appimage(&appimg, "solo");
    let paths = AdoptPaths {
        home_dir: Some(home.clone()),
        user_prefix: home.join(".local"),
        appimages_dir: home.join(".local/share/rpmx/appimages"),
        applications_dir: home.join(".local/share/applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
        external_appimage_dirs: Vec::new(),
    };
    let runner = ShaRunner::new();
    let dry =
        plan_adopt_target_with_paths(&paths, &appimg, None, None, &runner).expect("dry adopt ai");
    assert_eq!(dry.changes[0].source, "appimage");
    let res =
        apply_adopt_target_with_paths(&paths, &appimg, None, None, &runner).expect("adopt ai");
    assert_eq!(res.changes[0].source, "appimage");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopted_appimage_remove_and_rollback_restore_original_external_paths() {
    let base = workspace_tmp("rpmx-adopted-rollback");
    let home = base.join("home");
    let ext_bin = home.join("Apps/Kdenlive.AppImage");
    let apps_dir = home.join(".local/share/applications");
    let desktop = apps_dir.join("kdenlive.desktop");
    write_elf_appimage(&ext_bin, "kdenlive-ext");
    fs::create_dir_all(desktop.parent().expect("apps parent")).expect("mkdir apps");
    fs::write(
        &desktop,
        format!(
            "[Desktop Entry]\nType=Application\nName=Kdenlive\nExec=\"{}\" %U\n",
            ext_bin.display()
        ),
    )
    .expect("write desktop");

    let paths = AppImagePaths {
        appimages_dir: home.join(".local/share/rpmx/appimages"),
        applications_dir: apps_dir,
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = ShaRunner::new();
    let mut prov = AppImageProvider::with_paths(paths.clone(), false, &runner)
        .with_home_dir(home.clone())
        .with_backup_policy(true, 3);
    prov = prov.with_xdg_dirs(Some(home.join(".local/share")), None);

    let adopted = prov
        .adopt_external_appimage(&ext_bin, None, false)
        .expect("adopt");
    assert_eq!(adopted.changes[0].action, "adopt");

    prov.apply(&MutatingOp::Remove {
        pkg: "Kdenlive".to_owned(),
        delete_data: false,
    })
    .expect("remove trashes adopted appimage");
    assert!(!ext_bin.exists());
    assert!(!desktop.exists());

    let rb = prov
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback");
    assert_eq!(rb.changes[0].action, "rollback");
    assert!(
        ext_bin.is_file(),
        "rollback must restore original external path"
    );
    assert!(
        desktop.is_file(),
        "rollback must restore original desktop path"
    );
    assert!(
        !paths.appimages_dir.join("Kdenlive.AppImage").exists(),
        "rollback must not move adopted binary into managed appimages_dir"
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn external_appimage_collisions_and_info_lookup_work() {
    let base = workspace_tmp("rpmx-ext-dups");
    let home = base.join("home");
    let (d1, d2, d3) = (home.join("a/sub"), home.join("b/sub"), home.join("c/sub"));
    for d in [&d1, &d2, &d3] {
        fs::create_dir_all(d).expect("mkdir");
    }
    let (t1, t2, t3) = (
        d1.join("Dup.AppImage"),
        d2.join("Dup.AppImage"),
        d3.join("Dup.AppImage"),
    );
    for (p, l) in [(&t1, "1"), (&t2, "2"), (&t3, "3")] {
        write_elf_appimage(p, l);
    }
    let runner = ShaRunner::new();
    let prov = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: home.join(".local/share/rpmx/appimages"),
            applications_dir: home.join(".local/share/applications"),
            state: StatePaths {
                user_db: base.join("u.db"),
                system_db: base.join("s.db"),
            },
        },
        false,
        &runner,
    )
    .with_home_dir(home)
    .with_external_dirs(vec![d1, d2, d3]);
    let items = prov.list(ListFilter::Installed).expect("list dups");
    let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, vec!["Dup", "Dup#2", "Dup@sub"]);
    assert!(prov.info(&t3.to_string_lossy()).is_ok());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_launchers_and_portable_sidecar_cleanup_work() {
    let base = workspace_tmp("rpmx-ext-sidecar");
    let home = base.join("home");
    let appimages_dir = home.join(".local/share/rpmx/appimages");
    let apps_dir = home.join(".local/share/applications");
    let custom_dir = home.join("Custom");
    let (xdg_data, xdg_cache) = (home.join(".local/share"), home.join(".cache"));
    for d in [
        &appimages_dir,
        &apps_dir,
        &custom_dir,
        &xdg_data,
        &xdg_cache,
    ] {
        fs::create_dir_all(d).expect("mkdir");
    }
    let ext_ai = custom_dir.join("Custom.AppImage");
    let alt_desk = apps_dir.join("custom-alt.desktop");
    let other_apps = home.join(".local/share/empty-applications");
    fs::create_dir_all(&other_apps).expect("mkdir other apps");
    write_elf_appimage(&ext_ai, "c");
    fs::write(
        &alt_desk,
        format!(
            "[Desktop Entry]\nType=Application\nExec={}\n",
            ext_ai.display()
        ),
    )
    .expect("write alt desktop");
    let runner = ShaRunner::new();
    let state = StatePaths {
        user_db: base.join("u.db"),
        system_db: base.join("s.db"),
    };
    let prov = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: appimages_dir.clone(),
            applications_dir: apps_dir.clone(),
            state: state.clone(),
        },
        false,
        &runner,
    )
    .with_home_dir(home.clone())
    .with_external_dirs(vec![custom_dir])
    .with_xdg_dirs(Some(xdg_data.clone()), Some(xdg_cache.clone()));
    prov.adopt_external_appimage(&ext_ai, Some("AdoptedDup"), false)
        .expect("adopt");
    let prov_rm = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: appimages_dir.clone(),
            applications_dir: other_apps,
            state,
        },
        false,
        &runner,
    )
    .with_home_dir(home)
    .with_xdg_dirs(Some(xdg_data.clone()), Some(xdg_cache));
    let out = prov_rm
        .apply(&MutatingOp::Remove {
            pkg: "AdoptedDup".into(),
            delete_data: false,
        })
        .expect("rm");
    assert!(!alt_desk.exists() && out.changes.len() == 3);

    let mgd = appimages_dir.join("Side.AppImage");
    let side_desk = apps_dir.join("side-third.desktop");
    write_elf_appimage(&mgd, "side");
    fs::write(
        &side_desk,
        format!(
            "[Desktop Entry]\nType=Application\nExec={}\n",
            mgd.display()
        ),
    )
    .expect("write third desktop");
    fs::create_dir_all(appimages_dir.join("Side.AppImage.home")).expect("mkdir home sidecar");
    fs::create_dir_all(xdg_data.join("side")).expect("mkdir xdg data");
    let rm_side = prov
        .apply(&MutatingOp::Remove {
            pkg: "Side".into(),
            delete_data: true,
        })
        .expect("rm");
    assert!(!side_desk.exists() && rm_side.summary.contains("cleaned 2 user data/cache dir(s)"));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(feature = "provider-appimage", feature = "provider-tarball"))]
#[test]
fn adopt_binary_naming_symlink_and_external_dir_edges_work() {
    let base = workspace_tmp("rpmx-adopt-more");
    let home = base.join("home");
    let seq = EXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let extra_ext = base.join(format!("CustomExt-{seq}"));
    let bin_dir = home.join("outside-prefix");
    for d in [&extra_ext, &bin_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }
    let ext_ai = extra_ext.join("Solo.AppImage");
    write_elf_appimage(&ext_ai, "solo");
    let state = StatePaths {
        user_db: base.join("u.db"),
        system_db: base.join("s.db"),
    };
    let runner = ShaRunner::new();
    let paths_no_home = AdoptPaths {
        home_dir: Some(home.clone()),
        user_prefix: home.join(".local"),
        appimages_dir: home.join(".local/share/rpmx/appimages"),
        applications_dir: home.join(".local/share/applications"),
        state: state.clone(),
        external_appimage_dirs: vec![extra_ext.clone()],
    };
    assert!(plan_adopt_target_with_paths(&paths_no_home, &ext_ai, None, None, &runner).is_ok());
    let _ = fs::remove_dir_all(&extra_ext);

    let paths = AdoptPaths {
        home_dir: Some(home.clone()),
        external_appimage_dirs: Vec::new(),
        ..paths_no_home
    };
    for (fname, expected_id) in [
        ("tool.2", "tool.2"),
        ("tool.sh", "tool"),
        (".dotbin", ".dotbin"),
    ] {
        let p = bin_dir.join(fname);
        fs::write(&p, b"bin").expect("write bin");
        let res =
            apply_adopt_target_with_paths(&paths, &p, None, None, &runner).expect("adopt bin");
        assert_eq!(res.changes[0].name, expected_id);
    }
    let store = StateStore::with_paths(state.user_db, state.system_db);
    let (row, _) = store
        .find_manifest_for_source(StateScope::User, "tarball", "tool")
        .expect("find")
        .expect("manifest");
    assert_eq!(row.prefix, bin_dir.to_string_lossy());

    let dash = bin_dir.join("-bad");
    fs::write(&dash, b"x").expect("write dash");
    assert!(matches!(
        apply_adopt_target_with_paths(&paths, &dash, None, None, &runner),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        apply_adopt_target_with_paths(
            &paths,
            &bin_dir.join("tool.sh"),
            Some("different-alias"),
            None,
            &runner
        ),
        Err(BackendError::UnsupportedOp(_))
    ));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
fn record_test_tarball_manifest(
    store: &StateStore,
    scope: StateScope,
    name: &str,
    version: &str,
    prefix: &Path,
    files: &[rpmx_core::state::InstalledFileEntry],
) {
    store
        .record_tarball(
            &rpmx_core::state::InstalledTarball {
                scope,
                source: "tarball".to_owned(),
                name: name.to_owned(),
                version: version.to_owned(),
                prefix: prefix.to_string_lossy().into_owned(),
                sha256: None,
                uri: None,
                installed_at: 1,
            },
            files,
        )
        .expect("record manifest");
}

#[cfg(feature = "provider-tarball")]
#[test]
fn adopted_out_of_prefix_user_binary_round_trip_and_strict_prefix_guards() {
    let base = workspace_tmp("rpmx-adopt-oop");
    let home = base.join("home");
    let oop_dir = home.join("bin");
    fs::create_dir_all(&oop_dir).expect("mkdir ~/bin");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();

    let tool = oop_dir.join("custom-tool");
    fs::write(&tool, b"#!/bin/sh\necho oop\n").expect("write oop tool");
    apply_adopt_target_with_paths(&paths, &tool, None, None, &runner).expect("adopt oop");

    let tb_paths = TarballPaths {
        prefix: paths.user_prefix.clone(),
        state: paths.state.clone(),
    };
    let user_tb = TarballProvider::with_paths(StateScope::User, tb_paths.clone(), None, &runner)
        .with_home_dir(home.clone());
    assert!(
        user_tb
            .list(ListFilter::Installed)
            .expect("list")
            .iter()
            .any(|p| p.name == "custom-tool")
    );
    let plan = user_tb
        .plan(&MutatingOp::Remove {
            pkg: "custom-tool".to_owned(),
            delete_data: false,
        })
        .expect("plan remove oop");
    assert!(plan.summary.contains("custom-tool"));
    user_tb
        .apply(&MutatingOp::Remove {
            pkg: "custom-tool".to_owned(),
            delete_data: false,
        })
        .expect("apply remove oop");
    assert!(
        !tool.exists(),
        "out-of-prefix adopted binary must be deleted"
    );
    user_tb
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback oop");
    assert!(tool.is_file(), "rollback must restore adopted binary");

    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    let non_adopted_bin = oop_dir.join("non-adopted");
    fs::write(&non_adopted_bin, b"bin").expect("write non-adopted");
    record_test_tarball_manifest(
        &store,
        StateScope::User,
        "non-adopted",
        "1.0.0",
        &oop_dir,
        &[rpmx_core::state::InstalledFileEntry {
            path: non_adopted_bin.to_string_lossy().into_owned(),
            sha256: "a".repeat(64),
        }],
    );
    assert!(matches!(
        user_tb.plan(&MutatingOp::Remove {
            pkg: "non-adopted".to_owned(),
            delete_data: false,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));

    let sys_tb = TarballProvider::with_paths(StateScope::System, tb_paths, None, &runner)
        .with_home_dir(home.clone());
    record_test_tarball_manifest(
        &store,
        StateScope::System,
        "sys-oop",
        "adopted",
        &oop_dir,
        &[],
    );
    assert!(matches!(
        sys_tb.plan(&MutatingOp::Remove {
            pkg: "sys-oop".to_owned(),
            delete_data: false,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    let gh_name_err = plan_adopt_target_with_paths(&paths, &tool, Some("c"), Some("o/r"), &runner);
    assert!(matches!(gh_name_err, Err(BackendError::UnsupportedOp(_))));
    let real_pfx = home.join("real-pfx");
    let sym_pfx = home.join("sym-pfx");
    fs::create_dir_all(real_pfx.join("bin")).expect("mkdir real pfx");
    let sym_tool = real_pfx.join("bin/symtool");
    fs::write(&sym_tool, b"#!/bin/sh\necho sym\n").expect("write symtool");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_pfx, &sym_pfx).expect("symlink prefix");
    let mut sym_paths = build_adopt_paths(&base, &home);
    sym_paths.user_prefix = sym_pfx.clone();
    apply_adopt_target_with_paths(&sym_paths, &sym_tool, None, None, &runner).expect("sym prefix");
    let (sym_row, _) = store
        .find_manifest_for_source(StateScope::User, "tarball", "symtool")
        .expect("find symtool")
        .expect("symtool manifest");
    assert_eq!(sym_row.prefix, sym_pfx.to_string_lossy());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
fn test_adopted_appimage_provider<'a>(
    paths: &rpmx_core::source::AdoptPaths,
    home: &Path,
    runner: &'a ShaRunner,
) -> AppImageProvider<'a> {
    AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: paths.appimages_dir.clone(),
            applications_dir: paths.applications_dir.clone(),
            state: paths.state.clone(),
        },
        false,
        runner,
    )
    .with_home_dir(home.to_path_buf())
    .with_xdg_dirs(Some(home.join(".local/share")), Some(home.join(".cache")))
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopted_appimage_skips_retargeted_desktop() {
    let base = workspace_tmp("rpmx-ai-m1-retarget");
    let home = base.join("home");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();
    let old_ai = home.join("Apps/OldTool.AppImage");
    let new_ai = home.join("Apps/NewTool.AppImage");
    write_elf_appimage(&old_ai, "old");
    write_elf_appimage(&new_ai, "new");
    fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
    let desktop_a = paths.applications_dir.join("oldtool.desktop");
    fs::write(
        &desktop_a,
        format!(
            "[Desktop Entry]\nType=Application\nExec={}\n",
            old_ai.display()
        ),
    )
    .expect("write desk a");
    apply_adopt_target_with_paths(&paths, &old_ai, None, None, &runner).expect("adopt old");
    fs::write(
        &desktop_a,
        format!(
            "[Desktop Entry]\nType=Application\nExec={}\n",
            new_ai.display()
        ),
    )
    .expect("retarget desk a");

    let provider = test_adopted_appimage_provider(&paths, &home, &runner);
    provider
        .apply(&MutatingOp::Remove {
            pkg: "OldTool".to_owned(),
            delete_data: false,
        })
        .expect("remove OldTool");
    assert!(!old_ai.exists());
    assert!(
        desktop_a.is_file(),
        "retargeted .desktop must NOT be trashed when removing old AppImage"
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_install_rejects_collision_with_adopted_appimage_id() {
    let base = workspace_tmp("rpmx-ai-adopted-collision");
    let home = base.join("home");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();
    let ext_ai = home.join("Apps/CollisionTool.AppImage");
    let staged_ai = base.join("download/CollisionTool.AppImage");
    write_elf_appimage(&ext_ai, "adopted");
    write_elf_appimage(&staged_ai, "fresh");
    fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
    apply_adopt_target_with_paths(&paths, &ext_ai, None, None, &runner).expect("adopt");

    let provider = test_adopted_appimage_provider(&paths, &home, &runner);
    let install_op = MutatingOp::Install {
        target: staged_ai.to_string_lossy().into_owned(),
    };
    assert!(matches!(
        provider.plan(&install_op),
        Err(BackendError::UnsupportedOp(msg)) if msg.contains("adopted AppImage")
    ));
    assert!(matches!(
        provider.apply(&install_op),
        Err(BackendError::UnsupportedOp(msg)) if msg.contains("adopted AppImage")
    ));
    let other_ai = base.join("download/OtherTool.AppImage");
    write_elf_appimage(&other_ai, "other");
    let other_plan = provider
        .plan(&MutatingOp::Install {
            target: other_ai.to_string_lossy().into_owned(),
        })
        .expect("unrelated appimage install must not collide with adopted CollisionTool");
    assert_eq!(other_plan.changes[0].name, "OtherTool");

    let installed = provider.list(ListFilter::Installed).expect("list");
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].name, "CollisionTool");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopted_appimage_multi_launcher_and_missing_apps_dir_rollback() {
    let base = workspace_tmp("rpmx-ai-m1-multi");
    let home = base.join("home");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();
    fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
    let provider = test_adopted_appimage_provider(&paths, &home, &runner);
    let multi_ai = home.join("Apps/MultiTool.AppImage");
    write_elf_appimage(&multi_ai, "multi");
    let desk_1 = paths.applications_dir.join("multi-1.desktop");
    let desk_2 = paths.applications_dir.join("multi-2.desktop");
    let desktop_dir = home.join("Desktop");
    fs::create_dir_all(&desktop_dir).expect("mkdir ~/Desktop");
    let desk_out = desktop_dir.join("multi-out.desktop");
    for d in [&desk_1, &desk_2, &desk_out] {
        fs::write(
            d,
            format!(
                "[Desktop Entry]\nType=Application\nExec={}\n",
                multi_ai.display()
            ),
        )
        .expect("write desk");
    }
    apply_adopt_target_with_paths(&paths, &multi_ai, None, None, &runner).expect("adopt multi");
    // Record desk_out inside manifest as an extra adopted launcher outside applications_dir
    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    let (row, mut files) = store
        .find_manifest_for_source(StateScope::User, "appimage", "MultiTool")
        .expect("find")
        .expect("manifest");
    files.push(rpmx_core::state::InstalledFileEntry {
        path: desk_out.to_string_lossy().into_owned(),
        sha256: "a".repeat(64),
    });
    store
        .record_tarball(&row, &files)
        .expect("add extra launcher");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "MultiTool".to_owned(),
            delete_data: false,
        })
        .expect("remove multi");
    assert!(!multi_ai.exists() && !desk_1.exists() && !desk_2.exists() && !desk_out.exists());

    // Delete applications_dir completely before rollback to test missing applications_dir recovery
    fs::remove_dir_all(&paths.applications_dir).expect("rm applications_dir");
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback with missing applications_dir and multiple launchers");
    assert!(multi_ai.is_file());
    assert!(desk_1.is_file());
    assert!(desk_2.is_file());
    assert!(desk_out.is_file());
    let (restored_row, restored_files) = store
        .find_manifest_for_source(StateScope::User, "appimage", "MultiTool")
        .expect("find restored")
        .expect("restored manifest must persist after rollback");
    assert_eq!(restored_row.version, "adopted");
    assert!(
        restored_files
            .iter()
            .any(|f| Path::new(&f.path) == desk_out)
    );
    provider
        .apply(&MutatingOp::Remove {
            pkg: "MultiTool".to_owned(),
            delete_data: false,
        })
        .expect("re-remove rolled-back adopted appimage");
    assert!(!multi_ai.exists() && !desk_out.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn managed_appimage_custom_launcher_rollback_preserves_custom_path() {
    let base = workspace_tmp("rpmx-ai-managed-custom-desk");
    let home = base.join("home");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();
    let provider = test_adopted_appimage_provider(&paths, &home, &runner).with_desktop_entry(false);
    let staged_ai = base.join("download/CustomDesk.AppImage");
    write_elf_appimage(&staged_ai, "custom-desk");
    provider
        .apply(&MutatingOp::Install {
            target: staged_ai.to_string_lossy().into_owned(),
        })
        .expect("install managed appimage without default desktop");

    let managed_bin = paths.appimages_dir.join("CustomDesk.AppImage");
    let default_desk = paths
        .applications_dir
        .join("rpmx-appimage-CustomDesk.desktop");
    let custom_desk = paths.applications_dir.join("custom-foo.desktop");
    assert!(managed_bin.is_file() && !default_desk.exists());
    fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
    fs::write(
        &custom_desk,
        format!(
            "[Desktop Entry]\nType=Application\nExec={}\n",
            managed_bin.display()
        ),
    )
    .expect("write custom launcher");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "CustomDesk".to_owned(),
            delete_data: false,
        })
        .expect("remove managed appimage");
    assert!(!managed_bin.exists() && !custom_desk.exists());

    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback managed appimage");
    assert!(managed_bin.is_file());
    assert!(custom_desk.is_file());
    assert!(!default_desk.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopted_appimage_rollback_rejects_id_collision_with_managed_install() {
    let base = workspace_tmp("rpmx-ai-rollback-id-collision");
    let home = base.join("home");
    let paths = build_adopt_paths(&base, &home);
    let runner = ShaRunner::new();
    let ext_ai = home.join("Apps/DupTool.AppImage");
    let staged_ai = base.join("download/DupTool.AppImage");
    write_elf_appimage(&ext_ai, "adopted-v1");
    write_elf_appimage(&staged_ai, "managed-v2");
    fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
    apply_adopt_target_with_paths(&paths, &ext_ai, None, None, &runner).expect("adopt DupTool");

    let provider = test_adopted_appimage_provider(&paths, &home, &runner);
    provider
        .apply(&MutatingOp::Remove {
            pkg: "DupTool".to_owned(),
            delete_data: false,
        })
        .expect("remove adopted DupTool");
    assert!(!ext_ai.exists());

    provider
        .apply(&MutatingOp::Install {
            target: staged_ai.to_string_lossy().into_owned(),
        })
        .expect("install managed DupTool after removal");

    let rollback = MutatingOp::Rollback { tx_id: None };
    assert!(matches!(
        provider.plan(&rollback),
        Err(BackendError::UnsupportedOp(msg)) if msg.contains("cannot roll back `DupTool`")
    ));
    assert!(matches!(
        provider.apply(&rollback),
        Err(BackendError::UnsupportedOp(msg)) if msg.contains("cannot roll back `DupTool`")
    ));
    assert!(!ext_ai.exists());
    let installed = provider.list(ListFilter::Installed).expect("list");
    assert_eq!(installed.len(), 1);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopt_paths_with_appimage_dir_config_detects_custom_managed_collision() {
    let p_env = AdoptPaths::from_env_with(|k| {
        (k == "RPMX_EXTERNAL_APPIMAGE_DIRS").then(|| "/tmp/e".into())
    });
    assert_eq!(p_env.external_appimage_dirs, vec![PathBuf::from("/tmp/e")]);
    assert_eq!(
        AdoptPaths::from_env_with(|_| None)
            .external_appimage_dirs
            .len(),
        0
    );
    for (cfg, ev, exp) in [
        (Some("/cfg/ai"), None, PathBuf::from("/cfg/ai")),
        (Some(" /cfg/ai "), Some(""), PathBuf::from("/cfg/ai")),
        (
            Some("/cfg/ai"),
            Some("/env/ai"),
            p_env.appimages_dir.clone(),
        ),
        (Some("   "), None, p_env.appimages_dir.clone()),
    ] {
        assert_eq!(
            p_env
                .clone()
                .with_appimage_dir_config_with(cfg, |_| ev.map(Into::into))
                .appimages_dir,
            exp
        );
    }

    let base = workspace_tmp("rpmx-adopt-custom-dir");
    let home = base.join("home");
    let custom_dir = base.join("custom-managed-appimages");
    fs::create_dir_all(&custom_dir).expect("mkdir custom managed dir");
    write_elf_appimage(&custom_dir.join("Foo.AppImage"), "managed");
    let ext_ai = home.join("Apps/Foo.AppImage");
    write_elf_appimage(&ext_ai, "external");

    let runner = ShaRunner::new();
    let paths = build_adopt_paths(&base, &home)
        .with_appimage_dir_config_with(Some(&custom_dir.to_string_lossy()), |_| None);
    assert_eq!(paths.appimages_dir, custom_dir);
    let plan_err = plan_adopt_target_with_paths(&paths, &ext_ai, None, None, &runner)
        .expect_err("plan must reject collision in config.appimage.dir");
    assert!(matches!(plan_err, BackendError::UnsupportedOp(_)));
    let apply_err = apply_adopt_target_with_paths(&paths, &ext_ai, None, None, &runner)
        .expect_err("apply must reject collision in config.appimage.dir");
    assert!(matches!(apply_err, BackendError::UnsupportedOp(_)));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
fn build_tarball_upgrade_archive(
    stage_parent: &Path,
    dir_name: &str,
    bin_name: &str,
    archive_path: &Path,
) -> String {
    let bin_path = stage_parent.join(dir_name).join("bin").join(bin_name);
    fs::create_dir_all(bin_path.parent().unwrap()).expect("mkdir bin");
    fs::write(&bin_path, b"#!/bin/sh\necho upgraded\n").expect("write bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let sys = SystemRunner::default();
    let tar_out = sys
        .run(&CommandRequest {
            program: "tar".to_owned(),
            args: vec![
                "-czf".to_owned(),
                archive_path.to_string_lossy().into_owned(),
                "-C".to_owned(),
                stage_parent.to_string_lossy().into_owned(),
                dir_name.to_owned(),
            ],
            elevate: false,
        })
        .expect("tar -czf");
    assert_eq!(tar_out.exit_code, 0, "{}", tar_out.stderr);
    let sha_out = sys
        .run(&CommandRequest {
            program: "sha256sum".to_owned(),
            args: vec![archive_path.to_string_lossy().into_owned()],
            elevate: false,
        })
        .expect("sha256sum");
    assert_eq!(sha_out.exit_code, 0);
    sha_out
        .stdout
        .split_whitespace()
        .next()
        .expect("sha")
        .to_owned()
}

#[cfg(feature = "provider-tarball")]
#[test]
fn adopted_out_of_prefix_tarball_upgrade_migrates_and_preserves_mismatch_guard() {
    let base = workspace_tmp("rpmx-adopt-tb-upgrade");
    let home = base.join("home");
    let oop_bin_dir = home.join("bin");
    fs::create_dir_all(&oop_bin_dir).expect("mkdir ~/bin");
    let paths = build_adopt_paths(&base, &home);
    let sys = SystemRunner::default();

    let local_old = oop_bin_dir.join("localrg");
    fs::write(&local_old, b"#!/bin/sh\necho old-local\n").expect("write old local");
    apply_adopt_target_with_paths(&paths, &local_old, None, None, &sys).expect("adopt localrg");
    let tar_tb = base.join("localrg.tar.gz");
    let _ = build_tarball_upgrade_archive(&base.join("st-tb"), "localrg-2.0", "localrg", &tar_tb);
    let tb_paths = TarballPaths {
        prefix: paths.user_prefix.clone(),
        state: paths.state.clone(),
    };
    let tb =
        TarballProvider::with_paths(StateScope::User, tb_paths, None, &sys).with_home_dir(home);
    tb.apply(&MutatingOp::Install {
        target: tar_tb.to_string_lossy().into_owned(),
    })
    .expect("upgrade out-of-prefix adopted tarball");
    assert!(!local_old.exists());
    assert!(paths.user_prefix.join("bin/localrg").is_file());

    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    record_test_tarball_manifest(
        &store,
        StateScope::User,
        "mismatchpkg",
        "1.0.0",
        &oop_bin_dir,
        &[],
    );
    let tar_mm = base.join("mismatchpkg.tar.gz");
    let _ = build_tarball_upgrade_archive(&base.join("st-mm"), "mismatchpkg-2.0", "mmbin", &tar_mm);
    assert!(matches!(
        tb.apply(&MutatingOp::Install {
            target: tar_mm.to_string_lossy().into_owned(),
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(feature = "provider-tarball", feature = "provider-github-releases"))]
struct GhUpgradeRunner {
    archive: PathBuf,
    release_json: String,
    sys: SystemRunner,
}

#[cfg(all(feature = "provider-tarball", feature = "provider-github-releases"))]
impl CommandRunner for GhUpgradeRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        if req.program == "curl" {
            if let Some(pos) = req.args.iter().position(|a| a == "-o")
                && let Some(dest) = req.args.get(pos + 1)
            {
                fs::copy(&self.archive, dest).expect("copy archive");
            }
            return Ok(CommandOutput {
                exit_code: 0,
                stdout: self.release_json.clone(),
                stderr: String::new(),
            });
        }
        self.sys.run(req)
    }
}

#[cfg(all(feature = "provider-tarball", feature = "provider-github-releases"))]
#[test]
fn adopted_out_of_prefix_github_binary_upgrades_and_rolls_back() {
    let seq = EXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "rpmx-adopt-gh-upgrade-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("mkdir tmp base");
    let home = base.join("home");
    let oop_bin_dir = home.join("bin");
    fs::create_dir_all(&oop_bin_dir).expect("mkdir ~/bin");
    let paths = build_adopt_paths(&base, &home);
    let sys = SystemRunner::default();
    let gh_old = oop_bin_dir.join("rg");
    fs::write(&gh_old, b"#!/bin/sh\necho old-gh\n").expect("write old gh");
    apply_adopt_target_with_paths(&paths, &gh_old, None, Some("owner/rg"), &sys)
        .expect("adopt out-of-prefix github binary");

    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    };
    let gh_tar = base.join(format!("rg-14.2-{arch_tag}.tar.gz"));
    let gh_sha = build_tarball_upgrade_archive(&base.join("st-gh"), "rg-14.2", "rg", &gh_tar);
    let rel_json = format!(
        r#"{{"tag_name":"v14.2.0","assets":[{{"name":"rg-14.2-{arch_tag}.tar.gz","browser_download_url":"https://github.com/owner/rg/releases/download/v14.2.0/rg-14.2-{arch_tag}.tar.gz"}}]}}"#
    );
    let gh_runner = GhUpgradeRunner {
        archive: gh_tar,
        release_json: rel_json,
        sys: SystemRunner::default(),
    };
    let gh_paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: paths.user_prefix.clone(),
            state: paths.state.clone(),
        },
        appimages_dir: paths.appimages_dir.clone(),
        applications_dir: paths.applications_dir.clone(),
    };
    let gh =
        GithubReleasesProvider::with_paths(gh_paths, Some(gh_sha), &gh_runner).with_home_dir(home);
    gh.apply(&MutatingOp::Install {
        target: "owner/rg".to_owned(),
    })
    .expect("upgrade adopted out-of-prefix github release");
    assert!(!gh_old.exists() && paths.user_prefix.join("bin/rg").is_file());
    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    let (row, files) = store
        .find_manifest_for_source(StateScope::User, "github-releases", "owner/rg")
        .expect("find updated gh")
        .expect("gh manifest");
    assert_eq!(row.version, "v14.2.0");
    assert!(
        files
            .iter()
            .any(|f| Path::new(&f.path) == paths.user_prefix.join("bin/rg"))
    );
    gh.apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback migrated github release");
    assert!(gh_old.is_file() && !paths.user_prefix.join("bin/rg").exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn tarball_owned_appimage_is_excluded_from_external_discovery_and_adoption() {
    let seq = EXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base =
        std::env::temp_dir().join(format!("rpmx-tarball-excl-ai-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let local_bin = home.join(".local/bin");
    let scan_dir = home.join("AppImages");
    fs::create_dir_all(&local_bin).expect("mkdir local/bin");
    fs::create_dir_all(&scan_dir).expect("mkdir scan_dir");

    let tb_local = local_bin.join("TarOwned.AppImage");
    let tb_scan = scan_dir.join("TarScan.AppImage");
    let other_ext = scan_dir.join("FreeExt.AppImage");
    for (idx, f) in [&tb_local, &tb_scan, &other_ext].iter().enumerate() {
        write_elf_appimage(f, &format!("tb-{idx}"));
    }

    let paths = build_adopt_paths(&base, &home);
    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    store
        .record_tarball(
            &InstalledTarball {
                scope: StateScope::User,
                source: "tarball".to_owned(),
                name: "tar-app".to_owned(),
                version: "1.0.0".to_owned(),
                prefix: home.join(".local").to_string_lossy().into_owned(),
                sha256: Some("a".repeat(64)),
                uri: None,
                installed_at: 1,
            },
            &[
                InstalledFileEntry {
                    path: tb_local.to_string_lossy().into_owned(),
                    sha256: "a".repeat(64),
                },
                InstalledFileEntry {
                    path: tb_scan.to_string_lossy().into_owned(),
                    sha256: "b".repeat(64),
                },
            ],
        )
        .expect("record tarball manifest");

    let sys = SystemRunner::default();
    let provider = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: paths.appimages_dir.clone(),
            applications_dir: paths.applications_dir.clone(),
            state: paths.state.clone(),
        },
        false,
        &sys,
    )
    .with_home_dir(home);
    let discovered = provider
        .discover_external_appimages()
        .expect("discover external appimages");
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, "FreeExt");

    for owned in [&tb_local, &tb_scan] {
        let plan_err = plan_adopt_target_with_paths(&paths, owned, None, None, &sys)
            .expect_err("plan adopt must reject tarball-owned AppImage");
        assert!(matches!(plan_err, BackendError::UnsupportedOp(_)));
        let apply_err = apply_adopt_target_with_paths(&paths, owned, None, None, &sys)
            .expect_err("apply adopt must reject tarball-owned AppImage");
        assert!(matches!(apply_err, BackendError::UnsupportedOp(_)));
    }
    assert!(
        store
            .list_manifest_files_for_source(StateScope::User, "bad\0src")
            .is_err()
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn tarball_ownership_corrupt_system_db_is_non_fatal_for_discovery_and_adoption() {
    let seq = EXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "rpmx-tarball-corrupt-sysdb-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let scan_dir = home.join("AppImages");
    fs::create_dir_all(&scan_dir).expect("mkdir scan_dir");

    let user_owned = scan_dir.join("UserTar.AppImage");
    let unrelated = scan_dir.join("Unrelated.AppImage");
    write_elf_appimage(&user_owned, "u-tar");
    write_elf_appimage(&unrelated, "unrelated");

    let paths = build_adopt_paths(&base, &home);
    fs::create_dir_all(paths.state.system_db.parent().expect("sysdb parent"))
        .expect("mkdir sysdb parent");
    fs::write(&paths.state.system_db, b"not-a-valid-sqlite-database").expect("corrupt sysdb");

    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());
    store
        .record_tarball(
            &InstalledTarball {
                scope: StateScope::User,
                source: "tarball".to_owned(),
                name: "user-tar".to_owned(),
                version: "1.0.0".to_owned(),
                prefix: scan_dir.to_string_lossy().into_owned(),
                sha256: Some("c".repeat(64)),
                uri: None,
                installed_at: 1,
            },
            &[InstalledFileEntry {
                path: user_owned.to_string_lossy().into_owned(),
                sha256: "c".repeat(64),
            }],
        )
        .expect("record user tarball");

    let sys = SystemRunner::default();
    let provider = AppImageProvider::with_paths(
        AppImagePaths {
            appimages_dir: paths.appimages_dir.clone(),
            applications_dir: paths.applications_dir.clone(),
            state: paths.state.clone(),
        },
        false,
        &sys,
    )
    .with_home_dir(home);
    let discovered = provider
        .discover_external_appimages()
        .expect("corrupt system DB must not break external discovery");
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, "Unrelated");

    let adopted = apply_adopt_target_with_paths(&paths, &unrelated, None, None, &sys)
        .expect("corrupt system DB must not break adopting unrelated AppImage");
    assert!(adopted.summary.contains("Unrelated"));
    let _ = fs::remove_dir_all(&base);
}
