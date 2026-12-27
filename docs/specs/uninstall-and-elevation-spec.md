# Uninstall Data Cleanup (`--delete-data`) & Privilege Elevation (`pkexec`) Specification

This document specifies the privilege elevation boundary (`pkexec` / `--elevated-worker`), the opt-in user data cleanup contract (`--delete-data`, Option A), uninstall lifecycle protections (critical-RPM guards, solver cascade previews, XDG Trash, external AppImage adoption, batch removal, `cleanup`, `.crates2.json` fallback), and immutable-host alignments (`rpm-ostree` & `transactional-update`).

---

## 1. Privilege Elevation & `--elevated-worker` Contract

### 1.1 Two-Phase Elevation Routing

All mutating operations enforce two-phase planning (`ExitCode::ConfirmRequired` = `10` without `--yes`) followed by scoped execution:

```text
Unprivileged CLI / GUI
  ├─ User-scoped sources (flatpak --user, homebrew, appimage, tarball --user, cargo-binstall, github-releases)
  │    └─ Direct execution without pkexec
  ├─ System package managers (dnf, dnf5, zypper, rpm-ostree, transactional-update, flatpak --system)
  │    └─ /usr/bin/pkexec /usr/bin/<ELEVATED_BACKEND> ... (resolved strictly in FIXED_SYSTEM_DIRS)
  └─ System-scoped tarball (`tarball --system`)
       └─ /usr/bin/pkexec /usr/bin/rpmx --elevated-worker --output <fmt> --system --yes ...
```

- **`ELEVATED_BACKENDS`** ([`crates/rpmx-core/src/adapter/mod.rs`](../../crates/rpmx-core/src/adapter/mod.rs)): `dnf`, `dnf5`, `zypper`, `snapper`, `rpm-ostree`, `transactional-update`, `flatpak`.
- **`FIXED_SYSTEM_DIRS`**: `/usr/bin`, `/usr/sbin`, `/bin`, `/sbin` (never `$PATH` for elevated binaries, and also used as a fallback in `resolve_program` when a bare binary name is invoked under a stripped `PATH`).
- **Denial, text worker exit codes & `dnf5` missing-package mapping**:
  - `pkexec` exit `126` (dismissed) or `127` (not authorized / agent unavailable) and `ErrorKind::NotFound` on `/usr/bin/pkexec` map to `BackendError::ElevationFailed` -> `ExitCode::ElevationFailed` (`12`) + `Event::Error { code: "elevation_failed" }`.
  - `elevate_self_single_pkexec` ([`crates/rpmx/src/main.rs`](../../crates/rpmx/src/main.rs)) inspects stderr as well as stdout in `--output text` mode so elevated worker errors preserve exact exit codes (e.g., `15` `NotFound` instead of `13` `BackendError`) without duplicating `error:` prefixes.
  - `DnfAdapter::{plan,apply}` ([`crates/rpmx-core/src/adapter/fedora/dnf.rs`](../../crates/rpmx-core/src/adapter/fedora/dnf.rs)) and `looks_like_not_found` map Fedora `dnf5 remove`'s exit-`0` `"No packages to remove for argument: ..."` output to `BackendError::NotFound` (`ExitCode::NotFound` = `15`).
  - `RpmOstreeAdapter::{plan,apply}`, `TransactionalUpdateAdapter::apply`, and `ZypperAdapter::{plan,apply}` ([`rpm_ostree.rs`](../../crates/rpmx-core/src/adapter/fedora/rpm_ostree.rs), [`transactional_update.rs`](../../crates/rpmx-core/src/adapter/opensuse/transactional_update.rs), [`zypper.rs`](../../crates/rpmx-core/src/adapter/opensuse/zypper.rs)) likewise map missing-package `remove` failures (`rpm-ostree` `"not currently requested"`, `zypper` exit `104`, `tukit` `"error code 104"`, and no-op `transactional-update` snapshot discards) to `BackendError::NotFound` (`ExitCode::NotFound` = `15`).

### 1.2 Polkit Policy & `--elevated-worker` Boundary

[`packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`](../../packaging/policies/io.github.aka_0x4C3DD.rpmx.policy) registers action `io.github.aka_0x4C3DD.rpmx.pkexec`:

| Policy Attribute / Rule | Value / Invariant | Enforcement Point |
| --- | --- | --- |
| Action ID | `io.github.aka_0x4C3DD.rpmx.pkexec` | `packaging/policies/io.github.aka_0x4C3DD.rpmx.policy` |
| `<defaults>` | `allow_any=no`, `allow_inactive=no`, `allow_active=auth_admin_keep` | Polkit daemon |
| `org.freedesktop.policykit.exec.path` | `/usr/bin/rpmx` | Polkit + `elevate_self_single_pkexec` |
| `org.freedesktop.policykit.exec.argv1` | `--elevated-worker` | Polkit + `build_elevated_worker_args` |
| Allowed worker operations | `install --from tarball [--sha256 <64-hex>] <target>`, `remove --from tarball <pkg>`, `rollback --from tarball [<tx_id>]` (single-target only; `adopt`, `cleanup`, `ostree-override`, and batch multi-package `remove` are rejected) | `validate_elevated_worker` ([`crates/rpmx/src/main.rs`](../../crates/rpmx/src/main.rs)) |
| Required flags | `--system --yes` | `validate_elevated_worker` (else exit `2` `invalid_elevated_worker`) |
| Forbidden flags | `--user`, `--dry-run`, `--delete-data` / `--purge-data`, non-tarball `--from`, flag-like targets | `validate_elevated_worker` (exit `2`) |
| Worker identity | Kernel effective UID 0 for system operations. Only non-root fixtures with both `RPMX_ASSUME_ROOT=1` and `MOCK_BACKEND` may simulate the worker. | `run_elevated_worker` (exit `12` without authorization) |
| Worker paths and tools | Uses `/usr/local` and `/var/lib/rpmx/state.db`. Only `tar`, `sha256sum`, `curl` and `aria2c` from the fixed system directories run with a fresh environment. | `run_elevated_worker`, `SystemRunner` |
| Worker config & logging | Ignores user `config.toml`; logs strictly to `/var/log/rpmx/rpmx.log` | `run_elevated_worker`, `DiagnosticLogger::from_env` |
| Event stream contract | Parent emits `Event::Start`; worker skips `start` and streams raw `v1` NDJSON lines | `main()` + `raw_v1_sink` |

