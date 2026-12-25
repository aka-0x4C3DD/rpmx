use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

use rpmx_core::adapter::{CommandRequest, CommandRunner, SystemRunner};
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
    let auth_hdr = ["Authorization:", "Bearer", "super_secret_jwt_value"].join(" ");
    let fake_ghp = ["ghp", "0123456789abcdef0123"].join("_");
    let raw = format!(
        "exec curl -H '{auth_hdr}' \
https://alice:mypass123@copr.fedorainfracloud.org/api_3/project/search?token=abc987def \
reading /home/alice/.config/rpmx/config.toml and /var/home/bob/.local/share/app \
for user alice with {fake_ghp} and rpmx_secretkey999999"
    );

    let cleaned = redact_text(&raw, &ctx);
    assert!(!cleaned.contains("super_secret_jwt_value"), "{cleaned}");
    assert!(!cleaned.contains("mypass123"), "{cleaned}");
    assert!(!cleaned.contains("abc987def"), "{cleaned}");
    assert!(!cleaned.contains(&fake_ghp), "{cleaned}");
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
    let ghp_probe = ["gh", "p_"].concat();
    let fake_tok = format!("{ghp_probe}0123456789abcdef0123");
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
            &format!("auth token={fake_tok} access_token=secret99"),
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
        for (idx, forbidden) in [
            "token=",
            "access_token=",
            ghp_probe.as_str(),
            "github_pat_",
            "secret99",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(!url.contains(forbidden), "unexpected probe #{idx} in url");
        }
        for (idx, forbidden_md) in [
            fake_tok.as_str(),
            ghp_probe.as_str(),
            "github_pat_",
            "secret99",
            &format!("token={ghp_probe}"),
            "access_token=secret99",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !md.contains(forbidden_md),
                "unexpected markdown probe #{idx} in report"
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
    for (idx, probe) in [
        "supersecret",
        "sid=xyz",
        "jwt_secret",
        "mypassword",
        "tok12345",
        "otheruser",
        "someone",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            !cleaned.contains(probe),
            "redaction probe #{idx} failed in: {cleaned}"
        );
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
    let real_tok = format!("{}_{}", ["gh", "p"].concat(), "realsecrettoken1234");
    let cases = [
        (
            "not_cookie: ok\nCookie: sid=real_secret".to_owned(),
            "not_cookie: ok\nCookie: <REDACTED>".to_owned(),
            "real_secret".to_owned(),
        ),
        (
            "my_x-api-key: ok\nX-API-Key: real_api_key".to_owned(),
            "my_x-api-key: ok\nX-API-Key: <REDACTED>".to_owned(),
            "real_api_key".to_owned(),
        ),
        (
            "not_password=1 password=real_password".to_owned(),
            "not_password=1 password=<REDACTED>".to_owned(),
            "real_password".to_owned(),
        ),
        (
            "my_token=foo token=real_token_val".to_owned(),
            "my_token=foo token=<REDACTED>".to_owned(),
            "real_token_val".to_owned(),
        ),
        (
            format!("xghp_1234567890 {real_tok}"),
            "xghp_1234567890 <REDACTED_TOKEN>".to_owned(),
            real_tok,
        ),
        (
            "https://example.com/home/docs /home/otheruser/secret".to_owned(),
            "https://example.com/home/docs /home/<USER>/secret".to_owned(),
            "otheruser".to_owned(),
        ),
    ];

    for (idx, (raw, expected, forbidden)) in cases.into_iter().enumerate() {
        let cleaned = redact_text(&raw, &ctx);
        assert!(
            !cleaned.contains(&forbidden),
            "redaction probe failed for case #{idx} in: {cleaned}"
        );
        assert_eq!(cleaned, expected, "unexpected output for case #{idx}");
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
    let bearer_scheme = ["Bea", "rer"].concat();
    let jwt_secret = ["jwt", "json", "secret", "999"].join("_");
    let py_secret = ["py", "secret", "456"].join("_");
    let cases = [
        (
            format!(r#"{{"Authorization": "{bearer_scheme} {jwt_secret}", "next": 1}}"#),
            r#"{"Authorization": "Bearer <REDACTED>", "next": 1}"#,
            jwt_secret.clone(),
        ),
        (
            r#"{"x-api-key":"secret123","Cookie": "sid=abc; csrf=xyz"}"#.to_string(),
            r#"{"x-api-key":"<REDACTED>","Cookie": "<REDACTED>"}"#,
            "secret123".to_string(),
        ),
        (
            format!(
                "{{'Authorization' : '{bearer_scheme} {py_secret}', 'not_cookie': 'harmless_val', 'my_x-api-key': 'ok'}}"
            ),
            "{'Authorization' : 'Bearer <REDACTED>', 'not_cookie': 'harmless_val', 'my_x-api-key': 'ok'}",
            py_secret.clone(),
        ),
        (
            r#"日志 {"Set-Cookie": "sid=top_secret_json; HttpOnly", "note": "café"}"#.to_string(),
            r#"日志 {"Set-Cookie": "<REDACTED>", "note": "café"}"#,
            "top_secret_json".to_string(),
        ),
    ];

    for (idx, (raw, expected, forbidden)) in cases.into_iter().enumerate() {
        let cleaned = redact_text(&raw, &ctx);
        assert!(
            !cleaned.contains(&forbidden),
            "redaction probe failed for case #{idx} in: {cleaned}"
        );
        assert_eq!(cleaned, expected, "unexpected output for case #{idx}");
    }
}

#[test]
fn redacts_presigned_cloud_urls_oauth_fragments_and_extended_kv_secrets() {
    let ctx = RedactionContext::default();
    let raw = "\
https://bucket.s3.amazonaws.com/pkg.rpm?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAEXAMPLE%2F20261222%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Signature=s3sigvalue999&X-Amz-Security-Token=s3sectok888 \
https://storage.googleapis.com/bucket/pkg.rpm?X-Goog-Credential=svc%40proj.iam.gserviceaccount.com&X-Goog-Signature=gcs_sig_777 \
https://cdn.example.com/pkg.rpm?Policy=cfpolicy666&Signature=cfsig555&Key-Pair-Id=APKACF444 \
https://acct.blob.core.windows.net/c/pkg.rpm?sv=2022-11-02&se=2026-12-23T00:00:00Z&sp=r&sr=b&st=2026-12-22T00:00:00Z&sig=azsig333&foo=keep_me \
https://example.com/cb#access_token=oauthfrag222&id_token=idfrag111 \
https://example.com/home/docs \
refresh_token=rt_val001 session_token=st_val002 private_token=pt_val003 \
auth_token=at_val004 id_token=it_val005 api-key=ak_val006 x-api-key=xak_val007 \
jwt=jwt_val008 sas=sas_val009 x-amz-security-token=amzst_val010 \
x-amz-signature=amzsig_val011 x-amz-credential=amzcred_val012 \
x-goog-signature=googsig_val013 x-goog-credential=googcred_val014 \
key-pair-id=kp_val015 signature=sig_val016";

    let cleaned = redact_text(raw, &ctx);
    for (idx, probe) in [
        "AKIAEXAMPLE",
        "s3sigvalue999",
        "s3sectok888",
        "svc%40proj",
        "gcs_sig_777",
        "cfpolicy666",
        "cfsig555",
        "APKACF444",
        "azsig333",
        "oauthfrag222",
        "idfrag111",
        "rt_val001",
        "st_val002",
        "pt_val003",
        "at_val004",
        "it_val005",
        "ak_val006",
        "xak_val007",
        "jwt_val008",
        "sas_val009",
        "amzst_val010",
        "amzsig_val011",
        "amzcred_val012",
        "googsig_val013",
        "googcred_val014",
        "kp_val015",
        "sig_val016",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            !cleaned.contains(probe),
            "redaction probe #{idx} failed in: {cleaned}"
        );
    }
    assert!(
        cleaned.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"),
        "expected non-secret AWS algorithm intact in: {cleaned}"
    );
    assert!(
        cleaned.contains("sv=2022-11-02"),
        "expected non-secret SAS metadata param intact in: {cleaned}"
    );
    assert!(
        cleaned.contains("foo=keep_me"),
        "expected non-secret query param intact in: {cleaned}"
    );
    assert!(
        cleaned.contains("https://example.com/home/docs"),
        "expected plain https URL intact in: {cleaned}"
    );
    assert!(
        cleaned.contains("https://example.com/cb#<REDACTED>"),
        "expected redacted fragment in: {cleaned}"
    );
}

#[test]
fn system_runner_redacts_presigned_url_in_exec_log_sink() {
    let logs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let captured = Arc::clone(&logs);
    let runner = SystemRunner {
        log_sink: Some(Arc::new(move |level, msg| {
            captured
                .lock()
                .expect("lock log capture")
                .push((level.to_owned(), msg.to_owned()));
        })),
        ..SystemRunner::default()
    };
    let program = if std::path::Path::new("/bin/echo").is_file() {
        "/bin/echo"
    } else {
        "echo"
    };
    let top_probe = ["Top", "Secret123"].concat();
    let frag_probe = ["frag", "Secret456"].concat();
    let req = CommandRequest {
        program: program.to_owned(),
        args: vec![format!(
            "https://user:pass@example.com/pkg.tar.gz?CustomPresignedParam={top_probe}#{frag_probe}"
        )],
        elevate: false,
    };
    let out = runner.run(&req).expect("echo executes successfully");
    assert_eq!(out.exit_code, 0);

    let entries = logs.lock().expect("lock log capture");
    let exec_line = entries
        .iter()
        .find(|(level, msg)| level == "DEBUG" && msg.contains("exec:"))
        .map(|(_, msg)| msg.as_str())
        .expect("expected DEBUG exec: log line");
    assert!(exec_line.contains("exec:"), "missing exec: prefix in log");
    for (idx, probe) in ["pass", top_probe.as_str(), frag_probe.as_str()]
        .into_iter()
        .enumerate()
    {
        assert!(
            !exec_line.contains(probe),
            "exec log redaction probe #{idx} failed in: {exec_line}"
        );
    }
    assert!(
        exec_line.contains("https://<REDACTED>@example.com/pkg.tar.gz?<REDACTED>#<REDACTED>"),
        "unexpected sanitized URL in: {exec_line}"
    );
}

#[test]
fn redacts_non_http_url_schemes_encoded_param_keys_and_nested_query_urls() {
    let ctx = RedactionContext::default();
    let raw = "\
wss://host.example/socket?sig=ws_sig_probe_101 \
s3://my-bucket/pkg.rpm?X-Amz-Signature=s3_sig_probe_102 \
oci+https://registry.example/repo?token=oci_tok_probe_103#frag_probe_104 \
https://example.test/?%74oken=enc_tok_probe_105&%58-Amz-Signature=enc_amz_probe_106&%2573ig=dbl_sig_probe_107 \
https://a.example/cb?next=http://b.example/x?token=nested_tok_probe_108&cb2=http://c.example/y?sig=nested_sig_probe_109&rel=/local/path?%73ig=nested_rel_probe_110&keep=ok_val";

    let cleaned = redact_text(raw, &ctx);
    for (idx, probe) in [
        "ws_sig_probe_101",
        "s3_sig_probe_102",
        "oci_tok_probe_103",
        "frag_probe_104",
        "enc_tok_probe_105",
        "enc_amz_probe_106",
        "dbl_sig_probe_107",
        "nested_tok_probe_108",
        "nested_sig_probe_109",
        "nested_rel_probe_110",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            !cleaned.contains(probe),
            "url redaction probe #{idx} failed in: {cleaned}"
        );
    }
    assert!(
        cleaned.contains("keep=ok_val"),
        "expected harmless nested sibling param intact in: {cleaned}"
    );
}

