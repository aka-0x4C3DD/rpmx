# Contributing to YAPA (`rpmx`)

Thank you for helping build **YAPA / rpmX** (`io.github.aka_0x4C3DD.rpmx`)! Both human contributors and AI coding agents are welcome.

---

## 1. Clean-Machine Contributor Onboarding

Choose either the **one-command containerized environment** (recommended for clean machines and exact CI parity) or a **native workstation setup**.

### Option A: One-Command Containers & `.devcontainer` (Recommended)

Fedora and openSUSE non-root (`rpmx`, UID `1000`) OCI development and QA images bundle Rust `1.93.0` + `stable`, `clippy`, `rustfmt`, `cargo-nextest`, `cargo-llvm-cov`, `cargo-deny`, `cargo-audit`, `cargo-machete`, GTK4 + Libadwaita dev headers, headless compositors (`mutter`, `kwin_wayland`, `weston`, `cage`, `Xvfb`), `rpmbuild`, `flatpak`, `just`, `make`, and repository linters:

- **VS Code Dev Containers / GitHub Codespaces:** Open the repository with [`.devcontainer/devcontainer.json`](.devcontainer/devcontainer.json) (uses `packaging/containers/Dockerfile.fedora`, `target: dev`, `remoteUser: rpmx`).
- **Local Podman / Docker Compose (`justfile` / `Makefile`):**

  ```bash
  # Start and attach to the Fedora dev container (or set RPMX_DEV_DISTRO=opensuse)
  just dev-up          # or: make dev-up
  RPMX_DEV_DISTRO=opensuse just dev-up

  # Pull prebuilt public GHCR images anonymously (no login required)
  podman pull ghcr.io/aka-0x4c3dd/rpmx-fedora-dev:main
  podman pull ghcr.io/aka-0x4c3dd/rpmx-opensuse-qa:main

  # Run disposable QA commands in an isolated --rm container
  podman compose -f packaging/containers/compose.dev.yml run --rm fedora-qa just qa
  ```

### Option B: Native Host Setup

- **Rust toolchain:** Rust `1.93.0` MSRV or newer (`rust-version = "1.93"` in [`Cargo.toml`](Cargo.toml); [`rust-toolchain.toml`](rust-toolchain.toml) defaults local dev/IDE to `stable`, while CI enforces MSRV `1.93.0`).
- **System build & test dependencies:**
  - **Fedora / openSUSE:** `gcc`, `gtk4-devel`, `libadwaita-devel`, `pkgconf`, `sqlite`, `tar`, `gzip`, `xz`, `rpm-build`, `desktop-file-utils`, `appstream`, `mutter`, `dbus-daemon`, `python3-gobject`.
  - **Ubuntu / Debian (CI / headless GTK dev):** `gcc`, `libgtk-4-dev`, `libadwaita-1-dev`, `pkg-config`, `xvfb`, `dbus-x11`, `mutter`, `python3-gi`, `tar`, `gzip`, `rpm`.
- **One-command developer recipes (`just` or `make`):**

  ```bash
  just build       # cargo build --workspace --all-features
  just test        # cargo nextest/test + doctests + --no-default-features
  just qa          # fmt, clippy (+ complexity), deny, audit, machete, drift, linters
  just gui-test    # headless Wayland smoke + visual regression suite
  just coverage    # LCOV workspace coverage under headless display
  just package     # clean-env RPM/SRPM, Flatpak, portable, vendor, SBOM & SHA256SUMS
  ```

