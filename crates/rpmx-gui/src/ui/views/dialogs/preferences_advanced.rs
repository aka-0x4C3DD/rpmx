//! Advanced Preferences page covering downloads, cache management, security, and profiles.

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::config::{DownloadAccelerator, RpmxConfig};
use rpmx_core::events::unix_now_secs;

use super::super::pages::{bind_row_action_button, set_button_a11y_label};
use super::{
    build_page_reset_row, configure_row_suffix_button, named_spin_row, new_named_combo_row,
    new_named_expander_row, new_named_preferences_group, new_named_preferences_page,
    set_row_a11y_description,
};
use crate::model::{
    clear_local_caches, format_bytes_human, measure_local_cache_bytes, read_updates_cache_timestamp,
};

#[derive(Clone)]
pub(super) struct AdvWidgets {
    pub(super) offline: adw::SwitchRow,
    pub(super) parallel: adw::SpinRow,
    pub(super) accel: adw::ComboRow,
    pub(super) icons: adw::SwitchRow,
    pub(super) ttl: adw::SpinRow,
    pub(super) timeout_secs: adw::SpinRow,
    pub(super) cache_row: adw::ActionRow,
    pub(super) clear_cache_btn: gtk::Button,
    pub(super) req_sha: adw::SwitchRow,
    pub(super) trust_repos: adw::SwitchRow,
    pub(super) backup: adw::SwitchRow,
    pub(super) max_bk: adw::SpinRow,
    pub(super) log_ret: adw::SpinRow,
    pub(super) log_verb: adw::SwitchRow,
}

struct SecurityExpanderWidgets {
    expander: adw::ExpanderRow,
    req_sha: adw::SwitchRow,
    trust_repos: adw::SwitchRow,
    backup: adw::SwitchRow,
    max_bk: adw::SpinRow,
    log_ret: adw::SpinRow,
    log_verb: adw::SwitchRow,
}

pub(super) struct AdvPageParts {
    pub(super) page: adw::PreferencesPage,
    pub(super) widgets: AdvWidgets,
    pub(super) reset_btn: gtk::Button,
    pub(super) export_btn: gtk::Button,
    pub(super) import_btn: gtk::Button,
}

fn build_cache_action_row(narrow: bool) -> (adw::ActionRow, gtk::Button) {
    let cache_row = adw::ActionRow::builder()
        .title("Local Metadata & Icon Cache")
        .subtitle(format_cache_subtitle())
        .use_markup(false)
        .build();
    cache_row.set_focusable(false);
    let clear_btn = gtk::Button::with_label("Clear Cache");
    clear_btn.add_css_class("rpmx-btn");
    clear_btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&clear_btn, narrow);
    sync_cache_row(&cache_row, &clear_btn);
    {
        let cr = cache_row.clone();
        clear_btn.connect_clicked(move |b| match clear_local_caches() {
            Ok(()) => {
                sync_cache_row(&cr, b);
                b.set_label("Cleared");
                set_button_a11y_label(b, "Local cache cleared", Some(cr.upcast_ref()));
                b.set_sensitive(false);
            }
            Err(err) => cr.set_subtitle(&err),
        });
    }
    bind_row_action_button(
        &cache_row,
        &clear_btn,
        "Clear local metadata and icon cache",
    );
    (cache_row, clear_btn)
}

fn build_network_cache_timeout_rows(
    cfg: &RpmxConfig,
) -> (adw::SwitchRow, adw::SpinRow, adw::SpinRow) {
    let icons = adw::SwitchRow::builder()
        .title("Allow Remote HTTPS Icon Downloads")
        .active(cfg.downloads.icons)
        .build();
    let ttl = named_spin_row(
        (
            "pref-cache-ttl",
            "Metadata Cache Lifetime (minutes)",
            None,
            "Configure local metadata cache lifetime in minutes",
        ),
        (0.0, 10080.0, 15.0),
        f64::from(cfg.cache_ttl_minutes),
    );
    let timeout_secs = named_spin_row(
        (
            "pref-command-timeout",
            "Command Timeout (seconds)",
            None,
            "Configure subprocess execution timeout in seconds",
        ),
        (5.0, 3600.0, 5.0),
        f64::from(cfg.network.timeout_secs),
    );
    (icons, ttl, timeout_secs)
}