### 1.3 Split State, `umask`-Safe System Permissions & Caller Redaction

- **System SQLite DB (`/var/lib/rpmx/state.db`) & `umask 0077` resilience**: Root-owned, opened in `PRAGMA journal_mode = DELETE` ([`crates/rpmx-core/src/platform/state.rs`](../../crates/rpmx-core/src/platform/state.rs)). `create_dir_all_for_scope` normalizes newly created `StateScope::System` directories (including `/var/lib/rpmx`, backup directories, and `/usr/local/*` parents) to `0o755`, and newly created system `state.db` files and non-executable system tarball files to `0o644` even when root runs under `umask 0077`. Because `DELETE` mode does not require `-shm` / `-wal` sidecars, unprivileged `rpmx list`, `rpmx info`, `rpmx history`, and Phase-1 `rollback` plans succeed via `SQLITE_OPEN_READ_ONLY` even when `/var/lib/rpmx` is `0o555` and `state.db` is `0o444`.
- **`PKEXEC_UID` write guard** prevents root from writing user state and configuration via `StateStore::with_write_tx` and `RpmxConfig::save()`, including when `RPMX_USER_STATE_DB` or `RPMX_CONFIG` is set.
- **Caller identity redaction under `pkexec` / `sudo`**: `resolve_pkexec_user_identity` / `lookup_passwd_identity` ([`crates/rpmx-core/src/platform/state.rs`](../../crates/rpmx-core/src/platform/state.rs)) and `RedactionContext::from_inputs` ([`crates/rpmx-core/src/platform/diagnostics.rs`](../../crates/rpmx-core/src/platform/diagnostics.rs)) resolve the invoking unprivileged `(username, home_dir)` from `PKEXEC_UID` / `SUDO_USER` so caller usernames and non-standard home paths are scrubbed in `/var/log/rpmx/rpmx.log` and diagnostic exports even when `USER=root` and `HOME=/root`.

### 1.4 Isolated `pkexec` + `polkitd` Root-Mutation Verification ([`scripts/verification/verify-pkexec-container.sh`](../../scripts/verification/verify-pkexec-container.sh))

Reproducibly automated via [`scripts/verification/verify-pkexec-container.sh`](../../scripts/verification/verify-pkexec-container.sh), which launches an ephemeral rootless Fedora Podman container (`podman run --rm --init --security-opt label=disable` with default rootless capabilities and no `--privileged`, `dbus-daemon --system`, `/usr/lib/polkit-1/polkitd`, `/usr/bin/rpmx`, `/usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy`, and unprivileged `testuser` UID `1000`) with zero mutation to live host `/`:

| # | Check | Observed Result |
| --- | --- | --- |
| 1 | `pkaction --verbose` & Phase-1 `confirm-required` (`tarball --system`) | `exec.path=/usr/bin/rpmx`, `exec.argv1=--elevated-worker`; unprivileged plan exits `10` with zero `pkexec` spawn |
| 2 | Unauthorized native `pkexec /usr/bin/dnf5` (only `io.github.aka_0x4C3DD.rpmx.pkexec` allowed) | Exit `12` (`"code":"elevation_failed"`) with zero system mutation |
| 3 | Authorized `pkexec` `rpmx --yes --system install --from tarball ...` | Exit `0` (single `start` event); writes `0755 root:root /usr/local/bin/demotool`, `0755 /var/lib/rpmx`, `0644 /var/lib/rpmx/state.db` (`PRAGMA journal_mode = delete`) |
| 4 | Unprivileged `rpmx --system list --installed` & `rpmx history` under `chmod 0555 /var/lib/rpmx` | Both exit `0` with zero `-wal`/`-shm` creation; `find /home/testuser -uid 0` empty |
| 5 | Authorized `pkexec` tarball `remove` -> Phase-1 `rollback` plan (`exit 10`) -> `rollback` apply -> final `remove` | All exit `0` (`10` on plan); SHA256-verified backup restores `/usr/local/bin/demotool` |
| 6 | `--elevated-worker --from native` boundary, real native `dnf5` RPM install/remove, missing-package `exit 15` (`json` & `text`), and `/var/log/rpmx/rpmx.log` redaction | `--from native` on worker exits `2` (`invalid_elevated_worker`); local `rpmx-dummy` RPM installs & removes via `pkexec /usr/bin/dnf5`; missing native/tarball removes exit `15` in both `json` and `text`; `! grep -q testuser /var/log/rpmx/rpmx.log` (`PKEXEC_CONTAINER_VERIFICATION_PASSED`) |

