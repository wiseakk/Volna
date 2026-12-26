//! Optional, user-initiated metadata search and downloads via the local slskd API.

use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod managed;

pub fn external_selected(config: &Path) -> bool {
    std::env::var_os("VOLNA_SLSKD_API_KEY").is_some() || config.join("slskd.key").is_file()
}

pub const QUERY_LIMIT: usize = 180;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Sanitized base name shown in the results list.
    pub name: String,
    pub size: u64,
    /// Full remote path as shared by the peer; required to enqueue a download.
    pub remote: String,
    /// Peer sharing the file; empty when slskd omits it.
    pub username: String,
}

pub type SearchResult = Result<Arc<[Hit]>, &'static str>;

/// Aggregate state of one download batch, derived from its transfers.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchProgress {
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub bytes: u64,
    pub total_bytes: u64,
    pub speed: f64,
    pub done: bool,
}

#[derive(Deserialize)]
struct SearchId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchState {
    is_complete: bool,
    #[serde(default)]
    responses: Vec<Peer>,
}

#[derive(Deserialize)]
struct Peer {
    #[serde(default)]
    username: String,
    #[serde(default)]
    files: Vec<RemoteFile>,
}

#[derive(Deserialize)]
struct RemoteFile {
    filename: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct EnqueueResponse {
    #[serde(default)]
    batch: Option<Batch>,
    #[serde(default)]
    failures: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    id: String,
    #[serde(default)]
    transfers: Vec<Transfer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Transfer {
    #[serde(default)]
    size: u64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    bytes_transferred: u64,
    #[serde(default)]
    average_speed: f64,
    #[serde(default)]
    removed: bool,
}

/// Resolves the local slskd endpoint (port + API key) for external mode.
pub fn endpoint(config_dir: &Path) -> Result<(u16, String), &'static str> {
    let port = match std::env::var("VOLNA_SLSKD_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .ok()
            .filter(|&value| value != 0)
            .ok_or("Invalid VOLNA_SLSKD_PORT")?,
        Err(std::env::VarError::NotPresent) => 5030,
        Err(_) => return Err("Invalid VOLNA_SLSKD_PORT"),
    };
    let key = match std::env::var("VOLNA_SLSKD_API_KEY") {
        Ok(key) => key,
        Err(std::env::VarError::NotPresent) => {
            let mut key = String::new();
            File::open(config_dir.join("slskd.key"))
                .and_then(|file| file.take(1024).read_to_string(&mut key))
                .map_err(|_| "Add a local slskd API key (see README)")?;
            key
        }
        Err(_) => return Err("Invalid slskd API key"),
    };
    let key = key.trim_matches([' ', '\t', '\r', '\n']);
    if !(16..=255).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("Invalid slskd API key");
    }
    Ok((port, key.to_string()))
}

pub fn search(query: &str, config_dir: &Path) -> SearchResult {
    let (port, key) = endpoint(config_dir)?;
    search_at(query, port, &key)
}

fn search_at(query: &str, port: u16, key: &str) -> SearchResult {
    let body = serde_json::json!({
        "searchText": query,
        "searchTimeout": 5000,
        "fileLimit": 200,
        "responseLimit": 40,
    });
    let started: SearchId = request(port, key, "/api/v0/searches", Some(&body.to_string()))?;
    if !valid_id(&started.id) {
        return Err("slskd returned an invalid search ID");
    }
    let route = format!("/api/v0/searches/{}?includeResponses=true", started.id);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let state: SearchState = request(port, key, &route, None)?;
        if state.is_complete {
            return Ok(results(state));
        }
        if Instant::now() >= deadline {
            return Err("Search timed out; try a more specific query");
        }
        std::thread::sleep(Duration::from_millis(330));
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Drops control characters and bidi/spacing overrides so remote names and
/// usernames can never inject into the terminal.
fn sanitize_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// Client-side guard mirroring slskd's own path checks: reject traversal
/// segments, control characters and oversized names before enqueueing.
fn valid_remote_path(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 4096
        && !name.chars().any(char::is_control)
        && !name.split(['/', '\\']).any(|segment| segment == "..")
}

fn valid_username(name: &str) -> bool {
    !name.is_empty() && name.len() <= 500 && !name.chars().any(char::is_control)
}

fn results(state: SearchState) -> Arc<[Hit]> {
    let mut hits = Vec::new();
    for peer in state.responses {
        let username = sanitize_text(&peer.username);
        let username = username.chars().take(64).collect::<String>();
        for file in peer.files {
            // Strip control/bidi characters first so a stray escape byte
            // cannot drop an otherwise valid file; traversal stays fatal.
            let remote = sanitize_text(&file.filename);
            if !valid_remote_path(&remote) {
                continue;
            }
            let name = remote.rsplit(['/', '\\']).next().unwrap_or_default();
            let Some((_, ext)) = name.rsplit_once('.') else {
                continue;
            };
            if !matches!(
                ext.to_ascii_lowercase().as_str(),
                "flac"
                    | "mp3"
                    | "opus"
                    | "ogg"
                    | "m4a"
                    | "aac"
                    | "wav"
                    | "alac"
                    | "aiff"
                    | "ape"
                    | "wv"
            ) || name.is_empty()
                || name.chars().count() > 512
            {
                continue;
            }
            hits.push(Hit {
                name: name.to_string(),
                size: file.size,
                remote,
                username: username.clone(),
            });
        }
    }
    hits.sort_unstable_by(|a, b| {
        let flac = |hit: &Hit| {
            hit.name
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("flac"))
        };
        flac(b)
            .cmp(&flac(a))
            .then(a.name.cmp(&b.name))
            .then(a.size.cmp(&b.size))
    });
    // Same display name and size from any peer counts as one result; the
    // first copy keeps its remote path and username for downloads.
    hits.dedup_by(|a, b| a.name == b.name && a.size == b.size);
    hits.truncate(160);
    hits.into()
}

