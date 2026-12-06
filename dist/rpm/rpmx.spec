%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}
%{!?tag_prefix:%global tag_prefix gui-v}

Name:           rpmx
Version:        0.1.0
Release:        1%{?dist}
Summary:        YAPA headless multi-source package manager CLI and Polkit worker

License:        MIT OR Apache-2.0
URL:            https://github.com/aka-0x4C3DD/rpmx
%if "%{tag_prefix}" == "gui-v"
Source0:        https://github.com/aka-0x4C3DD/rpmx/archive/refs/tags/gui-v%{version}/%{name}-%{version}.tar.gz
%else
Source0:        https://github.com/aka-0x4C3DD/rpmx/archive/refs/tags/%{tag_prefix}%{version}/%{name}-%{version}.tar.gz
%endif
Source1:        %{name}-%{version}-vendor.tar.xz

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

Requires:       curl
Requires:       polkit
Recommends:     flatpak
Recommends:     zstd

%description
YAPA (powered by the headless rpmx CLI and its frozen v1 NDJSON contract)
is a policy-safe software manager for Fedora and openSUSE supporting mutable
and immutable host backends alongside Flatpak, COPR, OBS, AppImage, verified
tarball, cargo-binstall, and GitHub Releases sources.

%package gui
Summary:        YAPA (Yet Another Package management Application) — GTK4/Libadwaita GUI
Requires:       %{name} = %{version}-%{release}
Requires:       hicolor-icon-theme
Recommends:     flatpak

%description gui
Graphical GTK4 / Libadwaita application for YAPA that drives the headless rpmx
CLI, integrates with desktop files and AppStream metadata, and ships an optional
systemd user update-check timer.

%prep
%setup -q -a 1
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
install -Dm644 dist/polkit/io.github.aka_0x4C3DD.rpmx.policy \
  %{buildroot}%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

install -Dm755 target/release/rpmx-gui %{buildroot}%{_bindir}/rpmx-gui
install -Dm644 dist/applications/io.github.aka_0x4C3DD.rpmx.desktop \
  %{buildroot}%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
install -Dm644 dist/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml \
  %{buildroot}%{_datadir}/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml
install -Dm644 assets/icon.svg \
  %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg
install -Dm644 dist/systemd/rpmx-update-check.service \
  %{buildroot}%{_userunitdir}/rpmx-update-check.service
install -Dm644 dist/systemd/rpmx-update-check.timer \
  %{buildroot}%{_userunitdir}/rpmx-update-check.timer

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
%{buildroot}%{_bindir}/rpmx --version
%{buildroot}%{_bindir}/rpmx-gui --version

%files
%license LICENSE-MIT LICENSE-APACHE
%doc README.md docs/events.md
%{_bindir}/rpmx
%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

%files gui
%license LICENSE-MIT LICENSE-APACHE
%doc README.md
%{_bindir}/rpmx-gui
%{_datadir}/applications/io.github.aka_0x4C3DD.rpmx.desktop
%{_datadir}/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg
%{_userunitdir}/rpmx-update-check.service
%{_userunitdir}/rpmx-update-check.timer

%changelog
* Sun Dec 06 2026 aka-0x4C3DD <noreply@github.com> - 0.1.0-1
- Initial split rpmx (CLI/Polkit) and rpmx-gui (YAPA GTK4/Libadwaita UI) RPM packaging
