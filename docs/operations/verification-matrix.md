# Visual Regression, Multi-DE & GPU Verification Matrix

This matrix records the verified execution status of `rpmx-gui` across desktop environments, Wayland/X11 compositors, GTK4 rendering backends (`GSK_RENDERER`), themes, fractional/integer DPI scaling, and window resolutions, strictly separating **software rendering** (`gpu_mode: "software"`) from **hardware-accelerated GPU rendering** (`gpu_mode: "hardware"`).

**Zero-Silent-Skip Policy:** Every matrix cell emits an explicit status (`passed`, `failed`, `partially_verified`, or `untested`) with `gpu_mode`, `runner_type`, `reason`, and `artifact_path` in `visual-matrix.json` (`scripts/visual/run-visual-suite.sh`). Unrun hardware GPU cells on GPU-less CI runners (`ubuntu-latest` / `ubuntu-24.04-arm`) are always marked `untested`, never `passed` or silently omitted.

---

## 1. Visual Regression Harness & Tolerance Contract

- **Capture Driver:** `crates/rpmx-gui/tests/gtk/gtk_widgets.rs` (`RPMX_SHOTS_DIR`, `RPMX_VISUAL_TIER`, `RPMX_VISUAL_ONLY`, `RPMX_VISUAL_STRICT`, deterministic settings: `DejaVu Sans 10`, `Adwaita` icon theme, `gtk-decoration-layout=:close`, `gtk-enable-animations=false`, `gtk-cursor-blink=false`, `gtk-overlay-scrolling=false`, `GSETTINGS_BACKEND=memory`, `GTK_A11Y=none`, seeded `GuiModel` fixtures).
- **Approved Baselines:**
  - `tests/visual/baselines/core/` — 20 software `cairo` baselines (GTK `4.24.2` / Libadwaita `1.10.0`, matches host & `rpmx-opensuse-qa`).
  - `tests/visual/baselines/fedora43/` — 20 software `cairo` baselines (GTK `4.20.4` / Libadwaita `1.8.8`, matches `rpmx-fedora-qa`).
  - `tests/visual/baselines/gpu/` — 20 GPU renderer baselines (`gl`/`vulkan`, matches Mesa `llvmpipe`, `lavapipe`, and `/dev/dri/renderD128` hardware GPU).
- **Comparator (`scripts/visual/compare-visual.py`):**
  - **Dimension mismatch:** Immediate `failed`.
  - **Per-channel tolerance:** `<= 2%` (`--channel-fuzz 0.02`) across RGBA channels.
  - **Changed-pixel ratio threshold:** `<= 0.35%` (`0.0035`) for `cairo`; `<= 1.00%` (`0.01`) for `gl`, `ngl`, and `vulkan`.
  - **Failure / `--always-diff` artifacts:** `<out>/diffs/<scenario>-diff.png`, `<out>/diffs/<scenario>-side-by-side.png`, and `<out>/visual-report.json`.

---

## 2. Software vs. Hardware GPU Compositor Matrix

### 2.1 Software-Rendered Matrix (`gpu_mode: "software"`)

