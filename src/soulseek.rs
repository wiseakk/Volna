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
    /// Sanitized base name; the deduplication key together with the size.
    pub name: String,
    /// Artist inferred from the shared folder layout; may be empty.
    pub artist: String,
    /// Track title parsed from the base name; falls back to the base name.
    pub title: String,
    /// Album folder inferred from the shared layout; may be empty.
    pub album: String,
    /// Folder part of the remote path with '/' separators; the album
    /// grouping key. Empty for flat shares.
    pub dir: String,
    pub size: u64,
    /// Upload speed the peer reported with its search response, in bytes
    /// per second; zero when slskd has no speed to report.
    pub speed: u64,
    /// True when the peer reported a free upload slot.
    pub free_slot: bool,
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
    pub unverified: usize,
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
#[serde(rename_all = "camelCase")]
struct Peer {
    #[serde(default)]
    username: String,
    #[serde(default)]
    files: Vec<RemoteFile>,
    /// Upload speed the peer reported with this response, in bytes per
    /// second; zero when slskd has no speed to report.
    #[serde(default)]
    upload_speed: u64,
    #[serde(default)]
    has_free_upload_slot: bool,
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
    filename: String,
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

/// Upper bound on raw hits kept from one search; `view` caps the visible
/// list separately.
const RAW_LIMIT: usize = 1500;

/// Rows the modal renders at most.
pub const DISPLAY_LIMIT: usize = 160;

use crate::library::AUDIO_EXTENSIONS;

/// Result order the modal lists hits in; Ctrl+S cycles through the modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    /// Fastest peer first; ties prefer a free slot, then size, then name.
    #[default]
    Speed,
    /// Largest file first.
    Size,
    /// Name ascending, case-insensitive.
    Name,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            Self::Speed => Self::Size,
            Self::Size => Self::Name,
            Self::Name => Self::Speed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Speed => "speed",
            Self::Size => "size",
            Self::Name => "name",
        }
    }
}

pub fn is_flac(hit: &Hit) -> bool {
    hit.name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("flac"))
}

/// Which result list the modal shows; Ctrl+T switches between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchTab {
    /// Individual files from every peer.
    #[default]
    Tracks,
    /// Folders grouped into albums across every peer.
    Albums,
}

impl SearchTab {
    pub fn next(self) -> Self {
        match self {
            Self::Tracks => Self::Albums,
            Self::Albums => Self::Tracks,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tracks => "Tracks",
            Self::Albums => "Albums",
        }
    }
}

/// One row of the Albums tab: every peer's copy of the same artist+album
/// folder, reduced to the best single peer to download from.
#[derive(Clone, Debug)]
pub struct Album {
    /// Artist of the best copy's folder; may be empty for odd layouts.
    pub artist: String,
    /// Album folder name of the best copy; empty when the share has no
    /// album-level folder.
    pub album: String,
    /// Peer whose copy Volna would download from.
    pub username: String,
    /// Folder part of the remote path of the best copy.
    pub dir: String,
    /// That peer's matching files sorted by path; the download list.
    pub files: Vec<(String, u64)>,
    /// Total size of that peer's copy.
    pub size: u64,
    /// Upload speed reported by the selected peer.
    pub speed: u64,
    /// True when the best peer reported a free upload slot.
    pub free_slot: bool,
    /// Distinct peers sharing this album.
    pub peers: usize,
}

/// One peer's folders of albums: (username, dir) -> member hits.
type AlbumCopies<'a> = std::collections::BTreeMap<(String, String), Vec<&'a Hit>>;

