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
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo clippy -p rpmx --no-default-features -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo test -p rpmx-core --no-default-features`
- [ ] `cargo-deny check licenses bans sources`
- [ ] Appended Run Journal entry (`docs/journal.md`) if applicable