---

## 2. Opt-In Uninstall Data Cleanup (`--delete-data` / `--purge-data`, Option A)

### 2.1 Design Decision & Rationale

`rpmx` retains **Option A**: `--delete-data` (and its visible CLI alias `--purge-data`) strictly removes **validated user-scoped XDG data and cache directories** (`$XDG_DATA_HOME/<app>` and `$XDG_CACHE_HOME/<app>`, AppImage portable sidecars `<id>.AppImage.home` / `<id>.AppImage.config`, plus Flatpak `--user` sandboxed `~/.var/app/<app_id>`). It intentionally **preserves**:

- Non-XDG dotfolders directly under `$HOME` (`$HOME/.<name>`, e.g., `$HOME/.DemoApp`, `$HOME/.my-cli`, `$HOME/.mygh`, `$HOME/.ssh`, `$HOME/.gnupg`, `$HOME/.cargo`) and any dot-prefixed candidate (`name.starts_with('.')`)
- `$XDG_CONFIG_HOME` (`~/.config/<app>`)
- `$XDG_STATE_HOME` (`~/.local/state/<app>`)
- Reserved/system XDG directories (`PROTECTED_XDG_DIRS`, 34 entries including `rpmx`, `applications`, `icons`, `flatpak`, `mozilla`, `chromium`, `google-chrome`, `ssh`, `gnupg`, `cargo`, `rustup`, `git`, `systemd`)
- Generic single-word and XDG user-dir names (`GENERIC_NAMES`, 45 entries including `app`, `bin`, `cli`, `config`, `data`, `cache`, `home`, `local`, `user`, `documents`, `downloads`, `music`, `pictures`, `projects`, `public`, `templates`, `videos`)
- Shared XDG stems across co-installed versioned AppImages (`appimage_xdg_candidates`, e.g., keeping `$XDG_DATA_HOME/Blender` when removing `Blender-4.1` while `Blender-4.2.AppImage` remains installed)
- Any symlinked XDG base, XDG target, or AppImage portable sidecar path

**Why Option A is chosen over `$HOME/.<dotfolder>` expansion (Option B):**

1. **No package-level ownership manifest for user data:** Tarballs, AppImages, and GitHub Releases carry no declarative user-data manifest. Deleting top-level `$HOME/.<name>` directories on heuristic string matching risks destroying irreplaceable personal dotfiles (e.g., `.ssh`, `.git`, `.vim`, `.gnupg`, `.mozilla`) because no static blocklist in `$HOME` is complete.
2. **Configuration and state preservation** protects host configuration, state and custom dotfolders. AppImage portable configuration and files inside a Flatpak sandbox are part of the opt-in cleanup. The confirmation dialog describes the affected data and warns that rollback cannot restore it.
3. **Symlink & root-elevation safety:** Narrowing the cleanup boundary to `$XDG_DATA_HOME`, `$XDG_CACHE_HOME`, and `<id>.AppImage.{home,config}` allows strict base-root validation, parent-canonicalization, and non-symlink preflight checks before any binary or manifest is mutated.

### 2.2 Provider Support Matrix

| Provider | `supports_delete_data()` | Scope Allowed | Target Paths Cleaned | Refusal Conditions (`UnsupportedOp` / exit `1`) |
| --- | --- | --- | --- | --- |
| `flatpak` | `scope == User` | `--user` only | `~/.var/app/<app_id>` (via `flatpak --user uninstall -y --delete-data`, never `--unused`) | `--system`, root / `PKEXEC_UID` |
| `appimage` | `true` | User only | `$XDG_DATA_HOME/<cand>`, `$XDG_CACHE_HOME/<cand>`, `<appimages_dir>/<id>.AppImage.{home,config}` (preserving shared stems of other installed AppImages; ordinary removal without `--delete-data` moves the binary and verified `.desktop` launchers to Freedesktop Trash via `xdg_trash.rs` while leaving user data/config untouched) | `--system`, root / `PKEXEC_UID`, unsafe/relative/symlink XDG roots or symlinked sidecars |
| `tarball` | `scope == User` | `--user` only | `$XDG_DATA_HOME/<cand>`, `$XDG_CACHE_HOME/<cand>` (from manifest name + `bin/*` names) | `--system`, root / `PKEXEC_UID`, `--elevated-worker` (exit `2`), unsafe/symlink XDG roots |
| `github-releases` | `true` | User only | `$XDG_DATA_HOME/<repo>`, `$XDG_CACHE_HOME/<repo>` (never `<owner>`) | `--system`, root / `PKEXEC_UID`, unsafe/relative/symlink XDG roots |
| `native`, `copr`, `obs`, `homebrew`, `cargo-binstall` | `false` | N/A | None | Always rejected (`unsupported_operation`) |

### 2.3 Validation, Preflight & GUI State Rules

Ordinary removal preserves user data. Explicit `--user` and `--system` selections restrict provider discovery before the CLI chooses a removal target. Use `--from` to disambiguate installations within a scope.

Tarball and GitHub Releases removals check the existing files against the recorded manifest before making changes. If a file was modified, move it aside before retrying. With backups enabled, rpmX checks the backup copies against local SHA-256 digests before deleting the originals and checks them again on rollback. For AppImages this includes the launcher when present. Older AppImage backups without digests cannot be restored automatically. Reinstall those applications from a trusted source.