fn build_network_download_rows(
    cfg: &RpmxConfig,
) -> (
    adw::SwitchRow,
    adw::SpinRow,
    adw::ComboRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SpinRow,
) {
    let offline = adw::SwitchRow::builder()
        .title("Offline Mode")
        .active(cfg.offline)
        .build();
    let parallel = named_spin_row(
        (
            "pref-parallel-downloads",
            "Parallel Downloads",
            None,
            "Configure maximum concurrent package downloads",
        ),
        (1.0, 20.0, 1.0),
        f64::from(cfg.downloads.parallel),
    );
    let accel = new_named_combo_row(
        "pref-download-accel",
        "Download Accelerator",
        None,
        &gtk::StringList::new(&["Automatic", "curl", "aria2c"]),
        match cfg.downloads.accelerator {
            DownloadAccelerator::Auto => 0,
            DownloadAccelerator::Curl => 1,
            DownloadAccelerator::Aria2c => 2,
        },
    );
    set_row_a11y_description(&accel, "Select archive download backend");
    let (icons, ttl, timeout_secs) = build_network_cache_timeout_rows(cfg);
    (offline, parallel, accel, icons, ttl, timeout_secs)
}

fn build_network_cache_group(
    cfg: &RpmxConfig,
    narrow: bool,
) -> (adw::PreferencesGroup, AdvWidgets) {
    let group = new_named_preferences_group(
        "pref-grp-network",
        Some("Network, Parallel Downloads, and Cache"),
        None,
    );
    let (offline, parallel, accel, icons, ttl, timeout_secs) = build_network_download_rows(cfg);
    let sec = build_security_expander(cfg);
    let (cache_row, clear_cache_btn) = build_cache_action_row(narrow);
    for row in [
        offline.upcast_ref::<gtk::Widget>(),
        parallel.upcast_ref(),
        accel.upcast_ref(),
        icons.upcast_ref(),
        ttl.upcast_ref(),
        timeout_secs.upcast_ref(),
        sec.expander.upcast_ref(),
        cache_row.upcast_ref(),
    ] {
        group.add(row);
    }
    let widgets = AdvWidgets {
        offline,
        parallel,
        accel,
        icons,
        ttl,
        timeout_secs,
        cache_row,
        clear_cache_btn,
        req_sha: sec.req_sha,
        trust_repos: sec.trust_repos,
        backup: sec.backup,
        max_bk: sec.max_bk,
        log_ret: sec.log_ret,
        log_verb: sec.log_verb,
    };
    (group, widgets)
}

pub(super) fn build_advanced_page(cfg: &RpmxConfig, narrow: bool) -> AdvPageParts {
    let page = new_named_preferences_page(
        "pref-page-advanced",
        "advanced",
        "Advanced",
        "preferences-system-symbolic",
    );
    let (group, widgets) = build_network_cache_group(cfg, narrow);
    page.add(&group);

    let (profile_group, export_btn, import_btn, reset_btn) = build_profile_group(narrow);
    page.add(&profile_group);

    AdvPageParts {
        page,
        widgets,
        reset_btn,
        export_btn,
        import_btn,
    }
}

pub(super) fn sync_cache_row(row: &adw::ActionRow, clear_btn: &gtk::Button) {
    row.set_subtitle(&format_cache_subtitle());
    clear_btn.set_label("Clear Cache");
    let narrow = clear_btn.has_css_class("rpmx-narrow-wrap");
    configure_row_suffix_button(clear_btn, narrow);
    set_button_a11y_label(
        clear_btn,
        "Clear local metadata and icon cache",
        Some(row.upcast_ref()),
    );
    let has_cache = measure_local_cache_bytes() > 0 || read_updates_cache_timestamp().is_some();
    clear_btn.set_sensitive(has_cache);
}

fn build_profile_action_row(
    title: &str,
    subtitle: &str,
    btn_label: &str,
    a11y: &str,
    narrow: bool,
) -> (adw::ActionRow, gtk::Button) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    let btn = gtk::Button::with_label(btn_label);
    btn.add_css_class("rpmx-btn");
    btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&btn, narrow);
    bind_row_action_button(&row, &btn, a11y);
    (row, btn)
}

