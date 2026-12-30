# YAPA UI Design System (`DESIGN.md`)

**YAPA — Yet Another Package management Application** (`io.github.aka_0x4C3DD.rpmx`) is a native **Relm4 `0.11` + GTK4 / Libadwaita (`gnome_48`)** desktop application acting solely as a visual control and monitoring shell over the headless `rpmx` CLI, paired with a static minimalist vector application icon ([`assets/app/icon.svg`](../../assets/app/icon.svg)).

---

## 1. Jobs Map

Every screen and dialog exists for one mapped user job:

| User Job | Screen / Surface | Screen's One Question | Primary Action |
|---|---|---|---|
| Check host OS compatibility, mirror governance, & update status | **Dashboard** | Is this Fedora/openSUSE system healthy and up to date? | **Check Updates** / **System Upgrade** |
| Find & install software across repos/Flatpak/binaries | **Browse & Search** | Which package/source matches what I want to run? | **Install** (with 2-step COPR/OBS trust when enabled) |
| Inspect & remove installed software across all sources | **Installed** | What did I install, what came from external/base layers, and how do I remove safely? | `User-Installed` / `Apps` / `All Packages` chips, opt-in `Select` batch removal, `Clean Unused`, `Manage with YAPA`, & `Advanced -> Base Overrides` |
| Review pending updates cleanly | **Updates** | What has updates waiting, and which should update now? | Inline filter/sort + **Update All** / **Update** (or **Ignore**) |
| Inspect, add, toggle, remove & prioritize package sources | **Sources** | Which repositories/remotes are active and in what priority order? | **Add Source** (validated) / **Move Up** / **Move Down** / **Enable** / **Disable** / **Remove** |
| Track running/queued tasks & cancel safely | **Progress Pill -> Task Centre** | What is running right now and can it be cancelled safely? | **Cancel** (disabled cleanly during commit stages) |
| Inspect operation history, revert changes, & export scrubbed diagnostics | **Activity & History** | What happened recently and which transactions can roll back or export safely? | **Roll Back** (two-phase confirmation) / **Diagnostics & Feedback** |
| Confirm scope/checksum/drift before any mutation commits | **Review Transaction Sheet** | Exactly what will change on my system before proceeding? | **Apply** (exact path/cascade summary, read-only `adopt` & Trash default notices, pending-reboot warning) |
| Configure sources, scopes, updates, appearance, parallel downloads & security | **Preferences Dialog** (`4 pages`) | How should YAPA behave across `config.toml` settings? | Instant-apply HIG controls (validated text **Apply**, **Export/Import**, in-page **Reset**) |
| Send redacted bug report / feedback without silent telemetry | **Report Issue / Send Feedback** (via **Diagnostics & Feedback** on Activity) | What info gets shared when I open GitHub? | **Copy Redacted Bundle** / **Save Redacted Bundle…** / **Open on GitHub** |

---

## 2. Visual System & Tokens

YAPA uses GNOME Libadwaita (`gnome_48`) semantic platform colors plus a two-layer token/kit stylesheet architecture ([crates/rpmx-gui/src/ui/theme/themes.rs](../../crates/rpmx-gui/src/ui/theme/themes.rs)). Raw color literals are forbidden inside screen builders (`pages.rs`, `dialogs.rs`, `mod.rs`); only `themes.rs` (`render_token_css`) computes `@define-color` tokens (`@rpmx_accent`, `@rpmx_hero_top`, `@rpmx_hero_bottom`, `@rpmx_hero_border`, `@rpmx_sidebar_bg`, `@rpmx_header_bg`, `@rpmx_card_tint`, `@rpmx_src_*`, `@rpmx_status_*`, `@rpmx_terminal_*`), adapting against `@card_bg_color`, `@window_bg_color`, `@view_bg_color`, and `@window_fg_color` so Light and Dark modes stay high-contrast even when host GTK themes customize base colors. When `ui.theme` is `system` without a custom `ui.accent_color`, `ThemeCssController` defers strictly to host GTK4/Libadwaita accent, surface, and icon theme tokens without injecting overrides.

- **Configurable Themes & Surfaces (`[ui]`):**
  - `ui.theme`: `system` (default: follows host GTK4/Libadwaita theme & icon theme), `distro` (Fedora Cobalt / openSUSE Sage), `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, `graphite`.
  - `ui.surface`: `subtle` (default soft tonal wash) or `vivid` (richer tinted hero gradient, sidebar wash, and hairline card borders via `.rpmx-vivid`).
  - `ui.accent_color`: optional `#RRGGBB` override with luminance-checked contrast foreground (`@rpmx_accent_fg`).
