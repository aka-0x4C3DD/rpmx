use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn fixture_path(name: &str) -> String {
    format!(
        "{}/../../tests/fixtures/os-release/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

struct MockEnv {
    dir: PathBuf,
}

impl MockEnv {
    fn new(os_release_fixture: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpmx-cli-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create mock dir");
        fs::copy(fixture_path(os_release_fixture), dir.join("os-release")).expect("copy fixture");
        Self { dir }
    }

    fn write_script(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }
}

impl Drop for MockEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn parse_ndjson(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid ndjson line"))
        .collect()
}

fn run_rpmx(mock: &Path, extra_env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rpmx"));
    cmd.args(args)
        .env("MOCK_BACKEND", mock)
        .env_remove("RPMX_OS_RELEASE")
        .env_remove("RPMX_OSTREE_BOOTED")
        .env_remove("RPMX_ROOT_RO")
        .env("RPMX_ASSUME_ROOT", "0")
        .env_remove("RPMX_PKEXEC");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run rpmx")
}

#[test]
fn search_and_updates_emit_v1_items_on_fedora_dnf5() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
case "$1" in
  search)
    echo "ripgrep.x86_64 : Fast line search"
    ;;
  check-update)
    echo "ripgrep.x86_64 14.1.2-1.fc41 updates"
    exit 100
    ;;
  *)
    exit 0
    ;;
esac
"#,
    );

    let search_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "ripgrep"],
    );
    assert_eq!(search_out.status.code(), Some(0));
    let lines = parse_ndjson(&search_out.stdout);
    assert_eq!(lines[0]["type"], "start");
    assert_eq!(lines[1]["type"], "item");
    assert_eq!(lines[1]["kind"], "package");
    assert_eq!(lines[1]["data"]["name"], "ripgrep");
    assert_eq!(lines[2]["type"], "done");

    let updates_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "list", "--updates"],
    );
    assert_eq!(updates_out.status.code(), Some(0));
    let u_lines = parse_ndjson(&updates_out.stdout);
    assert_eq!(u_lines[1]["data"]["version"], "14.1.2-1.fc41");
}

#[test]
fn install_requires_confirmation_then_elevates_with_pkexec_on_yes() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
echo "$@" >> "$(dirname "$0")/dnf5.log"
if [ "$1" = "install" ] && [ "$2" = "--assumeno" ]; then
  echo "Installing:"
  echo " ripgrep x86_64 14.1.1-1.fc41 fedora 1.5 MiB"
  echo "Operation aborted."
  exit 1
fi
exit 0
"#,
    );
    mock.write_script(
        "pkexec",
        r#"
echo "$@" >> "$(dirname "$0")/pkexec.log"
exec "$@"
"#,
    );

    // Phase 1: without --yes, plans unprivileged and exits 10 with confirm-required.
    let plan_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "install", "ripgrep"],
    );
    assert_eq!(plan_out.status.code(), Some(10));
    let lines = parse_ndjson(&plan_out.stdout);
    assert_eq!(lines[1]["type"], "confirm-required");
    assert_eq!(lines[1]["requires_elevation"], true);
    assert_eq!(lines[2]["type"], "done");
    assert_eq!(lines[2]["exit_code"], 10);
    assert!(!mock.dir.join("pkexec.log").exists());

    // Phase 2: with --yes, invokes pkexec once and exits 0.
    let apply_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "--yes", "install", "ripgrep"],
    );
    assert_eq!(apply_out.status.code(), Some(0));
    let a_lines = parse_ndjson(&apply_out.stdout);
    assert_eq!(a_lines[1]["type"], "done");
    assert_eq!(a_lines[1]["ok"], true);
    let pkexec_log = fs::read_to_string(mock.dir.join("pkexec.log")).expect("pkexec invoked");
    assert!(pkexec_log.contains("install -y ripgrep"));
}

#[test]
fn pkexec_dismissal_maps_to_exit_code_12() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script("pkexec", "echo 'Dismissed' >&2\nexit 126");

    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "--yes", "install", "ripgrep"],
    );
    assert_eq!(out.status.code(), Some(12));
    let lines = parse_ndjson(&out.stdout);
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["code"], "elevation_failed");
    assert_eq!(lines[2]["exit_code"], 12);
}

#[test]
fn zypper_upgrade_uses_dup_on_tumbleweed_and_up_on_leap() {
    let tw = MockEnv::new("opensuse-tumbleweed");
    tw.write_script(
        "zypper",
        r#"echo "$@" >> "$(dirname "$0")/zypper.log"
exit 0"#,
    );
    let tw_out = run_rpmx(&tw.dir, &[], &["--output", "json", "--yes", "upgrade"]);
    assert_eq!(tw_out.status.code(), Some(0));
    let tw_log = fs::read_to_string(tw.dir.join("zypper.log")).expect("tw log");
    assert!(tw_log.contains("--non-interactive dup -y"));

    let leap = MockEnv::new("opensuse-leap-15.6");
    leap.write_script(
        "zypper",
        r#"echo "$@" >> "$(dirname "$0")/zypper.log"
exit 0"#,
    );
    let leap_out = run_rpmx(&leap.dir, &[], &["--output", "json", "--yes", "upgrade"]);
    assert_eq!(leap_out.status.code(), Some(0));
    let leap_log = fs::read_to_string(leap.dir.join("zypper.log")).expect("leap log");
    assert!(leap_log.contains("--non-interactive up -y"));
}

#[test]
fn immutable_backends_report_staged_and_reboot_required() {
    let sb = MockEnv::new("fedora-41-silverblue");
    sb.write_script("rpm-ostree", "exit 0");
    let sb_out = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "--yes", "install", "vim"],
    );
    assert_eq!(sb_out.status.code(), Some(0));
    let sb_lines = parse_ndjson(&sb_out.stdout);
    assert_eq!(sb_lines[1]["type"], "done");
    assert_eq!(sb_lines[1]["staged"], true);
    assert_eq!(sb_lines[1]["reboot_required"], true);

    let aeon = MockEnv::new("opensuse-aeon");
    aeon.write_script("transactional-update", "exit 0");
    let aeon_out = run_rpmx(
        &aeon.dir,
        &[],
        &["--output", "json", "--yes", "remove", "ripgrep"],
    );
    assert_eq!(aeon_out.status.code(), Some(0));
    let aeon_lines = parse_ndjson(&aeon_out.stdout);
    assert_eq!(aeon_lines[1]["staged"], true);
    assert_eq!(aeon_lines[1]["reboot_required"], true);
}

#[test]
fn rejects_unknown_source_override_with_clear_error() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "search",
            "ripgrep",
            "--from",
            "nonexistent",
        ],
    );
    assert_eq!(out.status.code(), Some(15));
    let lines = parse_ndjson(&out.stdout);
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["code"], "unknown_source");

    let cross = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "sources", "list", "--from", "obs"],
    );
    assert_eq!(cross.status.code(), Some(15));
}

#[cfg(feature = "provider-flatpak")]
fn setup_multi_source_mock() -> (MockEnv, String) {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "search" ]; then
  echo "ripgrep.x86_64 : Native grep tool"
fi
exit 0
"#,
    );
    mock.write_script(
        "flatpak",
        r#"
echo "$@" >> "$(dirname "$0")/flatpak.log"
case "$2" in
  search)
    echo "org.example.App	Example	1.0	Flatpak example app"
    ;;
  install)
    exit 0
    ;;
esac
exit 0
"#,
    );
    mock.write_script(
        "pkexec",
        r#"
echo "$@" >> "$(dirname "$0")/pkexec.log"
exec "$@"
"#,
    );

    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        r#"
[sources]
priority = ["flatpak", "native"]
enabled = ["native", "flatpak"]

[flatpak]
scope = "user"
"#,
    )
    .expect("write config");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    (mock, cfg_str)
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn routes_search_and_user_flatpak_via_config_priority() {
    let (mock, cfg_str) = setup_multi_source_mock();

    let search_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_str)],
        &["--output", "json", "search", "example"],
    );
    assert_eq!(search_out.status.code(), Some(0));
    let lines = parse_ndjson(&search_out.stdout);
    assert_eq!(lines[1]["data"]["source"], "flatpak");
    assert_eq!(lines[2]["data"]["source"], "native");

    let plan_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_str)],
        &["--output", "json", "install", "org.example.App"],
    );
    assert_eq!(plan_out.status.code(), Some(10));
    let p_lines = parse_ndjson(&plan_out.stdout);
    assert_eq!(p_lines[1]["source"], "flatpak");
    assert_eq!(p_lines[1]["requires_elevation"], false);

    let apply_out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_str)],
        &["--output", "json", "--yes", "install", "org.example.App"],
    );
    assert_eq!(apply_out.status.code(), Some(0));
    assert!(!mock.dir.join("pkexec.log").exists());
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn system_flatpak_install_elevates_with_pkexec() {
    let (mock, cfg_str) = setup_multi_source_mock();

    let sys_plan = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_str)],
        &[
            "--output",
            "json",
            "--system",
            "install",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(sys_plan.status.code(), Some(10));
    let sp_lines = parse_ndjson(&sys_plan.stdout);
    assert_eq!(sp_lines[1]["requires_elevation"], true);

    let sys_apply = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", &cfg_str)],
        &[
            "--output",
            "json",
            "--yes",
            "--system",
            "install",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(sys_apply.status.code(), Some(0));
    let pk_log = fs::read_to_string(mock.dir.join("pkexec.log")).expect("pkexec used for --system");
    assert!(pk_log.contains("--system install --noninteractive -y org.example.App"));
}

#[test]
fn zypper_history_falls_back_to_zypp_history_when_snapper_missing() {
    let mock = MockEnv::new("opensuse-tumbleweed");
    mock.write_script("zypper", "exit 0");
    let hist_file = mock.dir.join("zypp-history");
    fs::write(
        &hist_file,
        "\
# comment
2026-11-29 04:41:35|command|root@host|'zypper' '--non-interactive' 'in' '-y' 'tree'|
2026-11-29 04:41:35|install|tree|2.3.2-1.3|x86_64|root@host|repo-oss|sha256|
",
    )
    .expect("write zypp history");

    let hist_str = hist_file.to_string_lossy().into_owned();
    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_ZYPP_HISTORY", &hist_str)],
        &["--output", "json", "history"],
    );
    assert_eq!(out.status.code(), Some(0));
    let lines = parse_ndjson(&out.stdout);
    assert_eq!(lines[1]["type"], "item");
    assert_eq!(lines[1]["kind"], "history-entry");
    assert_eq!(lines[1]["data"]["timestamp"], "2026-11-29 04:41:35");
    assert!(
        lines[1]["data"]["command"]
            .as_str()
            .unwrap_or("")
            .contains("zypper")
    );
    assert_eq!(lines[2]["type"], "item");
    assert_eq!(lines[2]["data"]["command"], "install tree");
}

#[test]
fn broken_pipe_exits_cleanly_without_panic() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
i=1
while [ "$i" -le 500 ]; do
  echo "pkg$i.x86_64 1.0-1 fedora"
  i=$((i + 1))
done
"#,
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["--output", "json", "list", "--installed"])
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OSTREE_BOOTED", "0")
        .env_remove("RPMX_OS_RELEASE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rpmx");

    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    let _ = reader.read_line(&mut first_line).expect("read first line");
    drop(reader);

    let output = child.wait_with_output().expect("wait child");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "unexpected broken-pipe panic: {stderr}"
    );
}

#[cfg(feature = "provider-copr")]
#[test]
fn copr_search_and_disable_route_via_cli() {
    let fedora = MockEnv::new("fedora-41-workstation");
    fedora.write_script(
        "dnf5",
        r#"
if [ "$1" = "copr" ] && [ "$2" = "list" ]; then
  echo "copr.fedorainfracloud.org/atim/lazygit"
fi
echo "$@" >> "$(dirname "$0")/dnf5.log"
exit 0
"#,
    );
    fedora.write_script(
        "curl",
        r#"echo '{"items":[{"full_name":"atim/lazygit","description":"Git TUI"}]}'"#,
    );
    fedora.write_script(
        "pkexec",
        r#"echo "$@" >> "$(dirname "$0")/pkexec.log"; exec "$@""#,
    );

    let copr_search = run_rpmx(
        &fedora.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "lazygit", "--from", "copr"],
    );
    assert_eq!(copr_search.status.code(), Some(0));
    let s_lines = parse_ndjson(&copr_search.stdout);
    assert_eq!(s_lines[1]["data"]["source"], "copr");
    assert_eq!(s_lines[1]["data"]["name"], "atim/lazygit");

    let copr_disable = run_rpmx(
        &fedora.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "--yes",
            "sources",
            "disable",
            "atim/lazygit",
            "--from",
            "copr",
        ],
    );
    assert_eq!(copr_disable.status.code(), Some(0));
    let pk_log = fs::read_to_string(fedora.dir.join("pkexec.log")).expect("pkexec log");
    assert!(pk_log.contains("copr disable atim/lazygit"));
}

#[cfg(feature = "provider-obs")]
#[test]
fn obs_sources_add_routes_via_cli() {
    let suse = MockEnv::new("opensuse-tumbleweed");
    suse.write_script(
        "zypper",
        r#"
echo "$@" >> "$(dirname "$0")/zypper.log"
if [ "$2" = "--xmlout" ] && [ "$3" = "lr" ]; then
  echo '<?xml version="1.0"?><stream><repo-list><repo alias="devel_tools" name="devel:tools" enabled="1"><url>https://download.opensuse.org/repositories/devel:/tools/openSUSE_Tumbleweed/</url></repo></repo-list></stream>'
fi
exit 0
"#,
    );
    suse.write_script(
        "pkexec",
        r#"echo "$@" >> "$(dirname "$0")/pkexec.log"; exec "$@""#,
    );
    let obs_add = run_rpmx(
        &suse.dir,
        &[],
        &[
            "--output",
            "json",
            "--yes",
            "sources",
            "add",
            "devel:tools",
            "--from",
            "obs",
        ],
    );
    assert_eq!(obs_add.status.code(), Some(0));
    let suse_log = fs::read_to_string(suse.dir.join("zypper.log")).expect("zypper log");
    assert!(suse_log.contains("devel:tools.repo"));
}

#[test]
fn remove_refuses_user_scope_for_native_before_invoking_backend() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", r#"touch "$(dirname "$0")/dnf5.log""#);
    mock.write_script("pkexec", r#"touch "$(dirname "$0")/pkexec.log""#);
    for mode in ["--yes", "--dry-run"] {
        let output = run_rpmx(
            &mock.dir,
            &[("RPMX_OSTREE_BOOTED", "0")],
            &[
                "--output", "json", "--user", mode, "remove", "--from", "native", "example",
            ],
        );
        assert_eq!(output.status.code(), Some(1));
        assert!(
            parse_ndjson(&output.stdout)
                .iter()
                .any(|e| e["code"] == "unsupported_operation")
        );
    }
    assert!(!mock.dir.join("pkexec.log").exists());
    assert!(!mock.dir.join("dnf5.log").exists());
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_auto_routes_via_cli_without_elevation() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("sha256sum", r#"exec sha256sum "$@""#);
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "info" ]; then
  exit 1
fi
exit 0
"#,
    );
    mock.write_script(
        "pkexec",
        r#"echo "$@" >> "$(dirname "$0")/pkexec.log"; exec "$@""#,
    );

    let app_dir = mock.dir.join("appimages");
    let desk_dir = mock.dir.join("applications");
    let user_db = mock.dir.join("user-state.db");
    let sys_db = mock.dir.join("sys-state.db");
    let app_src = mock.dir.join("DemoApp.AppImage");
    fs::write(&app_src, "#!/bin/sh\necho demo\n").expect("write appimage");

    let app_dir_s = app_dir.to_string_lossy().into_owned();
    let desk_dir_s = desk_dir.to_string_lossy().into_owned();
    let user_db_s = user_db.to_string_lossy().into_owned();
    let sys_db_s = sys_db.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_APPIMAGE_DIR", app_dir_s.as_str()),
        ("RPMX_APPLICATIONS_DIR", desk_dir_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];

    let app_install = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "install",
            &app_src.to_string_lossy(),
        ],
    );
    assert_eq!(app_install.status.code(), Some(0));
    assert!(app_dir.join("DemoApp.AppImage").is_file());
    assert!(!mock.dir.join("pkexec.log").exists());

    let app_info = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "info", "DemoApp"],
    );
    assert_eq!(app_info.status.code(), Some(0));
    let i_lines = parse_ndjson(&app_info.stdout);
    assert_eq!(i_lines[1]["kind"], "package-info");
    assert_eq!(i_lines[1]["data"]["source"], "appimage");

    let system_remove = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output", "json", "--yes", "--system", "remove", "--from", "appimage", "DemoApp",
        ],
    );
    assert_eq!(system_remove.status.code(), Some(1));
    assert!(app_dir.join("DemoApp.AppImage").is_file());

    mock.write_script("dnf5", r#"touch "$(dirname "$0")/dnf5.log""#);
    let user_plan = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "--user", "remove", "DemoApp"],
    );
    assert_eq!(user_plan.status.code(), Some(10));
    assert_eq!(parse_ndjson(&user_plan.stdout)[1]["source"], "appimage");
    assert!(!mock.dir.join("dnf5.log").exists());

    let app_rm = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "--yes", "remove", "DemoApp"],
    );
    assert_eq!(app_rm.status.code(), Some(0));
    assert!(!app_dir.join("DemoApp.AppImage").exists());
}

