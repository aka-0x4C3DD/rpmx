//! Bounded remote HTTPS and Flathub API v2 icon fetching and image validation.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use super::icons::{cached_flathub_icon_candidates, is_valid_flatpak_app_id};

const MAX_ICON_BYTES: &str = "2097152";
const MAX_FLATHUB_JSON_BYTES: &str = "524288";

fn extract_image_ext(url: &str) -> String {
    let path_part = url.split('?').next().unwrap_or(url);
    Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| matches!(e.as_str(), "png" | "svg" | "jpg" | "jpeg" | "webp" | "jxl"))
        .unwrap_or_else(|| "png".to_owned())
}

/// Maps an HTTPS icon URL to a safe single-segment cache filename (`icon-<hash>.<ext>`).
#[must_use]
pub fn cached_icon_filename(url: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("icon-{hash:016x}.{}", extract_image_ext(url))
}

fn has_binary_image_magic(head: &[u8]) -> bool {
    const JXL_BOX: [u8; 12] = [
        0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
    ];
    let is_png_or_jpeg =
        head.starts_with(b"\x89PNG\r\n\x1a\n") || head.starts_with(&[0xFF, 0xD8, 0xFF]);
    let is_webp = head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP";
    let is_jxl =
        head.starts_with(&[0xFF, 0x0A]) || (head.len() >= 12 && head.starts_with(&JXL_BOX));
    is_png_or_jpeg || is_webp || is_jxl
}

fn looks_like_svg_header(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let lower = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if lower.contains("<html") {
        return false;
    }
    let has_xml_lead = lower.starts_with("<?xml")
        || lower.starts_with("<!--")
        || lower.starts_with("<!doctype svg");
    lower.starts_with("<svg") || (has_xml_lead && lower.contains("<svg"))
}

fn read_image_header_from(reader: &mut impl Read, buf: &mut [u8; 512]) -> Option<usize> {
    let mut total = 0_usize;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    (total >= 8).then_some(total)
}

fn read_image_header(path: &Path, buf: &mut [u8; 512]) -> Option<usize> {
    let mut file = fs::File::open(path).ok()?;
    read_image_header_from(&mut file, buf)
}

/// Validates that `path` is a non-empty file beginning with a recognized image signature
/// (`PNG`, `JPEG`, `WebP`, `JXL`, or `SVG`), rejecting HTML error pages, plain text, and
/// truncated `<8`-byte files.
#[must_use]
pub fn looks_like_valid_cached_image(path: &Path) -> bool {
    let mut buf = [0_u8; 512];
    let Some(total) = read_image_header(path, &mut buf) else {
        return false;
    };
    let head = &buf[..total];
    has_binary_image_magic(head) || looks_like_svg_header(head)
}

/// Downloads up to `max_concurrent` remote HTTPS icons into `cache_dir` atomically using `curl`.
pub fn spawn_remote_icon_downloads<F>(
    urls: Vec<String>,
    cache_dir: PathBuf,
    max_concurrent: usize,
    on_complete: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    spawn_remote_and_flathub_icon_downloads(
        urls,
        Vec::new(),
        cache_dir,
        max_concurrent,
        on_complete,
    );
}

#[derive(Clone)]
enum FetchJob {
    Url(String),
    Flathub(String),
}

fn run_fetch_job(job: &FetchJob, dir: &Path) -> bool {
    match job {
        FetchJob::Url(url) => fetch_https_icon(url, dir).is_some(),
        FetchJob::Flathub(app_id) => fetch_flathub_appstream_icon(app_id, dir).is_some(),
    }
}

/// Downloads direct HTTPS icons and Flathub API v2 icons into `cache_dir` atomically.
pub fn spawn_remote_and_flathub_icon_downloads<F>(
    urls: Vec<String>,
    flathub_app_ids: Vec<String>,
    cache_dir: PathBuf,
    max_concurrent: usize,
    on_complete: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    let workers = max_concurrent.clamp(1, 4);
    thread::spawn(move || {
        let mut jobs: Vec<FetchJob> = urls.into_iter().map(FetchJob::Url).collect();
        jobs.extend(flathub_app_ids.into_iter().map(FetchJob::Flathub));

        let mut downloaded = 0_usize;
        for chunk in jobs.chunks(workers) {
            thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|job| {
                        let dir = &cache_dir;
                        scope.spawn(move || run_fetch_job(job, dir))
                    })
                    .collect();
                downloaded += handles
                    .into_iter()
                    .filter_map(|h| h.join().ok())
                    .filter(|&ok| ok)
                    .count();
            });
        }
        on_complete(downloaded);
    });
}

