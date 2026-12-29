# Third-Party Notices

**YAPA** (`rpmx-core`, `rpmx`, `rpmx-gui`) is dual-licensed under:

- **MIT License** ([`LICENSE-MIT`](LICENSE-MIT))
- **Apache License, Version 2.0** ([`LICENSE-APACHE`](LICENSE-APACHE))

You may choose either license (`MIT OR Apache-2.0`) when using or redistributing this project.

---

## 1. Rust Crate Dependencies (`Cargo.lock`)

All Rust dependencies are pinned in [`Cargo.lock`](Cargo.lock) and verified against [`deny.toml`](deny.toml) (`cargo deny --offline --all-features check`). Allowed license expressions in `deny.toml` are:

- `MIT`
- `Apache-2.0`
- `Apache-2.0 WITH LLVM-exception`
- `Unicode-3.0`
- Compatible dual-licensed crates (`MIT OR Apache-2.0`, `Unlicense OR MIT`, `Zlib OR Apache-2.0 OR MIT`, `(MIT OR Apache-2.0) AND Unicode-3.0`, and `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).

Key upstream Rust crates used directly by the workspace include:

- **CLI & Signal Handling:** `clap` (`MIT OR Apache-2.0`), `ctrlc` (`MIT OR Apache-2.0`)
- **Serialization:** `serde` / `serde_json` (`MIT OR Apache-2.0`)
- **GTK4, Libadwaita & Desktop Bindings:** `relm4` (`MIT OR Apache-2.0`) and `gtk-rs` (`gtk4`, `libadwaita`, `gio`, `glib`, `gdk4`, `pango`, `cairo-rs` — `MIT`)
- **Embedded State Database:** `rusqlite` (`bundled` SQLite — `MIT`)
- **Property Testing (dev-only):** `proptest` (`MIT OR Apache-2.0`)

To generate an exact machine-readable dependency inventory for any release tag from `Cargo.lock`:

```bash
python3 scripts/packaging/generate-sbom.py \
  --repo-root . \
  --out-dir /tmp/rpmx-sbom \
  --enrich-licenses
```

This produces both CycloneDX 1.5 (`*.cdx.json`) and SPDX 2.3 (`*.spdx.json`) SBOMs covering every locked crate, version, Package URL (`purl`), SHA-256 checksum, and dependency edge.

---

## 2. System & Runtime Libraries (Dynamically Linked / Host-Provided)

Portable `yapa-gui` archives, RPM packages, and Flatpak bundles link dynamically against host or Flatpak runtime libraries (`org.gnome.Platform//51`), which are governed by their respective upstream licenses:

| Component | Typical License | Notes |
| :--- | :--- | :--- |
| **GTK 4** (`libgtk-4`) | `LGPL-2.1-or-later` | Dynamically linked GUI toolkit |
| **Libadwaita** (`libadwaita-1`) | `LGPL-2.1-or-later` | Dynamically linked GNOME HIG widgets |
| **GLib / GIO / GObject / Pango / Cairo** | `LGPL-2.1-or-later` / `MPL-1.1` | Dynamically linked GNOME platform libraries |
| **glibc / libgcc** | `LGPL-2.1-or-later` / `GPL-3.0-or-later WITH GCC-exception-3.1` | Host C runtime |
| **Polkit** (`pkexec` / `polkit`) | `LGPL-2.0-or-later` | Host-provided privilege escalation service (non-bundleable) |
| **Flatpak / OSTree / `xdg-desktop-portal`** | `LGPL-2.1-or-later` | Host sandbox and `flatpak-spawn --host` bridge |

---

## 3. Artwork & Metadata

- Application icon (`assets/app/icon.svg`), AppStream metadata (`packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml`), and Polkit policy (`packaging/policies/io.github.aka_0x4C3DD.rpmx.policy`) are original project assets licensed under `MIT OR Apache-2.0`.
