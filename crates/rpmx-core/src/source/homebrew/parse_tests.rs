//! Unit tests for `Cellar` scanning, cache bounds, numeric sorting, and `CLI`/`API` parsers.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::process;
use std::time::Duration;

use crate::adapter::ListFilter;
use crate::source::SourceProvider;

use super::HomebrewProvider;
use super::ops_tests::StubRunner;
use super::parse::{
    SEARCH_RESULT_LIMIT, build_installed_search_map, filter_formula_index_json,
    find_installed_for_spec, formula_value_to_details, homebrew_summary, merge_tap_search_hits,
    offline_formula_details, parse_brew_info_v2, parse_brew_list_versions, parse_brew_outdated_v2,
    parse_brew_search_lines, parse_brew_taps, parse_single_formula_api_json, tap_uri,
};
use super::paths::{
    MAX_FORMULA_INDEX_BYTES, cmp_brew_versions, read_fresh_formula_index_cache,
    read_fresh_formula_index_cache_with, write_formula_index_cache, write_formula_index_cache_with,
};
use super::paths_tests::test_paths;

/// Verifies numeric `u64` segment ordering and lexical tiebreaks in `cmp_brew_versions`.
#[test]
fn compares_brew_versions_numerically_and_tiebreaks_lexically() {
    assert_eq!(cmp_brew_versions("1.10.0", "1.9.0"), Ordering::Greater);
    assert_eq!(cmp_brew_versions("1.9.0", "1.10.0"), Ordering::Less);
    assert_eq!(cmp_brew_versions("1.10", "1.9"), Ordering::Greater);
    assert_eq!(cmp_brew_versions("1.9_2", "1.9_1"), Ordering::Greater);
    assert_eq!(cmp_brew_versions("1.9a", "1.9b"), Ordering::Less);
    assert_eq!(cmp_brew_versions("01", "1"), Ordering::Less);
    assert_eq!(cmp_brew_versions("1", "01"), Ordering::Greater);
    assert_eq!(cmp_brew_versions("1.2", "1.2"), Ordering::Equal);
    assert_eq!(cmp_brew_versions("1.10", "1.10.0"), Ordering::Less);
    assert_eq!(cmp_brew_versions("1.2", "01.2.0"), Ordering::Less);
    assert_eq!(cmp_brew_versions("a", "1"), Ordering::Greater);
    assert_eq!(cmp_brew_versions("a", "10"), Ordering::Greater);
    assert_eq!(
        cmp_brew_versions("184467440737095516160", "18446744073709551617"),
        Ordering::Greater
    );
    assert_eq!(
        cmp_brew_versions("018446744073709551617", "18446744073709551618"),
        Ordering::Less
    );
}

/// Verifies `Cellar` scanning skips hidden/empty/file entries and powers offline search/list/info.
#[test]
fn scans_cellar_offline_for_list_search_and_info() {
    let (root, paths) = test_paths("cellar-offline", true);
    let cellar = paths.cellar_dir.as_ref().unwrap();
    fs::create_dir_all(cellar.join(".hidden/1.0")).unwrap();
    fs::create_dir_all(cellar.join("empty_pkg")).unwrap();
    fs::write(cellar.join("stray_file"), "x").unwrap();
    let (jq_old, jq_new) = (cellar.join("jq/1.9.0"), cellar.join("jq/1.10.0"));
    fs::create_dir_all(&jq_old).unwrap();
    fs::create_dir_all(&jq_new).unwrap();
    fs::create_dir_all(cellar.join("jq/.meta")).unwrap();
    fs::write(cellar.join("jq/README"), "x").unwrap();
    fs::write(
        jq_new.join("INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"oven-sh/bun"}}"#,
    )
    .unwrap();
    fs::create_dir_all(cellar.join("bat/1.9")).unwrap();
    fs::create_dir_all(cellar.join("bat/1.10")).unwrap();

    let runner = StubRunner::new(Vec::new());
    let provider = HomebrewProvider::with_paths(paths, &runner).with_offline(true);
    let installed = provider.list(ListFilter::Installed).unwrap();
    let names: Vec<&str> = installed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["bat", "jq"]);
    assert_eq!(installed[0].version.as_deref(), Some("1.10"));
    assert_eq!(installed[1].version.as_deref(), Some("1.10.0"));
    assert_eq!(provider.list(ListFilter::Updates).unwrap(), Vec::new());
    assert_eq!(provider.search("JQ").unwrap().len(), 1);
    assert_eq!(provider.search("").unwrap().len(), 2);
    assert_eq!(provider.search("zzz").unwrap(), Vec::new());
    assert!(provider.search("-flag").is_err());
    assert_eq!(
        provider.info("oven-sh/bun/JQ").unwrap().repo.as_deref(),
        Some("oven-sh/bun")
    );
    assert!(provider.info("missing").is_err());
    let _ = fs::remove_dir_all(&root);
}

