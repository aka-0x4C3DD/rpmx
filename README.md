<div align="center">
  <img src="assets/app/icon.svg" width="92" alt="YAPA logo" />

  <h1 id="yapa--rpmx">YAPA · <code>rpmx</code></h1>

  <p><strong>Yet Another Package management Application for Fedora &amp; openSUSE</strong><br />
  One policy-safe GTK4 / Libadwaita desktop app and headless NDJSON CLI spanning mutable, atomic, and user-space software sources.</p>

  <p>
    <a href="https://github.com/aka-0x4C3DD/rpmx/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/aka-0x4C3DD/rpmx/ci.yml?branch=main&style=flat-square&label=CI" alt="CI" /></a>
    <a href="https://github.com/aka-0x4C3DD/rpmx/releases"><img src="https://img.shields.io/github/v/release/aka-0x4C3DD/rpmx?include_prereleases&style=flat-square&label=Release" alt="Release" /></a>
    <img src="https://img.shields.io/badge/Rust-1.93%2B-dea584?style=flat-square&logo=rust" alt="Rust 1.93+" />
    <img src="https://img.shields.io/badge/unsafe__code-forbid-2ec27e?style=flat-square" alt="unsafe_code forbid" />
    <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-3584e4?style=flat-square" alt="MIT / Apache-2.0 License" /></a>
  </p>

  <p>
    <a href="#why-yapa">Why YAPA</a> ·
    <a href="#host--source-support">Hosts &amp; Sources</a> ·
    <a href="#system-architecture">Architecture &amp; Diagrams</a> ·
    <a href="#installation">Installation</a> ·
    <a href="#quick-start--cli-reference">CLI &amp; GUI Reference</a> ·
    <a href="#packaging--containers">Packaging &amp; Containers</a> ·
    <a href="#verification--qa">Verification &amp; QA</a> ·
    <a href="#documentation--contributing">Docs &amp; Contributing</a>
  </p>

  <br />
  <img src="assets/docs/banner.svg" width="100%" alt="YAPA overview banner for Fedora and openSUSE" />
</div>

**YAPA** (`io.github.aka_0x4C3DD.rpmx`) unifies native system packages, OSTree/Btrfs atomic deployments, and user-space software ecosystems (`Flatpak`, `Homebrew`, `COPR`, `OBS`, `cargo-binstall`, `GitHub Releases`, `AppImage`, and verified tarballs) exclusively for **Fedora** and **openSUSE**.

> [!IMPORTANT]
> `rpmx-gui` never links package-manager libraries directly. Every query and mutation executes over the frozen `v1` NDJSON protocol via `rpmx --output json` (or `flatpak-spawn --host rpmx` when sandboxed), so terminal workflows, systemd timers, and the GTK4 UI share identical validation, locking, and rollback guarantees.

<div align="center">
  <img src="screenshots/dashboard-desktop.png" width="100%" alt="YAPA GTK4 / Libadwaita Dashboard running on Fedora Workstation" />
</div>

<details>
<summary>More live UI captures (Installed 3-column lifecycle view &amp; Updates dark theme)</summary>

| View | Capture |
| --- | --- |
| **Installed (`1280x800`, Light)** | ![Installed 3-column view](screenshots/installed-3col.png) |
| **Updates (`1280x800`, Dark)** | ![Updates dark view](screenshots/updates-dark.png) |

Capture context, renderer settings, and fixture sanitization are documented in [`screenshots/README.md`](screenshots/README.md).

</details>

---

## Why YAPA