Backup creation, restoration and pruning derive the directory from the database location, scope, provider and transaction ID. rpmX rejects mismatched journal paths and symlinks in the backup directory tree.

These checks detect changes relative to local records. They cannot authenticate a publisher or make all filesystem and database operations atomic. After an interruption, verify which files remain before retrying. Rollback covers package files only.

Implemented in [`crates/rpmx-core/src/source/mod.rs`](../../crates/rpmx-core/src/source/mod.rs), [`crates/rpmx-core/src/source/artifacts/appimage.rs`](../../crates/rpmx-core/src/source/artifacts/appimage.rs), [`crates/rpmx-core/src/runtime/scheduler.rs`](../../crates/rpmx-core/src/runtime/scheduler.rs), and [`crates/rpmx-gui/src/state/model.rs`](../../crates/rpmx-gui/src/state/model.rs):

1. **Privilege check (`ensure_unprivileged_for_data_cleanup`)**: Rejects `is_effective_root()` or non-empty `PKEXEC_UID` before planning or deleting any user data.
2. **XDG resolution & base-root guard (`resolve_user_xdg_dirs`, `is_clean_absolute_dir_var`, `validate_xdg_base_root`)**: Resolves only clean absolute `$XDG_DATA_HOME` (or `$HOME/.local/share`) and `$XDG_CACHE_HOME` (or `$HOME/.cache`) without `..` traversal or `/` fallback, never falls back to `/tmp`, and explicitly rejects `/`, `$HOME`, `/home`, `/root`, `/tmp`, `/var`, `/var/tmp`, `/usr`, `/usr/local`, `/etc`, `/opt`, `/run`, `/srv`, and `std::env::temp_dir()` both before and after canonicalization.
3. **Candidate derivation (`xdg_candidates_for_name`, `appimage_xdg_candidates`, `strip_version_and_arch_suffix`)**: Strips trailing platform/version tokens (`My-Notes-1.0` -> `My-Notes`, never splitting on `-` to `My`), uses only `<repo>` for `github-releases` (`acme/mygh` -> `mygh`), preserves shared stems when another versioned `.AppImage` is still installed, and filters against dot-prefixes, `PROTECTED_XDG_DIRS`, and `GENERIC_NAMES`.
4. **Symlink & escape preflight (`preflight_user_xdg_dirs`, `collect_verified_portable_sidecars`, `.desktop` `symlink_metadata`)**: Verifies `symlink_metadata` and canonical parent equality (`canon_target.parent() == Some(canon_base)`) on XDG targets and `<id>.AppImage.{home,config}` sidecars **before** deleting the application binary or SQLite manifest, and checks `symlink_metadata` before writing `.desktop` launchers in both `AppImageProvider::apply_install` and `GithubReleasesProvider::write_appimage_desktop`.
5. **Scheduler & GUI `ConfirmationDraft` / `PlanDelta`**: `ConfirmationDraft::delete_data` defaults to `false`, disables and clears to `false` when scope switches to `System`, resets to `false` on `PlanDelta` re-confirmation, and `apply_overrides(..., false)` strips any stale `--delete-data` or `--purge-data` token from queued invocations.

### 2.4 Automated Test Coverage

