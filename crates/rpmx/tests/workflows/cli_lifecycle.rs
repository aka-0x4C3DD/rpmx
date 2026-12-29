use super::*;

#[cfg(feature = "provider-appimage")]
fn write_fake_elf_appimage(path: &Path, label: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir appimage parent");
    }
    let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    bytes.extend_from_slice(label.as_bytes());
    fs::write(path, bytes).expect("write fake ELF AppImage");
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn write_passthrough_sha256sum(mock: &MockEnv) {
    mock.write_script(
        "sha256sum",
        r#"
if [ -x /usr/bin/sha256sum ]; then
  exec /usr/bin/sha256sum "$@"
fi
echo "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  $1"
"#,
    );
}

#[cfg(feature = "provider-appimage")]
struct ExternalMetaEnv {
    home: PathBuf,
    ext_dir: PathBuf,
    appimages_dir: PathBuf,
    launchers_dir: PathBuf,
    db_path: PathBuf,
    cfg_path: PathBuf,
    ext_bin: PathBuf,
    desktop_file: PathBuf,
}

#[cfg(feature = "provider-appimage")]
fn setup_external_meta_env(mock: &MockEnv) -> ExternalMetaEnv {
    mock.write_script(
        "dnf5",
        r#"
case "$*" in
  *"list --installed"*)
    echo "systemd.x86_64 256.8-1.fc41 @System"
    echo "glibc.x86_64 2.40-1.fc41 @System"
    echo "ripgrep.x86_64 14.1.1-1.fc41 @updates"
    echo "bat.x86_64 0.24.0-1.fc41 @updates"
    ;;
  *"repoquery --userinstalled"*)
    printf 'ripgrep\nbat.x86_64\n'
    ;;
esac
exit 0
"#,
    );
    let home = mock.dir.join("home");
    let ext_dir = home.join("Downloads");
    let appimages_dir = mock.dir.join("appimages");
    let launchers_dir = home.join(".local/share/applications");
    fs::create_dir_all(&launchers_dir).unwrap();
    let ext_bin = ext_dir.join("Obsidian-1.7.7.AppImage");
    write_fake_elf_appimage(&ext_bin, "obsidian");
    let desktop_file = launchers_dir.join("obsidian.desktop");
    fs::write(
        &desktop_file,
        format!(
            "[Desktop Entry]\nType=Application\nName=Obsidian\nExec=\"{}\" --no-sandbox\n",
            ext_bin.display()
        ),
    )
    .unwrap();
    let db_path = mock.dir.join("user-state.db");
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"appimage\"]\n",
    )
    .unwrap();
    ExternalMetaEnv {
        home,
        ext_dir,
        appimages_dir,
        launchers_dir,
        db_path,
        cfg_path,
        ext_bin,
        desktop_file,
    }
}

#[cfg(feature = "provider-appimage")]
fn run_meta_list(
    mock: &MockEnv,
    fx: &ExternalMetaEnv,
    format: &str,
    assume_root: &str,
) -> std::process::Output {
    let home_val = fx.home.to_string_lossy().into_owned();
    let ext_val = fx.ext_dir.to_string_lossy().into_owned();
    let managed_val = fx.appimages_dir.to_string_lossy().into_owned();
    let launchers_val = fx.launchers_dir.to_string_lossy().into_owned();
    let db_val = fx.db_path.to_string_lossy().into_owned();
    let cfg_val = fx.cfg_path.to_string_lossy().into_owned();
    run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_ASSUME_ROOT", assume_root),
            ("RPMX_CONFIG", &cfg_val),
            ("HOME", &home_val),
            ("RPMX_EXTERNAL_APPIMAGE_DIRS", &ext_val),
            ("RPMX_APPIMAGE_DIR", &managed_val),
            ("RPMX_APPLICATIONS_DIR", &launchers_val),
            ("RPMX_USER_STATE_DB", &db_val),
        ],
        &["--output", format, "list", "--installed", "--include-meta"],
    )
}

#[test]
fn list_installed_without_include_meta_emits_only_package_items() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
case "$1" in
  list)
    echo "systemd.x86_64 256.8-1.fc41 @System"
    echo "ripgrep.x86_64 14.1.1-1.fc41 @updates"
    ;;
esac
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "[sources]\nenabled = [\"native\"]\n").unwrap();
    let cfg_val = cfg_path.to_string_lossy().into_owned();

    let bare = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_val)],
        &["--output", "json", "list", "--installed"],
    );
    assert_eq!(bare.status.code(), Some(0));
    let events = parse_ndjson(&bare.stdout);
    let items: Vec<&Value> = events.iter().filter(|e| e["type"] == "item").collect();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|e| e["kind"] == "package"));

    for bad_args in [
        &["--output", "json", "list", "--include-meta"][..],
        &["--output", "json", "list", "--updates", "--include-meta"][..],
        &[
            "--output",
            "json",
            "list",
            "--installed",
            "--updates",
            "--include-meta",
        ][..],
    ] {
        let out = run_rpmx(
            &mock.dir,
            &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_val)],
            bad_args,
        );
        assert_eq!(out.status.code(), Some(2));
    }
}

#[cfg(feature = "provider-appimage")]
#[test]
fn list_installed_include_meta_emits_user_protected_and_external_appimages() {
    let mock = MockEnv::new("fedora-41-workstation");
    let fx = setup_external_meta_env(&mock);

    let out = run_meta_list(&mock, &fx, "json", "0");
    assert_eq!(out.status.code(), Some(0));
    let events = parse_ndjson(&out.stdout);
    let items: Vec<&Value> = events.iter().filter(|e| e["type"] == "item").collect();
    assert_eq!(items.last().unwrap()["kind"], "installed-meta");
    assert!(
        items[..items.len() - 1]
            .iter()
            .all(|e| e["kind"] == "package")
    );
    let meta = &items.last().unwrap()["data"];
    assert_eq!(meta["user_installed_known"], true);
    assert_eq!(
        meta["user_installed_native"],
        serde_json::json!(["bat", "ripgrep"])
    );
    assert_eq!(
        meta["protected_native"],
        serde_json::json!(["glibc", "systemd"])
    );
    assert_eq!(meta["ostree_overrides"], Value::Null);
    let exts = meta["external_appimages"].as_array().unwrap();
    assert_eq!(exts.len(), 1);
    assert_eq!(exts[0]["id"], "Obsidian-1.7.7");
    assert_eq!(
        exts[0]["binary_path"],
        fx.ext_bin.to_string_lossy().as_ref()
    );
    assert_eq!(
        exts[0]["desktop_paths"],
        serde_json::json!([fx.desktop_file.to_string_lossy()])
    );

    let root_out = run_meta_list(&mock, &fx, "json", "1");
    assert_eq!(root_out.status.code(), Some(0));
    let root_events = parse_ndjson(&root_out.stdout);
    let root_meta = root_events
        .iter()
        .find(|e| e["kind"] == "installed-meta")
        .expect("installed-meta item");
    assert_eq!(
        root_meta["data"]["external_appimages"],
        serde_json::json!([])
    );

    let text_out = run_meta_list(&mock, &fx, "text", "0");
    assert_eq!(text_out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("External AppImages (1):"));
    assert!(text.contains("Obsidian-1.7.7"));

    // Explicit `--system` and disabled `appimage` omit external AppImage discovery.
    let home_val = fx.home.to_string_lossy().into_owned();
    let ext_val = fx.ext_dir.to_string_lossy().into_owned();
    let managed_val = fx.appimages_dir.to_string_lossy().into_owned();
    let launchers_val = fx.launchers_dir.to_string_lossy().into_owned();
    let db_val = fx.db_path.to_string_lossy().into_owned();
    let cfg_val = fx.cfg_path.to_string_lossy().into_owned();
    let no_ai_cfg = mock.dir.join("no-ai.toml");
    fs::write(&no_ai_cfg, "[sources]\nenabled = [\"native\"]\n").unwrap();
    let no_ai_s = no_ai_cfg.to_string_lossy().into_owned();
    for (cfg_arg, extra_arg) in [
        (cfg_val.as_str(), Some("--system")),
        (no_ai_s.as_str(), None),
    ] {
        let mut argv = vec!["--output", "json"];
        if let Some(flag) = extra_arg {
            argv.push(flag);
        }
        argv.extend(["list", "--installed", "--include-meta"]);
        let out = run_rpmx(
            &mock.dir,
            &[
                ("RPMX_OSTREE_BOOTED", "0"),
                ("RPMX_ASSUME_ROOT", "0"),
                ("RPMX_CONFIG", cfg_arg),
                ("HOME", &home_val),
                ("RPMX_EXTERNAL_APPIMAGE_DIRS", &ext_val),
                ("RPMX_APPIMAGE_DIR", &managed_val),
                ("RPMX_APPLICATIONS_DIR", &launchers_val),
                ("RPMX_USER_STATE_DB", &db_val),
            ],
            &argv,
        );
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            parse_ndjson(&out.stdout)
                .iter()
                .find(|e| e["kind"] == "installed-meta")
                .unwrap()["data"]["external_appimages"],
            serde_json::json!([])
        );
    }
}