- **Built specifically for Fedora & openSUSE** — Automatically detects `dnf5`, `dnf`, `rpm-ostree` (Silverblue, Kinoite, Sericea, CoreOS), `zypper` (Tumbleweed, Leap, Slowroll), and `transactional-update` (Aeon, Kalpa, MicroOS) while leaving system mirrors 100% distro-governed.
- **Linux Homebrew out of the box** — First-class unprivileged support for **Homebrew on Linux** (`/home/linuxbrew/.linuxbrew` and `/var/home/linuxbrew/.linuxbrew` on Fedora Atomic) so CLI/developer tools install cleanly in user space without layering RPMs or touching Polkit.
- **Strict Two-Phase Safety (`exit 10` -> `--yes`)** — Every mutation first plans unprivileged without changing state (including DNF/Zypper reverse-dependency & freed-space previews, critical system RPM guards, batch `remove <pkgs...>` with `--target-spec`, `cleanup --flatpak-scope`, and Fedora Atomic `ostree-override`), checks for plan drift (`exit 15`), isolates privileged commits inside a single `pkexec` prompt or user-space executor, and journals state into split user/system SQLite databases.
- **Adaptive Libadwaita Visual Craft** — Defaults to `System` theme mode respecting host GTK4/icon themes, paired with geometric monochrome `-symbolic` source icons, aligned 3-column desktop package rows (`<760sp` medium / `<600sp` compact collapse), `Installed` `User-Installed` / `Apps` / `All Packages` filter chips, opt-in `Select` batch removal, host OS badges on the Dashboard hero, full-color AppStream/`.desktop` app icons, and inline publisher verification symbols.
- **Memory & Privilege Hardening** — `#![forbid(unsafe_code)]`, zero root writes inside `$HOME`, `-`-prefixed flag injection rejection, tarball symlink/hardlink/size caps, SHA-256 verification & restore backups, and redacted **Diagnostics & Feedback** bundles.

---

## Host & Source Support

### Fedora & openSUSE Backends

| Host Family | Editions & Variants | Native Adapter | Update Mode | Staged Reboot & Rollback |
| --- | --- | --- | --- | --- |
| **Fedora Workstation / Server** | Mutable RPM hosts (`dnf5` / `dnf`) | `DnfAdapter` | `upgrade` | Live apply (`dnf history` transaction log) |
| **Fedora Atomic Desktops** | Silverblue, Kinoite, Sericea, CoreOS (`rpm-ostree`) | `RpmOstreeAdapter` | `upgrade` | Staged deployment + `rpm-ostree rollback` |
| **openSUSE Rolling / Stable** | Tumbleweed (`dup`), Slowroll (`dup`), Leap (`up`) | `ZypperAdapter` | `dup` / `up` | Live apply + Snapper rollback when configured |
| **openSUSE Immutable** | Aeon, Kalpa, MicroOS (`transactional-update`) | `TransactionalUpdateAdapter` | `dup` / `up` | Staged Btrfs snapshot + `transactional-update rollback` |

### 9 Unified Package Sources

<div align="center">
  <img src="assets/docs/source-pipeline.svg" width="100%" alt="YAPA 9-source priority pipeline, icon enrichment, and privilege split" />
</div>

| Priority | Provider ID | Default | Privilege Scope | Verification & Rollback Strategy |
| --- | --- | --- | --- | --- |
| `1` | `native` | Enabled | System (`pkexec`) | Official RPM repos marked `verified: true`; deployment / Snapper rollback |
| `2` | `flatpak` | Enabled | `--user` (no root) or `--system` | Flathub AppStream publisher verification (`verified: true`); `--commit` rollback |
| `3` | `homebrew` | Opt-in | User (`/home/linuxbrew/.linuxbrew` / `/var/home/linuxbrew/.linuxbrew`, no `pkexec`) | Formulae API index + offline `Cellar` receipt scan; `--dry-run` plan + tap management |
| `4` | `copr` | Opt-in | Fedora System (`pkexec`) | Community COPR third-party repos (`dnf copr`) + COPR API v3 package lookup |
| `5` | `obs` | Opt-in | openSUSE System (`pkexec`) | Open Build Service (`zypper ar`) across Tumbleweed, Leap, Aeon, Kalpa, and MicroOS |
| `6` | `cargo-binstall` | Opt-in | User (`$CARGO_HOME`, no `pkexec`) | Crates.io API search + `--dry-run` plan + `.crates2.json` installed inventory |
| `7` | `github-releases` | Opt-in | User (`~/.local`, no `pkexec`) | Strict `github.com` / `objects.githubusercontent.com` HTTPS allowlist + optional `--sha256` + rollback |
| `8` | `appimage` | Enabled | User (`$XDG_DATA_HOME/rpmx`, no `pkexec`) | `AppImageProvider`: managed `.AppImage` + `.desktop` integration, read-only external discovery + `rpmx adopt`, XDG Trash default (preserving user data unless `--delete-data`), and SHA-256 backup restore |
| `9` | `tarball` | Enabled | User (`~/.local`) or System (`pkexec --elevated-worker` `/usr/local`) | `TarballProvider`: strict FHS archive check, optional `--sha256`, per-file SQLite manifest + backup rollback |

