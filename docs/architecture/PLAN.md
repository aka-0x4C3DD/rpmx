# rpmX — Development Plan

A universal software manager for Fedora and openSUSE (both mutable and immutable/atomic variants): a **Relm4 GUI** (`io.github.aka_0x4C3DD.rpmx`) acting purely as a visual control & monitoring layer, and a **standalone Rust CLI** (`rpmx`) as the *sole executor* of every package operation.

## 0. Project Baseline & Standards

- **Rust Toolchain:** Edition `2024`, MSRV `1.93` (`Cargo.toml` `rust-version` + CI `1.93.0` job; [`rust-toolchain.toml`](../../rust-toolchain.toml) tracks `stable` + `rustfmt`/`clippy` for local dev & `rust-analyzer`) and aligned with Fedora/openSUSE Rust packaging (incl. `opensuse/leap:16.0`).
- **Licensing:** Dual-licensed `MIT OR Apache-2.0`.
- **App ID (Reverse-DNS / Flathub):** `io.github.aka_0x4C3DD.rpmx`.
- **Engineering Workflow (`GEMINI.md`):** Inspect and apply matching agent skills (`ponytail` `full` mode on every coding turn, `rust-pro`, `test-driven-development`, `create-branch`, `commit`) before each task; follow strict TDD (failing unit + `MOCK_BACKEND` tests first -> minimal implementation -> `fmt`/`clippy`/`test` green); avoid premature `"for later"` stubs; create a feature branch per milestone/task with Conventional Commits after verified checks; and push/open PRs only on explicit request.

## 1. Architecture Principles

1. **CLI is the single source of execution.** The GUI never calls package backends (`dnf`, `dnf5`, `rpm-ostree`, `zypper`, `transactional-update`, `flatpak`, …) directly. Every operation is issued to the `rpmx` CLI binary as a spawned child process (natively via `$RPMX_CLI_BIN` -> sibling `rpmx` -> `PATH`, or via `flatpak-spawn --host rpmx` when `/.flatpak-info` is present); the GUI parses its structured output and streams progress.
2. **Uniform NDJSON `v1` interface.** Every `--output json` command — both mutating operations and read-only queries (`detect`, `search`, `list`, `info`, `history`, `sources list`) — emits a uniform NDJSON event envelope on stdout (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) with `"event": "v1"` and human logs on stderr. Mutating backends stream incremental `progress` lines (`cancellable: Option<bool>`) and trap `SIGINT`/`SIGTERM` cleanly (`exit 14`), deferring termination during critical transaction commit stages. When `flatpak.scope` or `tarball.scope` is `"ask"`, unprompted `rpmx --yes` without `--user`/`--system` rejects cleanly (`ExitCode::CliUsage` `2`).
3. **Configurable source routing.** When `--from <source>` is omitted, `search` and `install` resolve across enabled sources according to a user-configurable priority order (e.g., `native -> flatpak -> copr/obs`), defaulting to `--from` when explicitly specified.
4. **Two binaries, one workspace.** `rpmx` (CLI crate, no GUI deps, shippable alone), `rpmx-core` (shared library including headless `ExecutionScheduler`), and `rpmx-gui` (Relm4 `0.11` / GTK4 / libadwaita `gnome_48` gated behind `--features gtk` so headless workspace & CI builds require no GTK C headers). CLI and GUI are versioned and tagged independently (`cli-v*`, `gui-v*`).
5. **Two-phase privilege & confirmation boundary.**
   - Dry-run/planning runs unprivileged when possible and emits `confirm-required` (exiting with a dedicated exit code `10`).
   - Re-invoking with `--yes` triggers a **single** `pkexec`/polkit elevation for system-scoped operations: native/Flatpak/COPR/OBS operations invoke `pkexec <backend>` via fixed allowlisted backend paths (generic `org.freedesktop.policykit.exec` action, working even when `rpmx` is uninstalled), whereas self-elevated operations (`tarball --system`) invoke `pkexec /usr/bin/rpmx --elevated-worker --from tarball ...` via the application-specific `io.github.aka_0x4C3DD.rpmx.pkexec` policy without weakening auth defaults (`auth_admin_keep`/`no`/`no`).
   - `--elevated-worker` treats all arguments as untrusted input (strict operation/source/path/option allowlists, never trusting `HOME`/`RPMX_CONFIG` across `pkexec`, resolving invoking user home via `PKEXEC_UID` against `/etc/passwd` when needed without creating root-owned files in `$HOME`).
   - User-scoped operations (`--user` Flatpaks, AppImages, `~/.local` tarballs) run completely unprivileged. The GUI never runs as root and never writes to CLI stdin.