/// Groups the filtered hits into album rows. Hits sharing an artist+album
/// (case-insensitive) merge across peers; each album downloads from the
/// peer whose copy of that folder is fullest, then fastest, then free.
/// Flat shares (no folder) never form albums.
pub fn albums(hits: &[Hit], flac_only: bool, sort: SortMode) -> Arc<[Album]> {
    use std::collections::{BTreeMap, BTreeSet};
    // album key -> peer folders -> member hits
    let mut buckets: BTreeMap<(String, String), AlbumCopies<'_>> = BTreeMap::new();
    for hit in hits {
        if hit.dir.is_empty() || (flac_only && !is_flac(hit)) {
            continue;
        }
        buckets
            .entry((hit.artist.to_lowercase(), hit.album.to_lowercase()))
            .or_default()
            .entry((hit.username.clone(), hit.dir.clone()))
            .or_default()
            .push(hit);
    }
    // One peer's copy of one album folder.
    struct Candidate {
        username: String,
        dir: String,
        files: Vec<(String, u64)>,
        speed: u64,
        free_slot: bool,
        size: u64,
        artist: String,
        album: String,
    }
    let mut rows: Vec<Album> = Vec::with_capacity(buckets.len());
    for candidates in buckets.values() {
        let mut peers: BTreeSet<&str> = BTreeSet::new();

        // (file count, speed, free slot) picks the fullest, fastest copy.
        let mut best: Option<Candidate> = None;
        for ((username, dir), members) in candidates {
            peers.insert(username.as_str());
            let candidate_speed = members.iter().map(|hit| hit.speed).max().unwrap_or(0);

            let free_slot = members.iter().any(|hit| hit.free_slot);
            let mut files: Vec<(String, u64)> = Vec::new();
            for hit in members {
                if !files.iter().any(|(remote, _)| remote == &hit.remote) {
                    files.push((hit.remote.clone(), hit.size));
                }
            }
            files.sort_by(|a, b| a.0.cmp(&b.0));
            let size: u64 = files.iter().map(|(_, size)| *size).sum();
            // Buckets always hold at least one hit; the guard is belt-and-braces.
            let Some(first) = members.first() else {
                continue;
            };
            let candidate = Candidate {
                username: username.clone(),
                dir: dir.clone(),
                files,
                speed: candidate_speed,
                free_slot,
                size,
                artist: first.artist.clone(),
                album: first.album.clone(),
            };
            let better = match &best {
                None => true,
                Some(current) => {
                    let score = (candidate.files.len(), candidate.speed, candidate.free_slot);
                    let current_score = (current.files.len(), current.speed, current.free_slot);
                    score > current_score
                        || (score == current_score && candidate.username < current.username)
                }
            };
            if better {
                best = Some(candidate);
            }
        }
        let Some(candidate) = best else {
            continue;
        };
        rows.push(Album {
            artist: candidate.artist,
            album: candidate.album,
            username: candidate.username,
            dir: candidate.dir,
            files: candidate.files,
            size: candidate.size,
            speed: candidate.speed,
            free_slot: candidate.free_slot,
            peers: peers.len(),
        });
    }
    match sort {
        SortMode::Speed => rows.sort_by(|a, b| {
            b.speed
                .cmp(&a.speed)
                .then(b.files.len().cmp(&a.files.len()))
                .then(album_key(a).cmp(&album_key(b)))
        }),
        SortMode::Size => rows.sort_by(|a, b| {
            b.size
                .cmp(&a.size)
                .then(b.files.len().cmp(&a.files.len()))
                .then(album_key(a).cmp(&album_key(b)))
        }),
        SortMode::Name => {
            rows.sort_by(|a, b| {
                album_key(a)
                    .cmp(&album_key(b))
                    .then(a.artist.cmp(&b.artist))
            });
        }
    }
    rows.truncate(DISPLAY_LIMIT);
    rows.into()
}

/// Case-insensitive "artist\u{1}album" tiebreak key for album rows.
fn album_key(album: &Album) -> String {
    format!(
        "{}\u{1}{}",
        album.artist.to_lowercase(),
        album.album.to_lowercase()
    )
}

/// Splits a remote path into its folder part plus the artist and album
/// inferred from the trailing folder segments: `Artist/Album/track.ext`
/// yields both, `Artist/track.ext` yields only the artist, flat shares
/// yield neither.
fn parse_layout(remote: &str) -> (String, String, String) {
    let mut segments: Vec<&str> = remote.split(['/', '\\']).collect();
    segments.pop(); // the base file name
    let dirs: Vec<&str> = segments
        .iter()
        .copied()
        .filter(|segment| !segment.is_empty())
        .collect();
    let dir = dirs.join("/");
    let (album, artist) = match dirs.len() {
        0 => (String::new(), String::new()),
        1 => (String::new(), dirs[0].trim().to_string()),
        _ => (
            dirs[dirs.len() - 1].trim().to_string(),
            dirs[dirs.len() - 2].trim().to_string(),
        ),
    };
    (dir, artist, album)
}