/// Fetches a Flatpak app icon from Flathub API v2 into `cache_dir` atomically.
#[must_use]
pub fn fetch_flathub_appstream_icon(app_id: &str, cache_dir: &Path) -> Option<PathBuf> {
    fetch_flathub_appstream_icon_with_program(
        "curl",
        "https://flathub.org/api/v2/appstream",
        app_id,
        cache_dir,
    )
}

fn is_valid_curl_program(curl_program: &str) -> bool {
    !curl_program.trim().is_empty()
        && !curl_program.starts_with('-')
        && !curl_program.bytes().any(|b| b.is_ascii_control())
}

fn is_safe_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && !url.starts_with('-')
        && !url.bytes().any(|b| b.is_ascii_control())
}

fn run_with_busy_retry(
    mut spawn: impl FnMut() -> std::io::Result<std::process::Output>,
) -> Option<std::process::Output> {
    let mut attempts = 0_u8;
    loop {
        match spawn() {
            Ok(out) => return Some(out),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 3 => {
                attempts += 1;
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

fn run_curl_with_retry(
    curl_program: &str,
    base_args: &[&str],
    extra_args: &[&OsStr],
) -> Option<std::process::Output> {
    if !is_valid_curl_program(curl_program) {
        return None;
    }
    run_with_busy_retry(|| {
        // nosemgrep: AIK_Rust-command-injection
        Command::new(curl_program)
            .args(base_args)
            .args(extra_args)
            .output()
    })
}

fn resolve_flathub_icon_url(curl_program: &str, api_base: &str, app_id: &str) -> Option<String> {
    let api_url = format!("{}/{}", api_base.trim_end_matches('/'), app_id.trim());
    let output = run_curl_with_retry(
        curl_program,
        &[
            "-fsSL",
            "--connect-timeout",
            "4",
            "--max-time",
            "6",
            "--max-filesize",
            MAX_FLATHUB_JSON_BYTES,
            "--proto",
            "=https",
        ],
        &[OsStr::new(&api_url)],
    )?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    parsed
        .get("icon")
        .and_then(serde_json::Value::as_str)
        .filter(|u| is_safe_https_url(u))
        .map(str::to_owned)
}

/// Fetches a Flatpak app icon from `api_base/<app_id>` using `curl_program` into `cache_dir`.
#[must_use]
pub fn fetch_flathub_appstream_icon_with_program(
    curl_program: &str,
    api_base: &str,
    app_id: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    if !is_valid_flatpak_app_id(app_id) || !is_safe_https_url(api_base) {
        return None;
    }
    if let Some(existing) = cached_flathub_icon_candidates(cache_dir, app_id)
        .into_iter()
        .find(|cand| looks_like_valid_cached_image(cand))
    {
        return Some(existing);
    }
    let icon_url = resolve_flathub_icon_url(curl_program, api_base, app_id)?;
    let ext = extract_image_ext(&icon_url);
    fs::create_dir_all(cache_dir).ok()?;
    let filename = format!("flathub-{}.{ext}", app_id.trim().to_ascii_lowercase());
    let dest = cache_dir.join(&filename);
    if looks_like_valid_cached_image(&dest) {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{filename}"));
    fetch_https_to_atomic_path(curl_program, &icon_url, &tmp, &dest)
}

/// Downloads a single HTTPS icon URL via `curl` into `cache_dir` atomically.
#[must_use]
pub fn fetch_https_icon(url: &str, cache_dir: &Path) -> Option<PathBuf> {
    fetch_https_icon_with_program("curl", url, cache_dir)
}

/// Downloads a single HTTPS icon URL using `curl_program` into `cache_dir` atomically.
#[must_use]
pub fn fetch_https_icon_with_program(
    curl_program: &str,
    url: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    if !is_safe_https_url(url) {
        return None;
    }
    fs::create_dir_all(cache_dir).ok()?;
    let file_name = cached_icon_filename(url);
    let dest = cache_dir.join(&file_name);
    if looks_like_valid_cached_image(&dest) {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{file_name}"));
    fetch_https_to_atomic_path(curl_program, url, &tmp, &dest)
}

fn fetch_https_to_atomic_path(
    curl_program: &str,
    url: &str,
    tmp: &Path,
    dest: &Path,
) -> Option<PathBuf> {
    // shortcut: uses curl rather than adding a pure-Rust HTTP/TLS crate tree; replace if offline sandboxing ever strips curl.
    let output = run_curl_with_retry(
        curl_program,
        &[
            "-fsSL",
            "--max-time",
            "8",
            "--max-filesize",
            MAX_ICON_BYTES,
            "--proto",
            "=https",
            "--output",
        ],
        &[tmp.as_os_str(), OsStr::new(url)],
    )?;
    if !output.status.success() || !tmp.is_file() {
        let _ = fs::remove_file(tmp);
        return None;
    }
    if fs::metadata(tmp).is_ok_and(|meta| meta.len() == 0) {
        let _ = fs::remove_file(tmp);
        return None;
    }
    fs::rename(tmp, dest).ok()?;
    Some(dest.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::scratch_test_dir;

    #[test]
    fn magic_and_svg_header_guards_validate_formats() {
        const JXL_BOX: [u8; 12] = [0, 0, 0, 12, b'J', b'X', b'L', b' ', 13, 10, 135, 10];
        assert!(has_binary_image_magic(&JXL_BOX));
        assert!(!has_binary_image_magic(&JXL_BOX[..11]));
        assert!(has_binary_image_magic(b"RIFF\0\0\0\0WEBP"));
        assert!(!has_binary_image_magic(b"RIFF\0\0\0\0WEB"));
        assert!(has_binary_image_magic(b"\x89PNG\r\n\x1a\n"));
        assert!(has_binary_image_magic(&[0xFF, 0xD8, 0xFF]));
        assert!(has_binary_image_magic(&[0xFF, 0x0A]));
        assert!(looks_like_svg_header(
            b"\xef\xbb\xbf <?xml version='1.0'?><svg/>"
        ));
        assert!(looks_like_svg_header(b"<!-- comment --><svg/>"));
        assert!(looks_like_svg_header(b"<!DOCTYPE svg PUBLIC '' ''><svg/>"));
        assert!(!looks_like_svg_header(b"<?xml version='1.0'?><div/>"));
        assert!(!looks_like_svg_header(b"<html><svg/></html>"));
    }

    #[test]
    fn curl_and_https_url_validators_reject_unsafe_inputs() {
        assert!(!is_valid_curl_program(""));
        assert!(!is_valid_curl_program("   "));
        assert!(!is_valid_curl_program("-s"));
        assert!(!is_valid_curl_program("/usr/bin/curl\n"));
        assert!(!is_valid_curl_program("/usr/bin/curl\0"));
        assert!(is_valid_curl_program("/usr/bin/curl"));

        assert!(is_safe_https_url("https://flathub.org/api/v2/appstream"));
        assert_eq!(
            cached_icon_filename("https://example.invalid/a.png"),
            "icon-552b1c50d4e20864.png"
        );
        for bad in [
            "",
            "http://flathub.org/icon.png",
            "-https://flathub.org/icon.png",
            "https://flathub.org/icon\n.png",
            "https://flathub.org/icon\0.png",
        ] {
            assert!(!is_safe_https_url(bad), "expected unsafe url: {bad}");
        }
    }

    #[test]
    fn flathub_fetch_guards_reject_insecure_api_and_failing_json_curl() {
        let dir = scratch_test_dir("fetch-flathub-guards");
        fs::write(dir.join("flathub-org.example.ok.png"), b"\x89PNG\r\n\x1a\n").expect("write");
        assert_eq!(
            fetch_flathub_appstream_icon_with_program(
                "true",
                "http://insecure.invalid",
                "org.example.Ok",
                &dir,
            ),
            None
        );
        let fail_curl = dir.join("fail-json.sh");
        fs::write(
            &fail_curl,
            "#!/bin/sh\nprintf '%s' '{\"icon\":\"https://dl.flathub.org/a.svg\"}'\nexit 22\n",
        )
        .expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fail_curl, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        assert_eq!(
            resolve_flathub_icon_url(
                &fail_curl.to_string_lossy(),
                "https://flathub.org/api/v2/appstream",
                "org.example.Ok",
            ),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_image_header_handles_interrupted_full_buf_and_non_eintr_errors() {
        struct MockRead(u8);
        impl Read for MockRead {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if out.is_empty() {
                    return Err(std::io::Error::other("unexpected empty slice read"));
                }
                self.0 += 1;
                match (self.0, out.len()) {
                    (1, _) => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                    (2, n) => {
                        out[..n].fill(b'A');
                        Ok(n)
                    }
                    _ => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
                }
            }
        }
        let mut buf = [0_u8; 512];
        assert_eq!(
            read_image_header_from(&mut MockRead(0), &mut buf),
            Some(512)
        );
        assert_eq!(read_image_header_from(&mut MockRead(2), &mut buf), None);
    }

    #[test]
    fn run_fetch_job_handles_url_and_flathub_jobs() {
        let dir = scratch_test_dir("fetch-priv-job");
        let valid_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let url = "https://example.invalid/priv-job-1.png";
        fs::write(dir.join(cached_icon_filename(url)), valid_png).expect("write url");
        fs::write(dir.join("flathub-org.example.privjob.png"), valid_png).expect("write fh");

        assert!(run_fetch_job(&FetchJob::Url(url.to_owned()), &dir));
        let bad_url = FetchJob::Url("http://bad.invalid/a.png".to_owned());
        assert!(!run_fetch_job(&bad_url, &dir));
        let fh_ok = FetchJob::Flathub("org.example.PrivJob".to_owned());
        assert!(run_fetch_job(&fh_ok, &dir));
        let fh_bad = FetchJob::Flathub("invalid_id".to_owned());
        assert!(!run_fetch_job(&fh_bad, &dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_https_to_atomic_path_validates_curl_program() {
        let dir = scratch_test_dir("fetch-priv-curl");
        let ok_curl = dir.join("ok-curl.sh");
        let script = "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=$2; shift; done\nprintf '<svg xmlns=\"http://www.w3.org/2000/svg\"/>' > \"$out\"\n";
        fs::write(&ok_curl, script).expect("write");
        let bad_curl = dir.join("curl\tbad");
        fs::copy(&ok_curl, &bad_curl).expect("copy");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&ok_curl, p.clone()).expect("chmod");
            fs::set_permissions(&bad_curl, p).expect("chmod");
        }
        let icon_url = "https://dl.flathub.org/i.svg";
        let (ok_s, bad_s) = (ok_curl.to_string_lossy(), bad_curl.to_string_lossy());
        assert!(
            fetch_https_to_atomic_path(&bad_s, icon_url, &dir.join("t1"), &dir.join("d1"))
                .is_none()
        );
        assert!(
            fetch_https_to_atomic_path(&ok_s, icon_url, &dir.join("t2"), &dir.join("d2")).is_some()
        );
        let fail_out = dir.join("fail-with-out.sh");
        fs::write(
            &fail_out,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=$2; shift; done\nprintf '<svg xmlns=\"http://www.w3.org/2000/svg\"/>' > \"$out\"\nexit 22\n",
        )
        .expect("write fail-out");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fail_out, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let (t3, d3) = (dir.join("t3"), dir.join("d3"));
        assert!(
            fetch_https_to_atomic_path(&fail_out.to_string_lossy(), icon_url, &t3, &d3).is_none()
        );
        assert!(!t3.exists() && !d3.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_with_busy_retry_handles_etxtbsy_and_fatal_errors() {
        let ok_out = Command::new("true").output().expect("run true");

        let mut fatal_calls = 0_u8;
        let fatal = run_with_busy_retry(|| {
            fatal_calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert!(fatal.is_none() && fatal_calls == 1);

        let mut rec_calls = 0_u8;
        let recovered = run_with_busy_retry(|| {
            rec_calls += 1;
            if rec_calls <= 3 {
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(ok_out.clone())
            }
        });
        assert!(recovered.is_some() && rec_calls == 4);

        let mut exhaust_calls = 0_u8;
        let exhausted = run_with_busy_retry(|| {
            exhaust_calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
        });
        assert!(exhausted.is_none() && exhaust_calls == 4);
    }
}