fn build_profile_group(
    narrow: bool,
) -> (adw::PreferencesGroup, gtk::Button, gtk::Button, gtk::Button) {
    let profile_group =
        new_named_preferences_group("pref-grp-profile", Some("Configuration Profile"), None);

    let (export_row, export_btn) = build_profile_action_row(
        "Export Settings Profile",
        "Save preferences to a portable configuration file",
        "Export Config…",
        "Export configuration profile",
        narrow,
    );
    profile_group.add(&export_row);

    let (import_row, import_btn) = build_profile_action_row(
        "Import Settings Profile",
        "Restore preferences from a saved configuration file",
        "Import Config…",
        "Import configuration profile",
        narrow,
    );
    profile_group.add(&import_row);

    let (reset_row, reset) = build_page_reset_row(
        "Restore Advanced Defaults",
        "Reset Advanced to Defaults",
        narrow,
    );
    profile_group.add(&reset_row);
    (profile_group, export_btn, import_btn, reset)
}

fn build_security_policy_switches(
    cfg: &RpmxConfig,
) -> (
    adw::SwitchRow,
    adw::SwitchRow,
    adw::ActionRow,
    adw::SwitchRow,
) {
    let req_sha = adw::SwitchRow::builder()
        .title("Require SHA256 for Tarballs")
        .active(cfg.security.require_sha256)
        .build();
    let trust_repos = adw::SwitchRow::builder()
        .title("Confirm Third-Party Repos (COPR / OBS)")
        .active(cfg.security.confirm_third_party_repos)
        .build();
    let auto_snap = adw::ActionRow::builder()
        .title("Automatic Snapshots")
        .subtitle("Your distribution controls system snapshots. YAPA does not create additional snapshots.")
        .build();
    let backup = adw::SwitchRow::builder()
        .title("Back Up Before Removal or Replacement")
        .subtitle("Keep user-installed AppImages, tarballs and GitHub releases for rollback. Deleted app data is excluded.")
        .active(cfg.rollback.backup_on_overwrite)
        .build();
    (req_sha, trust_repos, auto_snap, backup)
}

fn build_rollback_and_log_rows(cfg: &RpmxConfig) -> (adw::SpinRow, adw::SpinRow, adw::SwitchRow) {
    let max_bk = named_spin_row(
        (
            "pref-max-backups",
            "Max Rollback Backups",
            None,
            "Configure maximum retained rollback backups",
        ),
        (0.0, 100.0, 1.0),
        f64::from(cfg.rollback.max_backups),
    );
    let log_ret = named_spin_row(
        (
            "pref-log-retention",
            "Diagnostic Log Retention",
            None,
            "Configure maximum retained rotated diagnostic logs",
        ),
        (0.0, 50.0, 1.0),
        f64::from(cfg.logs.retention),
    );
    let log_verb = adw::SwitchRow::builder()
        .title("Verbose Diagnostic Logs")
        .active(cfg.logs.verbose)
        .build();
    (max_bk, log_ret, log_verb)
}

fn build_security_expander(cfg: &RpmxConfig) -> SecurityExpanderWidgets {
    let exp = new_named_expander_row(
        "pref-security-expander",
        "Security, Rollback, and Diagnostics",
        "Trust prompts, SHA256 policy, backup retention, and redacted logs",
    );
    let (req_sha, trust_repos, auto_snap, backup) = build_security_policy_switches(cfg);
    let (max_bk, log_ret, log_verb) = build_rollback_and_log_rows(cfg);
    for row in [
        req_sha.upcast_ref::<gtk::Widget>(),
        trust_repos.upcast_ref(),
        auto_snap.upcast_ref(),
        backup.upcast_ref(),
        max_bk.upcast_ref(),
        log_ret.upcast_ref(),
        log_verb.upcast_ref(),
    ] {
        exp.add_row(row);
    }
    SecurityExpanderWidgets {
        expander: exp,
        req_sha,
        trust_repos,
        backup,
        max_bk,
        log_ret,
        log_verb,
    }
}

fn format_cache_subtitle() -> String {
    let bytes = format_bytes_human(measure_local_cache_bytes());
    let checked = match read_updates_cache_timestamp() {
        Some(ts) => {
            let mins = unix_now_secs().saturating_sub(ts) / 60;
            if mins == 0 {
                "Just now".to_owned()
            } else {
                format!("{mins} min ago")
            }
        }
        None => "Never".to_owned(),
    };
    format!("Cache size: {bytes} • Last updates check: {checked}")
}
