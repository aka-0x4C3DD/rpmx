#!/usr/bin/env sh
# Reproducible local/CI Flatpak sandbox integration test.
# Supports two modes:
#   1) Stage mode:  sh scripts/integration/flatpak-integration.sh [STAGE_DIR]
#   2) Bundle mode: sh scripts/integration/flatpak-integration.sh --bundle <BUNDLE.flatpak> [HOST_RPMX_BIN]
# Automatically wraps execution in an isolated 0700 XDG_RUNTIME_DIR + dbus-run-session
# when XDG_RUNTIME_DIR/doc is not an active fuse.portal mount in this mount namespace.
set -eu

APP_ID="io.github.aka_0x4C3DD.rpmx"

abs_file() {
  dir="$(cd "$(dirname "$1")" && pwd)"
  printf '%s/%s\n' "$dir" "$(basename "$1")"
}

has_fuse_doc_portal() {
  [ -n "${XDG_RUNTIME_DIR:-}" ] || return 1
  [ -r /proc/self/mountinfo ] || return 1
  awk -v mp="${XDG_RUNTIME_DIR%/}/doc" '
    $5 == mp {
      for (i = 6; i <= NF; i++) {
        if ($i == "-" && $(i + 1) == "fuse.portal") {
          found = 1
        }
      }
    }
    END { exit(found ? 0 : 1) }
  ' /proc/self/mountinfo
}

has_live_dbus_session() {
  [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || return 1
  case "$DBUS_SESSION_BUS_ADDRESS" in
    unix:path=*)
      bus_sock="${DBUS_SESSION_BUS_ADDRESS#unix:path=}"
      bus_sock="${bus_sock%%,*}"
      [ -S "$bus_sock" ]
      ;;
    *)
      return 0
      ;;
  esac
}

has_xdg_document_portal_bin() {
  command -v xdg-document-portal >/dev/null 2>&1 \
    || [ -x /usr/libexec/xdg-document-portal ] \
    || [ -x /usr/lib/xdg-document-portal ]
}

MODE="stage"
STAGE=""
BUNDLE=""
HOST_RPMX=""

if [ "${1:-}" = "--bundle" ]; then
  MODE="bundle"
  [ -n "${2:-}" ] || { echo "Usage: $0 --bundle <bundle.flatpak> [host-rpmx-bin]" >&2; exit 2; }
  [ -f "$2" ] || { echo "Missing Flatpak bundle $2" >&2; exit 2; }
  BUNDLE="$(abs_file "$2")"
  if [ -n "${3:-}" ]; then
    [ -x "$3" ] || { echo "Missing executable $3" >&2; exit 2; }
    HOST_RPMX="$(abs_file "$3")"
  elif command -v rpmx >/dev/null 2>&1; then
    HOST_RPMX="$(command -v rpmx)"
  fi
else
  STAGE_RAW="${1:-/tmp/rpmx-fp-stage}"
  [ -x "$STAGE_RAW/rpmx-gui" ] || { echo "Missing executable $STAGE_RAW/rpmx-gui" >&2; exit 2; }
  [ -x "$STAGE_RAW/rpmx" ] || { echo "Missing executable $STAGE_RAW/rpmx" >&2; exit 2; }
  STAGE="$(cd "$STAGE_RAW" && pwd)"
  HOST_RPMX="$STAGE/rpmx"
fi

