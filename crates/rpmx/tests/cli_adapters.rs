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
fn rejects_phase_2_source_override_with_clear_error() {
    let mock = MockEnv::new("fedora-41-workstation");
    mock.write_script("dnf5", "exit 0");
    let out = run_rpmx(
        &mock.dir,
        &[("RPMX_OSTREE_BOOTED", "0")],
        &["--output", "json", "search", "obs", "--from", "copr"],
    );
    assert_eq!(out.status.code(), Some(15));
    let lines = parse_ndjson(&out.stdout);
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["code"], "unknown_source");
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