#[test]
fn list_installed_include_meta_includes_ostree_overrides_on_silverblue() {
    let mock = MockEnv::new("fedora-41-silverblue");
    mock.write_script(
        "rpm-ostree",
        r#"
if [ "$1" = "status" ] && [ "$2" = "--json" ]; then
  cat <<'EOF'
{
  "deployments": [
    {
      "id": "dep-staged",
      "version": "41.20250102.0",
      "booted": false,
      "staged": true,
      "requested-packages": ["vim", "nano"],
      "base-removals": ["firefox"]
    },
    {
      "id": "dep-booted",
      "version": "41.20250101.0",
      "booted": true,
      "staged": false,
      "requested-packages": ["vim"],
      "requested-local-packages": [],
      "requested-local-fileoverride-packages": [],
      "base-removals": ["firefox"],
      "base-local-replacements": ["mesa-custom"],
      "base-remote-replacements": []
    },
    {
      "id": "dep-rollback",
      "version": "41.20241230.0",
      "booted": false,
      "staged": false
    }
  ]
}
EOF
  exit 0
fi
exit 0
"#,
    );
    mock.write_script(
        "rpm",
        r#"
if [ "$1" = "-qa" ]; then
  printf 'systemd\t256.8-1.fc41\tSystem and Service Manager\nbash\t5.2-1.fc41\tGNU Bourne Again shell\n'
  exit 0
fi
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "[sources]\nenabled = [\"native\"]\n").unwrap();
    let cfg_val = cfg_path.to_string_lossy().into_owned();

    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1"), ("RPMX_CONFIG", &cfg_val)],
        &["--output", "json", "list", "--installed", "--include-meta"],
    );
    assert_eq!(out.status.code(), Some(0));
    let events = parse_ndjson(&out.stdout);
    let meta = &events
        .iter()
        .find(|e| e["kind"] == "installed-meta")
        .expect("installed-meta")["data"];
    assert_eq!(meta["user_installed_known"], false);
    assert_eq!(meta["user_installed_native"], serde_json::json!([]));
    assert_eq!(
        meta["protected_native"],
        serde_json::json!(["bash", "systemd"])
    );
    let ov = &meta["ostree_overrides"];
    assert_eq!(ov["layered_packages"], serde_json::json!(["vim"]));
    assert_eq!(ov["base_removals"], serde_json::json!(["firefox"]));
    assert_eq!(
        ov["base_local_replacements"],
        serde_json::json!(["mesa-custom"])
    );
    assert_eq!(ov["staged_pending"], true);
    assert_eq!(ov["rollback_available"], true);
}

fn setup_batch_remove_mock(mock: &MockEnv) -> String {
    mock.write_script(
        "dnf5",
        r#"
echo "$@" >> "$(dirname "$0")/dnf5.log"
case "$*" in
  *"info -q ripgrep"*) printf 'Name : ripgrep\nVersion : 14.1.1\n'; exit 0 ;;
  *"info -q bat"*) printf 'Name : bat\nVersion : 0.24.0\n'; exit 0 ;;
  *"info -q"*) exit 1 ;;
  *"remove --assumeno"*"cascade-bad"*)
    printf 'Removing:\n cascade-bad x86_64 1.0-1 updates 1 M\nRemoving dependent packages:\n gnome-shell x86_64 47.0-1 updates 12 M\nOperation aborted.\n'
    exit 1
    ;;
  *"remove --assumeno"*)
    printf 'Removing:\n ripgrep x86_64 14.1.1-1 updates 4 M\n bat x86_64 0.24.0-1 updates 2 M\nTransaction Summary\nRemove 2 Packages\nFreed space: 6.0 M\nOperation aborted.\n'
    exit 1
    ;;
esac
exit 0
"#,
    );
    mock.write_script(
        "pkexec",
        "echo \"$@\" >> \"$(dirname \"$0\")/pkexec.log\"\nexec \"$@\"\n",
    );
    #[cfg(feature = "provider-flatpak")]
    mock.write_script(
        "flatpak",
        r#"
echo "$@" >> "$(dirname "$0")/flatpak.log"
case "$*" in
  *" info org.example.One"*) printf 'ID: org.example.One\nVersion: 1.0\nOrigin: flathub\n'; exit 0 ;;
  *" info org.example.Two"*) printf 'ID: org.example.Two\nVersion: 2.0\nOrigin: flathub\n'; exit 0 ;;
  *" info "*) exit 1 ;;
  *" list --app"*)
    printf 'org.example.One\tOne\t1.0\tflathub\tFirst app\n'
    printf 'org.example.Two\tTwo\t2.0\tflathub\tSecond app\n'
    exit 0
    ;;
esac
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"flatpak\"]\n",
    )
    .unwrap();
    cfg_path.to_string_lossy().into_owned()
}

#[test]
fn batch_remove_covers_native_protection_and_worker_rejection() {
    let mock = MockEnv::new("fedora-41-workstation");
    let cfg_val = setup_batch_remove_mock(&mock);
    let env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_val.as_str()),
    ];

    let plan = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "remove", "ripgrep", "bat"],
    );
    assert_eq!(plan.status.code(), Some(10));
    let p_events = parse_ndjson(&plan.stdout);
    assert_eq!(p_events[1]["type"], "confirm-required");
    assert_eq!(p_events[1]["action"], "remove");
    assert_eq!(p_events[1]["source"], "native");
    assert_eq!(p_events[1]["requires_elevation"], true);
    assert_eq!(p_events[1]["changes"].as_array().unwrap().len(), 2);

    let root_plan = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", cfg_val.as_str()),
            ("RPMX_ASSUME_ROOT", "1"),
        ],
        &["--output", "json", "remove", "ripgrep", "bat"],
    );
    assert_eq!(root_plan.status.code(), Some(10));
    assert_eq!(
        parse_ndjson(&root_plan.stdout)[1]["requires_elevation"],
        false
    );

    let dry = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--dry-run", "remove", "ripgrep", "bat"],
    );
    assert_eq!(dry.status.code(), Some(0));
    assert!(
        parse_ndjson(&dry.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .starts_with("[dry-run]")
    );

    let apply = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--yes", "remove", "ripgrep", "bat"],
    );
    assert_eq!(apply.status.code(), Some(0));
    assert!(
        fs::read_to_string(mock.dir.join("pkexec.log"))
            .unwrap()
            .contains("remove -y ripgrep bat")
    );

    for bad in [
        &["--output", "json", "--yes", "remove", "ripgrep", "systemd"][..],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "ripgrep",
            "cascade-bad",
        ][..],
    ] {
        let out = run_rpmx(&mock.dir, &env, bad);
        assert_eq!(out.status.code(), Some(1));
        let events = parse_ndjson(&out.stdout);
        let err_ev = events
            .iter()
            .find(|e| e["type"] == "error")
            .expect("error event");
        assert_eq!(err_ev["code"], "unsupported_operation");
    }
    let del_data = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--delete-data",
            "ripgrep",
            "bat",
        ],
    );
    assert_eq!(del_data.status.code(), Some(1));
}

