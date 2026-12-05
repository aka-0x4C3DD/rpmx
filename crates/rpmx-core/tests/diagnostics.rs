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