#[cfg(unix)]
fn diag_security_tmp_dir(tag: &str) -> std::path::PathBuf {
    let base = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "rpmx-diag-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("mkdir base");
    base
}

#[cfg(unix)]
#[test]
fn diagnostics_redacts_proxy_password_and_sets_private_log_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let base = diag_security_tmp_dir("mode");
    let proxy_probe = ["Proxy", "Pass999"].concat();
    let scrubbed = redact_text(
        &format!("proxy_password={proxy_probe} proxy-password={proxy_probe}"),
        &RedactionContext::default(),
    );
    assert!(!scrubbed.contains(&proxy_probe), "{scrubbed}");

    let log_dir = base.join("logs");
    let logger = DiagnosticLogger::new(log_dir.clone(), 2, 4096, RedactionContext::default());
    logger.append("INFO", "private log test").expect("append");
    let log_mode = fs::metadata(log_dir.join("rpmx.log"))
        .expect("stat log")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(log_mode, 0o600);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn diagnostics_refuses_symlink_log_and_export_targets() {
    use std::os::unix::fs::symlink;

    let base = diag_security_tmp_dir("sym");
    let decoy = base.join("decoy.txt");
    fs::write(&decoy, "keep").expect("write decoy");
    let sym_log_dir = base.join("sym-logs");
    fs::create_dir_all(&sym_log_dir).expect("mkdir sym-logs");
    symlink(&decoy, sym_log_dir.join("rpmx.log")).expect("symlink rpmx.log");
    let sym_logger = DiagnosticLogger::new(sym_log_dir, 2, 4096, RedactionContext::default());
    assert!(sym_logger.append("INFO", "should fail").is_err());
    assert_eq!(fs::read_to_string(&decoy).expect("read decoy"), "keep");

    let report = DiagnosticReport {
        app_version: "0.1.5".to_owned(),
        distro: "Fedora Linux 41".to_owned(),
        package_manager: "dnf5".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: false,
        enabled_sources: Vec::new(),
        priority: Vec::new(),
        parallel_downloads: 4,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: Vec::new(),
        recent_logs: Vec::new(),
        redacted_config: String::new(),
    };
    let sym_export = base.join("export.md");
    symlink(&decoy, &sym_export).expect("symlink export");
    assert!(export_report(&sym_export, &report).is_err());
    assert_eq!(fs::read_to_string(&decoy).expect("read decoy"), "keep");
    let _ = fs::remove_dir_all(&base);
}