if [ "${RPMX_REAL_FLATPAK_SYSTEMD_TEST:-}" != "1" ] && [ "${RPMX_FLATPAK_ISOLATED_SESSION:-}" != "1" ]; then
  NEED_ISOLATED_SESSION=0
  if ! has_live_dbus_session || ! has_fuse_doc_portal; then
    NEED_ISOLATED_SESSION=1
  elif [ "$MODE" = "bundle" ] && [ -n "$HOST_RPMX" ]; then
    NEED_ISOLATED_SESSION=1
  fi

  if [ "$NEED_ISOLATED_SESSION" -eq 1 ] && command -v dbus-run-session >/dev/null 2>&1; then
    XDG_TMP="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-fp-xdg.XXXXXX")"
    chmod 700 "$XDG_TMP"
    mkdir -p "$XDG_TMP/host-bin"
    trap '
      fusermount3 -u "$XDG_TMP/doc" >/dev/null 2>&1 || fusermount -u "$XDG_TMP/doc" >/dev/null 2>&1 || true
      rm -rf "$XDG_TMP"
    ' EXIT INT TERM

    OLD_XDG="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
    WL_NAME="${WAYLAND_DISPLAY:-wayland-0}"
    case "$WL_NAME" in
      /*)
        if [ -S "$WL_NAME" ]; then
          ln -s "$WL_NAME" "$XDG_TMP/$(basename "$WL_NAME")"
        fi
        ;;
      *)
        if [ -S "$OLD_XDG/$WL_NAME" ]; then
          ln -s "$OLD_XDG/$WL_NAME" "$XDG_TMP/$WL_NAME"
        fi
        ;;
    esac
    if [ -z "${XAUTHORITY:-}" ] && [ -f "$OLD_XDG/Xauthority" ]; then
      XAUTHORITY="$OLD_XDG/Xauthority"
      export XAUTHORITY
    fi

    CLEAN_PATH="$XDG_TMP/host-bin"
    OLD_IFS="$IFS"
    IFS=:
    for pdir in $PATH; do
      [ -n "$pdir" ] || continue
      if [ -x "$pdir/rpmx" ] && [ ! -x "$pdir/sh" ] && [ ! -x "$pdir/flatpak" ]; then
        continue
      fi
      CLEAN_PATH="$CLEAN_PATH:$pdir"
    done
    IFS="$OLD_IFS"

    ISO_RC=0
    env -u DBUS_SESSION_BUS_ADDRESS \
      RPMX_FLATPAK_ISOLATED_SESSION=1 \
      XDG_RUNTIME_DIR="$XDG_TMP" \
      GTK_A11Y="${GTK_A11Y:-none}" \
      PATH="$CLEAN_PATH" \
      dbus-run-session -- sh "$0" "$@" || ISO_RC=$?
    exit "$ISO_RC"
  fi
fi

SCRIPT_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FP_MANIFEST="$SCRIPT_ROOT/packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml"
MANIFEST_RT_VER="$(sed -n "s/^runtime-version:[[:space:]]*['\"]\{0,1\}\([0-9][0-9.]*\)['\"]\{0,1\}[[:space:]]*$/\1/p" "$FP_MANIFEST" | head -n 1)"
MANIFEST_SDK_ID="$(sed -n "s/^sdk:[[:space:]]*['\"]\{0,1\}\([A-Za-z0-9._-]*\)['\"]\{0,1\}[[:space:]]*$/\1/p" "$FP_MANIFEST" | head -n 1)"
RUNTIME_VER="${RPMX_FLATPAK_RUNTIME:-${MANIFEST_RT_VER:-51}}"
SDK_ID="${RPMX_FLATPAK_SDK_ID:-${MANIFEST_SDK_ID:-org.gnome.Sdk}}"
SDK_VER="${RPMX_FLATPAK_SDK:-$RUNTIME_VER}"
ARCH="$(uname -m)"

FP_USER=""
if [ -z "${FLATPAK_USER_DIR:-}" ] && flatpak --system info "org.gnome.Platform/$ARCH/$RUNTIME_VER" >/dev/null 2>&1; then
  FP_USER="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-fp-user.XXXXXX")"
  export FLATPAK_USER_DIR="$FP_USER"
fi

BUILD_DIR=""
REMOTE_NAME=""
INSTALLED_APP=0

cleanup() {
  if [ "$INSTALLED_APP" -eq 1 ]; then
    flatpak --user uninstall -y "$APP_ID" >/dev/null 2>&1 || true
  fi
  if [ -n "$REMOTE_NAME" ]; then
    flatpak --user remote-delete --force "$REMOTE_NAME" >/dev/null 2>&1 || true
  fi
  if [ -n "$FP_USER" ]; then
    rm -rf "$FP_USER"
  fi
  if [ -n "$BUILD_DIR" ]; then
    rm -rf "$BUILD_DIR"
  fi
}
trap cleanup EXIT INT TERM

# When only the user runtime is available, the installation may be shared.
installed_apps="$(flatpak --user list --app --columns=application)"
if printf '%s\n' "$installed_apps" | grep -Fxq "$APP_ID"; then
  echo "Refusing to replace an existing user installation of $APP_ID." >&2
  exit 1
fi

if [ "$MODE" = "bundle" ]; then
  flatpak --user install -y --bundle "$BUNDLE"
  INSTALLED_APP=1
else
  BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-fp-build.XXXXXX")"
  APP_DIR="$BUILD_DIR/app"
  REPO_DIR="$BUILD_DIR/repo"
  mkdir -p "$APP_DIR/files/bin" \
    "$APP_DIR/files/share/applications" \
    "$APP_DIR/files/share/metainfo" \
    "$APP_DIR/files/share/icons/hicolor/scalable/apps" \
    "$REPO_DIR"

  cp "$STAGE/rpmx-gui" "$APP_DIR/files/bin/rpmx-gui"
  chmod 755 "$APP_DIR/files/bin/rpmx-gui"
  cat <<'EOF' > "$APP_DIR/files/bin/rpmx-via-host"
#!/bin/sh
exec flatpak-spawn --host "${RPMX_TEST_HOST_BIN:?}" "$@"
EOF
  chmod 755 "$APP_DIR/files/bin/rpmx-via-host"

  if [ -x "$STAGE/rpmx-fp-systemd-test" ]; then
    cp "$STAGE/rpmx-fp-systemd-test" "$APP_DIR/files/bin/rpmx-fp-systemd-test"
    chmod 755 "$APP_DIR/files/bin/rpmx-fp-systemd-test"
  fi

  cp packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop \
    "$APP_DIR/files/share/applications/io.github.aka_0x4C3DD.rpmx.desktop"
  cp packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml \
    "$APP_DIR/files/share/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml"
  cp assets/app/icon.svg \
    "$APP_DIR/files/share/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg"

  cat <<EOF > "$APP_DIR/metadata"
[Application]
name=$APP_ID
runtime=org.gnome.Platform/x86_64/$RUNTIME_VER
sdk=$SDK_ID/x86_64/$SDK_VER
command=rpmx-gui
EOF

  ostree --repo="$REPO_DIR" init --mode=archive-z2
  flatpak build-finish "$APP_DIR" \
    --socket=wayland \
    --socket=fallback-x11 \
    --device=dri \
    --share=ipc \
    --share=network \
    --talk-name=org.freedesktop.Flatpak \
    --command=rpmx-gui >/dev/null
  flatpak build-export "$REPO_DIR" "$APP_DIR" >/dev/null

  flatpak --user remote-add --no-gpg-verify "rpmx-local-$$" "file://$REPO_DIR"
  REMOTE_NAME="rpmx-local-$$"
  flatpak --user install -y "$REMOTE_NAME" "$APP_ID"
  INSTALLED_APP=1
fi

flatpak run "$APP_ID" --version
flatpak run "$APP_ID" --help >/dev/null

HOST_UID="$(id -u)"
EXPECT_DOC_PORTAL=0
if [ -n "${CI:-}" ] || [ "${RPMX_REAL_FLATPAK_SYSTEMD_TEST:-}" = 1 ] || has_fuse_doc_portal || { has_xdg_document_portal_bin && [ -c /dev/fuse ]; }; then
  EXPECT_DOC_PORTAL=1
else
  echo "Document portal mount unverified (portal or /dev/fuse unavailable). Continuing with the Flatpak sandbox and host bridge checks." >&2
fi

flatpak run --command=sh "$APP_ID" -s -- "$EXPECT_DOC_PORTAL" "$HOST_UID" "$HOST_RPMX" <<'CHECK_SANDBOX'
  set -eu
  test -f /.flatpak-info
  grep -q "^name=io\.github\.aka_0x4C3DD\.rpmx$" /.flatpak-info
  if [ "$1" = "1" ]; then
    test -d "/run/user/$2/doc"
  fi
  flatpak-spawn --host uname -s
  if [ -n "$3" ]; then
    flatpak-spawn --host "$3" --output json --version
  fi
CHECK_SANDBOX

if [ "$EXPECT_DOC_PORTAL" -eq 1 ]; then
  has_fuse_doc_portal
  PORTAL_DOC_SRC="$(mktemp "${TMPDIR:-/tmp}/rpmx-portal-doc.XXXXXX")"
  printf 'host-initial-line\n' > "$PORTAL_DOC_SRC"
  DOC_PORTAL_PATH=""
  if command -v flatpak >/dev/null 2>&1; then
    DOC_PORTAL_PATH="$(flatpak document-export -r -w -a "$APP_ID" "$PORTAL_DOC_SRC" 2>/dev/null || true)"
  fi
  if [ -n "$DOC_PORTAL_PATH" ]; then
    flatpak run --command=sh "$APP_ID" -s -- "$DOC_PORTAL_PATH" "$HOST_UID" <<'DOC_CHECK'
      set -eu
      TARGET="$1"
      if [ ! -e "$TARGET" ]; then
        DOC_REL="${TARGET##*/doc/}"
        TARGET="/run/user/$2/doc/$DOC_REL"
      fi
      test -r "$TARGET"
      grep -q "^host-initial-line$" "$TARGET"
      printf 'sandbox-appended-line\n' >> "$TARGET"
