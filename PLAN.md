# rpmX — Development Plan

A universal software manager for Fedora and openSUSE (both mutable and immutable/atomic variants): a **Relm4 GUI** (`io.github.aka_0x4C3DD.rpmx`) acting purely as a visual control & monitoring layer, and a **standalone Rust CLI** (`rpmx`) as the *sole executor* of every package operation.

## 0. Project Baseline & Standards

- **Rust Toolchain:** Edition `2024`, MSRV `1.85` pinned via `rust-toolchain.toml` (`rustfmt`, `clippy`) and aligned with Fedora/openSUSE Rust packaging.
- **Licensing:** Dual-licensed `MIT OR Apache-2.0`.
- **App ID (Reverse-DNS / Flathub):** `io.github.aka_0x4C3DD.rpmx`.
- **Engineering Workflow (`GEMINI.md`):** Inspect and apply matching agent skills (`ponytail` `full` mode on every coding turn, `rust-pro`, `test-driven-development`, `create-branch`, `commit`) before each task; follow strict TDD (failing unit + `MOCK_BACKEND` tests first -> minimal implementation -> `fmt`/`clippy`/`test` green); avoid premature `"for later"` stubs; create a feature branch per milestone/task with Conventional Commits after verified checks; and push/open PRs only on explicit request.

## 1. Architecture Principles

1. **CLI is the single source of execution.** The GUI never calls package backends (`dnf`, `dnf5`, `rpm-ostree`, `zypper`, `transactional-update`, `flatpak`, …) directly. Every operation is issued to the `rpmx` CLI binary as a spawned child process; the GUI parses its structured output and streams progress.
2. **Uniform NDJSON `v1` interface.** Every `--output json` command — both mutating operations and read-only queries (`detect`, `search`, `list`, `info`, `history`, `sources list`) — emits a uniform NDJSON event envelope on stdout (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) with `"event": "v1"` and human logs on stderr.
3. **Configurable source routing.** When `--from <source>` is omitted, `search` and `install` resolve across enabled sources according to a user-configurable priority order (e.g., `native -> flatpak -> copr/obs`), defaulting to `--from` when explicitly specified.
4. **Two binaries, one workspace.** `rpmx` (CLI crate, no GUI deps, shippable alone), `rpmx-core` (shared library), and `rpmx-gui` (Relm4 crate, depends on `rpmx-core` for types + spawns the `rpmx` binary). CLI and GUI are versioned and tagged independently (`cli-v*`, `gui-v*`).
5. **Two-phase privilege & confirmation boundary.**
   - Dry-run/planning runs unprivileged when possible and emits `confirm-required` (exiting with a dedicated exit code `10`).
   - Re-invoking with `--yes` triggers a **single** `pkexec`/polkit elevation for system-scoped operations (native packages, system Flatpaks, `/usr/local` tarballs).
   - User-scoped operations (`--user` Flatpaks, AppImages, `~/.local` tarballs) run completely unprivileged. The GUI never runs as root and never writes to CLI stdin.
6. **Pure CLI-wrapping adapters behind traits.** `DistroAdapter` and `SourceProvider` wrap underlying CLIs via direct child-process execution (no C/D-Bus bindings). Both mutable (`dnf`/`dnf5`, `zypper`) and immutable/atomic (`rpm-ostree`, `transactional-update`) backends are first-class from Phase 1, modeling staged / `reboot_required` transactions explicitly.
7. **Split state storage by scope.** System-level manifests and history live in `/var/lib/rpmx/state.db` (written only when elevated); user-level manifests and history live in `$XDG_DATA_HOME/rpmx/state.db` (written unprivileged). `rpmx history` merges both read-only without creating root-owned files in `$HOME`.

## 2. Repository & Workspace Layout

```
rpmx/
├── Cargo.toml                  # workspace (edition 2024, MSRV 1.85, MIT OR Apache-2.0)
├── rust-toolchain.toml         # pinned MSRV 1.85 + rustfmt + clippy
├── deny.toml                   # cargo-deny license/advisory/source policy
├── rustfmt.toml                # formatting rules
├── LICENSE-MIT / LICENSE-APACHE
├── crates/
│   ├── rpmx-core/              # distro detection, adapter/source traits, v1 event schema, state DB
│   ├── rpmx/                   # CLI binary (clap, NDJSON output, pkexec elevation)
│   └── rpmx-gui/               # Relm4 app (GTK4/libadwaita, io.github.aka_0x4C3DD.rpmx), spawns rpmx
├── tests/                      # integration tests, os-release fixtures, MOCK_BACKEND scripts
├── .github/
│   ├── CODEOWNERS
│   ├── ISSUE_TEMPLATE/
│   └── workflows/              # CI/CD (§7)
├── dist/                       # RPM specs, OBS configs, polkit policy, AppStream metainfo, Flatpak manifest
└── docs/                       # events.md (v1 schema + exit codes), adapter guide, roadmap
```

