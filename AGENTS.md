# Agent Guidelines for rpmX

Repository instructions for AI coding assistants working in `rpmx`. Keep changes minimal, safe, and verified.

## Repository Map

- [`Cargo.toml`](Cargo.toml) — Workspace members, `edition = "2024"`, `rust-version = "1.93"`, `unsafe_code = "forbid"`, `clippy::pedantic`.
- [`deny.toml`](deny.toml) — License allowlist (`MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `Unicode-3.0`); no advisory ignores; no wildcard/git/unknown-registry deps.
- [`crates/rpmx-core/`](crates/rpmx-core/) — Core library: `distro`, `events`, `config`, `state` (`rusqlite` bundled `0.43`), `diagnostics`, `scheduler`, `adapter/`, `source/`.
- [`crates/rpmx/`](crates/rpmx/) — CLI frontend wrapping `rpmx-core`.
- [`crates/rpmx-gui/`](crates/rpmx-gui/) — GUI consumer crate (`Relm4 0.11` + `GTK4` + `libadwaita` behind `--features gtk`; spawns `rpmx --output json` via `ExecutionScheduler`, never links adapters directly).
- [`packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`](packaging/policies/io.github.aka_0x4C3DD.rpmx.policy) — App-specific Polkit `pkexec` policy.
- [`docs/specs/events.md`](docs/specs/events.md) — Frozen `v1` NDJSON event schema & exit code contract.
- [`CONTRIBUTING.md`](CONTRIBUTING.md), [`SECURITY.md`](SECURITY.md), [`CHANGELOG.md`](CHANGELOG.md) — Contributor guide, private security reporting & privilege invariants, and Keep-a-Changelog release notes.
- Quality & review configs: [`.qlty/qlty.toml`](.qlty/qlty.toml) (`bandit`, `osv-scanner`, `ripgrep`, `ruff`, `trufflehog` + `smells`/`metrics`), [`sonar-project.properties`](sonar-project.properties) + [`.sonar-config.json`](.sonar-config.json) (SonarQube Cloud `aka-0x4C3DD_rpmx`, org `n-a`), [`codecov.yml`](codecov.yml), [`.codacy.yml`](.codacy.yml), [`.github/dependabot.yml`](.github/dependabot.yml), [`.github/actionlint.yaml`](.github/actionlint.yaml), [`.github/copilot-instructions.md`](.github/copilot-instructions.md), [`.gitar/`](.gitar/) (Gitar PR review rules), and gitignored `graphify-out/` (local AST graph via `graphify` CLI / `graphify-local` MCP; see [`.agents/rules/graphify.md`](.agents/rules/graphify.md)).

## Non-Negotiable Invariants

1. **No `unsafe`:** Never weaken `unsafe_code = "forbid"`.
2. **Feature-flag symmetry:** Ensure `--no-default-features` compiles and passes `clippy -D warnings` and `cargo test -p rpmx-core --no-default-features`. Guard optional provider imports/tests behind `#[cfg(feature = "provider-*")]`.
3. **Privilege & input safety:**
   - Do not weaken `ELEVATED_BACKENDS`, `FIXED_SYSTEM_DIRS`, `validate_non_flag`, `--elevated-worker` checks, or tarball symlink/hardlink checks.
   - Keep SQLite journal mode compatible with unprivileged read-only directory queries (`DELETE` journal mode in `crates/rpmx-core/src/platform/state.rs` so `SQLITE_OPEN_READ_ONLY` works on `0o555` root DB dirs without `-shm` creation).
   - Never elevate or write root-owned state/logs under a user's `$HOME`.
4. **System-controlled mirrors & privacy:** Never override distro mirror rankings or add silent telemetry. Scrub credentials, `$USER`, and `$HOME` in `diagnostics`.
5. **CLI stability:** Preserve the frozen `v1` NDJSON schema and exit codes (`0`, `1`, `2`, `10`, `11`, `12`, `13`, `14`, `15`).

## Verification Gate (Run Before Every Final Response)

Always verify against the MSRV toolchain (`1.93.0`) and `stable` when possible:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings -W clippy::too_many_lines -W clippy::cognitive_complexity
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo clippy -p rpmx-gui --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo llvm-cov nextest --workspace --all-features
cargo-deny --offline --all-features check
```

Keep patch coverage at `>= 80%` with zero coverage-exclusion or warning-suppression gaming. Work on focused topic branches off `main` using Conventional Commits (never commit or push directly to `main`; see [`GEMINI.md`](GEMINI.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md)). Do not claim checks passed unless you executed them after your final edit and observed zero failures. Append a brief `Before / During / End` entry to [`docs/operations/journal.md`](docs/operations/journal.md) when completing a task milestone.