- **Surfaces & Borders:**
  - Sidebar Header Brand Mark (`.rpmx-brand-badge`): `24px` full-color vector rendering of the static minimalist [`assets/app/icon.svg`](../../assets/app/icon.svg) (`#111a2b` squircle container, `#2973d6` Cobalt / `#1f9460` Emerald / `#3a98b2` teal isometric facets, bold white `Y` monogram) in a transparent, paddingless container beside `YAPA` (`AccessibleRole::Presentation`), alongside `APP_ID` (`io.github.aka_0x4C3DD.rpmx`) `hicolor` icon staging for window/dock and `AdwAboutDialog` icons.
  - Dashboard Hero Card (`.rpmx-hero-card`): `12px` container with soft gradient wash, host OS logo emblem (`.rpmx-hero-emblem`, preferring host icon theme -> bundled Fedora/openSUSE SVG -> generic fallback), status badges, and single-line desktop CTA bar.
  - Connected 4-Metric Stat Strip (`.rpmx-stat-strip`): single bordered panel of clickable `Installed` / `Updates` / `Sources` / `Rollbacks` cells with tabular `.numeric` counts.
  - Terminal Log Inset (`.rpmx-terminal-card`): border-framed `@rpmx_terminal_bg` container for redacted activity logs.
- **Geometry & Pill Law:**
  - Interactive controls (`.rpmx-btn`, `.rpmx-pill` progress bar button, `.rpmx-category-card`, `.rpmx-stat-cell`): `8px` corners (`border-radius: 8px`).
  - Non-interactive metadata badges (`.rpmx-pill-tag`, `.rpmx-nav-badge`, `.rpmx-src-*`, `.rpmx-status-*`, `.rpmx-rank-pill`): compact `999px` pills with consistent `font-weight: 500` across states and distinct semantic source hues (`Native`, `Flatpak`, `COPR`, `OBS`, `AppImage`, `Tarball`, `Cargo`, `GitHub`). Verified packages display a compact verified symbol (`.rpmx-verified-badge`) directly beside the package name with hover tooltip and accessible description (replacing the former `"Verified"` pill and `"Verified • "` subtitle text).
- **Typography & Plain-English Copy:**
  - Use plain words for users (`Waiting for approval`, `Restart required`, `Matches in package files`); never expose internal enum variants (`AwaitingAuthorization`), raw SQLite row IDs (`h.id`), or CLI flags (`--provides`) as primary button labels.
  - Set `use_markup(false)` on all `adw::ActionRow`/`adw::ExpanderRow` titles/subtitles backed by untrusted package names, summaries, or paths so `&` / `<` characters render verbatim.
  - Same `font-weight` across healthy and warning/error tags; searched, installed, and update rows resolve full-color app icons from local AppStream caches, `.desktop` `Icon=` entries, non-symbolic system icon themes, and on-demand remote icon caching, falling back to distinct per-source GNOME symbolic icons inside `.rpmx-icon-frame` only for headless/CLI packages.
- **3-Column Desktop Package Row & Responsive Collapse ([`package_row.rs`](../../crates/rpmx-gui/src/ui/views/package_row.rs), [`row_format.rs`](../../crates/rpmx-gui/src/state/row_format.rs), [`themes.rs`](../../crates/rpmx-gui/src/ui/theme/themes.rs)):**
  - **Browse**, **Installed**, and **Updates** build `adw::ExpanderRow` entries via `build_package_expander_row` and per-`adw::PreferencesGroup` `PackageRowColumns` (`center_group` and `track_group` horizontal `gtk::SizeGroup`s).
  - **Desktop (`>= 600sp`):** Left track holds optional batch `CheckButton`, `32px` icon (`icon_frame`), title (+ inline `.rpmx-verified-badge` when verified), and collapsed subtitle formatted by `format_package_row_subtitle` joining only present `version` and `summary` segments with `" · "` (never fabricating `"latest"` or `"No summary available"` placeholders in collapsed subtitles). The right trailing track (`.rpmx-row-trailing-track`, `min-width: 24em`, `hexpand(false)`) aligns two right columns inside `SizeGroup`: a centered plain-text provider/scope subtext column (`.rpmx-row-center-col` `min-width: 8.5em`, `hexpand(false)`, `.rpmx-row-subtext` via `format_package_source_subtext`, e.g. `"Native"`, `"Flatpak · User"`, `"AppImage · External"`, `"Native · Base Image"`, linked via `AccessibleRelation::DescribedBy`) and a right-aligned action column (`.rpmx-row-action-col`).
  - **Medium (`< 760sp`):** `adw::Breakpoint` at `760sp` toggles `.rpmx-row-medium` on `main_col`, tightening `.rpmx-row-trailing-track` `min-width` to `19.5em` while preserving aligned 3-column geometry.
  - **Compact (`< 600sp` or collapsed sidebar):** `adw::Breakpoint` at `600sp` switches `is_package_row_compact()` to compact inline mode: shrinks row icons to `24px`, drops the multi-column `.rpmx-row-trailing-track`, and folds provider + normalized scope inline into `format_package_row_subtitle` (`version · Provider · Scope · description`, still omitting missing fields cleanly). Expanded child rows expose selectable `Identifier & Source`, `Verification`, `Description`, plus optional `License`, `Categories`, and `Homepage`.
