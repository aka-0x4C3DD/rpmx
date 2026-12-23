# Changelog

All notable changes to **YAPA / rpmX** (`rpmx-core`, `rpmx`, and `rpmx-gui`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html) with unified `v*` release tags (`v0.*` and `-alpha`/`-beta`/`-rc` tags are marked as GitHub pre-releases via `--prerelease`).

## [Unreleased]

## [0.1.5] - 2026-12-23

### Security

- Fail-closed `merge_verified_status` in DNF adapter when mixed official and third-party repositories provide a package (`rpmx-core`).
- Fail-closed Flatpak `ostree` `repo/config` Flathub `url`/`metalink` and DNS-label verification, including when custom `appstream_dirs` are configured (`rpmx-core`).
- Pre-extraction (`tar --numeric-owner -tvf`) and post-extraction tree caps on compressed archive size, entry count, per-file size, and cumulative uncompressed bytes for tarball installs (`rpmx-core`).
- Expanded presigned-URL query/fragment and key-value secret redaction across `diagnostics` and `SystemRunner` command logging (`rpmx-core`), plus linear-time non-regex Mermaid arrow stripping in `tests/e2e/harness.py` (resolving all 6 CodeQL / CWE code-scanning alerts).

### Fixed

- Per-canonical-DB-path intra-process SQLite writer `Mutex` registry (`DB_WRITE_LOCKS`), `PRAGMA user_version` schema-DDL gating (preserving `DELETE` journal mode for unprivileged read-only queries), and `15s` cross-process `busy_timeout` (`rpmx-core`).
- `SystemRunner` `C`/`POSIX` -> `C.UTF-8` `LC_CTYPE` fallback, partial Flatpak/tarball scope `Event::Warning` surfacing in `list --installed`, scope-qualified `Remove` accessibility labels in `rpmx-gui`, bounded `$USER`/`$HOME` diagnostics leak checks in `flatpak-integration.sh`, full-deadline `WNOHANG`/`SIGTERM`/`SIGKILL` PTY child reaping in `verify-polkit-interactive-container.sh`, and explicit `rpm -q` swap checks in `verify-rpm-upgrade-swap.sh`.

### Changed

- Upgraded all GitHub Actions workflows (`ci.yml`, `gui-ci.yml`, `vm-immutable.yml`, `release.yml`) to 40-char SHA-pinned Node 24 actions, bounded `distro-containers` timeout (`25m`), and aligned with GitHub Default CodeQL Setup.
- Added repository quality & review configurations (`cargo-spellcheck`, `cargo-mutants`, `typos`, `cargo-vet` `supply-chain/`, Qlty `.qlty/qlty.toml` scanning `dist/polkit`, SonarQube Cloud `sonar-project.properties` + `.sonar-config.json` including `dist`, Gitar `.gitar/`, local Graphify `.agents/rules/graphify.md`, and scoped `AND` `.gitleaks.toml` allowlists).
- Hardened `.github/workflows/release.yml` with `env:`-bound workflow expressions, removal of the unused `Swatinem/rust-cache` step from `verify-and-source`, `persist-credentials: false` on all checkouts, and `pipefail`-safe `grep` / `find` checks.

## [0.1.4] - 2026-12-18

### Fixed

- **Non-English locale parsing safety (`rpmx-core`):** Updated `SystemRunner` to preserve a UTF-8 `LC_CTYPE` (`C.UTF-8` fallback when unset or empty), remove `LC_ALL`, and force `LC_MESSAGES=C` and `LANGUAGE=C` for backend subprocesses so localized error messages do not break parser contracts.
- **Dual-scope `list --installed` & scoped GUI removal (`rpmx-core`, `rpmx`, `rpmx-gui`):** Added additive optional `scope` to `PackageSummary`, propagated `user`/`system` scopes across Flatpak, tarball, AppImage, and GitHub Releases listings, disambiguated duplicate `(source, name)` rows with `::<scope>` widget names and explicit `--user`/`--system` flags on `Remove`, and honored `scope` when listing installed packages via CLI.
- **Stacked immutable-reboot warning (`rpmx-gui`):** Surfaced a non-blocking warning in confirmation dialogs on immutable systems (`UiBanner::RebootRequired`) when queuing additional native or elevated operations before rebooting.

### Changed

- **Automated edge-case & container verification:** Added real local-HTTP redirect/429/timeout/proxy-redaction integration tests, mid-flight `SIGKILL` recovery, unwritable `0o555` prefix refusal, hostile filename rejection, real GTK4 `DropTarget` drag-and-drop emission, interactive PTY Polkit PAM / `AUTH_ADMIN_KEEP` verification, Flatpak FUSE Document Portal read/append + redacted OpenURI checks, Wayland `GDK_SCALE=2` + custom `gtk.css` + FUSE unmount cleanup, and Fedora / openSUSE Tumbleweed RPM upgrade & `yapa-cli` <-> standalone `yapa-gui` swap tests across CI and release workflows.

