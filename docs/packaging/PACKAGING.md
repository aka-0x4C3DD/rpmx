# YAPA / `rpmx` Packaging, Reproducibility & Distribution Guide

This document defines the packaging architecture, four-layer isolation model, supported formats, SBOM/provenance generation, clean-environment verification, and non-bundleable external requirements for **YAPA** (`rpmx` CLI and `rpmx-gui` GTK4/Libadwaita desktop application).

---

## 1. Four Strictly Separated Layers

YAPA keeps runtime, development, QA/testing, and AI automation layers isolated so end-user distributables never embed compilers, test fixtures, secrets, or private agent state:

1. **Production / Runtime Layer:**
   - Deliverables: `yapa-cli` RPM, standalone `yapa-gui` RPM, `yapa-gui-<tag>.flatpak` bundle, and portable `yapa-cli-<tag>-linux-<arch>.tar.gz` / `yapa-gui-<tag>-linux-<arch>.tar.gz` archives.
   - Contains only compiled binaries (`rpmx`, `rpmx-gui`), desktop/AppStream/icon/Polkit/systemd assets, `README.md`, `LICENSE-MIT`, and `LICENSE-APACHE`. Zero `.agents/`, `.env*`, `tests/`, `.git/`, or `target/` directories.
2. **Development Layer:**
   - Deliverables: `packaging/containers/Dockerfile.fedora` (`target: dev`), `packaging/containers/Dockerfile.opensuse` (`target: dev`), `packaging/containers/compose.dev.yml`, and `.devcontainer/devcontainer.json`.
   - Non-root user (`rpmx`, UID `1000`) with Rust `1.93.0` + `stable`, Clippy, rustfmt, GTK4/Libadwaita headers, `just`, `make`, and repository linters. Zero embedded credentials.
3. **QA / Testing Layer:**
   - Deliverables: `packaging/containers/Dockerfile.fedora` (`target: qa`), `packaging/containers/Dockerfile.opensuse` (`target: qa`), `scripts/packaging/verify-packaging.sh`, `scripts/verification/`, `scripts/integration/`, `scripts/visual/`, and `tests/`.
   - Runs headless Wayland/X11 compositors, `rpmbuild`, `flatpak`, `ostree`, and disposable package-manager install/upgrade/swap/uninstall checks inside `--rm` containers or VMs.
4. **Sanitized AI Agent / Automation Layer:**
   - Deliverables: `AGENTS.md`, `GEMINI.md`, `.agents/rules/`, and `.agents/templates/` (`README.md`, `mcp-servers.example.json`, `env.agent.example`).
   - Host-agnostic and secret-free (`${ENV_VAR}` placeholders only). Host-local `~/.gemini/` state, private transcripts, API keys, and local analyzer caches (`graphify-out/`, `.qlty/`) are never packaged or committed.

---

## 2. Supported Packaging Formats & Platform Policy

Supported targets are declared canonically in [`packaging/platforms/platforms.toml`](../../packaging/platforms/platforms.toml):

| Target ID | Format | Architectures | Packages / Artifacts | Status |
| :--- | :--- | :--- | :--- | :--- |
| `fedora-rpm` | RPM (`.rpm`) | `x86_64`, `aarch64` | `yapa-cli`, `yapa-gui` (split, mutually exclusive) | Supported |
| `opensuse-rpm` | RPM (`.rpm`) | `x86_64`, `aarch64` | `yapa-cli`, `yapa-gui` (split, mutually exclusive) | Supported |
| `srpm` | Source RPM (`.src.rpm`) | `src` | `yapa-<ver>.src.rpm` (COPR, OBS, workflow artifact) | Supported |
| `flatpak` | Flatpak bundle (`.flatpak`) | `x86_64` | `yapa-gui-<tag>.flatpak` (`org.gnome.Platform//51`) | Supported |
| `portable-tarball` | Compressed tarball (`.tar.gz`) | `x86_64`, `aarch64` | `yapa-cli-<tag>-linux-<arch>.tar.gz`, `yapa-gui-<tag>-linux-<arch>.tar.gz` | Supported |
| `vendor-source` | Source + Cargo vendor archive | `src` | `rpmx-<ver>.tar.gz`, `rpmx-<ver>-vendor.tar.xz` | Supported |
| `deb` | Debian package (`.deb`) | — | — | **Excluded** |
| `arch-pkgbuild` | Arch `PKGBUILD` | — | — | **Excluded** |