---

## System Architecture

<div align="center">
  <img src="assets/docs/architecture.svg" width="100%" alt="YAPA system architecture and privilege boundary" />
</div>

### 1. System & Privilege Boundary Architecture (Mermaid)

```mermaid
flowchart LR
  subgraph Clients["Clients and Automation"]
    GUI["YAPA Desktop Shell (rpmx-gui · GTK4 / Libadwaita)"]
    CLI["Terminal / systemd User Timer (rpmx CLI)"]
  end

  subgraph Core["Headless Engine (rpmx + rpmx-core)"]
    Sched["ExecutionScheduler (Resource Locks · Single Auth Slot · Drift Guard)"]
    Router["Multi-Source Priority Router (9 Providers)"]
  end

  subgraph UserScope["Unprivileged User Scope (No pkexec)"]
    FpUser["flatpak --user"]
    Brew["homebrew (Linuxbrew Cellar + Formulae API)"]
    Cargo["cargo-binstall + github-releases"]
    PortUser["AppImageProvider + TarballProvider (~/.local)"]
    UserDb[("SQLite User DB (~/.local/share/rpmx/state.db)")]
  end

  subgraph SysScope["Polkit Privilege Boundary (pkexec)"]
    Native["DnfAdapter / RpmOstreeAdapter / ZypperAdapter / TransactionalUpdateAdapter"]
    RepoSys["copr + obs + flatpak --system"]
    Worker["rpmx --elevated-worker (/usr/local tarballs)"]
    SysDb[("SQLite System DB (/var/lib/rpmx/state.db)")]
  end

  GUI -->|"v1 NDJSON (rpmx --output json / flatpak-spawn --host rpmx)"| Sched
  CLI -->|"v1 NDJSON / text"| Sched
  Sched --> Router
  Router --> FpUser
  Router --> Brew
  Router --> Cargo
  Router --> PortUser
  FpUser --> UserDb
  Brew --> UserDb
  Cargo --> UserDb
  PortUser --> UserDb
  Router -->|"pkexec FIXED_SYSTEM_DIRS"| Native
  Router -->|"pkexec FIXED_SYSTEM_DIRS"| RepoSys
  Router -->|"io.github.aka_0x4C3DD.rpmx.pkexec"| Worker
  Worker --> SysDb
```

### 2. Two-Phase Plan, Verification & Polkit Sequence (Mermaid)

```mermaid
sequenceDiagram
  autonumber
  actor User
  participant GUI as rpmx-gui
  participant CLI as rpmx CLI
  participant Root as Polkit Boundary
  participant DB as Split SQLite StateStore

  User->>GUI: Request Install, Update, Remove, or Source Add
  GUI->>CLI: ExecutionScheduler Phase 1 plan via rpmx --output json
  CLI-->>GUI: Stream NDJSON PlannedChanges + exit 10 (confirm-required)
  GUI-->>User: Present Review Sheet (Scope, Verification, Plan Delta)
  User->>GUI: Confirm execution
  GUI->>CLI: Phase 2 re-plan drift check
  alt Plan Drift Detected
    CLI-->>GUI: Emit PlanDelta diff + abort safely
  else Plan Matches
    GUI->>CLI: Execute Phase 2 with --yes
    alt User-Scoped Source (Homebrew, Flatpak user, AppImageProvider, Cargo, GitHub)
      CLI->>CLI: Run direct unprivileged operation (zero pkexec)
      CLI->>DB: Record manifest and history in user state.db
    else System Source (DnfAdapter, ZypperAdapter, RpmOstreeAdapter, TransactionalUpdateAdapter, TarballProvider system)
      CLI->>Root: Single pkexec prompt (ALLOWLISTED backend or --elevated-worker)
      Root-->>CLI: Commit package, OSTree deployment, or Btrfs snapshot
      CLI->>DB: Persist system manifest and history in /var/lib/rpmx/state.db
    end
    CLI-->>GUI: Stream progress + exit 0 (or staged reboot banner)
  end
```

