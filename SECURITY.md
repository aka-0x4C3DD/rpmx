# Security Policy

## Supported Versions

| Version | Release Tags | Supported |
|---|---|---|
| `0.1.x` | `v0.1.x` (`v0.1.0` pre-release) | Yes |
| `< 0.1.0` | Pre-release snapshots | No |

## Reporting a Vulnerability

Please **do not** report security vulnerabilities (especially privilege-boundary, Polkit/`pkexec`, `--elevated-worker`, input-injection, archive-extraction, or credential-redaction issues) in public GitHub issues or pull requests.

Instead, submit a private report via **[GitHub Security Advisories for `aka-0x4C3DD/rpmx`](https://github.com/aka-0x4C3DD/rpmx/security/advisories/new)** with:

1. Affected component(s) (`rpmx-core`, `rpmx`, `rpmx-gui`, `packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`, or packaging manifests) and version/commit SHA.
2. Minimal reproduction steps and expected vs. actual privilege or data boundary behavior.
3. Redacted host/backend context if relevant (`rpmx diagnostics --export rpmx-diagnostics.md` — review before attaching).

Maintainers aim to acknowledge private reports within **72 hours**, validate impact, prepare a regression-tested fix on a private advisory fork when needed, and coordinate disclosure once patched artifacts are published.

## Security Model & Non-Negotiable Invariants

- **Memory & supply-chain safety:** Workspace-wide `unsafe_code = "forbid"` in [`Cargo.toml`](Cargo.toml) and strict license, ban, source, and advisory enforcement in [`deny.toml`](deny.toml) (`cargo-deny`).
- **Unprivileged GUI boundary:** `rpmx-gui` never runs as root and never links package-manager libraries directly. It drives the `rpmx --output json` CLI as a child process (or `flatpak-spawn --host rpmx` inside Flatpak, without `--filesystem=home`, `--filesystem=xdg-state`, or `--filesystem=xdg-cache`).
- **Two-phase confirmation & Polkit elevation:**
  - Mutating commands plan unprivileged first (`exit 10` `confirm-required`) and elevate at most once via `pkexec` when re-invoked with `--yes`.
  - Native, Flatpak, COPR, and OBS system commands resolve binaries strictly from fixed system directories (`/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`) against `ELEVATED_BACKENDS`.
  - Self-elevated `--from tarball --system` operations invoke `/usr/bin/rpmx --elevated-worker` under [`packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`](packaging/policies/io.github.aka_0x4C3DD.rpmx.policy) (`allow_any=no`, `allow_inactive=no`, `allow_active=auth_admin_keep`, `exec.path=/usr/bin/rpmx`, `exec.argv1=--elevated-worker`).
  - `--elevated-worker` treats all arguments and inherited environment variables (`HOME`, `RPMX_CONFIG`, `MOCK_BACKEND`) as untrusted, resolves `PKEXEC_UID` strictly via `/etc/passwd`, keeps root state/logs in `/var/lib/rpmx` and `/var/log/rpmx`, and **never** creates root-owned files under `$HOME`.
- **Input & archive hardening:** User/package targets pass through `validate_non_flag` / `validate_query` (plus `--` separator) to block leading-`-` option injection. Tarball extraction rejects path traversal, symlinks, hardlinks, special/device files, and symlinked destination ancestors (`docs/specs/uninstall-and-elevation-spec.md`).
- **Package trust** depends on the source. AppImage header checks reject obvious download errors. They cannot authenticate a publisher. Use a trusted source and verify downloaded software before running it. Local SHA-256 records detect changes to backups only while the journal remains trustworthy. New download metadata omits URL credentials, query parameters and fragments. Older launchers and existing backups may retain their original contents.
- **Zero telemetry & automatic redaction:** Neither `rpmx` nor `rpmx-gui` transmits background telemetry, overrides distro mirror rankings, or stores GitHub/API tokens. Exported bundles and zero-auth GitHub issue URLs (`<= 4096` bytes) pass through `rpmx_core::diagnostics::redact_text` to scrub `$USER`, `$HOME` (`file:///home/...`, `/var/home/...`), URL userinfo, authorization headers, and token prefixes.