### DEB & Arch PKGBUILD Exclusion Policy

`deb` and `arch-pkgbuild` are **explicitly excluded** in `packaging/platforms/platforms.toml` until Debian (`apt`/`dpkg`) and Arch Linux (`pacman`) distribution backends are implemented and verified in `crates/rpmx-core/src/platform/distro.rs` (`rpmx_core::distro::DistroFamily`). `scripts/packaging/verify-packaging.sh` enforces this exclusion by failing if `*.deb`, `PKGBUILD`, `*.pkg.tar.*`, `debian/`, `packaging/deb/`, or `packaging/arch/` appear.

---

## 3. Reproducibility, SBOMs, Checksums & Provenance

- **Deterministic Timestamps (`SOURCE_DATE_EPOCH`):**
  - Derived from `git log -1 --format=%ct` when unset and exported across `packaging/rpm/build-vendor-tarball.sh`, portable `tar.gz` creation (`--sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner`), RPM builds, and SBOM generation.
- **SBOMs (`scripts/packaging/generate-sbom.py`):**
  - Generates deterministic **CycloneDX 1.5** (`*.cdx.json`) and **SPDX 2.3** (`*.spdx.json`) documents directly from `Cargo.toml` and `Cargo.lock` (140 locked crates) with `SOURCE_DATE_EPOCH`-normalized timestamps and deterministic UUID serial numbers.
- **Build Provenance:**
  - `scripts/packaging/generate-sbom.py` emits an in-toto v1 / SLSA v1 provenance manifest (`*-provenance.json`) recording SHA-256 digests of every staged artifact and `Cargo.lock`.
  - `.github/workflows/release.yml` also signs release assets with GitHub's SHA-pinned `actions/attest-build-provenance` (`id-token: write`, `attestations: write`).
- **Checksums & Staging Boundaries:**
  - End-user GitHub Releases (`/tmp/release-upload/`) contain only `yapa-cli-*.tar.gz`, `yapa-gui-*.tar.gz`, `yapa-*.rpm` (non-debug, non-SRPM), `yapa-gui-*.flatpak`, SBOMs (`yapa-<tag>.cdx.json`, `yapa-<tag>.spdx.json`), provenance (`yapa-<tag>-provenance.json`), `SHA256SUMS`, and identical `SHA256SUMS.txt`.
  - Internal build archives (`*.src.rpm`, `*-vendor.tar.xz`, `rpmx-*.tar.gz`) are explicitly blocked from `/tmp/release-upload/` and receive `SOURCE-SHA256SUMS` + source SBOMs inside `release-sources` and `srpms-*` workflow artifacts.

Verify downloaded release artifacts:

```bash
sha256sum -c SHA256SUMS
```

---

## 4. Clean-Environment Verification & Release Workflows

Run the complete clean-environment packaging suite locally:

```bash
just package
# or directly:
bash scripts/packaging/verify-packaging.sh --out /tmp/rpmx-pkg-out
```

`verify-packaging.sh` executes:

1. `platforms.toml` policy validation and DEB/Arch exclusion checks.
2. `packaging/rpm/build-vendor-tarball.sh` + unpacking outside the repo root and compiling `--locked --offline` inside a `--network=none` Podman QA container.
3. Deterministic portable `tar.gz` creation + unpacking into `mktemp -d` outside the repo root + `./rpmx --version`, `./rpmx detect`, and `xvfb-run` `./rpmx-gui --headless-smoke --offline`. (On `x86_64` hosts lacking `qemu-user-static` arm64 emulation, `aarch64` execution is explicitly reported `untested` locally and verified natively in CI on `ubuntu-24.04-arm`.)
4. Clean Fedora & openSUSE container runs (`scripts/verification/verify-rpm-upgrade-swap.sh`) covering `rpmbuild -bs`, offline `rpmbuild --rebuild` of the `.src.rpm`, `rpm -qpR` dependency checks, fresh install, `0.1.0 -> current` upgrade, `yapa-cli <-> yapa-gui` swap, and clean uninstall with zero orphan files.
5. Flatpak bundle build and isolated `FLATPAK_USER_DIR` verification (`scripts/integration/flatpak-integration.sh --bundle`) covering `flatpak-spawn --host rpmx` integration, bundle reinstall, and clean `flatpak uninstall`.
6. CycloneDX/SPDX/provenance generation and `sha256sum -c` verification.

### GitHub Releases, Fedora COPR & openSUSE OBS

`.github/workflows/release.yml` preserves:

- Pre-publish `visual-regression-gate` job (`scripts/visual/run-visual-suite.sh --tier release`) gating `publish-release`.
- Unified `v*` tag triggers (auto-marking `v0.*` and `-alpha`/`-beta`/`-rc` tags as prereleases).
- `git-cliff` (`cliff.toml`) release note generation.
- Optional **Fedora COPR** SRPM submission gated on `COPR_CONFIG` and `COPR_PROJECT` repository secrets (cleanly skipped when absent).
- Optional **openSUSE OBS** source/spec commit gated on `OBS_USER`, `OBS_PASSWORD`, and `OBS_PROJECT` repository secrets (cleanly skipped when absent).

---

## 5. Non-Bundleable External Requirements

The following components **cannot** be bundled into RPM, Flatpak, portable tarball, or container runtime artifacts for security, privilege-boundary, kernel, or licensing reasons and must be provided by the operator or host OS:

| Requirement | Why It Cannot Be Bundled | Where It Is Needed |
| :--- | :--- | :--- |
| **Host Polkit agent & `pkexec`** (`/usr/bin/pkexec`) | Privilege escalation requires the host OS authentication daemon and setuid `pkexec` binary; `io.github.aka_0x4C3DD.rpmx.policy` registers `/usr/bin/rpmx --elevated-worker`. | Native system package operations (`dnf`, `dnf5`, `zypper`, `rpm-ostree`, `transactional-update`, system `flatpak`). |
| **Host `rpmx` CLI on `$PATH`** | Flatpak sandboxes cannot access host `/etc/os-release`, host package managers, or `pkexec`; `rpmx-via-host` invokes `flatpak-spawn --host rpmx`. | `yapa-gui` installed via Flatpak (`yapa-cli` RPM or portable `yapa-cli` `.tar.gz` must be installed on the host). |
| **Host OS package managers** | Native OS tools (`dnf`/`dnf5`/`rpm-ostree` on Fedora; `zypper`/`transactional-update` on openSUSE; `flatpak`; optional Linuxbrew `/home/linuxbrew/.linuxbrew`). | Executing native/atomic/Flatpak/Homebrew transactions on the host system. |
| **Kernel virtualization & GPU devices** (`/dev/kvm`, `/dev/dri`) | Kernel/hardware interfaces cannot be packaged inside user-space archives; container runs attach them explicitly (`--device /dev/dri`, `--device /dev/kvm`). | Ephemeral KVM VM tests (`vm-immutable.yml`) and hardware-accelerated GTK4 GL/Vulkan rendering. |
| **Container runtime (`podman` or `docker`)** | Rootless/daemon container engine provided by the host OS. | Running `just dev-up`, `verify-packaging.sh`, and multi-DE QA containers. |
| **External credentials & tokens** | Secret credentials (`COPR_CONFIG`, `COPR_PROJECT`, `OBS_USER`, `OBS_PASSWORD`, `OBS_PROJECT`, `GITHUB_TOKEN`) must remain in GitHub Secrets or local secret stores, never in images or source. | Automated COPR/OBS uploads, GHCR publishing, and authenticated GitHub API operations. |