## [0.1.3] - 2026-12-14

### Fixed

- Removal respects `--user` and `--system` when the same application is installed twice. Ordinary removal keeps user data. Explicit data deletion cannot be undone by package rollback.
- YAPA checks for a complete v1 event stream and matching exit status before reporting success. It asks again if a confirmation plan changes. Interrupted update checks leave the cache out of date.
- Native-only builds now exclude optional providers. GTK tests exercise keyboard navigation on a private Wayland session as well as X11.

### Security

- The GUI refuses to run as root. The elevated tarball worker uses fixed system paths and a restricted environment.
- Installation verifies and copies the same staged files. Tarball installs enforce the configured SHA-256 requirement. New download metadata omits URL credentials, queries and fragments.
- Removal checks for changed package files and verifies backups before deleting originals. Older AppImage backups without checksums require a fresh install from a trusted source.
- Updated `serde_json` to 1.0.157.

## [0.1.2] - 2026-12-07

Patch **`v0.1.2`** pre-release of **YAPA** (`yapa-gui` and `yapa-cli`) fixing Dashboard GPU stat-number glyph clipping, hardening Flatpak FUSE portal testing with a live `.flatpak` release gate, and syncing openSUSE Tumbleweed container snapshots.

### Fixed

- **Dashboard GPU stat-number glyph clipping (`rpmx-gui`):** Switched `.rpmx-stat-value` from fractional `1.38em` to Libadwaita `.title-2` integer scale `font-size: 1.5em` and moved 6px vertical insets onto the stat-cell inner `vbox` (`margin_top(6)` / `margin_bottom(6)`), preventing FreeType synthetic-bold digit crowns from clipping flat in GTK4 GPU glyph atlases (`GskVulkanRenderer` / `GskGLRenderer`) and guarding against user `button` padding rules, backed by the `assert_stat_value_gpu_glyph_top_unclipped` GPU scanline taper regression test.
- **Isolated Flatpak FUSE portal testing & live `.flatpak` release smoke gate:** Updated `scripts/flatpak-integration.sh` to auto-wrap in an ephemeral `0700` `XDG_RUNTIME_DIR` and `dbus-run-session` whenever `$XDG_RUNTIME_DIR/doc` lacks an active `fuse.portal` mount, added `--bundle <bundle.flatpak> [host-rpmx-bin]` verification, and gated `build-flatpak` in `.github/workflows/release.yml` on a live post-export `yapa-gui-v0.1.2.flatpak` smoke check.
- **openSUSE Tumbleweed container snapshot sync:** Added `zypper --non-interactive dup --no-recommends` after `zypper refresh` in `scripts/distro-container-integration.sh` and `.github/workflows/release.yml` before installing `gtk4-devel` / `libadwaita-devel` to prevent rolling base-image vs. mirror snapshot skew.

## [0.1.1] - 2026-12-06

Synchronized **`v0.1.1`** pre-release of **YAPA** (`yapa-gui` and `yapa-cli`) aligning crate versions, provider HTTP `User-Agent` headers, and distribution metadata.

### Changed

- Bumped workspace and crate versions (`rpmx-core`, `rpmx`, `rpmx-gui`) to `0.1.1`, synchronized `rpmx.spec`, AppStream metainfo, Flatpak manifest (`v0.1.1`), issue templates, E2E metadata checks, and `README.md` installation examples.
- Derived `CRATES_USER_AGENT` and `GITHUB_USER_AGENT` dynamically from `CARGO_PKG_VERSION` via `env!("CARGO_PKG_VERSION")`.

## [0.1.0] - 2026-12-06

Initial **`v0.1.0`** pre-release of **YAPA** (*Yet Another Package management Application* — `yapa-gui` GTK4/Libadwaita desktop app + `yapa-cli` hardened multi-source `rpmx` CLI).

### Added

