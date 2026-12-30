//! Responsive 3-column and compact inline package expander row builders.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;

use super::{
    bind_row_action_button, can_load_icon_file, icon_frame, plain_row,
    resolve_full_color_theme_icon, verified_badge,
};
use crate::catalog::{
    AppStreamComponent, IconResolution, IconResolveQuery, resolve_package_icon_with,
};
use crate::model::{
    GuiModel, format_package_row_subtitle, format_package_source_subtext, source_icon_name,
    verification_badge_label, verification_detail_text,
};

/// Shared horizontal `SizeGroup`s aligning package row metadata and trailing tracks per group.
pub(super) struct PackageRowColumns {
    pub track: gtk::SizeGroup,
    pub center: gtk::SizeGroup,
    pub actions: gtk::SizeGroup,
}

impl PackageRowColumns {
    /// Allocates horizontal alignment groups for one `adw::PreferencesGroup`.
    pub(super) fn new() -> Self {
        Self {
            track: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            center: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            actions: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
        }
    }
}

/// Parameters for constructing a package expander row in Browse, Installed, or Updates.
pub(super) struct PackageRowSpec<'a> {
    pub pkg: &'a rpmx_core::adapter::PackageSummary,
    pub comp: Option<&'a AppStreamComponent>,
    pub icon_dirs: &'a [PathBuf],
    pub model: &'a GuiModel,
    pub columns: &'a PackageRowColumns,
    pub prefix: Option<&'a gtk::Widget>,
    pub suffix: &'a gtk::Widget,
    pub expanded: &'a HashSet<String>,
    pub scoped_dup_key: bool,
}

/// Builds a package [`adw::ExpanderRow`] using 3-column desktop alignment or compact inline subtext.
pub(super) fn build_package_expander_row(spec: &PackageRowSpec<'_>) -> adw::ExpanderRow {
    let pkg = spec.pkg;
    let display_name = spec.comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let raw_desc = pkg
        .summary
        .as_deref()
        .or_else(|| spec.comp.and_then(|c| c.summary.as_deref()));
    let desc_text = raw_desc.unwrap_or("No summary available");
    let compact = spec.model.is_package_row_compact();
    let subtitle = format_package_row_subtitle(
        pkg.version.as_deref(),
        &pkg.source,
        pkg.scope.as_deref(),
        raw_desc,
        compact,
    );
    let row = adw::ExpanderRow::builder()
        .use_markup(false)
        .title_lines(2)
        .subtitle_lines(2)
        .build();
    let key = package_row_widget_key(pkg, spec.scoped_dup_key);
    row.set_widget_name(&key);
    if spec.expanded.contains(&key) {
        row.set_expanded(true);
    }
    row.set_title(display_name);
    row.set_subtitle(&subtitle);
    if let Some(prefix_w) = spec.prefix {
        row.add_prefix(prefix_w);
    }
    let icon = package_icon_widget(&pkg.name, &pkg.source, spec.icon_dirs, spec.model, compact);
    row.add_prefix(&icon_frame(&icon));
    attach_row_trailing_columns(&row, spec, compact);
    if pkg.scope.as_deref() != Some("external") && verification_badge_label(pkg.verified).is_some()
    {
        attach_expander_title_badge(&row, &verified_badge());
    }
    append_package_detail_rows(&row, pkg, spec.comp, display_name, desc_text);
    row
}

fn build_center_subtext_column(row: &adw::ExpanderRow, spec: &PackageRowSpec<'_>) -> gtk::Box {
    let subtext = format_package_source_subtext(&spec.pkg.source, spec.pkg.scope.as_deref());
    let subtext_lbl = gtk::Label::builder()
        .css_classes(["rpmx-row-subtext"])
        .label(&subtext)
        .xalign(0.5)
        .hexpand(false)
        .halign(gtk::Align::Fill)
        .single_line_mode(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .use_markup(false)
        .build();
    subtext_lbl.set_widget_name("pkg-row-subtext");
    row.upcast_ref::<gtk::Widget>()
        .update_relation(&[gtk::accessible::Relation::DescribedBy(&[
            subtext_lbl.upcast_ref()
        ])]);

    let center_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["rpmx-row-center-col"])
        .homogeneous(true)
        .hexpand(false)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .build();
    center_col.append(&subtext_lbl);
    spec.columns.center.add_widget(&center_col);
    center_col
}

fn attach_row_trailing_columns(row: &adw::ExpanderRow, spec: &PackageRowSpec<'_>, compact: bool) {
    if compact {
        row.add_suffix(spec.suffix);
        return;
    }
    let center_col = build_center_subtext_column(row, spec);
    let action_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["rpmx-row-action-col"])
        .homogeneous(false)
        .hexpand(true)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    spec.suffix.set_hexpand(true);
    spec.suffix.set_halign(gtk::Align::End);
    action_col.append(spec.suffix);
    spec.columns.actions.add_widget(&action_col);

    let trailing_track = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["rpmx-row-trailing-track"])
        .spacing(16)
        .hexpand(false)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    trailing_track.append(&center_col);
    trailing_track.append(&action_col);
    spec.columns.track.add_widget(&trailing_track);
    row.add_suffix(&trailing_track);
}

fn add_selectable_detail_row(
    expander: &adw::ExpanderRow,
    title: &str,
    subtitle: &str,
) -> adw::ActionRow {
    let detail = plain_row(title, Some(subtitle));
    detail.set_title_selectable(true);
    detail.set_subtitle_selectable(true);
    expander.add_row(&detail);
    detail
}