- `crates/rpmx-core/tests/sources/appimage_and_tarball.rs`: `appimage_delete_data_is_opt_in_scoped_and_protects_xdg_and_symlinks`, `appimage_delete_data_protects_generic_and_reserved_xdg_names`, `appimage_delete_data_rejects_symlinks_and_avoids_tmp_fallback`, `tarball_delete_data_user_only_scoped_and_symlink_safe`, `appimage_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `tarball_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `appimage_install_refuses_symlinked_desktop_entry`, `appimage_delete_data_cleans_portable_sidecars_preserves_dotfolders_and_shared_stems`, `appimage_delete_data_preserves_shared_multi_version_xdg_stem`, `delete_data_rejects_unsafe_xdg_base_roots_and_dot_prefixed_names`.
- `crates/rpmx-core/tests/sources/stretch_providers.rs`: `cargo_binstall_reports_no_delete_data_and_rejects_delete_data_remove`, `github_releases_delete_data_uses_repo_only_and_never_touches_owner_or_generic_dirs`, `github_releases_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `github_releases_appimage_asset_verifies_sha256_lists_removes_and_rolls_back`, `appimage_provider_refuses_to_overwrite_or_rollback_over_github_releases_appimage`, `github_releases_appimage_upgrade_and_rollback_cleans_stale_binaries_and_desktops`, `github_releases_tarball_upgrade_and_rollback_cleans_stale_files`, `github_releases_rollback_invalid_tx_id_reports_github_releases_source`.
- `crates/rpmx/tests/workflows/cli_adapters.rs`, `crates/rpmx-core/tests/adapters/adapter_contract.rs` & `crates/rpmx-core/tests/platform/diagnostics.rs`: `cli_flatpak_remove_default_vs_delete_data`, `cli_flatpak_system_remove_rejects_delete_data`, `cli_appimage_delete_data_default_vs_opt_in`, `cli_appimage_delete_data_refuses_under_root_pkexec`, `cli_tarball_and_native_delete_data_behavior_and_refusals`, `cli_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs`, `cli_delete_data_preserves_dotfolders_and_rejects_symlinks`, `cli_delete_data_enforces_system_and_elevated_worker_boundaries`, `tarball_elevated_worker_preserves_text_exit_code_and_system_db_modes_under_umask_077`, `dnf5_remove_exit_zero_with_no_packages_to_remove_maps_to_not_found`, `pkexec_and_sudo_redaction_prefer_invoking_unprivileged_user_and_home`, `cli_history_does_not_duplicate_github_releases_enabled_or_disabled`, `cli_history_does_not_duplicate_cargo_binstall_when_enabled`, `elevated_worker_rejects_untrusted_commands_flags_and_user_scope`.
- `crates/rpmx-core/src/runtime/scheduler.rs` & `crates/rpmx-gui/tests/headless/gui_model.rs`: `ConfirmationDraft`, `PlanDelta`, and `apply_overrides` (`--delete-data` / `--purge-data`) unit/model tests.

---

## 3. Maintenance & CI Fixes Implemented

1. **`github-releases` `.AppImage` asset lifecycle ([`github_releases.rs`](../../crates/rpmx-core/src/source/artifacts/github_releases.rs), [`appimage.rs`](../../crates/rpmx-core/src/source/artifacts/appimage.rs), [`tarball.rs`](../../crates/rpmx-core/src/source/artifacts/tarball.rs)):**
   - *Defect fixed:* Installing a GitHub Release whose selected asset was `.AppImage` previously bypassed `--sha256` verification and delegated straight to `AppImageProvider::apply(Install)` without recording a `github-releases` manifest row, causing `list --from github-releases`, `info`, `remove` (including `--delete-data`), and `rollback` to fail with `NotFound` (`15`).
   - *Fix:* `GithubReleasesProvider::install_appimage_release` now validates & enforces optional `--sha256`, verifies the AppImage payload, installs into `appimages_dir` + `applications_dir` (`X-Rpmx-Source=github-releases`), saves overwrite backups, and records a `github-releases` manifest in SQLite (`AppImageProvider` excludes `github-releases`-owned AppImages from `list`, `find_installed`, `plan(Install)`, `apply_install`, and `resolve_rollback`, and `TarballProvider::apply_rollback` pre-checks destination ancestors and unowned collisions before removing current files). On `v1 -> v2` upgrade and `Rollback` (across both `.AppImage` and tarball releases, including cross-format upgrades and same-filename `X-Rpmx-Origin` refreshes), stale `prev_files` and stale `.desktop` entries are cleaned post-commit (`tarball.rs` also prunes stale `prev_files` on tarball upgrade and uses `self.source_id` in `parse_rollback_id` and rollback/remove messages).
2. **`rpmx history` SQLite deduplication ([`crates/rpmx/src/main.rs`](../../crates/rpmx/src/main.rs)):**
   - *Defect fixed:* `collect_merged_history` previously excluded only `"appimage"` and `"tarball"` from `backend_providers`, causing enabled `github-releases` and `cargo-binstall` providers to emit duplicate `history` table rows (`id=<n>` alongside `id=<source>-<n>`) and omitting `github-releases` `tx_journal` rows when `github-releases` was disabled.
   - *Fix:* `collect_merged_history_with_store` excludes all four SQLite-backed providers (`"appimage"`, `"tarball"`, `"cargo-binstall"`, `"github-releases"`) from `backend_providers`, queries `store.history_from_journal` for `["appimage", "tarball", "github-releases"]`, reads `store.read_merged_history()`, and passes `ordered.len().max(2)` to `merge_provider_results` so `copr`/`obs`-only configs do not fail on `UnsupportedOp`.
3. **Dependency & CI parity ([`Cargo.lock`](../../Cargo.lock), [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml), [`.github/workflows/gui-ci.yml`](../../.github/workflows/gui-ci.yml)):**
   - Updated yanked `pin-project-lite 0.2.18` -> `0.2.19` so `cargo-deny --offline --all-features check` passes with zero advisory warnings.
   - Aligned `.github/workflows/ci.yml` `msrv` (`1.93.0`) job with `AGENTS.md` by adding `cargo clippy -p rpmx-gui --no-default-features -- -D warnings` and `cargo test -p rpmx-core --no-default-features`.
4. **Cross-distro GTK4 CI (`scripts/integration/distro-container-integration.sh`, `rpmx-gui` compact/libadwaita 1.7 layout):**
   - Verified `18ba018` fixes (`themes.rs` `@media` removal for GTK < 4.22 and `gtk_widgets.rs` `ViewportCollapsed(false)` for narrow `xvfb-run` screens) in Podman and fixed remaining cross-distro Xvfb/`libadwaita 1.7` edge cases uncovered during testing:
     - `crates/rpmx-gui/src/ui/{mod.rs,views/pages.rs,views/dialogs.rs}`: wrapped `styled_button` labels & hero title/subtitle (`WordChar`), moved hero status badges below the emblem row in `Compact` mode, shortened `"Sort: Name"` in `list_filter_bar`, split Preferences `Export Config…` / `Import Config…` into separate rows, stacked `ai_box`/`accent_box`/`timer_btns` vertically inside `AdwActionRow::add_suffix`, removed `.halign(End/Center)` and `.align(1.0)` on `adw::WrapBox` containers (`libadwaita 1.7` wrapping clip fix), and enabled keycap wrapping in `shortcut_row`.
     - `crates/rpmx-gui/tests/gtk/gtk_widgets.rs`: compensated for WM-less Xvfb 10px CSD frame insets on `360px` windows, launched fresh compact windows before `present()` in `F5`/`F16`, and emitted `ViewportCollapsed(false)` before `Sources`/`Activity` pill assertions.
     - `scripts/integration/distro-container-integration.sh` & `.github/workflows/{ci,gui-ci}.yml`: passed `RPMX_ASSUME_ROOT=0` for container `cargo test` and `-s '-screen 0 1440x900x24'` to `xvfb-run -a` so openSUSE Leap 16.0's `640x480` Xvfb default does not clamp desktop `1280x800` GTK4 windows.
   - Observed full end-to-end Podman passes (`exit 0`): `DISTRO_INTEGRATION_OK:opensuse-leap`, `DISTRO_INTEGRATION_OK:fedora`, and `DISTRO_INTEGRATION_OK:opensuse-tumbleweed`.

---

## 4. Immutable Hosts (`rpm-ostree` & `transactional-update`) Alignment

Both immutable distro adapters share the privilege elevation, split-state, and opt-in cleanup guarantees above while honoring immutable filesystem and transaction boundaries:

- **Split-state & immutable paths**: `/var/lib/rpmx/state.db` (`DELETE` journal mode, `0o755`/`0o644` normalized under `umask 0077`, `0o555`-readable) persists across OSTree deployments and MicroOS Btrfs snapshots. System tarball installs and rollbacks target `/usr/local`, materializing dangling OS-symlinked root prefixes (`/usr/local -> ../var/usrlocal` on fresh ostree/MicroOS) via `ensure_prefix_dir_ready` while `ensure_safe_destination_ancestors` blocks any symlink component inside `/usr/local/{bin,share,...}`, `FORBIDDEN_BASES` rejects `/var/home` and `/var/usrlocal` as XDG bases, and `diagnostics` scrubs both `/home/<user>` and `/var/home/<user>`.
- **Polkit policy & `/usr/local/bin/rpmx`**: `packaging/policies/io.github.aka_0x4C3DD.rpmx.policy` pins `/usr/bin/rpmx --elevated-worker`. When `rpmx` is installed into `/usr/local/bin/rpmx` on an immutable host, `elevate_self_single_pkexec` falls back to `env::current_exe()`, hitting generic `org.freedesktop.policykit.exec` unless a local policy/wrapper is provided; in headless VMs without a TTY Polkit agent, unprivileged `pkexec` exits `12` (`elevation_failed`).
- **`--delete-data` refusal & staged GUI indicators**: Both `RpmOstreeAdapter` and `TransactionalUpdateAdapter` reject `--delete-data` (`UnsupportedOp` / exit `1`), system-scoped tarballs reject `--delete-data` (exit `1`), and `--elevated-worker` rejects `--delete-data` with exit `2` (`invalid_elevated_worker`). `Review Transaction` (`ConfirmationDraft::header_subtitle` & `PlanDelta` in [`model.rs`](../../crates/rpmx-gui/src/state/model.rs) and [`dialogs.rs`](../../crates/rpmx-gui/src/ui/views/dialogs/mod.rs)) surfaces `• Restart required` and elevation/reboot delta rows alongside `UiBanner::RebootRequired`.
- **`rpm-ostree` lifecycle boundaries & base overrides**: `list(ListFilter::Installed)` emits layered packages (`requested-packages`, `requested-local-packages`, `requested-local-fileoverride-packages`) without `"base"` scope and appends non-layered base RPMs (`rpm -qa`) with `scope: Some("base")` via [`ostree_overrides.rs`](../../crates/rpmx-core/src/adapter/fedora/ostree_overrides.rs). Base packages are excluded from default `User-Installed`/`Apps` filters and `Select` batch removal, and render as read-only `Base Image` rows. `plan(Remove)` / `plan_remove_many` checks unprivileged `status --json` (`requested-*` packages, exact or NEVRA stem), enforces [`protection.rs`](../../crates/rpmx-core/src/adapter/protection.rs) + `check_layered_reverse_deps` (`rpm -q --whatrequires`), and maps missing/base package removals to `NotFound` (`15`) in both Phase 1 and Phase 2. Base image changes require explicit `rpmx ostree-override <remove <pkgs...> | replace <rpm_path> | reset <pkgs...>>` (GUI `Advanced -> Base Overrides`), enforcing critical-RPM protection, installed-base and reverse-dependent validation, local `.rpm` header checks (`rpm -qp`), and active-override checks before elevated `rpm-ostree override ...` (`staged: true`, `reboot_required: true`). Offline `-C` is passed only on `install` and `upgrade` (`--check`/`--preview`/apply, including per-row updates targeting synthetic `ostree-deployment`), never `uninstall`, `override`, or `rollback`. `history()` populates `rollback_id` on the first non-booted, non-staged deployment, `Rollback` validates target deployment IDs against `status --json`, and `CoprProvider` sets `auto_usable: false` when `dnf`/`dnf5` is absent.
- **`transactional-update` lifecycle boundaries & conditional `--continue`**: `TransactionalUpdateAdapter::plan()` rejects `SourceAdd | SourceDisable | SourceRemove` with `UnsupportedOp` matching `apply()` (repo edits run via `zypper` directly or `--from obs`, with `obs_distro_target` mapping Tumbleweed, MicroOS, Aeon, and Kalpa to `openSUSE_Tumbleweed`). `ZypperAdapter::plan()` propagates `--no-refresh` when `offline = true`, and both `ZypperAdapter::{plan,apply}` and `TransactionalUpdateAdapter::apply` map exit `104`, `tukit` `"error code 104"`, and no-op `remove` snapshot discards (`"nothing to do"`) to `BackendError::NotFound` (`exit 15`). `TransactionalUpdateAdapter::history()` emits single snapshot IDs (`<id>`) compatible with `transactional-update rollback <id|last>`, and `plan(Rollback)` validates ID syntax (`last` or non-zero digits; rejecting `0` or `11..12` ranges with `UnsupportedOp`) and checks `snapper --csvout list` when readable (falling back cleanly on MicroOS when unprivileged `snapper` returns permission denied). On `apply()` and `apply_remove_many()`, `has_pending_unbooted_snapshot` ([`transactional_update.rs`](../../crates/rpmx-core/src/adapter/opensuse/transactional_update.rs)) probes `snapper --csvout list --columns number,active,default` and appends `--continue` ONLY when an unbooted pending snapshot exists (`default > active`) and the operation is NOT `MutatingOp::Rollback` (or repo mutation), preventing silent snapshot discard when stacking multiple non-rollback mutations while keeping rollback strictly anchored without `--continue`.

---

## 5. Uninstall Lifecycle Hardening, Solver Previews, Batch Removal, Adoption & Cleanup

### 5.1 Critical System Package Protection & Reverse-Dependency Solver Previews

- **Critical system RPM guard ([`crates/rpmx-core/src/adapter/protection.rs`](../../crates/rpmx-core/src/adapter/protection.rs))**:
  - `normalize_rpm_package_name` strips optional `epoch:`, case-insensitive RPM `.arch` suffixes (`.x86_64`, `.aarch64`, `.noarch`, `.i686`, `.i586`, `.armv7hl`, `.ppc64le`, `.s390x`, `.riscv64`, `.src`), and trailing `-version-release`.
  - `is_protected_system_package` protects `EXACT_PROTECTED_PACKAGES` (`rpmx`, `rpmx-gui`, `yapa`, `glibc`, `rpm`, `zypper`, `rpm-ostree`, `transactional-update`, `polkit`, `sudo`, `bash`, `coreutils`, `gnome-shell`, `mutter`, `plasmashell`, `kwin-wayland`) and `PREFIX_PROTECTED_PACKAGES` (`systemd`, `kernel`, `grub2`, `shim`, `dbus`, `dnf`).
  - `ensure_not_protected_package`, `ensure_all_unprotected`, and `ensure_cascade_unprotected` reject direct targets and reverse-dependency cascades touching protected packages with `BackendError::UnsupportedOp` (`exit 1`) before `pkexec` is ever spawned.
- **DNF / DNF5 solver preview ([`dnf_solver.rs`](../../crates/rpmx-core/src/adapter/fedora/dnf_solver.rs), [`dnf.rs`](../../crates/rpmx-core/src/adapter/fedora/dnf.rs))**:
  - `DnfAdapter::{plan_remove_many, apply_remove_many}` executes `dnf|dnf5 remove --assumeno <pkgs...>`, parses `Removing:`, `Removing dependent packages:`, and `Removing unused dependencies:` (including wrapped multi-line rows) into `DnfRemovePlan`, extracts freed disk space (`Freed space: ...` or `After this operation, ... will be freed`), enforces `ensure_cascade_unprotected`, and surfaces dependent/unused counts and freed space in `format_dnf_remove_summary` and `PlannedChange` rows.
- **Zypper solver preview & unprivileged exit-5 fallback ([`zypper_solver.rs`](../../crates/rpmx-core/src/adapter/opensuse/zypper_solver.rs), [`zypper.rs`](../../crates/rpmx-core/src/adapter/opensuse/zypper.rs))**:
  - `ZypperAdapter::plan_remove_many_outcome` runs `zypper --non-interactive [--no-refresh] --xmlout rm --dry-run <pkgs...>`, parses `<to-remove>` `<solvable type="package">` nodes and `<install-summary space-usage-diff="-...">` (or sums solvable `size`/`install-size` in binary IEC units via `format_bytes_iec`), and runs `ensure_cascade_unprotected`.
  - When unprivileged `zypper rm --dry-run` exits `5` (`"Root privileges are required"`), `rpm_fallback_remove_plan` queries local `rpm -q --qf` and `rpm -q --whatrequires` to surface reverse-dependent RPMs and IEC freed space and still block protected cascades before elevation.

### 5.2 User-Installed Metadata, Default Filtering & Opt-In Batch Removal

- **`rpmx list --installed --include-meta` ([`crates/rpmx/src/list_meta.rs`](../../crates/rpmx/src/list_meta.rs))**:
  - Adds optional `--include-meta` (requires `--installed`, conflicts with `--updates`) emitting one `"installed-meta"` item after `"package"` items (`user_installed_known`, `user_installed_native` from `dnf/dnf5 repoquery --userinstalled` or `zypper --no-refresh packages --installed-only` `i+` rows, `protected_native`, `external_appimages`, and `ostree_overrides`). Bare `rpmx list --installed` emits the pre-existing `"package"` stream unchanged.
- **GUI `Installed` filter chips & opt-in `Select` batch removal ([`installed_state.rs`](../../crates/rpmx-gui/src/state/installed_state.rs), [`installed_page.rs`](../../crates/rpmx-gui/src/ui/views/installed_page.rs), [`installed_batch.rs`](../../crates/rpmx-gui/src/ui/views/installed_batch.rs))**:
  - Defaults to `User-Installed` (`InstalledFilterChip::UserInstalled`), alongside `Apps` and `All Packages`, hiding system libraries and `scope: Some("base")` rows by default.
  - Opt-in `Select` mode (disabled by default) reveals per-row checkboxes and a `Remove Selected (N)` action bar; `External`, `Base Image`, and `Protected` rows render disabled checkboxes with explanatory tooltips/accessible descriptions and are ignored by `GuiModel::set_installed_pkg_selected`.
  - Multi-package removal calls `rpmx remove <pkgs...>` ([`crates/rpmx/src/batch_remove.rs`](../../crates/rpmx/src/batch_remove.rs)), routing native groups through `DistroAdapter::{plan_remove_many, apply_remove_many}` and non-`--delete-data` Flatpak groups through `FlatpakProvider::{plan_remove_many, apply_remove_many}`, while running per-package for other providers (and enforcing the single-target `--elevated-worker` boundary on system tarballs).

### 5.3 Read-Only External AppImage Discovery, `rpmx adopt` & XDG Trash

- **Read-only discovery ([`appimage_external.rs`](../../crates/rpmx-core/src/source/artifacts/appimage_external.rs), [`appimage_desktop.rs`](../../crates/rpmx-core/src/source/artifacts/appimage_desktop.rs))**:
  - `AppImageProvider::discover_external_appimages()` scans `~/AppImages`, `~/Applications` (or `$RPMX_EXTERNAL_APPIMAGE_DIRS`) and non-`rpmx-appimage-*` `.desktop` `Exec=` targets in `$XDG_DATA_HOME/applications` strictly read-only (never moving, modifying, executing, `chmod`-ing, or deleting discovered files), excluding managed `appimages_dir`, `github-releases`-owned AppImages, and already-adopted manifests.
  - Discovered binaries appear with `scope: Some("external")` (`External` in GUI) and `"Manage with YAPA"` instead of `"Remove"`; direct `rpmx remove` on an unadopted external AppImage refuses with `UnsupportedOp`.
- **Explicit adoption ([`adopt.rs`](../../crates/rpmx-core/src/source/artifacts/adopt.rs), [`lifecycle_cmds.rs`](../../crates/rpmx/src/lifecycle_cmds.rs))**:
  - `rpmx adopt <path> [--name <id>] [--github <owner/repo>]` (user-scoped only; `--system` fails with `UnsupportedOp`) validates regular non-symlink targets strictly inside `$HOME` (or configured external AppImage dirs), computes SHA-256 read-only, leaves binaries and `.desktop` launchers in place, and records the manifest in user `state.db` (`"appimage"` for `.AppImage` files, or `"tarball"` / `--github` `"github-releases"` for standalone user binaries; `--github` rejects `.AppImage` targets).
  - Confirmation (`action: "adopt"`) lists every affected binary/launcher path in `PlannedChange` rows alongside GUI `confirm-adopt-notice`.
- **Freedesktop Trash default ([`xdg_trash.rs`](../../crates/rpmx-core/src/source/artifacts/xdg_trash.rs), [`appimage.rs`](../../crates/rpmx-core/src/source/artifacts/appimage.rs))**:
  - Removing a managed or adopted AppImage previews all affected binary and verified `.desktop` launcher paths in `PlannedChange` + confirmation (`confirm-trash-default-notice`), backs up the AppImage when backup policy allows, and moves binary + verified launchers to `$XDG_DATA_HOME/Trash/{files,info}` (`0o700` dirs / `0o600` `.trashinfo`, percent-encoded paths, no symlinked Trash roots).
  - On cross-device `EXDEV` (`ErrorKind::CrossesDevices`) for regular files, `move_to_xdg_trash` stages a copy in `Trash/files`, calls `sync_all`, atomically renames to `trash_file`, and unlinks the source without leaving orphaned `.trashinfo` files on failure. User data, config, and portable sidecars remain preserved by default unless `--delete-data` (`--purge-data`) is requested.

### 5.4 Cargo `.crates2.json` Fallback & `Clean Unused` (`rpmx cleanup`)

- **Cargo fallback removal ([`cargo_crates2.rs`](../../crates/rpmx-core/src/source/toolchains/cargo_crates2.rs), [`cargo_binstall.rs`](../../crates/rpmx-core/src/source/toolchains/cargo_binstall.rs))**:
  - `CargoBinstallProvider::plan(Remove)` enriches `ActionOutcome` with `$CARGO_HOME/bin/<bin>` paths parsed from `.crates2.json`. When `cargo` is missing (`BackendError::NotFound`) during `remove`, `fallback_remove_crate` unlinks only single-component, symlink-safe regular binaries under canonical `$CARGO_HOME/bin` not shared by any other crate in `.crates2.json` and atomically rewrites `.crates2.json` (plus `[v1]` rows in `.crates.toml`).
- **Orphan & unused runtime cleanup (`rpmx cleanup [--from <native|flatpak>]`, [`cleanup_cmd.rs`](../../crates/rpmx/src/cleanup_cmd.rs))**:
  - Previews and executes `dnf/dnf5 autoremove` or `zypper packages --unneeded` + `rm` (with cascade protection via `protection.rs`) and `flatpak [--user|--system] uninstall --noninteractive -y --unused` under two-phase confirmation (`action: "cleanup"`, GUI **Clean Unused**). When run without `--from` on `rpm-ostree`, `native` `UnsupportedOp` is skipped gracefully so Flatpak cleanup proceeds cleanly.
