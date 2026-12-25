//! Unit tests for [`HomebrewProvider`] online, offline, `plan`, and `apply` behaviors.

use std::fs;

use crate::adapter::{BackendError, ListFilter, MutatingOp};
use crate::source::SourceProvider;

use super::HomebrewProvider;
use super::ops_tests::{StubRunner, fail_call, ok_call};
use super::paths_tests::test_paths;

/// Verifies `HomebrewProvider` without `brew` returns empty lists and propagates `curl` errors.
#[test]
fn online_provider_without_brew_handles_empty_lists_and_curl_errors() {
    let (root, mut paths) = test_paths("online-nobrew", false);
    paths.cellar_dir = None;
    let runner = StubRunner::new(vec![
        fail_call("curl", 22, "err"),
        fail_call("curl", 22, "err"),
    ]);
    let provider = HomebrewProvider::with_paths(paths, &runner);
    assert_eq!(provider.id(), "homebrew");
    assert!(!provider.requires_elevation_for(&MutatingOp::Install {
        target: "bat".to_owned()
    }));
    assert_eq!(provider.list(ListFilter::Installed).unwrap(), Vec::new());
    assert_eq!(provider.list(ListFilter::Updates).unwrap(), Vec::new());
    assert_eq!(provider.sources_list().unwrap(), Vec::new());
    assert!(provider.search("jq").is_err());
    assert!(provider.info("jq").is_err());
    let _ = fs::remove_dir_all(&root);
}