fn append_package_detail_rows(
    row: &adw::ExpanderRow,
    pkg: &rpmx_core::adapter::PackageSummary,
    comp: Option<&AppStreamComponent>,
    display_name: &str,
    desc_text: &str,
) {
    let id_subtitle = pkg.scope.as_deref().map_or_else(
        || format!("{} ({})", pkg.name, pkg.source),
        |sc| format!("{} ({} • {sc})", pkg.name, pkg.source),
    );
    add_selectable_detail_row(row, "Identifier & Source", &id_subtitle);
    let verif_row =
        add_selectable_detail_row(row, "Verification", verification_detail_text(pkg.verified));
    if verification_badge_label(pkg.verified).is_some() {
        verif_row.add_suffix(&verified_badge());
    }
    add_selectable_detail_row(row, "Description", desc_text);
    if let Some(c) = comp {
        append_comp_detail_rows(row, c, display_name);
    }
}

fn append_comp_detail_rows(row: &adw::ExpanderRow, comp: &AppStreamComponent, display_name: &str) {
    if let Some(ref lic) = comp.license {
        add_selectable_detail_row(row, "License", lic);
    }
    if !comp.categories.is_empty() {
        add_selectable_detail_row(row, "Categories", &comp.categories.join(", "));
    }
    if let Some(ref url) = comp.homepage {
        let link_row = plain_row("Homepage", Some(url));
        link_row.set_subtitle_selectable(true);
        if url.starts_with("https://") {
            let link_btn = gtk::LinkButton::with_label(url, "Website");
            link_btn.set_valign(gtk::Align::Center);
            bind_row_action_button(
                &link_row,
                &link_btn,
                &format!("Open {display_name} website"),
            );
        } else {
            link_row.set_title_selectable(true);
        }
        row.add_row(&link_row);
    }
}

fn package_row_widget_key(
    pkg: &rpmx_core::adapter::PackageSummary,
    scoped_dup_key: bool,
) -> String {
    if scoped_dup_key {
        let sc = pkg.scope.as_deref().unwrap_or("dup");
        format!("pkg-row::{}::{}::{sc}", pkg.source, pkg.name)
    } else {
        format!("pkg-row::{}::{}", pkg.source, pkg.name)
    }
}

fn load_cached_icon_image(path: &Path, fallback_source: &str) -> gtk::Image {
    let is_svg = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    if is_svg {
        if path.is_file() {
            return gtk::Image::from_file(path);
        }
        return gtk::Image::from_icon_name(resolve_source_row_icon(source_icon_name(
            fallback_source,
        )));
    }
    let Ok(tex) = gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(path)) else {
        return gtk::Image::from_icon_name(resolve_source_row_icon(source_icon_name(
            fallback_source,
        )));
    };
    gtk::Image::from_paintable(Some(&tex))
}

fn package_icon_widget(
    pkg_name: &str,
    source: &str,
    icon_dirs: &[PathBuf],
    model: &GuiModel,
    compact: bool,
) -> gtk::Image {
    let pixel_size = if compact { 24 } else { 32 };
    let display_theme = gtk::gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
    let resolved = resolve_package_icon_with(
        IconResolveQuery {
            catalog: model.catalog(),
            pkg_name,
            icon_dirs,
            config: model.config(),
            force_offline: model.is_effective_offline(),
        },
        can_load_icon_file,
        |name| resolve_full_color_theme_icon(display_theme.as_ref(), name, pixel_size),
    );
    let img = match resolved {
        IconResolution::CachedFile(path) => load_cached_icon_image(&path, source),
        IconResolution::ThemeIcon(name) => gtk::Image::from_icon_name(&name),
        IconResolution::FallbackIcon(_) | IconResolution::RemoteDownload(_) => {
            gtk::Image::from_icon_name(resolve_source_row_icon(source_icon_name(source)))
        }
    };
    img.set_pixel_size(pixel_size);
    img.set_valign(gtk::Align::Center);
    img
}

fn resolve_source_row_icon(primary: &str) -> &str {
    let Some(display) = gtk::gdk::Display::default() else {
        return primary;
    };
    let theme = gtk::IconTheme::for_display(&display);
    if theme.has_icon(primary) {
        return primary;
    }
    [
        "package-x-generic-symbolic",
        "system-software-install-symbolic",
    ]
    .into_iter()
    .find(|name| theme.has_icon(name))
    .unwrap_or("package-x-generic-symbolic")
}

fn find_title_label_in_box(title_box: &gtk::Box) -> Option<gtk::Label> {
    let mut ch = title_box.first_child();
    while let Some(c) = ch {
        if let Ok(lbl) = c.clone().downcast::<gtk::Label>()
            && lbl.has_css_class("title")
        {
            return Some(lbl);
        }
        ch = c.next_sibling();
    }
    None
}

fn find_expander_header_title_box_and_label(
    widget: &gtk::Widget,
) -> Option<(gtk::Box, gtk::Label)> {
    if let Ok(title_box) = widget.clone().downcast::<gtk::Box>()
        && title_box.has_css_class("title")
        && let Some(lbl) = find_title_label_in_box(&title_box)
    {
        return Some((title_box, lbl));
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if !c.is::<gtk::Revealer>()
            && let Some(found) = find_expander_header_title_box_and_label(&c)
        {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn attach_expander_title_badge(row: &adw::ExpanderRow, badge: &impl IsA<gtk::Widget>) {
    if let Some((title_box, title_lbl)) = find_expander_header_title_box_and_label(row.upcast_ref())
    {
        title_lbl.set_hexpand(false);
        title_lbl.set_halign(gtk::Align::Start);
        title_box.remove(&title_lbl);
        let hbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Center)
            .build();
        hbox.append(&title_lbl);
        hbox.append(badge);
        title_box.prepend(&hbox);
    }
}
