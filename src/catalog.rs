//! Public catalogue metadata and matching against the user's local collection.
use crate::model::{Track, normalize_match_text};
use crate::online::url_encode;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Browser {
    pub query: String,
    pub selected: usize,
    pub pending: Option<u64>,
    pub message: String,
    pub page: Option<Arc<Page>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub label: String,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    pub local: Match,
    /// Album metadata for download tags; absent when the source has none.
    pub genre: Option<String>,
    pub year: Option<u32>,
    pub track: Option<u32>,
    pub release_date: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Match {
    Original(PathBuf),
    Candidate(PathBuf),
    Ambiguous,
    Missing,
}

impl Match {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Original(_) => "Local ID",
            Self::Candidate(_) => "Possible",
            Self::Ambiguous => "Multiple",
            Self::Missing => "Missing",
        }
    }
}

pub fn luna_id(comment: &str) -> Option<String> {
    let (id, source) = comment
        .strip_prefix("Luna track ID: ")?
        .split_once("; source: ")?;
    let id = match id.split_once(':') {
        Some((track, album)) if numeric(album) => track,
        Some(_) => return None,
        None => id,
    };
    (source == "original" && numeric(id)).then(|| id.to_owned())
}

pub(crate) fn numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit())
}

fn nonempty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn route(query: &str) -> Result<String, &'static str> {
    if !query.contains("://") {
        return Ok(format!(
            "/search?type=track&page=0&text={}",
            url_encode(query)
        ));
    }
    let path = query
        .strip_prefix("https://music.yandex.ru/")
        .or_else(|| query.strip_prefix("https://music.yandex.com/"))
        .ok_or("Expected a music.yandex.ru link")?;
    let parts: Vec<_> = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .split('/')
        .collect();
    match parts.as_slice() {
        ["playlists", id]
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
                && !id.starts_with('.') =>
        {
            Ok(format!("/playlist/{id}?resumeStream=false&richTracks=true"))
        }
        ["users", owner, "playlists", kind]
            if numeric(kind)
                && !owner.is_empty()
                && !owner.starts_with('.')
                && owner
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c)) =>
        {
            Ok(format!("/users/{owner}/playlists/{kind}?richTracks=true"))
        }
        ["album", id] if numeric(id) => Ok(format!("/albums/{id}/with-tracks")),
        ["track", id] | ["album", _, "track", id] if numeric(id) => Ok(format!("/tracks/{id}")),
        _ => Err("Expected a playlist, track or album link"),
    }
}

pub fn fetch(query: &str) -> Result<Page, &'static str> {
    let path = route(query)?;
    // Repeat only an idempotent metadata request on a transient server error.
    match request(&path)? {
        Some(page) => Ok(page),
        None => {
            std::thread::sleep(std::time::Duration::from_secs(1));
            request(&path)?.ok_or("Yandex temporarily unavailable")
        }
    }
}

/// Maps a curl exit code to a precise catalogue failure cause. The codes are
/// curl's own and stable; the ones below cover the failures users hit most so
/// the message line can name timeout, DNS and connect problems separately.
fn network_error(code: Option<i32>) -> &'static str {
    match code {
        Some(6) => "Yandex hostname could not be resolved (DNS)",
        Some(7) => "Could not connect to Yandex",
        Some(28) => "Yandex request timed out",
        _ => "Yandex network error",
    }
}

fn request(path: &str) -> Result<Option<Page>, &'static str> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--connect-timeout",
            "4",
            "--max-time",
            "18",
            "--max-filesize",
            "33554432",
            "--write-out",
            "\n%{http_code}",
        ])
        .arg(format!("https://api.music.yandex.net{path}"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Yandex search requires curl")?;
    let mut body = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(LIMIT + 5)
        .read_to_end(&mut body);
    let status = child
        .wait()
        .map_err(|_| "Could not read the catalogue response")?;
    if status.code() == Some(63) || body.len() as u64 > LIMIT + 4 {
        return Err("Catalogue response exceeds 32 MiB");
    }
    if read.is_err() {
        return Err("Could not read the catalogue response");
    }
    if !status.success() {
        // curl exits with distinct, stable codes; map them so a timeout, a DNS
        // failure and a refused connection read differently instead of all
        // collapsing into one generic message.
        return Err(network_error(status.code()));
    }
    let split = body
        .iter()
        .rposition(|b| *b == b'\n')
        .ok_or("Missing HTTP status")?;
    match &body[split + 1..] {
        b"200" => parse(&body[..split]).map(Some),
        b"502" | b"503" | b"504" => Ok(None),
        b"401" | b"403" => Err("Access denied by Yandex (401/403)"),
        b"404" => Err("Yandex could not find this item"),
        b"429" => Err("Yandex rate limit; try again later"),
        _ => Err("Yandex catalogue unavailable"),
    }
}

fn clean(v: &Value) -> String {
    v.as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(350)
        .collect()
}

fn identifier(v: &Value) -> String {
    v.as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| clean(v))
}