#[cfg(feature = "provider-tarball")]
fn build_mock_tarball(base: &Path) -> (PathBuf, String) {
    let stage_root = base.join("tar-stage");
    fs::create_dir_all(stage_root.join("demo/bin")).expect("mkdir tar bin");
    let tool = stage_root.join("demo/bin/demotool");
    fs::write(&tool, "#!/bin/sh\necho tool\n").expect("write tool");
    #[cfg(unix)]
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let tar_path = base.join("demotool-1.0.tar.gz");
    assert!(
        Command::new("tar")
            .args(["-czf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&stage_root)
            .arg(".")
            .status()
            .expect("tar")
            .success()
    );
    let sha_out = Command::new("sha256sum")
        .arg(&tar_path)
        .output()
        .expect("sha256sum");
    let sha_hex = String::from_utf8_lossy(&sha_out.stdout)
        .split_whitespace()
        .next()
        .expect("digest")
        .to_owned();
    (tar_path, sha_hex)
}

#[cfg(feature = "provider-tarball")]
fn write_mock_tarball_tools(mock: &MockEnv) {
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "pkexec",
        r#"
echo "$@" >> "$(dirname "$0")/pkexec.log"
RPMX_ASSUME_ROOT=1 exec "$@"
"#,
    );
    mock.write_script("tar", r#"exec tar "$@""#);
    mock.write_script("sha256sum", r#"exec sha256sum "$@""#);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn require_sha256_allows_planning_but_blocks_unchecked_tarball_apply_before_elevation() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let (archive, digest) = build_mock_tarball(&mock.dir);
    let config = mock.dir.join("config.toml");
    fs::write(&config, "[security]\nrequire_sha256 = true\n").unwrap();
    let prefix = mock.dir.join("prefix");
    let user_db = mock.dir.join("user.db");
    let system_db = mock.dir.join("system.db");
    let env = [
        ("RPMX_CONFIG", config.to_str().unwrap()),
        ("RPMX_USER_PREFIX", prefix.to_str().unwrap()),
        ("RPMX_SYSTEM_PREFIX", prefix.to_str().unwrap()),
        ("RPMX_USER_STATE_DB", user_db.to_str().unwrap()),
        ("RPMX_SYSTEM_STATE_DB", system_db.to_str().unwrap()),
    ];
    let path = archive.to_str().unwrap();
    for scope in ["--user", "--system"] {
        let plan = run_rpmx(
            &mock.dir,
            &env,
            &["--output", "json", scope, "install", path],
        );
        assert_eq!(plan.status.code(), Some(10));
        let unchecked = run_rpmx(
            &mock.dir,
            &env,
            &["--output", "json", scope, "--yes", "install", path],
        );
        assert_eq!(unchecked.status.code(), Some(2));
        assert!(
            parse_ndjson(&unchecked.stdout)
                .iter()
                .any(|e| e["code"] == "checksum_required")
        );
        assert!(!prefix.join("bin/demotool").exists());
        assert!(!mock.dir.join("pkexec.log").exists());
    }
    let checked = run_rpmx(
        &mock.dir,
        &env,
        &[
            "--output", "json", "--user", "--yes", "install", "--from", "tarball", "--sha256",
            &digest, path,
        ],
    );
    assert_eq!(checked.status.code(), Some(0));
    assert!(prefix.join("bin/demotool").is_file());
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_system_uses_single_pkexec_and_history_merges_readonly() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);

    let sys_prefix = mock.dir.join("sys-local");
    let user_db = mock.dir.join("user-state.db");
    let sys_db = mock.dir.join("sys-state.db");
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);

    let sys_prefix_s = sys_prefix.to_string_lossy().into_owned();
    let user_db_s = user_db.to_string_lossy().into_owned();
    let sys_db_s = sys_db.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_SYSTEM_PREFIX", sys_prefix_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];

    let tar_plan = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--system",
            "install",
            "--sha256",
            &sha_hex,
            &tar_path.to_string_lossy(),
        ],
    );
    assert_eq!(tar_plan.status.code(), Some(10));
    let tp_lines = parse_ndjson(&tar_plan.stdout);
    assert_eq!(tp_lines[1]["source"], "tarball");
    assert_eq!(tp_lines[1]["requires_elevation"], true);

    let tar_apply = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--system",
            "--yes",
            "install",
            "--sha256",
            &sha_hex,
            &tar_path.to_string_lossy(),
        ],
    );
    assert_eq!(
        tar_apply.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tar_apply.stdout),
        String::from_utf8_lossy(&tar_apply.stderr)
    );
    assert!(sys_prefix.join("bin/demotool").is_file());
    let apply_lines = parse_ndjson(&tar_apply.stdout);
    assert_eq!(
        apply_lines.iter().filter(|v| v["type"] == "start").count(),
        1
    );

    let pk_lines: Vec<String> = fs::read_to_string(mock.dir.join("pkexec.log"))
        .expect("pkexec used once")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(pk_lines.len(), 1);

    let hist = run_rpmx(&mock.dir, &env_vars, &["--output", "json", "history"]);
    assert_eq!(hist.status.code(), Some(0));
    assert!(
        !user_db.exists(),
        "read-only history must not create user DB"
    );
    let h_lines = parse_ndjson(&hist.stdout);
    assert!(h_lines.iter().any(|v| {
        v["kind"] == "history-entry"
            && v["data"]["command"]
                .as_str()
                .is_some_and(|c| c.contains("demotool"))
    }));
}

#[test]
fn elevated_config_write_cannot_use_an_explicit_user_path() {
    let mock = MockEnv::new("fedora-41-workstation");
    let config = mock.dir.join("config.toml");
    fs::write(&config, "offline = false\n").unwrap();
    let out = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_CONFIG", config.to_str().unwrap()),
            ("RPMX_ASSUME_ROOT", "1"),
            ("PKEXEC_UID", "1000"),
        ],
        &["--output", "json", "config", "set", "offline", "true"],
    );
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(config).unwrap(), "offline = false\n");
}

#[cfg(feature = "provider-tarball")]
#[test]
fn worker_refuses_to_run_unprivileged_before_staging_an_archive() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let (archive, _) = build_mock_tarball(&mock.dir);
    let prefix = mock.dir.join("prefix");
    let db = mock.dir.join("state.db");
    let out = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_SYSTEM_PREFIX", prefix.to_str().unwrap()),
            ("RPMX_SYSTEM_STATE_DB", db.to_str().unwrap()),
        ],
        &[
            "--elevated-worker",
            "--output",
            "json",
            "--system",
            "--yes",
            "install",
            "--from",
            "tarball",
            archive.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(12));
    assert!(!prefix.exists());
    assert!(!db.exists());
}

#[test]
fn elevated_worker_rejects_untrusted_commands_flags_and_user_scope() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");

    for bad_args in [
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "upgrade",
        ],
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "install",
            "--from",
            "native",
            "ripgrep",
        ],
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--yes",
            "--user",
            "remove",
            "--from",
            "tarball",
            "foo",
        ],
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "remove",
            "--from",
            "tarball",
            "foo",
        ],
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "-rf",
        ],
        vec![
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "--delete-data",
            "foo",
        ],
    ] {
        let out = run_rpmx(&mock.dir, &[], &bad_args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error exit 2 for {bad_args:?}, got {:?}",
            out.status.code()
        );
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_elevation_always_forwards_from_tarball_without_relying_on_user_config() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let sys_prefix = mock.dir.join("sys-local");
    let sys_db = mock.dir.join("sys-state.db");
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);
    let broken_cfg = mock.dir.join("invalid-user-config.toml");
    fs::write(&broken_cfg, "broken = [unclosed").expect("write invalid cfg");

    // Corrupt RPMX_CONFIG inside pkexec worker proves worker ignores user config/HOME.
    mock.write_script(
        "pkexec",
        &format!(
            "echo \"$@\" >> \"$(dirname \"$0\")/pkexec.log\"\nunset HOME\nRPMX_CONFIG='{}' RPMX_ASSUME_ROOT=1 exec \"$@\"\n",
            broken_cfg.display()
        ),
    );

    let sys_prefix_s = sys_prefix.to_string_lossy().into_owned();
    let sys_db_s = sys_db.to_string_lossy().into_owned();
    let tar_apply = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_SYSTEM_PREFIX", sys_prefix_s.as_str()),
            ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
        ],
        &[
            "--output",
            "json",
            "--system",
            "--yes",
            "install",
            "--sha256",
            &sha_hex,
            &tar_path.to_string_lossy(),
        ],
    );
    assert_eq!(
        tar_apply.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tar_apply.stdout),
        String::from_utf8_lossy(&tar_apply.stderr)
    );
    let pk_log = fs::read_to_string(mock.dir.join("pkexec.log")).expect("pkexec log");
    assert!(pk_log.contains("--elevated-worker"));
    assert!(pk_log.contains("--from tarball"));
    assert!(pk_log.contains("--system"));

    // Verify missing native backend binary under MOCK_BACKEND maps cleanly to exit code 15.
    let missing = MockEnv::new("fedora-41-workstation");
    let missing_out = run_rpmx(
        &missing.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "--from", "native", "ripgrep"],
    );
    assert_eq!(missing_out.status.code(), Some(15));
}

#[test]
fn pkexec_dismissal_and_missing_backend_map_cleanly_across_all_backend_families() {
    for (fixture, extra_env, args, backend_bin) in [
        (
            "fedora-41-workstation",
            vec![("RPMX_OSTREE_BOOTED", "0")],
            vec!["--output", "json", "--yes", "install", "ripgrep"],
            "dnf5",
        ),
        (
            "opensuse-tumbleweed",
            vec![],
            vec!["--output", "json", "--yes", "install", "ripgrep"],
            "zypper",
        ),
        (
            "fedora-41-silverblue",
            vec![("RPMX_OSTREE_BOOTED", "1")],
            vec!["--output", "json", "--yes", "upgrade"],
            "rpm-ostree",
        ),
        (
            "opensuse-aeon",
            vec![],
            vec!["--output", "json", "--yes", "upgrade"],
            "transactional-update",
        ),
        #[cfg(feature = "provider-flatpak")]
        (
            "fedora-41-workstation",
            vec![("RPMX_OSTREE_BOOTED", "0")],
            vec![
                "--output", "json", "--system", "--yes", "update", "--from", "flatpak",
            ],
            "flatpak",
        ),
    ] {
        // Missing backend binary -> ExitCode::NotFound (15)
        let missing = MockEnv::new(fixture);
        if backend_bin != "dnf5" {
            missing.write_script("dnf5", "exit 0");
        }
        let miss_out = run_rpmx(&missing.dir, &extra_env, &args);
        assert_eq!(
            miss_out.status.code(),
            Some(15),
            "expected missing {backend_bin} exit 15 on {fixture}"
        );

        // Dismissed pkexec prompt -> ExitCode::ElevationFailed (12)
        let denied = MockEnv::new(fixture);
        if backend_bin != "dnf5" {
            denied.write_script("dnf5", "exit 0");
        }
        denied.write_script(backend_bin, "exit 0");
        denied.write_script("pkexec", "echo 'Dismissed' >&2\nexit 126");
        let deny_out = run_rpmx(&denied.dir, &extra_env, &args);
        assert_eq!(
            deny_out.status.code(),
            Some(12),
            "expected pkexec dismissal exit 12 for {backend_bin} on {fixture}"
        );
    }
}

#[test]
fn config_cli_lists_gets_sets_resets_exports_and_imports_atomically() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    let cfg_path = mock.dir.join("rpmx-config.toml");
    let export_path = mock.dir.join("exported.toml");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let export_s = export_path.to_string_lossy().into_owned();
    let env_vars = [("RPMX_CONFIG", cfg_s.as_str())];

    let set_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "config",
            "set",
            "downloads.parallel",
            "11",
        ],
    );
    assert_eq!(set_out.status.code(), Some(0));
    assert!(cfg_path.is_file());

    let get_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "get", "downloads.parallel"],
    );
    assert_eq!(get_out.status.code(), Some(0));
    let get_lines = parse_ndjson(&get_out.stdout);
    assert!(get_lines.iter().any(|v| {
        v["kind"] == "config-entry"
            && v["data"]["key"] == "downloads.parallel"
            && v["data"]["value"] == "11"
    }));

    let export_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "export", &export_s],
    );
    assert_eq!(export_out.status.code(), Some(0));
    assert!(export_path.is_file());

    let reset_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "reset", "downloads.parallel"],
    );
    assert_eq!(reset_out.status.code(), Some(0));

    let get_reset = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "get", "downloads.parallel"],
    );
    let reset_lines = parse_ndjson(&get_reset.stdout);
    assert!(reset_lines.iter().any(|v| {
        v["kind"] == "config-entry"
            && v["data"]["key"] == "downloads.parallel"
            && v["data"]["value"] == "5"
    }));

    let import_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "import", &export_s],
    );
    assert_eq!(import_out.status.code(), Some(0));

    let list_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "config", "list"],
    );
    assert_eq!(list_out.status.code(), Some(0));
    let list_lines = parse_ndjson(&list_out.stdout);
    assert!(list_lines.iter().any(|v| {
        v["kind"] == "config-entry"
            && v["data"]["key"] == "downloads.parallel"
            && v["data"]["value"] == "11"
    }));
}

#[test]
fn search_provides_and_file_flag_route_through_native_adapter() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "provides" ]; then
  echo "ripgrep-14.1.1-1.fc45.x86_64 : Line oriented search tool"
  echo "Repo : fedora"
fi
"#,
    );

    let out_provides = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "--provides", "/usr/bin/rg"],
    );
    assert_eq!(out_provides.status.code(), Some(0));
    let lines = parse_ndjson(&out_provides.stdout);
    assert!(lines.iter().any(|v| {
        v["type"] == "item" && v["kind"] == "package" && v["data"]["name"] == "ripgrep"
    }));

    let out_file = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "--file", "/usr/bin/rg"],
    );
    assert_eq!(out_file.status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn streaming_progress_and_sigterm_cancellation_return_exit_14() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::Duration;

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
case " $* " in
  *" --assumeno "*) exit 0 ;;
esac
echo "[ 25%] Downloading ripgrep"
echo "[ 75%] Installing ripgrep"
sleep 15
"#,
    );
    mock.write_script("pkexec", r#"exec "$@""#);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OS_RELEASE", fixture_path("fedora-41-workstation"))
        .env("RPMX_OSTREE_BOOTED", "0")
        .env("RPMX_ASSUME_ROOT", "0")
        .args(["--output", "json", "--yes", "install", "ripgrep"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rpmx");

    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);
    let mut seen_progress = false;
    let mut lines = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let trimmed = line.trim().to_owned();
        if !trimmed.is_empty() {
            lines.push(trimmed.clone());
            if trimmed.contains("\"type\":\"progress\"") {
                seen_progress = true;
                let pid = child.id().to_string();
                let _ = Command::new("kill").args(["-TERM", &pid]).status();
            }
        }
        line.clear();
        if lines.len() > 20 {
            break;
        }
    }

    let status = child.wait().expect("wait cancelled rpmx");
    assert!(
        seen_progress,
        "expected live Event::Progress before signal exit; saw: {lines:?}"
    );
    assert_eq!(status.code(), Some(14), "SIGTERM must exit 14");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("\"type\":\"done\"") && l.contains("\"exit_code\":14")),
        "expected done exit_code 14 in stream: {lines:?}"
    );
    std::thread::sleep(Duration::from_millis(50));
}

#[test]
fn diagnostics_writes_redacted_log_exports_bundle_and_emits_issue_url() {
    let mock = MockEnv::new("fedora-41-workstation");
    let log_dir = mock.dir.join("state-logs");
    let export_path = mock.dir.join("diag-report.md");
    let home_dir = mock.dir.join("user-home");
    fs::create_dir_all(&home_dir).expect("create fake home");

    mock.write_script(
        "dnf5",
        r#"
echo "curl https://bob:supersecret@example.invalid/repo" >&2
echo "ripgrep.x86_64 14.1.1-1 fedora"
"#,
    );

    let log_dir_s = log_dir.to_string_lossy().into_owned();
    let export_s = export_path.to_string_lossy().into_owned();
    let home_s = home_dir.to_string_lossy().into_owned();

    let search_out = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_LOG_DIR", &log_dir_s),
            ("HOME", &home_s),
            ("USER", "bob"),
        ],
        &["-v", "--output", "json", "search", "ripgrep"],
    );
    assert_eq!(search_out.status.code(), Some(0));
    let search_stderr = String::from_utf8_lossy(&search_out.stderr);
    assert!(search_stderr.contains("[rpmx] exec:"), "{search_stderr}");

    let log_text = fs::read_to_string(log_dir.join("rpmx.log")).expect("rpmx.log written");
    assert!(!log_text.contains("supersecret"), "{log_text}");
    assert!(!log_text.contains(&home_s), "{log_text}");

    let diag_out = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_LOG_DIR", &log_dir_s),
            ("HOME", &home_s),
            ("USER", "bob"),
        ],
        &[
            "--output",
            "json",
            "diagnostics",
            "--template",
            "bug",
            "--export",
            &export_s,
        ],
    );
    assert_eq!(diag_out.status.code(), Some(0));
    let lines = parse_ndjson(&diag_out.stdout);
    let diag_item = lines
        .iter()
        .find(|v| v["type"] == "item" && v["kind"] == "diagnostics")
        .expect("diagnostics item emitted");
    let issue_url = diag_item["data"]["issue_url"].as_str().unwrap_or("");
    assert!(issue_url.contains("template=bug_report.yml"), "{issue_url}");
    assert!(issue_url.len() <= 4096, "url too long: {}", issue_url.len());

    let exported = fs::read_to_string(&export_path).expect("exported diagnostics file");
    assert!(exported.contains("Fedora Linux 41"), "{exported}");
    assert!(!exported.contains("supersecret"), "{exported}");
}

#[test]
fn streams_10000_ndjson_package_items_in_order_and_exits_0() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
i=0
while [ "$i" -lt 10000 ]; do
  printf 'pkg-%05d.x86_64 1.0-1 fedora\n' "$i"
  i=$((i + 1))
