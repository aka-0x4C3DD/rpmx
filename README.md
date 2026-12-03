<p align="center">
  <img src="assets/banner.svg" width="100%" alt="YAPA — Yet Another Package management Application">
</p>

<p align="center">
  <a href="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/ci.yml"><img src="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/gui-ci.yml"><img src="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/gui-ci.yml/badge.svg" alt="GUI CI"></a>
  <a href="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/vm-immutable.yml"><img src="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/vm-immutable.yml/badge.svg" alt="Immutable VM CI"></a>
  <img src="https://img.shields.io/badge/Rust-1.93%2B%20(2024)-dea584?logo=rust" alt="Rust 1.93+">
  <img src="https://img.shields.io/badge/unsafe_code-forbid-2ec27e" alt="unsafe_code = forbid">
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-3584e4" alt="License: MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> ·
  <a href="#architecture--security-boundary">Architecture</a> ·
  <a href="#backends--multi-source-matrix">Backends &amp; Sources</a> ·
  <a href="#desktop-shell-rpmx-gui">Desktop UI</a> ·
  <a href="#v1-ndjson-contract--exit-codes">NDJSON Contract</a> ·
  <a href="#packaging--distribution">Packaging</a> ·
  <a href="#documentation">Docs</a>
</p>

---

**YAPA** (*Yet Another Package management Application*, App ID `io.github.aka_0x4C3DD.rpmx`) unifies software management across **Fedora** and **openSUSE** — spanning mutable workstations (`dnf5`, `dnf`, `zypper`), immutable/atomic desktops (`rpm-ostree`, `transactional-update`), and seven user/community software sources (`flatpak`, `copr`, `obs`, `appimage`, `tarball`, `cargo-binstall`, `github-releases`).

Rather than linking fragile C package-manager libraries into a privileged GUI process, the Relm4 / GTK4 / Libadwaita desktop shell (`rpmx-gui`) acts strictly as an unprivileged supervisor driving the headless `rpmx` CLI over a frozen `v1` NDJSON stream.

## Why YAPA?

- **Mutable & Atomic Parity:** First-class support for Fedora Workstation/Server (`dnf5`/`dnf`), Fedora Silverblue/Kinoite/CoreOS (`rpm-ostree`), openSUSE Tumbleweed/Leap (`zypper`), and openSUSE Aeon/Kalpa/MicroOS (`transactional-update` + Snapper).
- **Two-Phase Safety & Single Polkit Prompt:** Every mutating command plans unprivileged first (`exit 10` with structured package delta), then applies on `--yes` — triggering at most a single allowlisted `pkexec` prompt when system privilege is required.
- **Explicit Transaction Rollback:** Revert changes across native backends (`dnf`, `rpm-ostree`, `transactional-update`, `snapper undochange`), Flatpak commits (`flatpak update --commit`), and SHA-256-verified backup blobs for overwritten or removed `AppImage` and `tarball` installs.
- **Zero Root `$HOME` Pollution & Zero Telemetry:** System state lives in `/var/lib/rpmx/state.db` (`DELETE` journal mode so unprivileged queries read `0o555` directories without `-wal`/`-shm` creation); user state stays in `$XDG_DATA_HOME/rpmx/state.db`. Mirrors remain 100% distro-governed, and exported diagnostic logs automatically scrub `$USER`, `$HOME`, URL credentials, headers, and tokens.
- **Memory-Safe Workspace:** `#![forbid(unsafe_code)]`, `clippy::pedantic`, supply-chain/license allowlisting via [`deny.toml`](deny.toml), and feature-flag symmetry down to `--no-default-features`.

---

## Architecture & Security Boundary

<p align="center">
  <img src="assets/architecture.svg" width="100%" alt="YAPA and rpmx System Architecture and Privilege Boundary">
</p>