/// Strips a leading track number ("01 - ", "12. ", "03) ") from the file
/// stem; returns the trimmed stem untouched when no such prefix exists.
fn parse_title(stem: &str) -> String {
    let trimmed = stem.trim();
    let digit_end = trimmed
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    if digit_end == 0 || digit_end >= trimmed.len() {
        return trimmed.to_string();
    }
    let rest = trimmed[digit_end..].trim_start();
    let Some(rest) = rest.strip_prefix(['-', '–', '.', ')', ':']) else {
        return trimmed.to_string();
    };
    let rest = rest.trim();
    if rest.is_empty() {
        trimmed.to_string()
    } else {
        rest.to_string()
    }
}

fn results(state: SearchState) -> Arc<[Hit]> {
    let mut hits = Vec::new();
    'peers: for peer in state.responses {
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
            let Some((stem, ext)) = name.rsplit_once('.') else {
                continue;
            };
            if !AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
                || name.is_empty()
                || name.chars().count() > 512
            {
                continue;
            }
            let (dir, artist, album) = parse_layout(&remote);
            let title = parse_title(stem);
            let title = if title.is_empty() {
                name.to_string()
            } else {
                title
            };
            hits.push(Hit {
                name: name.to_string(),
                artist,
                title,
                album,
                dir,
                size: file.size,
                speed: peer.upload_speed,
                free_slot: peer.has_free_upload_slot,
                remote,
                username: username.clone(),
            });
            if hits.len() >= RAW_LIMIT {
                break 'peers;
            }
        }
    }
    hits.into()
}

/// Applies the FLAC-only filter, collapses duplicate (folder, name, size) results
/// to the fastest peer's copy, orders the list, and caps it for display.
pub fn view(hits: &[Hit], flac_only: bool, sort: SortMode) -> Arc<[Hit]> {
    let mut kept: Vec<Hit> = if flac_only {
        hits.iter().filter(|hit| is_flac(hit)).cloned().collect()
    } else {
        hits.to_vec()
    };
    // Only collapse identical folder layouts, filenames and sizes. The
    // copy with the highest reported speed wins.
    kept.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.dir.cmp(&b.dir))
            .then(a.size.cmp(&b.size))
            .then(b.speed.cmp(&a.speed))
            .then(b.free_slot.cmp(&a.free_slot))
            .then(a.username.cmp(&b.username))
    });
    kept.dedup_by(|a, b| a.name == b.name && a.dir == b.dir && a.size == b.size);
    match sort {
        SortMode::Speed => kept.sort_by(|a, b| {
            b.speed
                .cmp(&a.speed)
                .then(b.free_slot.cmp(&a.free_slot))
                .then(b.size.cmp(&a.size))
                .then(a.name.cmp(&b.name))
        }),
        SortMode::Size => kept.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name))),
        SortMode::Name => {
            let mut keyed: Vec<(String, Hit)> = kept
                .into_iter()
                .map(|hit| (hit.name.to_lowercase(), hit))
                .collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name.cmp(&b.1.name)));
            kept = keyed.into_iter().map(|(_, hit)| hit).collect();
        }
    }
    kept.truncate(DISPLAY_LIMIT);
    kept.into()
}