#[test]
fn elevated_worker_rejects_multi_package_tarball_batch() {
    let mock = MockEnv::new("fedora-41-workstation");
    let worker_bad = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "pkg1",
            "pkg2",
        ],
    );
    assert_eq!(worker_bad.status.code(), Some(2));
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn batch_remove_routes_mixed_native_and_flatpak_packages() {
    let mock = MockEnv::new("fedora-41-workstation");
    let cfg_val = setup_batch_remove_mock(&mock);
    let env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_val.as_str()),
    ];

    let mixed = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "ripgrep",
            "org.example.One",
            "org.example.Two",
        ],
    );
    assert_eq!(mixed.status.code(), Some(10));
    let m_events = parse_ndjson(&mixed.stdout);
    assert_eq!(m_events[1]["source"], "mixed");
    assert_eq!(m_events[1]["requires_elevation"], true);

    let mixed_yes = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "ripgrep",
            "org.example.One",
            "org.example.Two",
        ],
    );
    assert_eq!(mixed_yes.status.code(), Some(0));
    let fp_log = fs::read_to_string(mock.dir.join("flatpak.log")).unwrap();
    assert!(fp_log.contains("uninstall --noninteractive -y org.example.One org.example.Two"));

    for (flag, elev) in [("--system", true), ("--user", false)] {
        let out = run_rpmx(
            &mock.dir,
            &env,
            &[
                "--output",
                "json",
                flag,
                "remove",
                "org.example.One",
                "org.example.Two",
            ],
        );
        assert_eq!(out.status.code(), Some(10));
        assert_eq!(parse_ndjson(&out.stdout)[1]["requires_elevation"], elev);
    }

    let fp_del_data = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--user",
            "--yes",
            "remove",
            "--delete-data",
            "org.example.One",
            "org.example.Two",
        ],
    );
    assert_eq!(fp_del_data.status.code(), Some(0));
    assert!(
        fs::read_to_string(mock.dir.join("flatpak.log"))
            .unwrap()
            .contains("uninstall --noninteractive -y --delete-data org.example.One")
    );
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopt_subcommand_adopts_external_appimage_then_trashes_on_remove() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    write_passthrough_sha256sum(&mock);
    let home = mock.dir.join("home");
    let managed_dir = mock.dir.join("appimages");
    let launchers_dir = home.join(".local/share/applications");
    let db_path = mock.dir.join("user-state.db");
    fs::create_dir_all(&launchers_dir).unwrap();

    let ext_bin = home.join("Applications/DemoTool.AppImage");
    write_fake_elf_appimage(&ext_bin, "demotool");
    let desktop_file = launchers_dir.join("demotool.desktop");
    fs::write(
        &desktop_file,
        format!(
            "[Desktop Entry]\nType=Application\nName=DemoTool\nExec=\"{}\"\n",
            ext_bin.display()
        ),
    )
    .unwrap();

    let home_val = home.to_string_lossy().into_owned();
    let xdg_val = home.join(".local/share").to_string_lossy().into_owned();
    let managed_val = managed_dir.to_string_lossy().into_owned();
    let launchers_val = launchers_dir.to_string_lossy().into_owned();
    let db_val = db_path.to_string_lossy().into_owned();
    let ext_val = ext_bin.to_string_lossy().into_owned();
    let env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("HOME", home_val.as_str()),
        ("XDG_DATA_HOME", xdg_val.as_str()),
        ("RPMX_APPIMAGE_DIR", managed_val.as_str()),
        ("RPMX_APPLICATIONS_DIR", launchers_val.as_str()),
        ("RPMX_USER_STATE_DB", db_val.as_str()),
    ];

    let confirm = run_rpmx(&mock.dir, &env, &["--output", "json", "adopt", &ext_val]);
    assert_eq!(confirm.status.code(), Some(10));
    let c_ev = parse_ndjson(&confirm.stdout);
    assert_eq!(c_ev[1]["action"], "adopt");
    assert_eq!(c_ev[1]["source"], "appimage");
    assert_eq!(c_ev[1]["requires_elevation"], false);
    assert!(ext_bin.exists());

    let dry = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--dry-run", "adopt", &ext_val],
    );
    assert_eq!(dry.status.code(), Some(0));

    let apply = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--yes", "adopt", &ext_val],
    );
    assert_eq!(apply.status.code(), Some(0));
    assert!(ext_bin.exists());

    let rm = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--yes", "remove", "DemoTool"],
    );
    assert_eq!(rm.status.code(), Some(0));
    assert!(!ext_bin.exists());
    assert!(!desktop_file.exists());
    assert!(home.join(".local/share/Trash/files").is_dir());
}

#[cfg(feature = "provider-appimage")]
#[test]
fn adopt_subcommand_honors_config_appimage_dir_and_env_precedence() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    write_passthrough_sha256sum(&mock);
    let home = mock.dir.join("home");
    let custom_dir = mock.dir.join("cfg-appimages");
    let env_dir = mock.dir.join("env-appimages");
    let launchers_dir = home.join(".local/share/applications");
    let db_path = mock.dir.join("user-state.db");
    let cfg_path = mock.dir.join("config.toml");
    fs::create_dir_all(&custom_dir).unwrap();
    fs::create_dir_all(&env_dir).unwrap();
    fs::create_dir_all(&launchers_dir).unwrap();
    write_fake_elf_appimage(&custom_dir.join("CfgDup.AppImage"), "managed");
    let ext_bin = home.join("Apps/CfgDup.AppImage");
    write_fake_elf_appimage(&ext_bin, "external");
    fs::write(
        &cfg_path,
        format!("[appimage]\ndir = \"{}\"\n", custom_dir.display()),
    )
    .unwrap();

    let (home_s, xdg_s, cfg_s, launch_s, db_s, ext_s, env_s) = (
        home.to_string_lossy().into_owned(),
        home.join(".local/share").to_string_lossy().into_owned(),
        cfg_path.to_string_lossy().into_owned(),
        launchers_dir.to_string_lossy().into_owned(),
        db_path.to_string_lossy().into_owned(),
        ext_bin.to_string_lossy().into_owned(),
        env_dir.to_string_lossy().into_owned(),
    );
    let base_env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("HOME", home_s.as_str()),
        ("XDG_DATA_HOME", xdg_s.as_str()),
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_APPLICATIONS_DIR", launch_s.as_str()),
        ("RPMX_USER_STATE_DB", db_s.as_str()),
        ("RPMX_APPIMAGE_DIR", ""),
    ];
    let blocked = run_rpmx(&mock.dir, &base_env, &["--output", "json", "adopt", &ext_s]);
    assert_ne!(blocked.status.code(), Some(0));
    let b_err = format!(
        "{}{}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(b_err.contains("already managed"), "err: {b_err}");

    let env_override = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("HOME", home_s.as_str()),
        ("XDG_DATA_HOME", xdg_s.as_str()),
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_APPLICATIONS_DIR", launch_s.as_str()),
        ("RPMX_USER_STATE_DB", db_s.as_str()),
        ("RPMX_APPIMAGE_DIR", env_s.as_str()),
    ];
    let ok = run_rpmx(
        &mock.dir,
        &env_override,
        &["--output", "json", "--yes", "adopt", &ext_s],
    );
    assert_eq!(ok.status.code(), Some(0));
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[test]
fn adopt_subcommand_handles_github_binary_and_rejects_system_or_worker() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    write_passthrough_sha256sum(&mock);
    let home = mock.dir.join("home");
    let user_prefix = home.join(".local");
    let db_path = mock.dir.join("user-state.db");
    fs::create_dir_all(user_prefix.join("bin")).unwrap();
    let home_val = home.to_string_lossy().into_owned();

    #[cfg(all(feature = "provider-tarball", feature = "provider-github-releases"))]
    {
        let prefix_val = user_prefix.to_string_lossy().into_owned();
        let db_val = db_path.to_string_lossy().into_owned();
        let bin_path = user_prefix.join("bin/mycli");
        fs::write(&bin_path, "#!/bin/sh\necho hi\n").unwrap();
        let bin_val = bin_path.to_string_lossy().into_owned();
        let gh = run_rpmx(
            &mock.dir,
            &[
                ("RPMX_OSTREE_BOOTED", "0"),
                ("HOME", &home_val),
                ("RPMX_USER_PREFIX", &prefix_val),
                ("RPMX_USER_STATE_DB", &db_val),
            ],
            &[
                "--output",
                "json",
                "--yes",
                "adopt",
                &bin_val,
                "--github",
                "acme/mycli",
            ],
        );
        assert_eq!(gh.status.code(), Some(0));
    }

    let sys_err = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("HOME", &home_val)],
        &[
            "--output",
            "json",
            "--system",
            "--yes",
            "adopt",
            "/usr/bin/env",
        ],
    );
    assert_eq!(sys_err.status.code(), Some(1));

    let worker_err = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "adopt",
            "/tmp/x.AppImage",
        ],
    );
    assert_eq!(worker_err.status.code(), Some(2));
}

#[test]
fn cleanup_subcommand_combines_native_flatpak_and_gracefully_handles_ostree() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "autoremove" ] && [ "$2" = "--assumeno" ]; then
  printf 'Removing unused dependencies:\n libunused x86_64 1.0-1 updates 500 KiB\nAfter this operation, 500 KiB will be freed.\n'
  exit 1
fi
exit 0
"#,
    );
    mock.write_script(
        "pkexec",
        "echo \"$@\" >> \"$(dirname \"$0\")/pkexec.log\"\nexec \"$@\"\n",
    );
    #[cfg(feature = "provider-flatpak")]
    mock.write_script(
        "flatpak",
        r#"
if [ "$2" = "uninstall" ]; then
  echo "1. org.freedesktop.Platform.GL.default 24.08 r"
fi
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"flatpak\"]\n",
    )
    .unwrap();
    let cfg_val = cfg_path.to_string_lossy().into_owned();

    let plan = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_val)],
        &["--output", "json", "cleanup"],
    );
    assert_eq!(plan.status.code(), Some(10));
    let p_ev = parse_ndjson(&plan.stdout);
    assert_eq!(p_ev[1]["action"], "cleanup");
    assert_eq!(p_ev[1]["requires_elevation"], true);

    let apply = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_val)],
        &["--output", "json", "--yes", "cleanup"],
    );
    assert_eq!(apply.status.code(), Some(0));
    assert!(
        fs::read_to_string(mock.dir.join("pkexec.log"))
            .unwrap()
            .contains("autoremove -y")
    );

    #[cfg(feature = "provider-flatpak")]
    {
        let sb = MockEnv::new("fedora-41-silverblue");
        sb.write_script("rpm-ostree", "exit 0");
        sb.write_script(
            "flatpak",
            "echo 'Nothing unused to uninstall' >&2\nexit 0\n",
        );
        let sb_cfg = sb.dir.join("sb.toml");
        fs::write(&sb_cfg, "[sources]\nenabled = [\"native\", \"flatpak\"]\n").unwrap();
        let sb_val = sb_cfg.to_string_lossy().into_owned();

        let ok = run_rpmx(
            &sb.dir,
            &[("RPMX_OSTREE_BOOTED", "1"), ("RPMX_CONFIG", &sb_val)],
            &["--output", "json", "--dry-run", "cleanup"],
        );
        assert_eq!(ok.status.code(), Some(0));

        let native_only = run_rpmx(
            &sb.dir,
            &[("RPMX_OSTREE_BOOTED", "1"), ("RPMX_CONFIG", &sb_val)],
            &[
                "--output",
                "json",
                "--dry-run",
                "cleanup",
                "--from",
                "native",
            ],
        );
        assert_eq!(native_only.status.code(), Some(1));
    }

    let worker_bad = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "cleanup",
        ],
    );
    assert_eq!(worker_bad.status.code(), Some(2));
}