| Crate | Binary / Role | Key Responsibilities |
|---|---|---|
| [`crates/rpmx-core`](crates/rpmx-core) | Library (`rpmx_core`) | Host OS & read-only root detection (`distro`), frozen `v1` NDJSON schema (`events`), layered TOML config (`config`), split embedded `rusqlite` store (`state`), resource-locked `ExecutionScheduler` (`scheduler`), redacted diagnostics (`diagnostics`), native `DistroAdapter`s, and optional `SourceProvider`s. |
| [`crates/rpmx`](crates/rpmx) | `rpmx` (Headless CLI) | `clap` CLI & signal handling (`ctrlc`), source priority routing, `ask`-scope confirmation guards, commit-stage `SIGINT`/`SIGTERM` deferral (`cancellable: false`), allowlisted `pkexec` elevation, and `--elevated-worker` validation for `/usr/local` tarballs. |
| [`crates/rpmx-gui`](crates/rpmx-gui) | `rpmx-gui` (YAPA Desktop) | Relm4 `0.11` + GTK4 + Libadwaita (`gnome_48`) behind `--features gtk`. Spawns `rpmx --output json` (or `flatpak-spawn --host rpmx` inside Flatpak), renders live progress/diffs, and ships a display-free `--check-updates` mode for `systemd --user` timers. |

### Two-Phase Execution & Privilege Sequence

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
    Sched-->>User: Present Review Transaction Sheet (package delta & scope)

    User->>Sched: Approve transaction (Apply)
    Sched->>CLI: Revalidate plan (detect drift before commit)
    alt User-scoped provider (Flatpak --user, AppImage, Tarball ~/.local, Cargo, GitHub)
        Sched->>CLI: Phase 2 — rpmx --output json --yes install ...
        CLI->>Backend: Execute directly without root
        Backend->>DB: Record manifest / backup / tx_journal ($XDG_DATA_HOME)
        CLI-->>Sched: NDJSON progress -> done (exit 0)
    else System-scoped backend (dnf5, zypper, rpm-ostree, transactional-update, /usr/local tarball)
        Sched->>Sched: Acquire single Auth Slot + NativeSystem / Target lock
        Sched->>CLI: Phase 2 — rpmx --output json --yes install ripgrep
        CLI->>Polkit: Single pkexec invocation (allowlisted binary or --elevated-worker)
        alt Authorization dismissed
            Polkit-->>CLI: Exit 126 / 127
            CLI-->>Sched: NDJSON error -> done (exit 12 ELEVATION_FAILED)
        else Authorized
            Polkit->>Backend: Execute transaction (cancellable=false during commit)
            Backend->>DB: Record state / tx_journal (/var/lib/rpmx/state.db, DELETE mode)
            Backend-->>CLI: Exit 0 (or staged reboot_required=true)
            CLI-->>Sched: NDJSON progress -> done (exit 0)
        end
    end
    Sched-->>User: Toast notification + refresh Installed / Updates / History