fn parse(body: &[u8]) -> Result<Page, &'static str> {
    let response: Value = serde_json::from_slice(body).map_err(|_| "Invalid Yandex JSON")?;
    let data = response
        .get("result")
        .ok_or("Yandex did not return a catalogue")?;
    let mut label = clean(&data["title"]);
    let entries: Vec<&Value> = if let Some(volumes) = data["volumes"].as_array() {
        volumes
            .iter()
            .filter_map(Value::as_array)
            .flatten()
            .collect()
    } else if let Some(list) = data["tracks"].as_array() {
        let revision = identifier(&data["revision"]);
        if !revision.is_empty() {
            label.push_str(&format!(" · rev {revision}"));
        }
        list.iter().collect()
    } else if let Some(list) = data.as_array() {
        list.iter().collect()
    } else if data["tracks"]["total"] == 0 || data["type"] == "track" && data["tracks"].is_null() {
        vec![]
    } else {
        data["tracks"]["results"]
            .as_array()
            .ok_or("Unexpected Yandex response")?
            .iter()
            .collect()
    };
    if entries.len() > 20000 {
        return Err("Catalogue list too large");
    }
    let rows = entries
        .into_iter()
        .map(|entry| {
            let t = entry.get("track").unwrap_or(entry);
            let id = identifier(t.get("id").unwrap_or(&entry["id"]));
            let mut title = clean(&t["title"]);
            let version = clean(&t["version"]);
            if !version.is_empty() {
                title.push_str(&format!(" ({version})"));
            }
            let artist = t["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| clean(&a["name"]))
                .collect::<Vec<_>>()
                .join(", ");
            let mut album = clean(&t["albums"][0]["title"]);
            if album.is_empty() && data["volumes"].is_array() {
                album = label.clone();
            }
            if title.is_empty() {
                title = format!("Unavailable · {id}");
            }
            let meta = &t["albums"][0];
            let track_position = &meta["trackPosition"];
            Row {
                id,
                artist,
                title,
                album,
                duration_ms: t["durationMs"].as_u64().unwrap_or(0),
                local: Match::Missing,
                genre: nonempty(clean(&meta["genre"])),
                year: meta["year"].as_u64().and_then(|y| u32::try_from(y).ok()),
                track: track_position["index"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok()),
                release_date: nonempty(clean(&meta["releaseDate"])),
            }
        })
        .collect();
    Ok(Page { label, rows })
}

fn key(artist: &str, title: &str) -> (String, String) {
    (normalize_match_text(artist), normalize_match_text(title))
}

impl Page {
    pub fn reconcile(&mut self, tracks: &[Track]) {
        let mut ids: HashMap<&str, Vec<&Track>> = HashMap::new();
        let mut names = HashMap::new();
        for t in tracks
            .iter()
            .filter(|t| t.format == "FLAC" && t.local_path().is_some())
        {
            if let Some(id) = &t.luna_id {
                ids.entry(id.as_str()).or_default().push(t);
            } else if !t.luna_replacement {
                names
                    .entry(key(&t.artist, &t.title))
                    .or_insert_with(Vec::new)
                    .push(t);
            }
        }
        for row in &mut self.rows {
            let exact = ids.get(row.id.as_str());
            let matches = exact.or_else(|| names.get(&key(&row.artist, &row.title)));
            let mut candidates = matches
                .into_iter()
                .flatten()
                .filter(|t| {
                    row.duration_ms > 0
                        && (t.duration * 1000.0 - row.duration_ms as f64).abs() <= 2000.0
                        && (exact.is_some()
                            || (!row.artist.is_empty()
                                && !row.album.is_empty()
                                && normalize_match_text(&t.album)
                                    == normalize_match_text(&row.album)))
                })
                .filter_map(|t| t.local_path());
            row.local = match (candidates.next(), candidates.next()) {
                (Some(_), Some(_)) => Match::Ambiguous,
                (Some(path), None) if exact.is_some() => Match::Original(path.to_owned()),
                (Some(path), None) => Match::Candidate(path.to_owned()),
                _ => Match::Missing,
            };
        }
    }

    pub fn summary(&self) -> String {
        let hits = self
            .rows
            .iter()
            .filter(|r| matches!(r.local, Match::Original(_)))
            .count();
        let missing = self
            .rows
            .iter()
            .filter(|r| matches!(r.local, Match::Missing))
            .count();
        format!(
            "{} tracks · {hits} local ID · {} review · {missing} missing",
            self.rows.len(),
            self.rows.len() - hits - missing
        )
    }

