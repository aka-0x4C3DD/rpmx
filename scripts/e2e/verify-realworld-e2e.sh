#!/usr/bin/env bash
# Real-world non-dry-run E2E verification harness for rpmx and rpmx-gui.
# Covers live host queries, isolated real user transactions, Podman Fedora &
# openSUSE Tumbleweed containers, live gtk-mcp GUI inspection, and Tier 1-4 E2E.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

RUN_HOST_CLI=0
RUN_USER_TX=0
RUN_CONTAINER=0
RUN_GUI_MCP=0
RUN_E2E_TIERS=0
RUN_ALL=0
KEEP_ARTIFACTS=0
OFFLINE=0
SKIP_PENDING=0
ARTIFACTS_DIR=""
RPMX_BIN="${RPMX_BIN:-${REPO_ROOT}/target/debug/rpmx}"
RPMX_GUI_BIN="${RPMX_GUI_BIN:-${REPO_ROOT}/target/debug/rpmx-gui}"

usage() {
    cat <<'EOF'
Usage: scripts/e2e/verify-realworld-e2e.sh [OPTIONS]

Modes (at least one required, or --all):
  --host-cli             Live non-destructive host CLI queries (flatpak, cargo-binstall, detect, diagnostics)
  --user-tx              Real isolated user transactions (tarball v1->v2->rollback->remove, flatpak --user, appimage)
  --container            Real Podman Fedora (polkitd+pkexec+dnf5) & openSUSE Tumbleweed (zypper+unsigned RPM)
  --gui-mcp              Live rpmx-gui inspection via LD_PRELOAD + gtk-mcp (R1-R3 + desktop/narrow PNG captures)
  --e2e-tiers            Run scripts/e2e/run-e2e-suite.sh --self-test and --tier all
  --all                  Run --host-cli, --user-tx, --container, and --gui-mcp

Options:
  --artifacts-dir <DIR>  Save logs and GUI PNG screenshots to DIR
  --keep-artifacts       Keep temporary workspace directory on exit
  --rpmx-bin <PATH>      Path to rpmx binary (default: target/debug/rpmx)
  --rpmx-gui-bin <PATH>  Path to rpmx-gui binary (default: target/debug/rpmx-gui)
  --offline              Skip online-only checks (crates.io search) and pass --offline to GUI
  --skip-pending         Pass --skip-pending / RPMX_E2E_SKIP_PENDING=1 for pre-M1/M2/M3 harness smoke
  -h, --help             Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host-cli) RUN_HOST_CLI=1; shift ;;
        --user-tx) RUN_USER_TX=1; shift ;;
        --container) RUN_CONTAINER=1; shift ;;
        --gui-mcp) RUN_GUI_MCP=1; shift ;;
        --e2e-tiers) RUN_E2E_TIERS=1; shift ;;
        --all) RUN_ALL=1; shift ;;
        --keep-artifacts) KEEP_ARTIFACTS=1; shift ;;
        --offline) OFFLINE=1; shift ;;
        --skip-pending) SKIP_PENDING=1; shift ;;
        --artifacts-dir)
            if [[ $# -lt 2 ]]; then
                echo "error: --artifacts-dir requires an argument" >&2
                exit 2
            fi
            ARTIFACTS_DIR="$2"
            shift 2
            ;;
        --rpmx-bin)
            if [[ $# -lt 2 ]]; then
                echo "error: --rpmx-bin requires an argument" >&2
                exit 2
            fi
            RPMX_BIN="$2"
            shift 2
            ;;
        --rpmx-gui-bin)
            if [[ $# -lt 2 ]]; then
                echo "error: --rpmx-gui-bin requires an argument" >&2
                exit 2
            fi
            RPMX_GUI_BIN="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ "$RUN_ALL" -eq 1 ]]; then
    RUN_HOST_CLI=1
    RUN_USER_TX=1
    RUN_CONTAINER=1
    RUN_GUI_MCP=1
fi

if [[ "$RUN_HOST_CLI" -eq 0 ]] && [[ "$RUN_USER_TX" -eq 0 ]] && [[ "$RUN_CONTAINER" -eq 0 ]] \
   && [[ "$RUN_GUI_MCP" -eq 0 ]] && [[ "$RUN_E2E_TIERS" -eq 0 ]]; then
    echo "error: specify at least one mode (--host-cli, --user-tx, --container, --gui-mcp, --e2e-tiers, or --all)" >&2
    usage >&2
    exit 2
fi

RPMX_BIN="$(readlink -f "$RPMX_BIN")"
RPMX_GUI_BIN="$(readlink -f "$RPMX_GUI_BIN")"

if [[ "$RUN_HOST_CLI" -eq 1 ]] || [[ "$RUN_USER_TX" -eq 1 ]] || [[ "$RUN_CONTAINER" -eq 1 ]]; then
    if [[ ! -x "$RPMX_BIN" ]]; then
        echo "error: rpmx binary not found or not executable at: $RPMX_BIN" >&2
        exit 2
    fi
fi
if [[ "$RUN_GUI_MCP" -eq 1 ]]; then
    if [[ ! -x "$RPMX_GUI_BIN" ]] || [[ ! -x "$RPMX_BIN" ]]; then
        echo "error: rpmx or rpmx-gui binary not executable (rpmx=$RPMX_BIN, gui=$RPMX_GUI_BIN)" >&2
        exit 2
    fi
fi

mkdir -p "${REPO_ROOT}/target"
WORK_DIR="$(mktemp -d "${REPO_ROOT}/target/realworld-e2e-XXXXXX")"
USER_ARTIFACTS=0
if [[ -n "$ARTIFACTS_DIR" ]]; then
    mkdir -p "$ARTIFACTS_DIR"
    ARTIFACTS_DIR="$(readlink -f "$ARTIFACTS_DIR")"
    USER_ARTIFACTS=1
else
    ARTIFACTS_DIR="${WORK_DIR}/artifacts"
    mkdir -p "$ARTIFACTS_DIR"
fi

GUI_PID=""
BW_PID=""

cleanup() {
    if [[ -n "$GUI_PID" ]] && kill -0 "$GUI_PID" 2>/dev/null; then
        kill "$GUI_PID" 2>/dev/null || true
        wait "$GUI_PID" 2>/dev/null || true
    fi
    if [[ -n "$BW_PID" ]] && kill -0 "$BW_PID" 2>/dev/null; then
        kill "$BW_PID" 2>/dev/null || true
        wait "$BW_PID" 2>/dev/null || true
    fi
    if [[ "$KEEP_ARTIFACTS" -eq 0 ]]; then
        rm -rf "$WORK_DIR"
    else
        echo "[realworld] Kept workspace artifacts at: $WORK_DIR"
    fi
}
trap cleanup EXIT

export PYTHONPATH="${REPO_ROOT}${PYTHONPATH:+:${PYTHONPATH}}"
FEDORA_OS_RELEASE="${REPO_ROOT}/tests/fixtures/os-release/fedora-41-workstation"

RESULTS_LOG="${WORK_DIR}/summary.log"
record_result() {
    printf '%-18s %s\n' "$1" "$2" >> "$RESULTS_LOG"
    echo "[realworld] [$2] $1"
}

validate_ndjson() {
    local rc="$1"
    local file="$2"
    python3 - "$rc" "$file" <<'PY'
import sys
from pathlib import Path
from tests.e2e.harness.harness import validate_v1_ndjson

rc = int(sys.argv[1])
stdout = Path(sys.argv[2]).read_text(encoding="utf-8")
validate_v1_ndjson(stdout, rc)
PY
}

# ==============================================================================
# 1. --host-cli: Live non-destructive host queries
# ==============================================================================
run_host_cli() {
    echo "=== [host-cli] Live non-destructive rpmx host queries ==="
    local iso="${WORK_DIR}/host-cli"
    mkdir -p "$iso/logs" "$iso/state"
    local cfg="$iso/config.toml"
    local offline_val="false"
    [[ "$OFFLINE" -eq 1 ]] && offline_val="true"
    cat > "$cfg" <<EOF
[sources]
enabled = ["flatpak", "appimage", "tarball", "cargo-binstall"]

[behavior]
offline = ${offline_val}
EOF

    local host_env=(
        env
        "RPMX_OS_RELEASE=${FEDORA_OS_RELEASE}"
        "RPMX_CONFIG=${cfg}"
        "RPMX_USER_STATE_DB=${iso}/state/state.db"
        "RPMX_LOG_DIR=${iso}/logs"
        "RPMX_OSTREE_BOOTED=0"
    )

    # detect
    "${host_env[@]}" "$RPMX_BIN" --output json detect > "$iso/detect.json"
    validate_ndjson 0 "$iso/detect.json"
    grep -q '"id":"fedora"' "$iso/detect.json"

    # sources list --from flatpak (uses host Flatpak remotes read-only)
    "${host_env[@]}" "$RPMX_BIN" --output json sources list --from flatpak > "$iso/sources.json"
    validate_ndjson 0 "$iso/sources.json"
    if ! grep -q '"kind":"source"' "$iso/sources.json"; then
        echo "error: expected at least 1 host flatpak source" >&2
        return 1
    fi

    # search --from flatpak vlc (>=45s timeout for debug Flathub AppStream)
    timeout 60 "${host_env[@]}" "$RPMX_BIN" --output json search --from flatpak vlc > "$iso/search-fp.json"
    validate_ndjson 0 "$iso/search-fp.json"
    python3 - "$iso/search-fp.json" <<'PY'
import json, sys
from pathlib import Path
items = [
    json.loads(ln)["data"]
    for ln in Path(sys.argv[1]).read_text(encoding="utf-8").splitlines()
    if ln.strip() and json.loads(ln).get("type") == "item"
]
assert items, "Expected live flatpak search items for vlc"
assert any(p.get("verified") is True for p in items), f"Expected verified Flathub item in {items[:3]!r}"
PY

    # info --from flatpak org.videolan.VLC
    timeout 60 "${host_env[@]}" "$RPMX_BIN" --output json info --from flatpak org.videolan.VLC > "$iso/info-vlc.json"
    validate_ndjson 0 "$iso/info-vlc.json"
    grep -q 'org.videolan.VLC' "$iso/info-vlc.json"

    # list --installed
    "${host_env[@]}" "$RPMX_BIN" --output json list --installed > "$iso/installed.json"
    validate_ndjson 0 "$iso/installed.json"

    # search --from cargo-binstall ripgrep (online only)
    if [[ "$OFFLINE" -eq 0 ]]; then
        timeout 45 "${host_env[@]}" "$RPMX_BIN" --output json search --from cargo-binstall ripgrep > "$iso/search-cargo.json"
        validate_ndjson 0 "$iso/search-cargo.json"
        grep -q 'ripgrep' "$iso/search-cargo.json"
    fi

    # diagnostics --export redaction check
    local diag_out="${ARTIFACTS_DIR}/host-diagnostics.md"
    "${host_env[@]}" "$RPMX_BIN" --output json diagnostics --export "$diag_out" > "$iso/diag.json"
    validate_ndjson 0 "$iso/diag.json"
    python3 - "$diag_out" <<'PY'
import os, sys
from pathlib import Path
txt = Path(sys.argv[1]).read_text(encoding="utf-8")
user = os.environ.get("USER", "")
home = os.environ.get("HOME", "")
if user and len(user) > 2:
    assert user not in txt, f"Unredacted USER {user!r} in diagnostics export"
if home and len(home) > 4:
    assert home not in txt, f"Unredacted HOME {home!r} in diagnostics export"
PY
    record_result "host-cli" "PASS"
}

# ==============================================================================
# 2. --user-tx: Real non-dry-run isolated user transactions
# ==============================================================================
run_user_tx() {
    echo "=== [user-tx] Real isolated non-dry-run user transactions ==="
    local iso="${WORK_DIR}/user-tx"
    mkdir -p "$iso/home" "$iso/cfg" "$iso/data" "$iso/cache" "$iso/state" \
             "$iso/user-prefix" "$iso/appimages" "$iso/applications" "$iso/logs" \
             "$iso/tar-v1/bin" "$iso/tar-v2/bin" "$iso/tar-pkgs/v1" "$iso/tar-pkgs/v2"
    local cfg="$iso/cfg/rpmx-config.toml"
    cat > "$cfg" <<'EOF'
[sources]
enabled = ["flatpak", "appimage", "tarball"]

[flatpak]
scope = "user"

[tarball]
scope = "user"

[appimage]
desktop_entry = true
EOF

    local tx_env=(
        env
        -u MOCK_BACKEND
        "HOME=${iso}/home"
        "XDG_CONFIG_HOME=${iso}/cfg"
        "XDG_DATA_HOME=${iso}/data"
        "XDG_CACHE_HOME=${iso}/cache"
        "XDG_STATE_HOME=${iso}/state"
        "FLATPAK_USER_DIR=${iso}/flatpak-user"
        "RPMX_OS_RELEASE=${FEDORA_OS_RELEASE}"
        "RPMX_CONFIG=${cfg}"
        "RPMX_USER_STATE_DB=${iso}/state/rpmx/state.db"
        "RPMX_USER_PREFIX=${iso}/user-prefix"
        "RPMX_APPIMAGE_DIR=${iso}/appimages"
        "RPMX_APPLICATIONS_DIR=${iso}/applications"
        "RPMX_LOG_DIR=${iso}/logs"
        "RPMX_OSTREE_BOOTED=0"
    )

    # --- A. Tarball v1 -> exec -> v2 -> rollback -> remove ---
    cat > "$iso/tar-v1/bin/demotool" <<'EOF'
#!/bin/sh
echo "tarball-v1"
EOF
    cat > "$iso/tar-v2/bin/demotool" <<'EOF'
#!/bin/sh
echo "tarball-v2"
EOF
    chmod +x "$iso/tar-v1/bin/demotool" "$iso/tar-v2/bin/demotool"
    tar -czf "$iso/tar-pkgs/v1/demotool.tar.gz" -C "$iso/tar-v1" .
    tar -czf "$iso/tar-pkgs/v2/demotool.tar.gz" -C "$iso/tar-v2" .
    local sha1 sha2
    sha1="$(sha256sum "$iso/tar-pkgs/v1/demotool.tar.gz" | awk '{print $1}')"
    sha2="$(sha256sum "$iso/tar-pkgs/v2/demotool.tar.gz" | awk '{print $1}')"

    local rc=0
    "${tx_env[@]}" "$RPMX_BIN" --output json --user install --from tarball --sha256 "$sha1" "$iso/tar-pkgs/v1/demotool.tar.gz" > "$iso/tb-plan.json" || rc=$?
    [[ "$rc" -eq 10 ]]
    validate_ndjson 10 "$iso/tb-plan.json"

    "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes install --from tarball --sha256 "$sha1" "$iso/tar-pkgs/v1/demotool.tar.gz" > "$iso/tb-v1.json"
    validate_ndjson 0 "$iso/tb-v1.json"
    [[ "$("${iso}/user-prefix/bin/demotool")" == "tarball-v1" ]]

    "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes install --from tarball --sha256 "$sha2" "$iso/tar-pkgs/v2/demotool.tar.gz" > "$iso/tb-v2.json"
    validate_ndjson 0 "$iso/tb-v2.json"
    [[ "$("${iso}/user-prefix/bin/demotool")" == "tarball-v2" ]]

    "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes rollback --from tarball > "$iso/tb-rb.json"
    validate_ndjson 0 "$iso/tb-rb.json"
    [[ "$("${iso}/user-prefix/bin/demotool")" == "tarball-v1" ]]

    "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes remove --from tarball demotool > "$iso/tb-rm.json"
    validate_ndjson 0 "$iso/tb-rm.json"
    [[ ! -e "${iso}/user-prefix/bin/demotool" ]]
    record_result "user-tx:tarball" "PASS"

    # --- B. Flatpak --user local OSTree repo ---
    if command -v flatpak >/dev/null 2>&1 && command -v ostree >/dev/null 2>&1; then
        local runtime_ref
        runtime_ref="$(flatpak list --runtime --columns=application,arch,branch | awk '$1=="org.freedesktop.Platform"{print $1"/"$2"/"$3; exit}')"
        if [[ -z "$runtime_ref" ]]; then
            runtime_ref="$(flatpak list --runtime --columns=application,arch,branch | awk 'NR==1{print $1"/"$2"/"$3; exit}')"
        fi
        if [[ -n "$runtime_ref" ]]; then
            mkdir -p "$iso/fp-repo" "$iso/fp-app/files/bin" "$iso/fp-app/export/share/metainfo"
            ostree --repo="$iso/fp-repo" init --mode=archive
            cat > "$iso/fp-app/files/bin/realdemo" <<'EOF'
#!/bin/sh
echo "flatpak-v1"
EOF
            chmod +x "$iso/fp-app/files/bin/realdemo"
            cat > "$iso/fp-app/metadata" <<EOF
[Application]
name=org.rpmx.RealWorldDemo
runtime=${runtime_ref}
command=realdemo
EOF
            flatpak build-export "$iso/fp-repo" "$iso/fp-app" stable >/dev/null
            "${tx_env[@]}" flatpak --user remote-add --no-gpg-verify rpmx-local "file://${iso}/fp-repo"

            "${tx_env[@]}" "$RPMX_BIN" --output json sources list --from flatpak > "$iso/fp-src.json"
            validate_ndjson 0 "$iso/fp-src.json"
            grep -q 'rpmx-local' "$iso/fp-src.json"

            # Install v1 via rpmx
            "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes install --from flatpak org.rpmx.RealWorldDemo > "$iso/fp-in.json"
            validate_ndjson 0 "$iso/fp-in.json"

            "${tx_env[@]}" "$RPMX_BIN" --output json list --installed > "$iso/fp-list.json"
            validate_ndjson 0 "$iso/fp-list.json"
            grep -q 'org.rpmx.RealWorldDemo' "$iso/fp-list.json"

            # Export v2 and update via rpmx
            cat > "$iso/fp-app/files/bin/realdemo" <<'EOF'
#!/bin/sh
echo "flatpak-v2"
EOF
            chmod +x "$iso/fp-app/files/bin/realdemo"
            flatpak build-export "$iso/fp-repo" "$iso/fp-app" stable >/dev/null
            "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes update --from flatpak org.rpmx.RealWorldDemo > "$iso/fp-up.json"
            validate_ndjson 0 "$iso/fp-up.json"

            # Remove via rpmx
            "${tx_env[@]}" "$RPMX_BIN" --output json --user --yes remove --from flatpak org.rpmx.RealWorldDemo > "$iso/fp-rm.json"
            validate_ndjson 0 "$iso/fp-rm.json"
            record_result "user-tx:flatpak" "PASS"
        else
            record_result "user-tx:flatpak" "SKIP(no-runtime)"
        fi
    else
        record_result "user-tx:flatpak" "SKIP(no-ostree)"
    fi

    # --- C. AppImage install -> list -> remove ---
    cat > "$iso/RealWorldApp-1.0.AppImage" <<'EOF'
#!/bin/sh
echo "appimage-ok"
EOF
    chmod +x "$iso/RealWorldApp-1.0.AppImage"
    "${tx_env[@]}" "$RPMX_BIN" --output json --yes install --from appimage "$iso/RealWorldApp-1.0.AppImage" > "$iso/ai-in.json"
    validate_ndjson 0 "$iso/ai-in.json"
    "${tx_env[@]}" "$RPMX_BIN" --output json list --installed > "$iso/ai-list.json"
    validate_ndjson 0 "$iso/ai-list.json"
    grep -q 'RealWorldApp-1.0' "$iso/ai-list.json"
    "${tx_env[@]}" "$RPMX_BIN" --output json --yes remove --from appimage RealWorldApp-1.0 > "$iso/ai-rm.json"
    validate_ndjson 0 "$iso/ai-rm.json"
    record_result "user-tx:appimage" "PASS"
}

# ==============================================================================
# 3. --container: Ephemeral Podman Fedora + openSUSE Tumbleweed verification
# ==============================================================================
run_container() {
    echo "=== [container] Real Podman Fedora (polkitd/pkexec/dnf5) & openSUSE Tumbleweed (zypper) ==="
    if ! command -v podman >/dev/null 2>&1; then
        echo "error: podman is required for --container mode" >&2
        return 1
    fi

    # 3A: Fedora polkitd + pkexec + dnf5 + 0o555 DB
    bash "${REPO_ROOT}/scripts/verification/verify-pkexec-container.sh" "$RPMX_BIN"
    record_result "container:fedora" "PASS"

    # 3B: openSUSE Tumbleweed real zypper install/list/remove + unsigned RPM -> exit 13
    podman run --rm \
        --security-opt label=disable \
        -v "${RPMX_BIN}:/mnt/rpmx-bin:ro" \
        registry.opensuse.org/opensuse/tumbleweed:latest \
        bash -euo pipefail -c '
            zypper --non-interactive refresh
            zypper --non-interactive install -y --no-recommends rpm-build

            /mnt/rpmx-bin --output json detect > /tmp/tw-detect.json
            grep -q "\"id\":\"opensuse-tumbleweed\"" /tmp/tw-detect.json
            grep -q "\"package_manager\":\"zypper\"" /tmp/tw-detect.json

            /mnt/rpmx-bin --output json search --from native tree > /tmp/tw-search.json
            grep -q "\"name\":\"tree\"" /tmp/tw-search.json
            grep -q "\"verified\":true" /tmp/tw-search.json

            rc=0
            /mnt/rpmx-bin --output json install --from native tree > /tmp/tw-plan.json || rc=$?
            [[ "$rc" -eq 10 ]]

            /mnt/rpmx-bin --output json --yes install --from native tree > /tmp/tw-in.json
            rpm -q tree

            /mnt/rpmx-bin --output json list --installed > /tmp/tw-list.json
            grep -q "\"name\":\"tree\"" /tmp/tw-list.json

            /mnt/rpmx-bin --output json --yes remove --from native tree > /tmp/tw-rm.json
            ! rpm -q tree

            # Unsigned dummy RPM install must fail with exit 13 (BACKEND_ERROR)
            mkdir -p /tmp/rpmbuild/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
            cat << "SPEC" > /tmp/rpmbuild/SPECS/rpmx-unsigned-test.spec
Name:           rpmx-unsigned-test
Version:        1.0
Release:        1
Summary:        Unsigned dummy RPM for zypper signature test
License:        MIT
BuildArch:      noarch
%description
Unsigned dummy package.
%install
mkdir -p %{buildroot}/usr/share/rpmx-unsigned-test
echo test > %{buildroot}/usr/share/rpmx-unsigned-test/marker
%files
/usr/share/rpmx-unsigned-test/marker
SPEC
            rpmbuild -bb --define "_topdir /tmp/rpmbuild" /tmp/rpmbuild/SPECS/rpmx-unsigned-test.spec >/dev/null
            UNSIGNED_RPM="$(find /tmp/rpmbuild/RPMS -name "*.rpm" | head -n 1)"
            rc_u=0
            /mnt/rpmx-bin --output json --yes install "$UNSIGNED_RPM" > /tmp/tw-unsigned.json || rc_u=$?
            echo "Unsigned RPM install exit: $rc_u"
            [[ "$rc_u" -eq 13 ]]
        '
    record_result "container:tw" "PASS"
}

# ==============================================================================
# 4. --gui-mcp: Live rpmx-gui inspection via LD_PRELOAD + gtk-mcp
# ==============================================================================
run_gui_mcp() {
    echo "=== [gui-mcp] Live rpmx-gui inspection & PNG capture via LD_PRELOAD + gtk-mcp ==="
    if ! command -v gcc >/dev/null 2>&1 || ! command -v gtk-mcp >/dev/null 2>&1; then
        echo "error: gcc and gtk-mcp are required for --gui-mcp" >&2
        return 1
    fi
    local capi_lib="${GTK_MCP_CAPI_LIB:-${HOME}/.local/lib/libgtk_mcp_agent_capi.so}"
    if [[ ! -f "$capi_lib" ]]; then
        echo "error: libgtk_mcp_agent_capi.so not found at $capi_lib" >&2
        return 1
    fi

    local preload_so="${WORK_DIR}/libgtk_mcp_preload.so"
    gcc -Wall -Wextra -Werror -shared -fPIC -O2 \
        "${REPO_ROOT}/scripts/e2e/gtk_mcp_preload.c" -ldl -o "$preload_so"

    # Never set GTK_MCP_DIR (108-byte sun_path limit)
    unset GTK_MCP_DIR

    # Fallback to broadwayd if no graphical display is available
    local gui_disp_env=()
    if [[ -z "${DISPLAY:-}" ]] && [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
        local bw_bin=""
        if command -v gtk4-broadwayd >/dev/null 2>&1; then
            bw_bin="gtk4-broadwayd"
        elif command -v broadwayd >/dev/null 2>&1; then
            bw_bin="broadwayd"
        else
            echo "error: no DISPLAY/WAYLAND_DISPLAY and no broadwayd available" >&2
            return 1
        fi
        local cand bw_disp=""
        for cand in 21 22 23 24 25; do
            "$bw_bin" ":$cand" >/dev/null 2>&1 &
            BW_PID=$!
            sleep 0.25
            if kill -0 "$BW_PID" 2>/dev/null; then
                bw_disp=":$cand"
                break
            fi
            wait "$BW_PID" 2>/dev/null || true
            BW_PID=""
        done
        if [[ -z "$bw_disp" ]]; then
            echo "error: failed to start $bw_bin" >&2
            return 1
        fi
        gui_disp_env=("GDK_BACKEND=broadway" "BROADWAY_DISPLAY=${bw_disp}")
    fi

    local gui_iso="${WORK_DIR}/gui-mcp"
    mkdir -p "$gui_iso/cache" "$gui_iso/state" "$gui_iso/logs"
    local gui_cfg="${gui_iso}/config.toml"
    local offline_val="false"
    local enabled_sources='["native", "flatpak", "appimage", "tarball", "cargo-binstall"]'
    if [[ "$OFFLINE" -eq 1 ]]; then
        offline_val="true"
        enabled_sources='["native", "flatpak", "appimage", "tarball"]'
    fi
    cat > "$gui_cfg" <<EOF
[sources]
enabled = ${enabled_sources}

[behavior]
offline = ${offline_val}

[ui]
theme = "system"
EOF

    local gui_args=("--tab" "dashboard")
    [[ "$OFFLINE" -eq 1 ]] && gui_args+=("--offline")

    env -u GTK_MCP_DIR \
        "${gui_disp_env[@]}" \
        "RPMX_CLI_BIN=${RPMX_BIN}" \
        "RPMX_OS_RELEASE=${FEDORA_OS_RELEASE}" \
        "RPMX_CONFIG=${gui_cfg}" \
        "RPMX_USER_STATE_DB=${gui_iso}/state/state.db" \
        "RPMX_LOG_DIR=${gui_iso}/logs" \
        "XDG_CACHE_HOME=${gui_iso}/cache" \
        "GSK_RENDERER=${GSK_RENDERER:-cairo}" \
        "GTK_A11Y=atspi" \
        "GTK_MCP_CAPI_LIB=${capi_lib}" \
        "LD_PRELOAD=${preload_so}" \
        "$RPMX_GUI_BIN" "${gui_args[@]}" >"${gui_iso}/gui.stdout" 2>"${gui_iso}/gui.stderr" &
    GUI_PID=$!

    local verify_args=(
        --pid "$GUI_PID"
        --rpmx-gui-bin "$RPMX_GUI_BIN"
        --artifacts-dir "${ARTIFACTS_DIR}/gui-mcp"
        --preset-check
    )
    [[ "$OFFLINE" -eq 1 ]] && verify_args+=(--offline)
    [[ "$SKIP_PENDING" -eq 1 ]] && verify_args+=(--skip-pending)

    python3 "${REPO_ROOT}/tests/e2e/runners/verify_gui_mcp.py" "${verify_args[@]}"

    if kill -0 "$GUI_PID" 2>/dev/null; then
        kill "$GUI_PID" 2>/dev/null || true
        wait "$GUI_PID" 2>/dev/null || true
    fi
    GUI_PID=""
    record_result "gui-mcp" "PASS"
}

# ==============================================================================
# 5. --e2e-tiers: Tiers 1-4 + self-test
# ==============================================================================
run_e2e_tiers() {
    echo "=== [e2e-tiers] Running E2E self-tests and Tiers 1-4 ==="
    bash "${REPO_ROOT}/scripts/e2e/run-e2e-suite.sh" --self-test -v
    if [[ "$SKIP_PENDING" -eq 1 ]]; then
        RPMX_E2E_SKIP_PENDING=1 bash "${REPO_ROOT}/scripts/e2e/run-e2e-suite.sh" --tier all -v
    else
        bash "${REPO_ROOT}/scripts/e2e/run-e2e-suite.sh" --tier all -v
    fi
    record_result "e2e-tiers" "PASS"
}

if [[ "$RUN_HOST_CLI" -eq 1 ]]; then run_host_cli; fi
if [[ "$RUN_USER_TX" -eq 1 ]]; then run_user_tx; fi
if [[ "$RUN_CONTAINER" -eq 1 ]]; then run_container; fi
if [[ "$RUN_GUI_MCP" -eq 1 ]]; then run_gui_mcp; fi
if [[ "$RUN_E2E_TIERS" -eq 1 ]]; then run_e2e_tiers; fi

echo ""
echo "=== Real-World Verification Summary ==="
cat "$RESULTS_LOG"
if [[ "$USER_ARTIFACTS" -eq 1 ]] || [[ "$KEEP_ARTIFACTS" -eq 1 ]]; then
    echo "Artifacts directory: ${ARTIFACTS_DIR}"
fi