- **`Installed` Lifecycle Surfaces ([`installed_page.rs`](../../crates/rpmx-gui/src/ui/views/installed_page.rs), [`installed_batch.rs`](../../crates/rpmx-gui/src/ui/views/installed_batch.rs), [`ostree_overrides_view.rs`](../../crates/rpmx-gui/src/ui/views/ostree_overrides_view.rs), [`confirmation.rs`](../../crates/rpmx-gui/src/ui/views/dialogs/confirmation.rs)):**
  - **Filter Chips (`InstalledFilterChip`):** Defaults to `User-Installed` (explicitly user-installed native RPMs plus all user-scoped sources, hiding `scope: Some("base")`), alongside `Apps` (graphical/AppStream/user-app packages) and `All Packages` (all packages including system libraries and base layers), using a `.linked` bar on desktop and `adw::WrapBox` in compact mode.
  - **Header Controls & Opt-In `Select` Batch Bar:** Header exposes `Clean Unused` (two-phase `rpmx cleanup`), `Select` toggle (`installed-select-toggle`, off by default), and `Refresh`. When `Select` is active, eligible rows add prefix checkboxes (`installed-select::<source>::<name>::<scope>`), while `External`, `Base Image`, and `Protected` rows display disabled checkboxes with explanatory tooltips/a11y descriptions; the contextual `installed-batch-bar` shows selection count and `Remove Selected (N)` (`destructive-action` pill).
  - **Role-Specific Row Actions (`InstalledRowRole`):** `Standard` -> `Remove`; `ExternalAppImage` (`External`) -> suggested-action `Manage with YAPA` (invoking `rpmx adopt`); `BaseImage` -> disabled `Base Image` button directing users to `Advanced -> Base Overrides`; `ProtectedSystem` -> disabled `Protected` button explaining critical system package protection.
  - **Confirmation Notices & `Advanced -> Base Overrides`:** Confirmation sheet renders `confirm-adopt-notice` (`Keep Files in Place (Read-Only Adoption)`) on `adopt`, `confirm-trash-default-notice` (`Moves to Trash by Default`, preserving user data/config unless opt-in removal is toggled) on AppImage `remove`, and `confirm-pending-reboot-warning` when an immutable reboot is already pending. On `rpm-ostree` hosts, the collapsible `Advanced -> Base Overrides` group (`ostree-base-overrides-expander`) surfaces pending staged deployment warnings, rollback guidance (`Rollback ready` tag), layered package lists, active base removals/replacements with per-item `Reset`, and validated `Override Remove`, `Override Replace` (with `.rpm` file picker), and `Reset Override` controls.

---

## 3. Responsive Layout & Accessibility Floor

- **Reflow Floor (`320px` -> `1920px+`):**
  - Sidebar auto-collapses into a mobile drawer sheet below `720sp` via `adw::Breakpoint`.
  - Multi-button horizontal groups and tag clusters keep action button labels on a single line at standard desktop width and use `adw::WrapBox` / `gtk::FlowBox` so controls and pills wrap/shrink gracefully without clipping or forcing horizontal scrolling down to `320px` width.
  - Main page lists sit inside `adw::PreferencesGroup` containers so content stays constrained and scannable on `1920px+` displays instead of stretching edge-to-edge.
- **Keyboard & Assistive Technology (`ui-a11y`):**
  - Icon-only HeaderBar controls and the bottom Task Centre pill define explicit `AccessibleProperty::Label` metadata alongside tooltips.
  - Keyboard shortcuts: `Ctrl+F` focuses Search, `Alt+1`–`Alt+6` switches section tabs, `Ctrl+O` opens a local package, `Ctrl+,` opens Preferences, `Ctrl+?` / `Ctrl+Shift+/` opens the Libadwaita `adw::Dialog` Keyboard Shortcuts sheet, `F5` / `Ctrl+R` refreshes the active view, `Ctrl+Q` quits, and `Escape` closes active dialogs cleanly.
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
