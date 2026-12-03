# YAPA UI Design System (`DESIGN.md`)

**YAPA — Yet Another Package management Application** (`io.github.aka_0x4C3DD.rpmx`) is a native **Relm4 `0.11` + GTK4 / Libadwaita (`gnome_48`)** desktop application acting solely as a visual control and monitoring shell over the headless `rpmx` CLI, paired with a custom vector application icon ([`assets/icon.svg`](assets/icon.svg)).

---

## 1. Jobs Map

Every screen and dialog exists for one mapped user job:

| User Job | Screen / Surface | Screen's One Question | Primary Action |
|---|---|---|---|
| Check host OS compatibility, mirror governance, & update status | **Dashboard** | Is this Fedora/openSUSE system healthy and up to date? | **Check Updates** / **System Upgrade** |
| Find & install software across repos/Flatpak/binaries | **Browse & Search** | Which package/source matches what I want to run? | **Install** (with 2-step COPR/OBS trust when enabled) |
| Inspect & remove installed software across all sources | **Installed** | What is currently installed across native/Flatpak/AppImage/tarball? | Inline filter/sort + expandable details + **Remove** |
| Review pending updates cleanly | **Updates** | What has updates waiting, and which should update now? | Inline filter/sort + **Update All** / **Update** (or **Ignore**) |
| Inspect, add, toggle, remove & prioritize package sources | **Sources** | Which repositories/remotes are active and in what priority order? | **Add Source** (validated) / **Move Up** / **Move Down** / **Enable** / **Disable** / **Remove** |
| Track running/queued tasks & cancel safely | **Progress Pill -> Task Centre** | What is running right now and can it be cancelled safely? | **Cancel** (disabled cleanly during commit stages) |
| Inspect operation history, revert changes, & export scrubbed diagnostics | **Activity & History** | What happened recently and which transactions can roll back or export safely? | **Roll Back** (two-phase confirmation) / **Export Diagnostics** |
| Confirm scope/checksum/drift before any mutation commits | **Review Transaction Sheet** | Exactly what will change on my system before proceeding? | **Apply** (or **Cancel**) |
| Configure sources, scopes, updates, appearance, parallel downloads & security | **Preferences Dialog** (`3 pages`) | How should YAPA behave across `config.toml` settings? | Instant-apply HIG controls (validated text **Apply**, **Export/Import**, in-page **Reset**) |
| Send redacted bug report / feedback without silent telemetry | **Report Issue / Send Feedback** | What info gets shared when I open GitHub? | **Export Redacted Logs** / **Open on GitHub** |

---

## 2. Visual System & Tokens

YAPA uses GNOME Libadwaita (`gnome_48`) semantic platform colors plus a two-layer token/kit stylesheet architecture ([crates/rpmx-gui/src/ui/themes.rs](crates/rpmx-gui/src/ui/themes.rs)). Raw color literals are forbidden inside screen builders (`pages.rs`, `dialogs.rs`, `mod.rs`); only `themes.rs` (`render_token_css`) computes `@define-color` tokens (`@rpmx_accent`, `@rpmx_hero_top`, `@rpmx_hero_bottom`, `@rpmx_hero_border`, `@rpmx_sidebar_bg`, `@rpmx_header_bg`, `@rpmx_card_tint`, `@rpmx_src_*`, `@rpmx_status_*`, `@rpmx_terminal_*`), adapting against `@card_bg_color`, `@window_bg_color`, `@view_bg_color`, and `@window_fg_color` so Light and Dark modes stay high-contrast even when host GTK themes customize base colors.

- **Configurable Themes & Surfaces (`[ui]`):**
  - `ui.theme`: `distro` (default: Fedora Cobalt / openSUSE Sage), `system`, `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, `graphite`.
  - `ui.surface`: `subtle` (default soft tonal wash) or `vivid` (richer tinted hero gradient, sidebar wash, and hairline card borders via `.rpmx-vivid`).
  - `ui.accent_color`: optional `#RRGGBB` override with luminance-checked contrast foreground (`@rpmx_accent_fg`).
- **Surfaces & Borders:**
  - Dashboard Hero Card (`.rpmx-hero-card`): `14px` container with soft gradient wash, squircle distro emblem (`.rpmx-hero-emblem`), status badges, and wrapping CTA bar.
  - Connected 4-Metric Stat Strip (`.rpmx-stat-strip`): single bordered panel of clickable `Installed` / `Updates` / `Sources` / `Rollbacks` cells with tabular `.numeric` counts.
  - Terminal Log Inset (`.rpmx-terminal-card`): border-framed `@rpmx_terminal_bg` container for redacted activity logs.
