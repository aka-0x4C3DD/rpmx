# rpmx Review Invariants

When reviewing pull requests in `aka-0x4C3DD/rpmx`, enforce every invariant below:

## Safety & Privilege Boundaries
- Keep `unsafe_code = "forbid"` intact across all workspace crates; reject new `unsafe` blocks or FFI wrappers.
- Enforce strict Polkit `pkexec` boundaries in `packaging/policies/io.github.aka_0x4C3DD.rpmx.policy` and `crates/rpmx/src/`: verify `argv1=--elevated-worker` matching, `--elevated-worker` allowlist checks, `ELEVATED_BACKENDS`, `FIXED_SYSTEM_DIRS`, and minimal elevated surface area.
- Require `validate_non_flag` option-injection guards on all user-supplied package names, repo IDs, paths, and identifiers passed to subprocesses.
- Preserve tarball symlink/hardlink/path-traversal protections and never write root-owned state or logs under a user's `$HOME`.

## Storage, Diagnostics & CLI Contract
- Keep SQLite journal mode set to `DELETE` (never `WAL`) in `crates/rpmx-core/src/platform/state.rs` so unprivileged read-only queries work on `0o555` root DB directories without `-shm` creation.
- Ensure diagnostic bundles, logs, and issue URLs scrub credentials, auth headers, URLs with userinfo, `$USER`, and `$HOME`.
- Preserve the frozen `v1` NDJSON event schema and exit codes (`0`, `1`, `2`, `10`, `11`, `12`, `13`, `14`, `15`).

## Architecture & Feature Symmetry
- Maintain strict CLI-bridge separation in `crates/rpmx-gui/`: the GUI spawns `rpmx --output json` via `ExecutionScheduler` and never links package manager adapters directly.
- Require `--no-default-features` compilation, `clippy -D warnings`, and test symmetry across `rpmx-core`, `rpmx`, and `rpmx-gui`. Guard optional provider imports/tests behind `#[cfg(feature = "provider-*")]`.

## CI & Workflow Security
- Require 40-character commit SHA pinning on every GitHub Action in `.github/workflows/**`, Node 24+ runtimes, least-privilege `permissions` blocks, and MSRV `1.93.0` + `stable` verification symmetry.