```

---

## Backends & Multi-Source Matrix

### 1. Native Host Adapters (Always Built-In)

| Distribution Family | Adapter | Query Operations | Mutating & Rollback Operations | Reboot Model |
|---|---|---|---|---|
| **Fedora Workstation / Server** | `DnfAdapter` (`dnf5` / `dnf`) | `search`, `provides`, `info`, `list`, `check-upgrade`, `repolist`, `history` | `install`, `remove`, `upgrade` (`--assumeno` plan -> `-y` apply) | Live (`staged: false`) |
| **Fedora Atomic** *(Silverblue, Kinoite, Sericea, CoreOS)* | `RpmOstreeAdapter` (`rpm-ostree`) | `status --json`, `rpm -q --whatprovides`, `upgrade --preview` | `install`, `uninstall`, `upgrade`, `rollback` | Deployment (`staged: true`, `reboot_required: true`) |
| **openSUSE Tumbleweed / Leap** | `ZypperAdapter` (`zypper`) | `--xmlout se`, `--provides`, `info`, `lr`, `snapper list` / `zypp/history` | `in`, `rm`, `up` (Leap) / `dup` (TW), `ar`/`mr`/`rr`, `snapper undochange` | Live (`staged: false`) |
| **openSUSE Transactional** *(Aeon, Kalpa, MicroOS)* | `TransactionalUpdateAdapter` | Delegates read-only queries to `ZypperAdapter` | `transactional-update pkg install\|remove\|up\|dup`, `rollback last\|<id>` | Btrfs Snapshot (`staged: true`, `reboot_required: true`) |

### 2. Optional Multi-Source Providers (`--no-default-features` Compiles Native-Only)

| Provider ID | Cargo Feature | Default State | Privilege Scope | Capabilities & Safeguards |
|---|---|---|---|---|
| `flatpak` | `provider-flatpak` | Enabled | `--user` (unprivileged) / `--system` (`pkexec`) | AppStream/remote-ls metadata, remote management, previous-commit capture & `flatpak update --commit` rollback. |
| `copr` | `provider-copr` | Enabled *(opt-in routing)* | Fedora `dnf copr` (`pkexec`) | Normalizes `owner/project` and browser URLs; inspects project package lists via COPR API v3; guided GUI trust flow. |
| `obs` | `provider-obs` | Enabled *(opt-in routing)* | openSUSE `zypper ar` (`pkexec`) | Normalizes `project:sub`, `.repo` URLs, and `build.opensuse.org` links; guided GUI repository trust flow. |
| `appimage` | `provider-appimage` | Enabled *(opt-in routing)* | User-only (`~/.local/share/rpmx/appimages`) | ELF/AppImage header verification, automatic XDG `.desktop` launcher management, `AppImageUpdate` integration, rollback backups. |
| `tarball` | `provider-tarball` | Enabled *(opt-in routing)* | `--user` (`~/.local`) / `--system` (`/usr/local` via `--elevated-worker`) | Rejects hardlinks, device nodes, path traversal, and escaping symlinks; optional `--sha256`; SQLite file manifest & rollback blobs. |
| `cargo-binstall` | `provider-cargo-binstall` | Built-in *(opt-in routing)* | User-only (`$CARGO_HOME`) | Queries `crates.io` JSON, inspects `.crates2.json`, plans via `--dry-run`, installs/updates via `cargo-binstall`, removes via `cargo uninstall`. |
| `github-releases` | `provider-github-releases` | Built-in *(opt-in routing)* | User-only (`~/.local` / `appimages`) | Strict `github.com` / `objects.githubusercontent.com` HTTPS allowlist, host-arch asset scoring, `--sha256` verification, delegates to verified `tarball`/`appimage` installers. |

### 3. Target & Source Routing Flow

```mermaid
flowchart TD
    In["CLI / GUI Target Input"] --> FromCheck{"Explicit --from flag?"}
    FromCheck -- "Yes" --> Direct["Dispatch to requested SourceProvider"]
    FromCheck -- "No" --> ExtCheck{"File path or URL signature?"}

    ExtCheck -- ".rpm or local path" --> Native["Native DistroAdapter (dnf5 / zypper / rpm-ostree / transactional-update)"]
    ExtCheck -- ".flatpak / .flatpakref" --> FP["FlatpakProvider"]
    ExtCheck -- ".AppImage" --> AI["AppImageProvider"]
    ExtCheck -- ".tar.gz / .tar.xz / .tar.zst / .tgz" --> TB["TarballProvider"]
    ExtCheck -- "https://github.com/owner/repo" --> GH["GithubReleasesProvider"]

    ExtCheck -- "Package identifier" --> Priority["Iterate ordered sources.priority ∩ sources.enabled"]
    Priority --> Probe{"First provider where plan() or info() matches"}
    Probe --> Direct
```

---

## Quick Start

### Prerequisites (Source Build)

- **Rust `1.93+`** (`rustup` or distro toolchain) and **`gcc`** (for embedded `rusqlite` SQLite compilation).
- **For `rpmx-gui` (`--features gtk`):** `gtk4` and `libadwaita-1` development headers (`gtk4-devel libadwaita-devel` on Fedora/openSUSE; `libgtk-4-dev libadwaita-1-dev` on Debian/Ubuntu).

### Headless CLI (`rpmx`)

```bash
# 1. Detect host OS, package manager, upgrade mode, and immutable root status
cargo run -p rpmx -- --output json detect

