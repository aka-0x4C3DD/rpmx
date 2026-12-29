# One-command developer workflows for YAPA / rpmx.
# Mirrors Makefile targets so contributors can use either `just` or `make`.

set shell := ["bash", "-euo", "pipefail", "-c"]

compose_file := "packaging/containers/compose.dev.yml"
distro := env_var_or_default("RPMX_DEV_DISTRO", "fedora")

# List available recipes.
default:
    @just --list

# Start and enter the non-root Fedora or openSUSE development container.
dev-up target=(distro + "-dev"):
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v podman-compose >/dev/null 2>&1; then
        COMPOSE=(podman-compose)
    elif command -v podman >/dev/null 2>&1 && podman compose version >/dev/null 2>&1; then
        COMPOSE=(podman compose)
    elif command -v docker >/dev/null 2>&1 && docker compose version >/dev/null 2>&1; then
        COMPOSE=(docker compose)
    else
        echo "error: neither 'podman-compose', 'podman compose', nor 'docker compose' is available" >&2
        exit 1
    fi
    "${COMPOSE[@]}" -f "{{ compose_file }}" up -d "{{ target }}"
    "${COMPOSE[@]}" -f "{{ compose_file }}" exec "{{ target }}" bash

# Build all workspace crates with all features enabled.
build:
    cargo build --workspace --all-features

# Run unit, integration, doctest, and --no-default-features tests.
test:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v cargo-nextest >/dev/null 2>&1; then
        cargo nextest run --workspace --all-features
    else
        cargo test --workspace --all-features
    fi
    cargo test --doc --workspace --all-features
    cargo test -p rpmx-core --no-default-features
    cargo test -p rpmx-gui --no-default-features

# Run formatting, Clippy, supply-chain, drift, workflow, shell, and docs QA checks.
qa:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --all-features --message-format=short -- -D warnings
    cargo clippy --workspace --all-targets --all-features --message-format=short -- -W clippy::too_many_lines -W clippy::cognitive_complexity
    cargo clippy -p rpmx --no-default-features --message-format=short -- -D warnings
    cargo clippy -p rpmx-gui --no-default-features --message-format=short -- -D warnings
    cargo deny --offline --all-features check
    cargo audit
    cargo machete
    bash scripts/ci/check-upstream-drift.sh --offline
    shopt -s globstar nullglob
    shellcheck scripts/**/*.sh packaging/rpm/*.sh
    actionlint
    zizmor --offline --min-severity high .github/workflows/
    typos
    lychee --include-fragments README.md CONTRIBUTING.md docs/

# Run headless Wayland GTK tests and the visual regression suite.
gui-test tier="per-commit":
    #!/usr/bin/env bash
    set -euo pipefail
    bash scripts/e2e/test-wayland.sh
    if [[ -f scripts/visual/run-visual-suite.sh ]]; then
        bash scripts/visual/run-visual-suite.sh --tier "{{ tier }}"
    else
        echo "Note: scripts/visual/run-visual-suite.sh not yet present (M2); ran test-wayland.sh."
    fi

# Generate LCOV coverage for the full workspace under a headless display session.
coverage out="lcov.info":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -z "${DISPLAY:-}" ]] && [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
        dbus-run-session -- xvfb-run -a -s "-screen 0 1440x900x24" \
            cargo llvm-cov nextest --workspace --all-features --lcov --output-path "{{ out }}"
    else
        cargo llvm-cov nextest --workspace --all-features --lcov --output-path "{{ out }}"
    fi
    cargo llvm-cov report --summary-only

# Build and verify offline/clean-env packaging artifacts (vendor tarball + verifier when available).
package out="/tmp/rpmx-pkg-out":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -f scripts/packaging/verify-packaging.sh ]]; then
        bash scripts/packaging/verify-packaging.sh --out "{{ out }}"
    else
        sh packaging/rpm/build-vendor-tarball.sh "" "{{ out }}"
    fi