/// Verifies cache reads and writes enforce size caps, `TTL` expiry boundaries, and cleanup.
#[test]
fn reads_and_writes_formula_cache_with_expiry_and_size_caps() {
    let (root, _) = test_paths("cache-limits", false);
    let cache = root.join("sub/formulae.json");
    assert_eq!(read_fresh_formula_index_cache(&root), None);
    assert_eq!(read_fresh_formula_index_cache(&cache), None);
    write_formula_index_cache_with(&cache, "123456", 5);
    assert!(!cache.exists());
    write_formula_index_cache_with(&cache, "12345", 5);
    assert_eq!(fs::read_to_string(&cache).unwrap(), "12345");

    let mtime = fs::metadata(&cache).unwrap().modified().unwrap();
    assert_eq!(
        read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime + Duration::from_secs(3600))
            .as_deref(),
        Some("12345")
    );
    assert_eq!(
        read_fresh_formula_index_cache_with(&cache, 4, 3600, mtime),
        None
    );
    assert_eq!(
        read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime + Duration::from_secs(3601)),
        None
    );
    assert_eq!(
        read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime - Duration::from_secs(10)),
        None
    );
    assert_eq!(
        read_fresh_formula_index_cache(&cache).as_deref(),
        Some("12345")
    );

    let dir_target = root.join("dir_target");
    fs::create_dir_all(&dir_target).unwrap();
    write_formula_index_cache(&dir_target, "[]");
    assert!(
        !root
            .join(format!("dir_target.json.tmp.{}", process::id()))
            .exists()
    );
    write_formula_index_cache(&cache.join("child"), "[]");
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `CLI` list, search lines, tap `URI` mapping, and unique tap parsers.
#[test]
fn parses_list_versions_search_lines_and_taps() {
    let versions = parse_brew_list_versions("\norp\npython@3.13 3.13.0 3.13.2\nbat 0.24.0\n");
    assert_eq!(
        versions,
        vec![
            ("bat".into(), "0.24.0".into()),
            ("python@3.13".into(), "3.13.2".into())
        ]
    );
    let installed = HashMap::from([
        ("jq".to_owned(), "1.7.1".to_owned()),
        ("oven-sh/bun/bun".to_owned(), "1.2.0".to_owned()),
    ]);
    let search = parse_brew_search_lines(
        "==> Formulae\n\njq (installed) bat ==> oven-sh/bun/bun oven-sh/bun/jq\n",
        &installed,
    );
    assert_eq!(search.len(), 4);
    assert!(search[0].installed && search[0].version.as_deref() == Some("1.7.1"));
    assert!(!search[1].installed);
    assert!(search[2].installed && search[2].version.as_deref() == Some("1.2.0"));
    assert!(!search[3].installed);

    let fifty_five = (0..55)
        .map(|i| format!("pkg{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(parse_brew_search_lines(&fifty_five, &installed).len(), 50);

    let (core, gh) = ("https://formulae.brew.sh", "https://github.com");
    assert_eq!(tap_uri("homebrew/core"), core);
    assert_eq!(
        tap_uri("owner/homebrew-foo"),
        format!("{gh}/owner/homebrew-foo")
    );
    assert_eq!(tap_uri("owner/foo"), format!("{gh}/owner/homebrew-foo"));
    assert_eq!(tap_uri("plain"), core);

    let taps = parse_brew_taps("\nHomebrew/Core\noven-sh/bun\nOVEN-SH/BUN\n");
    assert_eq!(taps.len(), 2);
    assert_eq!(taps[0].id, "homebrew/core");
    assert_eq!(
        taps[1].uri.as_deref(),
        Some("https://github.com/oven-sh/homebrew-bun")
    );
    assert_eq!(taps[1].source.as_deref(), Some("homebrew"));
}

/// Verifies `merge_tap_search_hits` returns deduplicated hits by canonical formula key up to the limit.
#[test]
fn merges_and_deduplicates_tap_search_hits_with_limit() {
    let mut core = vec![
        homebrew_summary("jq".into(), Some("1.7".into()), false, None),
        homebrew_summary("bun".into(), Some("1.0".into()), false, None),
    ];
    let taps = vec![
        homebrew_summary("JQ".into(), None, false, None),
        homebrew_summary("homebrew/core/jq".into(), None, false, None),
        homebrew_summary("oven-sh/bun/bun".into(), None, false, None),
        homebrew_summary("oven-sh/homebrew-bun/jq".into(), None, false, None),
        homebrew_summary("other/tap/jq".into(), None, false, None),
        homebrew_summary("OVEN-SH/BUN/BUN".into(), None, false, None),
    ];
    merge_tap_search_hits(&mut core, taps);
    let names: Vec<&str> = core.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "jq",
            "bun",
            "oven-sh/bun/bun",
            "oven-sh/homebrew-bun/jq",
            "other/tap/jq",
        ]
    );

    let mut capped: Vec<_> = (0..(SEARCH_RESULT_LIMIT - 1))
        .map(|i| homebrew_summary(format!("core{i}"), None, false, None))
        .collect();
    let extra = vec![
        homebrew_summary("tap/a/x1".into(), None, false, None),
        homebrew_summary("tap/a/x2".into(), None, false, None),
    ];
    merge_tap_search_hits(&mut capped, extra);
    assert_eq!(capped.len(), SEARCH_RESULT_LIMIT);
    assert_eq!(capped.last().unwrap().name, "tap/a/x1");
}

