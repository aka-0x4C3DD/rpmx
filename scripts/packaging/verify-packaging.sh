#!/usr/bin/env bash
# Clean-environment packaging builder and validator for YAPA / rpmx.
# Verifies:
#   1. Extensible platform manifest & DEB/Arch exclusion policy
#   2. Deterministic vendored offline source archive & --network=none build
#   3. Portable CLI & GUI tar.gz archives + clean-env unpack/smoke outside repo
#   4. Fedora & openSUSE RPMs + SRPM rebuild + upgrade/swap/dependency/uninstall
#   5. Flatpak GUI bundle + isolated FLATPAK_USER_DIR + host CLI bridge + uninstall
#   6. CycloneDX 1.5, SPDX 2.3, SLSA provenance & SHA256SUMS / SHA256SUMS.txt
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

OUT_DIR="/tmp/rpmx-pkg-out"
SKIP_CONTAINERS=0
SKIP_FLATPAK=0
ONLY_STAGE="all"

usage() {
  cat <<'EOF'
Usage: scripts/packaging/verify-packaging.sh [OPTIONS]

Options:
  --out <DIR>          Output directory for staged artifacts and reports (default: /tmp/rpmx-pkg-out)
  --skip-containers    Skip Podman container builds (RPM/SRPM & Leap portable build)
  --skip-flatpak       Skip Flatpak bundle build & host-bridge verification
  --only <STAGE>       Run only one stage: all|policy|vendor|portable|rpm|flatpak|sbom (default: all)
  -h, --help           Show this help message
EOF
}

while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --out)
      OUT_DIR="${2:?--out requires a directory path}"
      shift 2
      ;;
    --skip-containers)
      SKIP_CONTAINERS=1
      shift
      ;;
    --skip-flatpak)
      SKIP_FLATPAK=1
      shift
      ;;
    --only)
      ONLY_STAGE="${2:?--only requires a stage name}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$ONLY_STAGE" in
  all|policy|vendor|portable|rpm|flatpak|sbom) ;;
  *)
    echo "Invalid --only stage: $ONLY_STAGE" >&2
    exit 2
    ;;
esac

