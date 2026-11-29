<img src="assets/icon.svg" width="64" height="64" alt="rpmX icon">

# rpmX

**rpmX (`io.github.aka_0x4C3DD.rpmx`)** is a native Linux software manager for **Fedora** and **openSUSE** — supporting mutable systems (`dnf`/`dnf5`, `zypper`) and immutable/atomic desktops (`rpm-ostree`, `transactional-update`) alongside multi-source routing (`flatpak`, `copr`, `obs`, `appimage`, `tarball`).

- **Rust workspace (Edition `2024`, MSRV `1.85`, `#![forbid(unsafe_code)]`):**
  - [`rpmx-core`](crates/rpmx-core/src/lib.rs) — OS detection, adapter/provider traits, embedded `rusqlite` state store, layered TOML config, redacted logging/diagnostics, and the `v1` NDJSON event schema.
  - [`rpmx`](crates/rpmx/src/main.rs) — Single-binary CLI (`rpmx --output json|text`) with two-phase `confirm-required` -> `--yes` confirmation, single `pkexec` elevation, live progress streaming, and `SIGINT`/`SIGTERM` cancellation (`exit 14`).
  - [`rpmx-gui`](crates/rpmx-gui/src/main.rs) — Phase 3 Relm4 + GTK4/libadwaita frontend spawning the CLI (scaffolding ready behind upcoming `gtk` feature).

## Quick Start

```bash
# Inspect detected OS & capabilities
cargo run -p rpmx -- --output json detect

# List updates or search by package or file capability
cargo run -p rpmx -- search ripgrep
cargo run -p rpmx -- search --provides /usr/bin/rg

# Inspect/update configuration (`config.toml`)
cargo run -p rpmx -- config list
cargo run -p rpmx -- config set downloads.parallel 8

# Two-phase install (plans first -> confirm-required exit 10 -> apply with --yes)
cargo run -p rpmx -- --output json install ripgrep
cargo run -p rpmx -- --output json --yes install ripgrep

# Export redacted logs & generate a pre-filled GitHub issue URL
cargo run -p rpmx -- diagnostics --export rpmx-diagnostics.md
```

## Build, Lint & Test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo test --workspace
cargo test -p rpmx-core --no-default-features
cargo-deny check licenses bans sources
```

Container non-mock smoke checks:
```bash
sh scripts/offline-container-smoke.sh target/debug/rpmx
```

## Documentation

- [Event Schema (`v1` NDJSON & Exit Codes)](docs/events.md)
- [Architecture & Polkit Security Model](docs/architecture.md)
- [Distro Adapters & Source Providers](docs/adapters.md)
- [Contributing Guide](CONTRIBUTING.md)
- [AI & Agent Guidelines](AGENTS.md)
- [Release VM/Host Verification Checklist](docs/release-checklist.md)
- [Run Journal](docs/journal.md)
- [Project Roadmap](PLAN.md)

## License

Dual-licensed under [`MIT`](LICENSE-MIT) or [`Apache-2.0`](LICENSE-APACHE).
