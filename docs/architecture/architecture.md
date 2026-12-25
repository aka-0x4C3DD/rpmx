# YAPA (`rpmx`) Architecture

## 1. Crate Boundaries

1. **`rpmx-core`** (`crates/rpmx-core`): headless Rust library holding OS detection (`distro`), frozen `v1` NDJSON schema (`events`), layered config (`config`), embedded SQLite manifest/history persistence (`state`), redacted rotated logging & issue URL builder (`diagnostics`), resource-aware headless `ExecutionScheduler` (`scheduler`), native package-manager wrappers (`adapter`), and multi-source providers (`source`).
2. **`rpmx`** (`crates/rpmx`): single CLI binary (`io.github.aka_0x4C3DD.rpmx`). Handles signal trapping (`ctrlc`), CLI parsing (`clap`), provider routing by `config.priority`/`enabled`, strict `ask` scope enforcement on `--yes`, two-phase confirmation (`ConfirmRequired` exit `10` -> `--yes`), safe commit-stage signal deferral, and single `pkexec` elevation.
3. **`rpmx-gui`** (`crates/rpmx-gui`): Relm4 `0.11` + GTK4/libadwaita (`gnome_48`) desktop frontend branded publicly as **YAPA** (*Yet Another Package management Application*), enabled via `--features gtk`. **Never links backend adapters directly** — it drives `rpmx --output json` (or `flatpak-spawn --host rpmx --output json` inside Flatpak) through `ExecutionScheduler` and renders `v1` NDJSON events.

## 2. Two-Phase Execution & Privilege Model

```text
User / GUI ──▶ rpmx (unprivileged)
                 ├─ plan() / dry-run ──▶ exit 10 (confirm-required)
                 └─ --yes ──▶ apply()
                               ├─ user scope (flatpak --user, homebrew, appimage, tarball --user, cargo-binstall, github-releases)
                               │    └─ runs directly without pkexec
                               ├─ system backend (dnf, zypper, rpm-ostree, transactional-update, flatpak --system)
                               │    └─ pkexec /usr/bin/<allowlisted-backend> ...
                               └─ tarball --system
                                    └─ pkexec /usr/bin/rpmx --elevated-worker --system --yes install|remove|rollback --from tarball ...
```

### Generic vs App-Specific Polkit Actions

When running privileged operations via `pkexec`, Linux systems match either Polkit's generic fallback action or an installed application policy:

| Property | Generic `org.freedesktop.policykit.exec` | App-Specific [`io.github.aka_0x4C3DD.rpmx.pkexec`](../../packaging/policies/io.github.aka_0x4C3DD.rpmx.policy) |
| --- | --- | --- |
| Prompt title & UX | Generic `"Authentication is required to run /usr/bin/... as super user"` | Clear app identity (`YAPA`: `"Run privileged YAPA package operations"`) |
| Default authorization | `auth_admin` (often prompts repeatedly per binary invocation) | `allow_any=no`, `allow_inactive=no`, `allow_active=auth_admin_keep` |
| Binary restriction | Any binary allowed by local policy unless constrained | Strictly `/usr/bin/rpmx` via `org.freedesktop.policykit.exec.path` |
| Argument boundary | Arbitrary CLI arguments forwarded to root | Restricted to `org.freedesktop.policykit.exec.argv1 = "--elevated-worker"` |
| Abuse resistance | Broad surface if applied to multi-purpose CLIs | Minimal attack surface: [`validate_elevated_worker`](../../crates/rpmx/src/main.rs) rejects every flag/subcommand except `--system --yes install\|remove\|rollback --from tarball` and skips user `config.toml` |

**Boundary design:**

- System package managers (`dnf`, `dnf5`, `zypper`, `rpm-ostree`, `transactional-update`, `flatpak --system`) elevate directly via `ELEVATED_BACKENDS` resolved inside `/usr/bin`, `/usr/sbin`, `/bin`, `/sbin` (never `$PATH`).
- System-wide tarballs (`/usr/local`) elevate `rpmx` itself once via `io.github.aka_0x4C3DD.rpmx.pkexec` (`--elevated-worker`) so extraction, FHS validation, copy to `/usr/local`, and `/var/lib/rpmx/state.db` recording happen atomically inside one Polkit session.
- Dismissal or missing `pkexec` (`126`/`127`) maps to `ExitCode::ElevationFailed` (`12`); missing backends map to `ExitCode::NotFound` (`15`); `SIGINT`/`SIGTERM` kills active child processes and maps to `ExitCode::Cancelled` (`14`).
- Full privilege-boundary, `--elevated-worker`, and opt-in `--delete-data` specifications are documented in [`docs/specs/uninstall-and-elevation-spec.md`](../specs/uninstall-and-elevation-spec.md).

## 3. Split State, Config, and Logs (Zero Root `$HOME` Pollution)

- **State SQLite (`rusqlite`, `bundled`, `DELETE` journal mode):**
  - System scope: `/var/lib/rpmx/state.db` (root-owned, readable by unprivileged queries via `SQLITE_OPEN_READ_ONLY` without needing `-shm`/`-wal` write permissions).
  - User scope: `$XDG_DATA_HOME/rpmx/state.db` (or `~/.local/share/rpmx/state.db`). When running as root via `pkexec`, `PKEXEC_UID` is resolved via `/etc/passwd` only for non-root validation, and `StateScope::User` writes are **blocked** unless `RPMX_USER_STATE_DB` is explicitly overridden.
  - `rpmx history` merges read-only across user + system DBs alongside native backend history (`dnf history`, `snapper`, `rpm-ostree`).
- **Layered TOML Config:** `/etc/rpmx/config.toml` overlaid by `$XDG_CONFIG_HOME/rpmx/config.toml` (`RpmxConfig::parse_layered` and atomic `RpmxConfig::save()`).
- **Redacted Rotated Logs:** `$XDG_STATE_HOME/rpmx/logs/rpmx.log` (or `/var/log/rpmx` when effective root — never `$HOME`), protected by in-process `Mutex` + atomic `rpmx.log.lock`, capped to `logs.retention` files, and scrubbed via `redact_text` (`$USER`, `$HOME`, URL userinfo, headers, API tokens).

## 4. Mirror & Repository Governance

Mirrors remain **100% system-controlled** (`dnf`/`librepo` fastestmirror and `zypper`/`libzypp` Metalink/MirrorCache). `rpmx` exposes Fedora `downloads.parallel` -> `--setopt=max_parallel_downloads=<N>` and read-only openSUSE `zypp.conf` (`download.max_concurrent_connections`) inspection without modifying system mirror selection.
