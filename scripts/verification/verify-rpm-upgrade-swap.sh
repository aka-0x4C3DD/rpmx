#!/usr/bin/env bash
# Reproducible Podman verification for RPM upgrade (previous -> current) and
# split-package swap transitions (`yapa-cli` <-> standalone `yapa-gui`) on Fedora and openSUSE.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

RPM_DIR=""
SRPM_DIR=""
SAVE_RPM_DIR=""
DISTRO="all"
IN_CONTAINER=0

while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --rpm-dir)
      RPM_DIR="${2:?missing path after --rpm-dir}"
      shift 2
      ;;
    --srpm-dir)
      SRPM_DIR="${2:?missing path after --srpm-dir}"
      shift 2
      ;;
    --save-rpm-dir)
      SAVE_RPM_DIR="${2:?missing path after --save-rpm-dir}"
      shift 2
      ;;
    --distro)
      DISTRO="${2:?missing distro after --distro}"
      shift 2
      ;;
    --in-container)
      IN_CONTAINER=1
      shift
      ;;
    -h|--help)
      cat <<EOF
Usage: $0 [--rpm-dir <dir>] [--srpm-dir <dir>] [--save-rpm-dir <dir>] [--distro fedora|opensuse|all] [--in-container]
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

verify_installed_rpms_in_guest() {
  local kind="$1"
  local rpm_dir="$2"

  local cli_rpm gui_rpm
  cli_rpm="$(find "$rpm_dir" -maxdepth 2 -type f -name 'yapa-cli-*.rpm' | head -n 1)"
  gui_rpm="$(find "$rpm_dir" -maxdepth 2 -type f -name 'yapa-gui-*.rpm' | head -n 1)"
  if [[ -z "$cli_rpm" || ! -f "$cli_rpm" ]]; then
    echo "Missing yapa-cli RPM in $rpm_dir" >&2
    exit 1
  fi
  if [[ -z "$gui_rpm" || ! -f "$gui_rpm" ]]; then
    echo "Missing yapa-gui RPM in $rpm_dir" >&2
    exit 1
  fi

  local pkg_ver pkg_arch
  pkg_ver="$(rpm -qp --queryformat '%{VERSION}' "$cli_rpm")"
  pkg_arch="$(rpm -qp --queryformat '%{ARCH}' "$cli_rpm")"

  # Build a lower-versioned baseline yapa-cli (0.1.0-0) using the extracted rpmx binary
  # so we verify genuine RPM upgrade semantics without recompiling Rust twice.
  local base_tmp base_top old_cli_rpm
  base_tmp="$(mktemp -d)"
  base_top="$base_tmp/rpmbuild"
  mkdir -p "$base_top"/{SPECS,RPMS,BUILD,SRPMS,SOURCES} "$base_tmp/extract"
  rpm2cpio "$cli_rpm" | cpio -idmu -D "$base_tmp/extract" >/dev/null 2>&1

  cat > "$base_top/SPECS/yapa-baseline.spec" <<SPEC
%global debug_package %{nil}
Name:           yapa-cli
Version:        0.1.0
Release:        0
Summary:        Baseline YAPA CLI for upgrade verification
License:        MIT OR Apache-2.0
Provides:       rpmx = 0.1.0-0
Conflicts:      yapa-gui
%description
Ephemeral baseline package for verifying RPM upgrade to ${pkg_ver}.
%install
install -Dm755 $base_tmp/extract/usr/bin/rpmx %{buildroot}%{_bindir}/rpmx
install -Dm644 $base_tmp/extract/usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy \
  %{buildroot}%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy
%files
%{_bindir}/rpmx
%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy
SPEC
  rpmbuild --define "_topdir $base_top" --target "$pkg_arch" -bb "$base_top/SPECS/yapa-baseline.spec" >/dev/null
  old_cli_rpm="$(find "$base_top/RPMS" -name 'yapa-cli-*.rpm' ! -name '*-debuginfo-*' ! -name '*-debugsource-*' | head -n 1)"
  [[ -n "$old_cli_rpm" ]]

  echo "=== [$kind] 0. Verify RPM dependency metadata (rpm -qpR / --provides / --conflicts) ==="
  cli_reqs="$(rpm -qpR "$cli_rpm")"
  gui_reqs="$(rpm -qpR "$gui_rpm")"
  cli_conflicts="$(rpm -qp --conflicts "$cli_rpm")"
  gui_conflicts="$(rpm -qp --conflicts "$gui_rpm")"
  grep -qE '^polkit([[:space:]]|$)' <<< "$cli_reqs"
  grep -qE '^curl([[:space:]]|$)' <<< "$cli_reqs"
  grep -qE '^polkit([[:space:]]|$)' <<< "$gui_reqs"
  grep -qE '^curl([[:space:]]|$)' <<< "$gui_reqs"
  grep -qE '^hicolor-icon-theme([[:space:]]|$)' <<< "$gui_reqs"
  if grep -qE '^rpmx([[:space:]]|$)' <<< "$gui_reqs"; then
    echo "[$kind] ERROR: standalone yapa-gui must not require external rpmx CLI package" >&2
    exit 1
  fi
  grep -qE '^yapa-gui([[:space:]]|$)' <<< "$cli_conflicts"
  grep -qE '^yapa-cli([[:space:]]|$)' <<< "$gui_conflicts"

  echo "=== [$kind] 1. Install baseline yapa-cli 0.1.0 -> upgrade to yapa-cli ${pkg_ver} ==="
  if [[ "$kind" == "fedora" ]]; then
    dnf install -y --setopt=install_weak_deps=False --setopt=timeout=15 --setopt=minrate=50000 \
      "$old_cli_rpm" >/dev/null
    [[ "$(rpm -q yapa-cli)" == *"0.1.0"* ]]
    dnf upgrade -y --setopt=install_weak_deps=False --setopt=timeout=15 --setopt=minrate=50000 \
      "$cli_rpm" >/dev/null
  else
    zypper --non-interactive --no-gpg-checks install --no-recommends "$old_cli_rpm" >/dev/null
    [[ "$(rpm -q yapa-cli)" == *"0.1.0"* ]]
    zypper --non-interactive --no-gpg-checks install --no-recommends --force-resolution "$cli_rpm" >/dev/null
  fi
  [[ "$(rpm -q --queryformat '%{VERSION}' yapa-cli)" == "$pkg_ver" ]]
  [[ "$(/usr/bin/rpmx --version)" == *"$pkg_ver"* ]]
  [[ -f /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy ]]

  echo "=== [$kind] 2. Swap yapa-cli -> standalone yapa-gui ==="
  if [[ "$kind" == "fedora" ]]; then
    dnf swap -y --setopt=install_weak_deps=False yapa-cli "$gui_rpm" >/dev/null
  else
    zypper --non-interactive --no-gpg-checks install --no-recommends --force-resolution "$gui_rpm" >/dev/null
  fi
  if rpm -q yapa-cli >/dev/null 2>/dev/null; then
    echo "[$kind] ERROR: yapa-cli remained installed after swap to yapa-gui" >&2
    exit 1
  fi
  [[ "$(rpm -q --queryformat '%{VERSION}' yapa-gui)" == "$pkg_ver" ]]
  [[ "$(/usr/bin/rpmx --version)" == *"$pkg_ver"* ]]
  [[ "$(/usr/bin/rpmx-gui --version)" == *"$pkg_ver"* ]]
  [[ -f /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy ]]
  [[ -f /usr/share/applications/io.github.aka_0x4C3DD.rpmx.desktop ]]

  echo "=== [$kind] 3. Swap yapa-gui -> yapa-cli ==="
  if [[ "$kind" == "fedora" ]]; then
    dnf swap -y --setopt=install_weak_deps=False yapa-gui "$cli_rpm" >/dev/null
  else
    zypper --non-interactive --no-gpg-checks install --no-recommends --force-resolution "$cli_rpm" >/dev/null
  fi
  if rpm -q yapa-gui >/dev/null 2>/dev/null; then
    echo "[$kind] ERROR: yapa-gui remained installed after swap to yapa-cli" >&2
    exit 1
  fi
  [[ "$(rpm -q --queryformat '%{VERSION}' yapa-cli)" == "$pkg_ver" ]]
  [[ "$(/usr/bin/rpmx --version)" == *"$pkg_ver"* ]]
  [[ ! -e /usr/bin/rpmx-gui ]]

  echo "=== [$kind] 4. Clean uninstall yapa-cli ==="
  if [[ "$kind" == "fedora" ]]; then
    dnf remove -y yapa-cli >/dev/null
  else
    zypper --non-interactive remove yapa-cli >/dev/null
  fi
  if rpm -q yapa-cli >/dev/null 2>/dev/null; then
    echo "[$kind] ERROR: yapa-cli remained installed after uninstall" >&2
    exit 1
  fi
  [[ ! -e /usr/bin/rpmx ]]
  [[ ! -e /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy ]]

  echo "=== [$kind] 5. Fresh install yapa-gui -> clean uninstall yapa-gui ==="
  if [[ "$kind" == "fedora" ]]; then
    dnf install -y --setopt=install_weak_deps=False "$gui_rpm" >/dev/null
  else
    zypper --non-interactive --no-gpg-checks install --no-recommends "$gui_rpm" >/dev/null
  fi
  [[ "$(rpm -q --queryformat '%{VERSION}' yapa-gui)" == "$pkg_ver" ]]
  [[ -x /usr/bin/rpmx ]]
  [[ -x /usr/bin/rpmx-gui ]]
  if [[ "$kind" == "fedora" ]]; then
    dnf remove -y yapa-gui >/dev/null
  else
    zypper --non-interactive remove yapa-gui >/dev/null
  fi
  if rpm -q yapa-gui >/dev/null 2>/dev/null; then
    echo "[$kind] ERROR: yapa-gui remained installed after uninstall" >&2
    exit 1
  fi
  for orphan in \
    /usr/bin/rpmx \
    /usr/bin/rpmx-gui \
    /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy \
    /usr/share/applications/io.github.aka_0x4C3DD.rpmx.desktop \
    /usr/share/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml \
    /usr/share/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg \
    /usr/lib/systemd/user/rpmx-update-check.service \
    /usr/lib/systemd/user/rpmx-update-check.timer; do
    if [[ -e "$orphan" ]]; then
      echo "[$kind] ERROR: orphan file remained after yapa-gui uninstall: $orphan" >&2
      exit 1
    fi
  done

  rm -rf "$base_tmp"
  echo "[$kind] RPM_UPGRADE_SWAP_CASE_OK"
}

