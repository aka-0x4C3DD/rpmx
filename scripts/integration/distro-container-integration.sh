#!/usr/bin/env sh
# Reproducible real Fedora / openSUSE container integration suite.
# Runs workspace tests (+ live Xvfb GTK widgets), --no-default-features tests,
# offline-container-smoke.sh, real dnf5/zypper backend install/remove, desktop
# validation, --headless-smoke, and rpmx-gui --check-updates.
set -eu

KIND="${1:-}"
case "$KIND" in
  fedora|opensuse-tumbleweed|opensuse-leap) ;;
  *)
    echo "Usage: $0 <fedora|opensuse-tumbleweed|opensuse-leap>" >&2
    exit 2
    ;;
esac

if [ "$KIND" = "fedora" ]; then
  dnf install -y --setopt=install_weak_deps=False \
    rust cargo gcc pkgconf-pkg-config gtk4-devel libadwaita-devel \
    rpm-build flatpak ostree xorg-x11-server-Xvfb dbus-daemon dbus-x11 \
    desktop-file-utils tar gzip util-linux
elif [ "$KIND" = "opensuse-tumbleweed" ]; then
  zypper --non-interactive refresh
  zypper --non-interactive dup --no-recommends
  zypper --non-interactive install --no-recommends \
    rust cargo gcc pkgconf gtk4-devel libadwaita-devel \
    dejavu-fonts glycin-loaders rpm-build flatpak ostree xvfb-run \
    desktop-file-utils dbus-1 tar gzip util-linux
else
  zypper --non-interactive refresh
  zypper --non-interactive install --no-recommends \
    rust cargo gcc pkgconf gtk4-devel libadwaita-devel \
    dejavu-fonts gdk-pixbuf-loader-rsvg glycin-loaders rpm-build flatpak ostree \
    xvfb-run desktop-file-utils dbus-1 tar gzip util-linux
fi

SRC_DIR="/tmp/rpmx-src"
rm -rf "$SRC_DIR" /tmp/rpmx-target /tmp/rpmx-cargo
mkdir -p "$SRC_DIR"
WORK_DIR="${RPMX_WORK_DIR:-/work}"
if [ -d "$WORK_DIR/crates" ]; then
  tar -C "$WORK_DIR" --exclude=target --exclude=.git -cf - . | tar -C "$SRC_DIR" -xf -
else
  tar --exclude=target --exclude=.git -cf - . | tar -C "$SRC_DIR" -xf -
fi

CARGO_OFFLINE=""
if [ -d /host-cargo/registry ]; then
  mkdir -p /tmp/rpmx-cargo
  cp -a /host-cargo/registry /tmp/rpmx-cargo/
  [ -d /host-cargo/git ] && cp -a /host-cargo/git /tmp/rpmx-cargo/ || true
  export CARGO_HOME=/tmp/rpmx-cargo
  CARGO_OFFLINE="--offline"
fi

export CARGO_TARGET_DIR=/tmp/rpmx-target
cd "$SRC_DIR"

# Keep GTK and package fixtures unprivileged even in a rootful container.
TEST_HOME="$(mktemp -d)"
export CARGO_HOME=/tmp/rpmx-cargo
mkdir -p "$CARGO_HOME" "$CARGO_TARGET_DIR"
chown -R 65534:65534 "$TEST_HOME" "$SRC_DIR" "$CARGO_HOME" "$CARGO_TARGET_DIR"
as_test_user() {
  setpriv --reuid=65534 --regid=65534 --clear-groups \
    env -u XDG_CONFIG_HOME -u XDG_DATA_HOME -u XDG_STATE_HOME -u RPMX_LOG_DIR \
    HOME="$TEST_HOME" "$@"
}

echo "=== 1. Workspace & Xvfb GTK widget tests ($KIND) ==="
as_test_user dbus-run-session -- sh -c "RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GSK_RENDERER=cairo xvfb-run -a -s '-screen 0 1440x900x24' cargo test --workspace --all-features $CARGO_OFFLINE"
as_test_user cargo test -p rpmx-core --no-default-features $CARGO_OFFLINE
as_test_user cargo build --workspace --all-features $CARGO_OFFLINE

echo "=== 2. Offline smoke suite ($KIND) ==="
as_test_user sh scripts/integration/offline-container-smoke.sh /tmp/rpmx-target/debug/rpmx