## 3. Phases & Milestones

### Phase 0 — Scaffolding (Week 1)
- Cargo workspace with three crates (`rpmx-core`, `rpmx`, `rpmx-gui`); Edition `2024`, MSRV `1.85`; `deny.toml`, `rustfmt.toml`, `clippy` lints; `MIT OR Apache-2.0` licenses; `CODEOWNERS`, issue templates.
- Define and freeze the **v1 NDJSON event schema & exit code table** in `rpmx-core::events` and document it in `docs/events.md` (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`).
- Stand up `.github/workflows/ci.yml` with `rustfmt`, `clippy`, unit tests, and MSRV checks.
- **Deliverable:** `rpmx --version` and workspace build/test green in CI; `v1` schema documented.

### Phase 1 — CLI Core & Native/Immutable Adapters (Weeks 2–4)
- **OS detection module:** parse `/etc/os-release` (and `/run/ostree-booted` / `transactional-update` markers) for Fedora Workstation/Server, Fedora Atomic (Silverblue/Kinoite/etc.), openSUSE Leap, openSUSE Tumbleweed, and openSUSE Aeon/MicroOS; fail gracefully on unsupported distros. Unit tests with fixture `os-release` files.
- **Command surface (`clap`):**
  - `rpmx detect` — emit distro fingerprint & capabilities (`is_immutable`, `package_manager`, `supports_rollback`)
  - `rpmx list [--installed|--updates]` — list installed packages or available updates across sources
  - `rpmx info <pkg> [--from <source>]` — inspect package metadata
  - `rpmx search <query> [--from <source>]` — search across enabled sources by priority order
  - `rpmx install <pkg|path.rpm> [--from <source>]` — install package or local `.rpm` file
  - `rpmx remove <pkg> [--from <source>]` — remove package
  - `rpmx update [<pkg>] [--from <source>]` — update specific package(s) or refresh+update
  - `rpmx upgrade` — full system/all-source upgrade (`dnf upgrade` on Fedora, `rpm-ostree upgrade` on Silverblue, `zypper up` on Leap, `zypper dup` on Tumbleweed/Aeon)
  - `rpmx sources list|add|remove` — manage repositories/sources and configured priority order
  - `rpmx history` / `rpmx rollback [<tx-id>]` — merged history view and native/atomic rollback
  - Global flags: `--output json|text`, `--yes`, `--dry-run`, `--verbose`
- **Adapters (pure CLI wrapping):**
  - Mutable: `dnf` / `dnf5` (Fedora), `zypper` (openSUSE Leap/Tumbleweed)
  - Immutable/atomic: `rpm-ostree` (Fedora Silverblue/Kinoite), `transactional-update` (openSUSE Aeon/MicroOS), setting `reboot_required: true` and `staged: true` in `done` events
  - Local `.rpm` file installation supported across all four adapters.
- **Privilege & confirmation:** Two-phase `confirm-required` (exit code `10`) -> `--yes` + `pkexec` single-elevation execution; polkit action `io.github.aka_0x4C3DD.rpmx.pkexec`.
- **Testing:** `MOCK_BACKEND` env var swaps real binaries for fixture scripts so integration tests run without root or network.
- **Deliverable:** CLI installs/removes/searches/lists/updates/upgrades on mutable & immutable Fedora and openSUSE; `v1` NDJSON output stable.

### Phase 2 — Source & Format Expansion + CLI `v0.1.0` (Weeks 5–8)
Each source implements `SourceProvider`, added incrementally behind per-provider feature flags and routed via configurable source priority:
1. **COPR** (Fedora): list/enable/disable/search COPRs (`dnf copr` / COPR API).
2. **OBS** (openSUSE): repo management via `zypper ar`, optional OBS search.
3. **Flatpak:** remotes, install/remove/search/list/update (`--user` unprivileged and `--system` elevated), AppStream metadata.
4. **AppImage:** managed user directory (`~/.local/share/rpmx/appimages` + `~/.local/share/applications` `.desktop` generation), `AppImageUpdate` integration when present.
5. **Tarballs (prebuilt binary / FHS archives only):** fetch -> optional SHA256 checksum verify -> inspect archive layout (`bin/`, `lib/`, `share/` or single executable; no source compilation) -> install to `/usr/local` (elevated) or `~/.local` (user) -> file manifest recorded in the scope-appropriate SQLite DB for clean uninstall.
6. **Stretch:** `crates.io` binaries via `cargo-binstall`, static binaries from GitHub Releases.
- **Deliverable:** Tag **`cli-v0.1.0`** — standalone, multi-source CLI release for Fedora & openSUSE.

### Phase 3 — GUI (Weeks 9–13)
- **Relm4 + GTK4/libadwaita (`io.github.aka_0x4C3DD.rpmx`).** Views: Dashboard (updates available, reboot-required banner for atomic systems, last operation status), Browse/Search, Installed, Sources (including priority order editor), Activity log (live NDJSON event stream).
- **Executor model:** spawns `rpmx --output json`; worker parses NDJSON events into Relm4 messages; cancellable via SIGTERM with clean CLI partial-transaction handling.
- **Monitoring & confirmation:** per-operation progress bars, colored event log, confirmation dialogs driven by `confirm-required` (exit code `10`) -> GUI re-invokes `rpmx ... --yes` on user approval.
- **State persistence:** GUI preferences only; CLI owns `/var/lib/rpmx/state.db` and `$XDG_DATA_HOME/rpmx/state.db`.
- **Deliverable:** GUI performs full package lifecycle across sources on mutable and immutable Fedora & openSUSE.

### Phase 4 — Hardening, Rollback & GUI `v0.1.0` (Weeks 14–16)
- Transaction journaling across split SQLite DBs: pre/post snapshots, `rpmx history`, best-effort `rollback` (`dnf history undo`, `rpm-ostree rollback`, `snapper`/`transactional-update rollback`, Flatpak commit revert, tarball manifest replay).
- Full audit of confirmation/dry-run modes, polkit rules, and exit codes.
- Fuzz/property tests for `os-release` and backend CLI output parsers.
- **Deliverable:** Tag **`gui-v0.1.0`** (and subsequent `cli-v*` patch/minor release).

### Phase 5 — Packaging & Release Rail (Weeks 17–20)
- **Fedora:** RPM spec + vendored cargo sources (`cargo vendor` tarball), COPR auto-publish on `cli-v*` / `gui-v*` tags; polkit policy + AppStream metainfo + screenshots.
- **openSUSE:** OBS package (`spec` + vendor tarball), `osc` submission workflow.
- **Flathub / Flatpak:** manifest for `io.github.aka_0x4C3DD.rpmx` (spawning host `rpmx` via `flatpak-spawn --host` or bundled CLI where applicable).
- **Deliverable:** automated tag -> build -> package -> publish pipeline (§7.3).

## 4. Testing Strategy

| Layer | What | How |
|---|---|---|
| Unit | `os-release` parsing, `v1` event serialization, arg construction | `cargo test` |
| Adapter contract | every `DistroAdapter` / `SourceProvider` passes a shared contract suite | trait-level test suite with mock commands |
| Integration (CLI) | full command flows, two-phase confirm, split DBs without root/network | `MOCK_BACKEND` fixtures in CI |
| Integration (GUI) | event-stream parsing, view state machines | headless GTK (`gtk4` + `xvfb`), Relm4 model tests |
| Smoke | real install/remove on real runners | container jobs (`fedora:latest`, `opensuse/tumbleweed`, `opensuse/leap`) |
| Lint | formatting, clippy `-D warnings`, cargo-deny | CI gates |

## 5. Key Risks & Mitigations

- **`dnf` vs `dnf5` divergence (Fedora):** abstract behind `FedoraAdapter`; feature-detect `dnf5` binary and adapt flag/output parsing per version.
- **Immutable desktops (Silverblue/Kinoite/Aeon):** supported from Phase 1 via `rpm-ostree` and `transactional-update` adapters; CLI explicitly signals `staged: true` and `reboot_required: true` in `done` events so GUI/users know changes apply on next boot.
- **Root-owned files in `$HOME`:** avoided by splitting state into `/var/lib/rpmx/state.db` (root) and `$XDG_DATA_HOME/rpmx/state.db` (user), merged read-only on `history`.
- **Two-phase dry-run drift / permissions:** where a backend requires root even to inspect repos, cache read-only metadata or surface clear fallback warnings before elevation.
- **Root-free CI tests:** `MOCK_BACKEND` from Phase 1 keeps >95% of CI tests unprivileged and offline.
- **Event schema drift:** versioned `"event": "v1"` envelope; GUI ignores unknown event types/fields; contract tests pin the schema.
- **Tarball installs leaving residue:** prebuilt binary/FHS archives only (no arbitrary Makefiles); SQLite manifest records every installed file path + SHA256 for clean uninstall.

## 6. Versioning & Releases

- Independent SemVer for CLI and GUI (`rpmx -V`, `rpmx-gui --version`).
- Release tags: `cli-v*` (starting at `cli-v0.1.0` after Phase 2) and `gui-v*` (starting at `gui-v0.1.0` after Phase 4).
- Release flow: PRs -> `main` (CI: test/lint/build) -> tag `cli-v*` or `gui-v*` -> release pipeline builds, packages, publishes GitHub Release + COPR + OBS.
- Release notes auto-generated from Conventional Commits (`git-cliff`).

## 7. GitHub Actions CI/CD

### 7.1 `ci.yml` — on PR & push
Matrix: `ubuntu-latest` runs `rustfmt`, `clippy -D warnings`, `cargo-deny`, MSRV (`1.85`) check, unit & `MOCK_BACKEND` integration tests; container jobs (`fedora:latest`, `fedora:rawhide`, `opensuse/leap`, `opensuse/tumbleweed`) run build + mock integration + container smoke tests where feasible.

### 7.2 `gui-ci.yml`
`rpmx-gui` crate: build with `xvfb`, model-level tests, Flatpak manifest validation (weekly + GUI path changes).

### 7.3 `release.yml` — on tags `cli-v*` and `gui-v*`
1. Build target binaries (`x86_64` + `aarch64`) on Fedora and openSUSE containers.
2. `cargo vendor` -> vendor tarball; generate SRPMs via spec files.
3. Publish GitHub Release (artifacts + `git-cliff` notes).
4. **COPR:** trigger build via COPR API using repository secret.
5. **OBS:** `osc` commit `dist/` to the OBS package using secret key.
6. Flatpak build & publish on `gui-v*` tags (optional gate).

### 7.4 `nightly.yml`
Nightly container smoke tests against real `dnf`/`zypper`/`flatpak`; advisory scan (`cargo audit`); Fedora Rawhide compatibility report.

## 8. Immediate Next Actions

1. ~~Scaffold the Cargo workspace, `deny.toml`, `rustfmt.toml`, and `MIT`/`Apache-2.0` licenses.~~ (Done)
2. ~~Write `docs/events.md` (`v1` NDJSON event schema + exit code table) and implement `rpmx-core::events`.~~ (Done)
3. ~~Stand up `.github/workflows/ci.yml` with lint, MSRV, `cargo-deny`, and test gates.~~ (Done)
4. ~~Implement `rpmx detect` + `/etc/os-release` / atomic-system parser with TDD fixture tests.~~ (Done)
5. ~~Build Phase 1 mutable (`dnf`/`dnf5`, `zypper`) and immutable (`rpm-ostree`, `transactional-update`) adapters with `MOCK_BACKEND` and live Fedora/Tumbleweed/Leap container verification.~~ (Done)
6. ~~Add polkit policy (`dist/polkit/`) + configurable source priority config (`config.toml`) and begin Phase 2 `SourceProvider` expansion (`FlatpakProvider` `--user`/`--system`).~~ (Done)
7. ~~Implement Phase 2 `COPR` (Fedora), `OBS` (openSUSE), `AppImage`, and verified `Tarball` `SourceProvider` backends + split SQLite state DB and tag `cli-v0.1.0`.~~ (Done)
8. Build Phase 3 Relm4 + GTK4/libadwaita GUI (`crates/rpmx-gui`, `io.github.aka_0x4C3DD.rpmx`) spawning `rpmx --output json`, plus `.github/workflows/gui-ci.yml`.
