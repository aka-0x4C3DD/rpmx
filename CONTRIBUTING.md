# Contributing to rpmX

Thank you for helping build rpmX (`io.github.aka_0x4C3DD.rpmx`)! Both human contributors and AI coding agents are welcome.

## Development Setup

- **Rust toolchain:** Rust `1.93.0` MSRV or newer (`rust-version = "1.93"` in [`Cargo.toml`](Cargo.toml); [`rust-toolchain.toml`](rust-toolchain.toml) defaults local dev/IDE to `stable`, while CI enforces MSRV `1.93.0`).
- **Native build dependencies:** a C compiler (`gcc`) for the bundled `sqlite3` compilation inside `rusqlite`, GTK4 + Libadwaita dev headers and `pkg-config`/`pkgconf` when building `--features gtk` (`libgtk-4-dev libadwaita-1-dev pkg-config` plus `xvfb dbus-x11` for headless widget tests on Ubuntu/Debian; `gtk4-devel libadwaita-devel pkgconf` on Fedora/openSUSE), plus `tar`, `gzip`, `sha256sum`, and `rpm` for integration tests.
- **License & supply-chain checks:** [`deny.toml`](deny.toml) restricts workspace dependencies to `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, and `Unicode-3.0`. Install `cargo-deny` (`cargo install cargo-deny`) before adding or upgrading crates.

## Coding Standards

1. **Zero `unsafe` code:** `unsafe_code = "forbid"` is enforced workspace-wide.
2. **Clippy pedantic clean:** all targets (including `--no-default-features`) must pass `cargo clippy -- -D warnings`.
3. **Strict TDD for behavioral changes:** add or update a failing unit / `MOCK_BACKEND` contract test first, confirm failure, implement the smallest clean fix, and verify green.
4. **Never break privilege or filesystem boundaries:**
   - Never write root-owned files inside `$HOME` (`PKEXEC_UID` is only read via `/etc/passwd`; root state stays in `/var/lib/rpmx/state.db` and root logs in `/var/log/rpmx`).
   - Validate all user/package arguments via [`validate_non_flag`](crates/rpmx-core/src/adapter/mod.rs) / [`validate_query`](crates/rpmx-core/src/adapter/mod.rs) to prevent `-` option injection.
   - Keep Polkit actions, `--elevated-worker`, and `ELEVATED_BACKENDS` restricted to their allowlists.
   - Never silently transmit telemetry or store GitHub tokens; all log exports pass through [`redact_text`](crates/rpmx-core/src/platform/diagnostics.rs).

## Running Checks Locally

Run the full verification suite before opening a PR (and verify against MSRV `1.93.0` as well as `stable` when possible):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo clippy -p rpmx-gui --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo test --workspace --no-default-features
cargo-deny --offline --all-features check
```

For headless Wayland tests on Linux, install Mutter with headless support, `dbus-run-session`, and Python 3 with PyGObject (`gi.repository.Gio`). The helper starts a private D-Bus session and a fresh Wayland compositor with X11 disabled. It creates a virtual keyboard so the window can receive focus during Tab traversal.

```bash
scripts/e2e/test-wayland.sh
```

The helper runs the GTK widget suite by default. To run another command in the same environment, pass it as arguments, for example `scripts/e2e/test-wayland.sh cargo test --workspace --all-features`.

`scripts/integration/flatpak-integration.sh` checks both the sandbox and host bridge. Local runs without a document portal or FUSE device report that the portal mount is unverified. CI and `RPMX_REAL_FLATPAK_SYSTEMD_TEST=1` require the mount. The script uses a temporary Flatpak installation when the runtime is available system-wide and refuses to replace an existing copy of the app in the selected user installation.

For headless X11 tests on Linux, run the same GTK suite under Xvfb.

```bash
GDK_BACKEND=x11 RPMX_REQUIRE_DISPLAY=1 GSK_RENDERER=cairo xvfb-run -a -s "-screen 0 1440x900x24" \
  dbus-run-session -- cargo test -p rpmx-gui --features gtk --test gtk_widgets
```

Most tests set `MOCK_BACKEND=<dir>` to prepend mock backend executables on `PATH` and use temporary XDG/state paths so they run fast, offline, and root-free. For opaque-box E2E and live container/host harnesses, see [`tests/e2e/`](tests/e2e/) ([`scripts/e2e/run-e2e-suite.sh`](scripts/e2e/run-e2e-suite.sh) and [`scripts/e2e/verify-realworld-e2e.sh`](scripts/e2e/verify-realworld-e2e.sh)). Never edit `/etc/os-release` or run mutating host tests directly against your workstation unless explicitly following [`docs/operations/release-checklist.md`](docs/operations/release-checklist.md).

## Pull Requests & Commits

- Open a focused branch off `main` (never commit or push directly to `main`; AI contributors should also follow [`AGENTS.md`](AGENTS.md) and [`GEMINI.md`](GEMINI.md)).
- Follow Conventional Commits matching [`cliff.toml`](cliff.toml) and [`CHANGELOG.md`](CHANGELOG.md) (`feat(scope): ...`, `fix(scope): ...`, `refactor(scope): ...`, `perf(scope): ...`, `test(scope): ...`, `docs(scope): ...`, `build(scope): ...`, `ci(scope): ...`).
- Follow [`docs/design/DESIGN.md`](docs/design/DESIGN.md) for GUI changes, append a concise `Before / During / End` milestone entry to [`docs/operations/journal.md`](docs/operations/journal.md), and use the [Pull Request Template](.github/PULL_REQUEST_TEMPLATE.md).
- Attach redacted diagnostics when reporting or fixing bugs: in `rpmx-gui` open Activity -> **Diagnostics & Feedback** (`Copy Redacted Bundle`, `Save Redacted Bundle…` saving `rpmx-diagnostics.md`, or `Open on GitHub` zero-auth flow with `Copy Issue URL` fallback), or run `rpmx diagnostics --export rpmx-diagnostics.md` (or `--export -` for stdout). Report security vulnerabilities privately per [`SECURITY.md`](SECURITY.md) (never in public issues).
