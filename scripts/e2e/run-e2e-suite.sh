#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

TIER="all"
SELF_TEST=0
FORCE_BUILD=0
VERBOSE=0

usage() {
    cat <<'EOF'
Usage: scripts/e2e/run-e2e-suite.sh [OPTIONS]

Options:
  --tier <1|2|3|4|all>  Run a specific E2E test tier or all tiers (default: all)
  --self-test           Run harness & validator self-tests (zero false-positive/negative proof)
  --build               Build rpmx (--all-features) and rpmx-gui (--features gtk) before running
  -v, --verbose         Pass -v to python3 -m unittest
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --tier)
            if [[ $# -lt 2 ]]; then
                echo "error: --tier requires an argument" >&2
                exit 2
            fi
            TIER="$2"
            shift 2
            ;;
        --self-test)
            SELF_TEST=1
            shift
            ;;
        --build)
            FORCE_BUILD=1
            shift
            ;;
        -v|--verbose)
            VERBOSE=1
            shift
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
    1|2|3|4|all) ;;
    *)
        echo "error: invalid --tier '$TIER' (expected 1, 2, 3, 4, or all)" >&2
        exit 2
        ;;
esac

export PYTHONPATH="${REPO_ROOT}${PYTHONPATH:+:${PYTHONPATH}}"

RPMX_BIN_EXPLICIT=0
if [[ -n "${RPMX_BIN:-}" ]]; then
    RPMX_BIN_EXPLICIT=1
else
    RPMX_BIN="${REPO_ROOT}/target/debug/rpmx"
fi
export RPMX_BIN

RPMX_GUI_BIN_EXPLICIT=0
if [[ -n "${RPMX_GUI_BIN:-}" ]]; then
    RPMX_GUI_BIN_EXPLICIT=1
else
    RPMX_GUI_BIN="${REPO_ROOT}/target/debug/rpmx-gui"
fi
export RPMX_GUI_BIN

export GSK_RENDERER="${GSK_RENDERER:-cairo}"

if [[ "$SELF_TEST" -eq 0 ]]; then
    if [[ "$RPMX_BIN_EXPLICIT" -eq 1 ]]; then
        if [[ ! -x "$RPMX_BIN" ]]; then
            echo "error: RPMX_BIN '$RPMX_BIN' does not exist or is not executable" >&2
            exit 2
        fi
    elif [[ "$FORCE_BUILD" -eq 1 ]] || [[ ! -x "$RPMX_BIN" ]]; then
        echo "[e2e] Building rpmx (--all-features)..."
        cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" -p rpmx --all-features
    fi
    if [[ "$RPMX_GUI_BIN_EXPLICIT" -eq 1 ]]; then
        if [[ ! -x "$RPMX_GUI_BIN" ]]; then
            echo "error: RPMX_GUI_BIN '$RPMX_GUI_BIN' does not exist or is not executable" >&2
            exit 2
        fi
    elif [[ "$FORCE_BUILD" -eq 1 ]] || [[ ! -x "$RPMX_GUI_BIN" ]]; then
        echo "[e2e] Building rpmx-gui (--features gtk)..."
        cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" -p rpmx-gui --features gtk
    fi
fi

UNITTEST_ARGS=()
if [[ "$VERBOSE" -eq 1 ]]; then
    UNITTEST_ARGS+=("-v")
fi

run_unittest() {
    local modules=("$@")
    if [[ "$SELF_TEST" -eq 0 ]] && [[ -z "${DISPLAY:-}" ]] && [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
        if command -v xvfb-run >/dev/null 2>&1; then
            local exec_cmd=(xvfb-run -a -s "-screen 0 1440x900x24" python3 -m unittest "${UNITTEST_ARGS[@]}" "${modules[@]}")
            "${exec_cmd[@]}"
            return
        fi
        local bw_bin=""
        if command -v gtk4-broadwayd >/dev/null 2>&1; then
            bw_bin="gtk4-broadwayd"
        elif command -v broadwayd >/dev/null 2>&1; then
            bw_bin="broadwayd"
        fi
        if [[ -n "$bw_bin" ]]; then
            local bw_disp="" bw_pid="" cand
            for cand in 19 20 21 22 23 24 25 26 27 28 29; do
                "$bw_bin" ":$cand" >/dev/null 2>&1 &
                bw_pid=$!
                sleep 0.25
                if kill -0 "$bw_pid" 2>/dev/null; then
                    bw_disp=":$cand"
                    break
                fi
                wait "$bw_pid" 2>/dev/null || true
                bw_pid=""
            done
            if [[ -n "$bw_disp" ]]; then
                trap 'kill "$bw_pid" 2>/dev/null || true' EXIT
                local rc=0
                GDK_BACKEND=broadway BROADWAY_DISPLAY="$bw_disp" \
                    python3 -m unittest "${UNITTEST_ARGS[@]}" "${modules[@]}" || rc=$?
                kill "$bw_pid" 2>/dev/null || true
                wait "$bw_pid" 2>/dev/null || true
                trap - EXIT
                return "$rc"
            fi
        fi
    fi
    python3 -m unittest "${UNITTEST_ARGS[@]}" "${modules[@]}"
}

cd "$REPO_ROOT"

if [[ "$SELF_TEST" -eq 1 ]]; then
    echo "[e2e] Running harness self-tests..."
    run_unittest tests.e2e.harness.test_harness_selftest
    exit $?
fi

case "$TIER" in
    1)
        echo "[e2e] Running Tier 1 (Feature Coverage: Immutable + Verified Search + Docs/Feedback/Release)..."
        run_unittest tests.e2e.suites.tier1_feature.test_tier1_immutable tests.e2e.suites.tier1_feature.test_tier1_verified_search tests.e2e.suites.tier1_feature.test_tier1_docs_feedback_release
        ;;
    2)
        echo "[e2e] Running Tier 2 (Boundary & Corner Cases)..."
        run_unittest tests.e2e.suites.tier2_boundaries.test_tier2_boundaries tests.e2e.suites.tier2_boundaries.test_tier2_docs_feedback_boundaries
        ;;
    3)
        echo "[e2e] Running Tier 3 (Pairwise Cross-Feature Combinations)..."
        run_unittest tests.e2e.suites.tier3_pairwise.test_tier3_pairwise tests.e2e.suites.tier3_pairwise.test_tier3_docs_feedback_pairwise
        ;;
    4)
        echo "[e2e] Running Tier 4 (Real-World Application Scenarios)..."
        run_unittest tests.e2e.suites.tier4_scenarios.test_tier4_scenarios
        ;;
    all)
        echo "[e2e] Running Tiers 1 -> 2 -> 3 -> 4..."
        run_unittest \
            tests.e2e.suites.tier1_feature.test_tier1_immutable \
            tests.e2e.suites.tier1_feature.test_tier1_verified_search \
            tests.e2e.suites.tier1_feature.test_tier1_docs_feedback_release \
            tests.e2e.suites.tier2_boundaries.test_tier2_boundaries \
            tests.e2e.suites.tier2_boundaries.test_tier2_docs_feedback_boundaries \
            tests.e2e.suites.tier3_pairwise.test_tier3_pairwise \
            tests.e2e.suites.tier3_pairwise.test_tier3_docs_feedback_pairwise \
            tests.e2e.suites.tier4_scenarios.test_tier4_scenarios
        ;;
esac