done
"#,
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OS_RELEASE", fixture_path("fedora-41-workstation"))
        .env("RPMX_OSTREE_BOOTED", "0")
        .env("RPMX_ASSUME_ROOT", "0")
        .args(["--output", "json", "list", "--installed"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn 10k stream");

    let reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut start_seen = false;
    let mut item_count = 0usize;
    let mut done_exit = None;

    for line in reader.lines() {
        let line = line.expect("read stream line");
        let parsed: Value = serde_json::from_str(&line).expect("valid ndjson line");
        match parsed["type"].as_str() {
            Some("start") => start_seen = true,
            Some("item") => item_count += 1,
            Some("done") => done_exit = parsed["exit_code"].as_i64(),
            _ => {}
        }
    }

    let status = child.wait().expect("wait 10k stream");
    assert_eq!(status.code(), Some(0));
    assert!(start_seen);
    assert_eq!(item_count, 10_000);
    assert_eq!(done_exit, Some(0));
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn flatpak_ask_scope_rejects_yes_without_explicit_user_or_system_flag() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "flatpak",
        r#"
case " $* " in
  *" search "*) printf 'Example App\torg.example.App\t1.0\tflathub\tExample flatpak\n' ;;
esac
exit 0
"#,
    );
    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[flatpak]\nscope = \"ask\"\n[tarball]\nscope = \"ask\"\n",
    )
    .expect("write ask config");
    let cfg_s = cfg_path.to_string_lossy().into_owned();

    // Without --yes, planning still prompts confirm-required cleanly.
    let plan_fp = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s)],
        &[
            "--output",
            "json",
            "install",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(plan_fp.status.code(), Some(10));

    // With --yes and neither --user nor --system, ask scope must reject (exit 2).
    let yes_fp = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s)],
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(yes_fp.status.code(), Some(2));
    let events = parse_ndjson(&yes_fp.stdout);
    assert!(
        events
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "ambiguous_scope"),
        "expected ambiguous_scope error event: {events:?}"
    );

    // Explicit --user overrides ask and succeeds.
    let explicit_user = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s)],
        &[
            "--output",
            "json",
            "--yes",
            "--user",
            "install",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(explicit_user.status.code(), Some(0));
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_ask_scope_rejects_yes_without_explicit_user_or_system_flag() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    let cfg_path = mock.dir.join("config.toml");
    fs::write(&cfg_path, "[tarball]\nscope = \"ask\"\n").expect("write ask config");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let dummy_tar = mock.dir.join("sample-1.0.tar.gz");
    fs::write(&dummy_tar, b"not-reached").expect("dummy tar placeholder");
    let dummy_s = dummy_tar.to_string_lossy().into_owned();
    let yes_tb = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s)],
        &[
            "--output", "json", "--yes", "install", "--from", "tarball", &dummy_s,
        ],
    );
    assert_eq!(yes_tb.status.code(), Some(2));
    let tb_events = parse_ndjson(&yes_tb.stdout);
    assert!(
        tb_events
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "ambiguous_scope"),
        "expected tarball ambiguous_scope error: {tb_events:?}"
    );
}

#[cfg(unix)]
#[test]
fn commit_stage_progress_marks_cancellable_false_and_defers_sigterm_until_completion() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
case " $* " in
  *" --assumeno "*) exit 0 ;;
esac
echo "[ 30%] Downloading ripgrep"
echo "Running transaction"
sleep 0.35
echo "[100%] Complete!"
"#,
    );
    mock.write_script("pkexec", r#"exec "$@""#);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OS_RELEASE", fixture_path("fedora-41-workstation"))
        .env("RPMX_OSTREE_BOOTED", "0")
        .env("RPMX_ASSUME_ROOT", "0")
        .args(["--output", "json", "--yes", "install", "ripgrep"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rpmx");

    let reader = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut seen_download_cancellable = false;
    let mut seen_commit_non_cancellable = false;
    let mut sent_sigterm = false;
    let mut events = Vec::new();

    for line in reader.lines() {
        let raw = line.expect("read line");
        let parsed: Value = serde_json::from_str(&raw).expect("valid ndjson");
        if parsed["type"] == "progress" {
            let msg = parsed["message"].as_str().unwrap_or("");
            if msg.contains("Downloading") && parsed["cancellable"] == true {
                seen_download_cancellable = true;
            }
            if msg.contains("Running transaction") && parsed["cancellable"] == false {
                seen_commit_non_cancellable = true;
                if !sent_sigterm {
                    sent_sigterm = true;
                    let pid = child.id().to_string();
                    let _ = Command::new("kill").args(["-TERM", &pid]).status();
                }
            }
        }
        events.push(parsed);
    }

    let status = child.wait().expect("wait completed commit");
    assert!(
        seen_download_cancellable,
        "expected cancellable=true download: {events:?}"
    );
    assert!(
        seen_commit_non_cancellable,
        "expected cancellable=false commit: {events:?}"
    );
    assert_eq!(
        status.code(),
        Some(0),
        "commit-stage SIGTERM must defer until completion: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|v| v["type"] == "done" && v["ok"] == true && v["exit_code"] == 0),
        "expected done ok=true after deferred cancel: {events:?}"
    );
}

#[test]
fn sources_list_tags_provider_source_and_preserves_v1_compat() {
    let legacy_json = r#"{"id":"fedora","name":"Fedora","enabled":true}"#;
    let parsed_legacy: rpmx_core::adapter::RepoSource =
        serde_json::from_str(legacy_json).expect("legacy RepoSource without source deserializes");
    assert_eq!(parsed_legacy.source, None);

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "repolist" ]; then
  echo "fedora   Fedora 41 - x86_64   enabled"
  exit 0
fi
exit 0
"#,
    );
    mock.write_script(
        "flatpak",
        r#"
case " $* " in
  *" remotes "*) printf 'flathub\tFlathub\thttps://dl.flathub.org/repo/\tsystem\n' ;;
esac
exit 0
"#,
    );
    let out = run_rpmx(&mock.dir, &[], &["--output", "json", "sources", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let events = parse_ndjson(&out.stdout);
    let sources: Vec<&Value> = events
        .iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "source")
        .collect();
    assert!(
        sources
            .iter()
            .any(|s| s["data"]["id"] == "fedora" && s["data"]["source"] == "native"),
        "expected native repo tagged with source=native: {sources:?}"
    );
    assert_eq!(
        sources
            .iter()
            .any(|s| s["data"]["id"] == "flathub" && s["data"]["source"] == "flatpak"),
        cfg!(feature = "provider-flatpak"),
        "Flatpak remotes must match the enabled providers: {sources:?}"
    );
}

#[test]
fn rollback_routes_through_zypper_snapper_with_dry_run_and_confirm() {
    let suse = MockEnv::new("opensuse-tumbleweed");
    suse.write_script("zypper", "exit 0");
    let snapper_log = suse.dir.join("snapper.log");
    suse.write_script(
        "snapper",
        &format!(
            r#"
echo "$@" >> "{}"
if [ "$1" = "--csvout" ] && [ "$2" = "list" ]; then
  echo "number,type,pre-number,date,user,used-space,cleanup,description,userdata"
  echo "0,single,,,root,,,current,"
  echo "20,pre,,2026-12-01 09:00:00,root,1 MiB,number,zypp(zypper),"
  echo "21,post,20,2026-12-01 09:01:00,root,2 MiB,number,zypp(zypper),"
  exit 0
fi
exit 0
"#,
            snapper_log.display()
        ),
    );
    let pk_log = suse.dir.join("pkexec.log");
    suse.write_script(
        "pkexec",
        &format!(
            r#"
echo "$@" >> "{}"
exec "$@"
"#,
            pk_log.display()
        ),
    );
    let suse_env = [("XDG_CONFIG_HOME", suse.dir.to_str().expect("utf8"))];
    let suse_dry = run_rpmx(
        &suse.dir,
        &suse_env,
        &[
            "--output",
            "json",
            "--dry-run",
            "rollback",
            "--from",
            "native",
        ],
    );
    assert_eq!(suse_dry.status.code(), Some(0));
    assert!(!pk_log.exists(), "dry-run must not elevate");

    let suse_confirm = run_rpmx(
        &suse.dir,
        &suse_env,
        &["--output", "json", "rollback", "--from", "native"],
    );
    assert_eq!(suse_confirm.status.code(), Some(10));
    let sc_events = parse_ndjson(&suse_confirm.stdout);
    assert_eq!(sc_events[1]["type"], "confirm-required");
    assert_eq!(sc_events[1]["requires_elevation"], true);

    let suse_apply = run_rpmx(
        &suse.dir,
        &suse_env,
        &["--output", "json", "--yes", "rollback", "--from", "native"],
    );
    assert_eq!(suse_apply.status.code(), Some(0));
    let snap_lines = fs::read_to_string(&snapper_log).expect("snapper invoked");
    assert!(snap_lines.contains("undochange 20..21"), "{snap_lines}");
    let pk_lines = fs::read_to_string(&pk_log).expect("pkexec used");
    assert!(pk_lines.contains("undochange 20..21"), "{pk_lines}");
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn rollback_routes_through_from_flatpak_with_confirm_and_commit() {
    let fed = MockEnv::new("fedora-41-workstation");
    fed.write_script("dnf5", "exit 0");
    let fp_log = fed.dir.join("flatpak.log");
    fed.write_script(
        "flatpak",
        &format!(
            r#"
echo "$@" >> "{}"
case "$*" in
  *" info --show-commit org.example.App"*)
    echo "deadbeef1234567890abcdef1234567890abcdef"
    ;;
esac
exit 0
"#,
            fp_log.display()
        ),
    );
    let user_db = fed.dir.join("user.db");
    let sys_db = fed.dir.join("sys.db");
    let fed_env = [
        ("XDG_CONFIG_HOME", fed.dir.to_str().expect("utf8")),
        ("RPMX_USER_STATE_DB", user_db.to_str().expect("utf8")),
        ("RPMX_SYSTEM_STATE_DB", sys_db.to_str().expect("utf8")),
    ];
    let upd = run_rpmx(
        &fed.dir,
        &fed_env,
        &[
            "--output",
            "json",
            "--yes",
            "--user",
            "update",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(upd.status.code(), Some(0));

    let rb_confirm = run_rpmx(
        &fed.dir,
        &fed_env,
        &[
            "--output", "json", "--user", "rollback", "--from", "flatpak",
        ],
    );
    assert_eq!(rb_confirm.status.code(), Some(10));

    let rb_apply = run_rpmx(
        &fed.dir,
        &fed_env,
        &[
            "--output", "json", "--user", "--yes", "rollback", "--from", "flatpak",
        ],
    );
    assert_eq!(rb_apply.status.code(), Some(0));
    let fp_calls = fs::read_to_string(&fp_log).expect("flatpak log");
    assert!(
        fp_calls.contains("--commit=deadbeef1234567890abcdef1234567890abcdef"),
        "{fp_calls}"
    );
}

#[cfg(feature = "provider-tarball")]
fn build_versioned_mock_tarball(base: &Path, ver: &str, body: &str) -> PathBuf {
    let stage = base.join(format!("st-{ver}/syspkg-{ver}/bin"));
    let dl_dir = base.join(format!("dl-{ver}"));
    fs::create_dir_all(&stage).expect("stage bin");
    fs::create_dir_all(&dl_dir).expect("dl dir");
    let bin = stage.join("syspkg");
    fs::write(&bin, body).expect("write bin");
    #[cfg(unix)]
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    let tar_path = dl_dir.join("syspkg.tar.gz");
    assert!(
        Command::new("tar")
            .args([
                "-czf",
                tar_path.to_str().expect("utf8"),
                "-C",
                base.join(format!("st-{ver}")).to_str().expect("utf8"),
                &format!("syspkg-{ver}"),
            ])
            .status()
            .expect("tar")
            .success()
    );
    tar_path
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_system_rollback_elevates_single_pkexec_and_rejects_flag_injection() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);

    let fake_home = mock.dir.join("home");
    let sys_root = mock.dir.join("var-lib-rpmx");
    fs::create_dir_all(&fake_home).expect("home");
    fs::create_dir_all(&sys_root).expect("sys_root");
    let sys_prefix = mock.dir.join("sys-prefix");
    let user_db = fake_home.join(".local/share/rpmx/state.db");
    let sys_db = sys_root.join("state.db");

    let t1 = build_versioned_mock_tarball(&mock.dir, "1.0", "#!/bin/sh\necho v1\n");
    let t2 = build_versioned_mock_tarball(&mock.dir, "2.0", "#!/bin/sh\necho v2\n");
    let env_vars = [
        ("HOME", fake_home.to_str().expect("utf8")),
        ("XDG_CONFIG_HOME", mock.dir.to_str().expect("utf8")),
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_SYSTEM_PREFIX", sys_prefix.to_str().expect("utf8")),
        ("RPMX_USER_STATE_DB", user_db.to_str().expect("utf8")),
        ("RPMX_SYSTEM_STATE_DB", sys_db.to_str().expect("utf8")),
    ];

    for t in [&t1, &t2] {
        let out = run_rpmx(
            &mock.dir,
            &env_vars,
            &[
                "--output",
                "json",
                "--system",
                "--yes",
                "install",
                t.to_str().expect("utf8"),
            ],
        );
        assert_eq!(out.status.code(), Some(0));
    }
    assert!(!fake_home.join(".local/share/rpmx/backups").exists());
    assert!(sys_root.join("backups/system/tarball").exists());
    let _ = fs::remove_file(mock.dir.join("pkexec.log"));

    for (code, args) in [
        (
            0,
            vec![
                "--output",
                "json",
                "--dry-run",
                "--system",
                "rollback",
                "--from",
                "tarball",
            ],
        ),
        (
            10,
            vec![
                "--output", "json", "--system", "rollback", "--from", "tarball",
            ],
        ),
    ] {
        assert_eq!(
            run_rpmx(&mock.dir, &env_vars, &args).status.code(),
            Some(code)
        );
    }
    assert!(!mock.dir.join("pkexec.log").exists());

    let rb = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output", "json", "--system", "--yes", "rollback", "--from", "tarball",
        ],
    );
    assert_eq!(rb.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(sys_prefix.join("bin/syspkg")).expect("restored syspkg"),
        "#!/bin/sh\necho v1\n"
    );
    let pk_raw = fs::read_to_string(mock.dir.join("pkexec.log")).expect("pkexec log");
    let pk_lines: Vec<_> = pk_raw.lines().collect();
    assert_eq!(pk_lines.len(), 1);
    let words: Vec<_> = pk_lines[0].split_whitespace().collect();
    assert_eq!(words.get(1), Some(&"--elevated-worker"));

    let bad_worker = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--elevated-worker",
            "--system",
            "--yes",
            "rollback",
            "--from",
            "tarball",
            "--",
            "-evil",
        ],
    );
    assert_eq!(bad_worker.status.code(), Some(2));
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn cli_routes_cargo_binstall_and_rejects_sha256_flag() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "curl",
        r#"
echo '{"crates":[{"id":"bat","max_stable_version":"0.24.0","description":"Cat clone"}]}'
"#,
    );
    mock.write_script("cargo-binstall", r#"echo "Installed bat v0.24.0""#);
    mock.write_script("cargo", r#"echo "Removing bat""#);

    let cargo_home = mock.dir.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo-home");
    let cargo_home_s = cargo_home.to_string_lossy().into_owned();
    let user_db_s = mock
        .dir
        .join("user-state.db")
        .to_string_lossy()
        .into_owned();
    let sys_db_s = mock.dir.join("sys-state.db").to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CARGO_HOME", cargo_home_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];

    let search = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "search",
            "--from",
            "cargo-binstall",
            "bat",
        ],
    );
    assert_eq!(search.status.code(), Some(0));
    let search_lines = parse_ndjson(&search.stdout);
    assert_eq!(search_lines[1]["type"], "item");
    assert_eq!(search_lines[1]["data"]["source"], "cargo-binstall");
    assert_eq!(search_lines[1]["data"]["name"], "bat");

    let bad_sha = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "cargo-binstall",
            "--sha256",
            &"a".repeat(64),
            "bat",
        ],
    );
    assert_eq!(bad_sha.status.code(), Some(1));
    let bad_lines = parse_ndjson(&bad_sha.stdout);
    assert!(
        bad_lines
            .iter()
            .any(|ev| ev["code"] == "unsupported_operation")
    );

    let install = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "cargo-binstall",
            "bat",
        ],
    );
    assert_eq!(install.status.code(), Some(0));
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn cli_routes_github_releases_with_sha256_verification() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);
    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    };
    let tar_s = tar_path.to_string_lossy().into_owned();
    mock.write_script(
        "curl",
        &format!(
            r#"
out_file=""
url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out_file="$2"; shift 2 ;;
    -H|-A) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
if [ -n "$out_file" ]; then
  cp "{tar_s}" "$out_file"
elif printf '%s' "$url" | grep -q '/releases/latest'; then
  printf '{{"tag_name":"v1.0.0","assets":[{{"name":"demotool-1.0-{arch_tag}.tar.gz","browser_download_url":"https://github.com/acme/demo/releases/download/v1.0.0/demotool-1.0-{arch_tag}.tar.gz"}}]}}'
else
  printf '{{"items":[{{"full_name":"acme/demo","description":"Demo release tool"}}]}}'
fi
"#
        ),
    );

    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\npriority = [\"github-releases\", \"native\"]\nenabled = [\"github-releases\"]\n",
    )
    .expect("write cfg");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let user_prefix = mock.dir.join("user-prefix");
    let user_prefix_s = user_prefix.to_string_lossy().into_owned();
    let user_db_s = mock
        .dir
        .join("user-state.db")
        .to_string_lossy()
        .into_owned();
    let sys_db_s = mock.dir.join("sys-state.db").to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_USER_PREFIX", user_prefix_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];

    let install = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "github-releases",
            "--sha256",
            &sha_hex,
            "acme/demo",
        ],
    );
    assert_eq!(install.status.code(), Some(0));
    assert!(user_prefix.join("bin/demotool").is_file());

    let listed = run_rpmx(&mock.dir, &env_vars, &["--output", "json", "list"]);
    assert_eq!(listed.status.code(), Some(0));
    let lines = parse_ndjson(&listed.stdout);
    assert_eq!(lines[1]["type"], "item");
    assert_eq!(lines[1]["data"]["source"], "github-releases");
    assert_eq!(lines[1]["data"]["name"], "acme/demo");
}

