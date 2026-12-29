//! Lyrics loading and parsing.
//!
//! Lookup order: local `.lrc` or `.txt` sidecar → embedded lyrics tag →
//! local cache → LRCLIB (when online lookups are enabled). Online responses
//! are metadata-validated and negative results are cached so repeated tracks
//! never hammer the API.

use crate::model::{Track, TrackSource, UNKNOWN_ALBUM, match_text, normalize_match_text};
use crate::online::{self, http_get_text, url_encode};
use lofty::config::ParseOptions;
use lofty::file::TaggedFileExt;
use lofty::prelude::ItemKey;
use lofty::probe::Probe;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LyricLine {
    /// Seconds from the start, or `None` for unsynchronised lyrics.
    pub time: Option<f64>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LyricsSource {
    LocalLrc,
    Embedded,
    Cache,
    Lrclib,
}

impl LyricsSource {
    pub fn label(self) -> &'static str {
        match self {
            LyricsSource::LocalLrc => "local file",
            LyricsSource::Embedded => "embedded tags",
            LyricsSource::Cache => "local cache",
            LyricsSource::Lrclib => "LRCLIB",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Lyrics {
    pub track_id: String,
    pub lines: Vec<LyricLine>,
    pub synced: bool,
    pub source: LyricsSource,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LyricLoad {
    Found(Lyrics),
    NotFound,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct LyricsEvent {
    pub track_id: String,
    pub result: LyricLoad,
}

impl Lyrics {
    pub fn text_lines(&self) -> Vec<&str> {
        self.lines.iter().map(|l| l.text.as_str()).collect()
    }
}

/// Parses LRC or plain lyrics. Timestamped lines become synchronised; files
/// without timestamps remain plain text. Metadata tags like `[ar:...]` are
/// ignored and `[offset:...]` is applied.
pub fn parse_lyrics_text(text: &str) -> Option<(Vec<LyricLine>, bool)> {
    let mut timed: Vec<LyricLine> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut offset_ms: i64 = 0;

    for raw in text.lines() {
        let trimmed = raw.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        let mut rest = trimmed;
        let mut times: Vec<f64> = Vec::new();
        let mut had_tag = false;
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                break;
            };
            let inner = &after_open[..close];
            let after = after_open[close + 1..].trim_start();
            if let Some(ms) = parse_timestamp(inner) {
                times.push(ms);
                had_tag = true;
            } else if let Some(value) = inner.to_ascii_lowercase().strip_prefix("offset:") {
                had_tag = true;
                if let Ok(parsed) = value.trim().parse::<i64>() {
                    offset_ms = parsed;
                }
            } else if is_metadata_tag(inner) {
                had_tag = true;
            } else {
                // Not a tag at all (e.g. "[Chorus]"): keep as sung text.
                break;
            }
            rest = after;
        }
        let content = rest.trim();
        if !times.is_empty() {
            if !content.is_empty() {
                for time in times {
                    timed.push(LyricLine {
                        time: Some(time),
                        text: content.to_string(),
                    });
                }
            }
        } else if !had_tag {
            plain.push(trimmed.to_string());
        } else if !content.is_empty() && rest.len() == trimmed.len() {
            // A line starting with '[' that is actually sung text.
            plain.push(trimmed.to_string());
        }
    }

    if !timed.is_empty() {
        let shift = offset_ms as f64 / 1000.0;
        for line in &mut timed {
            if let Some(t) = line.time {
                line.time = Some((t + shift).max(0.0));
            }
        }
        timed.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        return Some((timed, true));
    }
    if plain.iter().any(|line| !line.trim().is_empty()) {
        let lines = plain
            .into_iter()
            .map(|text| LyricLine { time: None, text })
            .collect();
        return Some((lines, false));
    }
    None
}

/// Removes `<mm:ss.xx>` word-level timestamp tokens found in Apple/MP4
/// embedded synced lyrics (the format iTunes writes into its lyrics atom).
/// The remaining words parse as ordinary lyrics. Angle brackets that are not
/// timestamps (e.g. `love <3`) are kept verbatim.
fn strip_word_timestamps(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(relative) = rest[open + 1..].find('>') else {
            // Unterminated '<': everything from here on stays verbatim.
            out.push_str(&rest[..open]);
            out.push_str(&rest[open..]);
            return out;
        };
        let inner = &rest[open + 1..open + 1 + relative];
        let is_timestamp = inner.contains(':')
            && inner
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ':' | '.' | ','));
        out.push_str(&rest[..open]);
        if is_timestamp {
            rest = &rest[open + 1 + relative + 1..];
        } else {
            out.push_str(&rest[open..open + 1 + relative + 1]);
            rest = &rest[open + 1 + relative + 1..];
        }
    }
    out.push_str(rest);
    out
}