# 2. Search packages or locate which package provides a file/capability
cargo run -p rpmx -- search ripgrep
cargo run -p rpmx -- search --provides /usr/bin/rg

# 3. Two-phase install: phase 1 plans unprivileged (exits 10); phase 2 commits with --yes
cargo run -p rpmx -- --output json install ripgrep
cargo run -p rpmx -- --output json --yes install ripgrep

# 4. Install from opt-in user sources without root privileges
cargo run -p rpmx -- --yes install --from cargo-binstall bat
cargo run -p rpmx -- --yes install --from github-releases --sha256 <HEX_DIGEST> sharkdp/fd

# 5. Inspect merged user + system history and roll back a transaction
cargo run -p rpmx -- history
cargo run -p rpmx -- --dry-run rollback --from flatpak

# 6. Export a scrubbed diagnostic bundle for bug reports
cargo run -p rpmx -- diagnostics --export yapa-diagnostics.md
```

### Desktop Application (`rpmx-gui`)

```bash
# Build and launch YAPA desktop UI
cargo run -p rpmx-gui --features gtk

# Jump directly to Updates, Preferences, or run in transient Offline Mode
cargo run -p rpmx-gui --features gtk -- --tab updates
cargo run -p rpmx-gui --features gtk -- --settings
cargo run -p rpmx-gui --features gtk -- --offline

# Display-free background update check (used by rpmx-update-check.timer)
cargo run -p rpmx-gui -- --check-updates
```

---

## Desktop Shell (`rpmx-gui`)

Built on **Relm4 `0.11` + GTK4 + Libadwaita (`gnome_48`)** and documented in [`DESIGN.md`](DESIGN.md):

- **Multi-Theme Semantic Token Engine:** 8 built-in presets (`distro` auto Fedora Cobalt / openSUSE Sage, `system`, `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, `graphite`), `subtle` vs `vivid` surface tinting, and custom `#RRGGBB` accent overrides with automatic contrast foreground computation.
- **Responsive & Accessible (`320px` -> `1920px+`):** Sidebar collapses cleanly below `720sp` via `adw::Breakpoint`; wraps badges/actions via `adw::WrapBox` with zero horizontal clipping; escapes untrusted package strings (`use_markup(false)`); paginates `10k+`/`25k`-item streams smoothly.
- **Scoped Concurrency & Task Centre:** Runs non-conflicting operations in parallel (e.g., native `dnf5` alongside user `Flatpak` or `AppImage` installs) while masking only contended controls and deferring cancellation during non-interruptible commit stages.

| Shortcut | Action |
|---|---|
| `Ctrl+F` | Focus package search on **Browse** |
| `Ctrl+O` | Open local package file (`.rpm`, `.flatpak`, `.AppImage`, `.tar.*`) |
| `F5` | Refresh active view |
| `Ctrl+,` | Open instant-apply 3-page **Preferences** |
| `Ctrl+?` | Open keyboard shortcuts window |
| `Ctrl+Q` / `Esc` | Quit application / close active dialog |

### Task Scheduler State Machine & Commit-Stage Signal Safety