/// Verifies formula index ranking, disabled filtering, result limits, and `32 MiB` byte cap.
#[test]
fn matches_and_filters_formula_index_entries() {
    let installed = HashMap::from([("bat".to_owned(), "0.24.0".to_owned())]);
    let json = r#"[
        {"name":"skip","disabled":true,"versions":{"stable":"1.0"}},
        {"versions":{"stable":"1.0"}},
        {"name":"libbat","versions":{"stable":"0.1"},"desc":" unrelated "},
        {"name":"other","versions":{"stable":"0.2"},"desc":" Bat helper "},
        {"name":"bat-extras","versions":{"stable":"0.3"}},
        {"name":"bat","versions":{"stable":"0.25"}}
    ]"#;
    let hits = filter_formula_index_json(json, "BAT", &installed).unwrap();
    let names: Vec<&str> = hits.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["bat", "bat-extras", "libbat", "other"]);
    assert_eq!(hits[0].version.as_deref(), Some("0.24.0"));
    assert!(hits[0].installed);
    assert_eq!(hits[1].version.as_deref(), Some("0.3"));
    assert_eq!(
        filter_formula_index_json(json, "", &installed)
            .unwrap()
            .len(),
        4
    );
    assert!(filter_formula_index_json("{bad", "bat", &installed).is_err());

    let many: Vec<String> = (0..55)
        .map(|i| format!(r#"{{"name":"bat{i}","versions":{{"stable":"1"}}}}"#))
        .collect();
    let arr_json = format!("[{}]", many.join(","));
    assert_eq!(
        filter_formula_index_json(&arr_json, "bat", &installed)
            .unwrap()
            .len(),
        50
    );
    let exact_cap = format!("{}[]", " ".repeat(MAX_FORMULA_INDEX_BYTES - 2));
    assert_eq!(
        filter_formula_index_json(&exact_cap, "bat", &installed).unwrap(),
        Vec::new()
    );
    let over_cap = " ".repeat(MAX_FORMULA_INDEX_BYTES + 1);
    assert!(filter_formula_index_json(&over_cap, "bat", &installed).is_err());
}

/// Verifies `offline_formula_details` and `formula_value_to_details` metadata extraction.
#[test]
fn parses_offline_and_formula_value_details() {
    assert!(offline_formula_details("jq", None, None).is_err());
    let off = offline_formula_details("jq", Some(("jq".into(), "1.7".into())), None).unwrap();
    assert_eq!(off.repo.as_deref(), Some("homebrew/core"));
    assert!(formula_value_to_details(&serde_json::json!({}), false).is_none());

    let d1 = formula_value_to_details(
        &serde_json::json!({"name":"jq","desc":" Json ","installed":[{"version":"1.6"}],"tap":"homebrew/core","license":"MIT"}),
        false,
    )
    .unwrap();
    assert_eq!(d1.version, "1.6");
    assert!(d1.installed);
    assert_eq!(d1.summary.as_deref(), Some("Json"));
    assert_eq!(d1.repo.as_deref(), Some("homebrew/core"));
    assert_eq!(d1.license.as_deref(), Some("MIT"));

    let d2 = formula_value_to_details(
        &serde_json::json!({"name":"bat","homepage":"https://bat.dev"}),
        true,
    )
    .unwrap();
    assert_eq!(d2.version, "latest");
    assert!(d2.installed);
    assert_eq!(d2.repo.as_deref(), Some("https://bat.dev"));
}

/// Verifies `parse_brew_info_v2`, `parse_single_formula_api_json`, and `parse_brew_outdated_v2`.
#[test]
fn parses_brew_info_v2_single_api_and_outdated_v2() {
    assert!(parse_brew_info_v2("{", false).is_err());
    assert!(
        parse_brew_info_v2(r#"{"formulae":[]}"#, false)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        parse_brew_info_v2(r#"{"formulae":[{"name":"jq"}]}"#, false)
            .unwrap()
            .unwrap()
            .name,
        "jq"
    );
    assert!(parse_single_formula_api_json("{", "jq", false).is_err());
    assert!(parse_single_formula_api_json("{}", "jq", false).is_err());
    assert_eq!(
        parse_single_formula_api_json(r#"{"name":"jq"}"#, "jq", true)
            .unwrap()
            .name,
        "jq"
    );
    assert!(parse_brew_outdated_v2("{").is_err());
    assert_eq!(parse_brew_outdated_v2("{}").unwrap(), Vec::new());
    let outdated = parse_brew_outdated_v2(
        r#"{"formulae":[{},{"name":"a","installed_versions":["1","2"],"current_version":"3"},{"name":"b","installed_versions":[],"current_version":"4"},{"name":"c"}]}"#,
    )
    .unwrap();
    assert_eq!(outdated.len(), 3);
    assert_eq!(outdated[0].version.as_deref(), Some("2 -> 3"));
    assert_eq!(outdated[1].version.as_deref(), Some("4"));
    assert_eq!(outdated[2].version, None);
}

/// Verifies `build_installed_search_map` and `find_installed_for_spec` attribute taps via receipts.
#[test]
fn attributes_search_map_and_info_match_via_cellar_receipts() {
    let (root, paths) = test_paths("receipt-attr", false);
    let cellar = paths.cellar_dir.as_ref().unwrap();
    let mk = |pkg: &str, ver: &str, tap: Option<&str>| {
        let dir = cellar.join(pkg).join(ver);
        fs::create_dir_all(&dir).unwrap();
        if let Some(t) = tap {
            let body = format!(r#"{{"source":{{"tap":"{t}"}}}}"#);
            fs::write(dir.join("INSTALL_RECEIPT.json"), body).unwrap();
        }
    };
    mk("jq", "1.7", Some("oven-sh/bun"));
    mk("bat", "0.24", None);
    mk("fd", "10.0", Some("homebrew/homebrew-core"));
    let pairs = vec![
        ("jq".into(), "1.7".into()),
        ("bat".into(), "0.24".into()),
        ("fd".into(), "10.0".into()),
    ];
    let map = build_installed_search_map(&pairs, Some(cellar));
    assert!(!map.contains_key("jq"));
    assert_eq!(map.get("oven-sh/bun/jq").map(String::as_str), Some("1.7"));
    assert_eq!(map.get("bat").map(String::as_str), Some("0.24"));
    assert_eq!(map.get("fd").map(String::as_str), Some("10.0"));
    let no_cellar = build_installed_search_map(&pairs, None);
    assert_eq!(no_cellar.get("jq").map(String::as_str), Some("1.7"));
    for (spec, c, exp) in [
        (
            "oven-sh/homebrew-bun/jq",
            Some(cellar.as_path()),
            Some(("jq".into(), "1.7".into())),
        ),
        (
            "homebrew/core/bat",
            Some(cellar.as_path()),
            Some(("bat".into(), "0.24".into())),
        ),
        ("jq", None, Some(("jq".into(), "1.7".into()))),
        ("homebrew/core/jq", Some(cellar.as_path()), None),
        ("oven-sh/bun/bat", Some(cellar.as_path()), None),
        ("oven-sh/bun/jq", None, None),
    ] {
        assert_eq!(find_installed_for_spec(spec, &pairs, c), exp);
    }
    let _ = fs::remove_dir_all(&root);
}
