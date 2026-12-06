//! Host distribution and package-manager detection via `os-release` and atomic-system markers.

use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Supported distribution families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DistroFamily {
    #[serde(rename = "fedora")]
    Fedora,
    #[serde(rename = "opensuse")]
    OpenSuse,
}

/// Primary native/atomic package manager backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageManager {
    Dnf,
    Dnf5,
    RpmOstree,
    Zypper,
    TransactionalUpdate,
}

impl PackageManager {
    /// Returns the CLI executable name for this backend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dnf => "dnf",
            Self::Dnf5 => "dnf5",
            Self::RpmOstree => "rpm-ostree",
            Self::Zypper => "zypper",
            Self::TransactionalUpdate => "transactional-update",
        }
    }
}

/// Strategy used by `rpmx upgrade` for full-system upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpgradeMode {
    Upgrade,
    Dup,
    Up,
}

impl UpgradeMode {
    /// Returns the CLI strategy name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Upgrade => "upgrade",
            Self::Dup => "dup",
            Self::Up => "up",
        }
    }
}

/// Detected host distribution fingerprint and backend capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistroInfo {
    pub id: String,
    pub family: DistroFamily,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    pub pretty_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    pub is_immutable: bool,
    pub package_manager: PackageManager,
    pub upgrade_mode: UpgradeMode,
    pub supports_rollback: bool,
}

/// Inputs required to detect a host distribution without directly reading `/etc`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SystemProbe {
    pub os_release_content: String,
    pub ostree_booted: bool,
    pub has_dnf5: bool,
    pub has_transactional_update: bool,
    pub root_read_only: bool,
}

/// Failure modes for distribution detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectError {
    /// Host distribution is not a supported Fedora or openSUSE variant.
    UnsupportedDistro {
        id: String,
        pretty_name: Option<String>,
    },
    /// `os-release` did not define a non-empty `ID`.
    MissingId,
    /// Reading `os-release` from disk failed.
    Io(String),
}

impl fmt::Display for DetectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedDistro { id, pretty_name } => match pretty_name {
                Some(name) => write!(f, "Unsupported distribution: {name} (id={id})"),
                None => write!(f, "Unsupported distribution: {id}"),
            },
            Self::MissingId => write!(f, "os-release is missing a valid ID field"),
            Self::Io(msg) => write!(f, "failed to read host os-release: {msg}"),
        }
    }
}

impl std::error::Error for DetectError {}

const FEDORA_ATOMIC_VARIANTS: &[&str] = &[
    "silverblue",
    "kinoite",
    "sericea",
    "onyx",
    "sway-atomic",
    "budgie-atomic",
    "cosmic-atomic",
    "iot",
    "coreos",
];

const SUSE_ATOMIC_IDS: &[&str] = &[
    "opensuse-aeon",
    "opensuse-kalpa",
    "opensuse-microos",
    "microos",
];

/// Detects the current host distribution using environment probes (respecting `RPMX_OS_RELEASE`
/// and `MOCK_BACKEND` for root-free integration tests).
///
/// # Errors
/// Returns [`DetectError`] if `os-release` cannot be read, lacks `ID`, or is unsupported.
pub fn detect_host() -> Result<DistroInfo, DetectError> {
    let os_release_content = read_os_release()?;
    let ostree_booted = read_bool_env("RPMX_OSTREE_BOOTED")
        .unwrap_or_else(|| Path::new("/run/ostree-booted").exists());
    let root_read_only = read_bool_env("RPMX_ROOT_RO").unwrap_or_else(|| {
        fs::read_to_string("/proc/self/mounts").is_ok_and(|m| parse_root_read_only(&m))
    });
    let mock_dir = env::var_os("MOCK_BACKEND")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let probe = SystemProbe {
        os_release_content,
        ostree_booted,
        has_dnf5: has_binary("dnf5", mock_dir.as_deref()),
        has_transactional_update: has_binary("transactional-update", mock_dir.as_deref()),
        root_read_only,
    };
    detect_from_probe(&probe)
}

/// Parses `os-release` and classifies the target distribution from an explicit [`SystemProbe`].
///
/// # Errors
/// Returns [`DetectError`] if `ID` is missing or the distribution is unsupported.
pub fn detect_from_probe(probe: &SystemProbe) -> Result<DistroInfo, DetectError> {
    let fields = parse_os_release(&probe.os_release_content);
    let id = fields
        .get("ID")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or(DetectError::MissingId)?;

    let raw_pretty = fields
        .get("PRETTY_NAME")
        .or_else(|| fields.get("NAME"))
        .filter(|s| !s.is_empty())
        .cloned();
    let pretty_name = raw_pretty.clone().unwrap_or_else(|| id.clone());
    let variant = fields
        .get("VARIANT_ID")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let version_id = fields.get("VERSION_ID").cloned().filter(|s| !s.is_empty());
    let logo = parse_logo_field(&fields);

    if id == "fedora" {
        return Ok(detect_fedora(
            id,
            pretty_name,
            variant,
            version_id,
            logo,
            &fields,
            probe,
        ));
    }

    if let Some(info) = detect_opensuse(&id, &pretty_name, variant, version_id, logo, probe) {
        return Ok(info);
    }

    Err(DetectError::UnsupportedDistro {
        id,
        pretty_name: raw_pretty,
    })
}

