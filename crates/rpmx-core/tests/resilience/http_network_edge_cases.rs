#![cfg(all(
    unix,
    feature = "provider-tarball",
    feature = "provider-github-releases"
))]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rpmx_core::adapter::{BackendError, ListFilter, MutatingOp, SystemRunner};
use rpmx_core::config::RpmxConfig;
use rpmx_core::diagnostics::{
    DiagnosticLogger, RedactionContext, collect_diagnostics, export_report,
};
use rpmx_core::source::{SourceProvider, TarballPaths, TarballProvider};
use rpmx_core::state::{StatePaths, StateScope};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static STAGE_DIR_GUARD: Mutex<()> = Mutex::new(());

fn temp_dir(prefix: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_demo_tar_gz(base: &Path, tool_name: &str) -> (Vec<u8>, String) {
    let stage = base.join("pkg-stage").join(format!("{tool_name}-1.0"));
    fs::create_dir_all(stage.join("bin")).expect("mkdir bin");
    let bin = stage.join("bin").join(tool_name);
    fs::write(&bin, "#!/bin/sh\necho http-demo-ok\n").expect("write bin");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod bin");

    let archive = base.join(format!("{tool_name}-1.0.tar.gz"));
    let parent = stage.parent().expect("stage parent");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(parent)
        .arg(format!("{tool_name}-1.0"))
        .status()
        .expect("run tar -czf");
    assert!(status.success(), "tar -czf failed");

    let out = Command::new("sha256sum")
        .arg(&archive)
        .output()
        .expect("run sha256sum");
    assert!(out.status.success(), "sha256sum failed");
    let sha = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("sha hex")
        .to_owned();
    let bytes = fs::read(&archive).expect("read archive bytes");
    (bytes, sha)
}

fn count_process_stage_dirs() -> usize {
    let prefix = format!("rpmx-stage-{}-", std::process::id());
    fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .count()
}

struct TestHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestHttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback HTTP port");
        let port = listener.local_addr().expect("local addr").port();
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0_u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        handler(path, &mut stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn tarball_http_302_redirect_valid_and_sha256_mismatch() {
    let _guard = STAGE_DIR_GUARD.lock().expect("stage guard");
    let base = temp_dir("rpmx-http-302");
    let (archive_bytes, valid_sha) = build_demo_tar_gz(&base, "redirtool");
    let bytes_clone = archive_bytes.clone();

    let server = TestHttpServer::start(move |path, stream| {
        if path.starts_with("/redirect/") {
            let resp = concat!(
                "HTTP/1.1 302 Found\r\n",
                "Location: /payload/redirtool-1.0.tar.gz\r\n",
                "Content-Length: 0\r\n",
                "Connection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
        } else if path == "/payload/redirtool-1.0.tar.gz" {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes_clone.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&bytes_clone);
        } else {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let runner = SystemRunner::default();
    let url = format!(
        "http://127.0.0.1:{}/redirect/redirtool-1.0.tar.gz",
        server.port
    );

    let ok_paths = TarballPaths {
        prefix: base.join("ok-prefix"),
        state: StatePaths {
            user_db: base.join("ok-user.db"),
            system_db: base.join("ok-sys.db"),
        },
    };
    let ok_provider =
        TarballProvider::with_paths(StateScope::User, ok_paths.clone(), Some(valid_sha), &runner);
    ok_provider
        .apply(&MutatingOp::Install {
            target: url.clone(),
        })
        .expect("302 redirect install with valid sha256 must succeed");
    assert!(ok_paths.prefix.join("bin/redirtool").is_file());
    assert_eq!(
        ok_provider
            .list(ListFilter::Installed)
            .expect("list ok")
            .len(),
        1
    );

    let bad_paths = TarballPaths {
        prefix: base.join("bad-prefix"),
        state: StatePaths {
            user_db: base.join("bad-user.db"),
            system_db: base.join("bad-sys.db"),
        },
    };
    let bad_sha = "0".repeat(64);
    let bad_provider =
        TarballProvider::with_paths(StateScope::User, bad_paths.clone(), Some(bad_sha), &runner);
    let err = bad_provider
        .apply(&MutatingOp::Install { target: url })
        .expect_err("mismatched sha256 must fail cleanly");
    assert!(
        err.to_string().to_ascii_lowercase().contains("sha256")
            || err.to_string().to_ascii_lowercase().contains("checksum"),
        "expected sha256 mismatch error, got {err}"
    );
    assert!(!bad_paths.prefix.join("bin/redirtool").exists());
    assert_eq!(
        bad_provider
            .list(ListFilter::Installed)
            .expect("list bad")
            .len(),
        0
    );
    assert_eq!(count_process_stage_dirs(), 0);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn tarball_http_429_and_truncated_stream_leave_no_artifacts() {
    let _guard = STAGE_DIR_GUARD.lock().expect("stage guard");
    let base = temp_dir("rpmx-http-err");
    let (archive_bytes, _) = build_demo_tar_gz(&base, "trunc");
    let partial = archive_bytes[..archive_bytes.len().min(64)].to_vec();

    let server = TestHttpServer::start(move |path, stream| {
        if path.starts_with("/rate-limit/") {
            let _ = stream.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        } else if path.starts_with("/truncated/") {
            let hdr = b"HTTP/1.1 200 OK\r\nContent-Length: 8192\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(hdr);
            let _ = stream.write_all(&partial);
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
        }
    });

    let runner = SystemRunner::default();
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);

    let rl_err = provider
        .apply(&MutatingOp::Install {
            target: format!("http://127.0.0.1:{}/rate-limit/rl-1.0.tar.gz", server.port),
        })
        .expect_err("429 response must fail cleanly");
    assert_ne!(
        rl_err.to_string().trim(),
        "",
        "429 response error message must be non-empty"
    );

    let trunc_err = provider
        .apply(&MutatingOp::Install {
            target: format!(
                "http://127.0.0.1:{}/truncated/trunc-1.0.tar.gz",
                server.port
            ),
        })
        .expect_err("truncated TCP stream must fail cleanly");
    assert_ne!(
        trunc_err.to_string().trim(),
        "",
        "truncated stream error message must be non-empty"
    );

    assert!(!paths.prefix.join("bin/trunc").exists());
    assert!(!paths.prefix.join("bin/rl").exists());
    assert_eq!(
        provider
            .list(ListFilter::Installed)
            .expect("empty installed list")
            .len(),
        0
    );
    assert_eq!(
        count_process_stage_dirs(),
        0,
        "truncated or HTTP-failed downloads must leave zero rpmx-stage-* dirs"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn tarball_http_stalled_response_aborts_on_runner_timeout() {
    let _guard = STAGE_DIR_GUARD.lock().expect("stage guard");
    let base = temp_dir("rpmx-http-stall");
    let stop_stall = Arc::new(AtomicBool::new(false));
    let stop_stall_bg = Arc::clone(&stop_stall);

    let server = TestHttpServer::start(move |_path, stream| {
        for _ in 0..50 {
            if stop_stall_bg.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = stream.shutdown(Shutdown::Both);
    });

    let runner = SystemRunner {
        timeout: Some(Duration::from_secs(1)),
        ..SystemRunner::default()
    };
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);

    let started = Instant::now();
    let err = provider
        .apply(&MutatingOp::Install {
            target: format!("http://127.0.0.1:{}/stall-1.0.tar.gz", server.port),
        })
        .expect_err("stalled HTTP transfer must abort cleanly on SystemRunner timeout");
    let elapsed = started.elapsed();
    stop_stall.store(true, Ordering::Relaxed);

    assert!(
        matches!(err, BackendError::CommandFailed { exit_code: 124, .. }),
        "expected timeout exit_code 124, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "stalled download abort took too long: {elapsed:?}"
    );
    assert!(!paths.prefix.join("bin").exists());
    assert_eq!(count_process_stage_dirs(), 0);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn https_proxy_userinfo_is_redacted_in_diagnostic_logger_and_report() {
    let base = temp_dir("rpmx-http-proxy-redact");
    let dead_listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let dead_port = dead_listener.local_addr().expect("addr").port();
    drop(dead_listener);

    let (user, pass) = ("alice", "s3cr3tPass");
    let proxy_url = format!("https://{user}:{pass}@127.0.0.1:{dead_port}");
    let curl_out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "1",
            "--max-time",
            "2",
            "https://example.invalid/demo-1.0.tar.gz",
        ])
        .env("HTTPS_PROXY", &proxy_url)
        .output()
        .expect("spawn curl with HTTPS_PROXY");
    assert!(
        !curl_out.status.success(),
        "unreachable proxy must fail curl"
    );

    let log_dir = base.join("logs");
    let logger = DiagnosticLogger::new(
        log_dir.clone(),
        3,
        100,
        RedactionContext {
            username: Some("tester".to_owned()),
            home_dir: Some("/home/tester".to_owned()),
        },
    );
    let raw_stderr = String::from_utf8_lossy(&curl_out.stderr);
    logger
        .append(
            "ERROR",
            &format!("download failed via HTTPS_PROXY={proxy_url}: {raw_stderr}"),
        )
        .expect("append diagnostic log");

    let log_contents = fs::read_to_string(log_dir.join("rpmx.log")).expect("read rpmx.log");
    assert!(
        log_contents.contains(&format!("https://<REDACTED>@127.0.0.1:{dead_port}")),
        "expected redacted proxy host preserved in rpmx.log: {log_contents}"
    );
    assert!(
        !log_contents.contains("s3cr3tPass") && !log_contents.contains("alice:"),
        "proxy credentials leaked into rpmx.log: {log_contents}"
    );

    let report = collect_diagnostics(&RpmxConfig::default(), &logger, 50);
    let export_path = base.join("diag-export.md");
    export_report(&export_path, &report).expect("export diagnostic report");
    let exported = fs::read_to_string(&export_path).expect("read exported report");
    assert!(
        exported.contains(&format!("https://<REDACTED>@127.0.0.1:{dead_port}")),
        "expected redacted proxy host preserved in export: {exported}"
    );
    assert!(
        !exported.contains("s3cr3tPass") && !exported.contains("alice:"),
        "proxy credentials leaked into exported diagnostics: {exported}"
    );

    let _ = fs::remove_dir_all(&base);
}