/// Verifies online `search` and `info` exact `CLI` arguments and `curl` fallback paths.
#[test]
fn online_search_and_info_cover_brew_and_curl_fallbacks() {
    let (root, mut paths) = test_paths("online-search-info", true);
    paths.cellar_dir = None;
    let runner = StubRunner::new(vec![
        ok_call("brew", "jq 1.7.1\n"),
        ok_call(
            "curl",
            r#"[{"name":"jq","versions":{"stable":"1.7.1"},"desc":"JSON"}]"#,
        ),
        ok_call("brew", ""),
        ok_call("brew", "jq 1.7.1\n"),
        ok_call(
            "brew",
            r#"{"formulae":[{"name":"jq","versions":{"stable":"1.7.1"}}]}"#,
        ),
        ok_call("brew", "jq 1.7.1\n"),
        fail_call("brew", 1, "no formula"),
        ok_call("curl", r#"{"name":"bat","versions":{"stable":"0.25"}}"#),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    assert_eq!(p.search("jq").unwrap().len(), 1);
    assert_eq!(p.info("jq").unwrap().name, "jq");
    assert_eq!(p.info("bat").unwrap().name, "bat");
    let calls = runner.calls.borrow();
    assert_eq!(calls[0].args, ["list", "--formula", "--versions"]);
    assert_eq!(
        calls[1].args[1],
        "https://formulae.brew.sh/api/formula.json"
    );
    assert_eq!(calls[2].args, ["tap"]);
    assert_eq!(
        calls[4].args,
        ["info", "--json=v2", "--formula", "--", "jq"]
    );
    assert_eq!(
        calls[7].args[1],
        "https://formulae.brew.sh/api/formula/bat.json"
    );
    let opts = runner.options.borrow();
    let analytics = [("HOMEBREW_NO_ANALYTICS".to_owned(), "1".to_owned())];
    let is_brew = |i: usize| opts[i].extra_env == analytics && !opts[i].allow_long_stdout_lines;
    let is_curl = |i: usize| opts[i].extra_env.is_empty() && opts[i].allow_long_stdout_lines;
    assert!([0, 2, 3, 4, 5, 6].into_iter().all(is_brew));
    assert!([1, 7].into_iter().all(is_curl));
    let _ = fs::remove_dir_all(&root);
}

/// Verifies qualified `info()` never falls back to `/formula/<short>.json` without working `brew`.
#[test]
fn info_rejects_qualified_formulas_without_brew_info() {
    let (root, mut paths) = test_paths("info-qual", false);
    paths.cellar_dir = None;
    let runner_no_brew = StubRunner::new(Vec::new());
    let p = HomebrewProvider::with_paths(paths.clone(), &runner_no_brew);
    assert!(matches!(
        p.info("oven-sh/bun/bun"),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(runner_no_brew.calls.borrow().is_empty());

    paths.brew_bin = Some("brew".to_owned());
    let runner_brew = StubRunner::new(vec![ok_call("brew", ""), fail_call("brew", 1, "not found")]);
    let pb = HomebrewProvider::with_paths(paths, &runner_brew);
    assert!(matches!(
        pb.info("oven-sh/bun/bun"),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_eq!(runner_brew.calls.borrow().len(), 2);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `info()` maps `curl` `HTTP 404` errors to `BackendError::NotFound` and preserves `5xx` errors.
#[test]
fn info_maps_http_404_to_not_found_and_keeps_5xx_errors() {
    let (root, mut paths) = test_paths("info-404", false);
    paths.cellar_dir = None;
    let runner = StubRunner::new(vec![
        fail_call("curl", 22, "404"),
        fail_call(
            "curl",
            22,
            "curl: (22) The requested URL returned error: 404",
        ),
        fail_call(
            "curl",
            22,
            "curl: (22) The requested URL returned error: 500",
        ),
        fail_call(
            "curl",
            22,
            "curl: (22) The requested URL returned error: 503",
        ),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    assert!(matches!(
        p.info("missing-a"),
        Err(BackendError::NotFound(_))
    ));
    assert!(matches!(
        p.info("missing-b"),
        Err(BackendError::NotFound(_))
    ));
    for pkg in ["srv500", "srv503"] {
        assert!(matches!(
            p.info(pkg),
            Err(BackendError::CommandFailed { exit_code: 22, .. })
        ));
    }
    let _ = fs::remove_dir_all(&root);
}

/// Verifies online `list(Updates)` and `sources_list` issue exact `brew` `CLI` arguments.
#[test]
fn online_list_updates_and_sources_list_verify_exact_args() {
    let (root, mut paths) = test_paths("online-list-tap", true);
    paths.cellar_dir = None;
    let runner = StubRunner::new(vec![
        ok_call(
            "brew",
            r#"{"formulae":[{"name":"jq","installed_versions":["1.7"],"current_version":"1.7.1"}]}"#,
        ),
        ok_call("brew", "oven-sh/bun\n"),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    assert_eq!(
        p.list(ListFilter::Updates).unwrap()[0].version.as_deref(),
        Some("1.7 -> 1.7.1")
    );
    assert_eq!(p.sources_list().unwrap().len(), 2);
    let calls = runner.calls.borrow();
    assert_eq!(calls[0].args, vec!["outdated", "--json=v2", "--formula"]);
    assert_eq!(calls[1].args, vec!["tap"]);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `plan` rejects missing `brew` or uninstalled formulas and checks `--dry-run`.
#[test]
fn plan_validates_missing_brew_and_formula_dry_runs() {
    let (root, mut paths) = test_paths("plan-pkg", false);
    let install = MutatingOp::Install {
        target: "bat".to_owned(),
    };
    let missing_runner = StubRunner::new(Vec::new());
    let missing = HomebrewProvider::with_paths(paths.clone(), &missing_runner);
    assert!(missing.plan(&install).is_err() && missing.apply(&install).is_err());

    fs::create_dir_all(paths.cellar_dir.as_ref().unwrap().join("jq/1.7.1")).unwrap();
    paths.brew_bin = Some("brew".to_owned());
    let runner = StubRunner::new(vec![
        ok_call("brew", "Would install bat"),
        ok_call("brew", "Would upgrade jq"),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    let out = p.plan(&install).unwrap();
    assert!(!out.staged && !out.reboot_required);
    assert!(out.summary.ends_with("(homebrew)") && out.changes.len() == 1);
    p.plan(&MutatingOp::Update {
        pkg: Some("jq".into()),
    })
    .unwrap();
    let rm = |n: &str| {
        p.plan(&MutatingOp::Remove {
            pkg: n.into(),
            delete_data: false,
        })
    };
    rm("jq").unwrap();
    assert!(matches!(rm("absent"), Err(BackendError::NotFound(_))));
    let calls = runner.calls.borrow();
    assert_eq!(calls[0].args[..2], ["install", "--dry-run"]);
    assert_eq!(calls[1].args[..2], ["upgrade", "--dry-run"]);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `plan` runs read-only `brew tap` for `SourceAdd` and verifies tap existence for `SourceRemove`.
#[test]
fn plan_validates_tap_and_untap_prechecks() {
    let (root, paths) = test_paths("plan-tap", true);
    let runner = StubRunner::new(vec![
        ok_call("brew", ""),
        fail_call("brew", 1, "tap cmd failed"),
        ok_call("brew", "OVEN-SH/BUN\n"),
        ok_call("brew", ""),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    let add = MutatingOp::SourceAdd {
        name: "oven-sh/bun".into(),
        uri: None,
    };
    p.plan(&add).unwrap();
    assert!(p.plan(&add).is_err());
    let untap = |n: &str| p.plan(&MutatingOp::SourceRemove { name: n.into() });
    untap("oven-sh/bun").unwrap();
    assert!(matches!(untap("other/tap"), Err(BackendError::NotFound(_))));
    assert!(runner.calls.borrow().iter().all(|c| c.args == vec!["tap"]));
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `apply` executes package and tap lifecycle ops and records `SQLite` history.
#[test]
fn apply_executes_all_ops_and_records_sqlite_history() {
    let (root, paths) = test_paths("apply-hist", true);
    fs::create_dir_all(paths.cellar_dir.as_ref().unwrap().join("jq/1.7.1")).unwrap();
    let runner = StubRunner::new(vec![
        ok_call("brew", "Installed bat"),
        ok_call("brew", "Upgraded jq"),
        ok_call("brew", "Uninstalled jq"),
        ok_call("brew", "Tapped"),
        ok_call("brew", "Untapped"),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    assert_eq!(p.history().unwrap(), Vec::new());
    assert!(
        !p.apply(&MutatingOp::Install {
            target: "bat".into()
        })
        .unwrap()
        .staged
    );
    p.apply(&MutatingOp::Update {
        pkg: Some("jq".into()),
    })
    .unwrap();
    p.apply(&MutatingOp::Remove {
        pkg: "jq".into(),
        delete_data: false,
    })
    .unwrap();
    p.apply(&MutatingOp::SourceAdd {
        name: "oven-sh/bun".into(),
        uri: None,
    })
    .unwrap();
    p.apply(&MutatingOp::SourceRemove {
        name: "oven-sh/bun".into(),
    })
    .unwrap();
    assert_eq!(p.history().unwrap().len(), 5);
    let calls = runner.calls.borrow();
    assert_eq!(calls[3].args, vec!["tap", "--", "oven-sh/bun"]);
    assert_eq!(calls[4].args, vec!["untap", "--", "oven-sh/bun"]);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies `search` falls back to `brew search` on `curl`/JSON errors and skips invalid cache writes.
#[test]
fn handles_search_cli_fallback_and_cache_after_parse() {
    let (root, paths_fb) = test_paths("fallback", true);
    let runner_fb = StubRunner::new(vec![
        fail_call("curl", 22, "404"),
        ok_call("brew", "==> Formulae\nripgrep\n"),
    ]);
    let res = HomebrewProvider::with_paths(paths_fb, &runner_fb)
        .search(" ripgrep ")
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].name, "ripgrep");
    assert_eq!(
        runner_fb.calls.borrow()[1].args,
        vec!["search", "--formula", "--", "ripgrep"]
    );

    let (root_c, mut paths_c) = test_paths("cache-after-parse", false);
    let cache = root_c.join("cache/homebrew-formulae.json");
    paths_c.formula_cache = Some(cache.clone());
    let index = r#"[{"name":"fd","versions":{"stable":"10.2.0"},"desc":"Fast find"}]"#;
    let runner_c = StubRunner::new(vec![ok_call("curl", "{corrupt"), ok_call("curl", index)]);
    let provider_c = HomebrewProvider::with_paths(paths_c, &runner_c);
    assert!(provider_c.search("fd").is_err() && !cache.exists());
    assert_eq!(provider_c.search("fd").unwrap().len(), 1);
    assert!(cache.is_file() && provider_c.search("fd").unwrap().len() == 1);
    assert_eq!(runner_c.calls.borrow().len(), 2);
    let _ = (fs::remove_dir_all(&root), fs::remove_dir_all(&root_c));
}

/// Verifies third-party tap search merges deduplicated hits alongside `formula.json` and `formula_cache`.
#[test]
fn merges_third_party_tap_search_alongside_formula_index() {
    let (root, mut paths) = test_paths("search-taps", true);
    paths.formula_cache = Some(root.join("cache/homebrew-formulae.json"));
    let index = r#"[{"name":"bun","versions":{"stable":"1.0"},"desc":"core dup"},{"name":"jq","versions":{"stable":"1.7.1"},"desc":"bun helper"}]"#;
    let runner = StubRunner::new(vec![
        ok_call("curl", index),
        ok_call("brew", "oven-sh/bun\n"),
        ok_call(
            "brew",
            "==> Formulae\noven-sh/bun/bun\noven-sh/bun/bun-tool\n",
        ),
        ok_call("brew", "oven-sh/bun\n"),
        ok_call("brew", "oven-sh/bun/bun-cached\n"),
        fail_call("brew", 1, "tap unavailable"),
    ]);
    let provider = HomebrewProvider::with_paths(paths, &runner);
    let names = || {
        provider
            .search("bun")
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(),
        vec!["bun", "jq", "oven-sh/bun/bun", "oven-sh/bun/bun-tool"]
    );
    assert_eq!(names(), vec!["bun", "jq", "oven-sh/bun/bun-cached"]);
    assert_eq!(names().len(), 2);
    let _ = fs::remove_dir_all(&root);
}

/// Verifies corrupt cache/captive-portal fallback, custom `brew` `HOMEBREW_NO_ANALYTICS` env, and tap receipt checks.
#[test]
fn isolates_tap_install_state_and_recovers_from_corrupt_cache() {
    const CLI: &str = "/opt/homebrew/bin/homebrew-cli";
    let (root, mut paths) = test_paths("tap-isolation", true);
    let cellar = paths.cellar_dir.as_ref().unwrap().clone();
    fs::create_dir_all(cellar.join("foo/1.0")).unwrap();
    fs::create_dir_all(cellar.join("jq/1.7")).unwrap();
    let receipt = cellar.join("jq/1.7/INSTALL_RECEIPT.json");
    fs::write(receipt, r#"{"source":{"tap":"oven-sh/bun"}}"#).unwrap();
    let cache = root.join("cache/homebrew-formulae.json");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, "{corrupt").unwrap();
    paths.brew_bin = Some(CLI.to_owned());
    paths.formula_cache = Some(cache.clone());
    let runner = StubRunner::new(vec![
        ok_call("curl", "<html>Captive Portal</html>"),
        ok_call(CLI, "==> Formulae\nfoo\nowner/tap/foo\n"),
        ok_call("curl", r#"[{"name":"foo","versions":{"stable":"1.0"}}]"#),
        ok_call(CLI, "owner/tap\n"),
        ok_call(CLI, "owner/tap/foo\n"),
        ok_call(CLI, r#"{"formulae":[{"name":"foo"}]}"#),
        ok_call(CLI, r#"{"formulae":[{"name":"jq"}]}"#),
    ]);
    let p = HomebrewProvider::with_paths(paths, &runner);
    let portal = p.search("foo").unwrap();
    assert!(portal.len() == 2 && portal[0].installed && !portal[1].installed);
    assert_eq!(fs::read_to_string(&cache).unwrap(), "{corrupt");
    assert_eq!(
        runner.options.borrow()[1].extra_env,
        vec![("HOMEBREW_NO_ANALYTICS".to_owned(), "1".to_owned())]
    );
    let hits = p.search("foo").unwrap();
    assert!(hits[0].installed && hits[0].name == "foo");
    assert!(!hits[1].installed && hits[1].name == "owner/tap/foo");
    assert!(!p.info("owner/tap/foo").unwrap().installed);
    assert!(p.info("oven-sh/homebrew-bun/jq").unwrap().installed);
    let _ = fs::remove_dir_all(&root);
}