/// Returns `true` when the final non-`rootfs` mount at `/` in `/proc/self/mounts` has option `ro`.
#[must_use]
pub fn parse_root_read_only(proc_mounts: &str) -> bool {
    let mut last_root_ro = None;
    for line in proc_mounts.lines() {
        let mut parts = line.split_whitespace();
        let (_source, Some(mountpoint), Some(fs_type), Some(options)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if mountpoint == "/" && fs_type != "rootfs" {
            last_root_ro = Some(options.split(',').any(|opt| opt == "ro"));
        }
    }
    last_root_ro.unwrap_or(false)
}

fn detect_fedora(
    id: String,
    pretty_name: String,
    variant: Option<String>,
    version_id: Option<String>,
    logo: Option<String>,
    fields: &HashMap<String, String>,
    probe: &SystemProbe,
) -> DistroInfo {
    let has_atomic_variant = variant
        .as_deref()
        .is_some_and(|v| FEDORA_ATOMIC_VARIANTS.contains(&v));
    let is_immutable =
        probe.ostree_booted || has_atomic_variant || fields.contains_key("OSTREE_VERSION");

    let package_manager = if is_immutable {
        PackageManager::RpmOstree
    } else if probe.has_dnf5 {
        PackageManager::Dnf5
    } else {
        PackageManager::Dnf
    };

    DistroInfo {
        id,
        family: DistroFamily::Fedora,
        variant,
        version_id,
        pretty_name,
        logo,
        is_immutable,
        package_manager,
        upgrade_mode: UpgradeMode::Upgrade,
        supports_rollback: true,
    }
}

fn detect_opensuse(
    id: &str,
    pretty_name: &str,
    variant: Option<String>,
    version_id: Option<String>,
    logo: Option<String>,
    probe: &SystemProbe,
) -> Option<DistroInfo> {
    let is_atomic_id = SUSE_ATOMIC_IDS.contains(&id);
    let is_atomic_variant = variant
        .as_deref()
        .is_some_and(|v| matches!(v, "aeon" | "kalpa" | "microos"));

    let upgrade_mode = if is_atomic_id {
        UpgradeMode::Dup
    } else {
        match id {
            "opensuse-tumbleweed" | "opensuse-slowroll" => UpgradeMode::Dup,
            "opensuse-leap" => UpgradeMode::Up,
            "opensuse" => {
                if pretty_name.to_ascii_lowercase().contains("tumbleweed") {
                    UpgradeMode::Dup
                } else {
                    UpgradeMode::Up
                }
            }
            _ => return None,
        }
    };

    let is_immutable = is_atomic_id
        || is_atomic_variant
        || (probe.has_transactional_update && probe.root_read_only);
    let package_manager = if is_immutable {
        PackageManager::TransactionalUpdate
    } else {
        PackageManager::Zypper
    };

    Some(DistroInfo {
        id: id.to_owned(),
        family: DistroFamily::OpenSuse,
        variant,
        version_id,
        pretty_name: pretty_name.to_owned(),
        logo,
        is_immutable,
        package_manager,
        upgrade_mode,
        supports_rollback: true,
    })
}

fn parse_logo_field(fields: &HashMap<String, String>) -> Option<String> {
    fields
        .get("LOGO")
        .map(|s| s.trim().to_owned())
        .filter(|s| is_valid_logo_name(s))
}

fn is_valid_logo_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains(['/', '\\', '\0', '"', '\''])
        && !s.chars().any(char::is_control)
}

fn parse_os_release(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_owned(), parse_os_release_value(raw_val.trim()));
    }
    map
}

fn parse_os_release_value(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return unescape_double_quoted(inner);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner.to_owned();
    }
    raw.to_owned()
}

fn unescape_double_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn read_os_release() -> Result<String, DetectError> {
    if let Some(path) = env::var_os("RPMX_OS_RELEASE").filter(|v| !v.is_empty()) {
        return fs::read_to_string(&path).map_err(|e| DetectError::Io(e.to_string()));
    }
    if let Some(mock_dir) = env::var_os("MOCK_BACKEND").filter(|v| !v.is_empty()) {
        let mock_file = Path::new(&mock_dir).join("os-release");
        if mock_file.is_file() {
            return fs::read_to_string(mock_file).map_err(|e| DetectError::Io(e.to_string()));
        }
    }
    for candidate in ["/etc/os-release", "/usr/lib/os-release"] {
        if Path::new(candidate).is_file() {
            return fs::read_to_string(candidate).map_err(|e| DetectError::Io(e.to_string()));
        }
    }
    Err(DetectError::Io(
        "neither /etc/os-release nor /usr/lib/os-release exists".to_owned(),
    ))
}

fn read_bool_env(name: &str) -> Option<bool> {
    let val = env::var(name).ok()?;
    match val.trim() {
        "1" | "true" | "TRUE" => Some(true),
        "0" | "false" | "FALSE" => Some(false),
        _ => None,
    }
}

/// Returns `true` if `name` is executable in `MOCK_BACKEND` (when set) or `PATH`/sbin.
#[must_use]
pub fn is_binary_available(name: &str) -> bool {
    let mock_dir = env::var_os("MOCK_BACKEND")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    has_binary(name, mock_dir.as_deref())
}

fn has_binary(name: &str, mock_dir: Option<&Path>) -> bool {
    if let Some(dir) = mock_dir {
        return is_executable(&dir.join(name));
    }
    if env::var_os("PATH").is_some_and(|path_var| {
        env::split_paths(&path_var).any(|dir| is_executable(&dir.join(name)))
    }) {
        return true;
    }
    ["/usr/sbin", "/sbin"]
        .iter()
        .any(|dir| is_executable(&Path::new(dir).join(name)))
}

pub(crate) fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