#[test]
fn ostree_override_subcommand_covers_remove_replace_reset_and_guards() {
    let sb = MockEnv::new("fedora-41-silverblue");
    sb.write_script(
        "rpm-ostree",
        r#"
if [ "$1" = "status" ] && [ "$2" = "--json" ]; then
  echo '{"deployments":[{"id":"d1","booted":true,"staged":false,"base-removals":["nano"]}]}'
  exit 0
fi
exit 0
"#,
    );
    sb.write_script("rpm", "printf 'nano\n'\nexit 0\n");
    sb.write_script(
        "pkexec",
        "echo \"$@\" >> \"$(dirname \"$0\")/pkexec.log\"\nexec \"$@\"\n",
    );
    let rpm_file = sb.dir.join("nano-custom-1.0-1.fc41.x86_64.rpm");
    fs::write(&rpm_file, b"rpm").unwrap();
    let rpm_val = rpm_file.to_string_lossy().into_owned();

    let rm_plan = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "ostree-override", "remove", "nano"],
    );
    assert_eq!(rm_plan.status.code(), Some(10));
    let rm_ev = parse_ndjson(&rm_plan.stdout);
    assert_eq!(rm_ev[1]["action"], "ostree-override-remove");
    assert_eq!(rm_ev[1]["reboot_required"], true);
    assert_eq!(rm_ev[1]["requires_elevation"], true);

    let rep_plan = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "ostree-override", "replace", &rpm_val],
    );
    assert_eq!(rep_plan.status.code(), Some(10));
    assert_eq!(
        parse_ndjson(&rep_plan.stdout)[1]["action"],
        "ostree-override-replace"
    );

    let rst_yes = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "--yes",
            "ostree-override",
            "reset",
            "nano",
        ],
    );
    assert_eq!(rst_yes.status.code(), Some(0));
    let rst_ev = parse_ndjson(&rst_yes.stdout);
    let rst_done = rst_ev.last().expect("done event");
    assert_eq!(rst_done["type"], "done");
    assert_eq!(rst_done["staged"], true);
    assert_eq!(rst_done["reboot_required"], true);
    assert!(
        fs::read_to_string(sb.dir.join("pkexec.log"))
            .unwrap()
            .contains("override reset nano")
    );

    let prot = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "--yes",
            "ostree-override",
            "remove",
            "systemd",
        ],
    );
    assert_eq!(prot.status.code(), Some(1));

    let dnf_host = MockEnv::new("fedora-41-workstation");
    dnf_host.write_script("dnf5", "exit 0");
    let non_ostree = run_rpmx(
        &dnf_host.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "ostree-override", "remove", "nano"],
    );
    assert_eq!(non_ostree.status.code(), Some(1));

    let worker_bad = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "ostree-override",
            "reset",
            "nano",
        ],
    );
    assert_eq!(worker_bad.status.code(), Some(2));
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cleanup_does_not_swallow_protected_cascade_refusal_when_flatpak_has_unused() {
    let sb = MockEnv::new("fedora-41-workstation");
    sb.write_script(
        "dnf5",
        r#"
if [ "$1" = "autoremove" ]; then
  cat <<'EOF'
Package            Arch   Version  Repository
Removing unused dependencies:
 glibc             x86_64 2.40-1   @System
Freed space: 50 MiB
EOF
  exit 1
fi
exit 0
"#,
    );
    sb.write_script(
        "flatpak",
        r#"
if [ "$2" = "uninstall" ] && [ "$3" = "--unused" ]; then
  printf 'org.freedesktop.Platform.GL.default/x86_64/24.08\n'
  exit 0
fi
exit 0
"#,
    );
    let cfg_path = sb.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"flatpak\"]\n[flatpak]\nscope = \"user\"\n",
    )
    .unwrap();
    let out = run_rpmx(
        &sb.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", cfg_path.to_str().unwrap()),
        ],
        &["--output", "json", "--yes", "cleanup"],
    );
    assert_eq!(out.status.code(), Some(1));
    let combined = String::from_utf8_lossy(&out.stdout);
    assert!(combined.contains("protected"), "{combined}");
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn batch_remove_partitions_mixed_user_and_system_flatpaks() {
    let sb = MockEnv::new("fedora-41-workstation");
    let cfg_path = sb.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"flatpak\", \"native\"]\n[flatpak]\nscope = \"user\"\n",
    )
    .unwrap();
    sb.write_script(
        "flatpak",
        r#"
echo "$@" >> "$(dirname "$0")/flatpak.log"
scope="$1"
shift
if [ "$1" = "list" ]; then
  if [ "$scope" = "--user" ]; then
    printf 'org.example.UserApp\tUserApp\t1.0\tflathub\n'
  elif [ "$scope" = "--system" ]; then
    printf 'org.example.SysApp\tSysApp\t2.0\tflathub\n'
  fi
  exit 0
fi
exit 0
"#,
    );
    sb.write_script(
        "pkexec",
        "echo \"$@\" >> \"$(dirname \"$0\")/pkexec.log\"\nexec \"$@\"\n",
    );
    let res = run_rpmx(
        &sb.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", cfg_path.to_str().unwrap()),
        ],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "org.example.UserApp",
            "org.example.SysApp",
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    let log = fs::read_to_string(sb.dir.join("flatpak.log")).expect("flatpak log");
    assert!(
        log.contains("--user uninstall --noninteractive -y org.example.UserApp"),
        "{log}"
    );
    assert!(
        log.contains("--system uninstall --noninteractive -y org.example.SysApp"),
        "{log}"
    );
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_remove_refuses_pkexec_uid_instead_of_unlinking() {
    let sb = MockEnv::new("fedora-41-workstation");
    let app_dir = sb.dir.join("appimages");
    fs::create_dir_all(&app_dir).unwrap();
    let ai_file = app_dir.join("SampleTool.AppImage");
    fs::write(&ai_file, b"\x7fELF\x02\x01\x01\x00app").unwrap();

    let out = run_rpmx(
        &sb.dir,
        &[
            ("PKEXEC_UID", "1000"),
            ("RPMX_APPIMAGE_DIR", app_dir.to_str().unwrap()),
        ],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "appimage",
            "SampleTool",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        ai_file.is_file(),
        "AppImage must remain untouched on PKEXEC_UID refusal"
    );
}

#[test]
fn cleanup_subcommand_covers_from_filters_empty_outcomes_and_ambiguous_scope() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    #[cfg(feature = "provider-flatpak")]
    mock.write_script(
        "flatpak",
        "if [ \"$2\" = \"uninstall\" ]; then echo \"1. org.kde.Platform 6.8 r\"; fi\nexit 0\n",
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "[sources]\nenabled = [\"native\"]\n").unwrap();
    let cfg_val = cfg_path.to_string_lossy().into_owned();
    let env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_val.as_str()),
    ];

    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env,
            &["--output", "json", "cleanup", "--from", "bogus"]
        )
        .status
        .code(),
        Some(15)
    );
    #[cfg(feature = "provider-appimage")]
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env,
            &["--output", "json", "cleanup", "--from", "appimage"]
        )
        .status
        .code(),
        Some(1)
    );
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env,
            &["--output", "json", "--user", "cleanup", "--from", "native"]
        )
        .status
        .code(),
        Some(1)
    );

    let no_caps = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--user", "--dry-run", "cleanup"],
    );
    assert_eq!(no_caps.status.code(), Some(0));
    assert!(
        parse_ndjson(&no_caps.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("No cleanup-capable sources enabled")
    );

    let dry_empty = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--dry-run",
            "cleanup",
            "--from",
            "native",
        ],
    );
    assert_eq!(dry_empty.status.code(), Some(0));
    assert!(
        parse_ndjson(&dry_empty.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("to remove")
    );
    let yes_empty = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "--yes", "cleanup", "--from", "native"],
    );
    assert_eq!(yes_empty.status.code(), Some(0));
    assert!(
        parse_ndjson(&yes_empty.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("No unused")
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cleanup_subcommand_covers_flatpak_and_combined_sources() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script("flatpak", "exit 0");
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "[sources]\nenabled = [\"native\"]\n").unwrap();
    let cfg_val = cfg_path.to_string_lossy().into_owned();
    let env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_val.as_str()),
    ];
    let both_cfg = mock.dir.join("both.toml");
    fs::write(
        &both_cfg,
        "[sources]\nenabled = [\"native\", \"flatpak\"]\n",
    )
    .unwrap();
    let both_val = both_cfg.to_string_lossy().into_owned();
    let both_env = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", both_val.as_str()),
    ];
    let dry_both = run_rpmx(
        &mock.dir,
        &both_env,
        &["--output", "json", "--dry-run", "cleanup"],
    );
    assert_eq!(dry_both.status.code(), Some(0));
    assert!(
        parse_ndjson(&dry_both.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("No unused native packages or Flatpak runtimes to remove")
    );
    let yes_both = run_rpmx(
        &mock.dir,
        &both_env,
        &["--output", "json", "--yes", "cleanup"],
    );
    assert_eq!(yes_both.status.code(), Some(0));
    assert!(
        parse_ndjson(&yes_both.stdout).last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("No unused native packages or Flatpak runtimes removed")
    );
    mock.write_script(
        "flatpak",
        "if [ \"$2\" = \"uninstall\" ]; then echo \"1. org.kde.Platform 6.8 r\"; fi\nexit 0\n",
    );
    let fp_only = run_rpmx(
        &mock.dir,
        &env,
        &["--output", "json", "cleanup", "--from", "flatpak"],
    );
    assert_eq!(fp_only.status.code(), Some(10));
    assert_eq!(parse_ndjson(&fp_only.stdout)[1]["source"], "flatpak");
    assert_eq!(
        parse_ndjson(&fp_only.stdout)[1]["requires_elevation"],
        false
    );
    let fp_sys = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output", "json", "--system", "cleanup", "--from", "flatpak",
        ],
    );
    assert_eq!(fp_sys.status.code(), Some(10));
    assert_eq!(parse_ndjson(&fp_sys.stdout)[1]["requires_elevation"], true);

    mock.write_script("dnf5", "echo bad >&2\nexit 1");
    let fp_enabled_only = mock.dir.join("fp-only.toml");
    fs::write(&fp_enabled_only, "[sources]\nenabled = [\"flatpak\"]\n").unwrap();
    let fp_only_s = fp_enabled_only.to_string_lossy().into_owned();
    let fp_en = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &fp_only_s)],
        &["--output", "json", "--dry-run", "cleanup"],
    );
    assert_eq!(fp_en.status.code(), Some(0));
    mock.write_script("dnf5", "exit 0");

    let ask_cfg = mock.dir.join("ask.toml");
    fs::write(
        &ask_cfg,
        "[sources]\nenabled = [\"flatpak\"]\n[flatpak]\nscope = \"ask\"\n",
    )
    .unwrap();
    let ask_val = ask_cfg.to_string_lossy().into_owned();
    let ask_res = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &ask_val)],
        &["--output", "json", "--yes", "cleanup", "--from", "flatpak"],
    );
    assert_ne!(ask_res.status.code(), Some(0));
}

