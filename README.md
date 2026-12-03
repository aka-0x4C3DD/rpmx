<div align="center">
  <img src="assets/icon.svg" width="96" alt="YAPA logo" />

  # YAPA

  *Yet Another Package management Application for Fedora and openSUSE*

  [![CI](https://img.shields.io/github/actions/workflow/status/aka-0x4C3DD/rpmx/ci.yml?style=flat-square&label=CI)](https://github.com/aka-0x4C3DD/rpmx/actions/workflows/ci.yml)
  [![GUI CI](https://img.shields.io/github/actions/workflow/status/aka-0x4C3DD/rpmx/gui-ci.yml?style=flat-square&label=GUI%20CI)](https://github.com/aka-0x4C3DD/rpmx/actions/workflows/gui-ci.yml)
  [![Immutable VM CI](https://img.shields.io/github/actions/workflow/status/aka-0x4C3DD/rpmx/vm-immutable.yml?style=flat-square&label=Immutable%20VM)](https://github.com/aka-0x4C3DD/rpmx/actions/workflows/vm-immutable.yml)
  ![Rust](https://img.shields.io/badge/Rust-1.93%2B-dea584?style=flat-square&logo=rust)
  ![Safety](https://img.shields.io/badge/unsafe_code-forbid-2ec27e?style=flat-square)
  [![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-3584e4?style=flat-square)](LICENSE-MIT)

  [Overview](#overview) • [Features](#features) • [Getting started](#getting-started) • [Usage](#usage) • [Architecture](#architecture) • [Configuration](#configuration) • [Resources](#resources)

  <br />
  <img src="assets/banner.svg" width="100%" alt="YAPA overview banner" />
</div>

**YAPA** (`io.github.aka_0x4C3DD.rpmx`) is a native GTK4 / Libadwaita desktop software manager and headless CLI (`rpmx`) for **Fedora** and **openSUSE**. It unifies mutable package managers (`dnf5`, `dnf`, `zypper`), atomic/immutable systems (`rpm-ostree`, `transactional-update`), and seven optional software sources (`flatpak`, `copr`, `obs`, `appimage`, `tarball`, `cargo-binstall`, `github-releases`) behind one consistent workflow.

> [!TIP]
> `rpmx-gui` never links package-manager libraries directly. Every query and transaction runs through the standalone `rpmx --output json` CLI (or `flatpak-spawn --host rpmx` inside Flatpak), so terminal scripts and the desktop UI share the exact same behavior.

## Overview

Linux desktops split software across native repositories, OSTree/Btrfs deployments, Flatpaks, COPR/OBS community builds, AppImages, and release archives. YAPA provides one interface across all of them without weakening system boundaries:

- **`rpmx-core`** (`crates/rpmx-core`) — OS & read-only root detection, adapter/provider traits, split `rusqlite` state store, layered `config.toml` parser, resource-locked `ExecutionScheduler`, redacted diagnostics, and the frozen `v1` NDJSON event schema.
- **`rpmx`** (`crates/rpmx`) — Single-binary headless CLI handling source priority routing, two-phase confirmation (`exit 10` -> `--yes`), commit-stage `SIGINT`/`SIGTERM` deferral, and allowlisted `pkexec` elevation.
- **`rpmx-gui`** (`crates/rpmx-gui`) — Relm4 `0.11` + GTK4 / Libadwaita (`gnome_48`) desktop application enabled via `--features gtk`, plus a display-free `--check-updates` worker for `systemd --user` timers.

## Features

- **Mutable & Immutable Distro Support** — Automatic host detection for Fedora Workstation/Server (`dnf5`/`dnf`), Fedora Silverblue/Kinoite/CoreOS (`rpm-ostree`), openSUSE Tumbleweed/Leap (`zypper`), and openSUSE Aeon/MicroOS (`transactional-update` + Snapper).
- **Multi-Source Routing** — Priority-ordered search, install, update, and removal across `native`, `flatpak`, `copr`, `obs`, `appimage`, `tarball`, `cargo-binstall`, and `github-releases` (`--no-default-features` compiles native-only).
- **Two-Phase Transactions & Rollbacks** — Unprivileged dry-run/plan preview before every mutation; explicit rollback across native deployments/snapshots, Flatpak commits (`--commit`), and SHA-256-verified backup blobs on `AppImage`/`tarball` overwrite or removal.
- **Adaptive Libadwaita UI** — Eight built-in theme presets (`distro`, `system`, `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, `graphite`), `subtle`/`vivid` surfaces, custom `#RRGGBB` accents, `320px` mobile drawer reflow, and smooth `25k`-package pagination.
- **Privacy & Privilege Hardening** — `#![forbid(unsafe_code)]`, zero root writes inside `$HOME`, 100% distro-governed mirrors, `-`-prefix option-injection guards, tarball symlink/hardlink checks, and automatic `$USER`/`$HOME`/token redaction in exported logs.

| Source / Adapter | Scope & Elevation | Highlights |
|---|---|---|
| `native` (`dnf5`, `dnf`, `zypper`, `rpm-ostree`, `transactional-update`) | System (`pkexec`) | Package & `--provides` file search, upgrades (`dup` on Tumbleweed, `up` on Leap), history, deployment/Snapper rollback. |
| `flatpak` | `--user` (no root) / `--system` (`pkexec`) | AppStream metadata, remote management, previous-commit capture & rollback. |
| `copr` / `obs` | System (`pkexec`) | Shorthand & browser-URL normalization (`owner/project`, `project:sub`), guided GUI repository trust flow. |
| `appimage` | User (`~/.local/share/rpmx/appimages`) | ELF/AppImage header check, automatic `.desktop` launcher creation, `AppImageUpdate` delta support. |
| `tarball` | `--user` (`~/.local`) / `--system` (`/usr/local`) | Rejects hardlinks, device nodes, and escaping symlinks; optional `--sha256`; SQLite file manifest. |
| `cargo-binstall` | User (`$CARGO_HOME`, opt-in) | Queries `crates.io`, inspects `.crates2.json`, installs/updates via `cargo-binstall`, removes via `cargo uninstall`. |
| `github-releases` | User (`~/.local`, opt-in) | Strict `github.com` / `objects.githubusercontent.com` HTTPS allowlist, host-arch asset selection, `--sha256` verification. |

## Getting started

<details open>
<summary><h3>Build from source</h3></summary>

Install **Rust `1.93+`**, **`gcc`** (for bundled `rusqlite`), and GTK4 / Libadwaita development headers (`gtk4-devel libadwaita-devel` on Fedora/openSUSE):

```bash
git clone https://github.com/aka-0x4C3DD/rpmx.git
cd rpmx

# Build headless CLI and YAPA GTK4 desktop app
cargo build --release -p rpmx
cargo build --release -p rpmx-gui --features gtk
```

</details>

<details>
<summary><h3>Build split Fedora / openSUSE RPMs</h3></summary>

[`dist/rpm/rpmx.spec`](dist/rpm/rpmx.spec) builds two subpackages from an offline vendored source archive: `rpmx` (CLI + Polkit policy) and `rpmx-gui` (YAPA desktop + `.desktop` + AppStream + hicolor icon + `systemd --user` timer):

```bash
sh dist/rpm/build-vendor-tarball.sh 0.1.0 /tmp/rpmx-rpm-out
rpmbuild -ba dist/rpm/rpmx.spec --define "_sourcedir /tmp/rpmx-rpm-out"
```

</details>

<details>
<summary><h3>Flatpak sandbox</h3></summary>

[`dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml`](dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml) targets `org.gnome.Platform//49` and delegates host operations via `flatpak-spawn --host rpmx`. Run the local OSTree/Flatpak integration harness with:

```bash
sh scripts/flatpak-integration.sh /tmp/rpmx-fp-stage
```

</details>

## Usage

### CLI (`rpmx`)

```bash
# Detect host distribution, backend, upgrade mode, and read-only root state
rpmx --output json detect

# Search by package name or file/capability provider
rpmx search ripgrep
rpmx search --provides /usr/bin/rg

# Two-phase install: plan unprivileged (exit 10), then commit with --yes
rpmx --output json install ripgrep
rpmx --output json --yes install ripgrep

# Install unprivileged user packages from opt-in stretch sources
rpmx --yes install --from cargo-binstall bat
rpmx --yes install --from github-releases --sha256 <SHA256> sharkdp/fd

# View merged user + system history, roll back, or export scrubbed diagnostics
rpmx history
rpmx --dry-run rollback --from flatpak
rpmx diagnostics --export yapa-diagnostics.md
```

> [!NOTE]
> With `--output json`, `rpmx` streams newline-delimited `v1` events (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) on `stdout` and exits with deterministic codes (`0` OK, `1` error, `2` CLI usage, `10` confirm-required, `11` unsupported distro, `12` elevation failed, `13` backend error, `14` cancelled, `15` not found). See [`docs/events.md`](docs/events.md) for the full schema.

### Desktop GUI (`rpmx-gui`)

```bash
rpmx-gui                        # Launch YAPA desktop window
rpmx-gui --tab updates          # Open directly to dashboard|browse|installed|updates|sources|activity
rpmx-gui --settings             # Open Preferences dialog directly
rpmx-gui --offline              # Start in transient Offline Mode without mutating config.toml
rpmx-gui --check-updates        # Display-free background update check (used by systemd --user)
```

Keyboard shortcuts inside the app: `Ctrl+F` search, `Ctrl+O` open local package file, `F5` refresh, `Ctrl+,` preferences, `Ctrl+?` shortcuts window, `Ctrl+Q` quit.

## Architecture

<div align="center">
  <img src="assets/architecture.svg" width="100%" alt="YAPA system architecture and privilege boundary" />
</div>

> [!IMPORTANT]
> System state (`/var/lib/rpmx/state.db`) uses SQLite `DELETE` journal mode so unprivileged `rpmx` queries can open `0o555` root-owned directories read-only without creating `-wal` or `-shm` files, and privileged workers never touch a user's `$HOME`.

### Two-phase execution & Polkit sequence

```mermaid
sequenceDiagram
    autonumber
    actor User as User / YAPA GUI
    participant Sched as ExecutionScheduler
    participant CLI as rpmx CLI (Unprivileged)
    participant Polkit as Polkit (pkexec)
    participant Backend as Backend / Elevated Worker
    participant DB as Split rusqlite State DB

    User->>Sched: Request install / update / remove / rollback
    Sched->>CLI: Phase 1 — rpmx --output json install ripgrep
    CLI-->>Sched: NDJSON start -> confirm-required -> done (exit 10)
    Sched-->>User: Present Review Sheet (package delta & scope)

    User->>Sched: Approve transaction (Apply)
    Sched->>CLI: Revalidate plan (detect drift before commit)
    alt User-scoped provider (Flatpak --user, AppImage, Tarball ~/.local, Cargo, GitHub)
        Sched->>CLI: Phase 2 — rpmx --output json --yes install ...
        CLI->>Backend: Execute directly without root
        Backend->>DB: Record manifest / tx_journal ($XDG_DATA_HOME/rpmx/state.db)
        CLI-->>Sched: NDJSON progress -> done (exit 0)
    else System-scoped backend (dnf5, zypper, rpm-ostree, transactional-update, /usr/local tarball)
        Sched->>Sched: Acquire single Auth Slot + scoped resource lock
        Sched->>CLI: Phase 2 — rpmx --output json --yes install ripgrep
        CLI->>Polkit: Single pkexec call (allowlisted binary or --elevated-worker)
        Polkit->>Backend: Execute transaction (cancellable=false during commit)
        Backend->>DB: Record state / tx_journal (/var/lib/rpmx/state.db)
        CLI-->>Sched: NDJSON progress -> done (exit 0 or staged reboot)
    end
```

<details>
<summary><strong>Target routing &amp; scheduler state machine diagrams</strong></summary>

```mermaid
flowchart TD
    In["CLI / GUI Target Input"] --> FromCheck{"Explicit --from flag?"}
    FromCheck -- "Yes" --> Direct["Dispatch to requested SourceProvider"]
    FromCheck -- "No" --> ExtCheck{"File path or URL signature?"}

    ExtCheck -- ".rpm or local path" --> Native["Native DistroAdapter"]
    ExtCheck -- ".flatpak / .flatpakref" --> FP["FlatpakProvider"]
    ExtCheck -- ".AppImage" --> AI["AppImageProvider"]
    ExtCheck -- ".tar.gz / .tar.xz / .tar.zst / .tgz" --> TB["TarballProvider"]
    ExtCheck -- "https://github.com/owner/repo" --> GH["GithubReleasesProvider"]
    ExtCheck -- "Package identifier" --> Priority["Iterate ordered sources.priority ∩ sources.enabled"]
    Priority --> Direct
```

```mermaid
stateDiagram-v2
    [*] --> Queued: Enqueue task
    Queued --> Cancelled: Cancelled before spawn
    Queued --> ValidatingPlan: Locks acquired, run Phase 1 plan()
    ValidatingPlan --> AwaitingConfirmation: Exit 10 (confirm-required)
    ValidatingPlan --> Failed: Error
    AwaitingConfirmation --> Cancelled: Dismissed
    AwaitingConfirmation --> AwaitingAuthorization: Apply (requires_elevation=true)
    AwaitingConfirmation --> Running: Apply (user scope)
    AwaitingAuthorization --> ElevationDenied: Polkit dismissed (exit 12)
    AwaitingAuthorization --> Running: Polkit authorized
    Running --> Cancelling: Cancel while cancellable=true
    Cancelling --> Cancelled: Reaped (exit 14)
    Running --> RunningNonInterruptible: Commit stage (cancellable=false, signals deferred)
    Running --> Succeeded: Exit 0
    RunningNonInterruptible --> Succeeded: Exit 0 (live)
    RunningNonInterruptible --> RebootRequired: Exit 0 (staged atomic)
    Running --> Failed: Non-zero exit
    RunningNonInterruptible --> Failed: Non-zero exit
```

</details>

## Configuration

Settings merge `/etc/rpmx/config.toml` beneath `$XDG_CONFIG_HOME/rpmx/config.toml` and can be edited via `rpmx config list|get|set|reset|export|import` or **Preferences** (`Ctrl+,`):

```toml
[sources]
priority = ["native", "flatpak", "copr", "obs", "appimage", "tarball", "cargo-binstall", "github-releases"]
enabled = ["native", "flatpak"]

[flatpak]
scope = "user"          # "user" | "system" | "ask"

[tarball]
scope = "user"          # "user" | "system" | "ask"

[downloads]
parallel = 5
accelerator = "auto"    # "auto" | "curl" | "aria2c"

[rollback]
backup_on_overwrite = true
max_backups = 5

[network]
offline = false
timeout_secs = 120

[ui]
startup_tab = "dashboard"
theme = "distro"        # "distro" | "system" | "cobalt" | "sage" | "nord" | "catppuccin" | "sunset" | "graphite"
surface = "subtle"      # "subtle" | "vivid"
```

## Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo-deny --offline --all-features check
```

## Resources

- [Architecture & Polkit Security Model](docs/architecture.md)
- [Distro Adapters & Source Providers](docs/adapters.md)
- [Frozen `v1` NDJSON Event Schema & Exit Codes](docs/events.md)
- [UI Design System & Accessibility (`DESIGN.md`)](DESIGN.md)
- [Release & Host Verification Checklist](docs/release-checklist.md)
- [Project Roadmap (`PLAN.md`)](PLAN.md)
