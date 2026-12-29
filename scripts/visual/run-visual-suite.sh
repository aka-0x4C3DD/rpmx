#!/usr/bin/env bash
# Multi-DE, multi-compositor, software vs. hardware GPU visual regression runner.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

TIER="per-commit"
OUT_DIR=""
BASELINES_DIR="${REPO_ROOT}/tests/visual/baselines"
SUITE="auto"
UPDATE_BASELINES=0
UPDATE_GPU_BASELINES=0
ALWAYS_DIFF=0
USE_CONTAINERS=1
ALLOW_HW_GPU=1
IN_CONTAINER="none"

usage() {
    cat <<'EOF'
Usage: scripts/visual/run-visual-suite.sh [OPTIONS]

Options:
  --tier <per-commit|pr|nightly|release>  Visual verification tier (default: per-commit)
  --out-dir <DIR>                         Output directory (default: target/visual-artifacts/<tier>)
  --baselines-dir <DIR>                   Baselines root (default: tests/visual/baselines)
  --suite <auto|core|fedora43|gpu>        Baseline suite name (default: auto)
  --update-baselines                      Capture/update approved software baselines
  --update-gpu-baselines                  Also capture/update approved GPU (gl/vulkan) baselines
  --always-diff                           Generate diff & side-by-side PNGs even on pass
  --no-containers                         Do not use Podman QA containers for absent compositors
  --no-hardware-gpu                       Skip hardware /dev/dri GPU probes (mark untested)
  --in-container <none|opensuse|fedora>   Re-exec the entire suite inside a Podman QA container
  -h, --help                              Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --tier)
            TIER="${2:?--tier requires a value}"
            shift 2
            ;;
        --out-dir)
            OUT_DIR="${2:?--out-dir requires a value}"
            shift 2
            ;;
        --baselines-dir)
            BASELINES_DIR="${2:?--baselines-dir requires a value}"
            shift 2
            ;;
        --suite)
            SUITE="${2:?--suite requires a value}"
            shift 2
            ;;
        --update-baselines)
            UPDATE_BASELINES=1
            shift
            ;;
        --update-gpu-baselines)
            UPDATE_GPU_BASELINES=1
            shift
            ;;
        --always-diff)
            ALWAYS_DIFF=1
            shift
            ;;
        --no-containers)
            USE_CONTAINERS=0
            shift
            ;;
        --no-hardware-gpu)
            ALLOW_HW_GPU=0
            shift
            ;;
        --in-container)
            IN_CONTAINER="${2:?--in-container requires a value}"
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

case "$TIER" in
    per-commit|pr|nightly|release) ;;
    *)
        echo "error: invalid --tier '$TIER'" >&2
        exit 2
        ;;
esac

if [[ -z "$OUT_DIR" ]]; then
    OUT_DIR="${REPO_ROOT}/target/visual-artifacts/${TIER}"
fi
mkdir -p "$OUT_DIR"

detect_runner_type() {
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        if [[ -c /dev/dri/renderD128 ]] && [[ -r /dev/dri/renderD128 ]]; then
            echo "ci-runner-gpu"
        else
            echo "github-hosted-no-gpu"
        fi
    elif [[ -f /run/.containerenv ]] || [[ -f /.dockerenv ]]; then
        echo "podman-container"
    else
        echo "local-host"
    fi
}

detect_suite() {
    if [[ "$SUITE" != "auto" ]]; then
        echo "$SUITE"
        return
    fi
    if [[ -r /etc/os-release ]] && grep -qi '^ID=fedora' /etc/os-release; then
        echo "fedora43"
        return
    fi
    local adw_ver=""
    if command -v pkg-config >/dev/null 2>&1; then
        adw_ver="$(pkg-config --modversion libadwaita-1 2>/dev/null || true)"
    fi
    case "$adw_ver" in
        1.8.*) echo "fedora43" ;;
        *) echo "core" ;;
    esac
}

scenarios_for_tier() {
    local t="$1"
    local -a sc=(
        dashboard-light-1280x800
        dashboard-dark-1280x800
        dashboard-compact-320x700
        browse-light-1280x800
        installed-light-1280x800
    )
    if [[ "$t" = "pr" ]] || [[ "$t" = "nightly" ]] || [[ "$t" = "release" ]]; then
        sc+=(
            dashboard-light-1440x900
            installed-medium-920x800
            updates-dark-1280x800
            sources-light-1280x800
            activity-dark-1280x800
            dashboard-high-contrast-1280x800
            dashboard-catppuccin-vivid-dark-1280x800
            dashboard-scale-125-1280x800
            confirm-dark-1024x720
            prefs-dark-1024x720
        )
    fi
    if [[ "$t" = "nightly" ]] || [[ "$t" = "release" ]]; then
        sc+=(
            dashboard-light-1920x1080
            browse-dark-1920x1080
            installed-scale-150-1280x800
            dashboard-scale-200-1920x1080
            browse-compact-320x700
        )
    fi
    printf '%s\n' "${sc[@]}"
}

