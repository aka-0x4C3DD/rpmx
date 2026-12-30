SHELL := /usr/bin/env bash
.SHELLFLAGS := -euo pipefail -c

COMPOSE_FILE := packaging/containers/compose.dev.yml
RPMX_DEV_DISTRO ?= fedora
DEV_SERVICE ?= $(RPMX_DEV_DISTRO)-dev
VISUAL_TIER ?= per-commit
COVERAGE_OUT ?= lcov.info
PKG_OUT ?= /tmp/rpmx-pkg-out

.PHONY: help dev-up build test qa gui-test coverage package

help:
	@echo "Targets: dev-up, build, test, qa, gui-test, coverage, package"

dev-up:
	@if command -v podman-compose >/dev/null 2>&1; then \
		COMPOSE="podman-compose"; \
	elif command -v podman >/dev/null 2>&1 && podman compose version >/dev/null 2>&1; then \
		COMPOSE="podman compose"; \
	elif command -v docker >/dev/null 2>&1 && docker compose version >/dev/null 2>&1; then \
		COMPOSE="docker compose"; \
	else \
		echo "error: neither 'podman-compose', 'podman compose', nor 'docker compose' is available" >&2; \
		exit 1; \
	fi; \
	$$COMPOSE -f $(COMPOSE_FILE) up -d $(DEV_SERVICE); \
	$$COMPOSE -f $(COMPOSE_FILE) exec $(DEV_SERVICE) bash

build:
	cargo build --workspace --all-features

test:
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --workspace --all-features; \
	else \
		cargo test --workspace --all-features; \
	fi
	cargo test --doc --workspace --all-features
	cargo test -p rpmx-core --no-default-features
	cargo test -p rpmx-gui --no-default-features

qa:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features --message-format=short -- -D warnings
	cargo clippy --workspace --all-targets --all-features --message-format=short -- -W clippy::too_many_lines -W clippy::cognitive_complexity
	cargo clippy -p rpmx --no-default-features --message-format=short -- -D warnings
	cargo clippy -p rpmx-gui --no-default-features --message-format=short -- -D warnings
	cargo deny --offline --all-features check
	cargo audit
	cargo machete
	bash scripts/ci/check-upstream-drift.sh --offline
	shopt -s globstar nullglob && shellcheck scripts/**/*.sh packaging/rpm/*.sh
	actionlint
	zizmor --offline --min-severity high .github/workflows/
	typos
	lychee --include-fragments README.md CONTRIBUTING.md docs/

gui-test:
	bash scripts/e2e/test-wayland.sh
	@if [[ -f scripts/visual/run-visual-suite.sh ]]; then \
		bash scripts/visual/run-visual-suite.sh --tier "$(VISUAL_TIER)"; \
	else \
		echo "Note: scripts/visual/run-visual-suite.sh not yet present (M2); ran test-wayland.sh."; \
	fi

coverage:
	@if [[ -z "$${DISPLAY:-}" ]] && [[ -z "$${WAYLAND_DISPLAY:-}" ]]; then \
		dbus-run-session -- xvfb-run -a -s "-screen 0 1440x900x24" \
			cargo llvm-cov nextest --workspace --all-features --lcov --output-path "$(COVERAGE_OUT)"; \
	else \
		cargo llvm-cov nextest --workspace --all-features --lcov --output-path "$(COVERAGE_OUT)"; \
	fi
	cargo llvm-cov report --summary-only

package:
	@if [[ -f scripts/packaging/verify-packaging.sh ]]; then \
		bash scripts/packaging/verify-packaging.sh --out "$(PKG_OUT)"; \
	else \
		sh packaging/rpm/build-vendor-tarball.sh "" "$(PKG_OUT)"; \
	fi