fn is_metadata_tag(inner: &str) -> bool {
    let lower = inner.trim().to_ascii_lowercase();
    let Some((key, _)) = lower.split_once(':') else {
        return false;
    };
    matches!(
        key.trim(),
        "ar" | "ti" | "al" | "au" | "by" | "re" | "length" | "offset" | "la" | "ve"
    )
}

fn parse_timestamp(inner: &str) -> Option<f64> {
    let (minutes, seconds) = inner.trim().split_once(':')?;
    let minutes: u32 = minutes.trim().parse().ok()?;
    let (sec_part, frac_part) = match seconds.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (seconds, None),
    };
    let seconds: u32 = sec_part.trim().parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    let frac = match frac_part {
        Some(raw) if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) => {
            let value: f64 = raw.parse().ok()?;
            value / 10f64.powi(raw.len() as i32)
        }
        Some(_) => return None,
        None => 0.0,
    };
    Some(f64::from(minutes) * 60.0 + f64::from(seconds) + frac)
}

/// Index of the line active at `position`. Returns `None` before the first
/// timestamp or for plain (unsynchronised) lyrics.
pub fn current_line_index(lines: &[LyricLine], position: f64) -> Option<usize> {
    let mut found = None;
    for (idx, line) in lines.iter().enumerate() {
        let time = line.time?;
        if time <= position {
            found = Some(idx);
        } else {
            break;
        }
    }
    found
}

/// Reads a `.lrc` sidecar next to a local audio file (case-insensitive).
pub fn find_local_lrc(track: &Track) -> Option<(Vec<LyricLine>, bool)> {
    find_sidecar(track, &["lrc"])
}

fn find_sidecar(track: &Track, extensions: &[&str]) -> Option<(Vec<LyricLine>, bool)> {
    let path = track.local_path()?;
    let dir = path.parent()?;
    let filename = path.file_name()?;
    let mut entries = None;
    for &extension in extensions {
        // Prefer track.lrc over track.flac.lrc, and both over any plain .txt.
        let mut appended = filename.to_os_string();
        appended.push(".");
        appended.push(extension);
        for direct in [path.with_extension(extension), dir.join(appended)] {
            if let Some((lines, synced)) = read_sidecar(&direct) {
                return Some((lines, synced));
            }
            let Some(name) = direct.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let wanted = name.to_lowercase();
            // Only scan after an exact path failed and only once for a track.
            let candidates = entries.get_or_insert_with(|| {
                let mut found: Vec<_> = fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name();
                        let name = name.to_str()?;
                        let extension = Path::new(name).extension()?.to_str()?;
                        extensions
                            .iter()
                            .any(|ext| extension.eq_ignore_ascii_case(ext))
                            .then(|| (name.to_lowercase(), entry.path()))
                    })
                    .collect();
                found.sort_unstable();
                found
            });
            for (_, candidate) in candidates
                .iter()
                .filter(|(name, candidate)| *name == wanted && *candidate != direct)
            {
                if let Some((lines, synced)) = read_sidecar(candidate) {
                    return Some((lines, synced));
                }
            }
        }
    }
    None
}

fn read_sidecar(path: &Path) -> Option<(Vec<LyricLine>, bool)> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || !(1..=MAX_BYTES).contains(&metadata.len()) {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let (encoded, little_endian) = match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => (rest, true),
        [0xfe, 0xff, rest @ ..] => (rest, false),
        _ => return parse_lyrics_text(std::str::from_utf8(&bytes).ok()?),
    };
    let (units, remainder) = encoded.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let decode: fn([u8; 2]) -> u16 = if little_endian {
        u16::from_le_bytes
    } else {
        u16::from_be_bytes
    };
    let words: Vec<_> = units.iter().copied().map(decode).collect();
    parse_lyrics_text(&String::from_utf16(&words).ok()?)
}

/// Extracts embedded lyrics from audio tags when present.
pub fn extract_embedded_lyrics(track: &Track) -> Option<(Vec<LyricLine>, bool)> {
    let TrackSource::Local { path } = &track.source else {
        return None;
    };
    let options = ParseOptions::new().read_cover_art(false);
    let parsed = Probe::open(path).ok()?.options(options).read().ok()?;
    let primary = parsed.primary_tag();
    primary
        .into_iter()
        .chain(
            parsed
                .tags()
                .iter()
                .filter(|tag| primary.is_none_or(|first| !std::ptr::eq(first, *tag))),
        )
        .flat_map(|tag| {
            tag.get_strings(ItemKey::Lyrics)
                .chain(tag.get_strings(ItemKey::UnsyncLyrics))
        })
        // Embedded tags may carry Apple-style `<mm:ss.xx>` word timestamps;
        // strip them so the text parses as ordinary lyrics.
        .find_map(|text| parse_lyrics_text(&strip_word_timestamps(text)))
}

pub fn lyrics_cache_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("lyrics")
}

pub fn lyrics_cache_stem(track: &Track) -> String {
    online::cache_key(&format!(
        "{}|{}|{}|{:.0}",
        track.artist, track.title, track.album, track.duration
    ))
}