#[cfg(feature = "provider-tarball")]
fn build_named_tarball(base: &Path, name: &str) -> (PathBuf, String) {
    let stage = base.join(format!("stage-{name}"));
    fs::create_dir_all(stage.join("app/bin")).expect("mkdir tar stage");
    let bin = stage.join("app/bin").join(name);
    fs::write(&bin, "#!/bin/sh\necho ok\n").expect("write tar bin");
    #[cfg(unix)]
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    let tar_path = base.join(format!("{name}.tar.gz"));
    assert!(
        Command::new("tar")
            .args(["-czf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&stage)
            .arg(".")
            .status()
            .expect("tar")
            .success()
    );
    let sha_out = Command::new("sha256sum")
        .arg(&tar_path)
        .output()
        .expect("sha256sum");
    let sha = String::from_utf8_lossy(&sha_out.stdout)
        .split_whitespace()
        .next()
        .expect("sha")
        .to_owned();
    (tar_path, sha)
}

#[cfg(feature = "provider-tarball")]
fn seed_tarball_install(mock: &MockEnv, base_env: &[(&str, &str)], name: &str, scope: &str) {
    let (tar, sha) = build_named_tarball(&mock.dir, name);
    let tar_s = tar.to_string_lossy().into_owned();
    let res = run_rpmx(
        &mock.dir,
        base_env,
        &[
            "--output", "json", scope, "--yes", "install", "--from", "tarball", "--sha256", &sha,
            &tar_s,
        ],
    );
    assert_eq!(res.status.code(), Some(0));
}

#[cfg(feature = "provider-tarball")]
fn setup_tarball_batch_env(
    mock: &MockEnv,
    body: &str,
    name: &str,
) -> (PathBuf, PathBuf, String, String, String) {
    let upref = mock.dir.join("u-prefix");
    let spref = mock.dir.join("s-prefix");
    let udb = mock.dir.join("u.db");
    let sdb = mock.dir.join("s.db");
    let cfg = mock.dir.join(name);
    fs::write(&cfg, body).unwrap();
    (
        upref,
        spref,
        udb.to_string_lossy().into_owned(),
        sdb.to_string_lossy().into_owned(),
        cfg.to_string_lossy().into_owned(),
    )
}

#[cfg(feature = "provider-tarball")]
struct TarballBatchCtx {
    mock: MockEnv,
    upref: PathBuf,
    spref: PathBuf,
    up_s: String,
    sp_s: String,
    udb_s: String,
    sdb_s: String,
    cfg_s: String,
}

#[cfg(feature = "provider-tarball")]
impl TarballBatchCtx {
    fn new(body: &str, name: &str) -> Self {
        let mock = MockEnv::new("fedora-41-workstation");
        write_mock_tarball_tools(&mock);
        let (upref, spref, udb_s, sdb_s, cfg_s) = setup_tarball_batch_env(&mock, body, name);
        let up_s = upref.to_string_lossy().into_owned();
        let sp_s = spref.to_string_lossy().into_owned();
        Self {
            mock,
            upref,
            spref,
            up_s,
            sp_s,
            udb_s,
            sdb_s,
            cfg_s,
        }
    }

    fn env_with<'a>(&'a self, cfg: &'a str) -> [(&'a str, &'a str); 6] {
        [
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", cfg),
            ("RPMX_USER_PREFIX", self.up_s.as_str()),
            ("RPMX_SYSTEM_PREFIX", self.sp_s.as_str()),
            ("RPMX_USER_STATE_DB", self.udb_s.as_str()),
            ("RPMX_SYSTEM_STATE_DB", self.sdb_s.as_str()),
        ]
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn batch_remove_covers_tarball_auto_and_explicit_scopes() {
    let ctx = TarballBatchCtx::new(
        "[sources]\nenabled = [\"native\", \"tarball\"]\n",
        "tb.toml",
    );
    let env = ctx.env_with(ctx.cfg_s.as_str());
    seed_tarball_install(&ctx.mock, &env, "utool", "--user");
    seed_tarball_install(&ctx.mock, &env, "stool", "--system");

    let run = |args: &[&str]| run_rpmx(&ctx.mock.dir, &env, args);
    assert_eq!(
        run(&["--output", "json", "remove", "--", "-bad", "utool"])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run(&["--output", "json", "remove", "--from", "bogus", "a", "b"])
            .status
            .code(),
        Some(15)
    );
    #[cfg(feature = "provider-homebrew")]
    assert_eq!(
        run(&[
            "--output", "json", "--system", "remove", "--from", "homebrew", "a", "b"
        ])
        .status
        .code(),
        Some(1)
    );

    let dedup = run(&["--output", "json", "remove", "utool", "utool"]);
    assert_eq!(dedup.status.code(), Some(10));
    assert_eq!(
        parse_ndjson(&dedup.stdout)[1]["changes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        run(&[
            "--output",
            "json",
            "--user",
            "--dry-run",
            "remove",
            "--from",
            "tarball",
            "utool",
            "utool"
        ])
        .status
        .code(),
        Some(0)
    );

    let plan = run(&["--output", "json", "remove", "utool", "stool"]);
    assert_eq!(plan.status.code(), Some(10));
    assert_eq!(parse_ndjson(&plan.stdout)[1]["source"], "tarball");
    assert_eq!(parse_ndjson(&plan.stdout)[1]["requires_elevation"], true);

    ctx.mock.write_script(
        "dnf5",
        "case \"$*\" in *\"info -q\"*) exit 1 ;; *) exit 0 ;; esac\n",
    );
    let sys_explicit = run(&["--output", "json", "--system", "remove", "utool", "stool"]);
    assert_eq!(sys_explicit.status.code(), Some(10));
    assert_eq!(parse_ndjson(&sys_explicit.stdout)[1]["source"], "mixed");
    ctx.mock.write_script("dnf5", "exit 0");

    assert_eq!(
        run(&["--output", "json", "--yes", "remove", "utool", "stool"])
            .status
            .code(),
        Some(0)
    );
    assert!(!ctx.upref.join("bin/utool").exists() && !ctx.spref.join("bin/stool").exists());
}

#[cfg(feature = "provider-tarball")]
#[test]
fn batch_remove_covers_tarball_ask_guard_and_elevated_worker_failures() {
    let ctx = TarballBatchCtx::new(
        "[sources]\nenabled = [\"native\", \"tarball\"]\n",
        "tb.toml",
    );
    let env = ctx.env_with(ctx.cfg_s.as_str());
    seed_tarball_install(&ctx.mock, &env, "bothpkg", "--user");
    seed_tarball_install(&ctx.mock, &env, "bothpkg", "--system");
    let ask_cfg = ctx.mock.dir.join("tb-ask.toml");
    fs::write(
        &ask_cfg,
        "[sources]\nenabled = [\"native\", \"tarball\"]\n[tarball]\nscope = \"ask\"\n",
    )
    .unwrap();
    let ask_s = ask_cfg.to_string_lossy().into_owned();
    let ask_env = ctx.env_with(ask_s.as_str());
    let run_std = |args: &[&str]| run_rpmx(&ctx.mock.dir, &env, args);
    let run_ask = |args: &[&str]| run_rpmx(&ctx.mock.dir, &ask_env, args);

    assert_eq!(
        run_ask(&[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "bothpkg",
            "missing"
        ])
        .status
        .code(),
        Some(1)
    );
    seed_tarball_install(&ctx.mock, &env, "sfail", "--system");
    seed_tarball_install(&ctx.mock, &env, "s2", "--system");
    assert_eq!(
        run_std(&[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "remove",
            "--from",
            "tarball",
            "--delete-data",
            "sfail",
            "s2"
        ])
        .status
        .code(),
        Some(1)
    );
    assert_eq!(
        run_ask(&[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "remove",
            "--from",
            "tarball",
            "bothpkg",
            "s2"
        ])
        .status
        .code(),
        Some(0)
    );

    for (code, expected) in [(12, 12), (14, 14), (15, 15), (99, 13)] {
        ctx.mock.write_script(
            "pkexec",
            &format!("echo '{{\"type\":\"error\",\"message\":\"worker-{code}\"}}'\nexit {code}"),
        );
        assert_eq!(
            run_std(&["--output", "json", "--yes", "remove", "sfail", "missing"])
                .status
                .code(),
            Some(expected)
        );
    }
    ctx.mock.write_script("pkexec", "exit 0");
    let ok_empty = run_std(&[
        "--output", "json", "--yes", "remove", "--from", "tarball", "sfail", "s2",
    ]);
    assert_eq!(ok_empty.status.code(), Some(0));
    let done = parse_ndjson(&ok_empty.stdout);
    assert!(
        done.last().unwrap()["summary"]
            .as_str()
            .is_some_and(|s| s.contains("Removed sfail via tarball"))
    );
}

#[cfg(all(feature = "provider-cargo-binstall", feature = "provider-flatpak"))]
fn setup_target_spec_mock() -> (MockEnv, PathBuf, PathBuf) {
    let mock = MockEnv::new("fedora-41-workstation");
    let log_file = mock.dir.join("invocations.log");
    let log_s = log_file.to_string_lossy().into_owned();
    mock.write_script(
        "dnf5",
        &format!(
            "printf 'dnf5:%s\\n' \"$*\" >> \"{log_s}\"\ncase \"$*\" in *\"info -q\"*) echo \"Name : ripgrep\"; echo \"Version : 14.1.1\" ;; esac\nexit 0\n"
        ),
    );
    mock.write_script(
        "cargo-binstall",
        &format!("printf 'cargo:%s\\n' \"$*\" >> \"{log_s}\"\nexit 0\n"),
    );
    mock.write_script(
        "cargo",
        &format!(
            "printf 'cargo:%s\\n' \"$*\" >> \"{log_s}\"\ncase \"$*\" in *\"install --list\"*) echo \"ripgrep v14.1.1:\" ;; esac\nexit 0\n"
        ),
    );
    mock.write_script(
        "flatpak",
        &format!(
            "printf 'flatpak:%s\\n' \"$*\" >> \"{log_s}\"\ncase \"$*\" in\n  *\"--user list\"*) printf 'org.example.App\\tApp\\t1.0\\tuser\\n' ;;\n  *\"--system list\"*) printf 'org.example.SysApp\\tSysApp\\t1.0\\tsystem\\n' ;;\nesac\nexit 0\n"
        ),
    );
    mock.write_script(
        "pkexec",
        &format!("printf 'pkexec:%s\\n' \"$*\" >> \"{log_s}\"\nexit 0\n"),
    );
    let cfg = mock.dir.join("cfg.toml");
    fs::write(
        &cfg,
        "[sources]\npriority = [\"native\", \"flatpak\", \"cargo-binstall\"]\nenabled = [\"native\", \"flatpak\", \"cargo-binstall\"]\n",
    )
    .unwrap();
    (mock, cfg, log_file)
}

#[cfg(all(feature = "provider-cargo-binstall", feature = "provider-flatpak"))]
#[test]
fn remove_target_spec_routes_mixed_provider_same_name() {
    let (mock, cfg, log_file) = setup_target_spec_mock();
    let cfg_s = cfg.to_string_lossy().into_owned();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    let mixed_plan = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "cargo-binstall=ripgrep",
            "--target-spec",
            "native=ripgrep",
        ],
    );
    assert_eq!(mixed_plan.status.code(), Some(10));
    let confirm = &parse_ndjson(&mixed_plan.stdout)[1];
    assert_eq!(confirm["source"], "mixed");
    assert_eq!(confirm["requires_elevation"], true);
    let changes = confirm["changes"].as_array().unwrap();
    assert!(
        changes
            .iter()
            .any(|c| c["source"] == "cargo-binstall" && c["name"] == "ripgrep")
    );
    assert!(
        changes
            .iter()
            .any(|c| c["source"] == "native" && c["name"] == "ripgrep")
    );

    let mixed_apply = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--target-spec",
            "cargo-binstall=ripgrep",
            "--target-spec",
            "native=ripgrep",
        ],
    );
    assert_eq!(mixed_apply.status.code(), Some(0));
    let log_txt = fs::read_to_string(&log_file).unwrap();
    assert!(log_txt.contains("cargo:uninstall ripgrep"), "{log_txt}");
    assert!(
        log_txt.contains("pkexec:") && log_txt.contains("dnf5 remove -y ripgrep"),
        "{log_txt}"
    );
}