#[cfg(feature = "provider-flatpak")]
fn setup_flatpak_delete_data_mock() -> (MockEnv, PathBuf, PathBuf, PathBuf) {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "flatpak",
        r#"
echo "$@" >> "$(dirname "$0")/flatpak.log"
case "$2" in
  list) printf 'org.example.App\tExample App\t1.0\tExample\n' ;;
esac
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "[flatpak]\nscope = \"user\"\n").expect("cfg");
    let user_db = mock.dir.join("user.db");
    let sys_db = mock.dir.join("sys.db");
    (mock, cfg_path, user_db, sys_db)
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cli_flatpak_remove_default_vs_delete_data() {
    let (mock, cfg_path, user_db, sys_db) = setup_flatpak_delete_data_mock();
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let user_db_s = user_db.to_string_lossy().into_owned();
    let sys_db_s = sys_db.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];

    let default_args = [
        "--output",
        "json",
        "--yes",
        "--user",
        "remove",
        "--from",
        "flatpak",
        "org.example.App",
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &default_args).status.code(),
        Some(0)
    );

    let plan_args = [
        "--output",
        "json",
        "--user",
        "remove",
        "--delete-data",
        "--from",
        "flatpak",
        "org.example.App",
    ];
    let plan_del = run_rpmx(&mock.dir, &env_vars, &plan_args);
    assert_eq!(plan_del.status.code(), Some(10));
    let plan_events = parse_ndjson(&plan_del.stdout);
    assert_eq!(plan_events[1]["type"], "confirm-required");
    assert!(
        plan_events[1]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("data")),
        "expected summary to mention data removal: {:?}",
        plan_events[1]
    );

    let apply_args = [
        "--output",
        "json",
        "--yes",
        "--user",
        "remove",
        "--delete-data",
        "--from",
        "flatpak",
        "org.example.App",
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &apply_args).status.code(),
        Some(0)
    );

    let fp_log = fs::read_to_string(mock.dir.join("flatpak.log")).expect("flatpak log");
    let uninstall_lines: Vec<&str> = fp_log.lines().filter(|l| l.contains("uninstall")).collect();
    assert_eq!(uninstall_lines.len(), 2, "{fp_log}");
    assert!(
        !uninstall_lines[0].contains("--delete-data") && !uninstall_lines[0].contains("--unused")
    );
    assert!(
        uninstall_lines[1].contains("--delete-data") && !uninstall_lines[1].contains("--unused")
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cli_flatpak_system_remove_rejects_delete_data() {
    let (mock, cfg_path, user_db, sys_db) = setup_flatpak_delete_data_mock();
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let user_db_s = user_db.to_string_lossy().into_owned();
    let sys_db_s = sys_db.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
    ];
    let sys_del = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "--system",
            "remove",
            "--delete-data",
            "--from",
            "flatpak",
            "org.example.App",
        ],
    );
    assert_eq!(sys_del.status.code(), Some(1));
    assert!(
        parse_ndjson(&sys_del.stdout)
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "unsupported_operation")
    );
}

#[cfg(feature = "provider-appimage")]
fn setup_appimage_cli_env(
    mock: &MockEnv,
) -> (
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    mock.write_script("dnf5", "exit 0");
    mock.write_script("sha256sum", r#"exec sha256sum "$@""#);
    let (data_home, cache_home) = (mock.dir.join("xdg-data"), mock.dir.join("xdg-cache"));
    let (appimages_dir, applications_dir) =
        (mock.dir.join("appimages"), mock.dir.join("applications"));
    let (user_db, sys_db) = (mock.dir.join("user.db"), mock.dir.join("sys.db"));
    fs::create_dir_all(&data_home).expect("data_home");
    fs::create_dir_all(&cache_home).expect("cache_home");
    fs::create_dir_all(&appimages_dir).expect("appimages");
    fs::create_dir_all(&applications_dir).expect("applications");
    let ai_src = mock.dir.join("DemoApp.AppImage");
    fs::write(&ai_src, b"\x7fELF-demo").expect("write ai");
    (
        data_home,
        cache_home,
        appimages_dir,
        applications_dir,
        user_db,
        sys_db,
        ai_src,
    )
}

#[cfg(feature = "provider-appimage")]
#[test]
fn cli_appimage_delete_data_default_vs_opt_in() {
    let mock = MockEnv::new("fedora-41-workstation");
    let (data_home, cache_home, appimages_dir, applications_dir, user_db, sys_db, ai_src) =
        setup_appimage_cli_env(&mock);
    let (dh, ch, aid, apd, udb, sdb) = (
        data_home.to_string_lossy().into_owned(),
        cache_home.to_string_lossy().into_owned(),
        appimages_dir.to_string_lossy().into_owned(),
        applications_dir.to_string_lossy().into_owned(),
        user_db.to_string_lossy().into_owned(),
        sys_db.to_string_lossy().into_owned(),
    );
    let env_vars = [
        ("XDG_DATA_HOME", dh.as_str()),
        ("XDG_CACHE_HOME", ch.as_str()),
        ("RPMX_APPIMAGE_DIR", aid.as_str()),
        ("RPMX_APPLICATIONS_DIR", apd.as_str()),
        ("RPMX_USER_STATE_DB", udb.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb.as_str()),
    ];
    let ai_s = ai_src.to_string_lossy().into_owned();
    let install_args = [
        "--output", "json", "--yes", "install", "--from", "appimage", &ai_s,
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &install_args).status.code(),
        Some(0)
    );

    fs::create_dir_all(data_home.join("DemoApp")).expect("demo data");
    fs::create_dir_all(cache_home.join("DemoApp")).expect("demo cache");
    fs::create_dir_all(data_home.join("OtherApp")).expect("other data");

    let rm_default = [
        "--output", "json", "--yes", "remove", "--from", "appimage", "DemoApp",
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &rm_default).status.code(),
        Some(0)
    );
    assert!(data_home.join("DemoApp").is_dir() && cache_home.join("DemoApp").is_dir());

    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &install_args).status.code(),
        Some(0)
    );
    let rm_del = [
        "--output",
        "json",
        "--yes",
        "remove",
        "--from",
        "appimage",
        "--delete-data",
        "DemoApp",
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &rm_del).status.code(),
        Some(0)
    );
    assert!(!data_home.join("DemoApp").exists() && !cache_home.join("DemoApp").exists());
    assert!(data_home.join("OtherApp").is_dir());
}

#[cfg(feature = "provider-appimage")]
#[test]
fn cli_appimage_delete_data_refuses_under_root_pkexec() {
    let mock = MockEnv::new("fedora-41-workstation");
    let (data_home, cache_home, appimages_dir, applications_dir, user_db, sys_db, ai_src) =
        setup_appimage_cli_env(&mock);
    let (dh, ch, aid, apd, udb, sdb) = (
        data_home.to_string_lossy().into_owned(),
        cache_home.to_string_lossy().into_owned(),
        appimages_dir.to_string_lossy().into_owned(),
        applications_dir.to_string_lossy().into_owned(),
        user_db.to_string_lossy().into_owned(),
        sys_db.to_string_lossy().into_owned(),
    );
    let env_vars = [
        ("XDG_DATA_HOME", dh.as_str()),
        ("XDG_CACHE_HOME", ch.as_str()),
        ("RPMX_APPIMAGE_DIR", aid.as_str()),
        ("RPMX_APPLICATIONS_DIR", apd.as_str()),
        ("RPMX_USER_STATE_DB", udb.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb.as_str()),
    ];
    let ai_s = ai_src.to_string_lossy().into_owned();
    let install_args = [
        "--output", "json", "--yes", "install", "--from", "appimage", &ai_s,
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &install_args).status.code(),
        Some(0)
    );
    fs::create_dir_all(data_home.join("DemoApp")).expect("demo data");

    let pkexec_env = [
        env_vars[0],
        env_vars[1],
        env_vars[2],
        env_vars[3],
        env_vars[4],
        env_vars[5],
        ("RPMX_ASSUME_ROOT", "1"),
        ("PKEXEC_UID", "1000"),
    ];
    let rm_del = [
        "--output",
        "json",
        "--yes",
        "remove",
        "--from",
        "appimage",
        "--delete-data",
        "DemoApp",
    ];
    let refusal = run_rpmx(&mock.dir, &pkexec_env, &rm_del);
    assert_eq!(refusal.status.code(), Some(1));
    assert!(data_home.join("DemoApp").is_dir());
}

#[cfg(feature = "provider-tarball")]
#[test]
fn cli_tarball_and_native_delete_data_behavior_and_refusals() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let (data_home, cache_home) = (mock.dir.join("xdg-data"), mock.dir.join("xdg-cache"));
    let user_prefix = mock.dir.join("user-prefix");
    let (user_db, sys_db) = (mock.dir.join("user.db"), mock.dir.join("sys.db"));
    fs::create_dir_all(&data_home).expect("data_home");
    fs::create_dir_all(&cache_home).expect("cache_home");

    let env_vars = [
        ("XDG_DATA_HOME", data_home.to_str().expect("utf8")),
        ("XDG_CACHE_HOME", cache_home.to_str().expect("utf8")),
        ("RPMX_USER_PREFIX", user_prefix.to_str().expect("utf8")),
        ("RPMX_USER_STATE_DB", user_db.to_str().expect("utf8")),
        ("RPMX_SYSTEM_STATE_DB", sys_db.to_str().expect("utf8")),
    ];

    let (tar_path, _) = build_mock_tarball(&mock.dir);
    let tar_s = tar_path.to_string_lossy().into_owned();
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &[
                "--output", "json", "--user", "--yes", "install", "--from", "tarball", &tar_s
            ]
        )
        .status
        .code(),
        Some(0)
    );
    fs::create_dir_all(data_home.join("demotool")).expect("tar data");
    fs::create_dir_all(cache_home.join("demotool")).expect("tar cache");
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &[
                "--output",
                "json",
                "--user",
                "--yes",
                "remove",
                "--from",
                "tarball",
                "--delete-data",
                "demotool-1.0"
            ]
        )
        .status
        .code(),
        Some(0)
    );
    assert!(!data_home.join("demotool").exists() && !cache_home.join("demotool").exists());

    let sys_tar_refusal = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--system",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "--delete-data",
            "demotool",
        ],
    );
    assert_eq!(sys_tar_refusal.status.code(), Some(1));
    assert!(!mock.dir.join("pkexec.log").exists());

    let native_refusal = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "native",
            "--delete-data",
            "ripgrep",
        ],
    );
    assert_eq!(native_refusal.status.code(), Some(1));
    assert!(
        parse_ndjson(&native_refusal.stdout)
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "unsupported_operation")
    );
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
fn seed_non_xdg_and_xdg_dirs(
    home_dir: &Path,
    data_home: &Path,
    cache_home: &Path,
    config_home: &Path,
    state_home: &Path,
    names: &[&str],
) {
    fs::create_dir_all(home_dir.join(".ssh")).expect("dot ssh");
    fs::write(home_dir.join(".ssh/id_ed25519"), "key").expect("key");
    for name in names {
        fs::create_dir_all(home_dir.join(format!(".{name}"))).expect("dotfolder");
        fs::write(home_dir.join(format!(".{name}/keep")), "1").expect("keep");
        fs::create_dir_all(data_home.join(name)).expect("xdg data");
        fs::create_dir_all(cache_home.join(name)).expect("xdg cache");
        fs::create_dir_all(config_home.join(name)).expect("xdg config");
        fs::create_dir_all(state_home.join(name)).expect("xdg state");
        fs::write(config_home.join(name).join("cfg"), "1").expect("cfg");
        fs::write(state_home.join(name).join("state"), "1").expect("state");
    }
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
fn write_gh_mock_curl(mock: &MockEnv, tar_path_str: &str) {
    let arch_tag = match std::env::consts::ARCH {
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    };
    mock.write_script(
        "curl",
        &format!(
            r#"
out_file=""
url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out_file="$2"; shift 2 ;;
    -H|-A) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
if [ -n "$out_file" ]; then
  cp "{tar_path_str}" "$out_file"
elif printf '%s' "$url" | grep -q '/releases/latest'; then
  printf '{{"tag_name":"v1.0.0","assets":[{{"name":"mygh-1.0-{arch_tag}.tar.gz","browser_download_url":"https://github.com/acme/mygh/releases/download/v1.0.0/mygh-1.0-{arch_tag}.tar.gz"}}]}}'
fi
"#
        ),
    );
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
struct NonXdgTestDirs {
    home: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    config: PathBuf,
    state: PathBuf,
    appimage_src: PathBuf,
    tar_path: PathBuf,
    sha_hex: String,
    env: Vec<(&'static str, String)>,
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
fn setup_non_xdg_cli_env(mock: &MockEnv) -> NonXdgTestDirs {
    write_mock_tarball_tools(mock);
    let (data, cache, appimages, apps, user_db, sys_db, appimage_src) =
        setup_appimage_cli_env(mock);
    let (home, config, state, prefix) = (
        mock.dir.join("home"),
        mock.dir.join("xdg-config"),
        mock.dir.join("xdg-state"),
        mock.dir.join("user-prefix"),
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\npriority = [\"native\", \"appimage\", \"tarball\", \"github-releases\"]\nenabled = [\"appimage\", \"tarball\", \"github-releases\"]\n",
    )
    .expect("write cfg");
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);
    write_gh_mock_curl(mock, &tar_path.to_string_lossy());
    seed_non_xdg_and_xdg_dirs(
        &home,
        &data,
        &cache,
        &config,
        &state,
        &["DemoApp", "demotool", "mygh"],
    );
    let env = vec![
        ("HOME", home.to_string_lossy().into_owned()),
        ("XDG_DATA_HOME", data.to_string_lossy().into_owned()),
        ("XDG_CACHE_HOME", cache.to_string_lossy().into_owned()),
        ("XDG_CONFIG_HOME", config.to_string_lossy().into_owned()),
        ("XDG_STATE_HOME", state.to_string_lossy().into_owned()),
        (
            "RPMX_APPIMAGE_DIR",
            appimages.to_string_lossy().into_owned(),
        ),
        ("RPMX_APPLICATIONS_DIR", apps.to_string_lossy().into_owned()),
        ("RPMX_USER_PREFIX", prefix.to_string_lossy().into_owned()),
        ("RPMX_USER_STATE_DB", user_db.to_string_lossy().into_owned()),
        (
            "RPMX_SYSTEM_STATE_DB",
            sys_db.to_string_lossy().into_owned(),
        ),
        ("RPMX_CONFIG", cfg_path.to_string_lossy().into_owned()),
    ];
    NonXdgTestDirs {
        home,
        data,
        cache,
        config,
        state,
        appimage_src,
        tar_path,
        sha_hex,
        env,
    }
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
#[test]
fn cli_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs() {
    let mock = MockEnv::new("fedora-41-workstation");
    let ctx = setup_non_xdg_cli_env(&mock);
    let env_vars: Vec<(&str, &str)> = ctx.env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let appimage_s = ctx.appimage_src.to_string_lossy().into_owned();
    let tar_s = ctx.tar_path.to_string_lossy().into_owned();
    let calls: [&[&str]; 6] = [
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "appimage",
            &appimage_s,
        ],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "appimage",
            "--delete-data",
            "DemoApp",
        ],
        &[
            "--output", "json", "--user", "--yes", "install", "--from", "tarball", &tar_s,
        ],
        &[
            "--output",
            "json",
            "--user",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "--delete-data",
            "demotool-1.0",
        ],
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "github-releases",
            "--sha256",
            &ctx.sha_hex,
            "acme/mygh",
        ],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "github-releases",
            "--delete-data",
            "acme/mygh",
        ],
    ];
    for args in calls {
        assert_eq!(run_rpmx(&mock.dir, &env_vars, args).status.code(), Some(0));
    }

    for name in ["DemoApp", "demotool", "mygh"] {
        assert!(!ctx.data.join(name).exists());
        assert!(!ctx.cache.join(name).exists());
        assert!(ctx.config.join(name).join("cfg").is_file());
        assert!(ctx.state.join(name).join("state").is_file());
        assert!(ctx.home.join(format!(".{name}/keep")).is_file());
    }
    assert!(ctx.home.join(".ssh/id_ed25519").is_file());
}

#[cfg(feature = "provider-github-releases")]
fn assert_gh_history_counts(mock: &Path, label: &str, env_vars: &[(&str, &str)]) {
    let hist = run_rpmx(mock, env_vars, &["--output", "json", "history"]);
    assert_eq!(hist.status.code(), Some(0), "history {label} failed");
    let items: Vec<Value> = parse_ndjson(&hist.stdout)
        .into_iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "history-entry")
        .collect();
    let gh_history_rows = items
        .iter()
        .filter(|v| {
            v["data"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("github-releases-"))
        })
        .count();
    let gh_journal_rows = items
        .iter()
        .filter(|v| v["data"]["rollback_id"].as_str().is_some())
        .count();
    let raw_numeric_non_journal: Vec<&Value> = items
        .iter()
        .filter(|v| {
            v["data"]["rollback_id"].is_null()
                && v["data"]["id"]
                    .as_str()
                    .is_some_and(|id| id.chars().all(|c| c.is_ascii_digit()))
        })
        .collect();

    assert_eq!(
        gh_history_rows, 3,
        "({label}) expected 3 github-releases history rows, got {items:#?}"
    );
    assert_eq!(
        gh_journal_rows, 2,
        "({label}) expected 2 github-releases tx_journal rows, got {items:#?}"
    );
    assert!(
        raw_numeric_non_journal.is_empty(),
        "({label}) duplicate raw numeric history rows found: {raw_numeric_non_journal:#?}"
    );
}

