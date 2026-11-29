# Release VM & Host Verification Checklist

Run every check below on real host/VM targets before tagging a `cli-v*` or `gui-v*` release. Automated `MOCK_BACKEND` and container CI cannot verify kernel ostree boot commits, Btrfs transactional snapshots, or interactive Polkit prompts.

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
- [ ] Run `rpmx config get downloads.zypp_max_concurrent_connections` -> confirm read-only value mirrors `/usr/etc/zypp/zypp.conf` / `/etc/zypp/zypp.conf`.
- [ ] Run `rpmx history` -> verify `snapper --csvout list` snapshot rows appear cleanly; verify `rpmx --yes rollback <id>` plans/applies cleanly.

## 4. Interruption, Recovery & Logs (`SIGINT` / `SIGTERM`)

- [ ] Start a long-running operation (`rpmx --yes upgrade` or tarball fetch), send `SIGINT` (`Ctrl+C`) mid-stream -> verify exit code **`14`** (`cancelled`) and zero leftover partial files in `/usr/local` or `~/.local`.
- [ ] Inspect `~/.local/state/rpmx/logs/rpmx.log` and `rpmx diagnostics --export report.md` -> verify secrets, URL userinfo, `$USER`, and `$HOME` are redacted.

## 5. Sign-Off Record

- **Release tag:**
- **Tester / Date:**
- **Fedora Silverblue version tested:**
- **openSUSE MicroOS / Aeon version tested:**
- **Notes / blockers:**