/// Every file the selected hit's peer shares in the same folder (the
/// "album"), honouring the FLAC-only filter; a flat share yields just the
/// selected file. Sorted by path so albums stay in track order.
pub fn album_files(hits: &[Hit], selected: &Hit, flac_only: bool) -> Vec<(String, u64)> {
    let mut files: Vec<(String, u64)> = Vec::new();
    if selected.dir.is_empty() {
        return vec![(selected.remote.clone(), selected.size)];
    }
    for hit in hits {
        if hit.username != selected.username || hit.dir != selected.dir {
            continue;
        }
        if flac_only && !is_flac(hit) {
            continue;
        }
        if !files.iter().any(|(remote, _)| remote == &hit.remote) {
            files.push((hit.remote.clone(), hit.size));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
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
    if status == 200 || response.failures.len() >= files.len() {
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

/// A successful network transfer may precede slskd's move out of incomplete/.
/// Compare the destination before and after the batch without trusting remote paths.
pub struct ReceiptCheck {
    root: Option<std::path::PathBuf>,
    requested: std::collections::HashMap<String, u64>,
    before: std::collections::HashMap<std::path::PathBuf, (i64, u32, u64)>,
}

impl ReceiptCheck {
    pub fn new(root: Option<std::path::PathBuf>, files: &[(String, u64)]) -> Self {
        let mut check = Self {
            root,
            requested: files.iter().cloned().collect(),
            before: Default::default(),
        };
        check.before = check.snapshot();
        check
    }

    fn snapshot(&self) -> std::collections::HashMap<std::path::PathBuf, (i64, u32, u64)> {
        let Some(root) = &self.root else {
            return Default::default();
        };
        let names: std::collections::HashSet<_> = self
            .requested
            .keys()
            .filter_map(|s| s.rsplit(['/', '\\']).next())
            .collect();
        let incomplete = root.join("incomplete");
        crate::library::collect_audio_files(std::slice::from_ref(root))
            .into_iter()
            .filter(|path| {
                !path.starts_with(&incomplete)
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| names.contains(n))
                    && !path.is_symlink()
            })
            .filter_map(|path| crate::library::file_mtime(&path).map(|metadata| (path, metadata)))
            .collect()
    }

    fn verify(&self, batch: &Batch, progress: &mut BatchProgress) {
        if self.root.is_none() {
            progress.unverified = progress.completed;
            progress.completed = 0;
            return;
        }
        let pending: Vec<_> = batch
            .transfers
            .iter()
            .filter(|t| t.outcome() == Outcome::Complete)
            .collect();
        let mut found = Vec::new();
        for attempt in 0..5 {
            let after = self.snapshot();
            found.clear();
            for transfer in &pending {
                let Some(size) = self.requested.get(&transfer.filename) else {
                    continue;
                };
                if *size != 0 && *size != transfer.size {
                    continue;
                }
                let name = transfer.filename.rsplit(['/', '\\']).next().unwrap_or("");
                let mut candidates = after.iter().filter(|(path, meta)| {
                    path.file_name().and_then(|s| s.to_str()) == Some(name)
                        && meta.2 == transfer.size
                        && self.before.get(*path) != Some(*meta)
                });
                if let Some((path, _)) = candidates.next()
                    && candidates.next().is_none()
                {
                    found.push(path.clone());
                }
            }
            if found.len() == pending.len() || attempt == 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        progress.unverified = progress.completed;
        progress.completed = 0;
        for path in &found {
            if found.iter().filter(|p| *p == path).count() != 1 {
                continue;
            }
            let Some(track) = crate::library::read_track_from_path(path) else {
                progress.unverified -= 1;
                progress.failed += 1;
                continue;
            };
            if track.format == "FLAC" {
                match crate::library::check_flac(path) {
                    Ok(()) => (),
                    Err(crate::library::FlacError::Unavailable) => continue,
                    Err(crate::library::FlacError::Invalid) => {
                        progress.unverified -= 1;
                        progress.failed += 1;
                        continue;
                    }
                }
            }
            progress.unverified -= 1;
            progress.completed += 1;
        }
    }
}

#[derive(PartialEq, Eq)]
enum Outcome {
    Pending,
    Complete,
    Failed,
}

impl Transfer {
    fn outcome(&self) -> Outcome {
        if self.removed {
            return Outcome::Failed;
        }
        let mut succeeded = false;
        let mut pending = false;
        for state in self.state.split(',').map(str::trim) {
            match state {
                "Succeeded" => succeeded = true,
                "Completed" => (),
                "Cancelled" | "TimedOut" | "Errored" | "Rejected" | "Aborted" => {
                    return Outcome::Failed;
                }
                _ => pending = true,
            }
        }
        if pending || !succeeded {
            Outcome::Pending
        } else if self.size == 0 || self.bytes_transferred != self.size {
            Outcome::Failed
        } else {
            Outcome::Complete
        }
    }
}

pub enum PollError {
    Retry(&'static str),
    Stop(&'static str),
}

/// Polling is idempotent. Only transient failures are eligible for another GET.
pub fn poll_batch(
    port: u16,
    key: &str,
    batch_id: &str,
    expected: usize,
    receipts: &ReceiptCheck,
) -> Result<BatchProgress, PollError> {
    use PollError::{Retry, Stop};
    if !valid_id(batch_id) {
        return Err(Stop("Invalid download ID"));
    }
    let route = format!("/api/v0/transfers/downloads/batches/{batch_id}");
    let (status, body) = request_raw(port, key, &route, None).map_err(Retry)?;
    match status {
        200 => (),
        401 | 403 => return Err(Stop("slskd denied status access. Check the API key")),
        404 => return Err(Retry("slskd no longer tracks this download")),
        429 | 500..=599 => return Err(Retry("slskd temporarily unavailable")),
        _ => return Err(Stop("Unexpected slskd status response")),
    }
    let batch: Batch =
        serde_json::from_slice(&body).map_err(|_| Retry("Invalid slskd response"))?;
    if batch.id != batch_id {
        return Err(Stop("slskd returned a different batch ID"));
    }
    if batch.transfers.len() != expected || expected == 0 {
        return Err(Retry("Batch incomplete in slskd. Check transfer status"));
    }
    let mut progress = batch_progress(&batch);
    if progress.done && progress.completed > 0 {
        receipts.verify(&batch, &mut progress);
    }
    Ok(progress)
}

fn batch_progress(batch: &Batch) -> BatchProgress {
    let mut progress = BatchProgress {
        total: batch.transfers.len(),
        completed: 0,
        failed: 0,
        unverified: 0,
        bytes: 0,
        total_bytes: 0,
        speed: 0.0,
        done: !batch.transfers.is_empty(),
    };
    for transfer in &batch.transfers {
        progress.total_bytes = progress.total_bytes.saturating_add(transfer.size);
        progress.bytes = progress
            .bytes
            .saturating_add(transfer.bytes_transferred.min(transfer.size));
        match transfer.outcome() {
            Outcome::Failed => progress.failed += 1,
            Outcome::Complete => progress.completed += 1,
            Outcome::Pending => {
                progress.done = false;
                progress.speed += transfer.average_speed;
            }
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
    fn results_parse_layout_and_keep_every_audio_format() {
        let state = serde_json::from_str(
            r#"{"isComplete":true,"responses":[{"username":"peer one","uploadSpeed":5242880,"hasFreeUploadSlot":true,"files":[
        {"filename":"Artist\\Album\\01 - Intro.flac","size":10},
        {"filename":"Artist/Album/02.Track.mp3","size":20},
        {"filename":"flat.wav","size":30},
        {"filename":"unrelated.zip","size":40}
        ]}]}"#,
        )
        .unwrap();
        let hits = results(state);
        assert_eq!(hits.len(), 3, "non-audio files stay out of the raw list");
        assert_eq!(hits[0].name, "01 - Intro.flac");
        assert_eq!(hits[0].artist, "Artist");
        assert_eq!(hits[0].album, "Album");
        assert_eq!(hits[0].title, "Intro");
        assert_eq!(hits[0].dir, "Artist/Album");
        assert_eq!(hits[0].speed, 5_242_880);
        assert!(hits[0].free_slot);
        assert_eq!(hits[1].title, "Track", "dot separator is stripped too");
        assert_eq!(hits[1].dir, "Artist/Album");
        assert_eq!(hits[2].name, "flat.wav");
        assert!(hits[2].dir.is_empty());
        assert_eq!(hits[2].title, "flat");
    }

    #[test]
    fn view_filters_flac_dedups_to_fastest_peer_and_sorts() {
        let hits: Vec<Hit> = vec![
            Hit {
                name: "slow.flac".into(),
                artist: String::new(),
                title: "slow".into(),
                album: String::new(),
                dir: String::new(),
                size: 100,
                speed: 1000,
                free_slot: false,
                remote: "a/slow.flac".into(),
                username: "slow peer".into(),
            },
            Hit {
                name: "fast.flac".into(),
                artist: String::new(),
                title: "fast".into(),
                album: String::new(),
                dir: String::new(),
                size: 200,
                speed: 9000,
                free_slot: true,
                remote: "b/fast.flac".into(),
                username: "fast peer".into(),
            },
            Hit {
                name: "fast.flac".into(),
                artist: String::new(),
                title: "fast".into(),
                album: String::new(),
                dir: String::new(),
                size: 200,
                speed: 4000,
                free_slot: false,
                remote: "c/fast.flac".into(),
                username: "mid peer".into(),
            },
            Hit {
                name: "note.mp3".into(),
                artist: String::new(),
                title: "note".into(),
                album: String::new(),
                dir: String::new(),
                size: 50,
                speed: 7000,
                free_slot: false,
                remote: "d/note.mp3".into(),
                username: "peer".into(),
            },
        ];
        let flac = view(&hits, true, SortMode::Speed);
        assert_eq!(flac.len(), 2, "FLAC-only drops the mp3");
        assert_eq!(flac[0].remote, "b/fast.flac", "speed sort, fastest first");
        assert_eq!(
            flac[0].username, "fast peer",
            "dedup keeps the fastest copy"
        );
        assert_eq!(flac[1].remote, "a/slow.flac");
        let all = view(&hits, false, SortMode::Speed);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].remote, "b/fast.flac");
        assert_eq!(all[1].remote, "d/note.mp3");
        assert_eq!(all[2].remote, "a/slow.flac");
        let by_size = view(&hits, true, SortMode::Size);
        assert_eq!(by_size[0].size, 200);
        assert_eq!(by_size[1].size, 100);
        let by_name = view(&hits, false, SortMode::Name);
        assert_eq!(by_name[0].name, "fast.flac");
        assert_eq!(by_name[1].name, "note.mp3");
        assert_eq!(by_name[2].name, "slow.flac");
    }

    #[test]
    fn album_files_group_by_peer_and_folder_and_honour_the_filter() {
        let hits: Vec<Hit> = vec![
            Hit {
                name: "01 - One.flac".into(),
                artist: "Artist".into(),
                title: "One".into(),
                album: "Album".into(),
                dir: "Artist/Album".into(),
                size: 10,
                speed: 0,
                free_slot: false,
                remote: "Artist\\Album\\01 - One.flac".into(),
                username: "peer".into(),
            },
            Hit {
                name: "02 - Two.flac".into(),
                artist: "Artist".into(),
                title: "Two".into(),
                album: "Album".into(),
                dir: "Artist/Album".into(),
                size: 20,
                speed: 0,
                free_slot: false,
                remote: "Artist\\Album\\02 - Two.flac".into(),
                username: "peer".into(),
            },
            Hit {
                name: "03 - Three.mp3".into(),
                artist: "Artist".into(),
                title: "Three".into(),
                album: "Album".into(),
                dir: "Artist/Album".into(),
                size: 30,
                speed: 0,
                free_slot: false,
                remote: "Artist\\Album\\03 - Three.mp3".into(),
                username: "peer".into(),
            },
            Hit {
                name: "01 - One.flac".into(),
                artist: "Other".into(),
                title: "One".into(),
                album: "Album".into(),
                dir: "Other/Album".into(),
                size: 10,
                speed: 0,
                free_slot: false,
                remote: "Other\\Album\\01 - One.flac".into(),
                username: "peer".into(),
            },
            Hit {
                name: "01 - One.flac".into(),
                artist: "Artist".into(),
                title: "One".into(),
                album: "Album".into(),
                dir: "Artist/Album".into(),
                size: 10,
                speed: 0,
                free_slot: false,
                remote: "Artist\\Album\\01 - One.flac".into(),
                username: "other peer".into(),
            },
        ];
        let files = album_files(&hits, &hits[0], true);
        assert_eq!(
            files,
            vec![
                ("Artist\\Album\\01 - One.flac".to_string(), 10),
                ("Artist\\Album\\02 - Two.flac".to_string(), 20),
            ],
            "only the selected peer's folder, FLAC only"
        );
        let all = album_files(&hits, &hits[0], false);
        assert_eq!(all.len(), 3, "all-audio includes the mp3");
        let flat = Hit {
            name: "flat.flac".into(),
            artist: String::new(),
            title: "flat".into(),
            album: String::new(),
            dir: String::new(),
            size: 5,
            speed: 0,
            free_slot: false,
            remote: "flat.flac".into(),
            username: "peer".into(),
        };
        assert_eq!(
            album_files(&hits, &flat, true),
            vec![("flat.flac".to_string(), 5)],
            "a flat share downloads just the selected file"
        );
    }

    #[test]
    fn albums_merge_peers_pick_the_fullest_fastest_copy_and_skip_flat_shares() {
        let hit = |username: &str, remote: &str, size: u64, speed: u64| Hit {
            name: remote.rsplit(['/', '\\']).next().unwrap_or_default().into(),
            artist: "Artist".into(),
            title: "Track".into(),
            album: "Album".into(),
            dir: "Artist/Album".into(),
            size,
            speed,
            free_slot: false,
            remote: remote.into(),
            username: username.into(),
        };
        let hits: Vec<Hit> = vec![
            hit("slow peer", "Artist\\Album\\01 - One.flac", 10, 1000),
            hit("slow peer", "Artist\\Album\\02 - Two.flac", 20, 1000),
            hit("slow peer", "Artist\\Album\\03 - Three.mp3", 30, 1000),
            hit("fast peer", "Artist/Album/01 - One.flac", 10, 5000),
            hit("fast peer", "Artist/Album/02 - Two.flac", 20, 5000),
            Hit {
                name: "flat.flac".into(),
                artist: String::new(),
                title: "flat".into(),
                album: String::new(),
                dir: String::new(),
                size: 5,
                speed: 9000,
                free_slot: false,
                remote: "flat.flac".into(),
                username: "flat peer".into(),
            },
            Hit {
                name: "01 - Solo.flac".into(),
                artist: "Solo".into(),
                title: "Solo".into(),
                album: String::new(),
                dir: "Solo".into(),
                size: 7,
                speed: 2000,
                free_slot: false,
                remote: "Solo\\01 - Solo.flac".into(),
                username: "solo peer".into(),
            },
        ];
        // FLAC-only: the mp3 drops out; the two peers merge into one album
        // and the fastest peer with the equal file count wins; flat shares
        // never group.
        let flac = albums(&hits, true, SortMode::Speed);
        assert_eq!(flac.len(), 2, "the flat share forms no album");
        assert_eq!(flac[0].username, "fast peer", "speed sort first");
        assert_eq!(flac[0].peers, 2, "both peers share the album");
        assert_eq!(flac[0].speed, 5000, "fastest peer speed wins");
        assert_eq!(
            flac[0].files,
            vec![
                ("Artist/Album/01 - One.flac".to_string(), 10),
                ("Artist/Album/02 - Two.flac".to_string(), 20),
            ]
        );
        assert_eq!(flac[0].size, 30);
        assert_eq!(flac[1].artist, "Solo");
        assert!(flac[1].album.is_empty());
        // All audio: the slow peer's copy is fuller (3 files) and wins the
        // download even though the fast peer is quicker.
        let all = albums(&hits, false, SortMode::Speed);
        let album = all.iter().find(|row| row.artist == "Artist").unwrap();
        assert_eq!(album.username, "slow peer", "fullest copy wins");
        assert_eq!(album.files.len(), 3);
        assert_eq!(album.speed, 1000, "show the actual source speed");
        // Name sort orders the albums alphabetically.
        let by_name = albums(&hits, true, SortMode::Name);
        assert_eq!(by_name[0].artist, "Artist");
        assert_eq!(by_name[1].artist, "Solo");
        // An empty result list yields no rows.
        assert!(albums(&[], true, SortMode::Speed).is_empty());
    }

    #[test]
    fn titles_strip_track_numbers_but_keep_other_leading_digits() {
        assert_eq!(parse_title("01 - Intro"), "Intro");
        assert_eq!(parse_title("12. Track"), "Track");
        assert_eq!(parse_title("3) Song"), "Song");
        assert_eq!(parse_title("07–Break"), "Break");
        assert_eq!(parse_title("2001 Odyssey"), "2001 Odyssey");
        assert_eq!(parse_title("Intro"), "Intro");
        assert_eq!(parse_title("01"), "01");
        assert_eq!(parse_title("01 -"), "01 -");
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
        assert_eq!(progress.total, 5);
        assert_eq!(progress.completed, 1);
        assert_eq!(progress.failed, 2);
        assert_eq!(progress.bytes, 160);
        assert_eq!(progress.total_bytes, 1500);
        assert_eq!(progress.speed, 1024.0);
        assert!(!progress.done);
    }

    #[test]
    fn empty_batches_and_short_writes_never_report_success() {
        let mut batch: Batch = serde_json::from_str(r#"{"id":"test"}"#).unwrap();
        assert!(!batch_progress(&batch).done);
        batch.transfers.push(
            serde_json::from_str(
                r#"{"size":200,"bytesTransferred":100,"state":"Completed, Succeeded"}"#,
            )
            .unwrap(),
        );
        let progress = batch_progress(&batch);
        assert!(progress.done);
        assert_eq!((progress.completed, progress.failed), (0, 1));
        assert_eq!(progress.bytes, 100);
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