DOC_CHECK
    grep -q "^sandbox-appended-line$" "$PORTAL_DOC_SRC"
    echo "Flatpak FUSE document portal read/write round-trip verified ($DOC_PORTAL_PATH)"
  else
    rm -f -- "$PORTAL_DOC_SRC"
    echo "flatpak document-export returned empty path while EXPECT_DOC_PORTAL=1" >&2
    exit 1
  fi
  rm -f -- "$PORTAL_DOC_SRC"
fi

MISSING_RC=0
if command -v rpmx >/dev/null 2>&1; then
  flatpak run --env=RPMX_CLI_BIN=/app/bin/missing-rpmx "$APP_ID" --check-updates >/dev/null 2>&1 || MISSING_RC=$?
else
  flatpak run "$APP_ID" --check-updates >/dev/null 2>&1 || MISSING_RC=$?
fi
[ "$MISSING_RC" -ne 0 ]

if [ -n "$HOST_RPMX" ] && [ -d "${XDG_RUNTIME_DIR:-}/host-bin" ]; then
  ln -sf "$HOST_RPMX" "$XDG_RUNTIME_DIR/host-bin/rpmx"
fi

if [ "$MODE" = "stage" ] || [ -n "$HOST_RPMX" ]; then
  UPDATE_RC=0
  flatpak run --env=RPMX_CLI_BIN=/app/bin/rpmx-via-host --env=RPMX_TEST_HOST_BIN="$HOST_RPMX" \
    "$APP_ID" --check-updates || UPDATE_RC=$?
  [ "$UPDATE_RC" -eq 0 ] || [ "$UPDATE_RC" -eq 11 ]

  if [ -n "$HOST_RPMX" ] && [ -x "${XDG_RUNTIME_DIR:-}/host-bin/rpmx" ]; then
    HOST_BRIDGE_RC=0
    flatpak run "$APP_ID" --check-updates || HOST_BRIDGE_RC=$?
    [ "$HOST_BRIDGE_RC" -eq 0 ] || [ "$HOST_BRIDGE_RC" -eq 11 ]
  fi

  ISSUE_JSON="$(flatpak run --command=sh "$APP_ID" -s -- "$HOST_RPMX" <<'DIAG_CHECK'
    set -eu
    flatpak-spawn --host "$1" --output json diagnostics --template bug
