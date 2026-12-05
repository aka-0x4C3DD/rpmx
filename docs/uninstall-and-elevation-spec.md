# Uninstall Data Cleanup (`--delete-data`) & Privilege Elevation (`pkexec`) Specification

This document specifies the privilege elevation boundary (`pkexec` / `--elevated-worker`), the opt-in user data cleanup contract (`--delete-data`, Option A), and the maintenance fixes verified alongside `feat/a11y-uninstall-data-hardening`.

---

## 1. Privilege Elevation & `--elevated-worker` Contract

### 1.1 Two-Phase Elevation Routing

All mutating operations enforce two-phase planning (`ExitCode::ConfirmRequired` = `10` without `--yes`) followed by scoped execution:

```text
Unprivileged CLI / GUI
  ├─ User-scoped sources (flatpak --user, appimage, tarball --user, cargo-binstall, github-releases)
  │    └─ Direct execution without pkexec
  ├─ System package managers (dnf, dnf5, zypper, rpm-ostree, transactional-update, flatpak --system)
  │    └─ /usr/bin/pkexec /usr/bin/<ELEVATED_BACKEND> ... (resolved strictly in FIXED_SYSTEM_DIRS)
  └─ System-scoped tarball (`tarball --system`)
       └─ /usr/bin/pkexec /usr/bin/rpmx --elevated-worker --output <fmt> --system --yes ...
```

- **`ELEVATED_BACKENDS`** ([`crates/rpmx-core/src/adapter/mod.rs`](../crates/rpmx-core/src/adapter/mod.rs)): `dnf`, `dnf5`, `zypper`, `snapper`, `rpm-ostree`, `transactional-update`, `flatpak`.
- **`FIXED_SYSTEM_DIRS`**: `/usr/bin`, `/usr/sbin`, `/bin`, `/sbin` (never `$PATH`).
- **Denial & missing binary mapping**: `pkexec` exit `126` (dismissed) or `127` (not authorized / agent unavailable) and `ErrorKind::NotFound` on `/usr/bin/pkexec` map to `BackendError::ElevationFailed` -> `ExitCode::ElevationFailed` (`12`) + `Event::Error { code: "elevation_failed" }`.

### 1.2 Polkit Policy & `--elevated-worker` Boundary

[`dist/polkit/io.github.aka_0x4C3DD.rpmx.policy`](../dist/polkit/io.github.aka_0x4C3DD.rpmx.policy) registers action `io.github.aka_0x4C3DD.rpmx.pkexec`:

| Policy Attribute / Rule | Value / Invariant | Enforcement Point |
|---|---|---|
| Action ID | `io.github.aka_0x4C3DD.rpmx.pkexec` | `dist/polkit/io.github.aka_0x4C3DD.rpmx.policy` |
| `<defaults>` | `allow_any=no`, `allow_inactive=no`, `allow_active=auth_admin_keep` | Polkit daemon |
| `org.freedesktop.policykit.exec.path` | `/usr/bin/rpmx` | Polkit + `elevate_self_single_pkexec` |
| `org.freedesktop.policykit.exec.argv1` | `--elevated-worker` | Polkit + `build_elevated_worker_args` |
| Allowed worker operations | `install --from tarball [--sha256 <64-hex>] <target>`, `remove --from tarball <pkg>`, `rollback --from tarball [<tx_id>]` | `validate_elevated_worker` ([`crates/rpmx/src/main.rs`](../crates/rpmx/src/main.rs)) |
| Required flags | `--system --yes` | `validate_elevated_worker` (else exit `2` `invalid_elevated_worker`) |
| Forbidden flags | `--user`, `--dry-run`, `--delete-data`, non-tarball `--from`, flag-like targets | `validate_elevated_worker` (exit `2`) |
| Worker config & logging | Ignores user `config.toml`; logs strictly to `/var/log/rpmx/rpmx.log` | `run_elevated_worker`, `DiagnosticLogger::from_env` |
| Event stream contract | Parent emits `Event::Start`; worker skips `start` and streams raw `v1` NDJSON lines | `main()` + `raw_v1_sink` |

