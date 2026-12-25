# Release VM & Host Verification Checklist

Run every check below on real host/VM targets before tagging a `v*` release. Automated `MOCK_BACKEND` and container CI cannot verify kernel ostree boot commits, Btrfs transactional snapshots, or interactive Polkit prompts.

## 1. Polkit Policy & Privilege Boundary

- [ ] Install packaged `rpmx` binary at `/usr/bin/rpmx` and policy at `/usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy`.
- [ ] Verify action registration:
  `pkaction --verbose --action-id io.github.aka_0x4C3DD.rpmx.pkexec`
- [ ] Confirm annotations restrict execution strictly to `/usr/bin/rpmx` and `--elevated-worker`.
- [ ] Run an unprivileged `rpmx --yes install <pkg>` and click **Cancel** on the graphical/TTY Polkit prompt -> confirm exit code **`12`** (`elevation_failed`).
- [ ] Re-run and authenticate once -> confirm single elevation prompt (`auth_admin_keep`) and confirm `$HOME` contains **zero** root-owned files (`find "$HOME" -uid 0`).

## 2. Fedora Atomic / Silverblue (`rpm-ostree`)

- [ ] Run `rpmx --output json detect` -> `is_immutable: true`, `package_manager: "rpm-ostree"`, `supports_rollback: true`.
- [ ] Layer a test package (`rpmx --yes install htop`) -> verify `done` emits `"staged":true` and `"reboot_required":true`.
- [ ] Verify pending deployment via `rpmx history` and roll back or cleanup cleanly via `rpmx --yes rollback`.

## 3. openSUSE Aeon / MicroOS (`transactional-update` + `snapper`)

- [ ] Run `rpmx --output json detect` -> `is_immutable: true`, `package_manager: "transactional-update"`, `upgrade_mode: "dup"`, `supports_rollback: true`.
- [ ] Run `rpmx --yes upgrade` -> verify exit `0`, `"staged":true`, `"reboot_required":true`.
- [ ] Run `rpmx config get system.zypp.max_concurrent_connections` -> confirm read-only value mirrors `/usr/etc/zypp/zypp.conf` / `/etc/zypp/zypp.conf`.
- [ ] Run `rpmx history` -> verify `snapper --csvout list` snapshot rows appear cleanly; verify `rpmx --yes rollback <id>` plans/applies cleanly.

## 4. Interruption, Recovery & Logs (`SIGINT` / `SIGTERM`)

- [ ] Start a long-running operation (`rpmx --yes upgrade` or tarball fetch), send `SIGINT` (`Ctrl+C`) mid-stream -> verify exit code **`14`** (`cancelled`) and zero leftover partial files in `/usr/local` or `~/.local`.
- [ ] Inspect `~/.local/state/rpmx/logs/rpmx.log` and `rpmx diagnostics --export rpmx-diagnostics.md` -> verify secrets, URL userinfo, `$USER`, and `$HOME` are redacted.

## 5. Host-Blocked Items (Cannot Verify on Arch Linux Dev Host)

The following components are implemented in code and covered via `MOCK_BACKEND` / unit / contract tests, but cannot be executed natively on an Arch Linux host or unbooted containers:

- [ ] **Booted `rpm-ostree` deployment lifecycle:** requires a live booted Fedora Silverblue / Kinoite OSTree sysroot (`PID 1` systemd + `/run/ostree-booted`).
- [ ] **Booted `transactional-update` + `snapper` snapshots:** requires a live Btrfs immutable root subvolume layout on openSUSE Aeon / Kalpa / MicroOS (`transactional-update` halts cleanly on container overlayfs).
- [ ] **Installed Polkit (`pkexec`) & `/usr/bin/rpmx` privilege boundary:** requires installing `rpmx` to `/usr/bin/rpmx` and `packaging/policies/io.github.aka_0x4C3DD.rpmx.policy` to `/usr/share/polkit-1/actions/` on a target Fedora/openSUSE system with a running Polkit agent.
- [ ] **Live-network third-party & parallel download paths:** live `dnf5 provides` remote metadata sync, real COPR API v3 (`/api_3/project/search`, `/package/list`) + `dnf copr enable`, live OBS `zypper ar` repos, real `aria2c` / `dnf --setopt=max_parallel_downloads` network transfers, real `AppImageUpdate` binaries, and live Flathub `flatpak` installs.
- [ ] **Tumbleweed `/usr/bin/ostree` local Flatpak repo check:** verified live on Fedora 45 and openSUSE Leap 16.0 (`flatpak build-finish` + `flatpak build-export`); Tumbleweed's `flatpak` package installs `libostree` without `/usr/bin/ostree` CLI unless added explicitly.

## 6. Feature & Release Readiness Status (`PLAN.md` Phases 3–5)

- [x] **Phase 3 (`rpmx-gui` & Flatpak bridge):** Relm4 + GTK4/libadwaita GUI behind `--features gtk`, `flatpak-spawn --host rpmx` inside `/.flatpak-info` Flatpak sandbox, missing host-CLI onboarding banner, searchable 4-page `adw::PreferencesDialog`, guided `"Enable Repo -> Install"` modal for COPR/OBS hits, `"Report Issue / Send Feedback"` dialog (collapsible redacted preview, `Copy Redacted Bundle`, `Save Redacted Bundle…`, zero-auth `Open on GitHub` with `Copy Issue URL` fallback), backpressure/cancel stress checks, UI-state/narrow-width matrix, and `.github/workflows/gui-ci.yml` (`xvfb`).
- [x] **Phase 4 (Rollback & Stress Hardening):** split-SQLite transaction journaling + explicit backend rollback (`snapper undochange`, `flatpak update --commit=<prev>`, backup blobs on tarball/AppImage overwrite or removal), `proptest` parser/event/redactor fuzzing + `25k`-package soak benchmarks across `stable` & `1.93.0`.
- [x] **Phase 5 (Packaging & Automated Releases):** Public **YAPA** (*Yet Another Package management Application*) branding & custom SVG icon ([`assets/app/icon.svg`](../../assets/app/icon.svg)), `yapa-cli` / standalone `yapa-gui` RPM spec (`.fedora` / `.opensuse`) & vendor builder ([`packaging/rpm/rpmx.spec`](../../packaging/rpm/rpmx.spec), [`packaging/rpm/build-vendor-tarball.sh`](../../packaging/rpm/build-vendor-tarball.sh)), AppStream metainfo ([`io.github.aka_0x4C3DD.rpmx.metainfo.xml`](../../packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml)), Flathub Flatpak manifest ([`packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml`](../../packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml)), `.github/workflows/release.yml` (unified `v*` triggers, `--prerelease` on `v0.*` / `-(alpha|beta|rc)`, end-user-only GitHub Release uploads + `SHA256SUMS.txt` while keeping SRPMs and source/vendor tarballs internal to COPR/OBS), and stretch providers (`cargo-binstall`, `github-releases`).

## 7. Sign-Off Record

Remaining interactive/remote sign-off items tied to release tagging:
- Interactive graphical GNOME Silverblue / Aeon desktop session `pkexec` dialog confirmation/dismissal (non-interactive CLI & headless KVM immutable checks already pass).
- Remote GitHub Actions `v*` tag trigger with optional repository COPR/OBS secrets (`COPR_CONFIG`/`COPR_PROJECT`, `OBS_USER`/`OBS_PASSWORD`/`OBS_PROJECT`); when those secrets are unset, `.github/workflows/release.yml` cleanly skips COPR/OBS uploads while still publishing the full GitHub Release.

- **Release tag:**
- **Tester / Date:**
- **Fedora Silverblue version tested:**
- **openSUSE MicroOS / Aeon version tested:**
- **Notes / blockers:**
