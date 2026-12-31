%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}
%{!?upstream_version:%global upstream_version %{version}}

Name:           yapa
Version:        0.1.6
Release:        1%{?dist}
Summary:        YAPA (Yet Another Package management Application) for Fedora and openSUSE

License:        MIT OR Apache-2.0
URL:            https://github.com/aka-0x4C3DD/rpmx
Source0:        https://github.com/aka-0x4C3DD/rpmx/archive/refs/tags/v%{upstream_version}/rpmx-%{upstream_version}.tar.gz
Source1:        rpmx-%{upstream_version}-vendor.tar.xz

ExclusiveArch:  x86_64 aarch64

BuildRequires:  cargo >= 1.93
BuildRequires:  desktop-file-utils
BuildRequires:  gcc
BuildRequires:  pkgconfig(gtk4)
BuildRequires:  pkgconfig(libadwaita-1)
BuildRequires:  rust >= 1.93
%if 0%{?fedora}
BuildRequires:  systemd-rpm-macros
%else
BuildRequires:  systemd
%endif

%description
YAPA (powered by the headless rpmx CLI and its frozen v1 NDJSON contract)
is a policy-safe software manager for Fedora and openSUSE supporting mutable
and immutable host backends alongside Flatpak, Homebrew (Linuxbrew), COPR, OBS,
AppImage, verified tarball, cargo-binstall, and GitHub Releases sources.

%package -n yapa-cli
Summary:        YAPA headless multi-source package manager CLI (rpmx) and Polkit worker
Requires:       curl
Requires:       polkit
Recommends:     flatpak
Recommends:     zstd
Provides:       rpmx = %{version}-%{release}
Conflicts:      yapa-gui

%description -n yapa-cli
Headless rpmx CLI and Polkit worker for YAPA supporting mutable and immutable
Fedora/openSUSE host backends alongside Flatpak, Homebrew (Linuxbrew), COPR, OBS,
AppImage, verified tarballs, cargo-binstall, and GitHub Releases sources with a frozen v1 NDJSON contract.

%package -n yapa-gui
Summary:        YAPA (Yet Another Package management Application) — GTK4/Libadwaita GUI
Requires:       curl
Requires:       hicolor-icon-theme
Requires:       polkit
Recommends:     flatpak
Recommends:     zstd
Provides:       rpmx = %{version}-%{release}
Provides:       rpmx-gui = %{version}-%{release}
Conflicts:      yapa-cli

%description -n yapa-gui
Standalone graphical GTK4 / Libadwaita application for YAPA. Bundles the headless
rpmx CLI and Polkit policy alongside desktop integration, AppStream metadata,
and an optional systemd user update-check timer.

%prep
%setup -q -n rpmx-%{upstream_version} -a 1
mkdir -p .cargo
cat << 'EOF' > .cargo/config.toml
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
export CARGO_HOME="$PWD/.cargo-home"
cargo build --release --locked --offline -p rpmx
cargo build --release --locked --offline -p rpmx-gui --features gtk

%install
install -Dm755 target/release/rpmx %{buildroot}%{_bindir}/rpmx
install -Dm644 packaging/policies/io.github.aka_0x4C3DD.rpmx.policy \
  %{buildroot}%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

install -Dm755 target/release/rpmx-gui %{buildroot}%{_bindir}/rpmx-gui
install -Dm644 packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop \
  %{buildroot}%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
install -Dm644 packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml \
  %{buildroot}%{_datadir}/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml
install -Dm644 assets/app/icon.svg \
  %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg
install -Dm644 packaging/systemd/rpmx-update-check.service \
  %{buildroot}%{_userunitdir}/rpmx-update-check.service
install -Dm644 packaging/systemd/rpmx-update-check.timer \
  %{buildroot}%{_userunitdir}/rpmx-update-check.timer

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
%{buildroot}%{_bindir}/rpmx --version
%{buildroot}%{_bindir}/rpmx-gui --version

%files -n yapa-cli
%license LICENSE-MIT LICENSE-APACHE
%doc README.md docs/specs/events.md
%{_bindir}/rpmx
%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

%files -n yapa-gui
%license LICENSE-MIT LICENSE-APACHE
%doc README.md docs/specs/events.md
%{_bindir}/rpmx
%{_bindir}/rpmx-gui
%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy
%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
%{_datadir}/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg
%{_userunitdir}/rpmx-update-check.service
%{_userunitdir}/rpmx-update-check.timer

%changelog
* Wed Dec 30 2026 aka-0x4C3DD <noreply@github.com> - 0.1.6-1
- Add external app uninstall lifecycle (adopt, cleanup, batch remove, ostree-override, system RPM guards, and XDG Trash)
- Add Linux Homebrew provider, minimalist YAPA icon, monochrome symbolic source badges, Tumbleweed theme fixes, and 3-column package rows
- Add headless GTK display isolation, multi-DE visual regression gates, CycloneDX/SPDX SBOMs, SLSA provenance, and non-root GHCR containers

* Wed Dec 23 2026 aka-0x4C3DD <noreply@github.com> - 0.1.5-1
- Harden DNF and Flatpak provenance checks, tarball size caps, and URL/log secret redaction
- Serialize intra-process SQLite writers with user_version schema gating and upgrade workflows to Node 24 SHAs
- Add repository quality, supply-chain audit, Qlty, SonarQube, Graphify, and Gitar review configurations

* Fri Dec 18 2026 aka-0x4C3DD <noreply@github.com> - 0.1.4-1
- Force C message locale while keeping UTF-8 character handling across backend subprocesses
- Add PackageSummary.scope for dual-scope Flatpak removals and stacked immutable-reboot confirmation warnings
- Expand automated HTTP, crash-recovery, interactive Polkit PTY, Flatpak FUSE portal, Wayland HiDPI/CSS, and RPM swap tests

* Mon Dec 14 2026 aka-0x4C3DD <noreply@github.com> - 0.1.3-1
- Verify removal scope, package backups and CLI results before reporting success
- Harden archive handling and privileged workers, and update serde_json

* Mon Dec 07 2026 aka-0x4C3DD <noreply@github.com> - 0.1.2-1
- Fix Dashboard GPU stat-number glyph clipping, isolate Flatpak FUSE portal sessions with live bundle gate, and sync Tumbleweed snapshots

* Sun Dec 06 2026 aka-0x4C3DD <noreply@github.com> - 0.1.1-1
- Bump YAPA yapa-cli and standalone yapa-gui release to 0.1.1

* Sun Dec 06 2026 aka-0x4C3DD <noreply@github.com> - 0.1.0-1
- Unified v0.1.0 yapa-cli and standalone yapa-gui RPM packaging
