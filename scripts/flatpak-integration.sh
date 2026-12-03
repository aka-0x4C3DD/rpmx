#!/usr/bin/env sh
# Reproducible local/CI Flatpak sandbox integration test.
# Stages prebuilt binaries from STAGE_DIR (default /tmp/rpmx-fp-stage), builds an
# unsigned local OSTree repo, installs io.github.aka_0x4C3DD.rpmx under an isolated
# FLATPAK_USER_DIR, and exercises startup, /.flatpak-info, flatpak-spawn --host,
# --check-updates, --headless-smoke, and optionally FlatpakHost systemd timers.
set -eu

STAGE="${1:-/tmp/rpmx-fp-stage}"
[ -x "$STAGE/rpmx-gui" ] || { echo "Missing executable $STAGE/rpmx-gui" >&2; exit 2; }
[ -x "$STAGE/rpmx" ] || { echo "Missing executable $STAGE/rpmx" >&2; exit 2; }

FP_USER="$(mktemp -d /tmp/rpmx-fp-user.XXXXXX)"
APP_DIR="$STAGE/app"
REPO_DIR="$STAGE/repo"
cleanup() {
  rm -rf "$FP_USER" "$APP_DIR" "$REPO_DIR"
}
trap cleanup EXIT

rm -rf "$APP_DIR" "$REPO_DIR"
mkdir -p "$APP_DIR/files/bin" \
  "$APP_DIR/files/share/applications" \
  "$APP_DIR/files/share/metainfo" \
  "$APP_DIR/files/share/icons/hicolor/scalable/apps" \
  "$REPO_DIR"

cp "$STAGE/rpmx-gui" "$APP_DIR/files/bin/rpmx-gui"
chmod 755 "$APP_DIR/files/bin/rpmx-gui"
cat <<EOF > "$APP_DIR/files/bin/rpmx-via-host"
#!/bin/sh
exec flatpak-spawn --host "$STAGE/rpmx" "\$@"
EOF
chmod 755 "$APP_DIR/files/bin/rpmx-via-host"

if [ -x "$STAGE/rpmx-fp-systemd-test" ]; then
  cp "$STAGE/rpmx-fp-systemd-test" "$APP_DIR/files/bin/rpmx-fp-systemd-test"
  chmod 755 "$APP_DIR/files/bin/rpmx-fp-systemd-test"
fi

cp dist/applications/io.github.aka_0x4C3DD.rpmx.desktop \
  "$APP_DIR/files/share/applications/io.github.aka_0x4C3DD.rpmx.desktop"
cp dist/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml \
  "$APP_DIR/files/share/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml"
cp assets/icon.svg \
  "$APP_DIR/files/share/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg"

RUNTIME_VER="${RPMX_FLATPAK_RUNTIME:-49}"
SDK_VER="${RPMX_FLATPAK_SDK:-25.08}"
cat <<EOF > "$APP_DIR/metadata"
[Application]
name=io.github.aka_0x4C3DD.rpmx
runtime=org.gnome.Platform/x86_64/$RUNTIME_VER
sdk=org.freedesktop.Sdk/x86_64/$SDK_VER
command=rpmx-gui
EOF

ostree --repo="$REPO_DIR" init --mode=archive-z2
flatpak build-finish "$APP_DIR" \
  --socket=wayland \
  --socket=fallback-x11 \
  --share=ipc \
  --share=network \
  --talk-name=org.freedesktop.Flatpak \
  --command=rpmx-gui >/dev/null
flatpak build-export "$REPO_DIR" "$APP_DIR" >/dev/null

export FLATPAK_USER_DIR="$FP_USER"
flatpak --user remote-add --no-gpg-verify rpmx-local "file://$REPO_DIR"
flatpak --user install -y rpmx-local io.github.aka_0x4C3DD.rpmx

flatpak run io.github.aka_0x4C3DD.rpmx --version
flatpak run io.github.aka_0x4C3DD.rpmx --help >/dev/null

flatpak run --command=sh io.github.aka_0x4C3DD.rpmx -c "
  test -f /.flatpak-info
  flatpak-spawn --host uname -s
  flatpak-spawn --host \"$STAGE/rpmx\" --output json --version || true
"

set +e
flatpak run io.github.aka_0x4C3DD.rpmx --check-updates >/dev/null 2>&1
MISSING_RC=$?
set -e
[ "$MISSING_RC" -ne 0 ]

flatpak run --env=RPMX_CLI_BIN=/app/bin/rpmx-via-host \
  io.github.aka_0x4C3DD.rpmx --check-updates || [ "$?" -eq 11 ]

if [ -n "${WAYLAND_DISPLAY:-}" ] || [ -n "${DISPLAY:-}" ]; then
  GSK_RENDERER=cairo flatpak run io.github.aka_0x4C3DD.rpmx --headless-smoke
fi

if [ "${RPMX_REAL_FLATPAK_SYSTEMD_TEST:-}" = "1" ] && [ -x "$STAGE/rpmx-fp-systemd-test" ]; then
  flatpak run --env=RPMX_REAL_FLATPAK_SYSTEMD_TEST=1 \
    --command=rpmx-fp-systemd-test io.github.aka_0x4C3DD.rpmx \
    real_systemd_user_timer_and_dbus_integration --nocapture
fi

echo "FLATPAK_INTEGRATION_OK"
