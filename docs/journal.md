# rpmX Run Journal

Chronological record of every completed engineering run: **Before**, **During**, and **End**.

---

## 2026-11-29 — Phase 0 Scaffolding & Plan Alignment (`main` @ `5e83f8a`, `chore/toolchain-and-ci` @ `31f99df`)
- **Before:** Repository contained only `PLAN.md`, `README.md`, and `assets/icon.svg`.
- **During:** Resolved 11 architectural decisions via `/grill-me`, updated `PLAN.md`, wrote `docs/events.md` (`v1` NDJSON schema & exit codes), scaffolded workspace crates (`rpmx-core`, `rpmx`, `rpmx-gui`), added `.github/workflows/ci.yml`, `rust-toolchain.toml` (`1.85`), `deny.toml`, and `MIT OR Apache-2.0` licenses.
- **End:** Workspace compiled cleanly on `rustc 1.100.0` with 5 passing tests and `cargo-deny` CI gate configured.

## 2026-11-29 — Phase 1 `rpmx detect` & Hardening (`feat/phase-1-detect` @ `f4e356f`..`a700937`)
- **Before:** `rpmx` CLI only had Phase 0 scaffolds and no `os-release` or atomic-system detection.
- **During:** Applied `ponytail` (`full`) and strict TDD: trimmed premature CLI stubs, added `rpmx_core::distro` (`dnf`/`dnf5`, `rpm-ostree`, `zypper`, `transactional-update` + `/proc/self/mounts` read-only rootfs + Unix `+x` executable check), added `tests/fixtures/os-release/*`, fixed `deny.toml` / crate version specs, and fixed two MSRV `1.85` issues (`let`-chain and `clippy::similar_names`).
- **End:** 25/25 tests passed locally (`rustc 1.100.0`) and in `rust:1.85`, `fedora:latest`, and `opensuse/tumbleweed:latest` containers; `cargo-deny` passed; `rpmx detect` verified live in Fedora 45, Tumbleweed, and Leap 15.6 containers.

## 2026-11-29 — `rustup` Verification, Run-Journal Rule & Phase 1 Adapters (`feat/phase-1-adapters`)
- **Before:** User ran `rustup` installer in the project folder; `~/.cargo/bin` had `rustup` with `stable`/`1.95` but lacked the `1.85` toolchain pinned in `rust-toolchain.toml`, and `rpmx` only implemented `detect` with no package-manager adapters.
- **During:** Installed Rust `1.85.1` (`rustfmt`, `clippy`) via `rustup`, verified `zsh` resolves `~/.cargo/bin` (`1.85.1`) ahead of `/usr/bin/rustc`, added the run-journal rule to `GEMINI.md` and created `docs/journal.md`, then implemented `rpmx_core::adapter` (`DistroAdapter`, `SystemRunner` with `MOCK_BACKEND` + `pkexec`, `DnfAdapter`, `RpmOstreeAdapter`, `ZypperAdapter`, `TransactionalUpdateAdapter`) and all Phase 1 CLI subcommands (`list`, `info`, `search`, `install`, `remove`, `update`, `upgrade`, `sources`, `history`, `rollback`) via strict TDD (`plan` -> `confirm-required` exit `10` -> `--yes` -> `apply`).
- **End:** `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace --offline` passed on native `rustc 1.85.1` (`37 passed, 0 failed`).

## 2026-11-29 — Live Container Smoke Hardening & Verification (`feat/phase-1-adapters` @ `e69c007`)
- **Before:** Phase 1 adapters (`1b345c2`, 37 tests) had not yet passed live `dnf5`/`zypper` container smoke checks (`dnf5` section headers/timestamps/multi-arch search duplicates, `snapper`-less openSUSE history, container root UID in elevation tests, and `BrokenPipe` stdout panics remained).
- **During:** Reviewed `e69c007` fixes (`parse_dnf_info`, `parse_dnf_history`/`parse_dnf5_history_row`, deduplicated `parse_dnf_search`, `suse_history`/`parse_zypp_history`, `write_stdout_line`, plus 5 TDD tests in `adapter_contract.rs` and `cli_adapters.rs`), verified completed container logs (`rust:1.85` + `opensuse/leap:15.6`, `fedora:latest` Fedora 45, `opensuse/tumbleweed:latest`), re-ran all local MSRV `1.85.1` gates and `cargo-deny`, and updated `PLAN.md`.
- **End:** On `feat/phase-1-adapters`, local `rustc 1.85.1` (`fmt`, `clippy -D warnings`, `42 passed, 0 failed`), `cargo deny --offline check` (`advisories ok, bans ok, licenses ok, sources ok`), `rust:1.85` container (`42 passed`), and Fedora 45 / openSUSE Tumbleweed / openSUSE Leap 15.6 live CLI checks all pass (`rpm-ostree` and `transactional-update` remain mock/contract-tested only).