### 3. Deterministic Target & Priority Routing (Mermaid)

```mermaid
flowchart TD
  Req["Incoming Request: pkg, URL, file path, or --from"] --> Explicit{"Explicit --from or typed target?"}
  Explicit -->|".rpm or /local/path"| NativeP["Route to native (DnfAdapter / ZypperAdapter / RpmOstreeAdapter / TransactionalUpdateAdapter)"]
  Explicit -->|".flatpak or .flatpakref"| FlatpakP["Route to flatpak (--user / --system)"]
  Explicit -->|".AppImage"| AppImgP["Route to AppImageProvider ($XDG_DATA_HOME/rpmx)"]
  Explicit -->|".tar.* / .tgz / .txz / .tzst"| TarballP["Route to TarballProvider (FHS + SHA-256)"]
  Explicit -->|"https://github.com/owner/repo"| GithubP["Route to github-releases"]
  Explicit -->|"--from homebrew or auto brew"| BrewP["Route to homebrew (/home/linuxbrew/.linuxbrew)"]
  Explicit -->|"Package name without --from"| PrioLoop["Walk enabled sources by sources.priority"]
  PrioLoop --> Resolve["Select first auto_usable provider matching plan"]
```

---

## Installation

### Native Packages & Bundles (Fedora & openSUSE)