- **Geometry & Pill Law:**
  - Interactive controls (`.rpmx-btn`, `.rpmx-pill` progress bar button, `.rpmx-category-card`, `.rpmx-stat-cell`): `8px` corners (`border-radius: 8px`).
  - Non-interactive metadata badges (`.rpmx-pill-tag`, `.rpmx-nav-badge`, `.rpmx-src-*`, `.rpmx-status-*`, `.rpmx-rank-pill`): compact `999px` pills with consistent `font-weight: 500` across states and distinct semantic source hues (`Native`, `Flatpak`, `COPR`, `OBS`, `AppImage`, `Tarball`, `Cargo`, `GitHub`).
- **Typography & Plain-English Copy:**
  - Use plain words for users (`Waiting for approval`, `Restart required`, `Matches in package files`); never expose internal enum variants (`AwaitingAuthorization`), raw SQLite row IDs (`h.id`), or CLI flags (`--provides`) as primary button labels.
  - Set `use_markup(false)` on all `adw::ActionRow`/`adw::ExpanderRow` titles/subtitles backed by untrusted package names, summaries, or paths so `&` / `<` characters render verbatim.
  - Same `font-weight` across healthy and warning/error tags; distinct per-source GNOME symbolic fallback icons wrap cleanly inside `.rpmx-icon-frame`.

---

## 3. Responsive Layout & Accessibility Floor

- **Reflow Floor (`320px` -> `1920px+`):**
  - Sidebar auto-collapses into a mobile drawer sheet below `720sp` via `adw::Breakpoint`.
  - Multi-button horizontal groups and tag clusters use `adw::WrapBox` / `gtk::FlowBox` so controls and pills never clip or force horizontal scrolling at `320px` width.
  - Main page lists sit inside `adw::PreferencesGroup` containers so content stays constrained and scannable on `1920px+` displays instead of stretching edge-to-edge.
- **Keyboard & Assistive Technology (`ui-a11y`):**
  - Icon-only HeaderBar controls and the bottom Task Centre pill define explicit `AccessibleProperty::Label` metadata alongside tooltips.
  - Keyboard shortcuts: `Ctrl+F` focuses Search, `Ctrl+O` opens a local package, `Ctrl+,` opens Preferences, `Ctrl+?` opens the GNOME-48 `gtk::ShortcutsWindow`, `F5` refreshes the active view, `Ctrl+Q` quits, and `Escape` closes active dialogs cleanly.
  - Minimum control heights follow GNOME Libadwaita HIG (`>= 34px` buttons / `>= 48px` Preferences rows); user-configurable density (`comfortable` vs `.rpmx-compact`), theme override (`system`/`light`/`dark`), startup tab, and AppStream icons across Browse, Installed, and Updates match native GNOME apps cleanly.

---

## 4. Required UI States

Every interactive screen implements all applicable states cleanly without blocking unrelated controls:

1. **First Use / Empty:** `adw::StatusPage` explaining what belongs here plus a direct next-step action button (`Check Updates`, `Browse Packages`, `Load History`), and Day-1 local AppStream category suggestions on Browse when `ui.browse_suggestions = true`.
2. **Search No Results:** Distinct from initial empty Browse state (`No packages matched "<query>"`), offering `Clear Search` / filter hint.
3. **Loading:** Isolated per-query loading state (`Browse`, `Installed`, `Updates`, `Sources`, `History`, `Detect`) rendered with `adw::Spinner` cleanly so background `Detect` finishing never dismisses an in-flight `Browse` spinner.
4. **Error & Offline:** Non-blocking `adw::Banner` with actionable buttons (`Retry` / `Report Issue` / `Dismiss`) alongside readable plain-English summary; never masks working tabs. Failed Preferences writes/imports surface an in-dialog error banner without discarding inputs.
5. **Permission Denied & Reboot Required:** Explicit banners in plain language with non-blocking dismissal or guidance.
6. **Success:** Transient `adw::Toast` via `adw::ToastOverlay` upon completed installations/updates/removals, auto-refreshing `Installed`/`Updates`/`Sources` views.
7. **Busy Lock Conflict:** Controls sharing a contended lock (`NativeSystem`, `FlatpakUser`, per-target `AppImageTarget`/`TarballTarget`) disable individually with tooltip reason while non-conflicting controls remain usable.
8. **Edge Content:** Long `10k+`-item result sets paginate at `100` rows per page (`Previous` / `Next`) across Browse, Installed, and Updates; expandable `adw::ExpanderRow` entries show description/license/homepage metadata without clipping row buttons, and Updates notes hidden `updates.ignored` counts.