/// Runs one fixed-route loopback request and returns the HTTP status plus
/// the response body. The API key travels through curl's stdin, never argv.
fn request_raw(
    port: u16,
    key: &str,
    route: &str,
    body: Option<&str>,
) -> Result<(u16, Vec<u8>), &'static str> {
    let mut curl = Command::new("curl");
    curl.args([
        "-q",
        "--silent",
        "--noproxy",
        "*",
        "--proto",
        "=http",
        "--connect-timeout",
        "1",
        "--max-time",
        "3",
        "--max-filesize",
        "2097152",
        "--header",
        "@-",
        "--write-out",
        "\n%{http_code}",
    ]);
    if let Some(body) = body {
        curl.args([
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            body,
        ]);
    }
    // Only numeric loopback + fixed API routes. No redirects, user curlrc, or proxy.
    let mut child = curl
        .arg(format!("http://127.0.0.1:{port}{route}"))
        .env_remove("VOLNA_SLSKD_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Soulseek requires curl")?;
    let wrote = writeln!(child.stdin.take().expect("piped stdin"), "X-API-Key: {key}");
    // Enforce the body cap even on curl versions that don't cap chunked bodies.
    let mut response = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(2_097_157)
        .read_to_end(&mut response);
    if read.is_err() || response.len() >= 2_097_157 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Could not read slskd response (2 MiB limit)");
    }
    let status = child.wait().map_err(|_| "Could not read slskd response")?;
    if status.code() == Some(63) {
        return Err("slskd response exceeds 2 MiB");
    }
    if wrote.is_err() || !status.success() {
        return Err("Cannot reach local slskd; check that it is running");
    }
    let Some(split) = response.iter().rposition(|b| *b == b'\n') else {
        return Err("Invalid slskd response");
    };
    let code = std::str::from_utf8(&response[split + 1..])
        .ok()
        .and_then(|code| code.trim().parse().ok())
        .ok_or("Invalid slskd response")?;
    Ok((code, response[..split].to_vec()))
}

fn request<T: serde::de::DeserializeOwned>(
    port: u16,
    key: &str,
    route: &str,
    body: Option<&str>,
) -> Result<T, &'static str> {
    let (status, body) = request_raw(port, key, route, body)?;
    match status {
        200 => serde_json::from_slice(&body).map_err(|_| "Invalid slskd response"),
        401 | 403 => Err("slskd denied search; check the key and its ReadWrite role"),
        409 => Err("slskd is not connected to Soulseek"),
        429 => Err("slskd is busy; try again in a moment"),
        _ => Err("Search failed in slskd; check its web interface"),
    }
}