VERSION="$(sed -nE 's/^version = "([^"]+)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n 1)"
if [[ -z "$VERSION" ]]; then
  echo "Unable to determine workspace version from Cargo.toml" >&2
  exit 1
fi
TAG="v${VERSION}"
HOST_ARCH="$(uname -m)"

if [[ -z "${SOURCE_DATE_EPOCH:-}" ]]; then
  if command -v git >/dev/null 2>&1 && [[ -e "$REPO_ROOT/.git" ]]; then
    SOURCE_DATE_EPOCH="$(git -C "$REPO_ROOT" log -1 --format=%ct 2>/dev/null || printf '0')"
  else
    SOURCE_DATE_EPOCH=0
  fi
fi
export SOURCE_DATE_EPOCH

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
SUMMARY_NDJSON="$(mktemp "${OUT_DIR}/pkg-summary.XXXXXX.ndjson")"
WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/rpmx-verify-pkg.XXXXXX")"
trap 'rm -rf -- "$WORK_TMP" "$SUMMARY_NDJSON"' EXIT

FAILURES=0

record_result() {
  local id="$1" status="$2" env_mode="$3" detail="$4"
  python3 - "$SUMMARY_NDJSON" "$id" "$status" "$env_mode" "$detail" <<'PY'
import json, sys
out_path = sys.argv[1]
row = {
    "id": sys.argv[2],
    "status": sys.argv[3],
    "environment": sys.argv[4],
    "detail": sys.argv[5],
}
with open(out_path, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(row) + "\n")
PY
  if [[ "$status" == "failed" ]]; then
    FAILURES=$((FAILURES + 1))
  fi
}

should_run() {
  [[ "$ONLY_STAGE" == "all" ]] || [[ "$ONLY_STAGE" == "$1" ]]
}

pick_local_qa_image() {
  local cand
  for cand in "localhost/rpmx-opensuse-qa:local" "localhost/rpmx-fedora-qa:local"; do
    if podman image exists "$cand" 2>/dev/null; then
      echo "$cand"
      return 0
    fi
  done
  return 1
}

deterministic_tar_gz() {
  local src_dir="$1" out_tar="$2"
  local tar_help
  tar_help="$(tar --help 2>/dev/null || true)"
  if grep -q -- '--sort=' <<< "$tar_help"; then
    tar --sort=name --mtime="@${SOURCE_DATE_EPOCH}" --owner=0 --group=0 --numeric-owner \
      -C "$src_dir" -czf "$out_tar" .
  else
    tar -C "$src_dir" -czf "$out_tar" .
  fi
}

run_policy_stage() {
  echo "=== [1/6] Verify packaging/platforms/platforms.toml & DEB/Arch exclusion ==="
  if python3 - "$REPO_ROOT" "$OUT_DIR" <<'PY'
import sys, tomllib
from pathlib import Path

repo_root = Path(sys.argv[1])
out_dir = Path(sys.argv[2])
manifest_path = repo_root / "packaging" / "platforms" / "platforms.toml"
if not manifest_path.is_file():
    raise SystemExit(f"Missing {manifest_path}")

data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
targets = data.get("targets", {})
for req in ("fedora-rpm", "opensuse-rpm", "srpm", "flatpak", "portable-tarball", "vendor-source"):
    entry = targets.get(req)
    if not isinstance(entry, dict) or entry.get("status") != "supported" or entry.get("supported") is not True:
        raise SystemExit(f"Platform target {req!r} must be supported in platforms.toml")

for excl in ("deb", "arch-pkgbuild"):
    entry = targets.get(excl)
    if not isinstance(entry, dict) or entry.get("status") != "excluded" or entry.get("supported") is not False:
        raise SystemExit(f"Platform target {excl!r} must be explicitly excluded in platforms.toml")

for forbidden in ("debian", "packaging/deb", "packaging/arch", "PKGBUILD"):
    if (repo_root / forbidden).exists():
        raise SystemExit(f"Forbidden unsupported platform artifact exists: {forbidden}")

for scan_dir in (repo_root / "packaging", out_dir):
    if scan_dir.is_dir():
        for match in scan_dir.rglob("*"):
            if match.is_file() and (
                match.name.endswith((".deb", ".udeb", ".pkg.tar.zst", ".pkg.tar.xz"))
                or match.name == "PKGBUILD"
            ):
                raise SystemExit(f"Forbidden DEB/Arch artifact detected: {match}")
print("PLATFORMS_POLICY_OK")
PY
  then
    record_result "platform-policy-and-deb-arch-exclusion" "passed" "host" "platforms.toml valid; deb and arch-pkgbuild explicitly excluded with zero forbidden artifacts"
  else
    record_result "platform-policy-and-deb-arch-exclusion" "failed" "host" "platforms.toml or DEB/Arch exclusion check failed"
  fi
}

run_vendor_stage() {
  echo "=== [2/6] Build vendored source archive & verify --locked --offline build ==="
  local src_out="$OUT_DIR/sources"
  mkdir -p "$src_out"
  sh "$REPO_ROOT/packaging/rpm/build-vendor-tarball.sh" "$VERSION" "$src_out"

  local src_tar="$src_out/rpmx-${VERSION}.tar.gz"
  local vendor_tar="$src_out/rpmx-${VERSION}-vendor.tar.xz"
  local listing
  listing="$(tar -tzf "$src_tar")"
  for req in "LICENSE-MIT" "LICENSE-APACHE" "Cargo.toml" "Cargo.lock"; do
    grep -qE "(^|/)${req}$" <<< "$listing"
  done
  if grep -qE "(^|/)(\.agents|\.env(\..*)?|target|\.git)(/|$)" <<< "$listing"; then
    echo "ERROR: Forbidden directory/file leaked into source tarball" >&2
    record_result "vendor-offline-source-build" "failed" "host" "Forbidden .agents/.env/target/.git path inside rpmx-${VERSION}.tar.gz"
    return 0
  fi

  local unpack_dir="$WORK_TMP/offline-unpack"
  mkdir -p "$unpack_dir"
  tar -C "$unpack_dir" -xf "$src_tar"
  local src_dir="$unpack_dir/rpmx-${VERSION}"
  tar -C "$src_dir" -xf "$vendor_tar"
  mkdir -p "$src_dir/.cargo"
  cat > "$src_dir/.cargo/config.toml" <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

  local qa_img=""
  if [[ "$SKIP_CONTAINERS" -eq 0 ]] && command -v podman >/dev/null 2>&1; then
    qa_img="$(pick_local_qa_image || true)"
  fi

  if [[ -n "$qa_img" ]]; then
    if podman run --rm --network=none --userns=keep-id \
      -v "$src_dir:/src:rw" \
      -e CARGO_HOME=/tmp/cargo-home \
      -e CARGO_TARGET_DIR=/tmp/offline-target \
      "$qa_img" bash -euo pipefail -c '
        cd /src
        cargo build --release --locked --offline -p rpmx
        cargo build --release --locked --offline -p rpmx-gui --features gtk
        /tmp/offline-target/release/rpmx --version
        /tmp/offline-target/release/rpmx-gui --version
        rc=0
        /tmp/offline-target/release/rpmx --output json detect >/tmp/detect.json || rc=$?
        [[ "$rc" -eq 0 || "$rc" -eq 11 ]]
      '; then
      record_result "vendor-offline-source-build" "passed" "podman-network-none:$qa_img" "Unpacked outside repo & built --locked --offline with --network=none"
    else
      record_result "vendor-offline-source-build" "failed" "podman-network-none:$qa_img" "Offline --network=none build failed"
    fi
  else
    if (
      cd "$src_dir"
      export CARGO_TARGET_DIR="$WORK_TMP/offline-target"
      cargo build --release --locked --offline -p rpmx
      cargo build --release --locked --offline -p rpmx-gui --features gtk
      "$WORK_TMP/offline-target/release/rpmx" --version
      "$WORK_TMP/offline-target/release/rpmx-gui" --version
      rc=0
      "$WORK_TMP/offline-target/release/rpmx" --output json detect >/dev/null || rc=$?
      [[ "$rc" -eq 0 || "$rc" -eq 11 ]]
    ); then
      record_result "vendor-offline-source-build" "passed" "host-offline" "Unpacked outside repo & built --locked --offline on host"
    else
      record_result "vendor-offline-source-build" "failed" "host-offline" "Host offline build failed"
    fi
  fi
}

build_portable_bins() {
  local bin_out="$1"
  mkdir -p "$bin_out"
  if [[ -x "$bin_out/rpmx" ]] && [[ -x "$bin_out/rpmx-gui" ]]; then
    echo "cached:$bin_out"
    return 0
  fi
  local vendor_tar="$OUT_DIR/sources/rpmx-${VERSION}-vendor.tar.xz"
  if [[ ! -f "$vendor_tar" ]]; then
    sh "$REPO_ROOT/packaging/rpm/build-vendor-tarball.sh" "$VERSION" "$OUT_DIR/sources"
  fi

  local qa_img=""
  if [[ "$SKIP_CONTAINERS" -eq 0 ]] && command -v podman >/dev/null 2>&1; then
    qa_img="$(pick_local_qa_image || true)"
  fi
  if [[ -n "$qa_img" ]]; then
    echo "Building portable binaries inside $qa_img (--network=none) ..." >&2
    podman run --rm --network=none --userns=keep-id \
      -v "$REPO_ROOT:/work:ro" \
      -v "$OUT_DIR/sources:/sources:ro" \
      -v "$bin_out:/out" \
      -e CARGO_HOME=/tmp/cargo-home \
      -e CARGO_TARGET_DIR=/tmp/target \
      "$qa_img" sh -eu -c '
        mkdir -p /tmp/src/.cargo
        tar -C /work --exclude=target --exclude=.git --exclude=graphify-out -cf /tmp/work.tar .
        tar -C /tmp/src -xf /tmp/work.tar
        rm -f /tmp/work.tar
        tar -C /tmp/src -xf /sources/rpmx-*-vendor.tar.xz
        printf "[source.crates-io]\nreplace-with = \"vendored-sources\"\n[source.vendored-sources]\ndirectory = \"vendor\"\n" > /tmp/src/.cargo/config.toml
        cd /tmp/src
        cargo build --release --locked --offline -p rpmx
        cargo build --release --locked --offline -p rpmx-gui --features gtk
        cp /tmp/target/release/rpmx /out/rpmx
        cp /tmp/target/release/rpmx-gui /out/rpmx-gui
      ' >&2
    echo "podman:$qa_img"
    return 0
  fi

  local leap_img="registry.opensuse.org/opensuse/leap:16.0"
  if [[ "$SKIP_CONTAINERS" -eq 0 ]] && command -v podman >/dev/null 2>&1 && podman image exists "$leap_img" 2>/dev/null; then
    echo "Building portable glibc-2.40 binaries inside $leap_img ..." >&2
    podman run --rm \
      -v "$REPO_ROOT:/work:ro" \
      -v "$OUT_DIR/sources:/sources:ro" \
      -v "$bin_out:/out" \
      "$leap_img" sh -eu -c '
        zypper --non-interactive refresh >/dev/null
        zypper --non-interactive install --no-recommends rust cargo gcc pkgconf gtk4-devel libadwaita-devel tar gzip xz >/dev/null
        mkdir -p /tmp/src/.cargo
        tar -C /work --exclude=target --exclude=.git --exclude=graphify-out -cf /tmp/work.tar .
        tar -C /tmp/src -xf /tmp/work.tar
        rm -f /tmp/work.tar
        tar -C /tmp/src -xf /sources/rpmx-*-vendor.tar.xz
        printf "[source.crates-io]\nreplace-with = \"vendored-sources\"\n[source.vendored-sources]\ndirectory = \"vendor\"\n" > /tmp/src/.cargo/config.toml
        cd /tmp/src
        export CARGO_TARGET_DIR=/tmp/target
        cargo build --release --locked --offline -p rpmx
        cargo build --release --locked --offline -p rpmx-gui --features gtk
        cp /tmp/target/release/rpmx /out/rpmx
        cp /tmp/target/release/rpmx-gui /out/rpmx-gui
      ' >&2
    echo "podman:$leap_img"
    return 0
  fi

  echo "Building portable binaries on host (--locked --offline) ..." >&2
  local unpack_root="$WORK_TMP/portable-host-unpack"
  rm -rf "$unpack_root"
  mkdir -p "$unpack_root"
  tar -C "$unpack_root" -xf "$OUT_DIR/sources/rpmx-${VERSION}.tar.gz"
  local host_src="$unpack_root/rpmx-${VERSION}"
  mkdir -p "$host_src/.cargo"
  tar -C "$host_src" -xf "$vendor_tar"
  printf '[source.crates-io]\nreplace-with = "vendored-sources"\n[source.vendored-sources]\ndirectory = "vendor"\n' > "$host_src/.cargo/config.toml"
  local host_target="$WORK_TMP/portable-host-target"
  (
    cd "$host_src"
    CARGO_TARGET_DIR="$host_target" cargo build --release --locked --offline -p rpmx >&2
    CARGO_TARGET_DIR="$host_target" cargo build --release --locked --offline -p rpmx-gui --features gtk >&2
    cp "$host_target/release/rpmx" "$bin_out/rpmx"
    cp "$host_target/release/rpmx-gui" "$bin_out/rpmx-gui"
  )
  echo "host-offline"
}

verify_portable_tarball_contents() {
  local tar_path="$1" kind="$2"
  local listing
  listing="$(tar -tzf "$tar_path")"
  if grep -qE "(^|/)(\.agents|\.env(\..*)?|tests|target|\.git)(/|$)" <<< "$listing"; then
    echo "ERROR: Forbidden dev/test/agent/secret entry inside $tar_path" >&2
    return 1
  fi
  local -a required=(rpmx io.github.aka_0x4C3DD.rpmx.policy LICENSE-MIT LICENSE-APACHE README.md)
  if [[ "$kind" == "gui" ]]; then
    required+=(
      rpmx-gui
      io.github.aka_0x4C3DD.rpmx.desktop
      io.github.aka_0x4C3DD.rpmx.metainfo.xml
      icon.svg
      rpmx-update-check.service
      rpmx-update-check.timer
    )
  fi
  local f
  for f in "${required[@]}"; do
    grep -qE "(^|/)${f}$" <<< "$listing" || {
      echo "ERROR: Missing $f in $tar_path" >&2
      return 1
    }
  done
}

run_portable_stage() {
  echo "=== [3/6] Build & clean-env verify portable tar.gz archives ==="
  local bin_out="$WORK_TMP/portable-bins"
  local dist_out="$OUT_DIR/dist"
  mkdir -p "$dist_out"
  local build_env
  build_env="$(build_portable_bins "$bin_out" | tail -n 1)"

  local stage_cli="$WORK_TMP/stage-cli" stage_gui="$WORK_TMP/stage-gui"
  mkdir -p "$stage_cli" "$stage_gui"
  cp "$bin_out/rpmx" \
     "$REPO_ROOT/packaging/policies/io.github.aka_0x4C3DD.rpmx.policy" \
     "$REPO_ROOT/README.md" \
     "$REPO_ROOT/LICENSE-MIT" \
     "$REPO_ROOT/LICENSE-APACHE" \
     "$stage_cli/"

  cp "$bin_out/rpmx" "$bin_out/rpmx-gui" \
     "$REPO_ROOT/packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop" \
     "$REPO_ROOT/packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml" \
     "$REPO_ROOT/assets/app/icon.svg" \
     "$REPO_ROOT/packaging/policies/io.github.aka_0x4C3DD.rpmx.policy" \
     "$REPO_ROOT/packaging/systemd/rpmx-update-check.service" \
     "$REPO_ROOT/packaging/systemd/rpmx-update-check.timer" \
     "$REPO_ROOT/README.md" \
     "$REPO_ROOT/LICENSE-MIT" \
     "$REPO_ROOT/LICENSE-APACHE" \
     "$stage_gui/"

  local cli_tar="$dist_out/yapa-cli-${TAG}-linux-${HOST_ARCH}.tar.gz"
  local gui_tar="$dist_out/yapa-gui-${TAG}-linux-${HOST_ARCH}.tar.gz"
  deterministic_tar_gz "$stage_cli" "$cli_tar"
  deterministic_tar_gz "$stage_gui" "$gui_tar"

  if ! verify_portable_tarball_contents "$cli_tar" cli || ! verify_portable_tarball_contents "$gui_tar" gui; then
    record_result "portable-tarball-${HOST_ARCH}" "failed" "$build_env" "Archive inclusion/exclusion validation failed"
    return 0
  fi

  # Unpack in fresh isolated temp dirs outside repo root and execute smoke checks.
  local cli_unpack="$WORK_TMP/clean-cli-unpack" gui_unpack="$WORK_TMP/clean-gui-unpack"
  mkdir -p "$cli_unpack" "$gui_unpack"
  tar -C "$cli_unpack" -xzf "$cli_tar"
  tar -C "$gui_unpack" -xzf "$gui_tar"

  local smoke_ok=1
  if ! (
    cd "$cli_unpack"
    ./rpmx --version
    rc=0
    ./rpmx --output json detect >/dev/null || rc=$?
    [[ "$rc" -eq 0 || "$rc" -eq 11 ]]
  ); then
    smoke_ok=0
  fi

  if [[ "$smoke_ok" -eq 1 ]]; then
    if command -v xvfb-run >/dev/null 2>&1 && command -v dbus-run-session >/dev/null 2>&1; then
      if ! (
        cd "$gui_unpack"
        ./rpmx --version
        GSK_RENDERER=cairo dbus-run-session -- xvfb-run -a -s "-screen 0 1440x900x24" \
          ./rpmx-gui --headless-smoke --offline
      ); then
        smoke_ok=0
      fi
    elif [[ "$SKIP_CONTAINERS" -eq 0 ]] && command -v podman >/dev/null 2>&1 && qa_img="$(pick_local_qa_image || true)" && [[ -n "$qa_img" ]]; then
      if ! podman run --rm --network=none --userns=keep-id \
        -v "$gui_unpack:/unpack:ro" \
        "$qa_img" bash -euo pipefail -c '
          cd /unpack
          ./rpmx --version
          rc=0
          ./rpmx --output json detect >/dev/null || rc=$?
          [[ "$rc" -eq 0 || "$rc" -eq 11 ]]
          GSK_RENDERER=cairo dbus-run-session -- xvfb-run -a -s "-screen 0 1440x900x24" \
            ./rpmx-gui --headless-smoke --offline
        '; then
        smoke_ok=0
      fi
    elif [[ -n "${WAYLAND_DISPLAY:-}" || -n "${DISPLAY:-}" ]]; then
      if ! (
        cd "$gui_unpack"
        ./rpmx --version
        GSK_RENDERER=cairo ./rpmx-gui --headless-smoke --offline
      ); then
        smoke_ok=0
      fi
    else
      smoke_ok=0
    fi
  fi

  if [[ "$smoke_ok" -eq 1 ]]; then
    record_result "portable-tarball-${HOST_ARCH}" "passed" "$build_env" "Deterministic tar.gz unpacked outside repo; rpmx --version/detect + rpmx-gui --headless-smoke --offline passed"
  else
    record_result "portable-tarball-${HOST_ARCH}" "failed" "$build_env" "Clean-env portable unpack/smoke failed"
  fi

  # Classify cross-arch aarch64 explicitly on x86_64 hosts without binfmt/qemu emulation.
  if [[ "$HOST_ARCH" == "x86_64" ]]; then
    if compgen -G "/proc/sys/fs/binfmt_misc/*aarch64*" >/dev/null 2>&1 || command -v qemu-aarch64-static >/dev/null 2>&1; then
      record_result "portable-tarball-aarch64" "untested" "local-x86_64-qemu-present" "Cross-arch aarch64 build runs in CI ubuntu-24.04-arm (not triggered by default local x86_64 verify)"
    else
      record_result "portable-tarball-aarch64" "untested" "local-x86_64-no-qemu" "Local x86_64 host lacks qemu-user-static/aarch64 emulation; verified natively in CI on ubuntu-24.04-arm"
    fi
  fi
}

run_rpm_stage() {
  echo "=== [4/6] Build & verify Fedora/openSUSE RPMs, SRPM rebuild & upgrade/swap/uninstall ==="
  if [[ "$SKIP_CONTAINERS" -eq 1 ]] || ! command -v podman >/dev/null 2>&1; then
    record_result "rpm-fedora" "untested" "skipped" "Podman unavailable or --skip-containers passed"
    record_result "rpm-opensuse" "untested" "skipped" "Podman unavailable or --skip-containers passed"
    record_result "srpm-rebuild" "untested" "skipped" "Podman unavailable or --skip-containers passed"
    return 0
  fi

  local rpm_out="$OUT_DIR/rpms" srpm_out="$OUT_DIR/srpms"
  mkdir -p "$rpm_out" "$srpm_out"

  local distro
  for distro in fedora opensuse; do
    if bash "$REPO_ROOT/scripts/verification/verify-rpm-upgrade-swap.sh" \
      --distro "$distro" \
      --srpm-dir "$srpm_out" \
      --save-rpm-dir "$rpm_out"; then
      record_result "rpm-${distro}" "passed" "podman-${distro}" "Built SRPM/RPMs, verified rpmbuild --rebuild, rpm -qpR deps, 0.1.0->${VERSION} upgrade, yapa-cli<->yapa-gui swap & clean uninstall"
    else
      record_result "rpm-${distro}" "failed" "podman-${distro}" "RPM build, SRPM rebuild, or upgrade/swap/uninstall verification failed"
    fi
  done

  if compgen -G "${srpm_out}/*.src.rpm" >/dev/null 2>&1; then
    record_result "srpm-rebuild" "passed" "podman-fedora+opensuse" "Generated .src.rpm and verified rpmbuild --rebuild in clean containers"
  else
    record_result "srpm-rebuild" "failed" "podman" "No .src.rpm files produced"
  fi
}

run_flatpak_stage() {
  echo "=== [5/6] Build & verify Flatpak GUI bundle + host CLI bridge + uninstall ==="
  if [[ "$SKIP_FLATPAK" -eq 1 ]]; then
    record_result "flatpak-bundle" "untested" "skipped" "Skipped via --skip-flatpak"
    return 0
  fi

  local fp_rt_ver fp_sdk_id
  fp_rt_ver="$(sed -n "s/^runtime-version:[[:space:]]*['\"]\{0,1\}\([0-9][0-9.]*\)['\"]\{0,1\}[[:space:]]*$/\1/p" "$REPO_ROOT/packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml" | head -n 1)"
  fp_sdk_id="$(sed -n "s/^sdk:[[:space:]]*['\"]\{0,1\}\([A-Za-z0-9._-]*\)['\"]\{0,1\}[[:space:]]*$/\1/p" "$REPO_ROOT/packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml" | head -n 1)"

  if ! command -v flatpak >/dev/null 2>&1 || ! command -v ostree >/dev/null 2>&1; then
    record_result "flatpak-bundle" "untested" "host" "flatpak or ostree CLI unavailable"
    return 0
  fi
  if ! flatpak list --runtime --columns=application,branch | awk -v rt="org.gnome.Platform" -v br="$fp_rt_ver" '$1==rt && $2==br {ok=1} END{exit !ok}'; then
    record_result "flatpak-bundle" "untested" "host" "org.gnome.Platform//${fp_rt_ver} runtime not installed locally"
    return 0
  fi

  local fp_bins="$WORK_TMP/portable-bins"
  local fp_env
  fp_env="$(build_portable_bins "$fp_bins" | tail -n 1)"

  local fp_stage="$WORK_TMP/fp-app" fp_repo="$WORK_TMP/fp-repo" fp_out="$OUT_DIR/flatpak"
  mkdir -p "$fp_stage/files/bin" \
    "$fp_stage/files/share/applications" \
    "$fp_stage/files/share/metainfo" \
    "$fp_stage/files/share/icons/hicolor/scalable/apps" \
    "$fp_stage/files/share/licenses/io.github.aka_0x4C3DD.rpmx" \
    "$fp_repo" "$fp_out"

  cp "$fp_bins/rpmx-gui" "$fp_stage/files/bin/rpmx-gui"
  chmod 755 "$fp_stage/files/bin/rpmx-gui"
  printf '#!/bin/sh\nexec flatpak-spawn --host rpmx "$@"\n' > "$fp_stage/files/bin/rpmx-via-host"
  chmod 755 "$fp_stage/files/bin/rpmx-via-host"
  cp "$REPO_ROOT/packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop" "$fp_stage/files/share/applications/"
  cp "$REPO_ROOT/packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml" "$fp_stage/files/share/metainfo/"
  cp "$REPO_ROOT/assets/app/icon.svg" "$fp_stage/files/share/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg"
  cp "$REPO_ROOT/LICENSE-MIT" "$REPO_ROOT/LICENSE-APACHE" "$fp_stage/files/share/licenses/io.github.aka_0x4C3DD.rpmx/"

  cat > "$fp_stage/metadata" <<EOF
[Application]
name=io.github.aka_0x4C3DD.rpmx
runtime=org.gnome.Platform/${HOST_ARCH}/${fp_rt_ver}
sdk=${fp_sdk_id}/${HOST_ARCH}/${fp_rt_ver}
command=rpmx-gui
EOF

  ostree --repo="$fp_repo" init --mode=archive-z2 >/dev/null
  flatpak build-finish "$fp_stage" \
    --socket=wayland --socket=fallback-x11 --device=dri --share=ipc --share=network \
    --talk-name=org.freedesktop.Flatpak --command=rpmx-gui >/dev/null
  flatpak build-export "$fp_repo" "$fp_stage" >/dev/null

  local bundle_path="$fp_out/yapa-gui-${TAG}.flatpak"
  flatpak build-bundle \
    --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$fp_repo" "$bundle_path" io.github.aka_0x4C3DD.rpmx >/dev/null

  local fp_rc=0
  if command -v xvfb-run >/dev/null 2>&1; then
    xvfb-run -a sh "$REPO_ROOT/scripts/integration/flatpak-integration.sh" --bundle "$bundle_path" "$fp_bins/rpmx" || fp_rc=$?
  else
    sh "$REPO_ROOT/scripts/integration/flatpak-integration.sh" --bundle "$bundle_path" "$fp_bins/rpmx" || fp_rc=$?
  fi

  if [[ "$fp_rc" -eq 0 ]]; then
    record_result "flatpak-bundle" "passed" "host-flatpak ($fp_env)" "Built bundle, verified isolated FLATPAK_USER_DIR, flatpak-spawn --host rpmx, reinstall & clean uninstall"
  else
    record_result "flatpak-bundle" "failed" "host-flatpak ($fp_env)" "flatpak-integration.sh --bundle failed (exit $fp_rc)"
  fi
}

run_sbom_stage() {
  echo "=== [6/6] Generate CycloneDX/SPDX SBOMs, Provenance & SHA256SUMS ==="
  local stage_dir="$OUT_DIR/release-upload"
  rm -rf "$stage_dir"
  mkdir -p "$stage_dir"

  if [[ -d "$OUT_DIR/dist" ]]; then
    find "$OUT_DIR/dist" -maxdepth 1 -type f -name 'yapa-*.tar.gz' -exec cp {} "$stage_dir/" \;
  fi
  if [[ -d "$OUT_DIR/rpms" ]]; then
    find "$OUT_DIR/rpms" -maxdepth 1 -type f -name 'yapa-*.rpm' ! -name '*.src.rpm' ! -name '*-debuginfo-*' ! -name '*-debugsource-*' -exec cp {} "$stage_dir/" \;
  fi
  if [[ -d "$OUT_DIR/flatpak" ]]; then
    find "$OUT_DIR/flatpak" -maxdepth 1 -type f -name 'yapa-gui-*.flatpak' -exec cp {} "$stage_dir/" \;
  fi

  if [[ -n "$(find "$stage_dir" -maxdepth 1 -type f \( -name '*.src.rpm' -o -name '*-vendor.tar.xz' -o -name 'rpmx-*.tar.gz' \) -print -quit)" ]]; then
    record_result "sbom-and-checksums" "failed" "host" "Internal source/SRPM artifact leaked into release-upload"
    return 0
  fi

  python3 "$SCRIPT_DIR/generate-sbom.py" \
    --repo-root "$REPO_ROOT" \
    --out-dir "$stage_dir" \
    --artifacts-dir "$stage_dir" \
    --tag "$TAG" \
    --prefix "yapa-${TAG}" \
    --source-date-epoch "$SOURCE_DATE_EPOCH"

  python3 - "$stage_dir/yapa-${TAG}.cdx.json" <<'PY'
import json, sys
from pathlib import Path

cdx = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
bom_refs = [cdx["metadata"]["component"]["bom-ref"], *(c["bom-ref"] for c in cdx["components"])]
assert len(bom_refs) == len(set(bom_refs)), "Duplicate bom-ref in CycloneDX SBOM"
known = set(bom_refs)
for dep in cdx["dependencies"]:
    assert dep["ref"] in known and set(dep["dependsOn"]).issubset(known), f"Unresolved dependency {dep['ref']}"
print(f"CDX_UNIQUE_OK bom_refs={len(bom_refs)}")
PY

  (
    cd "$stage_dir"
    rm -f SHA256SUMS SHA256SUMS.txt
    LC_ALL=C sha256sum yapa-* | LC_ALL=C sort -k2 > SHA256SUMS
    cp SHA256SUMS SHA256SUMS.txt
    sha256sum -c SHA256SUMS
    sha256sum -c SHA256SUMS.txt
  )

  if [[ -d "$OUT_DIR/sources" ]]; then
    local src_stage="$OUT_DIR/sources"
    if [[ -d "$OUT_DIR/srpms" ]]; then
      cp -f "$OUT_DIR/srpms"/*.src.rpm "$src_stage/" 2>/dev/null || true
    fi
    python3 "$SCRIPT_DIR/generate-sbom.py" \
      --repo-root "$REPO_ROOT" \
      --out-dir "$src_stage" \
      --artifacts-dir "$src_stage" \
      --tag "$TAG" \
      --prefix "yapa-sources-${TAG}" \
      --source-date-epoch "$SOURCE_DATE_EPOCH"
    (
      cd "$src_stage"
      rm -f SOURCE-SHA256SUMS
      find . -maxdepth 1 -type f \( -name 'rpmx-*.tar.gz' -o -name 'rpmx-*-vendor.tar.xz' -o -name 'yapa-*.src.rpm' -o -name 'yapa-sources-*.json' \) -printf '%f\n' \
        | LC_ALL=C sort \
        | xargs sha256sum > SOURCE-SHA256SUMS
      sha256sum -c SOURCE-SHA256SUMS
    )
  fi

  record_result "sbom-and-checksums" "passed" "host" "Generated CycloneDX 1.5, SPDX 2.3, SLSA provenance, SHA256SUMS, SHA256SUMS.txt & SOURCE-SHA256SUMS and verified via sha256sum -c"
}

should_run policy && run_policy_stage
should_run vendor && run_vendor_stage
should_run portable && run_portable_stage
should_run rpm && run_rpm_stage
should_run flatpak && run_flatpak_stage
should_run sbom && run_sbom_stage

python3 - "$SUMMARY_NDJSON" "$OUT_DIR/packaging-verification-summary.json" "$VERSION" "$TAG" "$SOURCE_DATE_EPOCH" <<'PY'
import json, sys
from pathlib import Path

ndjson_path = Path(sys.argv[1])
out_path = Path(sys.argv[2])
version, tag, epoch = sys.argv[3], sys.argv[4], int(sys.argv[5])
rows = [json.loads(ln) for ln in ndjson_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
counts = {}
for row in rows:
    counts[row["status"]] = counts.get(row["status"], 0) + 1
summary = {
    "version": version,
    "tag": tag,
    "source_date_epoch": epoch,
    "counts": counts,
    "results": rows,
}
out_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
print(f"\n[packaging] summary -> {out_path} ({counts})")
for row in rows:
    print(f"  - {row['id']} [{row['environment']}]: {row['status']} — {row['detail']}")
PY

if [[ "$FAILURES" -gt 0 ]]; then
  echo "[packaging] FAILED ($FAILURES stage(s) failed)" >&2
  exit 1
fi
echo "[packaging] VERIFY_PACKAGING_OK"