6. **Pure CLI-wrapping adapters behind traits + embedded `rusqlite` state DB.** `DistroAdapter` and `SourceProvider` wrap underlying package/source CLIs via direct child-process execution (no C/D-Bus package-manager bindings). Both mutable (`dnf`/`dnf5`, `zypper`) and immutable/atomic (`rpm-ostree`, `transactional-update`) backends are first-class from Phase 1, modeling staged / `reboot_required` transactions explicitly.
7. **Split state storage by scope (`rusqlite` bundled).** System-level manifests and history live in `/var/lib/rpmx/state.db` (written only when elevated); user-level manifests and history live in `$XDG_DATA_HOME/rpmx/state.db` (written unprivileged). `rpmx history` merges both via `SQLITE_OPEN_READ_ONLY` without external `sqlite3` CLI dependencies or root-owned files in `$HOME`.

## 2. Repository & Workspace Layout

```
rpmx/
├── Cargo.toml                  # workspace (edition 2024, MSRV 1.93, MIT OR Apache-2.0)
├── rust-toolchain.toml         # local dev channel (stable) + rustfmt + clippy (MSRV 1.93 checked in CI)
├── deny.toml                   # cargo-deny license/advisory/source policy
├── rustfmt.toml                # formatting rules
├── README.md / CONTRIBUTING.md / AGENTS.md
├── LICENSE-MIT / LICENSE-APACHE
├── crates/
│   ├── rpmx-core/              # distro detection, adapter/source traits, v1 events, config, state DB, diagnostics, scheduler
│   ├── rpmx/                   # CLI binary (clap, NDJSON output, pkexec elevation)
│   └── rpmx-gui/               # Relm4 0.11 app (GTK4/libadwaita gnome_48 behind gtk feature), drives rpmx via ExecutionScheduler
├── tests/                      # opaque-box E2E tests (tests/e2e/) and os-release fixtures (tests/fixtures/) (Rust integration & MOCK_BACKEND suites live under crates/*/tests/)
├── .github/
│   ├── CODEOWNERS
│   ├── PULL_REQUEST_TEMPLATE.md
│   ├── ISSUE_TEMPLATE/         # bug_report.yml, feature_request.yml, feedback.yml, config.yml
│   └── workflows/              # CI/CD (§7)
├── packaging/                  # desktop/, flatpak/, policies/, rpm/, systemd/
└── docs/                       # architecture/, design/, operations/, specs/
```

## 3. Phases & Milestones