#[cfg(all(feature = "provider-cargo-binstall", feature = "provider-flatpak"))]
#[test]
fn remove_target_spec_routes_mixed_scope_flatpak_and_rejects_worker() {
    let (mock, cfg, log_file) = setup_target_spec_mock();
    let cfg_s = cfg.to_string_lossy().into_owned();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    let fp_plan = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "flatpak:user=org.example.App",
            "--target-spec",
            "flatpak:system=org.example.SysApp",
        ],
    );
    assert_eq!(fp_plan.status.code(), Some(10));
    let fp_confirm = &parse_ndjson(&fp_plan.stdout)[1];
    assert_eq!(fp_confirm["source"], "flatpak");
    assert_eq!(fp_confirm["requires_elevation"], true);

    let fp_apply = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--target-spec",
            "flatpak:user=org.example.App",
            "--target-spec",
            "flatpak:system=org.example.SysApp",
        ],
    );
    assert_eq!(fp_apply.status.code(), Some(0));
    let fp_log = fs::read_to_string(&log_file).unwrap();
    assert!(
        fp_log.contains("flatpak:--user uninstall --noninteractive -y org.example.App"),
        "{fp_log}"
    );
    assert!(
        fp_log.contains("pkexec:")
            && fp_log.contains("flatpak --system uninstall --noninteractive -y org.example.SysApp"),
        "{fp_log}"
    );

    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env,
            &[
                "--output",
                "json",
                "--elevated-worker",
                "--system",
                "--yes",
                "remove",
                "--from",
                "tarball",
                "--target-spec",
                "tarball:system=foo",
            ],
        )
        .status
        .code(),
        Some(2)
    );
    assert_ne!(
        run_rpmx(
            &mock.dir,
            &env,
            &[
                "--output",
                "json",
                "remove",
                "--from",
                "native",
                "--target-spec",
                "native=ripgrep",
            ],
        )
        .status
        .code(),
        Some(0)
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cleanup_flatpak_scope_preserves_native_targets_when_flatpak_scope_is_ask() {
    let mock = MockEnv::new("fedora-41-workstation");
    let log_file = mock.dir.join("cleanup.log");
    let log_s = log_file.to_string_lossy().into_owned();
    mock.write_script(
        "dnf5",
        &format!(
            "printf 'dnf5:%s\\n' \"$*\" >> \"{log_s}\"\nif [ \"$1\" = \"autoremove\" ] && [ \"$2\" = \"--assumeno\" ]; then\n  echo \"Removing unused dependencies:\"\n  echo \" liborphan x86_64 1.0-1 fedora 1 M\"\n  exit 1\nfi\nexit 0\n"
        ),
    );
    mock.write_script(
        "flatpak",
        &format!(
            "printf 'flatpak:%s\\n' \"$*\" >> \"{log_s}\"\nif [ \"$2\" = \"uninstall\" ]; then echo \"1. org.kde.Platform 6.8 r\"; fi\nexit 0\n"
        ),
    );
    mock.write_script(
        "pkexec",
        &format!("printf 'pkexec:%s\\n' \"$*\" >> \"{log_s}\"\nexit 0\n"),
    );
    let ask_cfg = mock.dir.join("ask.toml");
    fs::write(
        &ask_cfg,
        "[sources]\nenabled = [\"native\", \"flatpak\"]\n[flatpak]\nscope = \"ask\"\n",
    )
    .unwrap();
    let ask_s = ask_cfg.to_string_lossy().into_owned();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", ask_s.as_str())];

    let ambig = run_rpmx(&mock.dir, &env, &["--output", "json", "--yes", "cleanup"]);
    assert_eq!(ambig.status.code(), Some(2));

    let user_res = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "cleanup",
            "--flatpak-scope",
            "user",
        ],
    );
    assert_eq!(user_res.status.code(), Some(0));
    let log_u = fs::read_to_string(&log_file).unwrap();
    assert!(
        log_u.contains("pkexec:") && log_u.contains("dnf5 autoremove -y"),
        "{log_u}"
    );
    assert!(
        log_u.contains("flatpak:--user uninstall --noninteractive -y --unused"),
        "{log_u}"
    );

    fs::write(&log_file, "").unwrap();
    let sys_res = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "cleanup",
            "--flatpak-scope",
            "system",
        ],
    );
    assert_eq!(sys_res.status.code(), Some(0));
    let log_s_out = fs::read_to_string(&log_file).unwrap();
    assert!(
        log_s_out.contains("pkexec:") && log_s_out.contains("dnf5 autoremove -y"),
        "{log_s_out}"
    );
    assert!(
        log_s_out.contains("pkexec:")
            && log_s_out.contains("flatpak --system uninstall --noninteractive -y --unused"),
        "{log_s_out}"
    );
}