DIAG_CHECK
  )"
  printf '%s\n' "$ISSUE_JSON" | grep -q 'https://github.com/aka-0x4C3DD/rpmx/issues/new?'
  ISSUE_JSON="$ISSUE_JSON" CHECK_USER="${USER:-}" CHECK_HOME="${HOME:-}" python3 - <<'PY'
import json
import os
import re
import sys
import urllib.parse

raw = os.environ.get("ISSUE_JSON", "")
decoded = urllib.parse.unquote(raw)
user = os.environ.get("CHECK_USER", "")
home = os.environ.get("CHECK_HOME", "")

entry = None
for line in raw.splitlines():
    if not line.strip():
        continue
    parsed = json.loads(line)
    if (
        isinstance(parsed, dict)
        and parsed.get("type") == "item"
        and parsed.get("kind") == "diagnostics"
    ):
        entry = parsed
        break

if entry is None:
    sys.stderr.write(
        "Missing diagnostics item entry in Flatpak diagnostics NDJSON output\n"
    )
    sys.exit(1)

data = entry.get("data", {})
report = data.get("report", {})
issue_url = data.get("issue_url", "")
qs = urllib.parse.parse_qs(urllib.parse.urlsplit(issue_url).query)

diag_lines = []
for chunk in qs.get("diagnostics", []):
    lines = chunk.splitlines()
    idx = 0
    while idx < len(lines) and lines[idx].startswith(("backend=", "sources=")):
        idx += 1
    diag_lines.extend(lines[idx:])