### 1.3 Split State & Zero Root `$HOME` Pollution

- **System SQLite DB (`/var/lib/rpmx/state.db`)**: Root-owned, opened in `PRAGMA journal_mode = DELETE` ([`crates/rpmx-core/src/state.rs`](../crates/rpmx-core/src/state.rs)). Because `DELETE` mode does not require `-shm` / `-wal` sidecars, unprivileged `rpmx list`, `rpmx info`, and `rpmx history` queries succeed via `SQLITE_OPEN_READ_ONLY` even when `/var/lib/rpmx` is `0o555` and `state.db` is `0o444`.
- **`PKEXEC_UID` write guard**: `StateStore::with_write_tx` refuses `StateScope::User` writes whenever `is_effective_root() && PKEXEC_UID.is_some()` (unless `RPMX_USER_STATE_DB` is explicitly overridden in test harnesses). `RpmxConfig::save()` likewise refuses root writes under `PKEXEC_UID`.

### 1.4 Isolated `pkexec` + `polkitd` Root-Mutation Verification

Executed inside an ephemeral rootless Fedora 45 Podman container (`dbus-daemon --system`, `/usr/lib/polkit-1/polkitd`, `/usr/bin/rpmx`, `/usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy`, unprivileged `testuser` UID `1000`) with zero mutation to live host `/`:

| # | Check | Observed Result |
|---|---|---|
| 1 | `pkaction --verbose --action-id io.github.aka_0x4C3DD.rpmx.pkexec` | `org.freedesktop.policykit.exec.path -> /usr/bin/rpmx`, `org.freedesktop.policykit.exec.argv1 -> --elevated-worker`, `implicit active: auth_admin_keep` |
| 2 | Unprivileged `rpmx --output json --system --yes install --from tarball ...` with Polkit denying | Exit `12` (`"code":"elevation_failed"`, `"exit_code":12`); `/usr/local/bin/demo` and `/var/lib/rpmx/state.db` absent |
| 3 | Same command with container-scoped `/etc/polkit-1/rules.d/99-rpmx-test.rules` allowing `io.github.aka_0x4C3DD.rpmx.pkexec` for `testuser` | Exit `0`; transitions via `/usr/bin/pkexec /usr/bin/rpmx --elevated-worker ...`; writes `-rwxr-xr-x root:root /usr/local/bin/demo`, `/var/lib/rpmx/state.db` (`PRAGMA journal_mode = delete`), `/var/log/rpmx/rpmx.log` |
| 4 | Unprivileged `rpmx --system list --installed`, `rpmx --system info --from tarball demo-1.0`, and `rpmx history` with `/var/lib/rpmx` at `0o555` and `state.db` at `0o444` | All exit `0`; `demo-1.0` and `tarball-1` returned; `find "$HOME" -uid 0` empty |
| 5 | Authorized `pkexec` `rpmx --system --yes remove --from tarball demo-1.0` then `rollback --from tarball` | Both exit `0`; `remove` deletes `/usr/local/bin/demo` and saves backup blob; `rollback` verifies SHA256 and restores `/usr/local/bin/demo` (`demo-1.0-ok`) |
| 6 | Direct `/usr/bin/rpmx --output json --elevated-worker ...` with `--delete-data`, `--user`, or `--dry-run` | All 3 return exit `2` (`"code":"invalid_elevated_worker"`) |

---

## 2. Opt-In Uninstall Data Cleanup (`--delete-data`, Option A)

### 2.1 Design Decision & Rationale

`rpmx` retains **Option A**: `--delete-data` strictly removes **validated user-scoped XDG data and cache directories** (`$XDG_DATA_HOME/<app>` and `$XDG_CACHE_HOME/<app>`, plus Flatpak `--user` sandboxed `~/.var/app/<app_id>`). It intentionally **preserves**:

- Non-XDG dotfolders directly under `$HOME` (`$HOME/.<name>`, e.g., `$HOME/.DemoApp`, `$HOME/.my-cli`, `$HOME/.mygh`, `$HOME/.ssh`, `$HOME/.gnupg`, `$HOME/.cargo`)
- `$XDG_CONFIG_HOME` (`~/.config/<app>`)
- `$XDG_STATE_HOME` (`~/.local/state/<app>`)
- Reserved/system XDG directories (`PROTECTED_XDG_DIRS`, 33 entries including `rpmx`, `applications`, `icons`, `flatpak`, `mozilla`, `chromium`, `google-chrome`, `ssh`, `gnupg`, `cargo`, `rustup`, `systemd`)
- Generic single-word names (`GENERIC_NAMES`, 38 entries including `app`, `bin`, `cli`, `config`, `data`, `cache`, `home`, `local`, `user`)
- Any symlinked XDG base or target path

**Why Option A is chosen over `$HOME/.<dotfolder>` expansion (Option B):**
1. **No package-level ownership manifest for user data:** Tarballs, AppImages, and GitHub Releases carry no declarative user-data manifest. Deleting top-level `$HOME/.<name>` directories on heuristic string matching risks destroying irreplaceable personal dotfiles (e.g., `.ssh`, `.git`, `.vim`, `.gnupg`, `.mozilla`) because no static blocklist in `$HOME` is complete.
2. **Configuration & state preservation:** Keeping `$XDG_CONFIG_HOME` and `$XDG_STATE_HOME` prevents accidental loss of user preferences, auth tokens, or logs unless the user explicitly removes them, matching the GUI confirmation subtitle (`"Deletes this app's per-app user data and cache in your XDG home directories."`).
3. **Symlink & root-elevation safety:** Narrowing the cleanup boundary to `$XDG_DATA_HOME` and `$XDG_CACHE_HOME` allows strict parent-canonicalization and non-symlink preflight checks before any binary or manifest is mutated.

### 2.2 Provider Support Matrix

| Provider | `supports_delete_data()` | Scope Allowed | Target Paths Cleaned | Refusal Conditions (`UnsupportedOp` / exit `1`) |
|---|---|---|---|---|
| `flatpak` | `scope == User` | `--user` only | `~/.var/app/<app_id>` (via `flatpak --user uninstall -y --delete-data`, never `--unused`) | `--system`, root / `PKEXEC_UID` |
| `appimage` | `true` | User only | `$XDG_DATA_HOME/<cand>`, `$XDG_CACHE_HOME/<cand>` | Root / `PKEXEC_UID`, relative/symlink XDG paths |
| `tarball` | `scope == User` | `--user` only | `$XDG_DATA_HOME/<cand>`, `$XDG_CACHE_HOME/<cand>` (from manifest name + `bin/*` names) | `--system`, root / `PKEXEC_UID`, `--elevated-worker` (exit `2`) |
| `github-releases` | `true` | User only | `$XDG_DATA_HOME/<repo>`, `$XDG_CACHE_HOME/<repo>` (never `<owner>`) | Root / `PKEXEC_UID`, relative/symlink XDG paths |
| `native`, `copr`, `obs`, `cargo-binstall` | `false` | N/A | None | Always rejected (`unsupported_operation`) |

### 2.3 Validation, Preflight & GUI State Rules

Implemented in [`crates/rpmx-core/src/source/mod.rs`](../crates/rpmx-core/src/source/mod.rs), [`crates/rpmx-core/src/scheduler.rs`](../crates/rpmx-core/src/scheduler.rs), and [`crates/rpmx-gui/src/model.rs`](../crates/rpmx-gui/src/model.rs):