#[cfg(all(feature = "provider-flatpak", feature = "provider-tarball"))]
#[test]
fn batch_remove_flatpak_delete_data_partitions_scope() {
    let mock = MockEnv::new("fedora-41-workstation");
    let log_file = mock.dir.join("fp-del.log");
    let log_s = log_file.to_string_lossy().into_owned();
    let cfg = mock.dir.join("fp-tb.toml");
    fs::write(&cfg, "[sources]\nenabled = [\"flatpak\", \"tarball\"]\n").unwrap();
    let cfg_s = cfg.to_string_lossy().into_owned();

    mock.write_script(
        "flatpak",
        &format!(
            r#"
printf 'fp:%s\n' "$*" >> "{log_s}"
case "$*" in
  *"--user list"*) printf 'org.example.UserApp\tUserApp\t1.0\tuser\norg.example.UserApp2\tUserApp2\t1.0\tuser\n' ;;
  *"--system list"*) printf 'org.example.SysApp\tSysApp\t1.0\tsystem\n' ;;
esac
exit 0
"#
        ),
    );
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    let dual_del = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "flatpak",
            "--delete-data",
            "org.example.UserApp",
            "org.example.SysApp",
        ],
    );
    assert_ne!(dual_del.status.code(), Some(0));
    let log_after_fail = fs::read_to_string(&log_file).unwrap();
    assert!(
        !log_after_fail.contains("--delete-data"),
        "{log_after_fail}"
    );

    let user_del = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "flatpak",
            "--delete-data",
            "org.example.UserApp",
            "org.example.UserApp2",
        ],
    );
    assert_eq!(user_del.status.code(), Some(0));
    let log_ok = fs::read_to_string(&log_file).unwrap();
    assert!(
        log_ok
            .contains("fp:--user uninstall --noninteractive -y --delete-data org.example.UserApp"),
        "{log_ok}"
    );
    assert!(
        log_ok
            .contains("fp:--user uninstall --noninteractive -y --delete-data org.example.UserApp2"),
        "{log_ok}"
    );
}

#[cfg(all(feature = "provider-flatpak", feature = "provider-tarball"))]
#[test]
fn batch_remove_propagates_flatpak_and_tarball_list_errors() {
    let mock = MockEnv::new("fedora-41-workstation");
    let cfg = mock.dir.join("fp-tb.toml");
    fs::write(&cfg, "[sources]\nenabled = [\"flatpak\", \"tarball\"]\n").unwrap();
    let cfg_s = cfg.to_string_lossy().into_owned();

    mock.write_script(
        "flatpak",
        r#"
case "$*" in
  *"--user list"*) printf 'org.example.UserApp\tUserApp\t1.0\tuser\n' ;;
  *"--system list"*) echo "system dbus down" >&2; exit 1 ;;
esac
exit 0
"#,
    );
    let fp_list_err = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--from",
            "flatpak",
            "org.example.UserApp",
            "org.example.SysApp",
        ],
    );
    assert_eq!(fp_list_err.status.code(), Some(13));

    let bad_sys_db = mock.dir.join("corrupt-sys.db");
    fs::write(&bad_sys_db, b"not-a-sqlite-db").unwrap();
    let bad_db_s = bad_sys_db.to_string_lossy().into_owned();
    let tb_err = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", cfg_s.as_str()),
            ("RPMX_SYSTEM_STATE_DB", bad_db_s.as_str()),
        ],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--from",
            "tarball",
            "a",
            "b",
        ],
    );
    assert_ne!(tb_err.status.code(), Some(0));
}

#[cfg(all(
    feature = "provider-flatpak",
    feature = "provider-homebrew",
    feature = "provider-appimage"
))]
fn setup_all_sources_target_spec_env() -> (MockEnv, String, PathBuf) {
    let (mock, _, log_file) = setup_target_spec_mock();
    let cfg = mock.dir.join("all-src.toml");
    fs::write(
        &cfg,
        "[sources]\npriority = [\"native\", \"flatpak\", \"homebrew\", \"appimage\"]\nenabled = [\"native\", \"flatpak\", \"homebrew\", \"appimage\"]\n[flatpak]\nscope = \"ask\"\n",
    )
    .unwrap();
    mock.write_script("brew", "echo 'bat 0.24.0'\nexit 0\n");
    let log_s = log_file.to_string_lossy().into_owned();
    mock.write_script(
        "flatpak",
        &format!(
            "printf 'flatpak:%s\\n' \"$*\" >> \"{log_s}\"\ncase \"$*\" in\n  *\"--user list\"*) printf 'org.example.App\\tApp\\t1.0\\tuser\\norg.example.Shared\\tShared\\t1.0\\tuser\\n' ;;\n  *\"--system list\"*) printf 'org.example.SysApp\\tSysApp\\t1.0\\tsystem\\norg.example.Shared\\tShared\\t1.0\\tsystem\\n' ;;\nesac\nexit 0\n"
        ),
    );
    let cfg_s = cfg.to_string_lossy().into_owned();
    (mock, cfg_s, log_file)
}

#[cfg(all(
    feature = "provider-flatpak",
    feature = "provider-homebrew",
    feature = "provider-appimage"
))]
#[test]
fn remove_target_spec_scope_conflicts() {
    let (mock, cfg_s, log_file) = setup_all_sources_target_spec_env();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];
    for bad_args in [
        &[
            "--output",
            "json",
            "--user",
            "remove",
            "--target-spec",
            "flatpak:system=a",
        ][..],
        &[
            "--output",
            "json",
            "--system",
            "remove",
            "--target-spec",
            "flatpak:user=a",
        ][..],
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "homebrew:system=bat",
        ][..],
        &[
            "--output",
            "json",
            "--system",
            "remove",
            "--target-spec",
            "homebrew=bat",
        ][..],
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "native:user=ripgrep",
        ][..],
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "appimage:system=Demo",
        ][..],
    ] {
        let res = run_rpmx(&mock.dir, &env, bad_args);
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected conflict for {bad_args:?}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
    let _ = fs::remove_file(log_file);
}

#[cfg(all(
    feature = "provider-flatpak",
    feature = "provider-homebrew",
    feature = "provider-appimage"
))]
#[test]
fn remove_target_spec_explicit_flatpak_bypass_and_text_output() {
    let (mock, cfg_s, log_file) = setup_all_sources_target_spec_env();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];
    for ok_args in [
        &[
            "--output",
            "json",
            "--user",
            "--dry-run",
            "remove",
            "--target-spec",
            "flatpak:user=org.example.App",
        ][..],
        &[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "remove",
            "--target-spec",
            "flatpak:system=org.example.SysApp",
        ][..],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--target-spec",
            "native:system=ripgrep",
        ][..],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--target-spec",
            "homebrew=bat",
        ][..],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--target-spec",
            "flatpak:user=org.example.Shared",
            "--target-spec",
            "flatpak:system=org.example.Shared",
        ][..],
    ] {
        let res = run_rpmx(&mock.dir, &env, ok_args);
        assert_eq!(
            res.status.code(),
            Some(0),
            "expected ok for {ok_args:?}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
    let text_plan = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "text",
            "remove",
            "--target-spec",
            "native:system=ripgrep",
        ],
    );
    assert_eq!(text_plan.status.code(), Some(10));
    let text_stdout = String::from_utf8_lossy(&text_plan.stdout);
    assert!(
        text_stdout.contains("Confirmation required:"),
        "{text_stdout}"
    );
    let _ = fs::remove_file(log_file);
}

