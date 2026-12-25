## Summary

<!-- Briefly describe what this PR changes and why. -->

## Type of Change

- [ ] Bug fix
- [ ] Feature / source provider
- [ ] Security hardening / Polkit boundary
- [ ] Documentation / CI

## Verification Checklist

- [ ] Added or updated unit / `MOCK_BACKEND` / contract tests (TDD)
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- [ ] `cargo clippy -p rpmx --no-default-features -- -D warnings`
- [ ] `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`
- [ ] `cargo test --workspace --all-features`
- [ ] `cargo test -p rpmx-core --no-default-features`
- [ ] `cargo-deny --offline --all-features check`
- [ ] Verified on MSRV `1.93.0` (or CI MSRV `1.93.0` job passes)
- [ ] Appended Run Journal entry (`docs/operations/journal.md`) if applicable