#[cfg(feature = "provider-github-releases")]
#[test]
fn cli_history_does_not_duplicate_github_releases_enabled_or_disabled() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);
    write_gh_mock_curl(&mock, &tar_path.to_string_lossy());

    let cfg_enabled = mock.dir.join("rpmx-enabled.toml");
    fs::write(
        &cfg_enabled,
        "[sources]\npriority = [\"native\", \"github-releases\"]\nenabled = [\"native\", \"github-releases\"]\n",
    )
    .expect("write cfg_enabled");
    let cfg_disabled = mock.dir.join("rpmx-disabled.toml");
    fs::write(
        &cfg_disabled,
        "[sources]\npriority = [\"native\", \"github-releases\"]\nenabled = [\"native\"]\n",
    )
    .expect("write cfg_disabled");

    let user_prefix = mock.dir.join("user-prefix").to_string_lossy().into_owned();
    let user_db = mock.dir.join("user.db").to_string_lossy().into_owned();
    let sys_db = mock.dir.join("sys.db").to_string_lossy().into_owned();
    let cfg_en_s = cfg_enabled.to_string_lossy().into_owned();
    let cfg_dis_s = cfg_disabled.to_string_lossy().into_owned();

    let env_enabled = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_USER_PREFIX", user_prefix.as_str()),
        ("RPMX_USER_STATE_DB", user_db.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db.as_str()),
        ("RPMX_CONFIG", cfg_en_s.as_str()),
    ];
    let env_disabled = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_USER_PREFIX", user_prefix.as_str()),
        ("RPMX_USER_STATE_DB", user_db.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db.as_str()),
        ("RPMX_CONFIG", cfg_dis_s.as_str()),
    ];

    for args in [
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "github-releases",
            "--sha256",
            &sha_hex,
            "acme/mygh",
        ][..],
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "github-releases",
            "--sha256",
            &sha_hex,
            "acme/mygh",
        ][..],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "github-releases",
            "acme/mygh",
        ][..],
    ] {
        assert_eq!(
            run_rpmx(&mock.dir, &env_enabled, args).status.code(),
            Some(0)
        );
    }

    assert_gh_history_counts(&mock.dir, "enabled", &env_enabled);
    assert_gh_history_counts(&mock.dir, "disabled", &env_disabled);
}

#[cfg(feature = "provider-cargo-binstall")]
#[test]
fn cli_history_does_not_duplicate_cargo_binstall_when_enabled() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "curl",
        r#"echo '{"crates":[{"id":"bat","max_stable_version":"0.24.0","description":"Cat clone"}]}'"#,
    );
    mock.write_script("cargo-binstall", r#"echo "Installed bat v0.24.0""#);
    mock.write_script("cargo", r#"echo "Removing bat""#);

    let cfg_enabled = mock.dir.join("rpmx-enabled.toml");
    fs::write(
        &cfg_enabled,
        "[sources]\npriority = [\"native\", \"cargo-binstall\"]\nenabled = [\"native\", \"cargo-binstall\"]\n",
    )
    .expect("write cfg_enabled");
    let cfg_disabled = mock.dir.join("rpmx-disabled.toml");
    fs::write(
        &cfg_disabled,
        "[sources]\npriority = [\"native\", \"cargo-binstall\"]\nenabled = [\"native\"]\n",
    )
    .expect("write cfg_disabled");

    let cargo_home = mock.dir.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo-home");
    let cargo_home_s = cargo_home.to_string_lossy().into_owned();
    let user_db = mock.dir.join("user.db").to_string_lossy().into_owned();
    let sys_db = mock.dir.join("sys.db").to_string_lossy().into_owned();
    let cfg_en_s = cfg_enabled.to_string_lossy().into_owned();
    let cfg_dis_s = cfg_disabled.to_string_lossy().into_owned();

    let env_enabled = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CARGO_HOME", cargo_home_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db.as_str()),
        ("RPMX_CONFIG", cfg_en_s.as_str()),
    ];
    let env_disabled = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CARGO_HOME", cargo_home_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db.as_str()),
        ("RPMX_CONFIG", cfg_dis_s.as_str()),
    ];

    for args in [
        &[
            "--output",
            "json",
            "--yes",
            "install",
            "--from",
            "cargo-binstall",
            "bat",
        ][..],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "cargo-binstall",
            "bat",
        ][..],
    ] {
        assert_eq!(
            run_rpmx(&mock.dir, &env_enabled, args).status.code(),
            Some(0)
        );
    }

    for (label, env_vars) in [
        ("enabled", &env_enabled[..]),
        ("disabled", &env_disabled[..]),
    ] {
        let hist = run_rpmx(&mock.dir, env_vars, &["--output", "json", "history"]);
        assert_eq!(hist.status.code(), Some(0), "history {label} failed");
        let items: Vec<Value> = parse_ndjson(&hist.stdout)
            .into_iter()
            .filter(|v| v["type"] == "item" && v["kind"] == "history-entry")
            .collect();
        assert_eq!(
            items.len(),
            2,
            "({label}) expected exactly 2 cargo-binstall history items, got {items:#?}"
        );
        assert!(items.iter().any(|v| v["data"]["id"] == "cargo-binstall-1"));
        assert!(items.iter().any(|v| v["data"]["id"] == "cargo-binstall-2"));
    }
}

#[cfg(all(unix, feature = "provider-tarball"))]
#[test]
fn tarball_elevated_worker_preserves_text_exit_code_and_system_db_modes_under_umask_077() {
    let mock = MockEnv::new("fedora-41-workstation");
    write_mock_tarball_tools(&mock);
    mock.write_script("pkexec", "umask 077\nRPMX_ASSUME_ROOT=1 exec \"$@\"");

    let sys_prefix = mock.dir.join("umask-sys-local");
    let sys_db_dir = mock.dir.join("umask-var-lib-rpmx");
    let sys_db = sys_db_dir.join("state.db");
    let user_db = mock.dir.join("umask-user.db");
    let (tar_path, sha_hex) = build_mock_tarball(&mock.dir);
    let (sys_prefix_s, sys_db_s, user_db_s, tar_s) = (
        sys_prefix.to_string_lossy().into_owned(),
        sys_db.to_string_lossy().into_owned(),
        user_db.to_string_lossy().into_owned(),
        tar_path.to_string_lossy().into_owned(),
    );
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_SYSTEM_PREFIX", sys_prefix_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
    ];

    let miss_args = [
        "--output",
        "text",
        "--system",
        "--yes",
        "remove",
        "--from",
        "tarball",
        "missing-pkg",
    ];
    let miss_text = run_rpmx(&mock.dir, &env_vars, &miss_args);
    let stderr_text = String::from_utf8_lossy(&miss_text.stderr);
    assert_eq!(miss_text.status.code(), Some(15), "stderr: {stderr_text}");
    assert_eq!(stderr_text.matches("error:").count(), 1, "{stderr_text}");

    let install_args = [
        "--output", "json", "--system", "--yes", "install", "--from", "tarball", "--sha256",
        &sha_hex, &tar_s,
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &install_args).status.code(),
        Some(0)
    );

    let mode_of = |p: &Path| fs::metadata(p).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode_of(&sys_db_dir), 0o755);
    assert_eq!(mode_of(&sys_db), 0o644);
    assert_eq!(mode_of(&sys_prefix.join("bin")), 0o755);

    let rm_args = [
        "--output", "json", "--system", "--yes", "remove", "--from", "tarball", "demotool",
    ];
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &rm_args).status.code(),
        Some(0)
    );
    assert_eq!(mode_of(&sys_db_dir.join("backups/system/tarball/1")), 0o755);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn cli_delete_data_preserves_dotfolders_and_rejects_symlinks() {
    let mock = MockEnv::new("fedora-41-workstation");
    let (data_home, cache_home, appimages_dir, applications_dir, user_db, sys_db, ai_src) =
        setup_appimage_cli_env(&mock);
    let fake_home = mock.dir.join("fake-home");
    let dots = [
        ".demoapp",
        ".ssh",
        ".gnupg",
        ".cargo",
        ".git",
        ".config/DemoApp",
    ];
    for dot in dots {
        let p = fake_home.join(dot);
        fs::create_dir_all(&p).expect("mkdir dot");
        fs::write(p.join("keep"), "keep").expect("write keep");
    }

    let (fh, dh, ch, aid, apd, udb, sdb) = (
        fake_home.to_string_lossy().into_owned(),
        data_home.to_string_lossy().into_owned(),
        cache_home.to_string_lossy().into_owned(),
        appimages_dir.to_string_lossy().into_owned(),
        applications_dir.to_string_lossy().into_owned(),
        user_db.to_string_lossy().into_owned(),
        sys_db.to_string_lossy().into_owned(),
    );
    let env_vars = [
        ("HOME", fh.as_str()),
        ("XDG_DATA_HOME", dh.as_str()),
        ("XDG_CACHE_HOME", ch.as_str()),
        ("RPMX_APPIMAGE_DIR", aid.as_str()),
        ("RPMX_APPLICATIONS_DIR", apd.as_str()),
        ("RPMX_USER_STATE_DB", udb.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb.as_str()),
    ];
    let ai_s = ai_src.to_string_lossy().into_owned();
    let inst = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output", "json", "--yes", "install", "--from", "appimage", &ai_s,
        ],
    );
    assert_eq!(inst.status.code(), Some(0));

    #[cfg(unix)]
    {
        let outside = mock.dir.join("outside-cli-secret");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("token"), "secret").expect("token");
        std::os::unix::fs::symlink(&outside, data_home.join("DemoApp")).expect("symlink");
        let sym_rm = run_rpmx(
            &mock.dir,
            &env_vars,
            &[
                "--output",
                "json",
                "--yes",
                "remove",
                "--from",
                "appimage",
                "--delete-data",
                "DemoApp",
            ],
        );
        assert_eq!(sym_rm.status.code(), Some(1));
        assert!(appimages_dir.join("DemoApp.AppImage").is_file());
        assert!(outside.join("token").is_file());
        let _ = fs::remove_file(data_home.join("DemoApp"));
    }

    fs::create_dir_all(data_home.join("DemoApp")).expect("xdg data");
    fs::create_dir_all(appimages_dir.join("DemoApp.AppImage.home")).expect("sidecar");
    let purge_rm = run_rpmx(
        &mock.dir,
        &env_vars,
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "appimage",
            "--purge-data",
            "DemoApp",
        ],
    );
    assert_eq!(purge_rm.status.code(), Some(0));
    assert!(!data_home.join("DemoApp").exists());
    assert!(!appimages_dir.join("DemoApp.AppImage.home").exists());
    for dot in dots {
        assert!(
            fake_home.join(dot).join("keep").is_file(),
            "CLI purge touched {dot}"
        );
    }
}

#[cfg(all(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]
#[test]
fn cli_delete_data_enforces_system_and_elevated_worker_boundaries() {
    let mock = MockEnv::new("fedora-41-workstation");
    let help_out = run_rpmx(&mock.dir, &[], &["remove", "--help"]);
    assert_eq!(help_out.status.code(), Some(0));
    let help_txt = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        help_txt.contains("XDG")
            && help_txt.contains(".var/app")
            && help_txt.contains("purge-data"),
        "expected XDG, ~/.var/app, and --purge-data in `rpmx remove --help`: {help_txt}"
    );

    for (src, pkg) in [("appimage", "DemoApp"), ("github-releases", "acme/demo")] {
        let sys_refusal = run_rpmx(
            &mock.dir,
            &[],
            &[
                "--output",
                "json",
                "--system",
                "--yes",
                "remove",
                "--from",
                src,
                "--delete-data",
                pkg,
            ],
        );
        assert_eq!(
            sys_refusal.status.code(),
            Some(1),
            "expected exit 1 for {src}"
        );
    }
    let worker_refusal = run_rpmx(
        &mock.dir,
        &[],
        &[
            "--elevated-worker",
            "--output",
            "json",
            "--system",
            "--yes",
            "remove",
            "--from",
            "tarball",
            "--delete-data",
            "demotool",
        ],
    );
    assert_eq!(worker_refusal.status.code(), Some(2));
}

fn setup_rpm_ostree_mock(mock: &MockEnv) -> (PathBuf, PathBuf) {
    let log_path = mock.dir.join("rpm-ostree.log");
    let pk_log = mock.dir.join("pkexec.log");
    mock.write_script(
        "rpm-ostree",
        &format!(
            r#"
echo "$@" >> "{}"
case "$1" in
  status)
    cat <<'JSON'
{{
  "deployments": [
    {{"id": "fedora-41-booted", "version": "41.2", "timestamp": 1730419200, "booted": true, "requested-packages": ["htop", "race-pkg"]}},
    {{"id": "fedora-41-prev", "version": "41.1", "timestamp": 1730246400, "booted": false, "requested-packages": []}}
  ]
}}
JSON
    exit 0
    ;;
  uninstall)
    if [ "$3" = "race-pkg" ]; then
      echo "error: Package/capability 'race-pkg' is not currently requested" >&2
      exit 1
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
            log_path.display()
        ),
    );
    mock.write_script(
        "pkexec",
        &format!(
            r#"
echo "$@" >> "{}"
exec "$@"
"#,
            pk_log.display()
        ),
    );
    (log_path, pk_log)
}

#[test]
fn rpm_ostree_remove_unlayered_exits_15() {
    let mock = MockEnv::new("fedora-41-silverblue");
    let (_, pk_log) = setup_rpm_ostree_mock(&mock);

    let phase1_missing = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "remove",
            "--from",
            "native",
            "nonexistent",
        ],
    );
    assert_eq!(phase1_missing.status.code(), Some(15));
    let p1_events = parse_ndjson(&phase1_missing.stdout);
    assert!(
        p1_events
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "not_found"),
        "{p1_events:?}"
    );
    assert!(!pk_log.exists(), "phase-1 not_found must not elevate");

    let phase2_race = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output", "json", "--yes", "remove", "--from", "native", "race-pkg",
        ],
    );
    assert_eq!(phase2_race.status.code(), Some(15));
    let p2_events = parse_ndjson(&phase2_race.stdout);
    assert!(
        p2_events
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "not_found"),
        "{p2_events:?}"
    );
}

#[test]
fn rpm_ostree_history_and_rollback_validate_tx_id() {
    let mock = MockEnv::new("fedora-41-silverblue");
    let (log_path, pk_log) = setup_rpm_ostree_mock(&mock);

    let hist = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "history"],
    );
    assert_eq!(hist.status.code(), Some(0));
    let hist_events = parse_ndjson(&hist.stdout);
    assert!(hist_events.iter().any(|v| {
        v["kind"] == "history-entry"
            && v["data"]["id"] == "fedora-41-booted"
            && v["data"]["rollback_id"].is_null()
    }));
    assert!(hist_events.iter().any(|v| {
        v["kind"] == "history-entry"
            && v["data"]["id"] == "fedora-41-prev"
            && v["data"]["rollback_id"] == "fedora-41-prev"
    }));

    let rb_missing = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "rollback", "nonexistent"],
    );
    assert_eq!(rb_missing.status.code(), Some(15));
    assert!(!pk_log.exists());

    let rb_confirm = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "rollback", "fedora-41-prev"],
    );
    assert_eq!(rb_confirm.status.code(), Some(10));

    let rb_apply = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &["--output", "json", "--yes", "rollback", "fedora-41-prev"],
    );
    assert_eq!(rb_apply.status.code(), Some(0));
    let ro_log = fs::read_to_string(&log_path).expect("rpm-ostree log");
    let last_line = ro_log.lines().last().unwrap_or("");
    assert_eq!(last_line.trim(), "rollback");
}