- **License & supply-chain checks:** [`deny.toml`](deny.toml) restricts workspace dependencies to `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, and `Unicode-3.0`. Install `cargo-deny` before adding or upgrading crates.

---

## 2. Coding Standards & Security Boundaries

1. **Zero `unsafe` code:** `unsafe_code = "forbid"` is enforced workspace-wide.
2. **Clippy & complexity clean:** All targets (including `--no-default-features`) must pass `cargo clippy ... -- -D warnings`, plus `too_many_lines` and `cognitive_complexity` checks (`<= 50` NLOC and `<= 8` CCN per function for clean static analysis).
3. **Strict TDD for behavioral changes:** Add or update a failing unit / `MOCK_BACKEND` contract test first, confirm failure, implement the smallest clean fix, and verify green.
4. **Never break privilege or filesystem boundaries:**
   - Never write root-owned files inside `$HOME` (`PKEXEC_UID` is only read via `/etc/passwd`; root state stays in `/var/lib/rpmx/state.db` and root logs in `/var/log/rpmx`).
   - Validate all user/package arguments via [`validate_non_flag`](crates/rpmx-core/src/adapter/mod.rs) / [`validate_query`](crates/rpmx-core/src/adapter/mod.rs) to prevent `-` option injection.
   - Keep Polkit actions, `--elevated-worker`, and `ELEVATED_BACKENDS` restricted to their allowlists.
   - Never silently transmit telemetry or embed secrets/tokens; all log exports pass through [`redact_text`](crates/rpmx-core/src/platform/diagnostics.rs).
5. **Sanitized AI Agent Layer:** When using AI coding assistants, follow [`AGENTS.md`](AGENTS.md) and [`GEMINI.md`](GEMINI.md) and use only secret-free templates from [`.agents/templates/`](.agents/templates/README.md) (`${ENV_VAR}` placeholders only; never commit local tokens, transcripts, or host paths).

---

## 3. Running Quality, Visual, Packaging & E2E Checks

### Rust Tier 1 & Drift Checks

Run the full verification suite before pushing or opening a PR (and verify against MSRV `1.93.0` as well as `stable` when possible):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -W clippy::too_many_lines -W clippy::cognitive_complexity
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo clippy -p rpmx-gui --no-default-features -- -D warnings
cargo nextest run --workspace --all-features
cargo test --doc --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo test -p rpmx-gui --no-default-features
cargo-deny --offline --all-features check
bash scripts/ci/check-upstream-drift.sh --offline
```

### Visual Regression, Multi-DE & GPU Matrix

The visual harness ([`scripts/visual/run-visual-suite.sh`](scripts/visual/run-visual-suite.sh) + [`scripts/visual/compare-visual.py`](scripts/visual/compare-visual.py)) tests `rpmx-gui` against approved references in [`tests/visual/baselines/`](tests/visual/baselines/) (`<= 0.35%` changed pixels for `cairo`, `<= 1.0%` for `gl`/`ngl`/`vulkan`, `<= 2%` channel fuzz) across GNOME `mutter`, KDE `kwin_wayland`, `weston`, `cage`, and `Xvfb` X11:

```bash
# Fast per-commit Wayland Cairo check (5 scenarios)
bash scripts/visual/run-visual-suite.sh --tier per-commit

# Full PR / nightly / release multi-compositor matrix (uses QA Podman containers for absent compositors)
bash scripts/visual/run-visual-suite.sh --tier pr
bash scripts/visual/run-visual-suite.sh --tier release --out-dir /tmp/rpmx-visual-release

# Dedicated headless Wayland seat (Mutter + virtual wl_keyboard + GDK_SCALE=2 CSS smoke)
scripts/e2e/test-wayland.sh

# Dedicated headless X11 Xvfb run
GDK_BACKEND=x11 RPMX_REQUIRE_DISPLAY=1 GSK_RENDERER=cairo xvfb-run -a -s "-screen 0 1440x900x24" \
  dbus-run-session -- cargo test -p rpmx-gui --features gtk --test gtk_widgets
```

- Software rendering (`cairo`, `llvmpipe`, `lavapipe`) and hardware `/dev/dri/renderD128` GPU checks are tracked separately in [`docs/operations/verification-matrix.md`](docs/operations/verification-matrix.md) with zero silent skips (`untested` is emitted explicitly when hardware is absent).
- To intentionally update approved software baselines after an approved UI change, pass `--update-baselines` (and inspect generated PNGs before committing).

### Clean-Environment Packaging, SBOMs & Checksums

Run the full clean-environment packaging suite (see [`docs/packaging/PACKAGING.md`](docs/packaging/PACKAGING.md) and [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)):

```bash
# Validates platforms.toml, DEB/Arch exclusions, vendored offline build, portable tar.gz smoke,
# Fedora & openSUSE RPM/SRPM install/upgrade/swap/uninstall, Flatpak bundle + host bridge,
# CycloneDX 1.5 / SPDX 2.3 SBOMs, provenance, and SHA256SUMS
bash scripts/packaging/verify-packaging.sh --out /tmp/rpmx-pkg-out

# Generate deterministic SBOMs & provenance standalone
python3 scripts/packaging/generate-sbom.py --repo-root . --out-dir /tmp/rpmx-sbom --enrich-licenses
```

`scripts/integration/flatpak-integration.sh` checks both the sandbox (`org.gnome.Platform//51`) and host bridge (`flatpak-spawn --host rpmx`). Local runs without a document portal or FUSE device report that the portal mount is unverified; CI and `RPMX_REAL_FLATPAK_SYSTEMD_TEST=1` require the mount.

### Opaque-Box E2E & Mock Backends

