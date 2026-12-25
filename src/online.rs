//! Minimal online helper: HTTP through the system `curl` binary, request
//! throttling per service, URL encoding and cache-key helpers.
//!
//! Volna deliberately avoids pulling an HTTP/TLS stack into the binary. The
//! online features are optional, so shelling out to `curl` keeps the build
//! small and gives proper timeouts and redirect handling out of the box.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const USER_AGENT: &str = "Volna/0.2 (terminal music player)";

/// Percent-encodes a query component (RFC 3986 unreserved characters kept).
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Stable 64-bit FNV-1a hash rendered as hex; used for cache file names.
pub fn cache_key(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Version misses independently of successful cache entries. Older releases
/// could persist transient/invalid responses as misses; leave those files
/// untouched but stop letting them suppress a new lookup.
pub(crate) fn media_miss_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.miss-v2"))
}

pub(crate) fn recent_media_miss(path: &Path) -> bool {
    const RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < RETRY_AFTER)
}

fn throttle_map() -> &'static Mutex<HashMap<String, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Blocks the calling worker thread until `interval` has elapsed since the
/// previous request for `service`. Keeps API quotas respected when browsing
/// several tracks that need online lookups in quick succession.
pub fn throttle(service: &str, interval: Duration) {
    // Reserve the next slot while holding the lock so concurrent workers queue
    // behind each other instead of all waking up at the same instant.
    let now = Instant::now();
    let wait = {
        let mut map = throttle_map().lock().unwrap_or_else(|e| e.into_inner());
        let scheduled = map
            .get(service)
            .map(|last| (*last + interval).max(now))
            .unwrap_or(now);
        map.insert(service.to_string(), scheduled);
        scheduled.saturating_duration_since(now)
    };
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}

/// True for HTTP 404/410 responses reported by curl's `-f` error message.
pub fn is_not_found_error(err: &str) -> bool {
    let err = err.trim();
    let message = err.strip_prefix("curl: (22) ").unwrap_or(err);
    matches!(
        message.strip_prefix("The requested URL returned error: "),
        Some("404" | "410")
    )
}

fn run_curl(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-fsSL")
        .arg("--connect-timeout")
        .arg("4")
        .arg("--max-time")
        .arg(timeout_secs.to_string())
        .arg("-A")
        .arg(USER_AGENT)
        .arg("--max-filesize")
        .arg(max_bytes.to_string());
    for (name, value) in headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("curl is not available: {err}"))?;
    let mut data = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_end(&mut data)
            .map_err(|err| format!("reading response: {err}"))?;
    }
    let status = child
        .wait()
        .map_err(|err| format!("waiting for curl: {err}"))?;
    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("request failed ({status})")
        } else {
            detail.to_string()
        });
    }
    if data.len() > max_bytes {
        return Err("response too large".into());
    }
    Ok(data)
}

/// Fetches a UTF-8 text resource with a timeout. Returns `Err` when curl is
/// unavailable, the request fails or the timeout fires.
pub fn http_get_text(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<String, String> {
    let bytes = run_curl(url, headers, timeout_secs, 4 * 1024 * 1024)?;
    String::from_utf8(bytes).map_err(|_| "response was not valid UTF-8".to_string())
}

/// Fetches binary content (cover art) with a size cap and timeout.
pub fn http_get_bytes(
    url: &str,
    headers: &[(&str, &str)],
    timeout_secs: u64,
) -> Result<Vec<u8>, String> {
    run_curl(url, headers, timeout_secs, 12 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_queries_and_hashes_stably() {
        assert_eq!(url_encode("Daft Punk"), "Daft%20Punk");
        assert_eq!(url_encode("Кино"), "%D0%9A%D0%B8%D0%BD%D0%BE");
        assert_eq!(cache_key("abc"), cache_key("abc"));
        assert_ne!(cache_key("abc"), cache_key("abd"));
        assert_eq!(cache_key("abc").len(), 16);
    }

    #[test]
    fn recognizes_not_found_errors() {
        assert!(is_not_found_error(
            "curl: (22) The requested URL returned error: 404"
        ));
        assert!(is_not_found_error("The requested URL returned error: 410"));
        assert!(!is_not_found_error("curl: (28) Operation timed out"));
    }

    #[test]
    fn throttle_serializes_fast_calls() {
        let start = Instant::now();
        throttle("volna-test-throttle", Duration::from_millis(30));
        throttle("volna-test-throttle", Duration::from_millis(30));
        assert!(start.elapsed() >= Duration::from_millis(25));
    }
}