#[test]
fn rpm_ostree_offline_config_passes_cache_only_on_upgrade_and_install() {
    let mock = MockEnv::new("fedora-41-silverblue");
    let log_path = mock.dir.join("rpm-ostree.log");
    let cfg_path = mock.dir.join("config.toml");
    fs::write(&cfg_path, "[behavior]\noffline = true\n").expect("write offline config");
    let cfg_s = cfg_path.to_string_lossy().into_owned();

    mock.write_script(
        "rpm-ostree",
        &format!(
            r#"
echo "$@" >> "{}"
case "$1" in
  status)
    echo '{{"deployments":[{{"id":"fedora-41-booted","version":"41.1","booted":true,"requested-packages":["htop"]}}]}}'
    exit 0
    ;;
  upgrade)
    if [ "$2" = "-C" ] && [ "$3" = "--check" ]; then
      exit 77
    fi
    if [ "$2" = "-C" ] && [ "$3" = "--preview" ]; then
      exit 77
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
            log_path.display()
        ),
    );
    mock.write_script("pkexec", r#"exec "$@""#);

    let env_vars = [("RPMX_OSTREE_BOOTED", "1"), ("RPMX_CONFIG", cfg_s.as_str())];
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &["--output", "json", "list", "--updates"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &["--output", "json", "--yes", "install", "vim"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_rpmx(&mock.dir, &env_vars, &["--output", "json", "upgrade"])
            .status
            .code(),
        Some(10)
    );
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &["--output", "json", "--yes", "upgrade"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_rpmx(
            &mock.dir,
            &env_vars,
            &["--output", "json", "--yes", "remove", "htop"]
        )
        .status
        .code(),
        Some(0)
    );

    let log = fs::read_to_string(&log_path).expect("rpm-ostree log");
    assert!(log.contains("upgrade -C --check"), "{log}");
    assert!(log.contains("install -C -y vim"), "{log}");
    assert!(log.contains("upgrade -C --preview"), "{log}");
    assert!(log.lines().any(|l| l.trim() == "upgrade -C"), "{log}");
    assert!(
        log.lines().any(|l| l.trim() == "uninstall -y htop"),
        "{log}"
    );
}

#[cfg(all(feature = "provider-copr", feature = "provider-tarball"))]
#[test]
fn fedora_silverblue_does_not_auto_enable_copr_when_dnf_absent() {
    let sb = MockEnv::new("fedora-41-silverblue");
    sb.write_script("rpm-ostree", "exit 0");
    sb.write_script(
        "curl",
        r#"echo '{"items":[{"full_name":"atim/lazygit","description":"Git TUI"}]}'"#,
    );
    let cfg_path = sb.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"copr\", \"tarball\"]\n",
    )
    .expect("write config");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let user_db = sb.dir.join("user.db");
    let user_db_s = user_db.to_string_lossy().into_owned();
    let empty_path = sb.dir.join("empty-path");
    fs::create_dir_all(&empty_path).expect("empty path");
    let empty_path_s = empty_path.to_string_lossy().into_owned();

    let out = run_rpmx(
        &sb.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "1"),
            ("RPMX_CONFIG", &cfg_s),
            ("RPMX_USER_STATE_DB", &user_db_s),
            ("PATH", &empty_path_s),
        ],
        &["--output", "json", "sources", "list"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let events = parse_ndjson(&out.stdout);
    assert!(
        events
            .iter()
            .any(|v| v["kind"] == "source" && v["data"]["id"] == "tarball-user"),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|v| v["kind"] == "source" && v["data"]["source"] == "copr"),
        "copr must not auto-enable on rpm-ostree without dnf/dnf5: {events:?}"
    );

    let search_out = run_rpmx(
        &sb.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "1"),
            ("RPMX_CONFIG", &cfg_s),
            ("RPMX_USER_STATE_DB", &user_db_s),
            ("PATH", &empty_path_s),
        ],
        &["--output", "json", "search", "lazygit"],
    );
    let search_events = parse_ndjson(&search_out.stdout);
    assert!(
        !search_events
            .iter()
            .any(|v| v["kind"] == "package" && v["data"]["source"] == "copr"),
        "copr must not auto-search on rpm-ostree without dnf/dnf5: {search_events:?}"
    );

    // Positive control on Fedora Workstation with dnf5 present in PATH.
    let ws = MockEnv::new("fedora-41-workstation");
    ws.write_script(
        "dnf5",
        r#"
if [ "$1" = "copr" ] && [ "$2" = "list" ]; then
  echo "copr.fedorainfracloud.org/atim/lazygit"
fi
exit 0
"#,
    );
    let ws_cfg = ws.dir.join("config.toml");
    fs::write(&ws_cfg, "[sources]\nenabled = [\"copr\"]\n").expect("write ws config");
    let ws_cfg_s = ws_cfg.to_string_lossy().into_owned();
    let ws_path_s = ws.dir.to_string_lossy().into_owned();
    let ws_out = run_rpmx(
        &ws.dir,
        &[
            ("RPMX_OSTREE_BOOTED", "0"),
            ("RPMX_CONFIG", &ws_cfg_s),
            ("PATH", &ws_path_s),
        ],
        &["--output", "json", "sources", "list"],
    );
    assert_eq!(ws_out.status.code(), Some(0));
    let ws_events = parse_ndjson(&ws_out.stdout);
    assert!(
        ws_events
            .iter()
            .any(|v| v["kind"] == "source" && v["data"]["source"] == "copr"),
        "copr should remain enabled when dnf5 is available: {ws_events:?}"
    );
}

#[test]
fn transactional_update_sources_mutations_fail_in_phase1_plan_with_unsupported_operation() {
    let mock = MockEnv::new("opensuse-aeon");
    let zyp_log = mock.dir.join("zypper.log");
    let pk_log = mock.dir.join("pkexec.log");
    mock.write_script(
        "zypper",
        &format!(r#"echo "$@" >> "{}"; exit 0"#, zyp_log.display()),
    );
    mock.write_script("transactional-update", "exit 0");
    mock.write_script(
        "pkexec",
        &format!(r#"echo "$@" >> "{}"; exec "$@""#, pk_log.display()),
    );

    for args in [
        vec![
            "--output",
            "json",
            "sources",
            "add",
            "--from",
            "native",
            "extra",
            "https://example.invalid/repo",
        ],
        vec![
            "--output", "json", "sources", "disable", "--from", "native", "extra",
        ],
        vec![
            "--output", "json", "sources", "remove", "--from", "native", "extra",
        ],
    ] {
        let out = run_rpmx(&mock.dir, &[], &args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {args:?}, got stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let events = parse_ndjson(&out.stdout);
        assert!(
            events
                .iter()
                .any(|v| v["type"] == "error" && v["code"] == "unsupported_operation"),
            "{events:?}"
        );
    }
    assert!(!zyp_log.exists(), "plan() must not invoke zypper lr");
    assert!(!pk_log.exists(), "plan() must not invoke pkexec");
}

#[test]
fn offline_plan_passes_no_refresh_to_zypper_on_tumbleweed_and_aeon() {
    for fixture in ["opensuse-tumbleweed", "opensuse-aeon"] {
        let mock = MockEnv::new(fixture);
        let zyp_log = mock.dir.join("zypper.log");
        let cfg_path = mock.dir.join("config.toml");
        fs::write(&cfg_path, "[behavior]\noffline = true\n").expect("write offline config");
        let cfg_s = cfg_path.to_string_lossy().into_owned();

        mock.write_script(
            "zypper",
            &format!(
                r#"
echo "$@" >> "{}"
echo "Root privileges are required to run this command." >&2
exit 5
"#,
                zyp_log.display()
            ),
        );
        mock.write_script("transactional-update", "exit 0");

        let out = run_rpmx(
            &mock.dir,
            &[("RPMX_CONFIG", &cfg_s)],
            &["--output", "json", "install", "ripgrep"],
        );
        assert_eq!(out.status.code(), Some(10));
        let log = fs::read_to_string(&zyp_log).expect("zypper log");
        assert!(
            log.contains("--non-interactive --no-refresh in --dry-run ripgrep"),
            "expected --no-refresh in {fixture} plan: {log}"
        );
    }
}

#[test]
fn transactional_update_history_and_rollback_use_single_snapshot_id() {
    let mock = MockEnv::new("opensuse-aeon");
    let tu_log = mock.dir.join("transactional-update.log");
    let pk_log = mock.dir.join("pkexec.log");
    mock.write_script("zypper", "exit 0");
    mock.write_script(
        "snapper",
        r#"
if [ "$1" = "--csvout" ] && [ "$2" = "list" ]; then
  echo "number,type,pre-number,date,user,used-space,cleanup,description,userdata"
  echo "0,single,,,root,,,current,"
  echo "11,pre,,2026-12-01 09:00:00,root,1 MiB,number,transactional-update,"
  echo "12,post,11,2026-12-01 09:01:00,root,2 MiB,number,transactional-update,"
  exit 0
fi
exit 0
"#,
    );
    mock.write_script(
        "transactional-update",
        &format!(r#"echo "$@" >> "{}"; exit 0"#, tu_log.display()),
    );
    mock.write_script(
        "pkexec",
        &format!(r#"echo "$@" >> "{}"; exec "$@""#, pk_log.display()),
    );
    let env_vars = [("XDG_CONFIG_HOME", mock.dir.to_str().expect("utf8"))];

    let hist = run_rpmx(&mock.dir, &env_vars, &["--output", "json", "history"]);
    assert_eq!(hist.status.code(), Some(0));
    let hist_events = parse_ndjson(&hist.stdout);
    assert!(
        hist_events.iter().any(|v| {
            v["kind"] == "history-entry"
                && v["data"]["id"] == "12"
                && v["data"]["source"] == "transactional-update"
                && v["data"]["rollback_id"] == "12"
        }),
        "{hist_events:?}"
    );

    let rb_missing = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "rollback", "999"],
    );
    assert_eq!(rb_missing.status.code(), Some(15));
    assert!(!pk_log.exists());

    let rb_range = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "rollback", "11..12"],
    );
    assert_eq!(rb_range.status.code(), Some(1));
    let range_events = parse_ndjson(&rb_range.stdout);
    assert!(
        range_events
            .iter()
            .any(|v| v["type"] == "error" && v["code"] == "unsupported_operation"),
        "{range_events:?}"
    );
    assert!(!pk_log.exists());

    let rb_confirm = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "rollback", "12"],
    );
    assert_eq!(rb_confirm.status.code(), Some(10));
    let confirm_events = parse_ndjson(&rb_confirm.stdout);
    assert_eq!(confirm_events[1]["requires_elevation"], true);
    assert_eq!(confirm_events[1]["reboot_required"], true);

    let rb_apply = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "--yes", "rollback", "12"],
    );
    assert_eq!(rb_apply.status.code(), Some(0));
    let log = fs::read_to_string(&tu_log).expect("transactional-update log");
    assert!(log.contains("--non-interactive rollback 12"), "{log}");
}

#[test]
fn cli_search_text_and_json_surface_verified_badge_only_when_true() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "search" ]; then
  echo "ripgrep.x86_64 : Fast search tool"
  echo "lazygit.x86_64 : COPR [unofficial] git TUI"
  echo "unknown-tool.x86_64 : Unresolved tool"
elif [ "$1" = "repoquery" ]; then
  printf "ripgrep\tfedora\n"
  printf "lazygit\tcopr:copr.fedorainfracloud.org:atim:lazygit\n"
fi
exit 0
"#,
    );
    let cfg_path = mock.dir.join("config.toml");
    fs::write(&cfg_path, "[sources]\nenabled = [\"native\"]\n").expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_str.as_str()),
    ];

    let json_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "tool"],
    );
    assert_eq!(json_out.status.code(), Some(0));
    let events = parse_ndjson(&json_out.stdout);
    let pkgs: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["type"] == "item" && e["kind"] == "package")
        .map(|e| &e["data"])
        .collect();
    assert_eq!(pkgs.len(), 3);
    let rg = pkgs
        .iter()
        .find(|p| p["name"] == "ripgrep")
        .expect("ripgrep");
    let lg = pkgs
        .iter()
        .find(|p| p["name"] == "lazygit")
        .expect("lazygit");
    let unk = pkgs
        .iter()
        .find(|p| p["name"] == "unknown-tool")
        .expect("unknown-tool");
    assert_eq!(rg["verified"], serde_json::Value::Bool(true));
    assert_eq!(lg["verified"], serde_json::Value::Bool(false));
    assert!(
        unk.get("verified").is_none(),
        "expected omitted verified: {unk}"
    );

    let text_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "text", "search", "tool"],
    );
    assert_eq!(text_out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    let rg_line = stdout
        .lines()
        .find(|l| l.starts_with("ripgrep"))
        .expect("ripgrep line");
    let lg_line = stdout
        .lines()
        .find(|l| l.starts_with("lazygit"))
        .expect("lazygit line");
    let unk_line = stdout
        .lines()
        .find(|l| l.starts_with("unknown-tool"))
        .expect("unknown-tool line");
    assert!(
        rg_line.contains("[verified]"),
        "expected [verified]: {rg_line}"
    );
    assert!(
        !lg_line.contains("[verified]"),
        "unexpected [verified]: {lg_line}"
    );
    assert!(
        !unk_line.contains("[verified]"),
        "unexpected [verified]: {unk_line}"
    );
}

#[cfg(feature = "provider-obs")]
#[test]
fn opensuse_aeon_offline_obs_search_and_sources_list_pass_no_refresh_and_skip_curl() {
    let mock = MockEnv::new("opensuse-aeon");
    mock.write_script("transactional-update", "exit 0");
    mock.write_script(
        "zypper",
        r#"
echo "$@" >> "$(dirname "$0")/zypper.log"
if echo "$*" | grep -q " lr$"; then
  printf '%s\n' '<?xml version="1.0"?><stream><repo-list><repo alias="repo-oss" name="openSUSE-Tumbleweed-Oss" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo><repo alias="obs-home" name="obs:home" enabled="1"><url>https://download.opensuse.org/repositories/home:/dev/openSUSE_Tumbleweed/</url></repo></repo-list></stream>'
  exit 0
fi
if echo "$*" | grep -q -- "-r obs-home"; then
  printf '%s\n' '<?xml version="1.0"?><stream><search-result><solvable-list><solvable status="not-installed" name="obs-tool" edition="1.0-1" repository="obs-home" summary="OBS pkg"/></solvable-list></search-result></stream>'
  exit 0
fi
printf '%s\n' '<?xml version="1.0"?><stream><search-result><solvable-list><solvable status="not-installed" name="ripgrep" edition="14.1.0-1" repository="repo-oss" summary="Official"/></solvable-list></search-result></stream>'
"#,
    );
    mock.write_script(
        "curl",
        "echo \"$@\" >> \"$(dirname \"$0\")/curl.log\"\nexit 99",
    );

    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"obs\"]\n\n[behavior]\noffline = true\n",
    )
    .expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CONFIG", cfg_str.as_str()),
        (
            "RPMX_OBS_SEARCH_URL",
            "https://api.opensuse.org/search/published/binary/id",
        ),
    ];

    let search_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "tool"],
    );
    assert_eq!(search_out.status.code(), Some(0));
    let events = parse_ndjson(&search_out.stdout);
    let pkgs: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "item" && e["kind"] == "package")
        .map(|e| &e["data"])
        .collect();
    assert_eq!(
        pkgs.iter()
            .find(|p| p["source"] == "native" && p["name"] == "ripgrep")
            .expect("native ripgrep")["verified"],
        Value::Bool(true)
    );
    assert_eq!(
        pkgs.iter()
            .find(|p| p["source"] == "obs" && p["name"] == "obs-tool")
            .expect("obs obs-tool")["verified"],
        Value::Bool(false)
    );

    let sources_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "sources", "list", "--from", "obs"],
    );
    assert_eq!(sources_out.status.code(), Some(0));
    assert!(parse_ndjson(&sources_out.stdout).iter().any(|e| {
        e["type"] == "item" && e["kind"] == "source" && e["data"]["id"] == "obs-home"
    }));
    assert!(!mock.dir.join("curl.log").exists(), "curl skipped offline");
    let zypper_log = fs::read_to_string(mock.dir.join("zypper.log")).expect("zypper.log");
    let lines: Vec<&str> = zypper_log.lines().collect();
    assert!(!lines.is_empty(), "expected zypper invocations");
    assert!(
        lines
            .iter()
            .all(|line| line.split_whitespace().any(|tok| tok == "--no-refresh")),
        "missing --no-refresh in zypper.log:\n{zypper_log}"
    );
}

#[test]
fn opensuse_zypper_cli_rejects_xml_attr_spoof_percent_traversal_and_handles_106_self_closing() {
    let mock = MockEnv::new("opensuse-tumbleweed");
    mock.write_script(
        "zypper",
        r#"
if echo "$*" | grep -q " lr$"; then
  printf '%s\n' '<?xml version="1.0"?><stream><repo-list><repo alias="repo-oss" name="openSUSE-Tumbleweed-Oss" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo><repo alias="obs-evil" name="obs:evil" enabled="1"><url>https://download.opensuse.org/repositories/home:/evil/openSUSE_Tumbleweed/</url></repo><repo alias="trav-pct" name="trav:pct" enabled="1"><url>https://download.opensuse.org/tumbleweed/%2e%2e/repositories/home:/evil/openSUSE_Tumbleweed/</url></repo></repo-list></stream>'
  exit 0
fi
if echo "$*" | grep -q "empty106"; then
  printf '%s\n' '<?xml version="1.0"?><stream><message type="warning">Repository is out-of-date.</message><search-result version="0.0"><solvable-list/></search-result></stream>'
  exit 106
fi
printf '%s\n' '<?xml version="1.0"?><stream><search-result><solvable-list><solvable status="not-installed" summary='\''repository="repo-oss" hack'\'' name="evil-pkg" edition="1.0" repository="obs-evil" kind="package"/><solvable status="not-installed" name="trav-pkg" edition="1.0" repository="trav-pct" summary="TravPct" kind="package"/></solvable-list></search-result></stream>'
"#,
    );

    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\"]\n\n[behavior]\noffline = true\n",
    )
    .expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let env_vars = [("RPMX_CONFIG", cfg_str.as_str())];

    let spoof_out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "--from", "native", "evil"],
    );
    assert_eq!(spoof_out.status.code(), Some(0));
    let events = parse_ndjson(&spoof_out.stdout);
    let pkgs: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "item" && e["kind"] == "package")
        .map(|e| &e["data"])
        .collect();
    assert_eq!(pkgs.len(), 2);
    assert_eq!(
        pkgs.iter()
            .find(|p| p["name"] == "evil-pkg")
            .expect("evil-pkg")["verified"],
        Value::Bool(false)
    );
    assert_eq!(
        pkgs.iter()
            .find(|p| p["name"] == "trav-pkg")
            .expect("trav-pkg")["verified"],
        Value::Bool(false)
    );

    let empty_106 = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "--from", "native", "empty106"],
    );
    assert_eq!(
        empty_106.status.code(),
        Some(0),
        "exit 106 with <solvable-list/> must exit 0: {}",
        String::from_utf8_lossy(&empty_106.stdout)
    );
    let empty_events = parse_ndjson(&empty_106.stdout);
    assert_eq!(
        empty_events
            .iter()
            .filter(|e| e["type"] == "item" && e["kind"] == "package")
            .count(),
        0
    );
}

#[cfg(feature = "provider-copr")]
#[test]
fn fedora_copr_offline_skips_curl_in_cli_search_and_info() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script(
        "dnf5",
        r#"
if [ "$1" = "copr" ] && [ "$2" = "list" ]; then
  echo "copr.fedorainfracloud.org/atim/lazygit"
  exit 0
fi
exit 0
"#,
    );
    mock.write_script(
        "curl",
        "echo \"$@\" >> \"$(dirname \"$0\")/curl.log\"\nexit 99",
    );

    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"copr\"]\n\n[behavior]\noffline = true\n",
    )
    .expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_CONFIG", cfg_str.as_str()),
    ];

    let search = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "--from", "copr", "lazygit"],
    );
    assert_eq!(search.status.code(), Some(0));
    assert!(
        !mock.dir.join("curl.log").exists(),
        "curl must be skipped offline in copr search"
    );

    let info = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "info", "--from", "copr", "atim/lazygit"],
    );
    assert_eq!(info.status.code(), Some(0));
    assert!(
        !mock.dir.join("curl.log").exists(),
        "curl must be skipped offline in copr info"
    );
}