    /// Status line for the catalogue browser: a clear message when Yandex
    /// returned nothing, otherwise the local-match summary. Keeping this here
    /// means the search result and the post-scan resync read the same way.
    pub fn status_message(&self) -> String {
        if self.rows.is_empty() {
            "No matching tracks on Yandex Music".to_string()
        } else {
            self.summary()
        }
    }

    pub fn export(&self, dir: &Path) -> Result<String, &'static str> {
        use std::collections::HashMap;
        let mut playlist = String::from("#EXTM3U\n");
        let mut report = String::from("position\tid\tartist\ttitle\talbum\tstatus\n");
        let mut checked = HashMap::new();
        let mut count = 0;
        for (i, row) in self.rows.iter().enumerate() {
            let mut status = row.local.label();
            if let Match::Original(path) = &row.local {
                let valid = checked
                    .entry(path)
                    .or_insert_with(|| verify_flac(path, &row.id, row.duration_ms));
                if let Err(message) = valid {
                    status = message;
                } else if let Some(s) = path
                    .to_str()
                    .filter(|s| !s.contains(['\n', '\r']) && path.is_absolute())
                {
                    playlist.push_str(s);
                    playlist.push('\n');
                    count += 1;
                } else {
                    status = "Invalid path";
                }
            }
            report.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\n",
                i + 1,
                row.id,
                row.artist,
                row.title,
                row.album,
                status
            ));
        }
        let output = dir.join("yandex");
        std::fs::create_dir_all(&output).map_err(|_| "Cannot create export folder")?;
        let name = format!(
            "{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            std::process::id()
        );
        let target = output.join(&name);
        std::fs::create_dir(&target).map_err(|_| "Cannot create export")?;
        let result = std::fs::write(target.join("report.tsv"), report)
            .and_then(|_| std::fs::write(target.join("playlist.m3u8"), playlist));
        result.map_err(|_| "Incomplete export: disk write failed")?;
        Ok(format!(
            "{count} FLAC · yandex/{name}/ · report.tsv + playlist.m3u8"
        ))
    }
}

// Verify the actual stream and the original source tag on the bytes to be used.
pub(crate) fn verify_flac(path: &Path, id: &str, duration_ms: u64) -> Result<(), &'static str> {
    let track = crate::library::read_track_from_path(path).ok_or("Unreadable local audio")?;
    if track.format != "FLAC"
        || track.luna_id.as_deref() != Some(id)
        || track.duration <= 0.0
        || (track.duration * 1000.0 - duration_ms as f64).abs() > 2000.0
    {
        return Err("FLAC format, Luna ID or duration mismatch");
    }
    match crate::library::check_flac(path) {
        Ok(()) => Ok(()),
        // Without the flac binary the container, Luna ID and duration checks
        // above still ran; byte-level integrity stays best-effort so Yandex
        // downloads work on machines without the package installed.
        Err(crate::library::FlacError::Unavailable) => Ok(()),
        Err(crate::library::FlacError::Invalid) => Err("FLAC integrity check failed"),
    }
}

