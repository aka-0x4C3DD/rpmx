# YAPA (`rpmx-gui`) Showcase Screenshots

Authentic, sanitized live screenshots captured from the compiled `rpmx-gui` Relm4 / GTK4 / Libadwaita application (`crates/rpmx-gui`) after PR #18 remediation.

## Captured Views

| File | View | Theme & Surface | Viewport | Renderer & Display |
| :--- | :--- | :--- | :---: | :--- |
| [`dashboard-desktop.png`](dashboard-desktop.png) | Dashboard (host hero, 4-metric strip, active sources, footer actions) | Cobalt · Light | `1280x800` | `GSK_RENDERER=cairo` · Headless Mutter Wayland |
| [`installed-3col.png`](installed-3col.png) | Installed Packages (3-column `SizeGroup` rows, filter chips, `Protected` guard) | Cobalt · Light | `1280x800` | `GSK_RENDERER=cairo` · Headless Mutter Wayland |
| [`updates-dark.png`](updates-dark.png) | Available Updates (ignored-update banner, `Update All`, per-row `Ignore` / `Update`) | Cobalt · Dark | `1280x800` | `GSK_RENDERER=cairo` · Headless Mutter Wayland |

## Capture Context & Sanitization

- **Capture Driver:** `crates/rpmx-gui/tests/gtk/gtk_widgets.rs` (`RPMX_SHOTS_DIR`, `RPMX_VISUAL_ONLY=1`, `RPMX_VISUAL_STRICT=1`) executed via `scripts/e2e/test-wayland.sh` inside a private `dbus-run-session` + headless `mutter --wayland --headless --no-x11 --virtual-monitor 1920x1080` seat (`RPMX_ISOLATED_DISPLAY=1`).
- **Deterministic Settings:** `DejaVu Sans 10`, `Adwaita` icon theme, `gtk-xft-dpi = 96 * 1024` (`1.0x`), `GSETTINGS_BACKEND=memory`, `GTK_A11Y=none`, and `gtk-enable-animations=false`.
- **Sanitization:** All views render deterministic synthetic `GuiModel` fixtures (`seed_visual_matrix_model` / `seed_demo_model`: `Fedora Linux 42 (Workstation)`, sample packages `bash`, `curl`, `firefox`, `fd-find`, `ripgrep`, `org.gnome.Calculator`, and `pkg-000..149`) with zero host usernames, local filesystem paths, credentials, API tokens, or PII.

## Re-Capturing Locally

```bash
GTK_WIDGETS_BIN="$(cargo test -p rpmx-gui --features gtk --test gtk_widgets --no-run --message-format=json \
  | python3 -c 'import json,sys; [print(d["executable"]) for l in sys.stdin if l.lstrip().startswith("{") for d in [json.loads(l)] if d.get("target",{}).get("name")=="gtk_widgets" and d.get("executable")]' \
  | tail -n 1)"

GSK_RENDERER=cairo RPMX_VIRTUAL_MONITOR=1920x1080 RPMX_WAYLAND_SCALING_CSS=0 \
  RPMX_SHOTS_DIR=/tmp/rpmx-shots RPMX_VISUAL_TIER=pr RPMX_VISUAL_ONLY=1 RPMX_VISUAL_STRICT=1 \
  sh scripts/e2e/test-wayland.sh "$GTK_WIDGETS_BIN"
```

For automated pixel-diff regression baselines across compositors, renderers, fractional scaling, and resolutions, see [`tests/visual/baselines/`](../tests/visual/baselines/) and [`docs/operations/verification-matrix.md`](../docs/operations/verification-matrix.md).