1. **Privilege check (`ensure_unprivileged_for_data_cleanup`)**: Rejects `is_effective_root()` or non-empty `PKEXEC_UID` before planning or deleting any user data.
2. **XDG resolution (`resolve_user_xdg_dirs`)**: Resolves only `$XDG_DATA_HOME` (or `$HOME/.local/share`) and `$XDG_CACHE_HOME` (or `$HOME/.cache`); skips relative paths and never falls back to `/tmp`.
3. **Candidate derivation (`xdg_candidates_for_name`, `strip_version_and_arch_suffix`)**: Strips trailing platform/version tokens (`My-Notes-1.0` -> `My-Notes`, never splitting on `-` to `My`), uses only `<repo>` for `github-releases` (`acme/mygh` -> `mygh`), and filters against `PROTECTED_XDG_DIRS` and `GENERIC_NAMES`.
4. **Symlink & escape preflight (`preflight_user_xdg_dirs` / `collect_verified_xdg_targets`)**: Verifies `symlink_metadata` and canonical parent equality (`canon_target.parent() == Some(canon_base)`) **before** deleting the application binary or SQLite manifest, aborting atomically if any XDG target is a symlink or escapes its XDG base.
5. **Scheduler & GUI `ConfirmationDraft` / `PlanDelta`**: `ConfirmationDraft::delete_data` defaults to `false`, disables and clears to `false` when scope switches to `System`, resets to `false` on `PlanDelta` re-confirmation, and `apply_overrides(..., false)` strips any stale `--delete-data` token from queued invocations.

### 2.4 Automated Test Coverage