/// Import from the configured archive or Luna’s XDG downloads folder.
pub fn import_original(
    row: &Row,
    source: &Path,
    destination: &Path,
    cache: &Path,
) -> Result<&'static str, &'static str> {
    use crate::library::{ScanEvent, scan_blocking};
    use std::fs;
    use std::io::ErrorKind;
    if !numeric(&row.id) || row.duration_ms == 0 {
        return Err("Missing catalogue ID or duration");
    }
    fs::read_dir(source).map_err(|_| "Cannot open Luna folder. Check VOLNA_LUNA_DIR")?;
    if !destination.is_dir() {
        return Err("Music folder unavailable");
    }
    // Avoid parsing thousands of lossy files in a depleted archive.
    if !crate::library::collect_audio_files(&[source.to_owned()])
        .iter()
        .any(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
        })
    {
        return Err("No FLAC in Luna folder. Check VOLNA_LUNA_DIR");
    }
    let ScanEvent::Finished { tracks, errors, .. } =
        scan_blocking(vec![source.to_owned()], false, Some(cache.to_owned()))
    else {
        return Err("Cannot scan Luna folder");
    };
    let mut page = Page {
        label: String::new(),
        rows: vec![row.clone()],
    };
    page.reconcile(&tracks);
    let path = match &page.rows[0].local {
        Match::Original(path) => path,
        Match::Ambiguous => return Err("Multiple local FLAC matches. Review Luna folder"),
        Match::Candidate(_) => return Err("Metadata matches but original Luna ID is missing"),
        Match::Missing => {
            if tracks
                .iter()
                .any(|t| t.luna_id.as_ref() == Some(&row.id) && t.format != "FLAC")
            {
                return Err("Only a non-FLAC copy found for this Luna ID");
            }
            if tracks.iter().any(|t| t.luna_id.as_ref() == Some(&row.id)) {
                return Err("Luna ID found but track duration differs");
            }
            if errors > 0 {
                return Err("No matching original. Some Luna files could not be read");
            }
            if !tracks.iter().any(|t| t.format == "FLAC") {
                return Err("No FLAC in Luna folder. Check VOLNA_LUNA_DIR");
            }
            return Err("Original FLAC for this ID is absent from Luna folder");
        }
    };
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err("Not a regular Luna file");
    }
    let filename = path.file_name().ok_or("Missing source name")?;
    let target = destination.join(filename);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = destination.join(format!(".volna-{}-{nonce}.flac", std::process::id()));
    let mut input = fs::File::open(path).map_err(|_| "Cannot read source")?;
    let mut output = fs::File::create_new(&temp).map_err(|_| "Cannot create temporary FLAC")?;
    let result = (|| {
        std::io::copy(&mut input, &mut output)
            .and_then(|_| output.sync_all())
            .map_err(|e| match e.kind() {
                ErrorKind::StorageFull => "Not enough space in music folder",
                _ => "Cannot copy FLAC",
            })?;
        drop(output);
        verify_flac(&temp, &row.id, row.duration_ms)?;
        match fs::hard_link(&temp, &target) {
            Ok(()) => Ok("Imported verified local FLAC"),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file())
                    && verify_flac(&target, &row.id, row.duration_ms).is_ok()
                {
                    Ok("Already local · verified FLAC")
                } else {
                    Err("Name conflict in music folder. Existing file preserved")
                }
            }
            Err(_) => Err("Cannot publish FLAC. Check permissions and hard link support"),
        }
    })();
    let _ = fs::remove_file(&temp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_do_not_forward_tracking_or_change_host() {
        assert_eq!(
            route("https://music.yandex.ru/playlists/lk.abc?utm_source=x").unwrap(),
            "/playlist/lk.abc?resumeStream=false&richTracks=true"
        );
        assert!(route("https://music.yandex.ru.evil/playlists/abc").is_err());
        assert!(route("https://music.yandex.ru/playlists/..").is_err());
        assert_eq!(
            route("a & b").unwrap(),
            "/search?type=track&page=0&text=a%20%26%20b"
        );
    }
    #[test]
    fn playlist_preserves_positions_versions_and_repeats() {
        let page=parse(br#"{"result":{"revision":9,"tracks":[{"track":{"id":12,"title":"Song","version":"Live"}},{"id":3,"track":null},{"id":"12"}]}}"#).unwrap();
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].title, "Song (Live)");
        assert_eq!(page.rows[1].id, "3");
        assert_eq!(page.rows[2].id, "12");
        assert!(page.label.contains("rev 9"));
        assert_eq!(
            luna_id("Luna track ID: 123:42; source: original").as_deref(),
            Some("123")
        );
        assert_eq!(luna_id("Luna track ID: 123; source: replacement"), None);
    }
    #[test]
    fn parse_search_and_multi_disc_album() {
        let page=parse(br#"{"result":{"tracks":{"results":[{"id":"25","title":"Test","artists":[{"name":"A"}],"albums":[{"title":"B"}]}]}}}"#).unwrap();
        assert_eq!(page.rows[0].album, "B");
        let page =
            parse(br#"{"result":{"title":"Album","volumes":[[{"id":11}],[{"id":12}]]}}"#).unwrap();
        assert_eq!(page.rows[1].album, "Album");
    }
    #[test]
    fn network_failures_map_to_distinct_causes() {
        // curl's own exit codes, so the catalogue line can name the real cause
        // instead of one generic "network error or timeout".
        assert_eq!(
            network_error(Some(6)),
            "Yandex hostname could not be resolved (DNS)"
        );
        assert_eq!(network_error(Some(7)), "Could not connect to Yandex");
        assert_eq!(network_error(Some(28)), "Yandex request timed out");
        assert_eq!(network_error(Some(1)), "Yandex network error");
        assert_eq!(network_error(None), "Yandex network error");
    }
    #[test]
    fn empty_catalogue_reads_as_no_matches_not_a_summary() {
        let empty = Page {
            label: String::new(),
            rows: vec![],
        };
        assert_eq!(empty.status_message(), "No matching tracks on Yandex Music");
        let page = parse(br#"{"result":{"tracks":{"results":[{"id":"1","title":"T"}]}}}"#).unwrap();
        let message = page.status_message();
        assert!(message.contains("tracks"), "unexpected summary: {message}");
        assert!(!message.contains("No matching"));
    }
}