/// Queues one file from one peer and returns the batch ID plus the number of
/// files slskd refused to queue (already queued, locked, or errored).
pub fn enqueue_batch(
    port: u16,
    key: &str,
    username: &str,
    files: &[(String, u64)],
) -> Result<(String, usize), &'static str> {
    if files.is_empty() || files.len() > 32 {
        return Err("slskd accepts 1 to 32 files per batch");
    }
    if !valid_username(username) {
        return Err("That result has no valid peer to download from");
    }
    let mut body_items = Vec::with_capacity(files.len());
    for (name, size) in files {
        if !valid_remote_path(name) {
            return Err("That result has no valid remote path");
        }
        body_items.push(serde_json::json!({ "filename": name, "size": size }));
    }
    let body = serde_json::json!({ "username": username, "files": body_items });
    let (status, body) = request_raw(
        port,
        key,
        "/api/v0/transfers/downloads/batches",
        Some(&body.to_string()),
    )?;
    let response: EnqueueResponse = match status {
        // 201: everything queued. 207: partly queued. 200: nothing queued.
        200 | 201 | 207 => serde_json::from_slice(&body).map_err(|_| "Invalid slskd response")?,
        400 => return Err("slskd rejected that file list"),
        401 | 403 => return Err("slskd denied download; check the key and its ReadWrite role"),
        404 => return Err("That peer is no longer online"),
        // 409 here means the batch ID already exists; Volna never sends IDs,
        // so this is only a defensive branch.
        409 => return Err("slskd already has a batch with that ID"),
        429 => return Err("slskd is busy; try again in a moment"),
        _ => return Err("Download failed in slskd; check its web interface"),
    };
    if response.failures.len() == files.len() {
        return Err("slskd could not queue any of those files");
    }
    let Some(batch) = response.batch else {
        return Err("slskd returned no batch for the download");
    };
    if !valid_id(&batch.id) {
        return Err("slskd returned an invalid batch ID");
    }
    Ok((batch.id, response.failures.len()))
}

/// Fetches one batch with its transfers and folds them into aggregate progress.
pub fn poll_batch(port: u16, key: &str, batch_id: &str) -> Result<BatchProgress, &'static str> {
    if !valid_id(batch_id) {
        return Err("slskd returned an invalid batch ID");
    }
    let route = format!("/api/v0/transfers/downloads/batches/{batch_id}");
    let (status, body) = request_raw(port, key, &route, None)?;
    if status != 200 {
        return match status {
            401 | 403 => Err("slskd denied download status; check the key and its ReadWrite role"),
            404 => Err("slskd no longer tracks that download"),
            _ => Err("Download status failed in slskd; check its web interface"),
        };
    }
    let batch: Batch = serde_json::from_slice(&body).map_err(|_| "Invalid slskd response")?;
    Ok(batch_progress(&batch))
}

