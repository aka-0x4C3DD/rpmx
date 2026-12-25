---
title: "Security, Privilege Boundary & CI Verification"
description: "Verify Polkit privilege boundaries, input guards, redaction, feature symmetry, and SHA-pinned workflows on sensitive PRs."
type: check
when: "PRs modifying packaging/policies/**, crates/rpmx-core/src/**, crates/rpmx/src/**, crates/rpmx-gui/src/**, scripts/**, .github/workflows/**, .github/dependabot.yml, .aikido, codecov.yml, or .codacy.yml"
actions: "Verify every invariant checklist item and flag missing negative security tests or SHA-pinning regressions."
---

# Security, Privilege Boundary & CI Verification

When any listed path is changed:
- Confirm `unsafe_code = "forbid"` is preserved and `cargo geiger` reports zero `unsafe` in workspace crates (`rpmx-core`, `rpmx`, `rpmx-gui`).
- Verify Polkit `pkexec` `--elevated-worker` allowlists, `validate_non_flag` guards, tarball traversal guards, and credential/`$USER`/`$HOME` redaction have negative regression tests.
- Confirm SQLite remains in `DELETE` journal mode (never `WAL`) for read-only root DB queries.
- Confirm `--no-default-features` clippy and tests pass alongside `--all-features` on MSRV `1.93.0` and `stable`.
- Confirm all workflow actions under `.github/workflows/**` use 40-character commit SHAs, Node 24+ runtimes, and least-privilege `permissions` blocks.
