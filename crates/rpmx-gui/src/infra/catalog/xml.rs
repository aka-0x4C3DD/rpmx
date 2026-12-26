//! Streaming-slice `AppStream` XML component parser.

use std::ops::ControlFlow;

use super::AppStreamComponent;
use super::icon_size_score;

/// Extracts `<component>` metadata entries from uncompressed `AppStream` XML safely.
#[must_use]
pub fn parse_appstream_xml(xml: &str) -> Vec<AppStreamComponent> {
    let mut components = Vec::new();
    scan_xml_tags(xml, "component", |_, block| {
        if let Some(comp) = parse_xml_component(block) {
            components.push(comp);
        }
        ControlFlow::Continue(())
    });
    components
}

fn parse_xml_component(block: &str) -> Option<AppStreamComponent> {
    let id = extract_first_tag_text(block, "id").unwrap_or_default();
    if id.is_empty() {
        return None;
    }
    let pkgname = extract_first_tag_text(block, "pkgname");
    let name = extract_first_tag_text(block, "name").unwrap_or_else(|| id.clone());
    let summary = extract_first_tag_text(block, "summary");
    let (stock_icon, cached_icon, remote_icon) = extract_icons(block);
    let categories = extract_all_tag_text(block, "category");
    let homepage = extract_homepage_url(block);
    let license = extract_first_tag_text(block, "project_license");
    let launchables = extract_desktop_launchables(block);
    Some(AppStreamComponent {
        id,
        pkgname,
        name,
        summary,
        stock_icon,
        cached_icon,
        remote_icon,
        categories,
        homepage,
        license,
        launchables,
    })
}

fn next_xml_element<'a>(mut cursor: &'a str, tag: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    while let Some(idx) = cursor.find(&open) {
        let after = &cursor[idx + open.len()..];
        let first_ch = after.chars().next()?;
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            if after.len() >= cursor.len() {
                return None;
            }
            cursor = after;
            continue;
        }
        let gt_idx = after.find('>')?;
        let attrs = &after[..gt_idx];
        let body = &after[gt_idx + 1..];
        let end_idx = body.find(&close)?;
        return Some((attrs, &body[..end_idx], &body[end_idx + close.len()..]));
    }
    None
}

fn scan_xml_tags<'a, F>(mut cursor: &'a str, tag: &str, mut on_elem: F)
where
    F: FnMut(&'a str, &'a str) -> ControlFlow<()>,
{
    while let Some((attrs, inner, rest)) = next_xml_element(cursor, tag) {
        let stuck = rest.len() >= cursor.len();
        if on_elem(attrs, inner).is_break() || stuck {
            break;
        }
        cursor = rest;
    }
}

fn extract_desktop_launchables(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    scan_xml_tags(block, "launchable", |attrs, raw| {
        let val = decode_basic_entities(raw.trim());
        let ty = extract_xml_attr(attrs, "type");
        if ty.as_deref() == Some("desktop-id")
            && !val.is_empty()
            && !out.iter().any(|existing: &String| existing == &val)
        {
            out.push(val);
        }
        ControlFlow::Continue(())
    });
    out
}

fn extract_xml_attr(attrs: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(idx) = attrs.find(&needle) {
            let after = &attrs[idx + needle.len()..];
            if let Some(end) = after.find(quote) {
                return Some(after[..end].trim().to_owned());
            }
        }
    }
    None
}

fn extract_first_tag_text(block: &str, tag: &str) -> Option<String> {
    let mut found = None;
    scan_xml_tags(block, tag, |attrs, raw| {
        if !attrs.contains("xml:lang=") {
            let text = decode_basic_entities(raw.trim());
            if !text.is_empty() {
                found = Some(text);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    found
}

#[derive(Default)]
struct XmlIconAcc {
    stock: Option<String>,
    cached: Option<String>,
    cached_score: u32,
    remote: Option<String>,
    remote_score: u32,
}

impl XmlIconAcc {
    fn record(&mut self, attrs: &str, val: String) {
        let icon_type = extract_xml_attr(attrs, "type");
        let width = extract_xml_attr(attrs, "width").and_then(|s| s.parse::<u32>().ok());
        let height = extract_xml_attr(attrs, "height").and_then(|s| s.parse::<u32>().ok());
        let scale = extract_xml_attr(attrs, "scale").and_then(|s| s.parse::<u32>().ok());
        let score = icon_size_score(width, height, scale);
        match icon_type.as_deref() {
            Some("stock") if self.stock.is_none() => self.stock = Some(val),
            Some("cached") if score > self.cached_score => {
                self.cached_score = score;
                self.cached = Some(val);
            }
            Some("remote") if score > self.remote_score => {
                self.remote_score = score;
                self.remote = Some(val);
            }
            _ => {}
        }
    }
}

fn extract_icons(block: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut acc = XmlIconAcc::default();
    scan_xml_tags(block, "icon", |attrs, raw| {
        let val = decode_basic_entities(raw.trim());
        if !val.is_empty() {
            acc.record(attrs, val);
        }
        ControlFlow::Continue(())
    });
    (acc.stock, acc.cached, acc.remote)
}

fn extract_all_tag_text(block: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    scan_xml_tags(block, tag, |_, raw| {
        let text = decode_basic_entities(raw.trim());
        if !text.is_empty() && !out.iter().any(|existing: &String| existing == &text) {
            out.push(text);
        }
        ControlFlow::Continue(())
    });
    out
}

fn extract_homepage_url(block: &str) -> Option<String> {
    let mut found = None;
    scan_xml_tags(block, "url", |attrs, raw| {
        let url = decode_basic_entities(raw.trim());
        if (attrs.contains("type=\"homepage\"") || attrs.contains("type='homepage'"))
            && (url.starts_with("https://") || url.starts_with("http://"))
        {
            found = Some(url);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_helpers_decode_entities_and_skip_localized_names() {
        let block = "<id>org.example.Xml</id><name xml:lang=\"de\">Deutsch</name>\
                     <name>A &amp; B</name><name>Second</name><url type='homepage'>https://example.org</url>";
        assert_eq!(
            extract_first_tag_text(block, "name").as_deref(),
            Some("A & B")
        );
        assert_eq!(
            extract_homepage_url(block).as_deref(),
            Some("https://example.org")
        );
    }

    #[test]
    fn xml_helpers_handle_launchables_icons_tags_and_homepage_edges() {
        let launch = "<launchable type='url'>https://x</launchable><launchable type='desktop-id'></launchable>\
                      <launchable type='desktop-id'>a.desktop</launchable><launchable type='desktop-id'>a.desktop</launchable>";
        assert_eq!(extract_desktop_launchables(launch), vec!["a.desktop"]);

        let icons = "<icon type='stock'>s1</icon><icon type='stock'>s2</icon>\
                     <icon type='cached' width='64' height='64'>c1.png</icon><icon type='cached' width='64' height='64'>c2.png</icon>\
                     <icon type='remote' width='64' height='64'>https://a.org/1.png</icon><icon type='remote' width='64' height='64'>https://a.org/2.png</icon>";
        assert_eq!(
            extract_icons(icons),
            (
                Some("s1".to_owned()),
                Some("c1.png".to_owned()),
                Some("https://a.org/1.png".to_owned())
            )
        );
        assert_eq!(
            extract_all_tag_text(
                "<category></category><category>Utility</category><category>Utility</category>",
                "category"
            ),
            vec!["Utility"]
        );
        assert_eq!(
            extract_homepage_url(
                "<url type='homepage'>ftp://bad.org</url><url type='homepage'>http://ok.org</url>"
            )
            .as_deref(),
            Some("http://ok.org")
        );
    }
}