echo "=== 3. Real non-mock backend + GUI integration ($KIND) ==="
export PATH="/tmp/rpmx-target/debug:$PATH"
SANDBOX_HOME="$(mktemp -d /tmp/rpmx-live.XXXXXX)"
trap 'rm -rf "$SANDBOX_HOME" "$TEST_HOME" "$SRC_DIR" /tmp/rpmx-target /tmp/rpmx-cargo' EXIT
export HOME="$SANDBOX_HOME/home"
export XDG_CONFIG_HOME="$SANDBOX_HOME/cfg"
export XDG_DATA_HOME="$SANDBOX_HOME/data"
export XDG_STATE_HOME="$SANDBOX_HOME/state"
export RPMX_LOG_DIR="$SANDBOX_HOME/logs"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$RPMX_LOG_DIR"

rpmx --output json detect > "$SANDBOX_HOME/detect.ndjson"
if [ "$KIND" = "fedora" ]; then
  grep -q '"id":"fedora"' "$SANDBOX_HOME/detect.ndjson"
  grep -q '"package_manager":"dnf5"' "$SANDBOX_HOME/detect.ndjson"
elif [ "$KIND" = "opensuse-tumbleweed" ]; then
  grep -q '"id":"opensuse-tumbleweed"' "$SANDBOX_HOME/detect.ndjson"
  grep -q '"package_manager":"zypper"' "$SANDBOX_HOME/detect.ndjson"
else
  grep -q '"id":"opensuse-leap"' "$SANDBOX_HOME/detect.ndjson"
  grep -q '"package_manager":"zypper"' "$SANDBOX_HOME/detect.ndjson"
fi

rpmx --output json sources list > "$SANDBOX_HOME/sources.ndjson"
grep -q '"source":"native"' "$SANDBOX_HOME/sources.ndjson"

RPMTOP="$SANDBOX_HOME/rpmbuild"
mkdir -p "$RPMTOP/SPECS" "$RPMTOP/RPMS" "$RPMTOP/BUILD" "$RPMTOP/SRPMS" "$RPMTOP/SOURCES"
cat <<'EOF' > "$RPMTOP/SPECS/rpmx-dummy.spec"
Name: rpmx-dummy
Version: 1.0
Release: 1
Summary: Real RPM integration test package
License: MIT
BuildArch: noarch
%description
Dummy package for live rpmx backend testing.
%install
mkdir -p %{buildroot}/usr/share/rpmx-dummy
echo "installed-by-rpmx" > %{buildroot}/usr/share/rpmx-dummy/marker
%files
/usr/share/rpmx-dummy/marker
EOF
rpmbuild --define "_topdir $RPMTOP" -bb "$RPMTOP/SPECS/rpmx-dummy.spec" >/dev/null
DUMMY_RPM="$(find "$RPMTOP/RPMS" -name '*.rpm' | head -n 1)"

if [ "$KIND" = "fedora" ]; then
  rpmx --output json search --from native bash | head -n 5
  rpmx --output json info --from native bash | grep -q '"kind":"package-info"'
  set +e
  rpmx --output json install --from native "$DUMMY_RPM" >/dev/null
  DRY_RC=$?
  set -e
  [ "$DRY_RC" -eq 10 ]
  rpmx --output json --yes install --from native "$DUMMY_RPM" | grep -q '"ok":true'
  rpm -q rpmx-dummy
  [ "$(cat /usr/share/rpmx-dummy/marker)" = "installed-by-rpmx" ]
  rpmx --output json list --installed | grep -q "rpmx-dummy"
  rpmx --output json --yes remove --from native rpmx-dummy | grep -q '"ok":true'
  if rpm -q rpmx-dummy >/dev/null 2>&1; then
    echo "rpmx-dummy is still installed after removal" >&2
    exit 1
  fi
else
  rpmx --output json search --from native tree | head -n 5
  rpmx --output json info --from native tree | grep -q '"kind":"package-info"'
  set +e
  rpmx --output json --yes install --from native "$DUMMY_RPM" >/dev/null
  UNSIGNED_RC=$?
  set -e
  [ "$UNSIGNED_RC" -eq 13 ]

  set +e
  rpmx --output json install --from native tree >/dev/null
  DRY_RC=$?
  set -e
  [ "$DRY_RC" -eq 10 ]
  rpmx --output json --yes install --from native tree | grep -q '"ok":true'
  rpm -q tree
  rpmx --output json list --installed | grep -q '"name":"tree"'
  rpmx --output json --yes remove --from native tree | grep -q '"ok":true'
  if rpm -q tree >/dev/null 2>&1; then
    echo "tree is still installed after removal" >&2
    exit 1
  fi
fi

desktop-file-validate packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop
as_test_user dbus-run-session -- sh -c "GSK_RENDERER=cairo xvfb-run -a -s '-screen 0 1440x900x24' /tmp/rpmx-target/debug/rpmx-gui --headless-smoke"
as_test_user /tmp/rpmx-target/debug/rpmx-gui --check-updates
echo "DISTRO_INTEGRATION_OK:$KIND"