Most unit/E2E tests set `MOCK_BACKEND=<dir>` to prepend mock backend executables on `PATH` and use temporary XDG/state paths so they run fast, offline, and root-free. For opaque-box E2E and live container/VM harnesses, see [`tests/e2e/`](tests/e2e/) ([`scripts/e2e/run-e2e-suite.sh`](scripts/e2e/run-e2e-suite.sh) and [`scripts/e2e/verify-realworld-e2e.sh`](scripts/e2e/verify-realworld-e2e.sh)). Never edit `/etc/os-release` or run mutating host tests directly against your workstation unless explicitly following [`docs/operations/release-checklist.md`](docs/operations/release-checklist.md).

---

## 4. Non-Bundleable External Requirements

For security, privilege-boundary, kernel, and licensing reasons, the following must be supplied by the host OS or operator and are never bundled into RPM, Flatpak, tarball, or container runtime packages:

- **Host Polkit daemon & `/usr/bin/pkexec`** (required for elevated `dnf`/`dnf5`/`zypper`/`rpm-ostree`/`transactional-update`/system `flatpak`/`--elevated-worker` commits).
- **Host `rpmx` CLI on `$PATH`** (required for Flatpak `yapa-gui` via `flatpak-spawn --host rpmx`).
- **Host OS package managers & optional Linuxbrew** (`/home/linuxbrew/.linuxbrew` or `/var/home/linuxbrew/.linuxbrew`).
- **Kernel devices & container runtime** (`/dev/kvm` for immutable VM tests, `/dev/dri/renderD128` for hardware GPU rendering, `podman` or `docker` for containerized QA/dev).
- **External CI/release secrets** (`COPR_CONFIG`, `COPR_PROJECT`, `OBS_USER`, `OBS_PASSWORD`, `OBS_PROJECT`, `GITHUB_TOKEN` — kept in GitHub Secrets or local keyrings).

---

## 5. Troubleshooting

- **`tests/e2e/` fails with missing subcommands or providers after `--no-default-features` tests:** Running `cargo test -p rpmx --no-default-features` overwrites `target/debug/rpmx` with a native-only binary. Rebuild full features with `cargo build -p rpmx --all-features && cargo build -p rpmx-gui --features gtk` before running E2E suites.
- **`gtk_widgets` or visual suite fails to open display or leaks host GTK theme:** Ensure you run via `scripts/e2e/test-wayland.sh` (which sets `GSETTINGS_BACKEND=memory`, `RPMX_ISOLATED_DISPLAY=1`, and a private `mutter` seat) or `dbus-run-session -- xvfb-run` under X11.
- **`rpmx` refuses privileged operations inside `toolbox` / persistent dev container:** Privileged package-manager (`dnf`/`zypper`/`rpm`) and `pkexec` integration tests belong strictly in disposable `--rm` QA containers (`fedora-qa` / `opensuse-qa`) or KVM VMs (`scripts/integration/vm-immutable-integration.sh`), never persistent dev containers.
- **`cargo deny check` fails offline:** Use `cargo-deny --offline --all-features check` after fetching crates (`cargo fetch --locked`).

---

## 6. Pull Requests, Commits & Bug Reports

- Open a focused branch off `main` (never commit or push directly to `main`, and never pass `--no-verify` to git hooks; AI contributors must follow [`AGENTS.md`](AGENTS.md) and [`GEMINI.md`](GEMINI.md)).
- Follow Conventional Commits matching [`cliff.toml`](cliff.toml) and [`CHANGELOG.md`](CHANGELOG.md) (`feat(scope): ...`, `fix(scope): ...`, `refactor(scope): ...`, `perf(scope): ...`, `test(scope): ...`, `docs(scope): ...`, `build(scope): ...`, `ci(scope): ...`).
- Follow [`docs/design/DESIGN.md`](docs/design/DESIGN.md) for GUI changes, append a concise `Before / During / End` milestone entry to [`docs/operations/journal.md`](docs/operations/journal.md), and complete the [Pull Request Template](.github/PULL_REQUEST_TEMPLATE.md).
- Attach redacted diagnostics when reporting or fixing bugs: in `rpmx-gui` open Activity -> **Diagnostics & Feedback** (`Copy Redacted Bundle`, `Save Redacted Bundle…` saving `rpmx-diagnostics.md`, or `Open on GitHub` zero-auth flow with `Copy Issue URL` fallback), or run `rpmx diagnostics --export rpmx-diagnostics.md` (or `--export -` for stdout). Report security vulnerabilities privately per [`SECURITY.md`](SECURITY.md) (never in public issues).