pick_qa_image() {
    local family="$1"
    local candidates=()
    if [[ "$family" = "fedora" ]]; then
        candidates=(
            "localhost/rpmx-fedora-qa:local"
            "ghcr.io/aka-0x4c3dd/rpmx-fedora-qa:main"
        )
    else
        candidates=(
            "localhost/rpmx-opensuse-qa:local"
            "ghcr.io/aka-0x4c3dd/rpmx-opensuse-qa:main"
        )
    fi
    local img
    for img in "${candidates[@]}"; do
        if podman image exists "$img" 2>/dev/null; then
            echo "$img"
            return 0
        fi
    done
    for img in "${candidates[@]}"; do
        if [[ "$img" != localhost/* ]] && podman pull "$img" >/dev/null 2>&1; then
            echo "$img"
            return 0
        fi
    done
    return 1
}

if [[ "$IN_CONTAINER" != "none" ]]; then
    if ! command -v podman >/dev/null 2>&1; then
        echo "error: --in-container requested but podman is not installed" >&2
        exit 2
    fi
    qa_img="$(pick_qa_image "$IN_CONTAINER" || true)"
    if [[ -z "$qa_img" ]]; then
        echo "error: no QA container image available for '$IN_CONTAINER'" >&2
        exit 1
    fi
    mkdir -p "$OUT_DIR"
    chmod 777 "$OUT_DIR"
    cargo_reg="${CARGO_HOME:-${HOME}/.cargo}/registry"
    podman_args=(--rm --userns=keep-id -v "${REPO_ROOT}:/work:ro" -v "${OUT_DIR}:/out")
    if [[ -d "$cargo_reg" ]]; then
        podman_args+=(-v "${cargo_reg}:/cargo/registry:ro")
    fi
    if [[ "$UPDATE_BASELINES" -eq 1 ]] || [[ "$UPDATE_GPU_BASELINES" -eq 1 ]]; then
        podman_args+=(-v "${BASELINES_DIR}:/baselines")
    fi
    fwd_args=(--tier "$TIER" --out-dir /out --no-containers)
    [[ "$SUITE" != "auto" ]] && fwd_args+=(--suite "$SUITE")
    [[ "$ALWAYS_DIFF" -eq 1 ]] && fwd_args+=(--always-diff)
    [[ "$ALLOW_HW_GPU" -eq 0 ]] && fwd_args+=(--no-hardware-gpu)
    if [[ "$UPDATE_BASELINES" -eq 1 ]]; then
        fwd_args+=(--update-baselines --baselines-dir /baselines)
    fi
    if [[ "$UPDATE_GPU_BASELINES" -eq 1 ]]; then
        fwd_args+=(--update-gpu-baselines --baselines-dir /baselines)
    fi
    exec podman run "${podman_args[@]}" -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/tmp/rpmx-vis-target "$qa_img" \
        sh -eu -c '
            mkdir -p /tmp/rpmx-src
            tar -C /work --exclude=target --exclude=.git --exclude=graphify-out -cf - . | tar -C /tmp/rpmx-src -xf -
            cd /tmp/rpmx-src
            exec bash scripts/visual/run-visual-suite.sh "$@"
        ' _ "${fwd_args[@]}"
fi

cd "$REPO_ROOT"
RUNNER_TYPE="$(detect_runner_type)"
ACTIVE_SUITE="$(detect_suite)"
SCENARIOS=()
while IFS= read -r line; do
    SCENARIOS+=("$line")
done < <(scenarios_for_tier "$TIER")

echo "[visual] tier=$TIER suite=$ACTIVE_SUITE runner=$RUNNER_TYPE scenarios=${#SCENARIOS[@]} out=$OUT_DIR"

# Build gtk_widgets test binary once and reuse across all compositors/renderers.
CARGO_OFFLINE_FLAG=()
if [[ -d "${CARGO_HOME:-${HOME}/.cargo}/registry" ]] || [[ -d "/cargo/registry" ]]; then
    if [[ "$RUNNER_TYPE" = "podman-container" ]]; then
        CARGO_OFFLINE_FLAG=(--offline)
    fi
fi
GTK_WIDGETS_BIN="$(
    cargo test "${CARGO_OFFLINE_FLAG[@]}" -p rpmx-gui --features gtk --test gtk_widgets --no-run --message-format=json \
        | python3 -c 'import json,sys; [print(d["executable"]) for l in sys.stdin if l.lstrip().startswith("{") for d in [json.loads(l)] if d.get("target",{}).get("name")=="gtk_widgets" and d.get("executable")]' \
        | tail -n 1
)"
if [[ -z "$GTK_WIDGETS_BIN" ]] || [[ ! -x "$GTK_WIDGETS_BIN" ]]; then
    echo "error: failed to locate compiled gtk_widgets binary" >&2
    exit 1
fi
echo "[visual] using binary: $GTK_WIDGETS_BIN"

MATRIX_NDJSON="$(mktemp "${TMPDIR:-/tmp}/rpmx-matrix-cells.XXXXXX.ndjson")"
trap 'rm -f "$MATRIX_NDJSON"' EXIT

record_cell() {
    local id="$1" compositor="$2" de="$3" display_srv="$4" renderer="$5" gpu_mode="$6" status="$7" reason="$8" art_path="$9" rep_path="${10}" dur="${11}" runner="${12:-$RUNNER_TYPE}"
    python3 - "$MATRIX_NDJSON" \
        "$id" "$TIER" "$compositor" "$de" "$display_srv" "$renderer" "$gpu_mode" "$runner" "$status" "$reason" "$art_path" "$rep_path" "$dur" <<'PY'
import json, sys
out_file = sys.argv[1]
row = {
    "id": sys.argv[2],
    "tier": sys.argv[3],
    "compositor": sys.argv[4],
    "de": sys.argv[5],
    "display_server": sys.argv[6],
    "renderer": sys.argv[7],
    "gpu_mode": sys.argv[8],
    "runner_type": sys.argv[9],
    "status": sys.argv[10],
    "reason": sys.argv[11],
    "artifact_path": sys.argv[12] or None,
    "report_path": sys.argv[13] or None,
    "duration_sec": round(float(sys.argv[14]), 2),
}
with open(out_file, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(row) + "\n")
PY
}

compare_captured_shots() {
    local baseline_suite="$1" actual_dir="$2" cmp_out="$3" renderer="$4"
    shift 4
    local -a expected=("$@")
    local -a cmp_args=(
        --baseline-dir "${BASELINES_DIR}/${baseline_suite}"
        --actual-dir "$actual_dir"
        --out-dir "$cmp_out"
        --renderer "$renderer"
        --tier "$TIER"
        --expected-scenarios "${expected[@]}"
    )
    if [[ "$ALWAYS_DIFF" -eq 1 ]]; then
        cmp_args+=(--always-diff)
    fi
    python3 "${SCRIPT_DIR}/compare-visual.py" "${cmp_args[@]}"
}

run_mutter_capture() {
    local id="$1" renderer="$2" gpu_mode="$3" baseline_suite="$4" tier_arg="$5" extra_env_cmd="$6"
    local cell_out="${OUT_DIR}/${id}"
    local shots_dir="${cell_out}/shots"
    local cmp_out="${cell_out}/compare"
    mkdir -p "$shots_dir" "$cmp_out"
    local t0 t1 dur rc=0
    t0="$(date +%s)"

    local -a expected=()
    while IFS= read -r line; do
        expected+=("$line")
    done < <(scenarios_for_tier "$tier_arg")

    local -a env_prefix=()
    if [[ -n "$extra_env_cmd" ]] && [[ "$extra_env_cmd" != "true" ]]; then
        env_prefix=(env "$extra_env_cmd")
    fi

    if "${env_prefix[@]}" \
        env GSK_RENDERER="$renderer" \
        RPMX_VIRTUAL_MONITOR=1920x1080 \
        RPMX_WAYLAND_SCALING_CSS=0 \
        RPMX_SHOTS_DIR="$shots_dir" \
        RPMX_VISUAL_TIER="$tier_arg" \
        RPMX_VISUAL_ONLY=1 \
        RPMX_VISUAL_STRICT=1 \
        sh "${REPO_ROOT}/scripts/e2e/test-wayland.sh" "$GTK_WIDGETS_BIN" >"${cell_out}/run.log" 2>&1; then
        if [[ "$baseline_suite" = "$ACTIVE_SUITE" ]] && [[ "$UPDATE_BASELINES" -eq 1 ]]; then
            mkdir -p "${BASELINES_DIR}/${baseline_suite}"
            cp -f "${shots_dir}"/*.png "${BASELINES_DIR}/${baseline_suite}/"
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "mutter" "GNOME" "wayland" "$renderer" "$gpu_mode" "passed" "Updated ${#expected[@]} approved baselines in ${baseline_suite}" "$shots_dir" "" "$dur"
            return 0
        fi
        if [[ "$baseline_suite" = "gpu" ]] && [[ "$UPDATE_GPU_BASELINES" -eq 1 ]]; then
            mkdir -p "${BASELINES_DIR}/gpu"
            cp -f "${shots_dir}"/*.png "${BASELINES_DIR}/gpu/"
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "mutter" "GNOME" "wayland" "$renderer" "$gpu_mode" "passed" "Updated ${#expected[@]} approved GPU baselines" "$shots_dir" "" "$dur"
            return 0
        fi
        if compare_captured_shots "$baseline_suite" "$shots_dir" "$cmp_out" "$renderer" "${expected[@]}"; then
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "mutter" "GNOME" "wayland" "$renderer" "$gpu_mode" "passed" "Visual diff passed (${#expected[@]} scenarios)" "$shots_dir" "${cmp_out}/visual-report.json" "$dur"
            return 0
        else
            rc=$?
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "mutter" "GNOME" "wayland" "$renderer" "$gpu_mode" "failed" "Visual diff exceeded threshold (exit $rc)" "${cmp_out}/diffs" "${cmp_out}/visual-report.json" "$dur"
            return 1
        fi
    else
        rc=$?
        t1="$(date +%s)"; dur="$((t1 - t0))"
        record_cell "$id" "mutter" "GNOME" "wayland" "$renderer" "$gpu_mode" "failed" "Render/widget run failed (exit $rc)" "${cell_out}/run.log" "" "$dur"
        return 1
    fi
}

run_local_or_container_compositor() {
    local id="$1" compositor="$2" de="$3" display_srv="$4" tier_arg="$5"
    local cell_out="${OUT_DIR}/${id}"
    mkdir -p "$cell_out"
    local t0 t1 dur rc=0
    t0="$(date +%s)"

    run_inside_host_comp() {
        local comp="$1"
        local rt
        rt="$(mktemp -d)"
        case "$comp" in
            xvfb)
                if command -v xvfb-run >/dev/null 2>&1; then
                    dbus-run-session -- xvfb-run -a -s "-screen 0 1920x1080x24" env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=x11 GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$tier_arg" "$GTK_WIDGETS_BIN"
                else
                    rm -rf "$rt"; return 127
                fi
                ;;
            weston)
                env XDG_RUNTIME_DIR="$rt" weston --backend=headless-backend.so --width=1920 --height=1080 --idle-time=0 >"${cell_out}/weston.log" 2>&1 &
                local wpid=$! wsock=""
                for _ in $(seq 1 30); do
                    wsock="$(find "$rt" -maxdepth 1 -name 'wayland-*' ! -name '*.lock' 2>/dev/null | head -n 1 || true)"
                    [[ -n "$wsock" ]] && break
                    sleep 0.2
                done
                if [[ -z "$wsock" ]]; then
                    kill "$wpid" 2>/dev/null || true; rm -rf "$rt"; return 1
                fi
                dbus-run-session -- env XDG_RUNTIME_DIR="$rt" WAYLAND_DISPLAY="$(basename "$wsock")" RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$tier_arg" "$GTK_WIDGETS_BIN" || rc=$?
                kill "$wpid" 2>/dev/null || true; wait "$wpid" 2>/dev/null || true
                rm -rf "$rt"
                return "$rc"
                ;;
            cage)
                dbus-run-session -- env XDG_RUNTIME_DIR="$rt" WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman cage -- env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$tier_arg" "$GTK_WIDGETS_BIN" || rc=$?
                rm -rf "$rt"
                return "$rc"
                ;;
            kwin_wayland)
                cp /usr/bin/kwin_wayland /tmp/rpmx-kwin_wayland
                chmod 755 /tmp/rpmx-kwin_wayland
                dbus-run-session -- env XDG_RUNTIME_DIR="$rt" LIBGL_ALWAYS_SOFTWARE=1 QT_QPA_PLATFORM=wayland /tmp/rpmx-kwin_wayland --virtual --width 1920 --height 1080 --no-lockscreen --exit-with-session "env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER=$tier_arg $GTK_WIDGETS_BIN" || rc=$?
                rm -rf "$rt" /tmp/rpmx-kwin_wayland
                return "$rc"
                ;;
        esac
        rm -rf "$rt"
    }

    local bin_check="$compositor"
    local has_local_bin=0
    if [[ "$compositor" = "xvfb" ]]; then
        if command -v xvfb-run >/dev/null 2>&1; then
            has_local_bin=1
        fi
    elif command -v "$bin_check" >/dev/null 2>&1; then
        has_local_bin=1
    fi
    if [[ "$has_local_bin" -eq 1 ]]; then
        if run_inside_host_comp "$compositor" >"${cell_out}/run.log" 2>&1; then
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "passed" "Verified live ${compositor} (${tier_arg})" "${cell_out}/run.log" "" "$dur"
            return 0
        else
            rc=$?
            t1="$(date +%s)"; dur="$((t1 - t0))"
            record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "failed" "${compositor} run failed (exit $rc)" "${cell_out}/run.log" "" "$dur"
            return 1
        fi
    fi

    if [[ "$USE_CONTAINERS" -eq 0 ]] || ! command -v podman >/dev/null 2>&1; then
        t1="$(date +%s)"; dur="$((t1 - t0))"
        record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "untested" "${compositor} absent on host and container execution disabled/unavailable" "" "" "$dur"
        return 0
    fi

    local qa_img=""
    qa_img="$(pick_qa_image opensuse || pick_qa_image fedora || true)"
    if [[ -z "$qa_img" ]]; then
        t1="$(date +%s)"; dur="$((t1 - t0))"
        record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "untested" "No Podman QA container image available for ${compositor}" "" "" "$dur"
        return 0
    fi

    local cargo_reg="${CARGO_HOME:-${HOME}/.cargo}/registry"
    local -a pod_args=(--rm --userns=keep-id -v "${REPO_ROOT}:/work:ro")
    [[ -d "$cargo_reg" ]] && pod_args+=(-v "${cargo_reg}:/cargo/registry:ro")
    local cache_vol="${OUT_DIR}/.container-target"
    mkdir -p "$cache_vol"
    pod_args+=(-v "${cache_vol}:/t-comp")

    if podman run "${pod_args[@]}" -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/t-comp "$qa_img" sh -eu -c '
        COMP="$1"; TIER_ARG="$2"
        mkdir -p /tmp/src
        tar -C /work --exclude=target --exclude=.git --exclude=graphify-out -cf - . | tar -C /tmp/src -xf -
        cd /tmp/src
        BIN=$(cargo test --offline -p rpmx-gui --features gtk --test gtk_widgets --no-run --message-format=json | python3 -c "import json,sys; [print(d[\"executable\"]) for l in sys.stdin if l.lstrip().startswith(\"{\") for d in [json.loads(l)] if d.get(\"target\",{}).get(\"name\")==\"gtk_widgets\" and d.get(\"executable\")]" | tail -n 1)
        RT=$(mktemp -d)
        trap "rm -rf \"$RT\"" EXIT
        case "$COMP" in
            xvfb)
                if command -v xvfb-run >/dev/null 2>&1; then
                    dbus-run-session -- xvfb-run -a -s "-screen 0 1920x1080x24" env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=x11 GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$TIER_ARG" "$BIN"
                else
                    Xvfb :99 -screen 0 1920x1080x24 >/tmp/xvfb.log 2>&1 &
                    XPID=$!
                    sleep 0.5
                    dbus-run-session -- env DISPLAY=:99 RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=x11 GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$TIER_ARG" "$BIN"
                    kill "$XPID" 2>/dev/null || true
                fi
                ;;
            weston)
                env XDG_RUNTIME_DIR="$RT" weston --backend=headless-backend.so --width=1920 --height=1080 --idle-time=0 >/tmp/weston.log 2>&1 &
                WPID=$!
                for _ in $(seq 1 30); do
                    WSOCK=$(find "$RT" -maxdepth 1 -name "wayland-*" ! -name "*.lock" 2>/dev/null | head -n 1 || true)
                    [ -n "$WSOCK" ] && break
                    sleep 0.2
                done
                dbus-run-session -- env XDG_RUNTIME_DIR="$RT" WAYLAND_DISPLAY="$(basename "$WSOCK")" RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$TIER_ARG" "$BIN"
                kill "$WPID" 2>/dev/null || true; wait "$WPID" 2>/dev/null || true
                ;;
            cage)
                dbus-run-session -- env XDG_RUNTIME_DIR="$RT" WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman cage -- env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER="$TIER_ARG" "$BIN"
                ;;
            kwin_wayland)
                cp /usr/bin/kwin_wayland /tmp/kwin_wayland && chmod 755 /tmp/kwin_wayland
                dbus-run-session -- env XDG_RUNTIME_DIR="$RT" LIBGL_ALWAYS_SOFTWARE=1 QT_QPA_PLATFORM=wayland /tmp/kwin_wayland --virtual --width 1920 --height 1080 --no-lockscreen --exit-with-session "env RPMX_ISOLATED_DISPLAY=1 RPMX_REQUIRE_DISPLAY=1 GDK_BACKEND=wayland GSK_RENDERER=cairo RPMX_VISUAL_ONLY=1 RPMX_VISUAL_TIER=$TIER_ARG $BIN"
                ;;
        esac
    ' _ "$compositor" "$tier_arg" >"${cell_out}/run.log" 2>&1; then
        t1="$(date +%s)"; dur="$((t1 - t0))"
        record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "passed" "Verified ${compositor} inside ${qa_img}" "${cell_out}/run.log" "" "$dur" "podman-container"
        return 0
    else
        rc=$?
        t1="$(date +%s)"; dur="$((t1 - t0))"
        record_cell "$id" "$compositor" "$de" "$display_srv" "cairo" "software" "failed" "${compositor} failed inside ${qa_img} (exit $rc)" "${cell_out}/run.log" "" "$dur" "podman-container"
        return 1
    fi
}

FAILURES=0

# 1. Core Mutter Wayland software Cairo baseline check (every tier)
run_mutter_capture "mutter-wayland-cairo" "cairo" "software" "$ACTIVE_SUITE" "$TIER" "true" || FAILURES=$((FAILURES + 1))

# 2. Tier-specific additional compositors, software GL/Vulkan renderers, and hardware GPU probes
if [[ "$TIER" = "per-commit" ]]; then
    record_cell "mutter-wayland-hw-gl" "mutter" "GNOME" "wayland" "gl" "hardware" "untested" "Deferred on per-commit tier; runs on pr/nightly/release when /dev/dri/renderD* is present" "" "" "0"
    record_cell "mutter-wayland-hw-vulkan" "mutter" "GNOME" "wayland" "vulkan" "hardware" "untested" "Deferred on per-commit tier; runs on pr/nightly/release when /dev/dri/renderD* is present" "" "" "0"
else
    # Software GL (llvmpipe)
    run_mutter_capture "mutter-wayland-llvmpipe-gl" "gl" "software" "gpu" "per-commit" "LIBGL_ALWAYS_SOFTWARE=1" || FAILURES=$((FAILURES + 1))

    # Software Vulkan (lavapipe) on host if lvp_icd exists, else via Podman QA container
    lvp_icd=""
    for cand in /usr/share/vulkan/icd.d/lvp_icd.*.json; do
        [[ -f "$cand" ]] && { lvp_icd="$cand"; break; }
    done
    if [[ -n "$lvp_icd" ]]; then
        run_mutter_capture "mutter-wayland-lavapipe-vulkan" "vulkan" "software" "gpu" "per-commit" "VK_ICD_FILENAMES=$lvp_icd" || FAILURES=$((FAILURES + 1))
    elif [[ "$USE_CONTAINERS" -eq 1 ]] && command -v podman >/dev/null 2>&1 && qa_vk_img="$(pick_qa_image opensuse || pick_qa_image fedora || true)" && [[ -n "$qa_vk_img" ]]; then
        vk_out="${OUT_DIR}/mutter-wayland-lavapipe-vulkan"
        mkdir -p "${vk_out}/shots" "${vk_out}/compare"
        vk_t0="$(date +%s)"
        vk_cache="${OUT_DIR}/.container-target"
        mkdir -p "$vk_cache"
        cargo_reg="${CARGO_HOME:-${HOME}/.cargo}/registry"
        vk_pod=(--rm --userns=keep-id -v "${REPO_ROOT}:/work:ro" -v "${vk_out}/shots:/shots" -v "${vk_cache}:/t-comp")
        [[ -d "$cargo_reg" ]] && vk_pod+=(-v "${cargo_reg}:/cargo/registry:ro")
        if podman run "${vk_pod[@]}" -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/t-comp "$qa_vk_img" sh -eu -c '
            mkdir -p /tmp/src
            tar -C /work --exclude=target --exclude=.git --exclude=graphify-out -cf - . | tar -C /tmp/src -xf -
            cd /tmp/src
            BIN=$(cargo test --offline -p rpmx-gui --features gtk --test gtk_widgets --no-run --message-format=json | python3 -c "import json,sys; [print(d[\"executable\"]) for l in sys.stdin if l.lstrip().startswith(\"{\") for d in [json.loads(l)] if d.get(\"target\",{}).get(\"name\")==\"gtk_widgets\" and d.get(\"executable\")]" | tail -n 1)
            VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json GSK_RENDERER=vulkan RPMX_VIRTUAL_MONITOR=1920x1080 RPMX_WAYLAND_SCALING_CSS=0 RPMX_SHOTS_DIR=/shots RPMX_VISUAL_TIER=per-commit RPMX_VISUAL_ONLY=1 RPMX_VISUAL_STRICT=1 sh scripts/e2e/test-wayland.sh "$BIN"
        ' >"${vk_out}/run.log" 2>&1 && compare_captured_shots "gpu" "${vk_out}/shots" "${vk_out}/compare" "vulkan" dashboard-light-1280x800 dashboard-dark-1280x800 dashboard-compact-320x700 browse-light-1280x800 installed-light-1280x800; then
            vk_t1="$(date +%s)"
            record_cell "mutter-wayland-lavapipe-vulkan" "mutter" "GNOME" "wayland" "vulkan" "software" "passed" "Verified software lavapipe inside ${qa_vk_img}" "${vk_out}/shots" "${vk_out}/compare/visual-report.json" "$((vk_t1 - vk_t0))" "podman-container"
        else
            vk_t1="$(date +%s)"
            record_cell "mutter-wayland-lavapipe-vulkan" "mutter" "GNOME" "wayland" "vulkan" "software" "failed" "Software lavapipe failed inside ${qa_vk_img}" "${vk_out}/run.log" "${vk_out}/compare/visual-report.json" "$((vk_t1 - vk_t0))" "podman-container"
            FAILURES=$((FAILURES + 1))
        fi
    else
        record_cell "mutter-wayland-lavapipe-vulkan" "mutter" "GNOME" "wayland" "vulkan" "software" "untested" "Mesa lavapipe lvp_icd JSON absent on current runner and container execution disabled/unavailable" "" "" "0"
    fi

    # X11 (Xvfb), KDE Plasma (kwin_wayland), Weston, and Cage
    run_local_or_container_compositor "xvfb-x11-cairo" "xvfb" "X11/Xvfb" "x11" "per-commit" || FAILURES=$((FAILURES + 1))
    run_local_or_container_compositor "kwin-wayland-cairo" "kwin_wayland" "KDE Plasma" "wayland" "per-commit" || FAILURES=$((FAILURES + 1))
    run_local_or_container_compositor "weston-wayland-cairo" "weston" "Weston" "wayland" "per-commit" || FAILURES=$((FAILURES + 1))
    if [[ "$TIER" = "nightly" ]] || [[ "$TIER" = "release" ]]; then
        run_local_or_container_compositor "cage-wayland-cairo" "cage" "Cage/wlroots" "wayland" "per-commit" || FAILURES=$((FAILURES + 1))
    fi

    # Hardware-accelerated GPU probes (/dev/dri/renderD128) — NEVER silently skipped or marked passed without hardware
    if [[ "$ALLOW_HW_GPU" -eq 1 ]] && [[ -c /dev/dri/renderD128 ]] && [[ -r /dev/dri/renderD128 ]]; then
        hw_tier="per-commit"
        [[ "$TIER" = "nightly" ]] || [[ "$TIER" = "release" ]] && hw_tier="$TIER"
        run_mutter_capture "mutter-wayland-hw-gl" "gl" "hardware" "gpu" "$hw_tier" "true" || FAILURES=$((FAILURES + 1))
        run_mutter_capture "mutter-wayland-hw-vulkan" "vulkan" "hardware" "gpu" "$hw_tier" "true" || FAILURES=$((FAILURES + 1))
    else
        hw_reason="No /dev/dri/renderD* hardware GPU device on runner"
        [[ "$ALLOW_HW_GPU" -eq 0 ]] && hw_reason="Hardware GPU probes disabled via --no-hardware-gpu"
        record_cell "mutter-wayland-hw-gl" "mutter" "GNOME" "wayland" "gl" "hardware" "untested" "$hw_reason" "" "" "0"
        record_cell "mutter-wayland-hw-vulkan" "mutter" "GNOME" "wayland" "vulkan" "hardware" "untested" "$hw_reason" "" "" "0"
    fi
fi

# Aggregate all compared cell reports and diff PNGs across cairo + non-cairo cells
mkdir -p "${OUT_DIR}/diffs" "${OUT_DIR}/reports"
for cell_dir in "${OUT_DIR}"/*; do
    [[ -d "$cell_dir" ]] || continue
    cell_id="$(basename "$cell_dir")"
    if [[ "$cell_id" = "diffs" ]] || [[ "$cell_id" = "reports" ]] || [[ "$cell_id" = ".container-target" ]]; then
        continue
    fi
    if [[ -f "${cell_dir}/compare/visual-report.json" ]]; then
        cp -f "${cell_dir}/compare/visual-report.json" "${OUT_DIR}/reports/${cell_id}-visual-report.json"
    fi
    if [[ -d "${cell_dir}/compare/diffs" ]] && [[ -n "$(ls -A "${cell_dir}/compare/diffs" 2>/dev/null)" ]]; then
        mkdir -p "${OUT_DIR}/diffs/${cell_id}"
        cp -Rf "${cell_dir}/compare/diffs/." "${OUT_DIR}/diffs/${cell_id}/"
    fi
done

python3 - "${OUT_DIR}/reports" "${OUT_DIR}/visual-report.json" "$TIER" "$ACTIVE_SUITE" "$RUNNER_TYPE" <<'PY'
import json, sys
from pathlib import Path

reports_dir = Path(sys.argv[1])
out_path = Path(sys.argv[2])
tier, suite, runner_type = sys.argv[3:6]
cells_map = {}
flat_results = []
total_scenarios = 0
passed_scenarios = 0
failed_scenarios = 0
passed_cells = 0
failed_cells = 0

for rp in sorted(reports_dir.glob("*-visual-report.json")):
    cell_id = rp.name.removesuffix("-visual-report.json")
    data = json.loads(rp.read_text(encoding="utf-8"))
    cells_map[cell_id] = data
    s = data.get("summary", {})
    total_scenarios += int(s.get("total", 0))
    passed_scenarios += int(s.get("passed", 0))
    failed_scenarios += int(s.get("failed", 0))
    if int(s.get("failed", 0)) == 0:
        passed_cells += 1
    else:
        failed_cells += 1
    for item in data.get("results", []):
        entry = dict(item)
        entry["cell"] = cell_id
        flat_results.append(entry)

merged = {
    "tier": tier,
    "suite": suite,
    "runner_type": runner_type,
    "summary": {
        "total": total_scenarios,
        "passed": passed_scenarios,
        "failed": failed_scenarios,
        "total_cells": len(cells_map),
        "passed_cells": passed_cells,
        "failed_cells": failed_cells,
    },
    "cells": cells_map,
    "results": flat_results,
}
out_path.write_text(json.dumps(merged, indent=2) + "\n", encoding="utf-8")
PY

# Emit visual-matrix.json summarizing every cell (zero silent skips)
python3 - "$MATRIX_NDJSON" "${OUT_DIR}/visual-matrix.json" "$TIER" "$ACTIVE_SUITE" "$RUNNER_TYPE" <<'PY'
import json, sys
from pathlib import Path

ndjson_path = Path(sys.argv[1])
out_path = Path(sys.argv[2])
tier, suite, runner_type = sys.argv[3:6]
cells = [json.loads(line) for line in ndjson_path.read_text(encoding="utf-8").splitlines() if line.strip()]
counts = {}
for c in cells:
    st = c["status"]
    counts[st] = counts.get(st, 0) + 1
matrix = {
    "tier": tier,
    "suite": suite,
    "runner_type": runner_type,
    "counts": counts,
    "total_cells": len(cells),
    "cells": cells,
}
out_path.write_text(json.dumps(matrix, indent=2) + "\n", encoding="utf-8")
print(f"[visual] matrix summary: {counts} -> {out_path}")
for c in cells:
    print(f"  - {c['id']} [{c['gpu_mode']} / {c['runner_type']}]: {c['status']} ({c['reason']})")
PY

if [[ "$FAILURES" -gt 0 ]]; then
    echo "[visual] FAILED ($FAILURES matrix cell(s) failed)" >&2
    exit 1
fi
echo "[visual] ALL EXECUTED CELLS PASSED"
