use rpmx_core::distro::{
    DetectError, DistroFamily, PackageManager, SystemProbe, UpgradeMode, detect_from_probe,
    parse_root_read_only,
};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/../../tests/fixtures/os-release/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).expect("read fixture")
}

fn probe_with(os_release_content: String) -> SystemProbe {
    SystemProbe {
        os_release_content,
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
        root_read_only: false,
    }
}

#[test]
fn detects_fedora_workstation_with_dnf5() {
    let mut probe = probe_with(fixture("fedora-41-workstation"));
    probe.has_dnf5 = true;
    let info = detect_from_probe(&probe).expect("fedora detected");
    assert_eq!(info.id, "fedora");
    assert_eq!(info.family, DistroFamily::Fedora);
    assert_eq!(info.variant.as_deref(), Some("workstation"));
    assert_eq!(info.version_id.as_deref(), Some("41"));
    assert!(!info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::Dnf5);
    assert_eq!(info.upgrade_mode, UpgradeMode::Upgrade);
    assert!(info.supports_rollback);
}

#[test]
fn falls_back_to_dnf_when_dnf5_absent() {
    let probe = probe_with(fixture("fedora-41-workstation"));
    let info = detect_from_probe(&probe).expect("fedora detected");
    assert_eq!(info.package_manager, PackageManager::Dnf);
}

#[test]
fn detects_fedora_silverblue_as_immutable_rpm_ostree() {
    let mut probe = probe_with(fixture("fedora-41-silverblue"));
    probe.ostree_booted = true;
    let info = detect_from_probe(&probe).expect("silverblue detected");
    assert_eq!(info.family, DistroFamily::Fedora);
    assert_eq!(info.variant.as_deref(), Some("silverblue"));
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::RpmOstree);
    assert_eq!(info.upgrade_mode, UpgradeMode::Upgrade);
    assert!(info.supports_rollback);
}

#[test]
fn detects_fedora_ostree_booted_even_without_atomic_variant_id() {
    let mut probe = probe_with("ID=fedora\nPRETTY_NAME=\"Fedora Bootc\"\n".to_owned());
    probe.ostree_booted = true;
    probe.has_dnf5 = true;
    let info = detect_from_probe(&probe).expect("bootc detected");
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::RpmOstree);
}

#[test]
fn detects_opensuse_tumbleweed_with_dup() {
    let probe = probe_with(fixture("opensuse-tumbleweed"));
    let info = detect_from_probe(&probe).expect("tumbleweed detected");
    assert_eq!(info.id, "opensuse-tumbleweed");
    assert_eq!(info.family, DistroFamily::OpenSuse);
    assert!(!info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::Zypper);
    assert_eq!(info.upgrade_mode, UpgradeMode::Dup);
}

#[test]
fn detects_opensuse_leap_with_up() {
    let probe = probe_with(fixture("opensuse-leap-15.6"));
    let info = detect_from_probe(&probe).expect("leap detected");
    assert_eq!(info.id, "opensuse-leap");
    assert_eq!(info.family, DistroFamily::OpenSuse);
    assert_eq!(info.version_id.as_deref(), Some("15.6"));
    assert!(!info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::Zypper);
    assert_eq!(info.upgrade_mode, UpgradeMode::Up);
}

#[test]
fn detects_opensuse_aeon_and_microos_as_transactional() {
    for name in ["opensuse-aeon", "opensuse-microos"] {
        let probe = probe_with(fixture(name));
        let info = detect_from_probe(&probe).expect("immutable suse detected");
        assert_eq!(info.family, DistroFamily::OpenSuse);
        assert!(info.is_immutable);
        assert_eq!(info.package_manager, PackageManager::TransactionalUpdate);
        assert_eq!(info.upgrade_mode, UpgradeMode::Dup);
        assert!(info.supports_rollback);
    }
}

#[test]
fn detects_unlabeled_opensuse_with_transactional_update_and_ro_root_as_immutable() {
    let mut probe = probe_with(fixture("opensuse-tumbleweed"));
    probe.has_transactional_update = true;
    probe.root_read_only = true;

    let info = detect_from_probe(&probe).expect("unlabeled atomic suse detected");
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::TransactionalUpdate);
    assert_eq!(info.upgrade_mode, UpgradeMode::Dup);
}

#[test]
fn keeps_opensuse_with_transactional_update_and_rw_root_as_mutable_zypper() {
    let mut probe = probe_with(fixture("opensuse-tumbleweed"));
    probe.has_transactional_update = true;
    probe.root_read_only = false;

    let info = detect_from_probe(&probe).expect("rw suse remains mutable");
    assert!(!info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::Zypper);
}

#[test]
fn parses_proc_mounts_for_read_only_root() {
    let ro_mounts = "\
rootfs / rootfs rw 0 0
/dev/sda2 / btrfs ro,relatime,space_cache=v2 0 0
/dev/sda1 /boot vfat rw,relatime 0 0
";
    assert!(parse_root_read_only(ro_mounts));

    let rw_root_ro_boot = "\
/dev/sda2 / btrfs rw,relatime 0 0
/dev/sda1 /boot ext4 ro,relatime 0 0
";
    assert!(!parse_root_read_only(rw_root_ro_boot));
    assert!(!parse_root_read_only(""));
}

#[test]
fn rejects_unsupported_distro_cleanly() {
    let probe = probe_with(fixture("arch-linux"));
    let err = detect_from_probe(&probe).expect_err("arch should be unsupported");
    assert_eq!(
        err,
        DetectError::UnsupportedDistro {
            id: "arch".to_owned(),
            pretty_name: Some("Arch Linux".to_owned()),
        }
    );
}

#[test]
fn handles_comments_whitespace_and_escaped_quotes_in_os_release() {
    let raw = r#"
# Comment line
  ID = "fedora"  
PRETTY_NAME="Fedora \"Custom\" Linux"
VARIANT_ID='kinoite'
"#;
    let probe = probe_with(raw.to_owned());
    let info = detect_from_probe(&probe).expect("parsed");
    assert_eq!(info.pretty_name, "Fedora \"Custom\" Linux");
    assert_eq!(info.variant.as_deref(), Some("kinoite"));
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::RpmOstree);
}

#[test]
fn errors_when_os_release_missing_id() {
    let probe = probe_with("NAME=Something\n".to_owned());
    assert_eq!(detect_from_probe(&probe), Err(DetectError::MissingId));
}
