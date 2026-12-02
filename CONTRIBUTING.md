# Contributing to rpmX

Thank you for helping build rpmX (`io.github.aka_0x4C3DD.rpmx`)! Both human contributors and AI coding agents are welcome.

## Development Setup

- **Rust toolchain:** Rust `1.93` or newer (`rust-version = "1.93"` in [`Cargo.toml`](Cargo.toml); [`rust-toolchain.toml`](rust-toolchain.toml) defaults local dev/IDE to `stable`, while CI enforces MSRV `1.93.0`).
- **Native build dependencies:** a C compiler (`gcc`) for the bundled `sqlite3` compilation inside `rusqlite`, `gtk4` + `libadwaita` dev headers when building `--features gtk`, plus `tar`, `sha256sum`, and `rpm` for integration tests.
- **License & supply-chain checks:** [`deny.toml`](deny.toml) restricts workspace dependencies to `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, and `Unicode-3.0`. Install `cargo-deny` (`cargo install cargo-deny`) before adding or upgrading crates.

## Coding Standards

1. **Zero `unsafe` code:** `unsafe_code = "forbid"` is enforced workspace-wide.
2. **Clippy pedantic clean:** all targets (including `--no-default-features`) must pass `cargo clippy -- -D warnings`.
3. **Strict TDD for behavioral changes:** add or update a failing unit / `MOCK_BACKEND` contract test first, confirm failure, implement the smallest clean fix, and verify green.
4. **Never break privilege or filesystem boundaries:**
   - Never write root-owned files inside `$HOME` (`PKEXEC_UID` is only read via `/etc/passwd`; root state stays in `/var/lib/rpmx/state.db` and root logs in `/var/log/rpmx`).
   - Validate all user/package arguments via [`validate_non_flag`](crates/rpmx-core/src/adapter/mod.rs) / [`validate_query`](crates/rpmx-core/src/adapter/mod.rs) to prevent `-` option injection.
   - Keep Polkit actions, `--elevated-worker`, and `ELEVATED_BACKENDS` restricted to their allowlists.
   - Never silently transmit telemetry or store GitHub tokens; all log exports pass through [`redact_text`](crates/rpmx-core/src/diagnostics.rs).

## Running Checks Locally

Run the full verification suite before opening a PR:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo-deny --offline --all-features check
```

Most tests use `MOCK_BACKEND` and temp paths so they run fast, offline, and root-free. Never edit `/etc/os-release` or run mutating host tests directly against your workstation unless explicitly following [docs/release-checklist.md](docs/release-checklist.md).

## Pull Requests & Commits

- Open a focused branch off `main` (never commit directly to `main`).
- Follow Conventional Commits (`feat(scope): ...`, `fix(scope): ...`, `ref(scope): ...`, `test(scope): ...`, `docs(scope): ...`).
- Use the [Pull Request Template](.github/PULL_REQUEST_TEMPLATE.md) and attach redacted diagnostics if fixing a bug (`rpmx diagnostics --export report.md`).
