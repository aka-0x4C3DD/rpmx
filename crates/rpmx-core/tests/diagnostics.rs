use std::fs;
use std::sync::Arc;
use std::thread;

use rpmx_core::config::RpmxConfig;
use rpmx_core::diagnostics::{
    DiagnosticLogger, DiagnosticReport, IssueTemplate, MAX_GITHUB_URL_LEN, RedactionContext,
    build_github_issue_url, export_report, redact_text,
};

#[test]
fn redacts_user_home_urls_headers_and_tokens() {
    let ctx = RedactionContext {
        username: Some("alice".to_owned()),
        home_dir: Some("/home/alice".to_owned()),
    };
    let raw = "\
exec curl -H 'Authorization: Bearer super_secret_jwt_value' \
https://alice:mypass123@copr.fedorainfracloud.org/api_3/project/search?token=abc987def \
reading /home/alice/.config/rpmx/config.toml and /var/home/bob/.local/share/app \
for user alice with ghp_0123456789abcdef0123 and rpmx_secretkey999999";

    let cleaned = redact_text(raw, &ctx);
    assert!(!cleaned.contains("super_secret_jwt_value"), "{cleaned}");
    assert!(!cleaned.contains("mypass123"), "{cleaned}");
    assert!(!cleaned.contains("abc987def"), "{cleaned}");
    assert!(!cleaned.contains("ghp_0123456789abcdef0123"), "{cleaned}");
    assert!(!cleaned.contains("rpmx_secretkey999999"), "{cleaned}");
    assert!(!cleaned.contains("/home/alice"), "{cleaned}");
    assert!(!cleaned.contains("alice"), "{cleaned}");
    assert!(!cleaned.contains("/var/home/bob"), "{cleaned}");
    assert!(
        cleaned.contains("https://<REDACTED>@copr.fedorainfracloud.org"),
        "{cleaned}"
    );
    assert!(cleaned.contains("~/.config/rpmx/config.toml"), "{cleaned}");
    assert!(cleaned.contains("<REDACTED>"), "{cleaned}");
}