Download prebuilt artifacts from [GitHub Releases](https://github.com/aka-0x4C3DD/rpmx/releases) (verify with `sha256sum -c SHA256SUMS`; the `yapa-gui` package bundles both `rpmx-gui` and `rpmx`, while `yapa-cli` is standalone for headless/server hosts):

```bash
# Fedora Workstation / Server (GUI + CLI bundled)
sudo dnf install ./yapa-gui-*.rpm

# Fedora Atomic (Silverblue / Kinoite / Sericea)
rpm-ostree install ./yapa-gui-*.rpm

# openSUSE Tumbleweed / Leap
sudo zypper install ./yapa-gui-*.rpm

# openSUSE Aeon / Kalpa / MicroOS
sudo transactional-update pkg install ./yapa-gui-*.rpm

# Headless servers (CLI only)
sudo dnf install ./yapa-cli-*.rpm    # or: sudo zypper install ./yapa-cli-*.rpm
```

<details>
<summary>Alternative installation methods (Flatpak sandbox, portable tarball, build from source, and optional Linuxbrew)</summary>

- **Flatpak bundle (`org.gnome.Platform//51`):**

  ```bash
  flatpak install --user ./yapa-gui-*.flatpak
  # Inside the `org.gnome.Platform//51` sandbox, YAPA calls `flatpak-spawn --host rpmx`.
  # Install `yapa-cli` (or place `rpmx` in host PATH) on the host first.
  ```

- **Portable archive (`x86_64` / `aarch64`):**

  ```bash
  mkdir -p yapa && tar -xf yapa-*-linux-*.tar.gz -C yapa && cd yapa
  ./rpmx detect
  ./rpmx-gui
  ```

- **Build from source (Rust `1.93.0+`, GTK4 + Libadwaita dev headers):**

  ```bash
  cargo build --release -p rpmx
  cargo build --release -p rpmx-gui --features gtk
  # Optional minimal native-only CLI (no optional providers):
  cargo build --release -p rpmx --no-default-features
  ```

- **Optional Homebrew on Linux setup:**
  When [Homebrew on Linux](https://brew.sh) is installed under `/home/linuxbrew/.linuxbrew` (or `/var/home/linuxbrew/.linuxbrew` on Fedora Atomic) or `$HOME/.linuxbrew`, enable `"homebrew"` in `Sources` or `config.toml` to search, install, update, remove, and tap formulae directly without root privileges.

</details>

---

## Quick Start & CLI Reference

### Common Operations

```bash
# Inspect detected distro, immutability mode, and active backend
rpmx detect

# Search across enabled sources (shows [verified] tags on official distro / Flathub packages)
rpmx search ripgrep
rpmx search --provides /usr/bin/jq
rpmx search --from homebrew jq

# Two-phase install: preview plan first (exit 10), then confirm commit
rpmx install --from homebrew jq
rpmx --yes install --from homebrew jq

# Inspect metadata, manage sources/taps, list installed/updates, and view merged history
rpmx info --from flatpak org.mozilla.firefox
rpmx sources list
rpmx sources add --from copr atim/lazygit
rpmx sources add --from homebrew oven-sh/bun
rpmx list --installed
rpmx list --installed --include-meta
rpmx list --updates
rpmx history

# Batch removal (positional or explicit provider/scope specs), cleanup, AppImage adoption & base overrides
rpmx remove ripgrep bat
rpmx remove --target-spec cargo-binstall=ripgrep --target-spec flatpak:user=org.mozilla.firefox
rpmx --yes cleanup --flatpak-scope user
rpmx adopt ~/Applications/DemoTool.AppImage
rpmx ostree-override remove firefox

# Update, full system upgrade, and transaction rollback
rpmx --yes update --from homebrew
rpmx --yes upgrade
rpmx --yes rollback --from native

# Manage configuration & export redacted Diagnostics & Feedback bundles
rpmx config list
rpmx diagnostics --export -
```

### Workspace Crates & Entry Points

| Crate | Path | Description |
| --- | --- | --- |
| `rpmx-core` | [`crates/rpmx-core`](crates/rpmx-core) | Distro detection, adapters, optional `SourceProvider` implementations, SQLite store, `ExecutionScheduler`, diagnostics, and `v1` NDJSON schema |
| `rpmx` | [`crates/rpmx`](crates/rpmx) | Headless CLI (`detect`, `list`, `info`, `search`, `install`, `remove`, `update`, `upgrade`, `sources`, `config`, `diagnostics`, `history`, `rollback`, `adopt`, `cleanup`, `ostree-override`) and Polkit `--elevated-worker` |
| `rpmx-gui` | [`crates/rpmx-gui`](crates/rpmx-gui) | Relm4 + GTK4 / Libadwaita desktop app (`YAPA`), AppStream/desktop icon cache, and **Diagnostics & Feedback** modal |

### Desktop GUI Flags (`rpmx-gui`)

| Flag | Behavior |
| --- | --- |
| `--tab <VIEW>` | Jump straight to `dashboard`, `browse`, `installed`, `updates`, `sources`, or `activity` |
| `--settings` | Open the searchable 4-page Libadwaita `PreferencesDialog` on launch |
| `--offline` | Start cleanly in transient offline mode without mutating `config.toml` |
| `--reset-cache` | Wipe local AppStream/icon/update caches before startup |
| `--check-updates` | Display-free update notifier worker for `systemd --user` timers |
| `--headless-smoke` | Fast non-interactive GUI smoke verification flag |

### Deterministic Exit Codes

| Code | Name | Meaning |
| --- | --- | --- |
| `0` | `Ok` | Query or transaction succeeded |
| `1` | `GeneralError` | Unexpected runtime or unsupported operation error |
| `2` | `CliUsage` | Invalid flags, malformed target, or invalid worker invocation |
| `10` | `ConfirmRequired` | Phase 1 plan completed without `--yes`; zero mutations applied |
| `11` | `CheckUpdatesFound` | Updates available (`--check-updates` signal) |
| `12` | `ElevationFailed` | Polkit `pkexec` denied, dismissed, or unavailable |
| `13` | `BackendError` | Underlying package manager or network command failed |
| `14` | `Cancelled` | User interrupt (`SIGINT`/`SIGTERM`) outside critical commit |
| `15` | `NotFound` | Requested package, file, source, or rollback ID not found |

---

## Configuration

`rpmx` layers `/etc/rpmx/config.toml` under `$XDG_CONFIG_HOME/rpmx/config.toml` (`~/.config/rpmx/config.toml`). Every key is editable from `Preferences` in the GUI or `rpmx config set`. Below are the exact built-in defaults:

```toml
[ui]
theme = "system"
color_scheme = "system"
surface = "subtle"
density = "comfortable"
startup_tab = "dashboard"
browse_suggestions = true

[sources]
priority = ["native", "flatpak", "homebrew", "copr", "obs", "cargo-binstall", "github-releases", "appimage", "tarball"]
enabled = ["native", "flatpak", "appimage", "tarball"]

[behavior]
offline = false

[downloads]
parallel = 5
accelerator = "auto"
icons = true

[rollback]
backup_on_overwrite = true
max_backups = 10
auto_snapshot = true
```

---

## Packaging & Containers

### Reproducible Packaging, SBOMs & Non-Bundleable Requirements

YAPA isolates **runtime**, **development**, **QA/testing**, and **sanitized AI automation** layers (`.agents/templates/`) with deterministic timestamps (`SOURCE_DATE_EPOCH`), **CycloneDX 1.5** (`*.cdx.json`) and **SPDX 2.3** (`*.spdx.json`) SBOMs, SLSA build provenance (`*-provenance.json`), and `SHA256SUMS` / `SHA256SUMS.txt`. See [`docs/packaging/PACKAGING.md`](docs/packaging/PACKAGING.md) and [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for the complete specification.

| Format / Artifact | Platform / Arch | Notes |
| --- | --- | --- |
| **Native RPMs (`yapa-cli`, `yapa-gui`)** | Fedora & openSUSE (`x86_64`, `aarch64`) | Split mutually exclusive packages (`packaging/rpm/rpmx.spec`); COPR & OBS workflows preserved |
| **Source RPMs (`yapa-*.src.rpm`)** | `src` | Clean-container `rpmbuild --rebuild` verified; source/SRPM `SOURCE-SHA256SUMS` |
| **Flatpak Bundle (`yapa-gui-*.flatpak`)** | `x86_64` (`org.gnome.Platform//51`) | Invokes host `rpmx` via `flatpak-spawn --host rpmx` |
| **Portable Tarballs (`tar.gz`)** | `x86_64`, `aarch64` | Built against openSUSE Leap baseline glibc; unpack-and-run smoke tested |
| **Vendored Offline Source Archive** | `src` | `rpmx-<ver>.tar.gz` + `rpmx-<ver>-vendor.tar.xz` for `--network=none` `--locked --offline` builds |
| **DEB & Arch `PKGBUILD`** | Excluded | Blocked by [`packaging/platforms/platforms.toml`](packaging/platforms/platforms.toml) until native backends exist |

> [!NOTE]
> Host **Polkit/`pkexec`**, host **`rpmx` CLI** (for Flatpak `flatpak-spawn --host rpmx`), native distro package managers / optional Linuxbrew, `/dev/kvm` & `/dev/dri`, container engines (`podman`/`docker`), and CI release secrets (`COPR_*`, `OBS_*`) are non-bundleable external requirements provided by the host OS or operator.

### Reproducible Dev/Test Containers, `.devcontainer` & GHCR

Develop or run full QA on any clean Linux/macOS/Codespaces host with Docker or Podman using non-root (`rpmx`, UID `1000`) Fedora and openSUSE OCI images ([`packaging/containers/compose.dev.yml`](packaging/containers/compose.dev.yml), [`.devcontainer/devcontainer.json`](.devcontainer/devcontainer.json)):

```bash
# Start & enter the non-root Fedora dev container (or set RPMX_DEV_DISTRO=opensuse)
just dev-up          # or: make dev-up

# Anonymous pull of public GHCR images (no authentication required)
podman pull ghcr.io/aka-0x4c3dd/rpmx-fedora-dev:main
podman pull ghcr.io/aka-0x4c3dd/rpmx-opensuse-qa:main

# One-command developer workflows (works natively or inside the dev container)
just build           # cargo build --workspace --all-features
just test            # nextest / test + doctests + --no-default-features
just qa              # fmt, clippy (+ complexity), deny, audit, machete, drift, linters
just gui-test        # headless Wayland smoke + visual regression suite
just coverage        # LCOV workspace coverage under headless display
just package         # clean-env RPM/SRPM, Flatpak, portable, vendor, SBOM & SHA256SUMS
```

Trusted pushes publish digest-verified OCI images to GHCR and execute a disposable `dev-test` GitHub Environment verification deployment (`.github/workflows/containers.yml`).

---

## Verification & QA

```bash
# Tier 1 Rust quality, complexity, supply-chain & unit/integration gates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --message-format=short -- -D warnings
cargo clippy --workspace --all-targets --all-features --message-format=short -- -W clippy::too_many_lines -W clippy::cognitive_complexity
cargo clippy -p rpmx --no-default-features --message-format=short -- -D warnings
cargo clippy -p rpmx-gui --no-default-features --message-format=short -- -D warnings
cargo nextest run --workspace --all-features
cargo test -p rpmx-core --no-default-features
cargo deny --offline --all-features check

# Visual regression & multi-DE/compositor/renderer matrix (per-commit | pr | nightly | release)
bash scripts/visual/run-visual-suite.sh --tier per-commit
bash scripts/visual/run-visual-suite.sh --tier pr

# Clean-environment packaging & 4-tier E2E suites
bash scripts/packaging/verify-packaging.sh --out /tmp/rpmx-pkg-out
cargo build -p rpmx --all-features && cargo build -p rpmx-gui --features gtk
./scripts/e2e/run-e2e-suite.sh
```

- **Visual Regression & Multi-DE/GPU Matrix:** [`scripts/visual/run-visual-suite.sh`](scripts/visual/run-visual-suite.sh) and [`scripts/visual/compare-visual.py`](scripts/visual/compare-visual.py) enforce `<= 0.35%` (`cairo`) and `<= 1.0%` (`gl`/`ngl`/`vulkan`) pixel-diff gates with downloadable diff artifacts across GNOME `mutter`, KDE `kwin_wayland`, `weston`, `cage`, and `Xvfb` X11, explicitly distinguishing software rendering (`cairo`, `llvmpipe`, `lavapipe`) from hardware `/dev/dri/renderD128` GPU probes in [`docs/operations/verification-matrix.md`](docs/operations/verification-matrix.md).
- **Live & Immutable Integration:** Podman mutable/GTK integration, Flatpak host-bridge, and booted KVM `CoreOS` (`rpm-ostree`) + `MicroOS` (`transactional-update`) lifecycles are covered under `scripts/integration/`.

> [!NOTE]
> Running `--no-default-features` tests overwrites `target/debug/rpmx` with a native-only build; always run `cargo build -p rpmx --all-features` before running multi-source E2E suites.

---

## Documentation & Contributing

- **Architecture & Protocol:** [`docs/architecture/architecture.md`](docs/architecture/architecture.md) · [`docs/specs/events.md`](docs/specs/events.md) · [`docs/architecture/adapters.md`](docs/architecture/adapters.md) · [`docs/specs/uninstall-and-elevation-spec.md`](docs/specs/uninstall-and-elevation-spec.md)
- **Packaging, QA Matrix & Operations:** [`docs/packaging/PACKAGING.md`](docs/packaging/PACKAGING.md) · [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) · [`docs/operations/verification-matrix.md`](docs/operations/verification-matrix.md) · [`docs/operations/release-checklist.md`](docs/operations/release-checklist.md) · [`docs/operations/journal.md`](docs/operations/journal.md)
- **Contributors & Agents:** [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`AGENTS.md`](AGENTS.md) · [`GEMINI.md`](GEMINI.md) · [`.agents/templates/README.md`](.agents/templates/README.md) · [`docs/design/DESIGN.md`](docs/design/DESIGN.md) · [`docs/architecture/PLAN.md`](docs/architecture/PLAN.md)
- **Security & Releases:** [`SECURITY.md`](SECURITY.md) · [`CHANGELOG.md`](CHANGELOG.md) · [`LICENSE-MIT`](LICENSE-MIT) · [`LICENSE-APACHE`](LICENSE-APACHE)

---

<div align="center">

Made with 🧡 for Fedora &amp; openSUSE users and package maintainers

[License (MIT)](LICENSE-MIT) · [License (Apache-2.0)](LICENSE-APACHE) · [Third-Party Notices](THIRD_PARTY_NOTICES.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md) · [Back to top](#yapa--rpmx)

</div>