stripped_diagnostics = "\n".join(diag_lines)

if len(user) >= 2 and user != "root":
    user_re = re.compile(r"(?<![A-Za-z0-9])" + re.escape(user) + r"(?![A-Za-z0-9])")
    surfaces = (
        ("report.distro", report.get("distro", "")),
        ("report.log_dir", report.get("log_dir", "")),
        ("report.redacted_config", report.get("redacted_config", "")),
        ("report.recent_logs", "\n".join(report.get("recent_logs", []))),
        ("issue_url.distro", "\n".join(qs.get("distro", []))),
        ("issue_url.diagnostics", stripped_diagnostics),
    )
    for surface, text in surfaces:
        if user_re.search(text):
            sys.stderr.write(
                f"Unredacted USER leaked ({surface}) in Flatpak diagnostics\n"
            )
            sys.exit(1)

if home and not home.startswith("/tmp/"):
    trimmed_home = home.rstrip("/")
    if len(trimmed_home) > 1:
        home_re = re.compile(re.escape(trimmed_home) + r"(?![A-Za-z0-9._-])")
        for label, text in (("raw", raw), ("unquoted", decoded)):
            if home_re.search(text):
                sys.stderr.write(
                    f"Unredacted HOME leaked ({label}) in Flatpak diagnostics issue URL\n"
                )
                sys.exit(1)
PY
fi

if [ -n "${WAYLAND_DISPLAY:-}" ] || [ -n "${DISPLAY:-}" ]; then
  GSK_RENDERER=cairo flatpak run "$APP_ID" --headless-smoke
fi

if [ "${RPMX_REAL_FLATPAK_SYSTEMD_TEST:-}" = "1" ] && [ -n "$STAGE" ] && [ -x "$STAGE/rpmx-fp-systemd-test" ]; then
  flatpak run --env=RPMX_REAL_FLATPAK_SYSTEMD_TEST=1 \
    --command=rpmx-fp-systemd-test "$APP_ID" \
    real_systemd_user_timer_and_dbus_integration --nocapture
fi

if [ "$MODE" = "bundle" ]; then
  flatpak --user install -y --reinstall --bundle "$BUNDLE"
  flatpak run "$APP_ID" --version
fi

flatpak --user uninstall -y "$APP_ID"
INSTALLED_APP=0
remaining_apps="$(flatpak --user list --app --columns=application)"
if printf '%s\n' "$remaining_apps" | grep -Fxq "$APP_ID"; then
  echo "Flatpak uninstall verification failed: $APP_ID still present" >&2
  exit 1
fi

echo "FLATPAK_INTEGRATION_OK"