#[test]
fn rotates_logs_under_retention_limit_and_handles_concurrent_writers() {
    let dir = std::env::temp_dir().join(format!("rpmx-log-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let logger = Arc::new(DiagnosticLogger::new(
        dir.clone(),
        4,
        240,
        RedactionContext {
            username: Some("tester".to_owned()),
            home_dir: Some("/home/tester".to_owned()),
        },
    ));

    let mut handles = Vec::new();
    for t in 0..4 {
        let log = Arc::clone(&logger);
        handles.push(thread::spawn(move || {
            for i in 0..8 {
                log.append(
                    "INFO",
                    &format!("worker-{t} step-{i} reading /home/tester/file token=secret_{t}_{i}"),
                )
                .expect("append redacted line");
            }
        }));
    }
    for h in handles {
        h.join().expect("writer thread joined");
    }

    let files = logger.list_log_files();
    assert_ne!(files, Vec::<std::path::PathBuf>::new());
    assert!(
        files.len() <= 4,
        "retention=4 must cap log files at 4, saw {files:?}",
    );

    let recent = logger.read_recent_lines(50);
    assert_ne!(recent, Vec::<String>::new());
    for line in &recent {
        assert!(!line.contains("tester"), "unredacted user in log: {line}");
        assert!(!line.contains("secret_"), "unredacted token in log: {line}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn root_process_never_resolves_log_dir_inside_user_home() {
    let log_dir = rpmx_core::diagnostics::resolve_log_dir_with_inputs(
        None,
        true,
        Some("/home/alice/.local/state"),
        Some("/home/alice"),
    );
    assert!(
        !log_dir.starts_with("/home/alice"),
        "root must never write logs inside user home: {}",
        log_dir.display()
    );
    assert_eq!(log_dir, std::path::PathBuf::from("/var/log/rpmx"));
    assert_eq!(
        rpmx_core::diagnostics::resolve_log_dir_with_inputs(
            Some("/home/alice/logs"),
            true,
            None,
            None
        ),
        log_dir
    );
}

#[test]
fn github_issue_url_respects_4kb_limit_and_exports_redacted_report() {
    let mut cfg = RpmxConfig::default();
    cfg.logs.verbose = true;
    let huge_logs: Vec<String> = (0..250)
        .map(|i| format!("[2026-11-29T12:00:00Z] [INFO] event line {i} padding=xxxxxxxxxxxx"))
        .collect();
    let report = DiagnosticReport {
        app_version: "0.1.0".to_owned(),
        distro: "Fedora Linux 41 (Workstation Edition)".to_owned(),
        package_manager: "dnf5".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: false,
        enabled_sources: cfg.enabled.clone(),
        priority: cfg.priority.clone(),
        parallel_downloads: cfg.downloads.parallel,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: vec!["rpmx.log".to_owned()],
        recent_logs: huge_logs,
        redacted_config: cfg.to_toml(),
    };

    let url = build_github_issue_url(
        "https://github.com/aka-0x4C3DD/rpmx",
        IssueTemplate::BugReport,
        &report,
    );
    assert!(url.starts_with("https://github.com/aka-0x4C3DD/rpmx/issues/new?"));
    assert!(url.contains("template=bug_report.yml"));
    assert!(
        url.len() <= MAX_GITHUB_URL_LEN,
        "GitHub URL exceeded 4 KB bound: {} bytes",
        url.len()
    );

    let export_path =
        std::env::temp_dir().join(format!("rpmx-diag-export-{}.md", std::process::id()));
    export_report(&export_path, &report).expect("export diagnostics");
    let exported = fs::read_to_string(&export_path).expect("read exported diagnostics");
    assert!(exported.contains("Fedora Linux 41"));
    assert!(exported.contains("event line 249"));
    let _ = fs::remove_file(&export_path);
}

#[test]
fn pkexec_and_sudo_redaction_prefer_invoking_unprivileged_user_and_home() {
    use rpmx_core::state::lookup_passwd_identity;

    let passwd = "\
root:x:0:0:root:/root:/bin/bash\n\
testuser:x:1000:1000:Test:/var/custom-homes/testuser:/bin/bash\n";
    let (pk_user, pk_home) =
        lookup_passwd_identity(passwd, 1000).expect("resolve uid 1000 identity");
    assert_eq!(pk_user, "testuser");
    assert_eq!(
        pk_home,
        std::path::PathBuf::from("/var/custom-homes/testuser")
    );
    assert!(lookup_passwd_identity(passwd, 0).is_none());

    let pk_ctx = RedactionContext::from_inputs(
        true,
        None,
        Some(&pk_user),
        Some("root"),
        Some("root"),
        Some("/root"),
        pk_home.to_str(),
    );
    assert_eq!(pk_ctx.username.as_deref(), Some("testuser"));
    assert_eq!(
        pk_ctx.home_dir.as_deref(),
        Some("/var/custom-homes/testuser")
    );
    let scrubbed = redact_text(
        "install /var/custom-homes/testuser/demo.tar.gz by testuser",
        &pk_ctx,
    );
    assert!(!scrubbed.contains("testuser"), "{scrubbed}");
    assert!(!scrubbed.contains("/var/custom-homes"), "{scrubbed}");

    let sudo_ctx = RedactionContext::from_inputs(
        true,
        Some("alice"),
        None,
        Some("root"),
        Some("root"),
        Some("/root"),
        None,
    );
    assert_eq!(sudo_ctx.username.as_deref(), Some("alice"));
}

#[test]
fn github_issue_url_preserves_newest_log_lines_within_4kb_limit() {
    let cfg = RpmxConfig::default();
    let multi_logs: Vec<String> = (0..25)
        .map(|i| {
            let tag = if i == 0 {
                "oldest_line_00".to_owned()
            } else if i == 24 {
                "newest_error_line_24".to_owned()
            } else {
                format!("mid_line_{i:02}")
            };
            format!(
                "[2026-12-06T07:00:{i:02}Z] [WARN] {tag} {}",
                "padding_payload_".repeat(12)
            )
        })
        .collect();

    let multi_report = DiagnosticReport {
        app_version: "0.1.0".to_owned(),
        distro: "Fedora Linux 42 (Workstation)".to_owned(),
        package_manager: "dnf5".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: false,
        enabled_sources: cfg.enabled.clone(),
        priority: cfg.priority.clone(),
        parallel_downloads: cfg.downloads.parallel,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: vec!["rpmx.log".to_owned()],
        recent_logs: multi_logs,
        redacted_config: cfg.to_toml(),
    };

    let url = build_github_issue_url(
        "https://github.com/aka-0x4C3DD/rpmx",
        IssueTemplate::BugReport,
        &multi_report,
    );
    assert!(
        url.len() <= MAX_GITHUB_URL_LEN,
        "URL exceeded 4KB limit: {}",
        url.len()
    );
    assert!(
        url.contains("...%5Btruncated%5D%0A"),
        "expected truncated marker before newest lines in {url}"
    );
    assert!(
        url.contains("newest_error_line_24"),
        "expected newest log line to be preserved in {url}"
    );
    assert!(
        !url.contains("oldest_line_00"),
        "expected oldest log line to be dropped in {url}"
    );

    let single_huge_line = format!("{}TAIL_SENTINEL_999", "x".repeat(5000));
    let single_report = DiagnosticReport {
        recent_logs: vec![single_huge_line],
        ..multi_report
    };
    let single_url = build_github_issue_url(
        "https://github.com/aka-0x4C3DD/rpmx",
        IssueTemplate::BugReport,
        &single_report,
    );
    assert!(
        single_url.len() <= MAX_GITHUB_URL_LEN,
        "Single-line URL exceeded 4KB limit: {}",
        single_url.len()
    );
    assert!(
        single_url.contains("...%5Btruncated%5D%0A"),
        "expected truncated marker for single huge line in {single_url}"
    );
    assert!(
        single_url.contains("TAIL_SENTINEL_999"),
        "expected tail sentinel of single huge line to be preserved in {single_url}"
    );
}

#[test]
fn redacts_file_uris_and_api_key_and_cookie_headers() {
    let ctx = RedactionContext {
        username: Some("alice".to_owned()),
        home_dir: Some("/home/alice".to_owned()),
    };
    let raw = "\
opening file:///home/otheruser/secret/file.rpm and file:///var/home/someone/archive.tar.gz \
X-API-Key: super_api_key_12345 \
Cookie: session=abc123; csrftoken=xyz789\n\
Set-Cookie: sid=top_secret_sid; Path=/; HttpOnly\n\
cookie-cutter: installed ok";

    let cleaned = redact_text(raw, &ctx);
    assert!(!cleaned.contains("otheruser"), "{cleaned}");
    assert!(
        cleaned.contains("file:///home/<USER>/secret/file.rpm"),
        "{cleaned}"
    );
    assert!(!cleaned.contains("someone"), "{cleaned}");
    assert!(
        cleaned.contains("file:///var/home/<USER>/archive.tar.gz"),
        "{cleaned}"
    );
    assert!(!cleaned.contains("super_api_key_12345"), "{cleaned}");
    assert!(!cleaned.contains("abc123"), "{cleaned}");
    assert!(!cleaned.contains("xyz789"), "{cleaned}");
    assert!(!cleaned.contains("top_secret_sid"), "{cleaned}");
    assert!(
        cleaned.contains("cookie-cutter: installed ok"),
        "normal prose corrupted: {cleaned}"
    );
}

#[test]
fn github_issue_url_and_report_contain_zero_tokens_and_zero_telemetry() {
    let cfg = RpmxConfig::default();
    let report = DiagnosticReport {
        app_version: "0.1.0".to_owned(),
        distro: "Fedora Linux 42".to_owned(),
        package_manager: "dnf5".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: false,
        enabled_sources: cfg.enabled.clone(),
        priority: cfg.priority.clone(),
        parallel_downloads: cfg.downloads.parallel,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: vec!["rpmx.log".to_owned()],
        recent_logs: vec![redact_text(
            "auth token=ghp_0123456789abcdef0123 access_token=secret99",
            &RedactionContext::default(),
        )],
        redacted_config: cfg.to_toml(),
    };
    let md = report.to_markdown();
    for tmpl in [
        IssueTemplate::BugReport,
        IssueTemplate::FeatureRequest,
        IssueTemplate::Feedback,
    ] {
        let url = build_github_issue_url(rpmx_core::diagnostics::DEFAULT_REPO_URL, tmpl, &report);
        assert!(url.starts_with("https://github.com/aka-0x4C3DD/rpmx/issues/new?"));
        for forbidden in ["token=", "access_token=", "ghp_", "github_pat_", "secret99"] {
            assert!(!url.contains(forbidden), "unexpected {forbidden} in {url}");
        }
        for forbidden_md in [
            "ghp_0123456789abcdef0123",
            "ghp_",
            "github_pat_",
            "secret99",
            "token=ghp_",
            "access_token=secret99",
        ] {
            assert!(
                !md.contains(forbidden_md),
                "unexpected {forbidden_md} in {md}"
            );
        }
    }
}

fn percent_decode_utf8(encoded: &str) -> Result<String, String> {
    let bytes = encoded.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("truncated percent triplet at byte {i}"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|e| format!("non-utf8 percent hex at {i}: {e}"))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|e| format!("invalid percent hex `{hex}` at {i}: {e}"))?;
            raw.push(val);
            i += 3;
        } else {
            raw.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(raw).map_err(|e| format!("invalid UTF-8 after percent-decode: {e}"))
}

#[test]
fn redacts_quoted_secrets_and_localhost_file_uris_without_underscore_false_positives() {
    let ctx = RedactionContext {
        username: Some("alice".to_owned()),
        home_dir: Some("/home/alice".to_owned()),
    };
    let raw = "\
X-API-Key: \"supersecret\" \
Cookie: \"sid=xyz\" \
Cookie: 'sid=xyz; a=1' \
Authorization: \"Bearer jwt_secret\" \
password=\"mypassword\" \
token='tok12345' \
file://localhost/home/otheruser/.ssh/id_rsa \
file://localhost/var/home/someone/secret \
https://example.com/home/docs \
not_cookie: harmless_val \
my_x-api-key: ok";

    let cleaned = redact_text(raw, &ctx);
    for secret in [
        "supersecret",
        "sid=xyz",
        "jwt_secret",
        "mypassword",
        "tok12345",
        "otheruser",
        "someone",
    ] {
        assert!(!cleaned.contains(secret), "leaked `{secret}` in: {cleaned}");
    }
    assert!(
        cleaned.contains("https://example.com/home/docs"),
        "expected https URL intact in: {cleaned}"
    );
    assert!(
        cleaned.contains("not_cookie: harmless_val"),
        "false-positive redaction on `not_cookie:` in: {cleaned}"
    );
    assert!(
        cleaned.contains("my_x-api-key: ok"),
        "false-positive redaction on `my_x-api-key:` in: {cleaned}"
    );
}

#[test]
fn github_issue_url_truncating_multibyte_distro_preserves_valid_percent_utf8() {
    let cfg = RpmxConfig::default();
    for pad in 0..30 {
        let distro = format!("{}🚀日本語テスト", "x".repeat(3950 + pad));
        let report = DiagnosticReport {
            app_version: "0.1.0".to_owned(),
            distro,
            package_manager: "dnf5".to_owned(),
            upgrade_mode: "upgrade".to_owned(),
            is_immutable: false,
            enabled_sources: cfg.enabled.clone(),
            priority: cfg.priority.clone(),
            parallel_downloads: cfg.downloads.parallel,
            download_accelerator: "auto".to_owned(),
            zypp_max_concurrent_connections: None,
            log_dir: "~/.local/state/rpmx/logs".to_owned(),
            log_files: vec!["rpmx.log".to_owned()],
            recent_logs: Vec::new(),
            redacted_config: cfg.to_toml(),
        };
        for tmpl in [
            IssueTemplate::BugReport,
            IssueTemplate::FeatureRequest,
            IssueTemplate::Feedback,
        ] {
            let url = build_github_issue_url("https://github.com/aka-0x4C3DD/rpmx", tmpl, &report);
            assert!(
                url.len() <= MAX_GITHUB_URL_LEN,
                "{tmpl:?} pad={pad} exceeded 4KB: {}",
                url.len()
            );
            let query = url
                .split_once('?')
                .map(|(_, q)| q)
                .expect("expected query string");
            for pair in query.split('&') {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                if let Err(err) = percent_decode_utf8(v) {
                    panic!(
                        "{tmpl:?} pad={pad} param `{k}` broken: {err} (url tail={})",
                        &url[url.len().saturating_sub(48)..]
                    );
                }
            }
        }
    }
}

#[test]
fn redacts_secrets_following_non_matching_prefix_boundaries() {
    let ctx = RedactionContext::default();
    let cases = [
        (
            "not_cookie: ok\nCookie: sid=real_secret",
            "not_cookie: ok\nCookie: <REDACTED>",
            "real_secret",
        ),
        (
            "my_x-api-key: ok\nX-API-Key: real_api_key",
            "my_x-api-key: ok\nX-API-Key: <REDACTED>",
            "real_api_key",
        ),
        (
            "not_password=1 password=real_password",
            "not_password=1 password=<REDACTED>",
            "real_password",
        ),
        (
            "my_token=foo token=real_token_val",
            "my_token=foo token=<REDACTED>",
            "real_token_val",
        ),
        (
            "xghp_1234567890 ghp_realsecrettoken1234",
            "xghp_1234567890 <REDACTED_TOKEN>",
            "ghp_realsecrettoken1234",
        ),
        (
            "https://example.com/home/docs /home/otheruser/secret",
            "https://example.com/home/docs /home/<USER>/secret",
            "otheruser",
        ),
    ];

    for (raw, expected, forbidden) in cases {
        let cleaned = redact_text(raw, &ctx);
        assert!(
            !cleaned.contains(forbidden),
            "leaked `{forbidden}` in `{cleaned}` for input `{raw}`"
        );
        assert_eq!(cleaned, expected, "unexpected output for `{raw}`");
    }
}

#[test]
fn redacts_quoted_cookie_pairs_while_preserving_outer_shell_delimiters() {
    let ctx = RedactionContext::default();

    let double_quoted = redact_text("Cookie: session_id=\"abc\"; csrf=mysecret_csrf", &ctx);
    assert_eq!(double_quoted, "Cookie: <REDACTED>");
    assert!(!double_quoted.contains("abc"), "{double_quoted}");
    assert!(!double_quoted.contains("mysecret_csrf"), "{double_quoted}");

    let single_quoted = redact_text("Cookie: session_id='abc'; csrf=mysecret_csrf", &ctx);
    assert_eq!(single_quoted, "Cookie: <REDACTED>");
    assert!(!single_quoted.contains("abc"), "{single_quoted}");
    assert!(!single_quoted.contains("mysecret_csrf"), "{single_quoted}");

    let set_cookie = redact_text(
        "Set-Cookie: session_id=\"abc\"; csrf=mysecret_csrf; HttpOnly",
        &ctx,
    );
    assert_eq!(set_cookie, "Set-Cookie: <REDACTED>");
    assert!(!set_cookie.contains("mysecret_csrf"), "{set_cookie}");

    let outer_single = redact_text("curl -H 'Cookie: sid=xyz; a=1'", &ctx);
    assert_eq!(outer_single, "curl -H 'Cookie: <REDACTED>'");

    let outer_single_inner_double = redact_text(
        "curl -H 'Cookie: session_id=\"abc\"; csrf=mysecret_csrf' https://example.com",
        &ctx,
    );
    assert_eq!(
        outer_single_inner_double,
        "curl -H 'Cookie: <REDACTED>' https://example.com"
    );

    let outer_double_escaped = redact_text(
        "curl -H \"Cookie: session_id=\\\"abc\\\"; csrf=mysecret_csrf\"",
        &ctx,
    );
    assert_eq!(outer_double_escaped, "curl -H \"Cookie: <REDACTED>\"");

    let cookie_escaped_inner =
        redact_text("Cookie: session_id=\"a\\\"b\"; csrf=mysecret_csrf", &ctx);
    assert_eq!(cookie_escaped_inner, "Cookie: <REDACTED>");
}

#[test]
fn redacts_secrets_containing_escaped_quotes_and_even_backslashes() {
    let ctx = RedactionContext::default();
    let cases = [
        (
            "X-API-Key: \"foo\\\"bar\" trailing",
            "X-API-Key: \"<REDACTED>\" trailing",
        ),
        (
            "password=\"a\\\"b\" trailing",
            "password=\"<REDACTED>\" trailing",
        ),
        (
            "Cookie: \"a=\\\"1\\\"\" trailing",
            "Cookie: \"<REDACTED>\" trailing",
        ),
        (
            "X-API-Key: \"abc\\\\\" trailing",
            "X-API-Key: \"<REDACTED>\" trailing",
        ),
        (
            "X-API-Key: \"abc\\\\\\\"def\" trailing",
            "X-API-Key: \"<REDACTED>\" trailing",
        ),
    ];

    for (raw, expected) in cases {
        let cleaned = redact_text(raw, &ctx);
        assert_eq!(cleaned, expected, "unexpected output for `{raw}`");
    }
}

#[test]
fn redacts_comma_and_semicolon_delimited_home_paths_respecting_urls_and_utf8() {
    let ctx = RedactionContext::default();
    let raw = "\
paths=/tmp/a,/home/commauser/secret.key \
dirs=/var/tmp;/var/home/semiuser/id_rsa \
utf8=café,/home/üser_名/token.txt;日本語,/var/home/bob_🚀/key \
url=https://example.com/home/docs,https://example.org/var/home/guide";

    let cleaned = redact_text(raw, &ctx);
    assert!(!cleaned.contains("commauser"), "{cleaned}");
    assert!(!cleaned.contains("semiuser"), "{cleaned}");
    assert!(!cleaned.contains("üser_名"), "{cleaned}");
    assert!(!cleaned.contains("bob_🚀"), "{cleaned}");
    assert!(
        cleaned.contains("paths=/tmp/a,/home/<USER>/secret.key"),
        "{cleaned}"
    );
    assert!(
        cleaned.contains("dirs=/var/tmp;/var/home/<USER>/id_rsa"),
        "{cleaned}"
    );
    assert!(
        cleaned.contains("utf8=café,/home/<USER>/token.txt;日本語,/var/home/<USER>/key"),
        "{cleaned}"
    );
    assert!(
        cleaned.contains("url=https://example.com/home/docs,https://example.org/var/home/guide"),
        "{cleaned}"
    );
}

#[test]
fn redacts_json_and_single_quoted_auth_headers_preserving_delimiters() {
    let ctx = RedactionContext::default();
    let cases = [
        (
            r#"{"Authorization": "Bearer jwt_json_secret_999", "next": 1}"#,
            r#"{"Authorization": "Bearer <REDACTED>", "next": 1}"#,
            "jwt_json_secret_999",
        ),
        (
            r#"{"x-api-key":"secret123","Cookie": "sid=abc; csrf=xyz"}"#,
            r#"{"x-api-key":"<REDACTED>","Cookie": "<REDACTED>"}"#,
            "secret123",
        ),
        (
            "{'Authorization' : 'Bearer py_secret_456', 'not_cookie': 'harmless_val', 'my_x-api-key': 'ok'}",
            "{'Authorization' : 'Bearer <REDACTED>', 'not_cookie': 'harmless_val', 'my_x-api-key': 'ok'}",
            "py_secret_456",
        ),
        (
            r#"日志 {"Set-Cookie": "sid=top_secret_json; HttpOnly", "note": "café"}"#,
            r#"日志 {"Set-Cookie": "<REDACTED>", "note": "café"}"#,
            "top_secret_json",
        ),
    ];

    for (raw, expected, forbidden) in cases {
        let cleaned = redact_text(raw, &ctx);
        assert!(
            !cleaned.contains(forbidden),
            "leaked `{forbidden}` in `{cleaned}`"
        );
        assert_eq!(cleaned, expected, "unexpected output for `{raw}`");
    }
}
