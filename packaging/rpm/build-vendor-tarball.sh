#!/usr/bin/env sh
# Builds offline source and vendored-crate tarballs for RPM / COPR / OBS packaging.
set -eu

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
ROOT_DIR="$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)"

if [ ! -f "$ROOT_DIR/Cargo.toml" ] || [ ! -f "$ROOT_DIR/packaging/rpm/rpmx.spec" ]; then
  echo "Invalid repository root resolved at $ROOT_DIR" >&2
  exit 1
fi

VERSION="${1:-$(sed -nE 's/^version = "([^"]+)"/\1/p' "$ROOT_DIR/Cargo.toml" | head -n1)}"
OUT_DIR="${2:-/tmp/rpmx-rpm-out}"

if [ -z "$VERSION" ]; then
  echo "Unable to determine workspace version from $ROOT_DIR/Cargo.toml" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-vendor-stage.XXXXXX")"
cleanup() {
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

mkdir -p "$OUT_DIR"
OUT_DIR="$(CDPATH='' cd -- "$OUT_DIR" && pwd)"
SRC_STAGE="$WORK_DIR/rpmx-$VERSION"
mkdir -p "$SRC_STAGE"

tar -C "$ROOT_DIR" \
  --exclude=".git" \
  --exclude="target" \
  --exclude="packaging/rpm/out" \
  --exclude="packaging/flatpak/.flatpak-builder" \
  -cf "$WORK_DIR/src.tar" .
tar -C "$SRC_STAGE" -xf "$WORK_DIR/src.tar"
rm -f "$WORK_DIR/src.tar"

tar -C "$WORK_DIR" -czf "$OUT_DIR/rpmx-${VERSION}.tar.gz" "rpmx-${VERSION}"

(
  cd "$SRC_STAGE"
  cargo vendor --locked "$WORK_DIR/vendor" >/dev/null
)
tar -C "$WORK_DIR" -cJf "$OUT_DIR/rpmx-${VERSION}-vendor.tar.xz" vendor

cp "$ROOT_DIR/packaging/rpm/rpmx.spec" "$OUT_DIR/rpmx.spec"

(
  cd "$OUT_DIR"
  sha256sum "rpmx-${VERSION}.tar.gz" "rpmx-${VERSION}-vendor.tar.xz" > "rpmx-${VERSION}-SOURCES.sha256"
)

echo "Built packaging artifacts in $OUT_DIR:"
ls -lh "$OUT_DIR/rpmx-${VERSION}.tar.gz" "$OUT_DIR/rpmx-${VERSION}-vendor.tar.xz" "$OUT_DIR/rpmx.spec"
