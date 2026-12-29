//! Critical system package guard preventing destructive native uninstalls and cascades.

use crate::adapter::BackendError;
use crate::events::PlannedChange;

const RPM_ARCH_SUFFIXES: &[&str] = &[
    ".x86_64", ".aarch64", ".noarch", ".i686", ".i586", ".armv7hl", ".ppc64le", ".s390x",
    ".riscv64", ".src",
];

const EXACT_PROTECTED_PACKAGES: &[&str] = &[
    "rpmx",
    "rpmx-gui",
    "yapa",
    "yapa-cli",
    "yapa-gui",
    "glibc",
    "rpm",
    "zypper",
    "rpm-ostree",
    "transactional-update",
    "polkit",
    "sudo",
    "bash",
    "coreutils",
    "gnome-shell",
    "mutter",
    "plasmashell",
    "kwin-wayland",
];

const PREFIX_PROTECTED_PACKAGES: &[&str] = &["systemd", "kernel", "grub2", "shim", "dbus", "dnf"];

fn strip_leading_epoch(token: &str) -> &str {
    if let Some((epoch, rest)) = token.split_once(':')
        && !epoch.is_empty()
        && epoch.bytes().all(|b| b.is_ascii_digit())
    {
        return rest;
    }
    token
}

fn strip_case_insensitive_rpm_arch(token: &str) -> &str {
    let lower = token.to_ascii_lowercase();
    for suffix in RPM_ARCH_SUFFIXES {
        if lower.ends_with(suffix) {
            return &token[..token.len() - suffix.len()];
        }
    }
    token
}

/// Normalizes an RPM package identifier, `.arch` token, or `NEVRA` into its lowercase base name.
#[must_use]
pub fn normalize_rpm_package_name(raw: &str) -> String {
    let trimmed = strip_leading_epoch(raw.trim());
    let without_arch = strip_case_insensitive_rpm_arch(trimmed);
    if let Some((nv, _rel)) = without_arch.rsplit_once('-')
        && let Some((name, ver)) = nv.rsplit_once('-')
        && !name.is_empty()
        && ver.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return name.to_ascii_lowercase();
    }
    without_arch.to_ascii_lowercase()
}

/// Returns `true` if `name` matches a critical system package that must never be removed.
#[must_use]
pub fn is_protected_system_package(name: &str) -> bool {
    let normalized = normalize_rpm_package_name(name);
    if normalized.is_empty() {
        return false;
    }
    EXACT_PROTECTED_PACKAGES.contains(&normalized.as_str())
        || PREFIX_PROTECTED_PACKAGES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
}

/// Rejects removal of a critical system package with [`BackendError::UnsupportedOp`].
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] when `name` resolves to a protected system package.
pub fn ensure_not_protected_package(name: &str) -> Result<(), BackendError> {
    if is_protected_system_package(name) {
        let normalized = normalize_rpm_package_name(name);
        return Err(BackendError::UnsupportedOp(format!(
            "refusing to remove protected critical system package `{normalized}`"
        )));
    }
    Ok(())
}

/// Rejects a removal transaction if any requested or cascaded package is protected.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] when any entry in `changes` is protected.
pub fn ensure_cascade_unprotected(
    requested: &[String],
    changes: &[PlannedChange],
) -> Result<(), BackendError> {
    let normalized_req: Vec<String> = requested
        .iter()
        .map(|s| normalize_rpm_package_name(s))
        .collect();
    for change in changes {
        if is_protected_system_package(&change.name) {
            let norm_dep = normalize_rpm_package_name(&change.name);
            if normalized_req.contains(&norm_dep) {
                return ensure_not_protected_package(&change.name);
            }
            if requested.is_empty() {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing orphan cleanup: transaction would cascade-remove protected critical system package `{norm_dep}`"
                )));
            }
            let target_label = requested.join(", ");
            return Err(BackendError::UnsupportedOp(format!(
                "refusing to remove `{target_label}`: transaction would cascade-remove protected critical system package `{norm_dep}`"
            )));
        }
    }
    Ok(())
}

/// Rejects every item in `names` that resolves to a protected critical system package.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any package in `names` is protected.
pub fn ensure_all_unprotected(names: &[String]) -> Result<(), BackendError> {
    for name in names {
        ensure_not_protected_package(name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_matching_covers_exact_and_prefix_names() {
        for protected in [
            "rpmx",
            "rpmx-gui",
            "yapa",
            "yapa-cli",
            "yapa-gui",
            "systemd",
            "systemd-libs",
            "systemd-udev",
            "glibc",
            "kernel",
            "kernel-core",
            "kernel-modules",
            "kernel-default",
            "grub2-common",
            "grub2-efi-x64",
            "shim-x64",
            "dbus-broker",
            "dbus-daemon",
            "rpm",
            "dnf",
            "dnf5",
            "zypper",
            "rpm-ostree",
            "transactional-update",
            "polkit",
            "sudo",
            "bash",
            "coreutils",
            "gnome-shell",
            "mutter",
            "plasmashell",
            "kwin-wayland",
        ] {
            assert!(is_protected_system_package(protected), "{protected}");
            assert!(matches!(
                ensure_not_protected_package(protected),
                Err(BackendError::UnsupportedOp(_))
            ));
        }
    }

    #[test]
    fn protected_matching_strips_nevra_and_avoids_false_positives() {
        for protected in [
            "systemd-256.8-1.fc41.x86_64",
            "yapa-cli-0.1.5-1.fc43.x86_64",
            "yapa-gui-0.1.5-1.fc43.x86_64",
            "kernel-default-6.12.1-1.x86_64",
            "BASH.X86_64",
            "0:bash-5.2.32-1.fc41.x86_64",
        ] {
            assert!(is_protected_system_package(protected), "{protected}");
        }
        for allowed in [
            "",
            "   ",
            "ripgrep",
            "rpmfusion-free-release",
            "rpmx-dummy-1.0-1.noarch",
            "rpmx-nonexistent-pkg",
            "bash-completion",
            "htop",
        ] {
            assert!(!is_protected_system_package(allowed), "{allowed}");
            assert!(ensure_not_protected_package(allowed).is_ok());
        }
    }

    #[test]
    fn cascade_guard_distinguishes_direct_and_cascaded_protected_targets() {
        let changes = vec![
            PlannedChange {
                action: "remove".to_owned(),
                name: "NetworkManager".to_owned(),
                version: Some("1.50.0".to_owned()),
                source: "native".to_owned(),
            },
            PlannedChange {
                action: "remove".to_owned(),
                name: "systemd".to_owned(),
                version: Some("256.8".to_owned()),
                source: "native".to_owned(),
            },
        ];
        let err = ensure_cascade_unprotected(&["NetworkManager".to_owned()], &changes)
            .expect_err("cascade must be blocked");
        assert!(matches!(err, BackendError::UnsupportedOp(_)));
        assert!(err.to_string().contains("systemd"));
        assert!(err.to_string().contains("NetworkManager"));

        let direct_err = ensure_cascade_unprotected(&["systemd".to_owned()], &changes)
            .expect_err("direct protected target must be blocked");
        assert!(matches!(direct_err, BackendError::UnsupportedOp(_)));
        assert!(!direct_err.to_string().contains("cascade-remove"));
    }
}