| Matrix Cell ID | DE / Compositor | Display | Renderer (`GSK_RENDERER`) | Local Host / QA Container Status | GitHub-Hosted CI Status (`ubuntu-latest`) | Measured Drift / Notes |
| :--- | :--- | :--- | :--- | :---: | :---: | :--- |
| `mutter-wayland-cairo` | GNOME / `mutter` (headless) | Wayland | `cairo` | **passed** | **passed** (via `rpmx-opensuse-qa` / `rpmx-fedora-qa` Podman) | 20/20 scenarios (`0.0062% – 0.0460%` vs `core`, max `0.35%`) |
| `mutter-wayland-llvmpipe-gl` | GNOME / `mutter` (headless) | Wayland | `gl` (`LIBGL_ALWAYS_SOFTWARE=1` Mesa `llvmpipe`) | **passed** | **passed** (in QA Podman) | `0.0070% – 0.0379%` vs `gpu` baseline (max `1.00%`) |
| `mutter-wayland-lavapipe-vulkan` | GNOME / `mutter` (headless) | Wayland | `vulkan` (Mesa `lavapipe` `lvp_icd`) | **passed** (`rpmx-opensuse-qa:local` & `rpmx-fedora-qa:local`) | **passed** (in QA Podman) | `0.0070% – 0.0379%` vs `gpu` (`0.08% – 0.40%` on Fedora 43, max `1.00%`) |
| `kwin-wayland-cairo` | KDE Plasma / `kwin_wayland --virtual` | Wayland | `cairo` | **passed** (`rpmx-opensuse-qa:local` & `rpmx-fedora-qa:local`) | **passed** (in QA Podman) | Headless virtual output `1920x1080`, `RPMX_VISUAL_ONLY=1` |
| `weston-wayland-cairo` | Weston (`headless-backend.so`) | Wayland | `cairo` | **passed** (`rpmx-opensuse-qa:local` & `rpmx-fedora-qa:local`) | **passed** (in QA Podman) | Headless `1920x1080`, `RPMX_VISUAL_ONLY=1` |
| `cage-wayland-cairo` | Cage / wlroots (`WLR_BACKENDS=headless`) | Wayland | `cairo` | **passed** (`rpmx-opensuse-qa:local` & `rpmx-fedora-qa:local`) | **passed** (in QA Podman on nightly/release) | Headless `WLR_RENDERER=pixman`, `RPMX_VISUAL_ONLY=1` |
| `xvfb-x11-cairo` | X11 / `Xvfb` (`GDK_BACKEND=x11`) | X11 | `cairo` | **passed** (`rpmx-opensuse-qa:local` & `rpmx-fedora-qa:local`) | **passed** (`xvfb-run` + QA Podman) | `1920x1080x24`, `dbus-run-session` |

### 2.2 Hardware-Accelerated GPU Matrix (`gpu_mode: "hardware"`)

| Matrix Cell ID | DE / Compositor | Display | Renderer (`GSK_RENDERER`) | Local Host (`/dev/dri/renderD128`, AMD Renoir `radeonsi`/`radv`) | GitHub-Hosted CI (`ubuntu-latest`, no `/dev/dri`) | Measured Drift / Notes |
| :--- | :--- | :--- | :--- | :---: | :---: | :--- |
| `mutter-wayland-hw-gl` | GNOME / `mutter` (GBM `/dev/dri/renderD128`) | Wayland | `gl` / `ngl` (`radeonsi`) | **passed** | **untested** (`runner_type: "github-hosted-no-gpu"`) | `0.0066% – 0.0379%` vs `gpu` baseline (max `1.00%`); note GTK 4.24 maps `ngl` -> `gl` |
| `mutter-wayland-hw-vulkan` | GNOME / `mutter` (GBM `/dev/dri/renderD128`) | Wayland | `vulkan` (`radv`) | **passed** | **untested** (`runner_type: "github-hosted-no-gpu"`) | `0.0066% – 0.0379%` vs `gpu` baseline (max `1.00%`) |

---

## 3. Theme, Scaling, Resolution & Scenario Matrix

