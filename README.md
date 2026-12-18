<div align="center">
  <img src="assets/icon.svg" width="96" alt="YAPA logo" />

  # YAPA

  *Yet Another Package management Application for Fedora and openSUSE*

  [![CI](https://img.shields.io/github/actions/workflow/status/aka-0x4C3DD/rpmx/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/aka-0x4C3DD/rpmx/actions/workflows/ci.yml)
  [![Release](https://img.shields.io/github/v/release/aka-0x4C3DD/rpmx?include_prereleases&style=flat-square&label=Release)](https://github.com/aka-0x4C3DD/rpmx/releases)
  ![Rust](https://img.shields.io/badge/Rust-1.93%2B-dea584?style=flat-square&logo=rust)
  ![Safety](https://img.shields.io/badge/unsafe_code-forbid-2ec27e?style=flat-square)
  [![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-3584e4?style=flat-square)](LICENSE-MIT)

  [Overview](#overview) • [Features](#features) • [Download & Installation](#download--installation) • [Getting started](#getting-started) • [Usage](#usage) • [Architecture](#architecture) • [Configuration](#configuration) • [Verification](#verification) • [Resources](#resources)

  <br />
  <img src="assets/banner.svg" width="100%" alt="YAPA overview banner" />
</div>

**YAPA** (`io.github.aka_0x4C3DD.rpmx`) is a native GTK4 / Libadwaita desktop software manager and headless CLI (`rpmx`) for **Fedora** and **openSUSE**. It unifies mutable package managers (`dnf5`, `dnf`, `zypper`), atomic/immutable systems (`rpm-ostree`, `transactional-update`), and seven optional software providers (`flatpak`, `copr`, `obs`, `cargo-binstall`, `github-releases`, `appimage`, `tarball`) behind one two-phase workflow.

> [!TIP]
> `rpmx-gui` never links package-manager libraries directly. Every query and transaction runs through the standalone `rpmx --output json` CLI (or `flatpak-spawn --host rpmx` inside Flatpak), so terminal automation and the desktop UI share the exact same behavior.

## Overview

Linux desktops split software across native repositories, OSTree/Btrfs deployments, Flatpaks, COPR/OBS community builds, AppImages, and release archives. YAPA exposes a clean three-crate workspace across all of them without weakening system boundaries:

| Crate | Path | Role & Feature Flags |
|---|---|---|
| **`rpmx-core`** | [`crates/rpmx-core`](crates/rpmx-core) | OS & read-only root detection (`DistroInfo` + `LOGO=`), adapter/provider traits, split `rusqlite` state store, layered `config.toml` parser, resource-locked `ExecutionScheduler`, redacted diagnostics, and frozen `v1` NDJSON event schema. Default features enable all 7 optional providers; `--no-default-features` compiles native-only. |
| **`rpmx`** | [`crates/rpmx`](crates/rpmx) | Single-binary headless CLI handling source priority routing, `[verified]` provenance output, two-phase confirmation (`exit 10` -> `--yes`), commit-stage `SIGINT`/`SIGTERM` deferral, and allowlisted `pkexec` elevation. |
| **`rpmx-gui`** | [`crates/rpmx-gui`](crates/rpmx-gui) | Relm4 `0.11` + GTK4 / Libadwaita (`gnome_48`) desktop application enabled via `--features gtk`, AppStream/`.desktop`/theme/remote icon resolver (`catalog.rs`), and a display-free `--check-updates` worker for `systemd --user` timers. |

## Features

- **Mutable & Immutable Distro Support** — Automatic host detection for Fedora Workstation/Server (`dnf5`/`dnf`), Fedora Silverblue/Kinoite/CoreOS (`rpm-ostree`), openSUSE Tumbleweed/Leap (`zypper`), and openSUSE Aeon/MicroOS (`transactional-update` + Snapper).
- **Priority-Ordered Multi-Source Routing** — Searches, installs, updates, and removes across `native`, `flatpak`, `copr`, `obs`, `cargo-binstall`, `github-releases`, `appimage`, and `tarball` (`--no-default-features` builds native-only).
- **Two-Phase Transactions & Rollbacks** — Unprivileged dry-run/plan preview before every mutation (`exit 10`); explicit rollback across native deployments/snapshots, Flatpak commits (`--commit`), and SHA-256-verified backup blobs on `AppImage`/`tarball` overwrite or removal.
- **Native-First Adaptive Libadwaita UI** — Defaults to `System` theme mode (strictly honoring host GTK4/Libadwaita theme & icon theme without overriding accents or surfaces), with 7 optional built-in presets (`distro`, `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, `graphite`), `subtle`/`vivid` surfaces, optional `#RRGGBB` accents, and `comfortable`/`compact` density.
- **OS Branding, Full-Color App Icons & Provenance** — Displays the host OS logo on the Dashboard hero (host icon theme first -> bundled Fedora/openSUSE SVG -> generic fallback), full-color icons across Browse/Installed/Updates (AppStream XML/YAML, `.desktop` `Icon=`, non-symbolic theme icons, and on-demand remote icon caching), compact verified symbols beside package names (hover tooltip + accessible label), single-line desktop action buttons, `320px` drawer reflow, and `100`-row pagination tested up to `25k` packages.
- **Privacy & Privilege Hardening** — `#![forbid(unsafe_code)]`, zero root writes inside `$HOME`, 100% distro-governed mirrors, `-`-prefix option-injection guards, tarball symlink/hardlink checks, and automatic `$USER`/`$HOME`/token redaction in exported logs (**Diagnostics & Feedback**).

<div align="center">
  <img src="assets/source-pipeline.svg" width="100%" alt="YAPA multi-source priority, icon enrichment, and privilege split pipeline" />
</div>

| Provider ID | Default Enabled? | Scope & Elevation | Capabilities / Rollback / `--delete-data` |
|---|---|---|---|
| `native` | Yes (`dnf5`, `dnf`, `zypper`, `rpm-ostree`, `transactional-update`) | System (`pkexec`) | Package & `--provides` file search, upgrades (`dup` on Tumbleweed, `up` on Leap), history, deployment/Snapper rollback. |
| `flatpak` | Yes | `--user` (no root) / `--system` (`pkexec`) | AppStream metadata, remote management, previous-commit capture & rollback, `--delete-data` cleans `~/.var/app/<app-id>`. |
| `appimage` | Yes | User (`~/.local/share/rpmx/appimages`) | Basic ELF or interpreter header check, automatic `.desktop` launcher creation, `AppImageUpdate` delta support, backup rollback and `--delete-data` cleanup. |
| `tarball` | Yes | `--user` (`~/.local`) / `--system` (`/usr/local` via `--elevated-worker`) | Rejects hardlinks, device nodes and symlinks. Supports `--sha256`, a SQLite file manifest and backup rollback. |
| `copr` | Opt-in (`sources` / `--from`) | System (`pkexec`) | Shorthand & browser-URL normalization (`owner/project`), guided GUI repository trust flow. |
| `obs` | Opt-in (`sources` / `--from`) | System (`pkexec`) | Project/subproject normalization (`project:sub`), guided GUI repository trust flow. |
| `cargo-binstall` | Opt-in (`--from` or `sources.enabled`) | User (`$CARGO_HOME`) | Queries `crates.io`, inspects `.crates2.json`, installs/updates via `cargo-binstall`, removes via `cargo uninstall`. |
| `github-releases` | Opt-in (`--from` or `sources.enabled`) | User (`~/.local`) | Strict `github.com` / `objects.githubusercontent.com` HTTPS allowlist, host-arch asset selection, `--sha256` verification. |

**Removing applications** keeps user data by default. Select a provider with `--from` and use `--user` or `--system` to specify which installation to remove. On supported user installations, `--delete-data` (alias `--purge-data`) also removes the scoped data described in the [cleanup rules](docs/uninstall-and-elevation-spec.md#22-provider-support-matrix). Package rollback cannot recover deleted user data. Back up anything you need first.

For tarball installs, `security.require_sha256 = true` requires a digest at apply time. Compare it with a checksum from a trusted source. System snapshots depend on your distribution. The legacy `rollback.auto_snapshot` setting does not create one.

## Download & Installation

Download pre-built packages for `x86_64` (and portable `aarch64` archives) from [GitHub Releases](https://github.com/aka-0x4C3DD/rpmx/releases). GitHub Releases publish end-user installable packages and `SHA256SUMS.txt` (internal source archives, vendored crate bundles, and `.src.rpm` files stay inside CI, COPR, and OBS build pipelines).

### Choosing between `yapa-gui` and `yapa-cli`

| Package | Contents & Intended Use | Standalone CLI Included? |
|---|---|---|
| **`yapa-gui`** | Full **YAPA** GTK4 / Libadwaita desktop app (`rpmx-gui`), `.desktop` launcher, AppStream metainfo, SVG icon, Polkit policy, and `systemd --user` update-check units. | **Yes** in native `.rpm` and `.tar.gz` (`yapa-gui` `.rpm` sets `Provides: rpmx` and `Conflicts: yapa-cli`; no separate CLI install needed). **No** in `.flatpak` (sandbox invokes host `rpmx`). |
| **`yapa-cli`** | Headless `rpmx` CLI + Polkit policy (`io.github.aka_0x4C3DD.rpmx.policy`) for terminal/automation (`--output json`) and serving as the host CLI for the Flatpak app. | Headless CLI only (`Conflicts: yapa-gui` on RPM). |

### Release assets (`v0.1.4`)

- **Portable archives (`x86_64`, `aarch64`):** `yapa-gui-v0.1.4-linux-x86_64.tar.gz`, `yapa-gui-v0.1.4-linux-aarch64.tar.gz`, `yapa-cli-v0.1.4-linux-x86_64.tar.gz`, `yapa-cli-v0.1.4-linux-aarch64.tar.gz`
- **Fedora RPMs (`x86_64`):** `yapa-gui-0.1.4-1.fedora.x86_64.rpm`, `yapa-cli-0.1.4-1.fedora.x86_64.rpm`
- **openSUSE RPMs (`x86_64`):** `yapa-gui-0.1.4-1.opensuse.x86_64.rpm`, `yapa-cli-0.1.4-1.opensuse.x86_64.rpm`
- **Flatpak bundle (`x86_64`):** `yapa-gui-v0.1.4.flatpak`
- **Checksums:** `SHA256SUMS.txt`

> [!NOTE]
> Pre-built `.rpm` and `.flatpak` release assets target `x86_64` only. ARM64 (`aarch64`) users should use the portable `yapa-gui-v0.1.4-linux-aarch64.tar.gz` / `yapa-cli-v0.1.4-linux-aarch64.tar.gz` archives (or build RPMs locally on `aarch64` via `rpmbuild` from [`dist/rpm/rpmx.spec`](dist/rpm/rpmx.spec)).

### Verify checksums

Before installing any downloaded release file, verify it against `SHA256SUMS.txt`:

```bash
sha256sum -c --ignore-missing SHA256SUMS.txt
```

### Fedora (`.rpm`)

```bash
# Desktop GUI + bundled rpmx CLI
sudo dnf install ./yapa-gui-0.1.4-1.fedora.x86_64.rpm

# Or headless CLI only
sudo dnf install ./yapa-cli-0.1.4-1.fedora.x86_64.rpm

# Fedora Atomic / Silverblue / Kinoite (then reboot)
sudo rpm-ostree install ./yapa-gui-0.1.4-1.fedora.x86_64.rpm
```

### openSUSE (`.rpm`)

GitHub Release RPMs are unsigned; pass `--no-gpg-checks` (or confirm interactively with `sudo zypper install ...`):

```bash
# Desktop GUI + bundled rpmx CLI
sudo zypper --no-gpg-checks install ./yapa-gui-0.1.4-1.opensuse.x86_64.rpm

# Or headless CLI only
sudo zypper --no-gpg-checks install ./yapa-cli-0.1.4-1.opensuse.x86_64.rpm

# openSUSE Aeon / MicroOS (then reboot)
sudo transactional-update pkg install ./yapa-gui-0.1.4-1.opensuse.x86_64.rpm
```

### Portable `.tar.gz` (`x86_64` & `aarch64`)

Extract `yapa-gui` and launch it directly (`rpmx-gui` automatically resolves the bundled sibling `./rpmx` binary in the same directory):

```bash
mkdir -p yapa-gui && tar -xzf yapa-gui-v0.1.4-linux-x86_64.tar.gz -C yapa-gui
./yapa-gui/rpmx-gui
```

For headless CLI usage only:

```bash
mkdir -p yapa-cli && tar -xzf yapa-cli-v0.1.4-linux-x86_64.tar.gz -C yapa-cli
./yapa-cli/rpmx --version
```

> [!NOTE]
> Native distro backends (`dnf`, `dnf5`, `zypper`, `rpm-ostree`, `transactional-update`, `flatpak --system`) elevate directly via `/usr/bin/pkexec /usr/bin/<pm>`. System-scoped tarball operations (`rpmx --system install --from tarball ...`) use Polkit action `io.github.aka_0x4C3DD.rpmx.pkexec`, which requires `/usr/bin/rpmx` and `/usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy` to be installed at those fixed system paths (as done by the `.rpm` packages).

### Flatpak (`.flatpak`)

```bash
flatpak install --user ./yapa-gui-v0.1.4.flatpak
flatpak run io.github.aka_0x4C3DD.rpmx
```

> [!IMPORTANT]
> Because Flatpak sandboxes cannot access `/etc/os-release`, host package managers, `/var/lib/rpmx`, or `/usr/bin/pkexec` directly, `io.github.aka_0x4C3DD.rpmx` requests `--talk-name=org.freedesktop.Flatpak` and executes `flatpak-spawn --host rpmx`. You must have `rpmx` installed on your **host `PATH`** before launching the Flatpak:
> - Install the `yapa-cli` RPM (`sudo dnf install ./yapa-cli-0.1.4-1.fedora.x86_64.rpm` or `sudo zypper --no-gpg-checks install ./yapa-cli-0.1.4-1.opensuse.x86_64.rpm`), **or**
> - Copy `rpmx` from the CLI tarball onto host `PATH`:
>   ```bash
>   mkdir -p yapa-cli && tar -xzf yapa-cli-v0.1.4-linux-x86_64.tar.gz -C yapa-cli
>   sudo install -m 0755 yapa-cli/rpmx /usr/local/bin/rpmx
>   ```

## Getting started

<details open>
<summary><h3>Build from source</h3></summary>

Install **Rust `1.93+`**, **`gcc`** (for bundled `rusqlite`), and GTK4 / Libadwaita development headers with `pkgconf` / `pkg-config` (`gtk4-devel libadwaita-devel pkgconf` on Fedora/openSUSE; `libgtk-4-dev libadwaita-1-dev pkg-config` on Debian/Ubuntu):

```bash
git clone https://github.com/aka-0x4C3DD/rpmx.git
cd rpmx

# Build headless CLI (all 7 providers) and YAPA GTK4 desktop app
cargo build --release -p rpmx
cargo build --release -p rpmx-gui --features gtk

# Optional: native-only CLI without optional providers
cargo build --release -p rpmx --no-default-features
```

</details>

<details>
<summary><h3>Build split Fedora / openSUSE RPMs</h3></summary>

[`dist/rpm/rpmx.spec`](dist/rpm/rpmx.spec) (`Name: yapa`) builds two mutually exclusive subpackages from an offline vendored source archive: `yapa-cli` (`rpmx` CLI + Polkit policy) and standalone `yapa-gui` (YAPA desktop + bundled `rpmx` CLI + Polkit policy + `.desktop` + AppStream + hicolor icon + `systemd --user` `rpmx-update-check.{service,timer}`, with `Provides: rpmx` and `Conflicts: yapa-cli`):

```bash
sh dist/rpm/build-vendor-tarball.sh 0.1.4 /tmp/rpmx-rpm-out
# Use --define "dist .fedora" for Fedora or --define "dist .opensuse" for openSUSE
rpmbuild -ba dist/rpm/rpmx.spec --define "_sourcedir /tmp/rpmx-rpm-out" --define "dist .fedora"
```

</details>

<details>
<summary><h3>Flatpak sandbox</h3></summary>

[`dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml`](dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml) targets `org.gnome.Platform//49` and delegates host operations via `/app/bin/rpmx-via-host` (`flatpak-spawn --host rpmx`), so running the Flatpak requires `rpmx` on the host `PATH`. Run the local OSTree/Flatpak integration harness with:

```bash
sh scripts/flatpak-integration.sh /tmp/rpmx-fp-stage
```

</details>

## Usage

### CLI (`rpmx`)

```bash
# Detect host distribution, backend, upgrade mode, read-only root state, and OS logo hint
rpmx --output json detect

# List installed packages or pending updates
rpmx list --installed
rpmx list --updates

# Inspect package metadata or search by name / file capability (prints [verified] when proven)
rpmx info ripgrep
rpmx search ripgrep
rpmx search --provides /usr/bin/rg

# Two-phase install: plan unprivileged (exit 10), then commit with --yes
rpmx --output json install ripgrep
rpmx --output json --yes install ripgrep

# Remove a package, keeping user data
rpmx --yes remove ripgrep

# Preview removing a user Flatpak and its data, then confirm
rpmx --user remove --from flatpak --delete-data org.gnome.Calculator
rpmx --user --yes remove --from flatpak --delete-data org.gnome.Calculator

# Update packages or run a full system upgrade (dnf upgrade / zypper dup|up / rpm-ostree upgrade)
rpmx --yes update
rpmx --yes upgrade

# Opt-in unprivileged stretch providers
rpmx --yes install --from cargo-binstall bat
rpmx --yes install --from github-releases --sha256 <SHA256> sharkdp/fd

# Manage repositories/sources and configuration
rpmx sources list
rpmx config list
rpmx config set ui.theme system

# View merged user + system history, roll back, or export redacted diagnostics (`--export -` writes to stdout)
rpmx history
rpmx --dry-run rollback --from flatpak
rpmx diagnostics --export rpmx-diagnostics.md
```

> [!NOTE]
> With `--output json`, `rpmx` streams newline-delimited `v1` events (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) on `stdout`, sends verbose logs strictly to `stderr`, and exits with deterministic codes (`0` OK, `1` error, `2` CLI usage, `10` confirm-required, `11` unsupported distro, `12` elevation failed, `13` backend error, `14` cancelled, `15` not found). Importantly, `done.ok` is **`true` for both exit `0` (`OK`) and exit `10` (`CONFIRM_REQUIRED`)**, `false` on errors/cancellation, and mutating atomic transactions (`rpm-ostree`, `transactional-update`) set `staged: true` and `reboot_required: true`. See [`docs/events.md`](docs/events.md) for the frozen schema.

### Desktop GUI (`rpmx-gui`)

```bash
rpmx-gui                        # Launch YAPA desktop window
rpmx-gui --tab updates          # Open directly to dashboard|browse|installed|updates|sources|activity
rpmx-gui --settings             # Open Preferences dialog directly
rpmx-gui --offline              # Start in transient Offline Mode without mutating config.toml
rpmx-gui --reset-cache          # Clear cached update timestamps and downloaded AppStream icons on startup
rpmx-gui --check-updates        # Display-free background update check (used by systemd --user)
rpmx-gui --headless-smoke       # Realize GTK window inside Xvfb/Wayland smoke test and exit
rpmx-gui ./example.rpm          # Open a local .rpm, .AppImage, .tar.*, or .flatpak file
```

Keyboard shortcuts inside the app: `Ctrl+F` search/filter, `Alt+1`–`Alt+6` switch section tab, `Ctrl+O` open local package file, `F5` / `Ctrl+R` refresh active view, `Ctrl+,` preferences, `Ctrl+?` / `Ctrl+Shift+/` keyboard shortcuts dialog, `Esc` dismiss dialog, `Ctrl+Q` quit. Copy or save redacted diagnostics (`Copy Redacted Bundle`, `Save Redacted Bundle…` -> `rpmx-diagnostics.md`) or open a pre-filled zero-auth GitHub issue (`Open on GitHub` with `Copy Issue URL` fallback) from Activity via **Diagnostics & Feedback**.

## Architecture

<div align="center">
  <img src="assets/architecture.svg" width="100%" alt="YAPA system architecture and privilege boundary" />
</div>

> [!IMPORTANT]
> System state (`/var/lib/rpmx/state.db`) uses SQLite `DELETE` journal mode so unprivileged `rpmx` queries can open `0o555` root-owned directories read-only without creating `-wal` or `-shm` files, and privileged workers never write under a user's `$HOME`.

**Privilege & Polkit Boundary:** System mutations use a single `pkexec` invocation scoped by [`dist/polkit/io.github.aka_0x4C3DD.rpmx.policy`](dist/polkit/io.github.aka_0x4C3DD.rpmx.policy) (`io.github.aka_0x4C3DD.rpmx.pkexec`, requiring `auth_admin_keep` for active local sessions and pinning `/usr/bin/rpmx --elevated-worker`). See [`docs/uninstall-and-elevation-spec.md`](docs/uninstall-and-elevation-spec.md) for full path-safety, XDG cleanup, and worker validation rules.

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
    CLI-->>Sched: NDJSON start -> confirm-required -> done (ok=true, exit 10)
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

Settings merge `/etc/rpmx/config.toml` beneath `$XDG_CONFIG_HOME/rpmx/config.toml` (overridable via `$RPMX_CONFIG`) and can be managed with `rpmx config list|get|set|reset|export|import` or **Preferences** (`Ctrl+,`). Defaults generated by `RpmxConfig::to_toml()`:

```toml
[sources]
priority = ["native", "flatpak", "copr", "obs", "cargo-binstall", "github-releases", "appimage", "tarball"]
enabled = ["native", "flatpak", "appimage", "tarball"]

[flatpak]
scope = "user"                  # "user" | "system" | "ask"

[tarball]
scope = "user"                  # "user" | "system" | "ask"

[updates]
check_interval = 360            # Minutes between background update checks
notifications = true
ask_for_reboot = true
check_on_startup = true
ignored = []

[behavior]
offline = false

[appimage]
dir = ""                        # Custom AppImage directory (empty = $XDG_DATA_HOME/rpmx/appimages)
desktop_entry = true
auto_update = true

[downloads]
parallel = 5                    # 1..=20
accelerator = "auto"            # "auto" | "curl" | "aria2c"
icons = true                    # On-demand remote icon caching when online

[security]
require_sha256 = false
confirm_third_party_repos = true

[rollback]
backup_on_overwrite = true
max_backups = 10
auto_snapshot = true

[network]
timeout_secs = 120              # 5..=3600

[cache]
ttl_minutes = 60

[logs]
retention = 5
verbose = false

[ui]
startup_tab = "dashboard"       # "dashboard" | "browse" | "installed" | "updates"
density = "comfortable"         # "comfortable" | "compact"
color_scheme = "system"         # "system" | "light" | "dark"
theme = "system"                # "system" | "distro" | "cobalt" | "sage" | "nord" | "catppuccin" | "sunset" | "graphite"
surface = "subtle"              # "subtle" | "vivid"
# accent_color = "#3584e4"      # Optional #RRGGBB override (omitted by default)
browse_suggestions = true
```

## Verification

Workspace quality gates (verified against MSRV `1.93.0` and `stable`):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p rpmx --no-default-features -- -D warnings
cargo clippy -p rpmx-gui --no-default-features -- -D warnings
cargo test --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo-deny --offline --all-features check
```

Real-world & containerized verification harnesses under `scripts/`:

- [`scripts/offline-container-smoke.sh`](scripts/offline-container-smoke.sh) — Podman smoke across Fedora & openSUSE mutable images.
- [`scripts/distro-container-integration.sh`](scripts/distro-container-integration.sh) — Live CLI + GTK4/Xvfb integration across Fedora & openSUSE containers.
- [`scripts/verify-pkexec-container.sh`](scripts/verify-pkexec-container.sh) — Isolated `polkitd`/`pkexec` elevation verification.
- [`scripts/flatpak-integration.sh`](scripts/flatpak-integration.sh) — Local OSTree/Flatpak sandbox verification.
- [`scripts/vm-immutable-integration.sh`](scripts/vm-immutable-integration.sh) — 3-boot KVM tests for Fedora CoreOS & openSUSE MicroOS.
- [`scripts/run-e2e-suite.sh`](scripts/run-e2e-suite.sh) — 4-tier opaque-box E2E test suite.
- [`scripts/verify-realworld-e2e.sh`](scripts/verify-realworld-e2e.sh) — Live non-dry-run host CLI, isolated user transactions, Podman Fedora/openSUSE containers, and `gtk-mcp` GUI verification.

## Resources

- [Architecture & Polkit Security Model](docs/architecture.md)
- [Distro Adapters & Source Providers](docs/adapters.md)
- [Frozen `v1` NDJSON Event Schema & Exit Codes](docs/events.md)
- [Uninstall, Cleanup & Elevation Specification](docs/uninstall-and-elevation-spec.md)
- [UI Design System & Accessibility (`DESIGN.md`)](DESIGN.md)
- [Release & Host Verification Checklist](docs/release-checklist.md)
- [Contributing Guide](CONTRIBUTING.md)
- [Project Roadmap (`PLAN.md`)](PLAN.md)
- Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