### Phase 0 — Scaffolding (Week 1)
- Cargo workspace with three crates (`rpmx-core`, `rpmx`, `rpmx-gui`); Edition `2024`, MSRV `1.89`; `deny.toml`, `rustfmt.toml`, `clippy` lints; `MIT OR Apache-2.0` licenses; `CODEOWNERS`, issue templates.
- Define and freeze the **v1 NDJSON event schema & exit code table** in `rpmx-core::events` and document it in `docs/specs/events.md` (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`).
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
1. **COPR** (Fedora): list/enable/disable/search COPR projects (`dnf copr` / COPR API v3), accept shorthand (`owner/project`, `hub/owner/project`) OR normalized browser/COPR links, and inspect per-project packages via `rpmx info <owner/project> --from copr`. Explicit `sources add` remains separate from `install` to preserve repo trust.
2. **OBS** (openSUSE): repo management via `zypper ar` (both `project:sub` shorthand without links and explicit `.repo`/base URLs), plus optional public OBS search.
3. **Flatpak:** remotes, install/remove/search/list/update (`--user` unprivileged and `--system` elevated), AppStream metadata.
4. **AppImage:** managed user directory (`~/.local/share/rpmx/appimages` + `~/.local/share/applications` `.desktop` generation), `AppImageUpdate` integration when present.
5. **Tarballs (prebuilt binary / FHS archives only):** fetch -> optional SHA256 checksum verify -> inspect archive layout (`bin/`, `lib/`, `share/` or single executable; no source compilation) -> install to `/usr/local` (elevated) or `~/.local` (user) -> file manifest recorded in the scope-appropriate SQLite DB for clean uninstall.
6. **Post-`cli-v0.1.0` (`cli-v0.2.0` Stretch, after Phase 3 GUI):** `crates.io` binaries via `cargo-binstall`, static binaries from GitHub Releases.
- **Pre-Phase-3 Hardening & Streaming Gate (mandatory before `rpmx-gui`):**
  1. Migrate `rpmx-core::state` from external `sqlite3` CLI invocations to `rusqlite` (`bundled`, `SQLITE_OPEN_READ_ONLY` reads, explicit `busy_timeout` + corrupt-DB recovery, `deny.toml` + CI checks updated).
  2. Harden privilege & input boundaries: always forward `--from tarball` in `elevate_self_single_pkexec`; treat all `--elevated-worker` args as untrusted with strict source/operation/path/option allowlists and fixed non-mocked backend paths; guard against leading `-` option injection on package/target args (`validate_op` + `--` separation); block tarball hardlinks and pre-existing destination symlink-parent escapes; clean up partial copies on failure/interruption; look up `PKEXEC_UID` via `/etc/passwd` cleanly without writing root files in `$HOME`; keep Polkit `io.github.aka_0x4C3DD.rpmx.pkexec` restricted to `/usr/bin/rpmx` (evaluate `argv1` annotation); document generic vs app-specific Polkit actions; and verify elevation, auth dismissal (`12`), missing backend (`15`), interrupted operation, and recovery across all 6 backend families.
  3. Add streaming child progress (`Event::Progress`), safe `SIGINT`/`SIGTERM` child-cancellation handling (`exit 14`), `rpmx search --provides|--file <path>` (`dnf provides` / `zypper wp`), browser-URL normalization on `sources add`, `rpmx info <owner/project> --from copr` project package listing, parallel downloads (`downloads.parallel` `1..=20` mapped to Fedora `dnf`/`dnf5 --setopt=max_parallel_downloads=<N>`, bounded concurrent provider queries, and optional `downloads.accelerator = "auto"|"curl"|"aria2c"`, while surfacing openSUSE `/etc/zypp/zypp.conf` `download.max_concurrent_connections` read-only without env hacks across `pkexec`), and `RpmxConfig::save()` + `rpmx config list|get|set|reset|export|import` (`bauh`-grade + `rpmx`-native schema across `Sources`, `Updates & Behavior`, and `Advanced`: `enabled`/`priority`, `/etc/rpmx/config.toml` overrides, `updates.{check_interval, notifications, ask_for_reboot, ignored}`, `offline`, `flatpak.scope` & `tarball.scope` `user|system|ask`, `appimage.{dir, desktop_entry, auto_update}`, `downloads.{parallel, accelerator, icons}`, `security.{require_sha256, confirm_third_party_repos}`, `rollback.{backup_on_overwrite, max_backups}`, `cache.ttl_minutes`, `logs.{retention, verbose}`; mirrors remain 100% system-controlled with read-only diagnostics).
  4. Add persistent, size-rotated, auto-redacted diagnostic logging (`$XDG_STATE_HOME/rpmx/logs/`, last ~5 files, lock/race-safe rotation, scrubbing `$USER`/`$HOME`, URL credentials, API tokens; never root-written to `$HOME`) + `-v`/`--verbose` stderr trace + `rpmx diagnostics --export` + safe (~4 KB) pre-filled GitHub issue URL builder (`bug_report.yml`/`feature_request.yml`/`feedback.yml`).
  5. Stand up tiered PR-CI adversarial, scale, concurrency & property test suites (§4): deterministic `10k`-item NDJSON streams, concurrent `rusqlite`/log-rotation contention tests (`SQLITE_BUSY`), `5k`-file tarbombs, hardlink/symlink-parent/corrupt-DB/partial-rollback faults, and `proptest` suites across parsers (`os-release`, `config.toml`, `zypper` XML, `dnf` tables, `rpm-ostree` JSON, `snapper` CSV, `tar -tvf`, log redactor), plus fast offline non-mock container smoke in `ci.yml` (§7.1) and a scripted release VM/host checklist template for `rpm-ostree` / `transactional-update` / interactive `pkexec`.
  6. Ship human + AI/agent contributor docs and GitHub community health files: `README.md`, `CONTRIBUTING.md`, tool-agnostic `AGENTS.md`, `docs/architecture/architecture.md`, `docs/architecture/adapters.md`, `.github/CODEOWNERS`, `.github/PULL_REQUEST_TEMPLATE.md`, and `.github/ISSUE_TEMPLATE/{bug_report,feature_request,feedback,config}.yml`.
  7. Replace local unpushed `cli-v0.1.0` onto the hardened commit (keeping `feat/phase-2-sources` unmerged to `main` until requested).
- **Deliverable:** Hardened **`cli-v0.1.0`** — standalone, multi-source CLI release for Fedora & openSUSE.

### Phase 3 — GUI (Weeks 9–13)
- **Headless `ExecutionScheduler` (`rpmx-core::scheduler`):** resource-aware task queue independent of GTK (`Native/System + flatpak --system`, `flatpak --user`, per-target `appimage`, per-target `tarball`, plus repo-mutation lock sharing), bounded unprivileged parallelism, single active `pkexec` prompt (`AwaitingAuthorization`), 12-state lifecycle (`Queued`..`Cancelled`), pre-commit plan revalidation (auto-proceed if unchanged, pause back to `AwaitingConfirmation` with delta if drifted), Flatpak `--host` safe `ScopeChoice` override placement, subprocess `stderr` warning forwarding, safe cancellation (`Queued` immediate, `Running` safe vs non-interruptible commit deferral via `cancellable`), and lock/process cleanup across failures.
- **Relm4 `0.11.0` + GTK4/libadwaita (`gnome_48` behind `gtk` Cargo feature, `io.github.aka_0x4C3DD.rpmx`):** Pure-Rust view-model, AppStream `.xml`/`.xml.gz` (incl. `<category>`, `<url type="homepage">`, `<project_license>`) & icon cache, host bridge & NDJSON state machines compile and test headlessly in workspace CI; full GTK widgets run via idiomatic `relm4::Component` (`RelmApp`) + event-driven scheduler forwarding (no 50 ms polling) and compile under `--features gtk` across Fedora and openSUSE (including Leap 16.0 `gtk4 4.18` / `libadwaita 1.7`). Documented design tokens & jobs map live in [`docs/design/DESIGN.md`](../design/DESIGN.md). Responsive `adw::NavigationSplitView` (sidebar & dynamic content `HeaderBar`s) + `adw::Breakpoint` + `320px` wrapping layout, persistent bottom progress pill expanding into a multi-row Task Centre (only disabling controls whose resource locks conflict). Views: Dashboard (updates available, actionable error/reboot/offline/host-CLI `adw::Banner`, read-only mirror/network diagnostics, last operation status via `adw::Toast`), Browse/Search (Day-1 local AppStream category suggestions toggleable via `ui.browse_suggestions`, `--provides` toggle, source filter dropdown, `adw::ExpanderRow` details, `adw::Spinner` loading, `Previous`/`Next` pagination, offline-first AppStream `.xml`/`.xml.gz` + system icon themes + `CachedFile` + bounded `curl` HTTPS icon cache when `downloads.icons = true`, and guided 2-step COPR/OBS trust), Installed (inline filter/sort, `AppStream` icons, `adw::ExpanderRow` details, paginated), Updates (inline filter/sort, `AppStream` icons, `adw::ExpanderRow` details, `Update All` + per-package `Ignore`/`Update`, ignored-count hint, paginated), Sources (provider-aware `Enable`/`Disable`/`Remove` via additive `RepoSource.source`, validated Add form, and interactive priority Move Up/Down editor), Task Centre / Activity log, drag-and-drop & file open (`.rpm`/`.AppImage`/`.tar.*`/`.flatpak`), startup `updates.check_on_startup` + TTL + display-free headless `rpmx-gui --check-updates`, CLI ergonomics (`--settings`, `--offline`, `--tab`, `--reset-cache`), packaging-aware atomic `systemd --user` timer management (native `current_exe()`, RPM `/usr/bin/rpmx-gui`, or host `flatpak run --command=rpmx-gui` + `HOST_XDG_CONFIG_HOME` async `systemctl --user`), non-blocking Confirmation sheet (`ask` scope toggle, SHA256 verify/input, plan delta), instant-apply searchable 4-page `adw::PreferencesDialog` (`Sources`, `Appearance`, `Updates & Behavior`, `Advanced` with structured provider SwitchRows/priority Up-Down rows, structured Ignored Updates un-ignore rows, `appimage.dir` folder picker, `ui.startup_tab`/`ui.color_scheme`/`ui.density`, live cache size/timestamp readout, Export/Import TOML, `adw::ExpanderRow` security/rollback/logs, inline save/validation error banner, and per-section Reset), explicit AT-SPI accessible labels + `Ctrl+F`/`Ctrl+O`/`Ctrl+,`/`Ctrl+?` (`adw::Dialog`)/`Ctrl+Q`/`F5` shortcuts, and `"Report Issue / Send Feedback"` dialog.
- **Executor model:** resolves `$RPMX_CLI_BIN` -> sibling `rpmx` -> `PATH` natively, or `flatpak-spawn --host rpmx` when `/.flatpak-info` exists (surfacing a Flatpak onboarding sheet if host `rpmx` is missing); spawns `rpmx --output json`, parses NDJSON events into `ExecutionScheduler` -> Relm4 messages, throttles `10k`-item floods without dropping final completion/errors, and reaps children cleanly.
- **State persistence:** GUI window geometry/display state stays UI-local; CLI owns `/var/lib/rpmx/state.db`, `$XDG_DATA_HOME/rpmx/state.db`, and shared `config.toml` preferences (`RpmxConfig`).
- **Deliverable:** GUI performs full package lifecycle across sources on mutable and immutable Fedora & openSUSE.

### Phase 4 — Hardening, Rollback & GUI `v0.1.0` (Weeks 14–16)
- Transaction journaling (`tx_journal`) across split SQLite DBs, additive `HistoryRecord` (`source`, `rollback_id`), and explicit two-phase backend rollback (`dnf history rollback`, `rpm-ostree rollback`, `transactional-update rollback`, `snapper undochange <pre>..<post>` via allowlisted `snapper`, `flatpak update --commit=<prev>`, and `tarball`/`AppImage` backup blobs saved strictly on overwrite/remove with `--elevated-worker` support for `rpmx rollback --from tarball --system`), exposed cleanly via **Roll Back** buttons in GUI **Activity & History**.
- Wired deferred power-user execution keys (`rollback.auto_snapshot` and `network.timeout_secs` enforced cleanly across non-critical subprocess execution and exposed in searchable instant-apply Preferences) + full audit of `--dry-run`, exit `10`, `--elevated-worker`, Polkit `argv1` (`--elevated-worker`), and `25k`-package soak throughput gates.
- Dedicated `proptest` fuzzing strategies (`os-release`, `v1` events & `HistoryRecord`, `config.toml`, `zypper` XML/`snapper` CSV, `dnf`/`rpm-ostree` parsers, `tar -tvf`, log redactor) + `25k`-package parser/event/`GuiModel` soak suites running directly on `stable` and MSRV `1.93.0` inside [`ci.yml`](../../.github/workflows/ci.yml) without nightly Rust toolchains or cron maintenance.
- **Deliverable:** Local **`gui-v0.1.0`** baseline verified across `stable`, MSRV `1.93.0`, `--no-default-features`, `cargo-deny`, and live Wayland `gtk_widgets`.

### Phase 5 — Packaging & Release Rail (Weeks 17–20)

- **Public Rebrand to `YAPA` (*Yet Another Package management Application*):** keep internal dev/technical identifiers (`rpmx` crates/CLI/`rpmx-gui` binary, `io.github.aka_0x4C3DD.rpmx` App ID, `rpmx-update-check.*` systemd units, `/var/lib/rpmx/`, Polkit action ID), while designing a dedicated `YAPA` icon (`assets/app/icon.svg` using visual/design skills: `canvas-design`, `ui-design`, `high-end-visual-design`) and updating user-facing branding across `README.md`, `packaging/desktop/*.desktop` `Name`, GTK window/`AboutDialog`, Polkit prompt copy, and update notifications.
- **Fedora & openSUSE RPM packaging:** Split RPM subpackages (`rpmx` headless CLI + Polkit policy, and `rpmx-gui` Relm4 GUI + `.desktop`/AppStream/hicolor icon with `Requires: rpmx`) built from one SRPM + `cargo vendor` tarball; COPR auto-publish (Fedora) and OBS `osc` submission (openSUSE) on `cli-v*` / `gui-v*` tags.
- **Flathub / Flatpak:** manifest for `io.github.aka_0x4C3DD.rpmx` spawning host `rpmx` via `flatpak-spawn --host`.
- **Post-Phase-5 Full-Stack Sign-Off Gate:** once RPM subpackages and Flatpak packaging land, run graphical Silverblue/Aeon GNOME desktop sessions, interactive GUI `pkexec`/Polkit prompts, RPM-installed `/usr/bin/rpmx-gui` (`rpm -qf`) native timer probe, and remote GitHub Actions cloud/self-hosted workflows.
- **Deliverable:** automated tag -> build -> package -> publish pipeline (§7.3) shipping under the **YAPA** brand.

## 4. Testing Strategy

| Layer | What | How |
|---|---|---|
| Unit & Property | `os-release`, `v1` events, `config.toml`, `zypper` XML, `dnf` tables, `rpm-ostree` JSON, `snapper` CSV, `tar -tvf`, log redactor | `cargo test` + deterministic `proptest` strategies (`deny.toml`-compatible) |
| Adapter & Source Contract | every `DistroAdapter` / `SourceProvider` passes shared contract + option-injection (`-`-prefixed targets) + malformed output cases | trait-level test suite with mock commands |
| Integration, Edge & Stress (PR CI) | `MOCK_BACKEND` flows, exit codes (`10`/`11`/`12`/`14`/`15`), `10k`-item NDJSON streams, concurrent `rusqlite`/log locks (`SQLITE_BUSY`), `5k`-file tarbombs, hardlink/symlink-parent/corrupt-DB/partial-rollback faults | unprivileged offline `cargo test` in PR CI |
| Offline & Podman Distro Integration (PR CI) | real `rusqlite`, local `.rpm` + repo query, `flatpak --user` local OSTree repo, `tarball` install/remove, plus Podman `fedora:latest`/`rawhide` (`dnf5`) and `opensuse/tumbleweed`/`leap:16.0` (`zypper`) live packages & Xvfb GTK checks | `scripts/integration/offline-container-smoke.sh` and `scripts/integration/distro-container-integration.sh` in `ci.yml` / `gui-ci.yml` |
| Flatpak & Live Systemd Integration | `io.github.aka_0x4C3DD.rpmx` against `org.gnome.Platform//49` (`/.flatpak-info`, `flatpak-spawn --host`, `--check-updates`, `--headless-smoke`, `FlatpakHost` timers) + live `systemd --user` D-Bus timer install/enable/disable/remove & GUI failure propagation | `scripts/integration/flatpak-integration.sh` + `RPMX_REAL_SYSTEMD_TEST=1` / `gtk_widgets` in `ci.yml` / `gui-ci.yml` |
| Immutable VM Integration (PR / Manual) | 3-boot KVM/QEMU lifecycle on booted **Fedora CoreOS** (`rpm-ostree`) and **openSUSE MicroOS** (`transactional-update` + `snapper`): `detect`, unprivileged phase-1 planning, staged install -> reboot verify + `offline-container-smoke.sh` + `rpmx-gui --check-updates` -> `rollback` -> reboot verify | `scripts/integration/vm-immutable-integration.sh` + `.github/workflows/vm-immutable.yml` |
| Integration (GUI) | pure-Rust Relm4 model/stream tests (`10k`/`25k`-item floods, progress throttling, cancel/re-trigger races, partial/corrupt stdout, `/.flatpak-info` host fallback) + empty/error/offline/denied/reboot-required/narrow-width states | headless `cargo test` + `dbus-run-session` / `xvfb-run` GTK smoke in `ci.yml` / `gui-ci.yml` |
| Parser Property Fuzz & 25k Soak | `proptest` parser/`v1`-event/redactor properties + `25k`-package parser/event/`GuiModel` soak gates running on `stable` & `1.93.0` | `property_and_stress.rs` & `gui_model.rs` in PR `ci.yml` (plus Podman distro tests) |
| Self-Hosted VM / Post-Phase-5 Release Gate | atomic GNOME desktop GUIs (Silverblue/Aeon), RPM-installed `/usr/bin/rpmx-gui` native detection, interactive `pkexec`/Polkit prompt, `SIGINT` recovery, and remote GitHub Actions VM runs | post-Phase-5 sign-off (`native-distro-vm` `[self-hosted, rpmx-native]` + release checklist before `cli-v*` / `gui-v*` tags) |
| Lint | formatting, clippy `-D warnings`, MSRV (`1.93`), `cargo-deny` (`rusqlite 0.43`, zero ignored advisories) | CI gates |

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
Matrix (with `permissions: contents: read` and SHA-pinned GitHub Actions): `ubuntu-latest` runs `rustfmt`, `clippy --all-features -- -D warnings`, `--no-default-features` clippy/tests, `cargo-deny`, MSRV (`1.93.0`) full checks, unit + deterministic `proptest` suites, `MOCK_BACKEND` adversarial/scale/concurrency integration tests (`10k`-item streams, concurrent SQLite/log locks, `5k`-file tarbombs); Ubuntu VM Podman `distro-containers` (`fedora:latest`, `fedora:rawhide`, `opensuse/leap:16.0`, `opensuse/tumbleweed:latest`) run `scripts/integration/distro-container-integration.sh` (full tests, Xvfb GTK widgets, `--no-default-features`, offline smoke, and real `dnf5`/`zypper` transactions); and `systemd-timer-integration` enables `loginctl enable-linger` + `user@${uid}.service` to verify live `RPMX_REAL_SYSTEMD_TEST=1` and `RPMX_REQUIRE_DISPLAY=1` `gtk_widgets` against a real D-Bus/user systemd manager.

### 7.2 `gui-ci.yml`
`rpmx-gui` crate (SHA-pinned actions): Ubuntu (`1.93.0` + `stable`) runs headless `rpmx-gui --check-updates` & model/scheduler tests plus `dbus-run-session` / `RPMX_REQUIRE_DISPLAY=1 GSK_RENDERER=cairo xvfb-run -a` live `--features gtk` checks; Ubuntu VM Podman `distro-gtk-containers` runs `scripts/integration/distro-container-integration.sh` across `fedora:latest`, `opensuse/tumbleweed:latest`, and `opensuse/leap:16.0`; `flatpak-integration` builds Leap 16.0 stage binaries and runs `scripts/integration/flatpak-integration.sh` (`org.gnome.Platform//49`, `flatpak-spawn --host`, `--headless-smoke`, `FlatpakHost` live systemd timers); plus `workflow_dispatch` `native-distro-vm` (`[self-hosted, linux, x64, rpmx-native]`) for bare-metal/VM `rpm-ostree`, `transactional-update`, and interactive Polkit validation.

### 7.3 `release.yml` — on tags `cli-v*` and `gui-v*`
1. Verify scripted VM/host release checklist for real `rpm-ostree`, `transactional-update`, interactive `pkexec`/Polkit, and `SIGINT` recovery.
2. Build target binaries (`x86_64` + `aarch64`) on Fedora and openSUSE containers.
3. `cargo vendor` -> vendor tarball; generate SRPMs via spec files.
4. Publish GitHub Release (artifacts + `git-cliff` notes).
5. **COPR:** trigger build via COPR API using repository secret.
6. **OBS:** `osc` commit `packaging/` to the OBS package using secret key.
7. Flatpak build & publish on `gui-v*` tags (optional gate).

### 7.4 `vm-immutable.yml`
Triggered on PRs/pushes touching `core`/`cli`/`scripts` paths and `workflow_dispatch` (SHA-pinned actions; no cron schedule): `build-vm-stage` builds portable Leap 16.0 (`glibc 2.40`) `rpmx`, `--no-default-features` `rpmx-gui`, and `rpmx-dummy.rpm`; `immutable-vm` (`ubuntu-24.04` matrix: `coreos`, `microos`) caches base QCOW2 images by live upstream SHA256 and runs `scripts/integration/vm-immutable-integration.sh` across full 3-boot KVM cycles (`install` -> reboot -> verify + smoke + `--check-updates` -> `rollback` -> reboot -> verify).

## 8. Immediate Next Actions

1. ~~Scaffold the Cargo workspace, `deny.toml`, `rustfmt.toml`, and `MIT`/`Apache-2.0` licenses.~~ (Done)
2. ~~Write `docs/specs/events.md` (`v1` NDJSON event schema + exit code table) and implement `rpmx-core::events`.~~ (Done)
3. ~~Stand up `.github/workflows/ci.yml` with lint, MSRV, `cargo-deny`, and test gates.~~ (Done)
4. ~~Implement `rpmx detect` + `/etc/os-release` / atomic-system parser with TDD fixture tests.~~ (Done)
5. ~~Build Phase 1 mutable (`dnf`/`dnf5`, `zypper`) and immutable (`rpm-ostree`, `transactional-update`) adapters with `MOCK_BACKEND` and live Fedora/Tumbleweed/Leap container verification.~~ (Done)
6. ~~Add polkit policy (`packaging/policies/`) + configurable source priority config (`config.toml`) and begin Phase 2 `SourceProvider` expansion (`FlatpakProvider` `--user`/`--system`).~~ (Done)
7. ~~Implement Phase 2 `COPR` (Fedora), `OBS` (openSUSE), `AppImage`, and verified `Tarball` `SourceProvider` backends + split SQLite state DB (`cli-v0.1.0` baseline).~~ (Done)
8. ~~Execute **Pre-Phase-3 Hardening & Streaming Gate**: migrate `state.rs` to `rusqlite` (`bundled` + `busy_timeout`/corruption recovery), apply all 11 `pkexec`/Polkit/`--elevated-worker` security hardening refinements + leading `-` CLI option-injection & tarball hardlink/symlink-parent/partial-copy guards, add streaming `Event::Progress` + `SIGINT`/`SIGTERM` cancellation (`exit 14`), `search --provides`/`--file`, COPR/OBS browser-URL normalization & `info --from copr` package list, parallel downloads (`dnf`/`dnf5 --setopt=max_parallel_downloads`, bounded concurrent provider fetches, optional `aria2c`, read-only openSUSE `zypp.conf` concurrency status), full `RpmxConfig::save()` + `rpmx config list|get|set|reset|export|import` (`bauh`-grade + `rpmx`-native settings schema & system-controlled mirrors), persistent lock-safe rotated/redacted diagnostic logs + `rpmx diagnostics --export`, tiered PR-CI `proptest`/scale/concurrency/adversarial suite + fast offline non-mock container smoke (`ci.yml`) + scripted VM checklist template, full contributor/GitHub kit (`README.md`, `CONTRIBUTING.md`, `AGENTS.md`, `docs/architecture/architecture.md`, `docs/architecture/adapters.md`, `.github/` templates + `CODEOWNERS`), and move local `cli-v0.1.0` to the hardened commit.~~ (Done)
9. ~~Build Phase 3 (`1.93` MSRV + `rusqlite 0.43` + `Relm4 0.11.0`/`gnome_48` behind `gtk` feature + `opensuse/leap:16.0`), strict CLI `ask` scope guard + `cancellable` commit-stage deferral, headless `ExecutionScheduler` (`rpmx-core::scheduler` incl. Flatpak `--host` override placement & `stderr` warnings), additive `RepoSource.source`, idiomatic `relm4::Component` GUI ([`docs/design/DESIGN.md`](../design/DESIGN.md), full `ui-states`/`ui-a11y` compliance, Browse/Installed/Updates pagination, source filter, Updates `Update All`/`Ignore`, Sources provider + priority editor, AppStream `.xml.gz` + `CachedFile`/bounded `curl` icons, guided COPR/OBS trust, searchable 4-page `adw::PreferencesDialog`, `"Report Issue / Send Feedback"` dialog, drag-and-drop, Flatpak host bridge, display-free `--check-updates` & packaging-aware async `systemd --user` timers), live GTK/Xvfb widget tests + desktop/mobile Light/Dark rendered checks, SHA-pinned `.github/workflows/{ci,gui-ci,vm-immutable}.yml`, and real-environment Phase 3 integration verification (Podman Fedora 45 `dnf5`, openSUSE Tumbleweed & Leap 16.0 `zypper`, Flatpak `org.gnome.Platform//49` + `flatpak-spawn --host`, live `systemd --user` D-Bus timers, and 3-boot KVM VMs for Fedora CoreOS `rpm-ostree` & openSUSE MicroOS `transactional-update`/`snapper`).~~ (Done; graphical Silverblue/Aeon GNOME sessions, interactive GUI `pkexec`, RPM-installed `/usr/bin/rpmx-gui` host probe, and remote GitHub Actions VM execution are explicitly scheduled for post-Phase-5 sign-off)
10. ~~Implement Phase 4 explicit backend rollback (`dnf`, `rpm-ostree`, `transactional-update`, `snapper undochange`, `flatpak --commit`, `tarball`/`AppImage` backup blobs on overwrite/remove), `tx_journal` + `HistoryRecord` (`source`/`rollback_id`), `rollback.auto_snapshot` + `network.timeout_secs` subprocess/UI wiring, GUI **Roll Back** confirmation actions, `proptest` `v1`-event/parser fuzzing + `25k`-package soak suites on `stable` & `1.93.0` (`ci.yml`), and Polkit/`--elevated-worker` security audit.~~ (Done on `feat/phase-4-rollback`; tagging `gui-v0.1.0` / release push pending user request and post-Phase-5 full-stack sign-off)
11. ~~Stand up Phase 5 public **YAPA** (*Yet Another Package management Application*) branding (`assets/app/icon.svg`, `README.md`, `packaging/desktop/*.desktop`/GUI/Polkit/systemd/notification strings while keeping internal `rpmx` IDs), split RPM subpackage specs (`rpmx` CLI + Polkit, `rpmx-gui` GUI + hicolor icon with `Requires: rpmx`), `cargo vendor` script, AppStream metainfo, Flathub manifest, `cli-v0.2.0` Stretch providers (`cargo-binstall`, `github-releases`), and `.github/workflows/release.yml`, plus Fedora 45 & openSUSE Tumbleweed Podman RPM build/install + RPM ownership/version probes (`rpm -qf /usr/bin/rpmx-gui`), `desktop-file-validate`, `appstreamcli validate`, and Flatpak `org.gnome.Platform//49` `--headless-smoke` verification.~~ (Done on `feat/phase-5-packaging`; interactive graphical GNOME desktop `pkexec` prompts and remote tag/COPR/OBS secret publishing happen at release-tag time)