| Scenario ID | View / Surface | Theme / Scheme | Scale (`gtk-xft-dpi`) | Resolution | Tier | Local Software (`cairo`) | Local Hardware GPU (`gl`/`vulkan`) |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| `dashboard-light-1280x800` | Dashboard | Cobalt / Light | `1.0x` (`96*1024`) | `1280x800` | `per-commit`, `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-dark-1280x800` | Dashboard | Cobalt / Dark | `1.0x` (`96*1024`) | `1280x800` | `per-commit`, `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-compact-320x700` | Dashboard (compact) | Cobalt / Light | `1.0x` (`96*1024`) | `320x700` | `per-commit`, `pr`, `nightly`, `release` | **passed** | **passed** |
| `browse-light-1280x800` | Browse (icons + verified) | Cobalt / Light | `1.0x` (`96*1024`) | `1280x800` | `per-commit`, `pr`, `nightly`, `release` | **passed** | **passed** |
| `installed-light-1280x800` | Installed (3-col `SizeGroup`) | Cobalt / Light | `1.0x` (`96*1024`) | `1280x800` | `per-commit`, `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-light-1440x900` | Dashboard | Cobalt / Light | `1.0x` (`96*1024`) | `1440x900` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `installed-medium-920x800` | Installed (`.rpmx-row-medium`) | Cobalt / Light | `1.0x` (`96*1024`) | `920x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `updates-dark-1280x800` | Updates (ignored banner) | Cobalt / Dark | `1.0x` (`96*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `sources-light-1280x800` | Sources (logos & priority) | Cobalt / Light | `1.0x` (`96*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `activity-dark-1280x800` | Activity (history & rollback) | Cobalt / Dark | `1.0x` (`96*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-high-contrast-1280x800` | Dashboard (`ADW_DEBUG_HIGH_CONTRAST=1`) | HighContrast / Light | `1.0x` (`96*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-catppuccin-vivid-dark-1280x800` | Dashboard | Catppuccin Vivid / Dark | `1.0x` (`96*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-scale-125-1280x800` | Dashboard | Cobalt / Light | `1.25x` (`120*1024`) | `1280x800` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `confirm-dark-1024x720` | Confirmation Dialog | Cobalt / Dark | `1.0x` (`96*1024`) | `1024x720` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `prefs-dark-1024x720` | Preferences Dialog | Cobalt / Dark | `1.0x` (`96*1024`) | `1024x720` | `pr`, `nightly`, `release` | **passed** | **passed** |
| `dashboard-light-1920x1080` | Dashboard (wide desktop) | Cobalt / Light | `1.0x` (`96*1024`) | `1920x1080` | `nightly`, `release` | **passed** | **passed** |
| `browse-dark-1920x1080` | Browse (wide desktop) | Cobalt / Dark | `1.0x` (`96*1024`) | `1920x1080` | `nightly`, `release` | **passed** | **passed** |
| `installed-scale-150-1280x800` | Installed (fractional) | Cobalt / Light | `1.5x` (`144*1024`) | `1280x800` | `nightly`, `release` | **passed** | **passed** |
| `dashboard-scale-200-1920x1080` | Dashboard (HiDPI) | Cobalt / Dark | `2.0x` (`192*1024`) | `1920x1080` | `nightly`, `release` | **passed** | **passed** |
| `browse-compact-320x700` | Browse (compact) | Cobalt / Dark | `1.0x` (`96*1024`) | `320x700` | `nightly`, `release` | **passed** | **passed** |

*(Additional runtime behavioral checks in `gtk_widgets` + `test-wayland.sh` also verify `UiTheme::System` adherence, host green-CSS isolation, `GDK_SCALE=2`, and `RPMX_ISOLATED_DISPLAY` containment.)*

---

## 4. Workflow Cadence

| Cadence | Workflow / Entrypoint | Scope |
| :--- | :--- | :--- |
| **Local / Pre-Commit** | `bash scripts/visual/run-visual-suite.sh --tier per-commit` | Fast 5-scenario `cairo` regression diff (`<= 0.35%`) |
| **CI Push (Non-`main` & `main`)** | `.github/workflows/gui-ci.yml` (`visual-regression`) | Per-commit 5-scenario `cairo` diff gate + diff/matrix artifact upload |
| **Pull Request** | `.github/workflows/gui-ci.yml` | Full `gtk_widgets`, Mutter Wayland, Xvfb X11, openSUSE & Fedora QA containers, `--tier pr` 15-scenario + `llvmpipe`/`lavapipe`/`kwin_wayland`/`weston` matrix + `if: always()` diff artifacts |
| **Nightly** | `.github/workflows/nightly.yml` (`schedule` + `workflow_dispatch`) | Full 20-scenario multi-DE (`mutter`, `kwin_wayland`, `weston`, `cage`, `xvfb`) + software GL/Vulkan (`llvmpipe`/`lavapipe`) matrix on openSUSE & Fedora QA + E2E Tiers 1–4 + 2048-case `proptest` soak |
| **Release** | `scripts/visual/run-visual-suite.sh --tier release` | Full 20-scenario visual gate ready for `.github/workflows/release.yml` pre-publish gating |
