# rpmX UI Design System (`DESIGN.md`)

`rpmX` (`io.github.aka_0x4C3DD.rpmx`) is a native **Relm4 `0.11` + GTK4 / Libadwaita (`gnome_48`)** desktop application acting solely as a visual control and monitoring shell over the headless `rpmx` CLI.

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
| Inspect operation history & export scrubbed bug diagnostics | **Activity & History** | What happened recently and how do I report an issue safely? | **Export Diagnostics** |
| Confirm scope/checksum/drift before any mutation commits | **Review Transaction Sheet** | Exactly what will change on my system before proceeding? | **Apply** (or **Cancel**) |
| Configure sources, scopes, updates, appearance, parallel downloads & security | **Preferences Dialog** (`3 pages`) | How should `rpmX` behave across `config.toml` settings? | Instant-apply HIG controls (validated text **Apply**, **Export/Import**, in-page **Reset**) |
| Send redacted bug report / feedback without silent telemetry | **Report Issue / Send Feedback** | What info gets shared when I open GitHub? | **Export Redacted Logs** / **Open on GitHub** |

---

## 2. Visual System & Tokens

`rpmX` uses GNOME Libadwaita (`gnome_48`) semantic platform colors so Light and Dark themes follow the user's desktop environment natively. Raw color literals are forbidden inside screen builders ([crates/rpmx-gui/src/ui/](crates/rpmx-gui/src/ui/)).

- **Surfaces & Borders (Libadwaita semantic tokens):**
  - Window backdrop: `@window_bg_color` (`@window_fg_color` text)
  - Card / PreferencesGroup / Pill surface: `@card_bg_color` with `1px solid @borders`
  - Header / banner / destructive / suggested accents: standard `adw` semantic classes (`suggested-action`, `destructive-action`, `dim-label`, `error`, `warning`, `success`)
- **Geometry & Corner Radius Law:**
  - App buttons (`.rpmx-btn`) and bottom progress pill (`.rpmx-pill`): uniform `8px` border radius (`border-radius: 8px`).
  - Tags stay compact rounded pills; buttons never use full-pill corners inside app forms.
- **Typography & Plain-English Copy:**
  - Use plain words for users (`Waiting for approval`, `Restart required`, `Matches in package files`); never expose internal enum variants (`AwaitingAuthorization`), raw SQLite row IDs (`h.id`), or CLI flags (`--provides`) as primary button labels.
  - Set `use_markup(false)` on all `adw::ActionRow` titles/subtitles backed by untrusted package names, summaries, or paths so `&` / `<` characters render verbatim.
  - Font weight never replaces status wording/icons; healthy idle screens use neutral styling, reserving accent/status colors strictly for active CTAs and real warnings/errors.

---

## 3. Responsive Layout & Accessibility Floor

- **Reflow Floor (`320px` -> `1920px+`):**
  - Sidebar auto-collapses into a mobile drawer sheet below `720sp` via `adw::Breakpoint`.
  - Multi-button horizontal groups (e.g., Dashboard Quick Actions) use wrapping layout (`gtk::FlowBox`) so controls never clip or force horizontal scrolling at `320px` width.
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