```mermaid
stateDiagram-v2
    [*] --> Queued: Enqueue task (check resource locks)
    Queued --> Cancelled: User cancels before spawn
    Queued --> ValidatingPlan: Locks acquired, run Phase 1 plan()

    ValidatingPlan --> AwaitingConfirmation: Exit 10 (confirm-required)
    ValidatingPlan --> Failed: Backend / not-found error

    AwaitingConfirmation --> Cancelled: User dismisses Review Sheet
    AwaitingConfirmation --> AwaitingAuthorization: User clicks Apply (requires_elevation=true)
    AwaitingConfirmation --> Running: User clicks Apply (unprivileged user scope)

    AwaitingAuthorization --> ElevationDenied: Polkit prompt dismissed (exit 12)
    AwaitingAuthorization --> Running: Polkit authorized

    Running --> Cancelling: User cancels while cancellable=true (download/fetch)
    Cancelling --> Cancelled: Subprocess reaped (exit 14)

    Running --> RunningNonInterruptible: Backend enters RPM / OSTree commit stage (cancellable=false)
    note right of RunningNonInterruptible
        Cancel button masked & SIGINT/SIGTERM
        deferred until transaction completes
    end note

    Running --> Succeeded: Exit 0 (live system)
    RunningNonInterruptible --> Succeeded: Exit 0 (live system)
    RunningNonInterruptible --> RebootRequired: Exit 0 (staged atomic deployment)
    Running --> Failed: Non-zero backend exit
    RunningNonInterruptible --> Failed: Non-zero backend exit
```

---

## `v1` NDJSON Contract & Exit Codes

Every `--output json` command emits newline-delimited `v1` JSON objects on `stdout` (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) while keeping verbose logs strictly on `stderr` (full spec in [`docs/events.md`](docs/events.md)):

```json
{"event":"v1","ts":"2026-12-03T10:00:00Z","type":"start","command":"install","dry_run":false,"elevated":false}
{"event":"v1","ts":"2026-12-03T10:00:01Z","type":"confirm-required","action":"install","source":"native","requires_elevation":true,"reboot_required":false,"summary":"Install 1 package (ripgrep)","changes":[{"action":"install","name":"ripgrep","version":"14.1.1","source":"native"}]}
{"event":"v1","ts":"2026-12-03T10:00:01Z","type":"done","ok":false,"exit_code":10,"staged":false,"reboot_required":false}
```

| Exit Code | Constant | Meaning |
|---|---|---|
| `0` | `OK` | Command completed successfully. |
| `1` | `GENERAL_ERROR` | Unclassified runtime, I/O, or unsupported-operation error. |
| `2` | `CLI_USAGE` | Invalid CLI arguments or flags (`clap` validation). |
| `10` | `CONFIRM_REQUIRED` | Phase-1 plan succeeded; re-run with `--yes` to apply. |
| `11` | `UNSUPPORTED_DISTRO` | Host OS is not a supported Fedora or openSUSE variant. |
| `12` | `ELEVATION_FAILED` | `pkexec` / Polkit authentication was dismissed or unavailable. |
| `13` | `BACKEND_ERROR` | Underlying package manager exited non-zero. |
| `14` | `CANCELLED` | Operation interrupted cleanly via `SIGINT` or `SIGTERM`. |
| `15` | `NOT_FOUND` | Requested package, transaction, or source was not found. |

---

## Configuration (`config.toml`)

Configuration layers system defaults (`/etc/rpmx/config.toml`) beneath user overrides (`$XDG_CONFIG_HOME/rpmx/config.toml`) and can be managed via `rpmx config list|get|set|reset|export|import` or the GUI **Preferences** dialog:

```toml
[sources]
priority = ["native", "flatpak", "copr", "obs", "appimage", "tarball", "cargo-binstall", "github-releases"]
enabled = ["native", "flatpak"]

[flatpak]
scope = "user"          # "user" | "system" | "ask"

[tarball]
scope = "user"          # "user" | "system" | "ask"

[downloads]
parallel = 5            # Passed to dnf/dnf5 max_parallel_downloads & bounded provider fetches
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

---

## Packaging & Distribution

| Target | Manifest / Script | Details |
|---|---|---|
| **Fedora & openSUSE Split RPMs** | [`dist/rpm/rpmx.spec`](dist/rpm/rpmx.spec)<br>[`dist/rpm/build-vendor-tarball.sh`](dist/rpm/build-vendor-tarball.sh) | Builds offline vendored `rpmx` (headless CLI + Polkit policy) and `rpmx-gui` (YAPA GTK4 desktop + `.desktop` + AppStream + hicolor SVG icon + `systemd --user` units, `Requires: rpmx = %{version}-%{release}`). |
| **Flatpak / Flathub** | [`dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml`](dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml) | Targets `org.gnome.Platform//49` with `--talk-name=org.freedesktop.Flatpak`, delegating host package operations via `flatpak-spawn --host rpmx`. |
| **Polkit Action Policy** | [`dist/polkit/io.github.aka_0x4C3DD.rpmx.policy`](dist/polkit/io.github.aka_0x4C3DD.rpmx.policy) | Restricts `io.github.aka_0x4C3DD.rpmx.pkexec` strictly to `/usr/bin/rpmx --elevated-worker` (`auth_admin_keep`). |
| **AppStream & Desktop Entry** | [`dist/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml`](dist/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml)<br>[`dist/applications/io.github.aka_0x4C3DD.rpmx.desktop`](dist/applications/io.github.aka_0x4C3DD.rpmx.desktop) | Validated with `appstreamcli validate --no-net --pedantic` and `desktop-file-validate`. |
| **Automated Tag Releases** | [`.github/workflows/release.yml`](.github/workflows/release.yml) | Builds `x86_64` & `aarch64` archives, Fedora & openSUSE RPMs/SRPMs, Flatpak bundles, `SHA256SUMS.txt`, GitHub Releases, and optional Fedora COPR / openSUSE OBS submissions on `cli-v*` and `gui-v*` tags. |

Build offline RPM source + vendor archives locally:

```bash
sh dist/rpm/build-vendor-tarball.sh 0.1.0 /tmp/rpmx-rpm-out
```

### Automated Tag-to-Release Pipeline (`release.yml`)

```mermaid
flowchart LR
    Tag["Push cli-v* or gui-v* tag"] --> Verify["verify-and-source (fmt, desktop/AppStream validate, cargo vendor, git-cliff)"]
    Verify --> BinX64["build-binaries (x86_64)"]
    Verify --> BinArm["build-binaries (aarch64)"]
    Verify --> RpmFed["build-rpm (Fedora Podman)"]
    Verify --> RpmSuse["build-rpm (openSUSE Podman)"]
    Verify --> Flatpak["build-flatpak (Leap 16.0 -> GNOME Platform 49)"]

    BinX64 & BinArm & RpmFed & RpmSuse & Flatpak --> Publish["publish-release (SHA256SUMS.txt + GitHub Release)"]
    Publish --> Copr["Fedora COPR (copr-cli SRPM build)"]
    Publish --> Obs["openSUSE OBS (osc commit sources + vendor)"]
```

---

## Development & Verification Gate

Run the workspace verification gate (enforced across `stable` and MSRV `1.93.0`):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo-deny --offline --all-features check
```

Container, Flatpak, and immutable VM integration harnesses:

```bash
sh scripts/offline-container-smoke.sh target/debug/rpmx
sh scripts/distro-container-integration.sh fedora
sh scripts/flatpak-integration.sh /tmp/rpmx-fp-stage
sh scripts/vm-immutable-integration.sh coreos
```

---

## Documentation

- [**Architecture & Polkit Privilege Model**](docs/architecture.md)
- [**Distro Adapters & Source Providers**](docs/adapters.md)
- [**`v1` NDJSON Event Schema & Exit Codes**](docs/events.md)
- [**UI Design System & Accessibility (`DESIGN.md`)**](DESIGN.md)
- [**Release & Host Verification Checklist**](docs/release-checklist.md)
- [**Engineering Run Journal**](docs/journal.md)
- [**Project Roadmap (`PLAN.md`)**](PLAN.md)
- [**Contributing Guide**](CONTRIBUTING.md) · [**Agent Guidelines (`AGENTS.md`)**](AGENTS.md)

## License

Dual-licensed under either of:

- **Apache License, Version 2.0** ([`LICENSE-APACHE`](LICENSE-APACHE))
- **MIT License** ([`LICENSE-MIT`](LICENSE-MIT))

at your option.