fn cache_file(cache_dir: &Path, track: &Track) -> PathBuf {
    lyrics_cache_dir(cache_dir).join(format!("{}.json", lyrics_cache_stem(track)))
}

fn negative_file(cache_dir: &Path, track: &Track) -> PathBuf {
    online::media_miss_path(&lyrics_cache_dir(cache_dir), &lyrics_cache_stem(track))
}

fn parse_cached(track: &Track, path: &Path) -> Option<Lyrics> {
    let text = fs::read_to_string(path).ok()?;
    let mut lyrics: Lyrics = serde_json::from_str(&text).ok()?;
    lyrics.track_id = track.id.clone();
    Some(lyrics)
}

fn write_positive_cache(cache_dir: &Path, track: &Track, lyrics: &Lyrics) {
    let dir = lyrics_cache_dir(cache_dir);
    if fs::create_dir_all(&dir).is_ok()
        && let Ok(json) = serde_json::to_vec(lyrics)
    {
        let _ = crate::config::write_atomic(&cache_file(cache_dir, track), &json);
        let _ = fs::remove_file(negative_file(cache_dir, track));
    }
}

fn write_negative_cache(cache_dir: &Path, track: &Track) {
    let dir = lyrics_cache_dir(cache_dir);
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(negative_file(cache_dir, track), b"no lyrics");
    }
}

/// Validates an LRCLIB response against the track metadata and converts it.
pub fn lyrics_from_lrclib(track: &Track, value: &serde_json::Value) -> Option<Lyrics> {
    let track_name = value.get("trackName").and_then(|v| v.as_str())?;
    let artist_name = value.get("artistName").and_then(|v| v.as_str())?;
    if !match_text(&track.title, track_name) {
        return None;
    }
    let artist_ok = match_text(&track.artist, artist_name)
        || track
            .album_artist
            .as_deref()
            .is_some_and(|a| match_text(a, artist_name));
    if !artist_ok {
        return None;
    }
    // Duration check when both sides have a duration.
    if track.duration > 0.0
        && let Some(duration) = value.get("duration").and_then(|v| v.as_f64())
        && duration > 0.0
        && (duration - track.duration).abs() > 5.0
    {
        return None;
    }
    let synced_text = value
        .get("syncedLyrics")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let plain_text = value
        .get("plainLyrics")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let (lines, synced) = if let Some(text) = synced_text {
        match parse_lyrics_text(text) {
            Some((lines, true)) => (lines, true),
            Some((lines, false)) => (lines, false),
            None => return None,
        }
    } else {
        let text = plain_text?;
        parse_lyrics_text(text)?
    };
    let other_album = track.album != UNKNOWN_ALBUM
        && !track.album.trim().is_empty()
        && value["albumName"].as_str().is_some_and(|a| {
            !a.trim().is_empty() && normalize_match_text(a) != normalize_match_text(&track.album)
        });
    if synced {
        // Never attach timers from a live/remix/cover just because its title
        // contains the requested title. Different releases require both an
        // exact artist/title and independently close recording lengths.
        if normalize_match_text(track_name) != normalize_match_text(&track.title)
            || !(normalize_match_text(artist_name) == normalize_match_text(&track.artist)
                || track
                    .album_artist
                    .as_deref()
                    .is_some_and(|a| normalize_match_text(a) == normalize_match_text(artist_name)))
            || (other_album && !duration_gap(track, value).is_some_and(|d| d <= 2.0))
        {
            return None;
        }
    } else if other_album {
        return None;
    }
    Some(Lyrics {
        track_id: track.id.clone(),
        lines,
        synced,
        source: LyricsSource::Lrclib,
    })
}

fn lrclib_get_url(track: &Track) -> String {
    let mut url = format!(
        "https://lrclib.net/api/get?artist_name={}&track_name={}",
        url_encode(&track.artist),
        url_encode(&track.title)
    );
    if track.album != UNKNOWN_ALBUM && !track.album.trim().is_empty() {
        url.push_str(&format!("&album_name={}", url_encode(&track.album)));
    }
    if track.duration > 0.0 {
        url.push_str(&format!("&duration={}", track.duration.round() as i64));
    }
    url
}

fn lrclib_search_url(track: &Track) -> String {
    format!(
        "https://lrclib.net/api/search?track_name={}&artist_name={}",
        url_encode(&track.title),
        url_encode(&track.artist)
    )
}

fn fetch_lrclib(track: &Track) -> Result<Option<Lyrics>, String> {
    fetch_lrclib_with(track, |url| {
        online::throttle("lrclib", Duration::from_millis(500));
        http_get_text(url, &[], 8)
    })
}

fn has_lrclib_identity(value: &serde_json::Value) -> bool {
    value.get("trackName").and_then(|v| v.as_str()).is_some()
        && value.get("artistName").and_then(|v| v.as_str()).is_some()
}