#[test]
fn opensuse_zypper_cli_rejects_userinfo_spoof_and_parses_multiline_tags() {
    let mock = MockEnv::new("opensuse-tumbleweed");
    mock.write_script(
        "zypper",
        r#"
if echo "$*" | grep -q " lr$"; then
  printf '<?xml version="1.0"?><stream><repo-list>\n<repo\n  alias="repo-oss"\n  name="openSUSE-Tumbleweed-Oss"\n  enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>\n<repo alias="r-userinfo" name="r-userinfo" enabled="1"><url>https://download.opensuse.org:pass@evil.example.com/tumbleweed/repo/oss/</url></repo>\n</repo-list></stream>\n'
  exit 0
fi
printf '<?xml version="1.0"?><stream><search-result><solvable-list>\n<solvable\n  status="not-installed"\n  name="newline-pkg"\n  edition="1.0"\n  repository="repo-oss"\n  kind="package"/>\n<solvable status="not-installed" name="userinfo-pkg" edition="1.0" repository="r-userinfo" kind="package"/>\n</solvable-list></search-result></stream>\n'
"#,
    );

    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\"]\n\n[behavior]\noffline = true\n",
    )
    .expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let env_vars = [("RPMX_CONFIG", cfg_str.as_str())];

    let out = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "search", "--from", "native", "pkg"],
    );
    assert_eq!(out.status.code(), Some(0));
    let events = parse_ndjson(&out.stdout);
    let pkgs: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "item" && e["kind"] == "package")
        .map(|e| &e["data"])
        .collect();
    assert_eq!(
        pkgs.len(),
        2,
        "expected both newline-pkg and userinfo-pkg: {pkgs:?}"
    );
    assert_eq!(
        pkgs.iter()
            .find(|p| p["name"] == "newline-pkg")
            .expect("newline-pkg")["verified"],
        Value::Bool(true)
    );
    assert_eq!(
        pkgs.iter()
            .find(|p| p["name"] == "userinfo-pkg")
            .expect("userinfo-pkg")["verified"],
        Value::Bool(false)
    );
}

