# GitHub Copilot Review Instructions for rpmX

Follow the repository invariants defined in [`../AGENTS.md`](../AGENTS.md) and [`../SECURITY.md`](../SECURITY.md) when reviewing or suggesting changes:

- Preserve `unsafe_code = "forbid"` across all workspace crates (`rpmx-core`, `rpmx`, `rpmx-gui`) and flag any `unsafe` blocks or FFI additions.
- Keep `crates/rpmx-gui/` strictly separated over the `rpmx --output json` CLI bridge via `ExecutionScheduler` (never link package-manager adapters directly).
- Preserve Polkit `pkexec` boundaries (`packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`, `argv1=--elevated-worker`, `ELEVATED_BACKENDS`, `FIXED_SYSTEM_DIRS`), `validate_non_flag` option-injection guards, tarball symlink/hardlink/size caps, and zero root writes inside `$HOME`.
- Keep SQLite journal mode set to `DELETE` (never `WAL`) in `crates/rpmx-core/src/platform/state.rs` so unprivileged read-only queries work on `0o555` root DB dirs without `-shm` creation.
- Ensure diagnostic bundles, logs, and issue URLs scrub credentials, auth headers, URL userinfo/query/fragment secrets, `$USER`, and `$HOME`, and preserve the frozen `v1` NDJSON event schema and exit codes.
- Require `--no-default-features` compilation/clippy/test symmetry alongside `--all-features` on both MSRV `1.93.0` and `stable`.
- Require 40-char commit SHA pinning, Node 24+ runtimes, `persist-credentials: false`, `env:`-bound workflow expressions, and least-privilege `permissions` across `.github/workflows/**` (do not add a duplicate `codeql.yml` or CI `sonarqube-scan-action` while Default CodeQL Setup and SonarQube Cloud Automatic Analysis are enabled).
