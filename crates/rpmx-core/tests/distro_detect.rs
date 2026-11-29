use rpmx_core::distro::{
    DetectError, DistroFamily, PackageManager, SystemProbe, UpgradeMode, detect_from_probe,
};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/../../tests/fixtures/os-release/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).expect("read fixture")
}

#[test]
fn detects_fedora_workstation_with_dnf5() {
    let probe = SystemProbe {
        os_release_content: fixture("fedora-41-workstation"),
        ostree_booted: false,
        has_dnf5: true,
        has_transactional_update: false,
    };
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
    let probe = SystemProbe {
        os_release_content: fixture("fedora-41-workstation"),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
    let info = detect_from_probe(&probe).expect("fedora detected");
    assert_eq!(info.package_manager, PackageManager::Dnf);
}

#[test]
fn detects_fedora_silverblue_as_immutable_rpm_ostree() {
    let probe = SystemProbe {
        os_release_content: fixture("fedora-41-silverblue"),
        ostree_booted: true,
        has_dnf5: false,
        has_transactional_update: false,
    };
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
    let probe = SystemProbe {
        os_release_content: "ID=fedora\nPRETTY_NAME=\"Fedora Bootc\"\n".to_owned(),
        ostree_booted: true,
        has_dnf5: true,
        has_transactional_update: false,
    };
    let info = detect_from_probe(&probe).expect("bootc detected");
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::RpmOstree);
}

#[test]
fn detects_opensuse_tumbleweed_with_dup() {
    let probe = SystemProbe {
        os_release_content: fixture("opensuse-tumbleweed"),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
    let info = detect_from_probe(&probe).expect("tumbleweed detected");
    assert_eq!(info.id, "opensuse-tumbleweed");
    assert_eq!(info.family, DistroFamily::OpenSuse);
    assert!(!info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::Zypper);
    assert_eq!(info.upgrade_mode, UpgradeMode::Dup);
}

#[test]
fn detects_opensuse_leap_with_up() {
    let probe = SystemProbe {
        os_release_content: fixture("opensuse-leap-15.6"),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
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
        let probe = SystemProbe {
            os_release_content: fixture(name),
            ostree_booted: false,
            has_dnf5: false,
            has_transactional_update: true,
        };
        let info = detect_from_probe(&probe).expect("immutable suse detected");
        assert_eq!(info.family, DistroFamily::OpenSuse);
        assert!(info.is_immutable);
        assert_eq!(info.package_manager, PackageManager::TransactionalUpdate);
        assert_eq!(info.upgrade_mode, UpgradeMode::Dup);
        assert!(info.supports_rollback);
    }
}

#[test]
fn rejects_unsupported_distro_cleanly() {
    let probe = SystemProbe {
        os_release_content: fixture("arch-linux"),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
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
    let probe = SystemProbe {
        os_release_content: raw.to_owned(),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
    let info = detect_from_probe(&probe).expect("parsed");
    assert_eq!(info.pretty_name, "Fedora \"Custom\" Linux");
    assert_eq!(info.variant.as_deref(), Some("kinoite"));
    assert!(info.is_immutable);
    assert_eq!(info.package_manager, PackageManager::RpmOstree);
}

#[test]
fn errors_when_os_release_missing_id() {
    let probe = SystemProbe {
        os_release_content: "NAME=Something\n".to_owned(),
        ostree_booted: false,
        has_dnf5: false,
        has_transactional_update: false,
    };
    assert_eq!(detect_from_probe(&probe), Err(DetectError::MissingId));
}
