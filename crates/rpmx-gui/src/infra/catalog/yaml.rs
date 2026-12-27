//! DEP-11 `AppStream` YAML component stream parser.

use super::AppStreamComponent;
use super::icon_size_score;

/// Extracts `AppStream` components from a DEP-11 YAML document stream.
#[must_use]
pub fn parse_appstream_yaml(yaml: &str) -> Vec<AppStreamComponent> {
    let docs = split_yaml_docs(yaml);
    let mut media_base_url: Option<String> = None;
    let mut components = Vec::new();
    for doc_lines in docs {
        if let Some(updated) = extract_header_media_base_url(&doc_lines) {
            media_base_url = Some(updated);
        }
        if let Some(comp) = parse_yaml_component(&doc_lines, media_base_url.as_deref()) {
            components.push(comp);
        }
    }
    components
}

fn split_yaml_docs(yaml: &str) -> Vec<Vec<&str>> {
    let mut docs = Vec::new();
    let mut current = Vec::new();
    for line in yaml.lines() {
        let trimmed = line.trim();
        let is_sep = trimmed == "---" || trimmed.starts_with("--- ") || trimmed == "...";
        if is_sep {
            if !current.is_empty() {
                docs.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        docs.push(current);
    }
    docs
}

fn extract_header_media_base_url(doc_lines: &[&str]) -> Option<String> {
    for line in doc_lines {
        if line.starts_with("ID:") {
            return None;
        }
        if let Some(raw) = line.trim().strip_prefix("MediaBaseUrl:") {
            let candidate = unquote_yaml(raw.trim());
            if candidate.starts_with("https://") {
                return Some(candidate.trim_end_matches('/').to_owned());
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum TopSection {
    #[default]
    None,
    Packages,
    Name,
    Summary,
    Categories,
    Url,
    Launchable,
    Icon,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum IconSub {
    #[default]
    None,
    Cached,
    Remote,
}

#[derive(Default)]
struct YamlIconItem {
    is_remote: bool,
    value: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    scale: Option<u32>,
}

const TOP_SECTIONS: &[(&str, TopSection)] = &[
    ("Url", TopSection::Url),
    ("Launchable", TopSection::Launchable),
    ("Icon", TopSection::Icon),
];

const ICON_SUBS: &[(&str, IconSub)] = &[
    ("cached", IconSub::Cached),
    ("remote", IconSub::Remote),
    ("local", IconSub::None),
];

#[derive(Default)]
struct YamlComponentAcc<'a> {
    media_base_url: Option<&'a str>,
    id: Option<String>,
    pkgname: Option<String>,
    name: Option<String>,
    name_rank: u8,
    summary: Option<String>,
    summary_rank: u8,
    stock_icon: Option<String>,
    cached_icon: Option<String>,
    cached_score: u32,
    remote_icon: Option<String>,
    remote_score: u32,
    categories: Vec<String>,
    homepage: Option<String>,
    license: Option<String>,
    launchables: Vec<String>,
    top: TopSection,
    icon_sub: IconSub,
    launchable_desktop: bool,
    pending_icon: Option<YamlIconItem>,
}

impl<'a> YamlComponentAcc<'a> {
    fn new(media_base_url: Option<&'a str>) -> Self {
        Self {
            media_base_url,
            ..Self::default()
        }
    }

    fn flush_pending_icon(&mut self) {
        let Some(item) = self.pending_icon.take() else {
            return;
        };
        let Some(val) = item.value.filter(|v| !v.is_empty()) else {
            return;
        };
        let score = icon_size_score(item.width, item.height, item.scale);
        if item.is_remote {
            self.record_remote_icon(&val, score);
        } else if score > self.cached_score {
            self.cached_score = score;
            self.cached_icon = Some(val);
        }
    }

    fn record_remote_icon(&mut self, val: &str, score: u32) {
        if score <= self.remote_score {
            return;
        }
        if let Some(url) = resolve_remote_icon_url(val, self.media_base_url) {
            self.remote_score = score;
            self.remote_icon = Some(url);
        }
    }

    fn push_unique_string(target: &mut Vec<String>, value: String) {
        if !value.is_empty() && !target.contains(&value) {
            target.push(value);
        }
    }

    fn apply_localized_line(slot: &mut Option<String>, best_rank: &mut u8, line: &str) {
        let Some((lang, raw_val)) = line.split_once(':') else {
            return;
        };
        let rank = yaml_locale_rank(lang.trim());
        let val = unquote_yaml(raw_val.trim());
        if !val.is_empty() && rank > *best_rank {
            *slot = Some(val);
            *best_rank = rank;
        }
    }

    fn handle_top_line(&mut self, trimmed: &str) {
        self.flush_pending_icon();
        self.icon_sub = IconSub::None;
        self.launchable_desktop = false;
        self.top = TopSection::None;

        let Some((key, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        let key = key.trim();
        let val = raw_val.trim();
        if let Some(&(_, section)) = TOP_SECTIONS.iter().find(|&&(k, _)| k == key) {
            self.top = section;
            return;
        }
        self.apply_top_key(key, val);
    }

    fn apply_top_key(&mut self, key: &str, val: &str) {
        match key {
            "Packages" => self.handle_top_packages(val),
            "Categories" => self.handle_top_categories(val),
            "Name" => {
                self.top =
                    apply_top_localized(&mut self.name, &mut self.name_rank, val, TopSection::Name);
            }
            "Summary" => {
                self.top = apply_top_localized(
                    &mut self.summary,
                    &mut self.summary_rank,
                    val,
                    TopSection::Summary,
                );
            }
            _ => self.apply_top_scalar(key, val),
        }
    }

    fn apply_top_scalar(&mut self, key: &str, val: &str) {
        if val.is_empty() {
            return;
        }
        match key {
            "ID" => self.id = Some(unquote_yaml(val)),
            "Package" => self.pkgname = Some(unquote_yaml(val)),
            "ProjectLicense" | "License" => self.license = Some(unquote_yaml(val)),
            _ => {}
        }
    }

    fn handle_top_packages(&mut self, val: &str) {
        if let Some(first) = parse_inline_yaml_list(val).into_iter().next() {
            self.pkgname = Some(first);
        } else {
            self.top = TopSection::Packages;
        }
    }

    fn handle_top_categories(&mut self, val: &str) {
        let inline = parse_inline_yaml_list(val);
        if inline.is_empty() && val.is_empty() {
            self.top = TopSection::Categories;
            return;
        }
        for cat in inline {
            Self::push_unique_string(&mut self.categories, cat);
        }
    }

    fn handle_nested_line(&mut self, trimmed: &str) {
        match self.top {
            TopSection::Packages
            | TopSection::Categories
            | TopSection::Name
            | TopSection::Summary => {
                self.handle_nested_list_or_locale(trimmed);
            }
            TopSection::Url => self.handle_url_line(trimmed),
            TopSection::Launchable => self.handle_launchable_line(trimmed),
            TopSection::Icon => self.handle_icon_line(trimmed),
            TopSection::None => {}
        }
    }

    fn handle_nested_list_or_locale(&mut self, trimmed: &str) {
        match self.top {
            TopSection::Packages => self.handle_nested_package_item(trimmed),
            TopSection::Categories => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    Self::push_unique_string(&mut self.categories, unquote_yaml(item.trim()));
                }
            }
            TopSection::Name => {
                Self::apply_localized_line(&mut self.name, &mut self.name_rank, trimmed);
            }
            TopSection::Summary => {
                Self::apply_localized_line(&mut self.summary, &mut self.summary_rank, trimmed);
            }
            _ => {}
        }
    }

    fn handle_nested_package_item(&mut self, trimmed: &str) {
        if let Some(item) = trimmed.strip_prefix("- ")
            && self.pkgname.is_none()
        {
            let pkg = unquote_yaml(item.trim());
            if !pkg.is_empty() {
                self.pkgname = Some(pkg);
            }
        }
    }

    fn handle_url_line(&mut self, trimmed: &str) {
        if let Some((k, raw_val)) = trimmed.split_once(':')
            && k.trim() == "homepage"
        {
            let url = unquote_yaml(raw_val.trim());
            if url.starts_with("https://") || url.starts_with("http://") {
                self.homepage = Some(url);
            }
        }
    }

    fn handle_launchable_line(&mut self, trimmed: &str) {
        if let Some(item) = trimmed.strip_prefix("- ") {
            if self.launchable_desktop {
                Self::push_unique_string(&mut self.launchables, unquote_yaml(item.trim()));
            }
            return;
        }
        let Some((k, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        if k.trim() == "desktop-id" {
            self.launchable_desktop = true;
            for item in parse_inline_yaml_list(raw_val.trim()) {
                Self::push_unique_string(&mut self.launchables, item);
            }
        } else {
            self.launchable_desktop = false;
        }
    }

    fn handle_icon_line(&mut self, trimmed: &str) {
        if let Some(item_rest) = trimmed.strip_prefix("- ") {
            self.start_icon_item(item_rest);
            return;
        }
        let Some((k, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        let key = k.trim();
        let val = raw_val.trim();
        if key == "stock" {
            self.apply_stock_icon(val);
        } else if let Some(&(_, sub)) = ICON_SUBS.iter().find(|&&(name, _)| name == key) {
            self.flush_pending_icon();
            self.icon_sub = sub;
        } else if let Some(ref mut item) = self.pending_icon {
            apply_yaml_icon_kv(item, trimmed);
        }
    }

    fn start_icon_item(&mut self, item_rest: &str) {
        self.flush_pending_icon();
        if self.icon_sub == IconSub::None {
            return;
        }
        let mut item = YamlIconItem {
            is_remote: self.icon_sub == IconSub::Remote,
            ..YamlIconItem::default()
        };
        apply_yaml_icon_kv(&mut item, item_rest.trim());
        self.pending_icon = Some(item);
    }

    fn apply_stock_icon(&mut self, val: &str) {
        self.flush_pending_icon();
        self.icon_sub = IconSub::None;
        let s = unquote_yaml(val);
        if !s.is_empty() {
            self.stock_icon = Some(s);
        }
    }

    fn finish(mut self) -> Option<AppStreamComponent> {
        self.flush_pending_icon();
        let id = self.id.filter(|s| !s.is_empty())?;
        let name = self.name.unwrap_or_else(|| id.clone());
        Some(AppStreamComponent {
            id,
            pkgname: self.pkgname,
            name,
            summary: self.summary,
            stock_icon: self.stock_icon,
            cached_icon: self.cached_icon,
            remote_icon: self.remote_icon,
            categories: self.categories,
            homepage: self.homepage,
            license: self.license,
            launchables: self.launchables,
        })
    }
}

fn resolve_remote_icon_url(val: &str, media_base_url: Option<&str>) -> Option<String> {
    let full_url = if val.starts_with("https://") || val.starts_with("http://") {
        val.to_owned()
    } else {
        let base = media_base_url?;
        format!("{base}/{}", val.trim_start_matches('/'))
    };
    full_url.starts_with("https://").then_some(full_url)
}

fn apply_top_localized(
    slot: &mut Option<String>,
    rank: &mut u8,
    val: &str,
    section: TopSection,
) -> TopSection {
    if val.is_empty() {
        return section;
    }
    *slot = Some(unquote_yaml(val));
    *rank = 3;
    TopSection::None
}

fn parse_yaml_component(
    lines: &[&str],
    media_base_url: Option<&str>,
) -> Option<AppStreamComponent> {
    let mut acc = YamlComponentAcc::new(media_base_url);
    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        if indent == 0 {
            acc.handle_top_line(trimmed);
        } else {
            acc.handle_nested_line(trimmed);
        }
    }
    acc.finish()
}

fn apply_yaml_icon_kv(item: &mut YamlIconItem, line: &str) {
    let Some((k, raw_val)) = line.split_once(':') else {
        return;
    };
    let key = k.trim();
    let val = unquote_yaml(raw_val.trim());
    let val_key = if item.is_remote { "url" } else { "name" };
    if key == val_key {
        item.value = Some(val);
        return;
    }
    match key {
        "width" => item.width = val.parse::<u32>().ok(),
        "height" => item.height = val.parse::<u32>().ok(),
        "scale" => item.scale = val.parse::<u32>().ok(),
        _ => {}
    }
}

fn yaml_locale_rank(lang: &str) -> u8 {
    if lang == "C" {
        3
    } else if lang == "en" || lang.starts_with("en_") || lang.starts_with("en-") {
        2
    } else {
        1
    }
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    trimmed.to_owned()
}

fn parse_inline_yaml_list(val: &str) -> Vec<String> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    inner
        .split(',')
        .map(unquote_yaml)
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_yaml_docs_and_icon_kv_handle_separators_and_scales() {
        assert_eq!(
            split_yaml_docs("ID: a\n...\nID: b\n--- # tagged\nID: c\n").len(),
            3
        );
        let mut remote = YamlIconItem {
            is_remote: true,
            ..YamlIconItem::default()
        };
        apply_yaml_icon_kv(&mut remote, "name: ignored.png");
        apply_yaml_icon_kv(&mut remote, "url: 'https://cdn.example.org/a.png'");
        apply_yaml_icon_kv(&mut remote, "width: 64");
        apply_yaml_icon_kv(&mut remote, "height: 48");
        apply_yaml_icon_kv(&mut remote, "scale: 2");
        assert_eq!(
            remote.value.as_deref(),
            Some("https://cdn.example.org/a.png")
        );
        assert_eq!(
            (remote.width, remote.height, remote.scale),
            (Some(64), Some(48), Some(2))
        );
    }

    #[test]
    fn yaml_locale_rank_ranks_c_english_and_fallback() {
        assert_eq!(yaml_locale_rank("C"), 3);
        assert_eq!(yaml_locale_rank("en"), 2);
        assert_eq!(yaml_locale_rank("en_US"), 2);
        assert_eq!(yaml_locale_rank("en-GB"), 2);
        assert_eq!(yaml_locale_rank("fr"), 1);
    }
}