fn duration_gap(track: &Track, value: &serde_json::Value) -> Option<f64> {
    let candidate = value["duration"].as_f64()?;
    (track.duration > 0.0 && candidate > 0.0).then(|| (track.duration - candidate).abs())
}

fn fetch_lrclib_with(
    track: &Track,
    mut get: impl FnMut(&str) -> Result<String, String>,
) -> Result<Option<Lyrics>, String> {
    let mut exact_plain = None;
    let get_error = match get(&lrclib_get_url(track)) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) if has_lrclib_identity(&value) => {
                if let Some(lyrics) = lyrics_from_lrclib(track, &value) {
                    if lyrics.synced {
                        return Ok(Some(lyrics));
                    }
                    exact_plain = Some(lyrics);
                }
                None
            }
            _ => Some("invalid LRCLIB lookup response".into()),
        },
        Err(err) if online::is_not_found_error(&err) => None,
        Err(err) => Some(err),
    };

    let search = get(&lrclib_search_url(track)).and_then(|text| {
        let values: Vec<serde_json::Value> = serde_json::from_str(&text)
            .map_err(|_| "invalid LRCLIB search response".to_string())?;
        let mut malformed = false;
        let mut best = None;
        for value in &values {
            if !has_lrclib_identity(value) {
                malformed = true;
                continue;
            }
            let Some(lyrics) = lyrics_from_lrclib(track, value) else {
                continue;
            };
            let album = value["albumName"].as_str().is_some_and(|a| {
                !a.trim().is_empty()
                    && normalize_match_text(a) == normalize_match_text(&track.album)
            });
            let gap = duration_gap(track, value).unwrap_or(f64::INFINITY);
            let rank = (lyrics.synced, album, -gap);
            if best.as_ref().is_none_or(|(old, _)| rank > *old) {
                best = Some((rank, lyrics));
            }
        }
        if malformed && best.is_none() {
            return Err("invalid LRCLIB search result".into());
        }
        Ok(best.map(|(_, lyrics)| lyrics))
    });
    match search {
        Ok(Some(lyrics)) if lyrics.synced => Ok(Some(lyrics)),
        _ if exact_plain.is_some() => Ok(exact_plain),
        Ok(None) if get_error.is_some() => Err(get_error.unwrap()),
        other => other,
    }
}

/// Synchronous loader used by the background worker and tests.
pub fn load_lyrics(track: &Track, cache_dir: &Path, online_enabled: bool) -> LyricLoad {
    load_lyrics_with(track, cache_dir, online_enabled, fetch_lrclib)
}

fn load_lyrics_with(
    track: &Track,
    cache_dir: &Path,
    online_enabled: bool,
    lookup: impl FnOnce(&Track) -> Result<Option<Lyrics>, String>,
) -> LyricLoad {
    // 1. Local LRC or plain-text sidecar.
    if let Some((lines, synced)) = find_sidecar(track, &["lrc", "txt"]) {
        return LyricLoad::Found(Lyrics {
            track_id: track.id.clone(),
            lines,
            synced,
            source: LyricsSource::LocalLrc,
        });
    }
    // 2. Embedded lyrics tag.
    if let Some((lines, synced)) = extract_embedded_lyrics(track) {
        return LyricLoad::Found(Lyrics {
            track_id: track.id.clone(),
            lines,
            synced,
            source: LyricsSource::Embedded,
        });
    }
    // Legacy plain-only positive entries were effectively permanent. Recheck
    // them on first use and then at most daily; retain usable text offline.
    let cached = parse_cached(track, &cache_file(cache_dir, track));
    let checked =
        lyrics_cache_dir(cache_dir).join(format!("{}.sync-check-v1", lyrics_cache_stem(track)));
    if !online_enabled
        || has_negative_cache(cache_dir, track)
        || cached
            .as_ref()
            .is_some_and(|l| l.synced || online::recent_media_miss(&checked))
    {
        return cached.map_or(LyricLoad::NotFound, LyricLoad::Found);
    }
    let result = lookup(track);
    match result {
        Ok(Some(lyrics)) => {
            write_positive_cache(cache_dir, track, &lyrics);
            if !lyrics.synced {
                let _ = fs::write(checked, b"");
            }
            LyricLoad::Found(lyrics)
        }
        _ if cached.is_some() => {
            let _ = fs::write(checked, b"");
            LyricLoad::Found(cached.unwrap())
        }
        Ok(None) => {
            write_negative_cache(cache_dir, track);
            LyricLoad::NotFound
        }
        Err(err) => LyricLoad::Error(err),
    }
}

/// Async wrapper used by the UI. Never blocks the render thread.
pub fn spawn_lyrics_load(
    track: Track,
    cache_dir: PathBuf,
    online_enabled: bool,
    on_event: impl Fn(LyricsEvent) + Send + 'static,
) {
    let _ = thread::Builder::new()
        .name("volna-lyrics".into())
        .spawn(move || {
            let result = load_lyrics(&track, &cache_dir, online_enabled);
            on_event(LyricsEvent {
                track_id: track.id.clone(),
                result,
            });
        });
}

