use std::fs;
use std::process::Command;

use serde_json::Value;

fn fixture_path(name: &str) -> String {
    format!(
        "{}/../../tests/fixtures/os-release/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

#[test]
fn detect_json_succeeds_for_fedora_fixture() {
    let out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["--output", "json", "detect"])
        .env("RPMX_OS_RELEASE", fixture_path("fedora-41-workstation"))
        .env("RPMX_OSTREE_BOOTED", "0")
        .output()
        .expect("run rpmx detect");

    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();

    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["event"], "v1");
    assert_eq!(lines[0]["type"], "start");
    assert_eq!(lines[0]["command"], "detect");

    assert_eq!(lines[1]["type"], "item");
    assert_eq!(lines[1]["kind"], "distro");
    assert_eq!(lines[1]["data"]["id"], "fedora");
    assert_eq!(lines[1]["data"]["family"], "fedora");
    assert_eq!(lines[1]["data"]["is_immutable"], false);

    assert_eq!(lines[2]["type"], "done");
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["exit_code"], 0);
}

#[test]
fn detect_json_uses_mock_backend_dir_for_dnf5_and_os_release() {
    let mock_dir = std::env::temp_dir().join(format!("rpmx-mock-detect-{}", std::process::id()));
    let _ = fs::remove_dir_all(&mock_dir);
    fs::create_dir_all(&mock_dir).expect("create mock dir");
    fs::copy(
        fixture_path("fedora-41-workstation"),
        mock_dir.join("os-release"),
    )
    .expect("copy os-release");
    fs::write(mock_dir.join("dnf5"), "#!/bin/sh\nexit 0\n").expect("write mock dnf5");

    let out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["--output", "json", "detect"])
        .env("MOCK_BACKEND", &mock_dir)
        .env("RPMX_OSTREE_BOOTED", "0")
        .env_remove("RPMX_OS_RELEASE")
        .output()
        .expect("run rpmx detect");

    let _ = fs::remove_dir_all(&mock_dir);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();

    assert_eq!(lines[1]["data"]["package_manager"], "dnf5");
}

#[test]
fn detect_json_detects_unlabeled_opensuse_transactional_via_mock_backend() {
    let mock_dir =
        std::env::temp_dir().join(format!("rpmx-mock-detect-suse-{}", std::process::id()));
    let _ = fs::remove_dir_all(&mock_dir);
    fs::create_dir_all(&mock_dir).expect("create mock dir");
    fs::copy(
        fixture_path("opensuse-tumbleweed"),
        mock_dir.join("os-release"),
    )
    .expect("copy os-release");
    fs::write(mock_dir.join("transactional-update"), "#!/bin/sh\nexit 0\n")
        .expect("write mock transactional-update");

    let out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["--output", "json", "detect"])
        .env("MOCK_BACKEND", &mock_dir)
        .env("RPMX_ROOT_RO", "1")
        .env_remove("RPMX_OS_RELEASE")
        .output()
        .expect("run rpmx detect");

    let _ = fs::remove_dir_all(&mock_dir);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();

    assert_eq!(lines[1]["data"]["is_immutable"], true);
    assert_eq!(lines[1]["data"]["package_manager"], "transactional-update");
}

#[test]
fn detect_json_returns_exit_11_for_unsupported_distro() {
    let out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["--output", "json", "detect"])
        .env("RPMX_OS_RELEASE", fixture_path("arch-linux"))
        .output()
        .expect("run rpmx detect");

    assert_eq!(out.status.code(), Some(11));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();

    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["type"], "start");
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["code"], "unsupported_distro");
    assert_eq!(lines[2]["type"], "done");
    assert_eq!(lines[2]["ok"], false);
    assert_eq!(lines[2]["exit_code"], 11);
}

#[test]
fn detect_text_prints_summary_for_silverblue_fixture() {
    let out = Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(["detect"])
        .env("RPMX_OS_RELEASE", fixture_path("fedora-41-silverblue"))
        .env("RPMX_OSTREE_BOOTED", "1")
        .output()
        .expect("run rpmx detect");

    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rpm-ostree"));
    assert!(stdout.contains("immutable"));
}
