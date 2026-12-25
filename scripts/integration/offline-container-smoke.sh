#!/usr/bin/env sh
# Offline, non-mock CLI smoke suite for Fedora and openSUSE containers.
# Exercises real `rpmx` binaries against the live container OS without MOCK_BACKEND.
set -eu

BIN="${1:-rpmx}"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-smoke.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

export HOME="$TMP_ROOT/home"
export XDG_CONFIG_HOME="$TMP_ROOT/xdg-config"
export XDG_DATA_HOME="$TMP_ROOT/xdg-data"
export XDG_STATE_HOME="$TMP_ROOT/xdg-state"
export RPMX_USER_PREFIX="$TMP_ROOT/user-local"
unset MOCK_BACKEND RPMX_OS_RELEASE RPMX_CONFIG RPMX_LOG_DIR || true
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$RPMX_USER_PREFIX"
"$BIN" --output json config set behavior.offline true >/dev/null

echo "==> 1. Real distro detect"
"$BIN" --output json detect > "$TMP_ROOT/detect.ndjson"
grep -q '"type":"done"' "$TMP_ROOT/detect.ndjson"
grep -q '"ok":true' "$TMP_ROOT/detect.ndjson"

echo "==> 2. Tarball + embedded rusqlite user lifecycle"
STAGE="$TMP_ROOT/stage"
mkdir -p "$STAGE/bin"
cat <<'EOF' > "$STAGE/bin/rpmx-smoke-bin"
#!/bin/sh
echo "smoke-ok"
EOF
chmod 755 "$STAGE/bin/rpmx-smoke-bin"
ARCHIVE="$TMP_ROOT/rpmx-smoke-1.0.tar.gz"
tar -czf "$ARCHIVE" -C "$STAGE" bin
SHA256="$(sha256sum "$ARCHIVE" | cut -d' ' -f1)"

"$BIN" --output json --yes --user install --from tarball --sha256 "$SHA256" "$ARCHIVE" > "$TMP_ROOT/install.ndjson"
grep -q '"ok":true' "$TMP_ROOT/install.ndjson"
[ "$("$RPMX_USER_PREFIX/bin/rpmx-smoke-bin")" = "smoke-ok" ]

"$BIN" --output json list --installed > "$TMP_ROOT/list.ndjson"
grep -q 'rpmx-smoke-1.0' "$TMP_ROOT/list.ndjson"

"$BIN" --output json history > "$TMP_ROOT/history.ndjson"
grep -q 'install rpmx-smoke-1.0' "$TMP_ROOT/history.ndjson"

"$BIN" --output json --yes --user remove --from tarball rpmx-smoke-1.0 > "$TMP_ROOT/remove.ndjson"
grep -q '"ok":true' "$TMP_ROOT/remove.ndjson"
[ ! -e "$RPMX_USER_PREFIX/bin/rpmx-smoke-bin" ]

echo "==> 3. Redacted diagnostics export"
"$BIN" --output json diagnostics --export "$TMP_ROOT/diag.md" > "$TMP_ROOT/diag.ndjson"
grep -q '"kind":"diagnostics"' "$TMP_ROOT/diag.ndjson"
grep -q '## Redacted Config' "$TMP_ROOT/diag.md"

echo "==> 4. Local RPM / native offline query"
if command -v rpm >/dev/null 2>&1; then
    "$BIN" --output json search --provides --from native /usr/bin/sh > "$TMP_ROOT/provides.ndjson"
    grep -q '"ok":true' "$TMP_ROOT/provides.ndjson"
    grep -q '"type":"item"' "$TMP_ROOT/provides.ndjson"
fi

if command -v rpmbuild >/dev/null 2>&1; then
    RPMTOP="$TMP_ROOT/rpmbuild"
    mkdir -p "$RPMTOP/SPECS" "$RPMTOP/RPMS" "$RPMTOP/BUILD" "$RPMTOP/SRPMS" "$RPMTOP/SOURCES"
    cat <<'EOF' > "$RPMTOP/SPECS/rpmx-dummy.spec"
Name: rpmx-dummy
Version: 1.0
Release: 1
Summary: Offline smoke dummy package
License: MIT
BuildArch: noarch

%description
Dummy package used for offline rpmx dry-run validation.

%install
mkdir -p %{buildroot}/usr/share/rpmx-dummy
touch %{buildroot}/usr/share/rpmx-dummy/marker

%files
/usr/share/rpmx-dummy/marker
EOF
    rpmbuild --define "_topdir $RPMTOP" -bb "$RPMTOP/SPECS/rpmx-dummy.spec" >/dev/null 2>&1
    DUMMY_RPM="$(find "$RPMTOP/RPMS" -name '*.rpm' | head -n 1)"
    if [ -n "$DUMMY_RPM" ]; then
        "$BIN" --output json --dry-run install --from native "$DUMMY_RPM" > "$TMP_ROOT/rpm-dry.ndjson"
        grep -q '"ok":true' "$TMP_ROOT/rpm-dry.ndjson"
    fi
fi

if command -v flatpak >/dev/null 2>&1 && command -v ostree >/dev/null 2>&1; then
    OSTREE_REPO="$TMP_ROOT/flatpak-repo"
    APP_BUILD="$TMP_ROOT/flatpak-app"
    ostree --repo="$OSTREE_REPO" init --mode=archive-z2
    mkdir -p "$APP_BUILD/files/bin"
    printf '#!/bin/sh\necho ok\n' > "$APP_BUILD/files/bin/smoke"
    chmod 755 "$APP_BUILD/files/bin/smoke"
    cat <<'EOF' > "$APP_BUILD/metadata"
[Application]
name=io.example.Smoke
runtime=org.freedesktop.Platform/x86_64/24.08
command=smoke
EOF
    flatpak build-finish "$APP_BUILD" --command=smoke >/dev/null
    flatpak build-export "$OSTREE_REPO" "$APP_BUILD" >/dev/null
    flatpak --user remote-add --no-gpg-verify smoke-local "file://$OSTREE_REPO"
    "$BIN" --output json sources list --from flatpak > "$TMP_ROOT/fp-sources.ndjson"
    grep -q 'smoke-local' "$TMP_ROOT/fp-sources.ndjson"
fi

echo "All offline container smoke checks passed."