/// Helper for tests and callers: checks whether a track has a cached miss.
pub fn has_negative_cache(cache_dir: &Path, track: &Track) -> bool {
    online::recent_media_miss(&negative_file(cache_dir, track))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TrackSource;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "volna-lyrics-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_track(artist: &str, album: &str, title: &str) -> Track {
        Track {
            id: format!("local:/m/{title}.flac"),
            source: TrackSource::Local {
                path: PathBuf::from(format!("/m/{title}.flac")),
            },
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            genre: None,
            album_artist: None,
            track_no: Some(1),
            disc_no: Some(1),
            year: Some(2020),
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            added_at: None,
            duration: 200.0,
            sample_rate: Some(44_100),
            bitrate: Some(900),
            format: "FLAC".into(),
        }
    }

    fn local_fixture(dir: &Path, file: &str) -> Track {
        let path = dir.join(file);
        fs::write(&path, b"placeholder used only for testing lyric discovery").unwrap();
        let mut track = test_track("Fixture artist", "Fixture album", "Fixture track");
        track.source = TrackSource::Local { path };
        track
    }

    fn assert_local_text(track: &Track, cache: &Path, expected: &str, synced: bool) {
        let LyricLoad::Found(lyrics) = load_lyrics(track, cache, false) else {
            panic!("expected local text {expected:?}");
        };
        assert_eq!(lyrics.lines[0].text, expected);
        assert_eq!(lyrics.synced, synced);
        assert_eq!(lyrics.track_id, track.id);
    }

    #[test]
    fn local_discovery_matches_unicode_case_after_bad_exact_lrc() {
        let dir = temp_dir("case");
        let track = local_fixture(&dir, "Пример.flac");
        fs::write(dir.join("Пример.lrc"), [0xff]).unwrap();
        fs::write(dir.join("ПРИМЕР.LRC"), "[00:01.00]Case-folded fixture").unwrap();
        fs::write(dir.join("Пример.txt"), "Lower discovery priority").unwrap();
        assert_local_text(&track, &dir.join("cache"), "Case-folded fixture", true);
    }

    #[test]
    fn local_discovery_matches_plain_txt_before_cache_or_negative_marker() {
        let dir = temp_dir("plain");
        let cache = dir.join("cache");
        let track = local_fixture(&dir, "One.flac");
        fs::write(dir.join("lyrics.txt"), "Do not attach generic text").unwrap();
        assert_eq!(load_lyrics(&track, &cache, false), LyricLoad::NotFound);
        write_positive_cache(
            &cache,
            &track,
            &Lyrics {
                track_id: track.id.clone(),
                source: LyricsSource::Lrclib,
                synced: false,
                lines: vec![LyricLine {
                    time: None,
                    text: "Older cached fixture".into(),
                }],
            },
        );
        write_negative_cache(&cache, &track);
        fs::write(dir.join("One.TXT"), "New local fixture").unwrap();
        assert_local_text(&track, &cache, "New local fixture", false);
    }

    #[test]
    fn local_discovery_accepts_lrc_appended_to_audio_filename() {
        let dir = temp_dir("full-stem");
        let track = local_fixture(&dir, "One.flac");
        fs::write(dir.join("One.flac.lrc"), "[00:01.00]Full filename fixture").unwrap();
        assert_local_text(&track, &dir.join("cache"), "Full filename fixture", true);
    }

    #[test]
    fn local_discovery_accepts_bom_marked_utf16_sidecars() {
        let dir = temp_dir("utf16");
        let track = local_fixture(&dir, "One.flac");
        for (bom, encode) in [
            ([0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2]),
            ([0xfe, 0xff], u16::to_be_bytes),
        ] {
            let bytes: Vec<u8> = bom
                .into_iter()
                .chain("[00:01.00]Тестовая строка".encode_utf16().flat_map(encode))
                .collect();
            fs::write(dir.join("One.lrc"), bytes).unwrap();
            assert_local_text(&track, &dir.join("cache"), "Тестовая строка", true);
        }
    }

    fn write_tagged_flac(path: &Path, comments: &[&str], id3_text: Option<&str>) {
        use lofty::config::WriteOptions;
        use lofty::tag::{Tag, TagExt, TagType};
        let mut bytes = Vec::new();
        if let Some(text) = id3_text {
            let mut tag = Tag::new(TagType::Id3v2);
            assert!(tag.insert_text(ItemKey::UnsyncLyrics, text.into()));
            tag.dump_to(&mut bytes, WriteOptions::default()).unwrap();
        }
        // Metadata blocks only; no playback, codecs, or external test fixture needed.
        bytes.extend_from_slice(b"fLaC\x00\x00\x00\x22");
        let mut stream = [0; 34];
        stream[0..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        stream[10..14].copy_from_slice(&((44_100u32 << 12) | (1 << 9) | (15 << 4)).to_be_bytes());
        bytes.extend_from_slice(&stream);
        let mut vorbis = Vec::new();
        vorbis.extend_from_slice(&0u32.to_le_bytes()); // Empty vendor.
        vorbis.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for text in comments {
            vorbis.extend_from_slice(&(text.len() as u32).to_le_bytes());
            vorbis.extend_from_slice(text.as_bytes());
        }
        bytes.push(0x84); // Last block, VORBIS_COMMENT.
        bytes.extend_from_slice(&(vorbis.len() as u32).to_be_bytes()[1..]);
        bytes.extend(vorbis);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn local_discovery_tries_other_fields_when_lyrics_key_has_no_lines() {
        let dir = temp_dir("fields");
        let track = local_fixture(&dir, "One.flac");
        write_tagged_flac(
            track.local_path().unwrap(),
            &[
                "LYRICS=[ar:Fixture]",
                "UNSYNCEDLYRICS=Alternate field fixture",
            ],
            None,
        );
        assert_local_text(&track, &dir.join("cache"), "Alternate field fixture", false);
    }

    #[test]
    fn local_discovery_tries_secondary_tag_when_primary_has_no_lyrics() {
        let dir = temp_dir("secondary");
        let track = local_fixture(&dir, "One.flac");
        write_tagged_flac(
            track.local_path().unwrap(),
            &["TITLE=Fixture track"],
            Some("Secondary tag fixture"),
        );
        assert_local_text(&track, &dir.join("cache"), "Secondary tag fixture", false);
    }

    #[test]
    fn parses_synced_and_plain_lyrics() {
        let lrc = "[ar:Artist]\n[ti:Title]\n[00:01.50]First line\n[00:03.00][00:05.25]Repeated\n[offset:500]\n";
        let (lines, synced) = parse_lyrics_text(lrc).unwrap();
        assert!(synced);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "First line");
        assert!((lines[0].time.unwrap() - 2.0).abs() < 1e-6);
        assert_eq!(lines[1].text, "Repeated");
        assert!((lines[2].time.unwrap() - 5.75).abs() < 1e-6);
        assert_eq!(current_line_index(&lines, 0.0), None);
        assert_eq!(current_line_index(&lines, 2.2), Some(0));
        assert_eq!(current_line_index(&lines, 4.0), Some(1));
        assert_eq!(current_line_index(&lines, 100.0), Some(2));

        let (plain, synced) = parse_lyrics_text("Line one\n\nLine two\n").unwrap();
        assert!(!synced);
        assert_eq!(plain.len(), 2);
        assert_eq!(current_line_index(&plain, 10.0), None);
        assert!(parse_lyrics_text("  \n ").is_none());
    }

    #[test]
    fn strips_apple_word_timestamps_from_embedded_lyrics() {
        // Apple/MP4 embedded lyrics interleave `<mm:ss.xx>` tokens between
        // words; they must vanish so the text parses cleanly.
        let stripped = strip_word_timestamps("<00:01.54>When the <00:02.10>lights came on");
        assert_eq!(stripped, "When the lights came on");
        let (lines, synced) = parse_lyrics_text(&stripped).unwrap();
        assert!(!synced);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "When the lights came on");

        // Only real timestamps are removed; other angle brackets survive.
        assert_eq!(strip_word_timestamps("love <3 always"), "love <3 always");
        assert_eq!(strip_word_timestamps("a <b> c"), "a <b> c");
        assert_eq!(strip_word_timestamps("open <tag"), "open <tag");

        // LRC lines mixed with word timestamps keep their [mm:ss.xx] timing.
        let mixed = strip_word_timestamps("[00:12.00]Verse <00:12.10>one");
        let (lines, synced) = parse_lyrics_text(&mixed).unwrap();
        assert!(synced);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Verse one");
    }

    #[test]
    fn synced_search_uses_best_same_recording_after_plain_exact_hit() {
        let track = test_track("Unit Artist", "Unit Album", "Unit Track");
        let exact = serde_json::json!({"artistName":"Unit Artist","albumName":"Unit Album",
            "trackName":"Unit Track","duration":200.0,"plainLyrics":"Plain fixture"});
        let make = |name, album, duration, timed| {
            serde_json::json!({
            "artistName":"Unit Artist","trackName":name,"albumName":album,
            "duration":duration,"syncedLyrics":timed})
        };
        let results = serde_json::json!([
            exact,
            make(
                "Unit Track Live",
                "Unit Album",
                200.0,
                "[00:20]Live fixture"
            ),
            make(
                "Unit Track",
                "Compilation",
                199.0,
                "[00:09]Earlier candidate"
            ),
            make("Unit Track", "Compilation", 200.3, "[00:03]Best fixture"),
            make("Unit Track", "Other", 211.0, "[00:02]Wrong duration")
        ]);
        let mut responses = [Ok(exact.to_string()), Ok(results.to_string())].into_iter();
        let found = fetch_lrclib_with(&track, |_| responses.next().unwrap())
            .unwrap()
            .unwrap();
        assert!(found.synced);
        assert_eq!(found.lines[0].text, "Best fixture");
        assert_eq!(responses.len(), 0);
    }

    #[test]
    fn synced_search_does_not_discard_exact_plain_on_failure() {
        let track = test_track("Unit Artist", "Unit Album", "Unit Track");
        let exact = serde_json::json!({"artistName":"Unit Artist","albumName":"Unit Album",
            "trackName":"Unit Track","plainLyrics":"Original fixture"});
        for other in [
            Err("timeout".to_string()),
            Ok("not json".into()),
            Ok("[]".into()),
        ] {
            let mut replies = [Ok(exact.to_string()), other].into_iter();
            let found = fetch_lrclib_with(&track, |_| replies.next().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(found.lines[0].text, "Original fixture");
            assert!(!found.synced);
            assert_eq!(replies.len(), 0);
        }
    }

    #[test]
    fn synced_search_rechecks_old_plain_cache_without_hiding_lyrics_offline() {
        let dir = temp_dir("sync-cache");
        let track = test_track("Unit Artist", "Unit Album", "Unit Track");
        let plain = Lyrics {
            track_id: track.id.clone(),
            lines: vec![LyricLine {
                time: None,
                text: "Original fixture".into(),
            }],
            synced: false,
            source: LyricsSource::Lrclib,
        };
        write_positive_cache(&dir, &track, &plain);
        let never =
            |_: &Track| -> Result<Option<Lyrics>, String> { panic!("unexpected network access") };
        assert_eq!(
            load_lyrics_with(&track, &dir, false, never),
            LyricLoad::Found(plain.clone())
        );
        assert_eq!(
            load_lyrics_with(&track, &dir, true, |_| Err("offline".into())),
            LyricLoad::Found(plain.clone())
        );
        assert_eq!(
            load_lyrics_with(&track, &dir, true, never),
            LyricLoad::Found(plain.clone())
        );
        let other_dir = temp_dir("sync-upgrade");
        write_positive_cache(&other_dir, &track, &plain);
        let mut timed = plain;
        timed.synced = true;
        timed.lines[0].time = Some(2.0);
        assert_eq!(
            load_lyrics_with(&track, &other_dir, true, |_| Ok(Some(timed.clone()))),
            LyricLoad::Found(timed.clone())
        );
        assert_eq!(
            load_lyrics_with(&track, &other_dir, false, never),
            LyricLoad::Found(timed)
        );
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(other_dir).unwrap();
    }

    #[test]
    fn synced_search_requires_recording_evidence_for_other_album() {
        let mut track = test_track("Unit Artist", "Unit Album", "Unit Track");
        track.album_artist = Some("Unit Ensemble".into());
        let mut candidate = serde_json::json!({"artistName":"Unit Ensemble", "albumName":"Reissue",
            "trackName":"Unit Track", "duration":201.9, "syncedLyrics":"[00:02.00]Test phrase"});
        assert!(lyrics_from_lrclib(&track, &candidate).unwrap().synced);
        candidate["duration"] = serde_json::json!(203);
        assert!(lyrics_from_lrclib(&track, &candidate).is_none());
        candidate["duration"] = serde_json::Value::Null;
        assert!(lyrics_from_lrclib(&track, &candidate).is_none());
        candidate["duration"] = serde_json::json!(200);
        candidate["artistName"] = serde_json::json!("Unit Artists Orchestra");
        assert!(lyrics_from_lrclib(&track, &candidate).is_none());
        candidate["artistName"] = serde_json::json!("Unit Artist");
        candidate["trackName"] = serde_json::json!("Unit Track Demo");
        assert!(lyrics_from_lrclib(&track, &candidate).is_none());
    }
    #[test]
    fn validates_lrclib_metadata() {
        let track = test_track("Daft Punk", "Discovery", "One More Time");
        let good = serde_json::json!({
            "trackName": "One More Time",
            "artistName": "Daft Punk",
            "albumName": "Discovery",
            "duration": 200.4,
            "syncedLyrics": "[00:01.00]One more time",
            "plainLyrics": "One more time"
        });
        let lyrics = lyrics_from_lrclib(&track, &good).unwrap();
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.len(), 1);

        let wrong_artist = serde_json::json!({
            "trackName": "One More Time", "artistName": "Someone Else",
            "albumName": "Discovery", "duration": 200.0, "plainLyrics": "x"
        });
        assert!(lyrics_from_lrclib(&track, &wrong_artist).is_none());
        let wrong_title = serde_json::json!({
            "trackName": "Another Song", "artistName": "Daft Punk",
            "albumName": "Discovery", "duration": 200.0, "plainLyrics": "x"
        });
        assert!(lyrics_from_lrclib(&track, &wrong_title).is_none());
        let wrong_duration = serde_json::json!({
            "trackName": "One More Time", "artistName": "Daft Punk",
            "albumName": "Discovery", "duration": 30.0, "plainLyrics": "x"
        });
        assert!(lyrics_from_lrclib(&track, &wrong_duration).is_none());
        let wrong_album = serde_json::json!({
            "trackName": "One More Time", "artistName": "Daft Punk",
            "albumName": "Homework", "duration": 200.0, "plainLyrics": "x"
        });
        assert!(lyrics_from_lrclib(&track, &wrong_album).is_none());
    }

    #[test]
    fn malformed_lrclib_lookup_is_not_a_cacheable_miss() {
        let track = test_track("Artist", "Album", "Song");
        let not_found = "curl: (22) The requested URL returned error: 404";
        for bad in ["", "<html>proxy error</html>", "[{", "{}", "[null]"] {
            let mut replies = [Err(not_found.into()), Ok(bad.into())].into_iter();
            assert!(
                fetch_lrclib_with(&track, |_| replies.next().unwrap()).is_err(),
                "{bad:?}"
            );
        }
        let mut replies = [Ok("<html>error</html>".into()), Ok("[]".into())].into_iter();
        assert!(fetch_lrclib_with(&track, |_| replies.next().unwrap()).is_err());
        let mut replies = [Err(not_found.into()), Ok("[]".into())].into_iter();
        assert_eq!(
            fetch_lrclib_with(&track, |_| replies.next().unwrap()),
            Ok(None)
        );
        let fixture = serde_json::json!([{
            "trackName": "Song", "artistName": "Artist", "albumName": "Album",
            "duration": 200.0, "plainLyrics": "Synthetic fixture line"
        }]);
        let mut replies = [Ok("<html>error</html>".into()), Ok(fixture.to_string())].into_iter();
        assert!(
            fetch_lrclib_with(&track, |_| replies.next().unwrap())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn legacy_and_stale_misses_do_not_hide_results_forever() {
        let cache = temp_dir("miss-expiry");
        let track = test_track("Artist", "Album", "Other");
        fs::create_dir_all(lyrics_cache_dir(&cache)).unwrap();
        let marker = negative_file(&cache, &track);
        let legacy = lyrics_cache_dir(&cache).join(format!("{}.miss", lyrics_cache_stem(&track)));
        fs::write(&legacy, b"no lyrics").unwrap();
        assert!(
            !has_negative_cache(&cache, &track),
            "legacy marker must not suppress a new lookup"
        );
        write_negative_cache(&cache, &track);
        assert!(has_negative_cache(&cache, &track));
        assert!(legacy.is_file());
        let times = fs::FileTimes::new()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60));
        fs::OpenOptions::new()
            .write(true)
            .open(marker)
            .unwrap()
            .set_times(times)
            .unwrap();
        assert!(
            !has_negative_cache(&cache, &track),
            "an old marker must expire"
        );
        let _ = fs::remove_dir_all(cache);
    }

    #[test]
    fn local_lrc_cache_and_offline_paths() {
        let dir = temp_dir("local");
        let audio = dir.join("song.wav");
        fs::write(&audio, b"not really audio").unwrap();
        fs::write(dir.join("song.lrc"), "[00:00.50]Hello\n[00:02.00]World\n").unwrap();
        let mut track = test_track("Artist", "Album", "Song");
        track.source = TrackSource::Local {
            path: audio.clone(),
        };
        let cache = dir.join("cache");

        let LyricLoad::Found(lyrics) = load_lyrics(&track, &cache, false) else {
            panic!("expected local lrc");
        };
        assert_eq!(lyrics.source, LyricsSource::LocalLrc);
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.len(), 2);

        // Remove LRC; offline without cache -> NotFound, no negative marker.
        fs::remove_file(dir.join("song.lrc")).unwrap();
        assert_eq!(load_lyrics(&track, &cache, false), LyricLoad::NotFound);
        assert!(!has_negative_cache(&cache, &track));

        // Simulate a positive cache entry.
        let cached = Lyrics {
            track_id: track.id.clone(),
            lines: vec![LyricLine {
                time: None,
                text: "Cached line".into(),
            }],
            synced: false,
            source: LyricsSource::Lrclib,
        };
        write_positive_cache(&cache, &track, &cached);
        let LyricLoad::Found(loaded) = load_lyrics(&track, &cache, false) else {
            panic!("expected cache");
        };
        assert_eq!(loaded.lines[0].text, "Cached line");

        // Negative marker short-circuits online fetching.
        let track2 = test_track("Artist", "Album", "Other");
        write_negative_cache(&cache, &track2);
        assert!(has_negative_cache(&cache, &track2));
        assert_eq!(load_lyrics(&track2, &cache, true), LyricLoad::NotFound);
        let _ = fs::remove_dir_all(dir);
    }
}
