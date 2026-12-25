# Distro Adapters & Source Providers

All package-manager integrations implement [`DistroAdapter`](../../crates/rpmx-core/src/adapter/mod.rs) or [`SourceProvider`](../../crates/rpmx-core/src/source/mod.rs) cleanly behind pure CLI subprocess wrappers (`CommandRunner`).

## 1. Native Distro Adapters

| Distro / Mode | Adapter | Query Commands | Mutating Commands | Immutable / Reboot |
| --- | --- | --- | --- | --- |
| Fedora Workstation / Server | `DnfAdapter` (`dnf5` / `dnf`) | `search -q`, `provides -q`, `info -q`, `list`, `check-upgrade`, `repolist --all`, `history list` | `install`, `remove`, `upgrade` (`--assumeno` for `plan`, `-y` for `apply`, optional `--setopt=max_parallel_downloads=N`) | `staged: false`, `reboot_required: false` |
| Fedora Atomic (Silverblue / Kinoite / Sericea / CoreOS) | `RpmOstreeAdapter` (`rpm-ostree`) | `status --json` (also used by `info` + Phase-1 `Remove`/`Rollback`), `rpm -q` (base package `info`/`--provides`), `upgrade [-C] --preview` / `--check` (`77` tolerated) | `install [-C]`, `uninstall` (maps `"not currently requested"` -> `NotFound` exit `15`), `upgrade [-C]` (including synthetic `ostree-deployment` update target), `rollback` (validates `history()` `rollback_id`) | `staged: true`, `reboot_required: true` |
| openSUSE Leap / Tumbleweed | `ZypperAdapter` (`zypper --non-interactive`) | `--xmlout se -s`, `--xmlout se --provides --match-exact` (tolerates exit `106` with valid `<solvable-list>`), `info`, `--xmlout lr`, `snapper --csvout list` or `/var/log/zypp/history` fallback | `in`/`rm`/`up`/`dup` (`--dry-run` for `plan`, propagating `--no-refresh` when `offline`, `-y` for `apply`, exit `104` mapped to `NotFound` exit `15`), `ar`/`mr`/`rr`, `snapper undochange <pre>..<post>` | `staged: false`, `reboot_required: false` |
| openSUSE Aeon / Kalpa / MicroOS | `TransactionalUpdateAdapter` | Delegates read-only queries to `ZypperAdapter`; `history()` emits single snapshot IDs (`<id>`) for `transactional-update rollback` | `transactional-update --non-interactive pkg install\|remove\|update -y`, `up\|dup` (omits unsupported `-y` on `dup`/`up`; maps exit `104`, `tukit` `"error code 104"`, and no-op `remove` snapshot discards to `NotFound` exit `15`), `rollback [<id>\|last]` (rejects `Source*` ops and `pre..post` ranges with `UnsupportedOp`; branches from active root without `--continue`) | `staged: true`, `reboot_required: true` |

## 2. Optional Multi-Source Providers

Each provider compiles behind an additive feature flag (`default` enables all eight; `--no-default-features` keeps `native` only):

| Provider ID | Feature Flag | Scope & Elevation | Highlights |
| --- | --- | --- | --- |
| `flatpak` | `provider-flatpak` | `user` (no `pkexec`) / `system` (`pkexec`) | AppStream info fallback, `remote-ls` plan fallback, `remotes`, `history`, Flathub verification strictly gated on `flathub` remote/origin + `flathub` AppStream catalog path. |
| `homebrew` | `provider-homebrew` | User-scoped (`brew --formula`, no `pkexec`, opt-in) | Auto-detects `brew` in `$RPMX_BREW_BIN`, `$PATH`, `/home/linuxbrew/.linuxbrew`, `/var/home/linuxbrew/.linuxbrew` (Fedora Atomic), and `~/.linuxbrew`; queries `formulae.brew.sh` API + local `Cellar`, lists `brew outdated`, plans with `--dry-run`, manages taps (`brew tap`/`untap`), and logs transactions to SQLite. |
| `copr` | `provider-copr` | Fedora only (`auto_usable: false` on `rpm-ostree` when `dnf`/`dnf5` absent); `dnf copr` (`pkexec`) | Normalizes shorthand `owner/project`, `hub/owner/project`, and browser URLs (`/coprs/...`); fetches per-project packages via COPR API v3 on `info`. |
| `obs` | `provider-obs` | openSUSE only; `zypper ar` (`pkexec`) | Accepts `project:sub` shorthand, `.repo`/baseurl URLs, and `build.opensuse.org/project/show/...` web links (mapping Tumbleweed, MicroOS, Aeon, and Kalpa to `openSUSE_Tumbleweed`). |
| `appimage` | `provider-appimage` | User-scoped (no `pkexec`) | Stores executable `.AppImage` files in `$XDG_DATA_HOME/rpmx/appimages`, creates XDG `.desktop` launchers, integrates `AppImageUpdate` when present. |
| `tarball` | `provider-tarball` | `user` (`~/.local`) / `system` (`pkexec --elevated-worker` -> `/usr/local`, including ostree/MicroOS `/usr/local -> ../var/usrlocal` symlinked root prefixes) | Prebuilt binary & FHS (`bin/`, `lib/`, `share/`) archives only; verifies optional `--sha256`, rejects hardlinks, special files, path traversal, and escaping symlinks (`validate_tar_listing_text` + `ensure_prefix_dir_ready` + pre-copy ancestor checks that block symlinks inside `bin/`, `share/`, etc.), batches `sha256sum` checks, and persists installed file manifests in SQLite for complete removal and rollback. |
| `cargo-binstall` | `provider-cargo-binstall` | User-scoped (no `pkexec`, opt-in) | Queries crates.io JSON via `curl`, lists `$CARGO_HOME/.crates2.json`, plans with `--dry-run`, installs/updates via `cargo-binstall`, removes via `cargo uninstall`, and logs transactions to SQLite. |
| `github-releases` | `provider-github-releases` | User-scoped (no `pkexec`, opt-in) | Normalizes `owner/repo` or `https://github.com/owner/repo`, selects host-arch Linux assets from `github.com`/`objects.githubusercontent.com`, enforces optional `--sha256`, and delegates `.tar.*`/`.AppImage` installs to verified handlers. |

See [`docs/specs/uninstall-and-elevation-spec.md`](../specs/uninstall-and-elevation-spec.md) for the opt-in `--delete-data` provider matrix and XDG preservation boundary.

## 3. Adding or Modifying an Adapter

1. **Input sanitization:** Always call `validate_non_flag(arg, field)` or `validate_query(query)` before building argument vectors, and pass `--` before user-controlled RPM paths/names when supported by the backend.
2. **Exit-code mapping:** Use `run_checked` or explicit status handling to return structured `BackendError` variants (`NotFound` -> `15`, `ElevationFailed` -> `12`, `Cancelled` -> `14`, `CommandFailed` -> `13`).
3. **Contract tests:** Add unit/contract assertions to [`crates/rpmx-core/tests/adapters/adapter_contract.rs`](../../crates/rpmx-core/tests/adapters/adapter_contract.rs), property fuzz cases to [`crates/rpmx-core/tests/resilience/property_and_stress.rs`](../../crates/rpmx-core/tests/resilience/property_and_stress.rs), and end-to-end `MOCK_BACKEND` CLI tests to [`crates/rpmx/tests/workflows/cli_adapters.rs`](../../crates/rpmx/tests/workflows/cli_adapters.rs).