- `crates/rpmx-core/tests/appimage_and_tarball.rs`: `appimage_delete_data_is_opt_in_scoped_and_protects_xdg_and_symlinks`, `appimage_delete_data_protects_generic_and_reserved_xdg_names`, `appimage_delete_data_rejects_symlinks_and_avoids_tmp_fallback`, `tarball_delete_data_user_only_scoped_and_symlink_safe`, `appimage_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `tarball_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`.
- `crates/rpmx-core/tests/stretch_providers.rs`: `cargo_binstall_reports_no_delete_data_and_rejects_delete_data_remove`, `github_releases_delete_data_uses_repo_only_and_never_touches_owner_or_generic_dirs`, `github_releases_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `github_releases_appimage_asset_verifies_sha256_lists_removes_and_rolls_back`, `appimage_provider_refuses_to_overwrite_or_rollback_over_github_releases_appimage`, `github_releases_appimage_upgrade_and_rollback_cleans_stale_binaries_and_desktops`, `github_releases_tarball_upgrade_and_rollback_cleans_stale_files`, `github_releases_rollback_invalid_tx_id_reports_github_releases_source`.
- `crates/rpmx/tests/cli_adapters.rs`: `cli_flatpak_remove_default_vs_delete_data`, `cli_flatpak_system_remove_rejects_delete_data`, `cli_appimage_delete_data_default_vs_opt_in`, `cli_appimage_delete_data_refuses_under_root_pkexec`, `cli_tarball_and_native_delete_data_behavior_and_refusals`, `cli_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `cli_history_does_not_duplicate_github_releases_enabled_or_disabled`, `cli_history_does_not_duplicate_cargo_binstall_when_enabled`, `elevated_worker_rejects_untrusted_commands_flags_and_user_scope`.
- `crates/rpmx-core/src/scheduler.rs` & `crates/rpmx-gui/tests/gui_model.rs`: `ConfirmationDraft`, `PlanDelta`, and `apply_overrides` unit/model tests.

---

## 3. Maintenance & CI Fixes Implemented

1. **`github-releases` `.AppImage` asset lifecycle ([`github_releases.rs`](../crates/rpmx-core/src/source/github_releases.rs), [`appimage.rs`](../crates/rpmx-core/src/source/appimage.rs), [`tarball.rs`](../crates/rpmx-core/src/source/tarball.rs)):**
   - *Defect fixed:* Installing a GitHub Release whose selected asset was `.AppImage` previously bypassed `--sha256` verification and delegated straight to `AppImageProvider::apply(Install)` without recording a `github-releases` manifest row, causing `list --from github-releases`, `info`, `remove` (including `--delete-data`), and `rollback` to fail with `NotFound` (`15`).
   - *Fix:* `GithubReleasesProvider::install_appimage_release` now validates & enforces optional `--sha256`, verifies the AppImage payload, installs into `appimages_dir` + `applications_dir` (`X-Rpmx-Source=github-releases`), saves overwrite backups, and records a `github-releases` manifest in SQLite (`AppImageProvider` excludes `github-releases`-owned AppImages from `list`, `find_installed`, `plan(Install)`, `apply_install`, and `resolve_rollback`, and `TarballProvider::apply_rollback` pre-checks destination ancestors and unowned collisions before removing current files). On `v1 -> v2` upgrade and `Rollback` (across both `.AppImage` and tarball releases, including cross-format upgrades and same-filename `X-Rpmx-Origin` refreshes), stale `prev_files` and stale `.desktop` entries are cleaned post-commit (`tarball.rs` also prunes stale `prev_files` on tarball upgrade and uses `self.source_id` in `parse_rollback_id` and rollback/remove messages).
2. **`rpmx history` SQLite deduplication ([`crates/rpmx/src/main.rs`](../crates/rpmx/src/main.rs)):**
   - *Defect fixed:* `collect_merged_history` previously excluded only `"appimage"` and `"tarball"` from `backend_providers`, causing enabled `github-releases` and `cargo-binstall` providers to emit duplicate `history` table rows (`id=<n>` alongside `id=<source>-<n>`) and omitting `github-releases` `tx_journal` rows when `github-releases` was disabled.
   - *Fix:* `collect_merged_history_with_store` excludes all four SQLite-backed providers (`"appimage"`, `"tarball"`, `"cargo-binstall"`, `"github-releases"`) from `backend_providers`, queries `store.history_from_journal` for `["appimage", "tarball", "github-releases"]`, reads `store.read_merged_history()`, and passes `ordered.len().max(2)` to `merge_provider_results` so `copr`/`obs`-only configs do not fail on `UnsupportedOp`.
3. **Dependency & CI parity ([`Cargo.lock`](../Cargo.lock), [`.github/workflows/ci.yml`](../.github/workflows/ci.yml), [`.github/workflows/gui-ci.yml`](../.github/workflows/gui-ci.yml)):**
   - Updated yanked `pin-project-lite 0.2.18` -> `0.2.19` so `cargo-deny --offline --all-features check` passes with zero advisory warnings.
   - Aligned `.github/workflows/ci.yml` `msrv` (`1.93.0`) job with `AGENTS.md` by adding `cargo clippy -p rpmx-gui --no-default-features -- -D warnings` and `cargo test -p rpmx-core --no-default-features`.
4. **Cross-distro GTK4 CI (`scripts/distro-container-integration.sh`, `rpmx-gui` compact/libadwaita 1.7 layout):**
   - Verified `18ba018` fixes (`themes.rs` `@media` removal for GTK < 4.22 and `gtk_widgets.rs` `ViewportCollapsed(false)` for narrow `xvfb-run` screens) in Podman and fixed remaining cross-distro Xvfb/`libadwaita 1.7` edge cases uncovered during testing:
     - `crates/rpmx-gui/src/ui/{pages,mod,dialogs}.rs`: wrapped `styled_button` labels & hero title/subtitle (`WordChar`), moved hero status badges below the emblem row in `Compact` mode, shortened `"Sort: Name"` in `list_filter_bar`, split Preferences `Export Config…` / `Import Config…` into separate rows, stacked `ai_box`/`accent_box`/`timer_btns` vertically inside `AdwActionRow::add_suffix`, removed `.halign(End/Center)` and `.align(1.0)` on `adw::WrapBox` containers (`libadwaita 1.7` wrapping clip fix), and enabled keycap wrapping in `shortcut_row`.
     - `crates/rpmx-gui/tests/gtk_widgets.rs`: compensated for WM-less Xvfb 10px CSD frame insets on `360px` windows, launched fresh compact windows before `present()` in `F5`/`F16`, and emitted `ViewportCollapsed(false)` before `Sources`/`Activity` pill assertions.
     - `scripts/distro-container-integration.sh` & `.github/workflows/{ci,gui-ci}.yml`: passed `RPMX_ASSUME_ROOT=0` for container `cargo test` and `-s '-screen 0 1440x900x24'` to `xvfb-run -a` so openSUSE Leap 16.0's `640x480` Xvfb default does not clamp desktop `1280x800` GTK4 windows.
   - Observed full end-to-end Podman passes (`exit 0`): `DISTRO_INTEGRATION_OK:opensuse-leap`, `DISTRO_INTEGRATION_OK:fedora`, and `DISTRO_INTEGRATION_OK:opensuse-tumbleweed`.