/// slskd serializes TransferStates as comma-separated flag names; classify
/// each transfer as completed, failed, or still moving through the queue.
///
/// slskd retries failed downloads on its own (default 3 attempts with seconds
/// of backoff); while it waits between attempts the transfer persists as
/// `Queued, Locally` and stays pending here. slskd 0.26.2 also tries to
/// rewrite a failed-but-retryable `Completed` state to `Queued, Locally`, but
/// a duplicate mapping call overwrites that rewrite, so a millisecond-wide
/// window can briefly show a terminal state while retries remain. slskd's own
/// web UI reads the same records and has the same exposure; there is no
/// reliable client-side signal separating that window from a final failure,
/// so we accept it.
fn batch_progress(batch: &Batch) -> BatchProgress {
    let mut progress = BatchProgress {
        total: 0,
        completed: 0,
        failed: 0,
        bytes: 0,
        total_bytes: 0,
        speed: 0.0,
        done: true,
    };
    for transfer in &batch.transfers {
        if transfer.removed {
            continue;
        }
        progress.total += 1;
        progress.total_bytes = progress.total_bytes.saturating_add(transfer.size);
        let mut failed = false;
        let mut completed = false;
        let mut pending = false;
        for state in transfer.state.split(',') {
            match state.trim() {
                "Completed" | "Succeeded" => completed = true,
                "Cancelled" | "TimedOut" | "Errored" | "Rejected" | "Aborted" => failed = true,
                "Requested" | "Queued" | "Initializing" | "InProgress" => pending = true,
                // None/Locally/Remotely and anything unknown: keep waiting.
                _ => pending = true,
            }
        }
        let received = transfer.bytes_transferred.min(transfer.size);
        if failed {
            progress.failed += 1;
            progress.bytes = progress.bytes.saturating_add(received);
        } else if completed && !pending {
            progress.completed += 1;
            progress.bytes = progress.bytes.saturating_add(transfer.size);
        } else {
            progress.done = false;
            progress.bytes = progress.bytes.saturating_add(received);
            progress.speed += transfer.average_speed;
        }
    }
    progress
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_id_is_a_uuid_not_a_route() {
        assert!(valid_id("4360db4a-3564-4f4f-8095-db5be99badff"));
        assert!(!valid_id("4360db4a-3564-4f4f-8095-db5be99badf/"));
        assert!(!valid_id("../transfers"));
    }

    #[test]
    fn results_prefer_flac_and_dedup_by_name_and_size() {
        let state = serde_json::from_str(
            r#"{"isComplete":true,"responses":[{"username":"peer one","files":[
        {"filename":"hidden\\Z.FLAC","size":10},{"filename":"other/Z.FLAC","size":10},
        {"filename":"hidden/A\u001b.mp3","size":30},{"filename":"unrelated.zip","size":40}
        ]}]}"#,
        )
        .unwrap();
        assert_eq!(
            &*results(state),
            &[
                Hit {
                    name: "Z.FLAC".into(),
                    size: 10,
                    remote: "hidden\\Z.FLAC".into(),
                    username: "peer one".into(),
                },
                Hit {
                    name: "A.mp3".into(),
                    size: 30,
                    remote: "hidden/A.mp3".into(),
                    username: "peer one".into(),
                },
            ]
        );
    }

    #[test]
    fn results_drop_traversal_paths_and_keep_peer_names() {
        let state = serde_json::from_str(
            r#"{"isComplete":true,"responses":[
        {"username":"trAV\u001beler","files":[{"filename":"../etc/passwd.flac","size":1}]},
        {"username":"safe","files":[{"filename":"a\\../b.flac","size":2},
         {"filename":"Music\u202e.gp7/flac.flac","size":3}]}
        ]}"#,
        )
        .unwrap();
        let hits = results(state);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "flac.flac");
        assert_eq!(
            hits[0].remote,
            "Music\u{202e}.gp7/flac.flac"
                .replace('\u{202e}', "")
                .as_str()
        );
        assert_eq!(hits[0].username, "safe");
    }

    #[test]
    fn remote_paths_and_usernames_are_validated_before_enqueue() {
        assert!(valid_remote_path("Music/artist/album/01 - track.flac"));
        assert!(valid_remote_path(r"Music\artist\01 - track.flac"));
        assert!(!valid_remote_path(""));
        assert!(!valid_remote_path("../secret.flac"));
        assert!(!valid_remote_path("Music\\..\\secret.flac"));
        assert!(!valid_remote_path("bad\u{0}name.flac"));
        assert!(!valid_remote_path(&"x".repeat(4097)));
        assert!(valid_username("peer"));
        assert!(!valid_username(""));
        assert!(!valid_username("bad\u{1}peer"));
        assert!(!valid_username(&"x".repeat(501)));
    }

    #[test]
    fn batch_progress_folds_transfer_flags_into_counts() {
        let batch: Batch = serde_json::from_str(
            r#"{"id":"4360db4a-3564-4f4f-8095-db5be99badff","transfers":[
            {"size":100,"state":"Completed, Succeeded","bytesTransferred":100,"averageSpeed":0.0},
            {"size":200,"state":"InProgress","bytesTransferred":50,"averageSpeed":1024.0},
            {"size":300,"state":"Queued","bytesTransferred":0,"averageSpeed":0.0},
            {"size":400,"state":"Errored","bytesTransferred":10,"averageSpeed":0.0},
            {"size":500,"state":"Completed, Succeeded","removed":true}
            ]}"#,
        )
        .unwrap();
        let progress = batch_progress(&batch);
        assert_eq!(progress.total, 4);
        assert_eq!(progress.completed, 1);
        assert_eq!(progress.failed, 1);
        assert_eq!(progress.bytes, 160);
        assert_eq!(progress.total_bytes, 1000);
        assert_eq!(progress.speed, 1024.0);
        assert!(!progress.done);
    }

    #[test]
    fn batch_progress_is_done_when_every_transfer_is_terminal() {
        let batch: Batch = serde_json::from_str(
            r#"{"id":"4360db4a-3564-4f4f-8095-db5be99badff","transfers":[
            {"size":100,"state":"Completed, Succeeded","bytesTransferred":100},
            {"size":200,"state":"Cancelled","bytesTransferred":0}
            ]}"#,
        )
        .unwrap();
        let progress = batch_progress(&batch);
        assert!(progress.done);
        assert_eq!(progress.completed, 1);
        assert_eq!(progress.failed, 1);
        assert_eq!(progress.bytes, 100);
    }
}