#[cfg(all(
    feature = "provider-github-releases",
    feature = "provider-cargo-binstall"
))]
#[test]
fn fedora_silverblue_offline_skips_curl_for_github_releases_and_cargo_binstall() {
    let mock = MockEnv::new("fedora-41-silverblue");
    mock.write_script("rpm-ostree", "exit 0");
    mock.write_script("cargo-binstall", "exit 0");
    mock.write_script("curl", "echo \"$@\" >> \"${0%/*}/curl.log\"\nexit 6");

    let cargo_home = mock.dir.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("mkdir cargo-home");
    let cargo_home_s = cargo_home.to_string_lossy().into_owned();
    let user_db_s = mock
        .dir
        .join("user-state.db")
        .to_string_lossy()
        .into_owned();
    let sys_db_s = mock.dir.join("sys-state.db").to_string_lossy().into_owned();
    let cfg_path = mock.dir.join("config.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"native\", \"github-releases\", \"cargo-binstall\"]\n\n[behavior]\noffline = true\n",
    )
    .expect("write cfg");
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let path_s = format!(
        "{}:{}",
        mock.dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env_vars = [
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_CONFIG", cfg_str.as_str()),
        ("RPMX_CARGO_HOME", cargo_home_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
        ("PATH", path_s.as_str()),
    ];

    for args in [
        &["--output", "json", "search", "ripgrep"][..],
        &[
            "--output",
            "json",
            "search",
            "--from",
            "github-releases",
            "ripgrep",
        ][..],
        &[
            "--output",
            "json",
            "search",
            "--from",
            "cargo-binstall",
            "ripgrep",
        ][..],
    ] {
        let out = run_rpmx(&mock.dir, &env_vars, args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "offline search {args:?} failed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            !mock.dir.join("curl.log").exists(),
            "offline search {args:?} must not invoke curl"
        );
    }
}

#[cfg(all(unix, feature = "provider-tarball"))]
fn assert_aeon_tukit_104_and_sb_ostree_deployment_update() {
    let aeon = MockEnv::new("opensuse-aeon");
    aeon.write_script("pkexec", r#"exec "$@""#);
    aeon.write_script(
        "transactional-update",
        r#"
if [ "$2" = "pkg" ] && [ "$3" = "remove" ]; then
  echo "ERROR: 'zypper -R /.snapshots/3/snapshot rm -y $5' returned with error code 104." >&2
  exit 1
fi
exit 0
"#,
    );
    let aeon_miss = run_rpmx(
        &aeon.dir,
        &[],
        &[
            "--output",
            "json",
            "--yes",
            "remove",
            "--from",
            "native",
            "missing-microos-pkg",
        ],
    );
    assert_eq!(aeon_miss.status.code(), Some(15));
    assert_eq!(parse_ndjson(&aeon_miss.stdout)[1]["code"], "not_found");

    let sb = MockEnv::new("fedora-41-silverblue");
    sb.write_script("pkexec", r#"exec "$@""#);
    sb.write_script(
        "rpm-ostree",
        r#"
if [ "$1" = "upgrade" ]; then
  echo "Staging deployment... done"
  exit 0
fi
exit 1
"#,
    );
    let upd_plan = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "update",
            "--from",
            "native",
            "ostree-deployment",
        ],
    );
    assert_eq!(upd_plan.status.code(), Some(10));
    let upd_apply = run_rpmx(
        &sb.dir,
        &[("RPMX_OSTREE_BOOTED", "1")],
        &[
            "--output",
            "json",
            "--yes",
            "update",
            "--from",
            "native",
            "ostree-deployment",
        ],
    );
    assert_eq!(upd_apply.status.code(), Some(0));
}

#[cfg(all(unix, feature = "provider-tarball"))]
#[test]
fn cli_immutable_tukit_104_ostree_deployment_update_and_usr_local_symlink() {
    assert_aeon_tukit_104_and_sb_ostree_deployment_update();

    let sb = MockEnv::new("fedora-41-silverblue");
    sb.write_script("pkexec", r#"RPMX_ASSUME_ROOT=1 exec "$@""#);
    sb.write_script("tar", r#"exec /usr/bin/tar "$@""#);
    sb.write_script("sha256sum", r#"exec /usr/bin/sha256sum "$@""#);

    let root = sb.dir.join("ostree-root");
    fs::create_dir_all(root.join("usr")).expect("mkdir usr");
    fs::create_dir_all(root.join("var")).expect("mkdir var");
    let sys_prefix = root.join("usr/local");
    std::os::unix::fs::symlink("../var/usrlocal", &sys_prefix).expect("symlink usr/local");

    let stage = sb.dir.join("tb-stage/sbtool-1.0/bin");
    fs::create_dir_all(&stage).expect("mkdir stage");
    let sb_bin = stage.join("sbtool");
    fs::write(&sb_bin, "#!/bin/sh\necho sbtool\n").expect("write sbtool");
    fs::set_permissions(&sb_bin, fs::Permissions::from_mode(0o755)).expect("chmod sbtool");
    let archive = sb.dir.join("sbtool-1.0.tar.gz");
    assert!(
        Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .args(["-C"])
            .arg(sb.dir.join("tb-stage"))
            .arg(".")
            .status()
            .expect("tar")
            .success()
    );

    let sys_prefix_s = sys_prefix.to_string_lossy().into_owned();
    let sys_db_s = root
        .join("var/lib/rpmx/state.db")
        .to_string_lossy()
        .into_owned();
    let user_db_s = root.join("home-user.db").to_string_lossy().into_owned();
    let archive_s = archive.to_string_lossy().into_owned();
    let sb_env = [
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_SYSTEM_PREFIX", sys_prefix_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sys_db_s.as_str()),
        ("RPMX_USER_STATE_DB", user_db_s.as_str()),
    ];
    assert_eq!(
        run_rpmx(
            &sb.dir,
            &sb_env,
            &[
                "--output", "json", "--system", "--yes", "install", "--from", "tarball", &archive_s
            ]
        )
        .status
        .code(),
        Some(0)
    );
    assert!(root.join("var/usrlocal/bin/sbtool").is_file());
}

#[test]
fn diagnostics_export_dash_writes_redacted_markdown_to_stdout_and_rejects_json_combo() {
    let mock = MockEnv::new("fedora-41-workstation");
    let log_dir = mock.dir.join("logs");
    fs::create_dir_all(&log_dir).expect("mkdir logs");
    let fake_tok = ["ghp", "0123456789abcdef0123"].join("_");
    fs::write(
        log_dir.join("rpmx.log"),
        format!(
            "[2026-12-06T07:00:00Z] [INFO] fetch https://alice:secret_pw@example.com/repo token={fake_tok} from /home/alice/pkgs\n"
        ),
    )
    .expect("write log");

    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(&cfg_path, "").expect("write cfg");
    let log_dir_s = log_dir.to_string_lossy().into_owned();
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let home_s = mock.dir.join("home-alice").to_string_lossy().into_owned();

    let text_out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .current_dir(&mock.dir)
        .args(["diagnostics", "--export", "-"])
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OSTREE_BOOTED", "0")
        .env("RPMX_ASSUME_ROOT", "0")
        .env("RPMX_CONFIG", &cfg_s)
        .env("RPMX_LOG_DIR", &log_dir_s)
        .env("HOME", &home_s)
        .env("USER", "alice")
        .output()
        .expect("run rpmx diagnostics --export -");
    assert_eq!(
        text_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    assert!(
        !mock.dir.join("-").exists(),
        "--export - must write to stdout, not create ./-"
    );
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        stdout.starts_with("# YAPA Diagnostics Report"),
        "expected raw Markdown on stdout, got: {stdout}"
    );
    assert!(
        !stdout.contains("Distro: ")
            && !stdout.contains("Log dir: ")
            && !stdout.contains("Issue URL: ")
            && !stdout.contains("Exported: ")
            && !stdout.contains("Collected redacted diagnostics."),
        "unexpected text summary lines mixed into stdout Markdown: {stdout}"
    );
    assert!(stdout.trim_end().ends_with("```"), "{stdout}");
    assert!(!stdout.contains("secret_pw"), "{stdout}");
    assert!(!stdout.contains(&fake_tok), "{stdout}");
    assert!(!stdout.contains("/home/alice"), "{stdout}");

    let json_out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .current_dir(&mock.dir)
        .args(["--output", "json", "diagnostics", "--export", "-"])
        .env("MOCK_BACKEND", &mock.dir)
        .env("RPMX_OSTREE_BOOTED", "0")
        .env("RPMX_ASSUME_ROOT", "0")
        .env("RPMX_CONFIG", &cfg_s)
        .env("RPMX_LOG_DIR", &log_dir_s)
        .output()
        .expect("run rpmx --output json diagnostics --export -");
    assert_eq!(json_out.status.code(), Some(2));
    assert!(!mock.dir.join("-").exists());
    let events = parse_ndjson(&json_out.stdout);
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["code"], "invalid_export_target");
    assert_eq!(events[2]["type"], "done");
    assert_eq!(events[2]["ok"], false);
    assert_eq!(events[2]["exit_code"], 2);
}

#[test]
fn cli_help_documents_cargo_binstall_and_github_releases_on_info_rollback_and_sha256() {
    let mock = MockEnv::new("fedora-41-workstation");

    let info_help = run_rpmx(&mock.dir, &[], &["info", "--help"]);
    assert_eq!(info_help.status.code(), Some(0));
    let info_txt = String::from_utf8_lossy(&info_help.stdout);
    assert!(info_txt.contains("cargo-binstall"), "{info_txt}");
    assert!(info_txt.contains("github-releases"), "{info_txt}");

    let install_help = run_rpmx(&mock.dir, &[], &["install", "--help"]);
    assert_eq!(install_help.status.code(), Some(0));
    let install_txt = String::from_utf8_lossy(&install_help.stdout);
    assert!(install_txt.contains("github-releases"), "{install_txt}");

    let rollback_help = run_rpmx(&mock.dir, &[], &["rollback", "--help"]);
    assert_eq!(rollback_help.status.code(), Some(0));
    let rollback_txt = String::from_utf8_lossy(&rollback_help.stdout);
    assert!(rollback_txt.contains("github-releases"), "{rollback_txt}");
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cli_list_installed_queries_both_flatpak_scopes_unless_flagged() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "flatpak",
        r#"
if [ "$2" = "list" ]; then
  if [ "$1" = "--system" ]; then
    printf 'org.example.SysApp\tSys App\t2.0\tSystem Flatpak app\n'
    printf 'org.example.SharedApp\tShared App\t1.0\tShared Flatpak app\n'
  else
    printf 'org.example.UserApp\tUser App\t1.0\tUser Flatpak app\n'
    printf 'org.example.SharedApp\tShared App\t1.0\tShared Flatpak app\n'
  fi
fi
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"flatpak\"]\npriority = [\"flatpak\"]\n[flatpak]\nscope = \"user\"\n",
    )
    .expect("write cfg");
    let cfg_s = cfg_path.to_string_lossy().into_owned();

    let both = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s), ("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "list", "--installed"],
    );
    assert_eq!(both.status.code(), Some(0));
    let items: Vec<(String, String)> = parse_ndjson(&both.stdout)
        .into_iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "package")
        .map(|v| {
            (
                v["data"]["name"].as_str().unwrap_or("").to_owned(),
                v["data"]["scope"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert!(
        items.contains(&("org.example.UserApp".to_owned(), "user".to_owned()))
            && items.contains(&("org.example.SysApp".to_owned(), "system".to_owned()))
            && items.contains(&("org.example.SharedApp".to_owned(), "user".to_owned()))
            && items.contains(&("org.example.SharedApp".to_owned(), "system".to_owned())),
        "expected both user and system flatpak rows in unscoped list --installed, got {items:?}"
    );

    let only_user = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s), ("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "--user", "list", "--installed"],
    );
    assert_eq!(only_user.status.code(), Some(0));
    let user_items: Vec<(String, String)> = parse_ndjson(&only_user.stdout)
        .into_iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "package")
        .map(|v| {
            (
                v["data"]["name"].as_str().unwrap_or("").to_owned(),
                v["data"]["scope"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert!(
        user_items.iter().all(|(_, s)| s == "user"),
        "{user_items:?}"
    );
    assert!(
        !user_items.iter().any(|(n, _)| n == "org.example.SysApp"),
        "{user_items:?}"
    );

    let only_sys = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s), ("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "--system", "list", "--installed"],
    );
    assert_eq!(only_sys.status.code(), Some(0));
    let sys_items: Vec<(String, String)> = parse_ndjson(&only_sys.stdout)
        .into_iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "package")
        .map(|v| {
            (
                v["data"]["name"].as_str().unwrap_or("").to_owned(),
                v["data"]["scope"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert!(
        sys_items.iter().all(|(_, s)| s == "system"),
        "{sys_items:?}"
    );
    assert!(
        !sys_items.iter().any(|(n, _)| n == "org.example.UserApp"),
        "{sys_items:?}"
    );
}

#[cfg(feature = "provider-flatpak")]
#[test]
fn cli_list_installed_warns_when_one_flatpak_scope_fails() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    mock.write_script(
        "flatpak",
        r#"
if [ "$2" = "list" ]; then
  if [ "$1" = "--system" ]; then
    echo "system flatpak db unavailable" >&2
    exit 1
  fi
  printf 'org.example.UserApp\tUser App\t1.0\tUser Flatpak app\n'
  exit 0
fi
exit 0
"#,
    );
    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"flatpak\"]\npriority = [\"flatpak\"]\n[flatpak]\nscope = \"user\"\n",
    )
    .expect("write cfg");
    let cfg_s = cfg_path.to_string_lossy().into_owned();

    let json_res = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s), ("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "list", "--installed"],
    );
    assert_eq!(json_res.status.code(), Some(0));
    let events = parse_ndjson(&json_res.stdout);
    assert!(
        events.iter().any(|v| {
            v["type"] == "item"
                && v["kind"] == "package"
                && v["data"]["name"].as_str() == Some("org.example.UserApp")
        }),
        "expected succeeding user item in output: {events:?}"
    );
    assert!(
        events.iter().any(|v| {
            v["type"] == "warning"
                && v["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("flatpak (system)"))
        }),
        "expected v1 warning event for failing system scope: {events:?}"
    );

    let text_res = run_rpmx(
        &mock.dir,
        &[("RPMX_CONFIG", &cfg_s), ("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "text", "list", "--installed"],
    );
    assert_eq!(text_res.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&text_res.stdout);
    let stderr = String::from_utf8_lossy(&text_res.stderr);
    assert!(stdout.contains("org.example.UserApp"), "{stdout}");
    assert!(
        stderr.contains("warning:") && stderr.contains("flatpak (system)"),
        "expected stderr warning for failing system scope: {stderr}"
    );
}

#[cfg(feature = "provider-tarball")]
fn extract_name_scope_pairs(stdout: &[u8]) -> Vec<(String, String)> {
    parse_ndjson(stdout)
        .into_iter()
        .filter(|v| v["type"] == "item" && v["kind"] == "package")
        .map(|v| {
            (
                v["data"]["name"].as_str().unwrap_or("").to_owned(),
                v["data"]["scope"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

#[cfg(feature = "provider-tarball")]
#[test]
fn cli_list_installed_queries_both_tarball_scopes_unless_flagged() {
    use rpmx_core::state::{InstalledTarball, StateScope, StateStore};

    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    let user_db = mock.dir.join("user-state.db");
    let sys_db = mock.dir.join("system-state.db");
    let store = StateStore::with_paths(user_db.clone(), sys_db.clone());
    for (scope, name, prefix) in [
        (StateScope::User, "user-tool", "/home/u/.local"),
        (StateScope::User, "shared-tool", "/home/u/.local"),
        (StateScope::System, "sys-tool", "/usr/local"),
        (StateScope::System, "shared-tool", "/usr/local"),
    ] {
        store
            .record_tarball(
                &InstalledTarball {
                    scope,
                    source: "tarball".to_owned(),
                    name: name.to_owned(),
                    version: "1.0.0".to_owned(),
                    prefix: prefix.to_owned(),
                    sha256: None,
                    uri: None,
                    installed_at: 1_700_000_000,
                },
                &[],
            )
            .expect("record tarball");
    }

    let cfg_path = mock.dir.join("rpmx.toml");
    fs::write(
        &cfg_path,
        "[sources]\nenabled = [\"tarball\"]\npriority = [\"tarball\"]\n[tarball]\nscope = \"user\"\n",
    )
    .expect("write cfg");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let udb_s = user_db.to_string_lossy().into_owned();
    let sdb_s = sys_db.to_string_lossy().into_owned();
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_OSTREE_BOOTED", "0"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];

    let both = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "list", "--installed"],
    );
    assert_eq!(both.status.code(), Some(0));
    let items = extract_name_scope_pairs(&both.stdout);
    assert!(
        items.contains(&("user-tool".to_owned(), "user".to_owned()))
            && items.contains(&("sys-tool".to_owned(), "system".to_owned()))
            && items.contains(&("shared-tool".to_owned(), "user".to_owned()))
            && items.contains(&("shared-tool".to_owned(), "system".to_owned())),
        "expected both user and system tarball rows in unscoped list --installed, got {items:?}"
    );

    let only_user = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "--user", "list", "--installed"],
    );
    let user_items = extract_name_scope_pairs(&only_user.stdout);
    assert_eq!(user_items.len(), 2, "{user_items:?}");
    assert!(
        user_items.iter().all(|(_, s)| s == "user"),
        "{user_items:?}"
    );

    let only_sys = run_rpmx(
        &mock.dir,
        &env_vars,
        &["--output", "json", "--system", "list", "--installed"],
    );
    let sys_items = extract_name_scope_pairs(&only_sys.stdout);
    assert_eq!(sys_items.len(), 2, "{sys_items:?}");
    assert!(
        sys_items.iter().all(|(_, s)| s == "system"),
        "{sys_items:?}"
    );
}

#[cfg(feature = "provider-homebrew")]
/// Builds a `MockEnv` configured with `brew`/`curl` mocks and returns `(mock, cfg, udb, sdb)`.
fn setup_homebrew_cli_mock(fixture: &str) -> (MockEnv, String, String, String) {
    let mock = MockEnv::new(fixture);
    mock.write_script(
        "brew",
        "echo \"$*\" >> \"$(dirname \"$0\")/brew.log\"\ncase \"$1\" in\n  list) echo \"bat 0.24.0\" ;;\n  outdated) echo '{\"formulae\":[{\"name\":\"bat\",\"installed_versions\":[\"0.24.0\"],\"current_version\":\"0.25.0\"}]}' ;;\n  tap) [ \"$#\" -gt 1 ] && echo \"tapped $2\" || echo \"oven-sh/bun\" ;;\n  install|upgrade|uninstall) echo \"ok $*\" ;;\n  search) echo \"jq\" ;;\n  *) exit 0 ;;\nesac",
    );
    mock.write_script(
        "curl",
        r#"echo '[{"name":"jq","versions":{"stable":"1.7.1"},"desc":"JSON CLI"}]'"#,
    );
    let cfg = mock.dir.join("cfg.toml");
    fs::write(&cfg, "[sources]\nenabled = [\"native\", \"homebrew\"]\n").expect("write cfg");
    let cfg_s = cfg.to_string_lossy().into_owned();
    let udb_s = mock.dir.join("user.db").to_string_lossy().into_owned();
    let sdb_s = mock.dir.join("sys.db").to_string_lossy().into_owned();
    (mock, cfg_s, udb_s, sdb_s)
}

#[cfg(feature = "provider-homebrew")]
/// Asserts `--from homebrew` search, two-phase plan/apply, and tap listing on `fixture`.
fn verify_homebrew_cli_on_fixture(fixture: &str) {
    let (mock, cfg_s, udb_s, sdb_s) = setup_homebrew_cli_mock(fixture);
    let ostree = if fixture.contains("silverblue") {
        "1"
    } else {
        "0"
    };
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_OSTREE_BOOTED", ostree),
        ("RPMX_HOMEBREW_API", "https://formulae.brew.sh/api"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];
    let search_args = ["--output", "json", "search", "--from", "homebrew", "jq"];
    let plan_args = ["--output", "json", "install", "--from", "homebrew", "jq"];
    let apply_args = [
        "--output", "json", "--yes", "install", "--from", "homebrew", "jq",
    ];
    let tap_args = ["--output", "json", "sources", "list", "--from", "homebrew"];
    let s_out = run_rpmx(&mock.dir, &env_vars, &search_args);
    let plan = run_rpmx(&mock.dir, &env_vars, &plan_args);
    let apply = run_rpmx(&mock.dir, &env_vars, &apply_args);
    let tap_out = run_rpmx(&mock.dir, &env_vars, &tap_args);
    assert_eq!(
        (s_out.status.code(), plan.status.code(), apply.status.code()),
        (Some(0), Some(10), Some(0))
    );
    assert!(
        parse_ndjson(&s_out.stdout)
            .iter()
            .any(|v| v["kind"] == "package" && v["data"]["name"] == "jq")
    );
    assert!(
        parse_ndjson(&tap_out.stdout)
            .iter()
            .any(|v| v["kind"] == "source" && v["data"]["id"] == "homebrew/core")
    );
}

#[cfg(feature = "provider-homebrew")]
/// Verifies `--from homebrew` works cleanly on both Fedora Atomic (`rpm-ostree`) and openSUSE Tumbleweed.
#[test]
fn homebrew_cli_round_trip_works_on_fedora_atomic_and_opensuse() {
    verify_homebrew_cli_on_fixture("fedora-41-silverblue");
    verify_homebrew_cli_on_fixture("opensuse-tumbleweed");
}

#[cfg(feature = "provider-homebrew")]
/// Asserts that `args` fails with `UnsupportedOp` without executing `brew`.
fn assert_homebrew_system_rejected(dir: &Path, env_vars: &[(&str, &str)], args: &[&str]) {
    let out = run_rpmx(dir, env_vars, args);
    assert_ne!(out.status.code(), Some(0), "expected failure for {args:?}");
    assert!(
        parse_ndjson(&out.stdout).iter().any(|v| {
            v["type"] == "error"
                && v["code"] == "unsupported_operation"
                && v["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("--system"))
        }),
        "expected UnsupportedOp error for {args:?}"
    );
    assert!(!dir.join("brew.log").exists(), "brew ran for {args:?}");
}

#[cfg(feature = "provider-homebrew")]
/// Verifies `--system` rejects explicit `homebrew` install, update, and tap mutations.
#[test]
fn homebrew_rejects_explicit_system_scope_commands() {
    let (mock, cfg_s, udb_s, sdb_s) = setup_homebrew_cli_mock("fedora-41-silverblue");
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_HOMEBREW_API", "https://formulae.brew.sh/api"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];
    let cases: [&[&str]; 5] = [
        &[
            "--output", "json", "--system", "install", "--from", "homebrew", "jq",
        ],
        &[
            "--output", "json", "--system", "--yes", "install", "--from", "homebrew", "jq",
        ],
        &[
            "--output",
            "json",
            "--system",
            "--dry-run",
            "install",
            "--from",
            "homebrew",
            "jq",
        ],
        &[
            "--output", "json", "--system", "update", "--from", "homebrew",
        ],
        &[
            "--output",
            "json",
            "--system",
            "sources",
            "add",
            "--from",
            "homebrew",
            "oven-sh/bun",
        ],
    ];
    for args in cases {
        assert_homebrew_system_rejected(&mock.dir, &env_vars, args);
    }
}

#[cfg(feature = "provider-homebrew")]
/// Verifies `--system` excludes `homebrew` from auto-routing across single and mixed configs.
#[test]
fn homebrew_excluded_from_system_auto_routing() {
    let (mock, _, udb_s, sdb_s) = setup_homebrew_cli_mock("fedora-41-silverblue");
    let brew_only = mock.dir.join("brew-only.toml");
    fs::write(&brew_only, "[sources]\nenabled = [\"homebrew\"]\n").unwrap();
    let brew_s = brew_only.to_string_lossy().into_owned();
    let brew_env = [
        ("RPMX_CONFIG", brew_s.as_str()),
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];
    assert_homebrew_system_rejected(
        &mock.dir,
        &brew_env,
        &["--output", "json", "--system", "--yes", "install", "jq"],
    );

    mock.write_script("rpm-ostree", "exit 0");
    let mixed = mock.dir.join("brew-native.toml");
    fs::write(
        &mixed,
        "[sources]\nenabled = [\"homebrew\", \"native\"]\npriority = [\"homebrew\", \"native\"]\n",
    )
    .unwrap();
    let mixed_s = mixed.to_string_lossy().into_owned();
    let mixed_env = [
        ("RPMX_CONFIG", mixed_s.as_str()),
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];
    let out = run_rpmx(
        &mock.dir,
        &mixed_env,
        &["--output", "json", "--system", "--yes", "install", "htop"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(!mock.dir.join("brew.log").exists());
}

#[cfg(feature = "provider-homebrew")]
/// Verifies `--user` permits explicit `homebrew` install, update, and tap mutations.
#[test]
fn homebrew_allows_user_scope_mutations() {
    let (mock, cfg_s, udb_s, sdb_s) = setup_homebrew_cli_mock("fedora-41-silverblue");
    let env_vars = [
        ("RPMX_CONFIG", cfg_s.as_str()),
        ("RPMX_OSTREE_BOOTED", "1"),
        ("RPMX_HOMEBREW_API", "https://formulae.brew.sh/api"),
        ("RPMX_USER_STATE_DB", udb_s.as_str()),
        ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
    ];
    let cases: [&[&str]; 3] = [
        &[
            "--output", "json", "--user", "--yes", "install", "--from", "homebrew", "jq",
        ],
        &[
            "--output", "json", "--user", "--yes", "update", "--from", "homebrew",
        ],
        &[
            "--output",
            "json",
            "--user",
            "--yes",
            "sources",
            "add",
            "--from",
            "homebrew",
            "oven-sh/bun",
        ],
    ];
    for args in cases {
        let out = run_rpmx(&mock.dir, &env_vars, args);
        assert_eq!(out.status.code(), Some(0), "expected success for {args:?}");
    }
    let log = fs::read_to_string(mock.dir.join("brew.log")).expect("brew.log");
    assert!(log.contains("install --formula -- jq"));
    assert!(log.contains("upgrade --formula -- bat"));
    assert!(log.contains("tap -- oven-sh/bun"));
}

#[cfg(feature = "provider-homebrew")]
/// Verifies unflagged user installs auto-route to `homebrew` when it is the enabled source.
#[test]
fn homebrew_auto_routes_unflagged_user_install() {
    let (mock, _, udb_s, sdb_s) = setup_homebrew_cli_mock("fedora-41-silverblue");
    let auto_cfg = mock.dir.join("auto-homebrew.toml");
    fs::write(&auto_cfg, "[sources]\nenabled = [\"homebrew\"]\n").unwrap();
    let auto_s = auto_cfg.to_string_lossy().into_owned();
    let out = run_rpmx(
        &mock.dir,
        &[
            ("RPMX_CONFIG", auto_s.as_str()),
            ("RPMX_OSTREE_BOOTED", "1"),
            ("RPMX_USER_STATE_DB", udb_s.as_str()),
            ("RPMX_SYSTEM_STATE_DB", sdb_s.as_str()),
        ],
        &["--output", "json", "--yes", "install", "jq"],
    );
    assert_eq!(out.status.code(), Some(0));
    let log = fs::read_to_string(mock.dir.join("brew.log")).expect("brew.log");
    assert!(log.contains("install --formula -- jq"));
}

#[cfg(feature = "provider-tarball")]
/// Verifies CLI `--sha256` flag is forwarded to provider dispatch rather than dropped.
#[test]
fn tarball_install_forwards_invalid_sha256_flag_to_provider_validation() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("pkexec", "exit 1\n");
    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &[
            "--output",
            "json",
            "--user",
            "--yes",
            "install",
            "--from",
            "tarball",
            "--sha256",
            "invalidhex",
            "https://example.invalid/demo.tar.gz",
        ],
    );
    assert_ne!(out.status.code(), Some(0));
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("SHA256") || combined.contains("sha256"),
        "expected SHA256 validation error, got: {combined}"
    );
}

#[test]
fn config_diagnostics_and_unknown_source_cli_error_paths_return_expected_codes() {
    let mock = MockEnv::new("fedora-41-workstation");
    let cfg_path = mock.dir.join("rpmx.toml");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let base_env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    let ro_set = run_rpmx(
        &mock.dir,
        &base_env,
        &[
            "--output",
            "json",
            "config",
            "set",
            "system.zypp.max_concurrent_connections",
            "4",
        ],
    );
    assert_eq!(ro_set.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&ro_set.stdout).contains("read_only_setting"));

    let zypp_get = run_rpmx(
        &mock.dir,
        &base_env,
        &[
            "--output",
            "json",
            "config",
            "get",
            "system.zypp.max_concurrent_connections",
        ],
    );
    assert!(matches!(zypp_get.status.code(), Some(0 | 15)));

    for args in [
        &["--output", "json", "config", "get", "bad.key"][..],
        &["--output", "json", "config", "set", "ui.theme", "neon"][..],
        &["--output", "json", "config", "reset", "bad.key"][..],
        &["--output", "json", "diagnostics", "--export", "-"][..],
        &["--output", "json", "diagnostics", "--template", "bad"][..],
    ] {
        let out = run_rpmx(&mock.dir, &base_env, args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error for {args:?}"
        );
    }

    let missing_imp = run_rpmx(
        &mock.dir,
        &base_env,
        &[
            "--output",
            "json",
            "config",
            "import",
            "/nonexistent/rpmx.toml",
        ],
    );
    assert_eq!(missing_imp.status.code(), Some(1));

    let bad_toml = mock.dir.join("bad.toml");
    fs::write(&bad_toml, "not = [valid").unwrap();
    let bad_s = bad_toml.to_string_lossy().into_owned();
    let bad_imp = run_rpmx(
        &mock.dir,
        &base_env,
        &["--output", "json", "config", "import", bad_s.as_str()],
    );
    assert_eq!(bad_imp.status.code(), Some(2));

    let export_out = mock.dir.join("exported.toml");
    let export_s = export_out.to_string_lossy().into_owned();
    let exp_ok = run_rpmx(
        &mock.dir,
        &base_env,
        &["--output", "json", "config", "export", export_s.as_str()],
    );
    assert_eq!(exp_ok.status.code(), Some(0));
    let imp_ok = run_rpmx(
        &mock.dir,
        &base_env,
        &["--output", "json", "config", "import", export_s.as_str()],
    );
    assert_eq!(imp_ok.status.code(), Some(0));
    let exp_fail = run_rpmx(
        &mock.dir,
        &base_env,
        &[
            "--output",
            "json",
            "config",
            "export",
            "/nonexistent-dir/out.toml",
        ],
    );
    assert_eq!(exp_fail.status.code(), Some(1));

    let exp_stdout = run_rpmx(
        &mock.dir,
        &base_env,
        &["--output", "json", "config", "export"],
    );
    assert_eq!(exp_stdout.status.code(), Some(0));
}

#[test]
fn diagnostics_and_unknown_source_cli_error_paths_return_expected_codes() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0\n");
    let cfg_path = mock.dir.join("rpmx.toml");
    let cfg_s = cfg_path.to_string_lossy().into_owned();
    let base_env = [("RPMX_OSTREE_BOOTED", "0"), ("RPMX_CONFIG", cfg_s.as_str())];

    for args in [
        &["--output", "json", "diagnostics", "--export", "-"][..],
        &["--output", "json", "diagnostics", "--template", "bad"][..],
    ] {
        let out = run_rpmx(&mock.dir, &base_env, args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error for {args:?}"
        );
    }

    let diag_file = mock.dir.join("diag.md");
    let diag_s = diag_file.to_string_lossy().into_owned();
    let diag_txt = run_rpmx(
        &mock.dir,
        &base_env,
        &[
            "--output",
            "text",
            "diagnostics",
            "--export",
            diag_s.as_str(),
        ],
    );
    assert_eq!(diag_txt.status.code(), Some(0));
    let diag_stdout = String::from_utf8_lossy(&diag_txt.stdout);
    assert!(diag_stdout.contains("Distro:"));
    assert!(diag_stdout.contains("Log dir:"));
    assert!(diag_stdout.contains("Issue URL:"));
    assert!(diag_stdout.contains("Exported:"));

    #[cfg(feature = "provider-tarball")]
    {
        let tb_cfg = mock.dir.join("tb.toml");
        fs::write(&tb_cfg, "[sources]\nenabled = [\"native\", \"tarball\"]\n").unwrap();
        let tb_cfg_s = tb_cfg.to_string_lossy().into_owned();
        let del_data_err = run_rpmx(
            &mock.dir,
            &[
                ("RPMX_OSTREE_BOOTED", "0"),
                ("RPMX_CONFIG", tb_cfg_s.as_str()),
            ],
            &[
                "--output",
                "json",
                "--system",
                "--yes",
                "remove",
                "--from",
                "tarball",
                "--delete-data",
                "demo",
            ],
        );
        assert_ne!(del_data_err.status.code(), Some(0));
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&del_data_err.stdout),
            String::from_utf8_lossy(&del_data_err.stderr)
        );
        assert!(combined.contains("--delete-data"), "{combined}");
    }

    for subcmd in ["info", "search"] {
        let unk = run_rpmx(
            &mock.dir,
            &[("RPMX_OSTREE_BOOTED", "0")],
            &["--output", "json", subcmd, "--from", "missing-src", "demo"],
        );
        assert_eq!(unk.status.code(), Some(15));
    }
}

mod cli_lifecycle;