#[cfg(all(feature = "provider-flatpak", feature = "provider-tarball"))]
fn setup_tb_fp_target_spec_ctx() -> TarballBatchCtx {
    let ctx = TarballBatchCtx::new(
        "[sources]\nenabled = [\"native\", \"flatpak\", \"tarball\"]\n[tarball]\nscope = \"ask\"\n",
        "tb-fp.toml",
    );
    ctx.mock.write_script(
        "dnf5",
        "case \"$*\" in *\"remove\"*) echo \"Removed 1\" ;; *) echo \"ripgrep 14.1.1\" ;; esac\nexit 0\n",
    );
    ctx.mock.write_script(
        "flatpak",
        "case \"$*\" in\n  *\"--user list\"*) printf 'org.example.App\\tApp\\t1.0\\tuser\\n' ;;\n  *\"--system list\"*) printf 'org.example.SysApp\\tSysApp\\t1.0\\tsystem\\n' ;;\nesac\nexit 0\n",
    );
    let env = ctx.env_with(ctx.cfg_s.as_str());
    seed_tarball_install(&ctx.mock, &env, "utool", "--user");
    seed_tarball_install(&ctx.mock, &env, "stool", "--system");
    seed_tarball_install(&ctx.mock, &env, "bothpkg", "--user");
    seed_tarball_install(&ctx.mock, &env, "bothpkg", "--system");
    ctx
}

#[cfg(all(feature = "provider-flatpak", feature = "provider-tarball"))]
#[test]
fn remove_target_spec_tarball_explicit_scopes() {
    let ctx = setup_tb_fp_target_spec_ctx();
    let env = ctx.env_with(ctx.cfg_s.as_str());
    let tb_user = run_rpmx(
        &ctx.mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "tarball:user=utool",
        ],
    );
    assert_eq!(tb_user.status.code(), Some(10));
    assert_eq!(
        parse_ndjson(&tb_user.stdout)[1]["requires_elevation"],
        false
    );

    let tb_sys = run_rpmx(
        &ctx.mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "--target-spec",
            "tarball:system=stool",
        ],
    );
    assert_eq!(tb_sys.status.code(), Some(10));
    assert_eq!(parse_ndjson(&tb_sys.stdout)[1]["requires_elevation"], true);

    let tb_both = run_rpmx(
        &ctx.mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--target-spec",
            "tarball:user=bothpkg",
            "--target-spec",
            "tarball:system=bothpkg",
        ],
    );
    assert_eq!(
        tb_both.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&tb_both.stderr)
    );
}

#[cfg(all(feature = "provider-flatpak", feature = "provider-tarball"))]
#[test]
fn remove_target_spec_delete_data_guards() {
    let ctx = setup_tb_fp_target_spec_ctx();
    let env = ctx.env_with(ctx.cfg_s.as_str());
    let fp_sys_del = run_rpmx(
        &ctx.mock.dir,
        &env,
        &[
            "--output",
            "json",
            "remove",
            "--delete-data",
            "--target-spec",
            "flatpak:system=org.example.SysApp",
        ],
    );
    assert_eq!(fp_sys_del.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&fp_sys_del.stdout)
            .contains("`flatpak` `--delete-data` is only supported for `--user` installations")
    );
    for bad_del in [
        &[
            "--output",
            "json",
            "--system",
            "remove",
            "--delete-data",
            "--target-spec",
            "flatpak=org.example.SysApp",
        ][..],
        &[
            "--output",
            "json",
            "remove",
            "--delete-data",
            "--target-spec",
            "native=ripgrep",
        ][..],
    ] {
        let res = run_rpmx(&ctx.mock.dir, &env, bad_del);
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected delete-data reject for {bad_del:?}"
        );
    }
    for ok_del in [
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--delete-data",
            "--target-spec",
            "flatpak:user=org.example.App",
        ][..],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--delete-data",
            "--target-spec",
            "flatpak=org.example.App",
        ][..],
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--delete-data",
            "--target-spec",
            "tarball:user=utool",
        ][..],
    ] {
        let res = run_rpmx(&ctx.mock.dir, &env, ok_del);
        assert_eq!(
            res.status.code(),
            Some(0),
            "expected ok for {ok_del:?}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn batch_remove_validate_groups_enforces_system_delete_data_and_auto_user_override() {
    let (mock, _, _) = setup_target_spec_mock();
    mock.write_script(
        "flatpak",
        "case \"$*\" in\n  *\"--user list\"*) printf 'org.example.App\\tApp\\t1.0\\tuser\\norg.example.App2\\tApp2\\t1.0\\tuser\\n' ;;\n  *\"--system list\"*) printf 'org.example.SysApp\\tSysApp\\t1.0\\tsystem\\norg.example.SysApp2\\tSysApp2\\t1.0\\tsystem\\n' ;;\nesac\nexit 0\n",
    );
    let cfg = mock.dir.join("fp-sys-cfg.toml");
    fs::write(
        &cfg,
        "[sources]\nenabled = [\"flatpak\"]\n[flatpak]\nscope = \"system\"\n",
    )
    .unwrap();
    let cfg_s = cfg.to_string_lossy().into_owned();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    let sys_reject = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "remove",
            "--from",
            "flatpak",
            "--delete-data",
            "org.example.SysApp",
            "org.example.SysApp2",
        ],
    );
    assert_eq!(sys_reject.status.code(), Some(1));

    let auto_user_ok = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output",
            "json",
            "--dry-run",
            "remove",
            "--from",
            "flatpak",
            "--delete-data",
            "org.example.App",
            "org.example.App2",
        ],
    );
    assert_eq!(
        auto_user_ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&auto_user_ok.stderr)
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cleanup_flatpak_scope_conflict_matrix() {
    let (mock, cfg, _) = setup_target_spec_mock();
    let cfg_s = cfg.to_string_lossy().into_owned();
    let env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    for bad in [
        &[
            "--output",
            "json",
            "--dry-run",
            "cleanup",
            "--from",
            "native",
            "--flatpak-scope",
            "user",
        ][..],
        &[
            "--output",
            "json",
            "--user",
            "--dry-run",
            "cleanup",
            "--flatpak-scope",
            "system",
        ][..],
        &[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "cleanup",
            "--flatpak-scope",
            "user",
        ][..],
    ] {
        let res = run_rpmx(&mock.dir, &env, bad);
        assert_eq!(res.status.code(), Some(1), "expected conflict for {bad:?}");
    }
    for ok in [
        vec![
            "--output",
            "json",
            "--user",
            "--dry-run",
            "cleanup",
            "--flatpak-scope",
            "user",
        ],
        vec![
            "--output",
            "json",
            "--system",
            "--dry-run",
            "cleanup",
            "--flatpak-scope",
            "system",
        ],
    ] {
        let res = run_rpmx(&mock.dir, &env, &ok);
        assert_eq!(
            res.status.code(),
            Some(0),
            "expected ok for {ok:?}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn batch_remove_tarball_scopes_honor_rollback_backup_policy() {
    let ctx_no_bkp = TarballBatchCtx::new(
        "[sources]\nenabled = [\"tarball\"]\n[tarball]\nscope = \"user\"\n[rollback]\nbackup_on_overwrite = false\n",
        "tb-no-bkp.toml",
    );
    let env_no = ctx_no_bkp.env_with(ctx_no_bkp.cfg_s.as_str());
    for pkg in ["nb1", "nb2", "nb3"] {
        seed_tarball_install(&ctx_no_bkp.mock, &env_no, pkg, "--user");
    }
    let rm_spec = run_rpmx(
        &ctx_no_bkp.mock.dir,
        &env_no,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--target-spec",
            "tarball:user=nb1",
        ],
    );
    assert_eq!(rm_spec.status.code(), Some(0));
    let rm_auto = run_rpmx(
        &ctx_no_bkp.mock.dir,
        &env_no,
        &["--output", "json", "--yes", "remove", "nb2", "nb3"],
    );
    assert_eq!(rm_auto.status.code(), Some(0));
    let store_no = rpmx_core::state::StateStore::with_paths(
        PathBuf::from(&ctx_no_bkp.udb_s),
        PathBuf::from(&ctx_no_bkp.sdb_s),
    );
    assert_eq!(
        store_no
            .list_journal(Some(rpmx_core::state::StateScope::User), Some("tarball"))
            .unwrap()
            .len(),
        0
    );

    let ctx_cap = TarballBatchCtx::new(
        "[sources]\nenabled = [\"tarball\"]\n[tarball]\nscope = \"user\"\n[rollback]\nbackup_on_overwrite = true\nmax_backups = 1\n",
        "tb-cap.toml",
    );
    let env_cap = ctx_cap.env_with(ctx_cap.cfg_s.as_str());
    for pkg in ["cp1", "cp2", "cp3", "cp4"] {
        seed_tarball_install(&ctx_cap.mock, &env_cap, pkg, "--user");
    }
    assert_eq!(
        run_rpmx(
            &ctx_cap.mock.dir,
            &env_cap,
            &[
                "--output",
                "json",
                "--yes",
                "remove",
                "--target-spec",
                "tarball:user=cp1",
                "--target-spec",
                "tarball:user=cp2",
            ],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_rpmx(
            &ctx_cap.mock.dir,
            &env_cap,
            &["--output", "json", "--yes", "remove", "cp3", "cp4"],
        )
        .status
        .code(),
        Some(0)
    );
    let store_cap = rpmx_core::state::StateStore::with_paths(
        PathBuf::from(&ctx_cap.udb_s),
        PathBuf::from(&ctx_cap.sdb_s),
    );
    let active: Vec<_> = store_cap
        .list_journal(Some(rpmx_core::state::StateScope::User), Some("tarball"))
        .unwrap()
        .into_iter()
        .filter(|e| e.backup_dir.is_some())
        .collect();
    assert_eq!(active.len(), 1);
}