if [[ "$IN_CONTAINER" -eq 1 ]]; then
  [[ "$DISTRO" == "fedora" ]] || [[ "$DISTRO" == "opensuse" ]] || { echo "Use --distro fedora|opensuse with --in-container" >&2; exit 2; }
  [[ -n "$RPM_DIR" ]] || { echo "--rpm-dir required with --in-container" >&2; exit 2; }
  verify_installed_rpms_in_guest "$DISTRO" "$RPM_DIR"
  exit 0
fi

WORK_TMP=""
if [[ -z "$RPM_DIR" ]]; then
  WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-rpm-swap.XXXXXX")"
  trap 'rm -rf -- "$WORK_TMP"' EXIT
  sh "$REPO_ROOT/packaging/rpm/build-vendor-tarball.sh" "" "$WORK_TMP/sources"
fi

run_container_distro() {
  local kind="$1"
  local image
  if [[ "$kind" == "fedora" ]]; then
    image="registry.fedoraproject.org/fedora:latest"
  else
    image="registry.opensuse.org/opensuse/tumbleweed:latest"
  fi

  if [[ -n "$RPM_DIR" ]]; then
    podman run --rm --security-opt label=disable \
      -v "$REPO_ROOT/scripts/verification/verify-rpm-upgrade-swap.sh:/mnt/verify.sh:ro" \
      -v "$(readlink -f "$RPM_DIR"):/rpms:ro" \
      "$image" bash -euo pipefail -c "
        if [[ '$kind' == 'fedora' ]]; then
          dnf install -y --setopt=install_weak_deps=False --setopt=timeout=15 --setopt=minrate=50000 rpm-build cpio >/dev/null
        else
          zypper --non-interactive refresh
          zypper --non-interactive dup --no-recommends
          zypper --non-interactive install --no-recommends rpm-build cpio >/dev/null
        fi
        bash /mnt/verify.sh --in-container --distro '$kind' --rpm-dir /rpms
      "
  else
    mkdir -p "$WORK_TMP/rpms-$kind" "$WORK_TMP/srpms-$kind"
    podman run --rm --security-opt label=disable \
      -v "$REPO_ROOT/scripts/verification/verify-rpm-upgrade-swap.sh:/mnt/verify.sh:ro" \
      -v "$WORK_TMP/sources:/sources:ro" \
      -v "$WORK_TMP/rpms-$kind:/out" \
      -v "$WORK_TMP/srpms-$kind:/srpm-out" \
      "$image" bash -euo pipefail -c "
        if [[ '$kind' == 'fedora' ]]; then
          dnf install -y --setopt=install_weak_deps=False --setopt=timeout=15 --setopt=minrate=50000 \
            rpm-build rpmdevtools cargo rust gcc gtk4-devel libadwaita-devel desktop-file-utils systemd-rpm-macros tar gzip xz findutils cpio >/dev/null
        else
          zypper --non-interactive refresh
          zypper --non-interactive dup --no-recommends
          zypper --non-interactive install --no-recommends \
            rpm-build cargo rust gcc gtk4-devel libadwaita-devel desktop-file-utils systemd tar gzip xz findutils cpio >/dev/null
        fi
        TOP=/tmp/rpmbuild
        mkdir -p \"\$TOP/SOURCES\" \"\$TOP/SPECS\" \"\$TOP/RPMS\" \"\$TOP/SRPMS\"
        cp /sources/rpmx-*.tar.gz /sources/rpmx-*-vendor.tar.xz \"\$TOP/SOURCES/\"
        cp /sources/rpmx.spec \"\$TOP/SPECS/rpmx.spec\"
        rpmbuild --define \"_topdir \$TOP\" --define \"dist .$kind\" -bs \"\$TOP/SPECS/rpmx.spec\" >/dev/null
        SRPM_FILE=\$(find \"\$TOP/SRPMS\" -name '*.src.rpm' | head -n 1)
        [[ -n \"\$SRPM_FILE\" ]]
        rpmbuild --define \"_topdir \$TOP/rebuild\" --define \"dist .$kind\" --rebuild \"\$SRPM_FILE\" >/dev/null
        find \"\$TOP/rebuild/RPMS\" -name '*.rpm' ! -name '*-debuginfo-*' ! -name '*-debugsource-*' -exec cp {} /out/ \;
        cp \"\$SRPM_FILE\" /srpm-out/
        bash /mnt/verify.sh --in-container --distro '$kind' --rpm-dir /out
      "
    if [[ -n "$SRPM_DIR" ]]; then
      mkdir -p "$SRPM_DIR"
      cp -f "$WORK_TMP/srpms-$kind"/*.src.rpm "$SRPM_DIR/"
    fi
    if [[ -n "$SAVE_RPM_DIR" ]]; then
      mkdir -p "$SAVE_RPM_DIR"
      cp -f "$WORK_TMP/rpms-$kind"/*.rpm "$SAVE_RPM_DIR/"
    fi
  fi
}

case "$DISTRO" in
  fedora)
    run_container_distro fedora
    ;;
  opensuse)
    run_container_distro opensuse
    ;;
  all)
    run_container_distro fedora
    run_container_distro opensuse
    ;;
  *)
    echo "Unsupported --distro '$DISTRO' (expected fedora, opensuse, or all)" >&2
    exit 2
    ;;
esac

echo "RPM_UPGRADE_SWAP_OK"