- **Desktop GUI (`yapa-gui` / `rpmx-gui`, `v0.1.0`):**
  - Idiomatic `Relm4 0.11` + `GTK4` + `libadwaita` application (`io.github.aka_0x4C3DD.rpmx`) behind `--features gtk`, backed by the headless resource-aware `ExecutionScheduler` (`12`-state task lifecycle, single active Polkit slot, pre-commit plan-drift revalidation, and cooperative/deferred cancellation).
  - Responsive `adw::NavigationSplitView` (`<= 360px` narrow mobile reflow through desktop widths) across **Dashboard**, **Browse**, **Installed**, **Updates**, **Sources**, and **Activity & History**, plus drag-and-drop / local package opening (`.rpm`, `.AppImage`, `.tar.*`, `.flatpak`).
  - System-first appearance (`ui.theme = "system"` default respecting host GTK4 & icon themes without overriding custom accents, plus optional Libadwaita presets), host OS hero logos, full-color AppStream/hicolor icons with bounded HTTPS caching, and compact verified checkmark badges (`.rpmx-verified-badge`).
  - Searchable 4-page `adw::PreferencesDialog` (**Sources**, **Appearance**, **Updates & Behavior**, **Advanced**), guided 2-step COPR/OBS trust confirmation, explicit **Roll Back** actions in Activity & History, and packaging-aware `systemd --user` update-check timer management (`rpmx-gui --check-updates`).
  - Zero-auth **Diagnostics & Feedback** dialog (`Copy Redacted Bundle`, portal-safe `Save Redacted Bundle…`, collapsible read-only monospace redacted Markdown preview, and `Open on GitHub` with `Copy Issue URL` fallback).
- **Headless CLI & Core (`yapa-cli` / `rpmx` / `rpmx-core`, `v0.1.0`):**
  - Frozen `v1` NDJSON event stream (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`) and deterministic exit codes (`0`, `1`, `2`, `10`–`15`) documented in [`docs/events.md`](docs/events.md).
  - Mutable and immutable distro adapters for Fedora (`dnf5`/`dnf`, `rpm-ostree` with `staged` & `reboot_required` tracking) and openSUSE (`zypper`, `transactional-update` + `snapper` snapshots/rollback).
  - Multi-source `SourceProvider` routing across `native`, `flatpak` (`--user`/`--system`), `copr`, `obs`, `appimage`, SHA256-verified FHS `tarball`, `cargo-binstall`, and `github-releases`, plus `--delete-data` / `--purge-data` user-data cleanup safeguards.
  - Split embedded `rusqlite` (`0.43`, `DELETE` journal mode) state stores (`/var/lib/rpmx/state.db` and `$XDG_DATA_HOME/rpmx/state.db`) with `tx_journal` and two-phase rollback across native, immutable, Flatpak, tarball, AppImage, and GitHub Releases backends.
  - Layered `RpmxConfig` (`rpmx config list|get|set|reset|export|import`), size-rotated redacted logs, and `rpmx diagnostics` (`--template`, `--tail`, `--export <path|->`).
- **Release & Distribution Packaging (`v0.1.0`):**
  - Automated `.github/workflows/release.yml` triggered on unified `v*` tags (`--prerelease` for `v0.*` and `-(alpha|beta|rc)`), publishing only end-user installable packages and `SHA256SUMS.txt` on GitHub Releases while keeping source tarballs, `cargo vendor` archives, and `.src.rpm` files internal to CI/COPR/OBS pipelines:
    - Portable `x86_64` and `aarch64` archives `yapa-cli-v0.1.0-linux-<arch>.tar.gz` and `yapa-gui-v0.1.0-linux-<arch>.tar.gz` (with `yapa-gui` bundling sibling `rpmx`).
    - Binary RPMs (`dist/rpm/rpmx.spec`, `Name: yapa`) using `.fedora` / `.opensuse` dist labels: `yapa-cli` and standalone `yapa-gui` (bundling `/usr/bin/rpmx` + Polkit policy directly, `Provides: rpmx`, mutual `Conflicts:` with `yapa-cli`).
    - GPU-accelerated (`--device=dri`) Flatpak bundle `yapa-gui-v0.1.0.flatpak` using the `flatpak-spawn --host rpmx` boundary.

### Security

- Enforced workspace-wide `#![forbid(unsafe_code)]` and `cargo-deny` (`MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `Unicode-3.0`; zero ignored advisories).
- Restricted Polkit action `io.github.aka_0x4C3DD.rpmx.pkexec` to `/usr/bin/rpmx --elevated-worker` (`auth_admin_keep`/`no`/`no`), `FIXED_SYSTEM_DIRS` backend resolution, `/etc/passwd` `PKEXEC_UID` lookup with zero root-owned files in `$HOME`, `validate_non_flag` option-injection guards, tarball symlink/hardlink/ancestor-symlink rejection, and automatic `$USER`/`$HOME`/credential/token redaction (`SECURITY.md`).

[Unreleased]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.5...HEAD
[0.1.5]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/aka-0x4C3DD/rpmx/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/aka-0x4C3DD/rpmx/releases/tag/v0.1.0
