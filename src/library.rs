//! Local music library: metadata scanning, caching, grouping and search.

use crate::config::{AlbumSortKey, SortKey, write_atomic};
use crate::model::{
    Track, TrackSource, UNKNOWN_ALBUM, UNKNOWN_ARTIST, VARIOUS_ARTISTS, track_album_key,
};
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::prelude::{Accessor, ItemKey};
use lofty::probe::Probe;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// File extensions handled by the local provider.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "alac", "aiff", "aif", "ape", "wv",
];
/// Bumped to 2 when `Track.genre` was added: caches written by older builds
/// predate the field, so dropping them forces one rescan that fills genres.
/// Version 3 indexes Luna provenance and checks the FLAC container.
pub const CACHE_VERSION: u32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub struct AlbumGroup {
    pub key: String,
    pub title: String,
    /// Album artist when present, otherwise the track artist.
    pub artist: String,
    pub album_artist: Option<String>,
    pub release_id: Option<String>,
    pub compilation: bool,
    pub year: Option<u32>,
    /// Indices into `Library::tracks`, in disc/track order.
    pub tracks: Vec<usize>,
    pub duration: f64,
}

impl AlbumGroup {
    pub fn disc_count(&self, tracks: &[Track]) -> u32 {
        self.tracks
            .iter()
            .filter_map(|&i| tracks.get(i).and_then(|t| t.disc_no))
            .max()
            .unwrap_or(1)
            .max(1)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArtistGroup {
    pub name: String,
    pub album_count: usize,
    pub track_count: usize,
    /// Indices into `Library::tracks`.
    pub tracks: Vec<usize>,
    pub duration: f64,
}

/// Sorted tracks plus precomputed album/artist groups and search keys.
#[derive(Clone, Debug, Default)]
pub struct Library {
    pub tracks: Vec<Track>,
    pub albums: Vec<AlbumGroup>,
    pub artists: Vec<ArtistGroup>,
    track_search: Vec<String>,
    album_search: Vec<String>,
    artist_search: Vec<String>,
}

fn compare_tracks(a: &Track, b: &Track, key: SortKey) -> std::cmp::Ordering {
    let lc = |s: &str| s.to_lowercase();
    let none_last_u32 = |x: Option<u32>| x.unwrap_or(u32::MAX);
    let none_oldest_i64 = |x: Option<i64>| x.unwrap_or(i64::MIN);
    let primary = match key {
        SortKey::Title => lc(&a.title).cmp(&lc(&b.title)),
        SortKey::Artist => lc(&a.artist)
            .cmp(&lc(&b.artist))
            .then_with(|| lc(&a.album).cmp(&lc(&b.album)))
            .then_with(|| none_last_u32(a.disc_no).cmp(&none_last_u32(b.disc_no)))
            .then_with(|| none_last_u32(a.track_no).cmp(&none_last_u32(b.track_no))),
        SortKey::Album => lc(&a.album)
            .cmp(&lc(&b.album))
            .then_with(|| lc(&a.artist).cmp(&lc(&b.artist)))
            .then_with(|| none_last_u32(a.disc_no).cmp(&none_last_u32(b.disc_no)))
            .then_with(|| none_last_u32(a.track_no).cmp(&none_last_u32(b.track_no))),
        SortKey::Year => none_last_u32(a.year)
            .cmp(&none_last_u32(b.year))
            .then_with(|| lc(&a.album).cmp(&lc(&b.album)))
            .then_with(|| none_last_u32(a.disc_no).cmp(&none_last_u32(b.disc_no)))
            .then_with(|| none_last_u32(a.track_no).cmp(&none_last_u32(b.track_no))),
        SortKey::Duration => a
            .duration
            .partial_cmp(&b.duration)
            .unwrap_or(std::cmp::Ordering::Equal),
        SortKey::DateAdded => none_oldest_i64(a.added_at).cmp(&none_oldest_i64(b.added_at)),
        SortKey::TrackNo => none_last_u32(a.disc_no)
            .cmp(&none_last_u32(b.disc_no))
            .then_with(|| none_last_u32(a.track_no).cmp(&none_last_u32(b.track_no)))
            .then_with(|| lc(&a.album).cmp(&lc(&b.album)))
            .then_with(|| lc(&a.artist).cmp(&lc(&b.artist))),
    };
    primary
        .then_with(|| lc(&a.title).cmp(&lc(&b.title)))
        .then_with(|| a.id.cmp(&b.id))
}

impl Library {
    pub fn new(tracks: Vec<Track>) -> Self {
        Self::with_sort(tracks, SortKey::Artist, false)
    }

    /// Builds the library with tracks sorted by the requested key. Albums are
    /// grouped by release id / album artist + title and are independent of the
    /// track sort order, so compilations and multi-disc releases stay intact.
    pub fn with_sort(mut tracks: Vec<Track>, sort_key: SortKey, desc: bool) -> Self {
        tracks.sort_by(|a, b| {
            let ord = compare_tracks(a, b, sort_key);
            if desc { ord.reverse() } else { ord }
        });

        let mut album_map: HashMap<String, AlbumGroup> = HashMap::new();
        for (idx, track) in tracks.iter().enumerate() {
            let key = track_album_key(track);
            let album_artist = track
                .album_artist
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .or_else(|| track.compilation.then(|| VARIOUS_ARTISTS.to_string()));
            let entry = album_map.entry(key.clone()).or_insert_with(|| AlbumGroup {
                key: key.clone(),
                title: track.album.clone(),
                artist: album_artist.clone().unwrap_or_else(|| track.artist.clone()),
                album_artist: album_artist.clone(),
                release_id: track.release_id.clone(),
                compilation: track.compilation,
                year: None,
                tracks: Vec::new(),
                duration: 0.0,
            });
            entry.year = entry.year.or(track.year);
            if entry.release_id.is_none() {
                entry.release_id = track.release_id.clone();
            }
            entry.compilation |= track.compilation;
            entry.tracks.push(idx);
            entry.duration += track.duration;
        }
        let mut albums: Vec<AlbumGroup> = album_map.into_values().collect();
        for album in &mut albums {
            album.tracks.sort_by(|&a, &b| {
                let ta = &tracks[a];
                let tb = &tracks[b];
                (
                    ta.disc_no.unwrap_or(1),
                    ta.track_no.unwrap_or(u32::MAX),
                    ta.title.to_lowercase(),
                    ta.id.clone(),
                )
                    .cmp(&(
                        tb.disc_no.unwrap_or(1),
                        tb.track_no.unwrap_or(u32::MAX),
                        tb.title.to_lowercase(),
                        tb.id.clone(),
                    ))
            });
        }
        albums.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.artist.to_lowercase().cmp(&b.artist.to_lowercase()))
                .then_with(|| a.key.cmp(&b.key))
        });

        let mut artist_map: HashMap<String, ArtistGroup> = HashMap::new();
        for (idx, track) in tracks.iter().enumerate() {
            let lower = track.artist.to_lowercase();
            let entry = artist_map.entry(lower).or_insert_with(|| ArtistGroup {
                name: track.artist.clone(),
                album_count: 0,
                track_count: 0,
                tracks: Vec::new(),
                duration: 0.0,
            });
            entry.tracks.push(idx);
            entry.track_count += 1;
            entry.duration += track.duration;
        }
        let mut artists: Vec<ArtistGroup> = artist_map.into_values().collect();
        for artist in &mut artists {
            let mut album_keys: Vec<String> = artist
                .tracks
                .iter()
                .filter_map(|&i| tracks.get(i))
                .map(track_album_key)
                .collect();
            album_keys.sort();
            album_keys.dedup();
            artist.album_count = album_keys.len();
            artist.tracks.sort_by(|&a, &b| {
                let ta = &tracks[a];
                let tb = &tracks[b];
                (
                    ta.album.to_lowercase(),
                    ta.disc_no.unwrap_or(1),
                    ta.track_no.unwrap_or(u32::MAX),
                    ta.title.to_lowercase(),
                    ta.id.clone(),
                )
                    .cmp(&(
                        tb.album.to_lowercase(),
                        tb.disc_no.unwrap_or(1),
                        tb.track_no.unwrap_or(u32::MAX),
                        tb.title.to_lowercase(),
                        tb.id.clone(),
                    ))
            });
        }
        artists.sort_by_key(|a| a.name.to_lowercase());

        let track_search = tracks
            .iter()
            .map(|t| {
                let album_artist = t.album_artist.as_deref().unwrap_or("");
                let genre = t.genre.as_deref().unwrap_or("");
                format!(
                    "{}\n{}\n{}\n{}\n{}",
                    t.title, t.artist, t.album, album_artist, genre
                )
                .to_lowercase()
            })
            .collect();
        let album_search = Self::album_search_keys(&albums, &tracks);
        let artist_search = artists.iter().map(|a| a.name.to_lowercase()).collect();

        Self {
            tracks,
            albums,
            artists,
            track_search,
            album_search,
            artist_search,
        }
    }

    fn album_search_keys(albums: &[AlbumGroup], tracks: &[Track]) -> Vec<String> {
        // Album rows also carry the genres of their tracks, so typing a genre
        // into the search filters the Albums list too.
        albums
            .iter()
            .map(|a| {
                let mut hay = format!("{}\n{}", a.title, a.artist);
                for &i in &a.tracks {
                    if let Some(genre) = tracks.get(i).and_then(|t| t.genre.as_deref()) {
                        hay.push('\n');
                        hay.push_str(genre);
                    }
                }
                hay
            })
            .map(|hay| hay.to_lowercase())
            .collect()
    }

    /// Re-orders the album rows by the requested key; the track order inside
    /// each album is untouched. The album key breaks ties so the order stays
    /// deterministic.
    pub fn sort_albums(&mut self, key: AlbumSortKey, desc: bool) {
        let lc = |s: &str| s.to_lowercase();
        let none_last = |x: Option<u32>| x.unwrap_or(u32::MAX);
        let primary = |a: &AlbumGroup, b: &AlbumGroup| match key {
            AlbumSortKey::Album => lc(&a.title)
                .cmp(&lc(&b.title))
                .then_with(|| lc(&a.artist).cmp(&lc(&b.artist))),
            AlbumSortKey::Artist => lc(&a.artist)
                .cmp(&lc(&b.artist))
                .then_with(|| lc(&a.title).cmp(&lc(&b.title))),
            AlbumSortKey::Year => none_last(a.year).cmp(&none_last(b.year)),
            AlbumSortKey::Tracks => a.tracks.len().cmp(&b.tracks.len()),
            AlbumSortKey::Duration => a
                .duration
                .partial_cmp(&b.duration)
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        self.albums.sort_by(|a, b| {
            let ordering = primary(a, b).then_with(|| a.key.cmp(&b.key));
            if desc { ordering.reverse() } else { ordering }
        });
        // Search results are row indices, so they must follow the new order.
        self.album_search = Self::album_search_keys(&self.albums, &self.tracks);
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn total_duration(&self) -> f64 {
        self.tracks.iter().map(|t| t.duration).sum()
    }

    pub fn find_album(&self, key: &str) -> Option<usize> {
        self.albums.iter().position(|a| a.key == key)
    }

    pub fn find_artist(&self, name: &str) -> Option<usize> {
        let lower = name.to_lowercase();
        self.artists
            .iter()
            .position(|a| a.name.to_lowercase() == lower)
    }

    pub fn find_track(&self, id: &str) -> Option<usize> {
        self.tracks.iter().position(|t| t.id == id)
    }

    pub fn filter_tracks(&self, query: &str) -> Vec<usize> {
        filter_indices(&self.track_search, query)
    }

    pub fn filter_albums(&self, query: &str) -> Vec<usize> {
        filter_indices(&self.album_search, query)
    }

    pub fn filter_artists(&self, query: &str) -> Vec<usize> {
        filter_indices(&self.artist_search, query)
    }

    pub fn album_tracks(&self, album_idx: usize, query: &str) -> Vec<usize> {
        match self.albums.get(album_idx) {
            Some(album) => self.filter_track_indices(&album.tracks, query),
            None => Vec::new(),
        }
    }

    pub fn artist_tracks(&self, artist_idx: usize, query: &str) -> Vec<usize> {
        match self.artists.get(artist_idx) {
            Some(artist) => self.filter_track_indices(&artist.tracks, query),
            None => Vec::new(),
        }
    }

    fn filter_track_indices(&self, indices: &[usize], query: &str) -> Vec<usize> {
        let tokens = query_tokens(query);
        if tokens.is_empty() {
            return indices.to_vec();
        }
        indices
            .iter()
            .copied()
            .filter(|&i| {
                self.track_search
                    .get(i)
                    .is_some_and(|hay| matches_all(hay, &tokens))
            })
            .collect()
    }
}

pub fn query_tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|token| token.to_lowercase())
        .collect()
}

pub fn matches_all(haystack: &str, tokens: &[String]) -> bool {
    tokens.iter().all(|token| haystack.contains(token.as_str()))
}

fn filter_indices(search: &[String], query: &str) -> Vec<usize> {
    let tokens = query_tokens(query);
    if tokens.is_empty() {
        return (0..search.len()).collect();
    }
    search
        .iter()
        .enumerate()
        .filter(|(_, hay)| matches_all(hay, &tokens))
        .map(|(i, _)| i)
        .collect()
}

pub enum FlacError {
    Unavailable,
    Invalid,
}

pub fn check_flac(path: &Path) -> Result<(), FlacError> {
    let status = std::process::Command::new("flac")
        .args(["--silent", "--test", "--"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| FlacError::Unavailable)?;
    if !status.success() {
        return Err(FlacError::Invalid);
    }
    Ok(())
}

/// Reads metadata for a single local audio file. Missing tags fall back to
/// sensible defaults (file name, "Unknown Artist"/"Unknown Album").
pub fn read_track_from_path(path: &Path) -> Option<Track> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    if !AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let options = ParseOptions::new().read_cover_art(false);
    let parsed = Probe::open(path)
        .ok()?
        .options(options)
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    if ext == "flac" && parsed.file_type() != lofty::file::FileType::Flac {
        return None;
    }
    let properties = parsed.properties();
    let duration = properties.duration().as_secs_f64();
    let sample_rate = properties.sample_rate();
    let bitrate = properties.audio_bitrate();

    let tag = parsed.primary_tag().or_else(|| parsed.first_tag());
    let clean = |value: Option<std::borrow::Cow<'_, str>>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let genre = tag
        .as_ref()
        .and_then(|t| t.get_string(ItemKey::Genre))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (title, artist, album, album_artist, track_no, disc_no, year, release_id, compilation) =
        if let Some(tag) = tag {
            let album_artist = tag
                .get_string(ItemKey::AlbumArtist)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let release_id = tag
                .get_string(ItemKey::MusicBrainzReleaseId)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let compilation = tag
                .get_string(ItemKey::FlagCompilation)
                .map(|v| {
                    let v = v.trim().to_ascii_lowercase();
                    matches!(v.as_str(), "1" | "true" | "yes" | "on")
                })
                .unwrap_or(false);
            (
                clean(tag.title()),
                clean(tag.artist()),
                clean(tag.album()),
                album_artist,
                tag.track(),
                tag.disk(),
                tag.date().map(|d| u32::from(d.year)),
                release_id,
                compilation,
            )
        } else {
            (None, None, None, None, None, None, None, None, false)
        };
    let comment = tag.and_then(|t| {
        t.comment()
            .or_else(|| t.get_string(ItemKey::Description).map(Into::into))
    });
    let comment = comment.as_deref().unwrap_or_default();
    let luna_id = crate::catalog::luna_id(comment);
    let luna_replacement = comment.starts_with("Luna track ID: ") && luna_id.is_none();
    let added_at = fs::metadata(path)
        .ok()
        .and_then(|m| m.created().or_else(|_| m.modified()).ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);

    let title = title.unwrap_or_else(|| {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        clean_stem(&stem)
    });
    let format = match ext.as_str() {
        "mp3" => "MP3",
        "flac" => "FLAC",
        "wav" => "WAV",
        "ogg" | "oga" => "OGG",
        "opus" => "OPUS",
        "m4a" => "M4A",
        "aac" => "AAC",
        "alac" => "ALAC",
        "aiff" | "aif" => "AIFF",
        "ape" => "APE",
        "wv" => "WV",
        _ => return None,
    };

    Some(Track {
        id: Track::local_id(path),
        source: TrackSource::Local {
            path: path.to_path_buf(),
        },
        title,
        artist: artist.unwrap_or_else(|| UNKNOWN_ARTIST.to_string()),
        album: album.unwrap_or_else(|| UNKNOWN_ALBUM.to_string()),
        genre,
        album_artist,
        track_no,
        disc_no,
        year,
        release_id,
        luna_id,
        luna_replacement,
        compilation,
        added_at,
        duration,
        sample_rate,
        bitrate,
        format: format.to_string(),
    })
}

/// Strips leading track numbers like `01 - `, `03. `, `12_` from file names.
pub fn clean_stem(stem: &str) -> String {
    let trimmed = stem.trim();
    let digits_end = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .map(char::len_utf8)
        .sum::<usize>();
    if digits_end > 0 && digits_end < trimmed.len() {
        let rest = &trimmed[digits_end..];
        let after_sep = rest.trim_start_matches([' ', '-', '.', '_', ')']);
        if after_sep.len() < rest.len() && !after_sep.is_empty() {
            return after_sep.trim().to_string();
        }
    }
    if trimmed.is_empty() {
        "Unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheEntry {
    pub device: u64,
    pub inode: u64,
    pub path: PathBuf,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub size: u64,
    pub track: Track,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LibraryCache {
    pub version: u32,
    pub entries: Vec<CacheEntry>,
}

impl LibraryCache {
    pub fn tracks(&self) -> Vec<Track> {
        self.entries
            .iter()
            .filter(|entry| entry.track.local_path().is_some_and(Path::is_file))
            .map(|entry| entry.track.clone())
            .collect()
    }
}

/// Loads a cached library if present and compatible with this version.
pub fn load_cache(path: &Path) -> Option<LibraryCache> {
    let text = fs::read_to_string(path).ok()?;
    let cache: LibraryCache = serde_json::from_str(&text).ok()?;
    (cache.version == CACHE_VERSION).then_some(cache)
}

/// Saves scan results as a cache. Returns an error message on failure.
pub fn save_cache(path: &Path, entries: &[CacheEntry]) -> Result<(), String> {
    let cache = LibraryCache {
        version: CACHE_VERSION,
        entries: entries.to_vec(),
    };
    let json = serde_json::to_vec(&cache).map_err(|e| e.to_string())?;
    write_atomic(path, &json).map_err(|e| e.to_string())
}

/// Loads cached tracks for immediate display. Files that disappeared are
/// skipped; the background scan reconciles the rest.
pub fn load_cached_tracks(path: &Path) -> Vec<Track> {
    load_cache(path)
        .map(|cache| cache.tracks())
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
pub enum ScanEvent {
    Started {
        total: usize,
    },
    Progress {
        scanned: usize,
        total: usize,
    },
    Finished {
        renamed: Vec<(String, String)>,
        tracks: Vec<Track>,
        scanned_files: usize,
        errors: usize,
        took: Duration,
        warnings: Vec<String>,
    },
}

/// Recursively collects supported audio files under the given roots.
/// Hidden directories and directory symlinks are skipped to avoid surprises.
pub fn collect_audio_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in roots {
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    let hidden = entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with('.'));
                    if !hidden {
                        stack.push(path);
                    }
                } else if is_audio_file(&path)
                    && !entry.file_name().as_encoded_bytes().starts_with(b".volna-")
                {
                    let is_file = if file_type.is_file() {
                        true
                    } else if file_type.is_symlink() {
                        fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false)
                    } else {
                        false
                    };
                    if is_file {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    files
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.as_str()))
}

/// Starts a background library scan. Progress and the final result are
/// delivered through `on_event`; the returned join handle can be ignored.
///
/// Scanning is incremental: unchanged files (same mtime and size) are taken
/// from the cached library. `force` ignores the cache and re-reads all tags.
pub fn spawn_scan(
    roots: Vec<PathBuf>,
    force: bool,
    cache_path: Option<PathBuf>,
    on_event: impl Fn(ScanEvent) + Send + Sync + 'static,
) -> JoinHandle<()> {
    let callback: Arc<dyn Fn(ScanEvent) + Send + Sync> = Arc::new(on_event);
    thread::Builder::new()
        .name("volna-scan".into())
        .spawn(move || scan_worker(roots, force, cache_path, callback))
        .unwrap_or_else(|_| thread::spawn(|| {}))
}

fn scan_worker(
    roots: Vec<PathBuf>,
    force: bool,
    cache_path: Option<PathBuf>,
    on_event: Arc<dyn Fn(ScanEvent) + Send + Sync>,
) {
    let started = Instant::now();
    let files = collect_audio_files(&roots);
    let total = files.len();
    on_event(ScanEvent::Started { total });

    let cached: HashMap<PathBuf, CacheEntry> = cache_path
        .as_deref()
        .and_then(load_cache)
        .map(|cache| {
            cache
                .entries
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect()
        })
        .unwrap_or_default();

    if total == 0 {
        let mut warnings = Vec::new();
        if let Some(cache_path) = &cache_path
            && let Err(err) = save_cache(cache_path, &[])
        {
            warnings.push(format!("Could not save library cache: {err}"));
        }
        on_event(ScanEvent::Finished {
            renamed: Vec::new(),
            tracks: Vec::new(),
            scanned_files: 0,
            errors: 0,
            took: started.elapsed(),
            warnings,
        });
        return;
    }

    let files = Arc::new(files);
    let cached = Arc::new(cached);
    let next = Arc::new(AtomicUsize::new(0));
    let worker_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 8);
    let (tx, rx) = mpsc::channel::<(usize, Option<CacheEntry>)>();

    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let files = Arc::clone(&files);
        let cached = Arc::clone(&cached);
        let next = Arc::clone(&next);
        let tx = tx.clone();
        workers.push(thread::spawn(move || {
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = files.get(idx) else {
                    break;
                };
                let entry = process_file(path, &cached, force);
                if tx.send((idx, entry)).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut entries: Vec<Option<CacheEntry>> = (0..total).map(|_| None).collect();
    let mut scanned = 0usize;
    let mut errors = 0usize;
    let mut last_emit = Instant::now();
    while let Ok((idx, entry)) = rx.recv() {
        scanned += 1;
        if let Some(entry) = entry {
            if let Some(slot) = entries.get_mut(idx) {
                *slot = Some(entry);
            }
        } else {
            errors += 1;
        }
        if scanned == total
            || scanned.is_multiple_of(32)
            || last_emit.elapsed() >= Duration::from_millis(80)
        {
            on_event(ScanEvent::Progress { scanned, total });
            last_emit = Instant::now();
        }
    }
    for worker in workers {
        let _ = worker.join();
    }

    let entries: Vec<CacheEntry> = entries.into_iter().flatten().collect();
    let tracks: Vec<Track> = entries.iter().map(|entry| entry.track.clone()).collect();
    let mut warnings = Vec::new();
    if let Some(cache_path) = &cache_path
        && let Err(err) = save_cache(cache_path, &entries)
    {
        warnings.push(format!("Could not save library cache: {err}"));
    }
    on_event(ScanEvent::Finished {
        renamed: renamed_files(&cached, &entries),
        tracks,
        scanned_files: total,
        errors,
        took: started.elapsed(),
        warnings,
    });
}

// Only migrate stars when the old path disappeared and precisely one
// file has the same filesystem identity, size and nanosecond mtime.
fn renamed_files(
    cached: &HashMap<PathBuf, CacheEntry>,
    entries: &[CacheEntry],
) -> Vec<(String, String)> {
    let identity = |e: &CacheEntry| (e.device, e.inode, e.size, e.mtime_secs, e.mtime_nanos);
    let mut by_id = HashMap::new();
    for entry in entries {
        by_id
            .entry(identity(entry))
            .and_modify(|slot| *slot = None)
            .or_insert(Some(entry));
    }
    cached
        .values()
        .filter_map(|old| {
            let new = by_id.get(&identity(old))?.as_ref()?;
            if old.path == new.path || !matches!(old.path.try_exists(), Ok(false)) {
                return None;
            }
            Some((old.track.id.clone(), new.track.id.clone()))
        })
        .collect()
}

/// File identity for cache freshness. Unix compares (device, inode), which
/// survives renames and hard links; other platforms have no stable std
/// equivalent (Windows file indices are an unstable API), so identity is
/// (0, 0) there and the mtime+size checks decide freshness.
pub(crate) fn file_identity(metadata: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, 0)
    }
}

fn process_file(
    path: &Path,
    cached: &HashMap<PathBuf, CacheEntry>,
    force: bool,
) -> Option<CacheEntry> {
    let metadata = fs::metadata(path).ok()?;
    let mtime = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let mtime_secs = mtime.as_secs() as i64;
    let mtime_nanos = mtime.subsec_nanos();
    let size = metadata.len();
    let (device, inode) = file_identity(&metadata);

    if !force
        && let Some(entry) = cached.get(path)
        && entry.device == device
        && entry.inode == inode
        && entry.mtime_secs == mtime_secs
        && entry.mtime_nanos == mtime_nanos
        && entry.size == size
    {
        return Some(entry.clone());
    }

    let track = read_track_from_path(path)?;
    Some(CacheEntry {
        device,
        inode,
        path: path.to_path_buf(),
        mtime_secs,
        mtime_nanos,
        size,
        track,
    })
}

/// Scans synchronously. Useful for tests and one-off tooling.
pub fn scan_blocking(roots: Vec<PathBuf>, force: bool, cache_path: Option<PathBuf>) -> ScanEvent {
    let result = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&result);
    let handle = spawn_scan(roots, force, cache_path, move |event| {
        if let ScanEvent::Finished { .. } = event
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(event);
        }
    });
    let _ = handle.join();
    result
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
        .unwrap_or(ScanEvent::Finished {
            renamed: Vec::new(),
            tracks: Vec::new(),
            scanned_files: 0,
            errors: 0,
            took: Duration::ZERO,
            warnings: vec!["scan did not finish".into()],
        })
}

/// Checks that a file modification time can be represented (helper for tests).
pub fn file_mtime(path: &Path) -> Option<(i64, u32, u64)> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some((since.as_secs() as i64, since.subsec_nanos(), metadata.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::album_key;

    fn track(id: &str, artist: &str, album: &str, title: &str, track_no: u32) -> Track {
        Track {
            id: format!("local:/m/{id}.flac"),
            source: TrackSource::Local {
                path: PathBuf::from(format!("/m/{id}.flac")),
            },
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            genre: None,
            album_artist: None,
            track_no: Some(track_no),
            disc_no: None,
            year: Some(2020),
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            added_at: None,
            duration: 100.0,
            sample_rate: Some(44_100),
            bitrate: Some(900),
            format: "FLAC".into(),
        }
    }

    fn sample_library() -> Library {
        Library::new(vec![
            track("2", "Radiohead", "OK Computer", "Paranoid Android", 2),
            track("1", "Radiohead", "OK Computer", "Airbag", 1),
            track("3", "Radiohead", "In Rainbows", "15 Step", 1),
            track("4", "Кино", "Группа крови", "Группа крови", 1),
            track("5", "Daft Punk", "Discovery", "One More Time", 1),
            track("6", "Daft Punk", "Discovery", "Aerodynamic", 2),
        ])
    }

    #[test]
    fn sorts_tracks_and_builds_groups() {
        let lib = sample_library();
        assert_eq!(lib.tracks.len(), 6);
        // Sorted by artist, album, track number.
        assert_eq!(lib.tracks[0].artist, "Daft Punk");
        assert_eq!(lib.tracks[0].title, "One More Time");
        assert_eq!(lib.tracks[1].title, "Aerodynamic");
        assert_eq!(lib.tracks[2].artist, "Radiohead");
        assert_eq!(lib.tracks[2].album, "In Rainbows");
        assert_eq!(lib.tracks[3].title, "Airbag");
        assert_eq!(lib.tracks[4].title, "Paranoid Android");
        assert_eq!(lib.artists.len(), 3);
        assert_eq!(lib.albums.len(), 4);

        let daft = lib.find_artist("daft punk").unwrap();
        assert_eq!(lib.artists[daft].track_count, 2);
        assert_eq!(lib.artists[daft].album_count, 1);
        assert_eq!(lib.artists[daft].tracks.len(), 2);

        let ok = lib
            .find_album(&album_key("Radiohead", "OK Computer"))
            .unwrap();
        assert_eq!(lib.albums[ok].tracks.len(), 2);
        assert_eq!(lib.albums[ok].tracks[0], 3);
        assert_eq!(lib.albums[ok].tracks[1], 4);
        assert!((lib.albums[ok].duration - 200.0).abs() < f64::EPSILON);
    }

    #[test]
    fn sorts_by_every_key_and_reverses() {
        let mut tracks = sample_library().tracks;
        for t in &mut tracks {
            t.year = Some(2000 + t.track_no.unwrap_or(0));
            t.added_at = Some(i64::from(t.track_no.unwrap_or(0)));
            t.duration = 50.0 + f64::from(t.track_no.unwrap_or(0));
        }
        let by_title = Library::with_sort(tracks.clone(), SortKey::Title, false);
        let titles: Vec<&str> = by_title.tracks.iter().map(|t| t.title.as_str()).collect();
        let mut expected = titles.clone();
        expected.sort_by_key(|t| t.to_lowercase());
        assert_eq!(titles, expected);

        let by_duration = Library::with_sort(tracks.clone(), SortKey::Duration, false);
        assert!(
            by_duration
                .tracks
                .windows(2)
                .all(|w| w[0].duration <= w[1].duration)
        );
        let by_duration_desc = Library::with_sort(tracks.clone(), SortKey::Duration, true);
        assert!(
            by_duration_desc
                .tracks
                .windows(2)
                .all(|w| w[0].duration >= w[1].duration)
        );

        let by_added = Library::with_sort(tracks.clone(), SortKey::DateAdded, true);
        assert!(by_added.tracks[0].added_at >= by_added.tracks[1].added_at);

        let by_year = Library::with_sort(tracks.clone(), SortKey::Year, false);
        assert!(by_year.tracks.windows(2).all(|w| w[0].year <= w[1].year));

        let by_track = Library::with_sort(tracks.clone(), SortKey::TrackNo, false);
        assert!(
            by_track
                .tracks
                .windows(2)
                .all(|w| { (w[0].disc_no, w[0].track_no) <= (w[1].disc_no, w[1].track_no) })
        );

        // Artist detail keeps albums together and orders discs/tracks inside
        // each album rather than mixing disc one of every album first.
        let mut a1 = track("a1", "Same", "Alpha", "A1", 1);
        a1.disc_no = Some(1);
        let mut a2 = track("a2", "Same", "Alpha", "A2", 1);
        a2.disc_no = Some(2);
        let mut b1 = track("b1", "Same", "Beta", "B1", 1);
        b1.disc_no = Some(1);
        let lib = Library::new(vec![b1, a2, a1]);
        let artist = &lib.artists[lib.find_artist("same").unwrap()];
        let albums: Vec<&str> = artist
            .tracks
            .iter()
            .map(|&i| lib.tracks[i].album.as_str())
            .collect();
        assert_eq!(albums, vec!["Alpha", "Alpha", "Beta"]);
    }

    #[test]
    fn sorts_album_rows_by_every_key() {
        let mut one = track("1", "Zed", "Zebra", "Z1", 1);
        one.year = Some(1999);
        one.duration = 60.0;
        let mut two = track("2", "Ann", "Alpha", "A1", 1);
        two.year = Some(2005);
        two.duration = 120.0;
        let mut three = track("3", "Ann", "Alpha", "A2", 2);
        three.year = Some(2005);
        three.duration = 30.0;
        let mut lib = Library::new(vec![one, two, three]);
        let titles =
            |lib: &Library| -> Vec<String> { lib.albums.iter().map(|a| a.title.clone()).collect() };
        // Grouping already orders album rows by title.
        assert_eq!(titles(&lib), vec!["Alpha", "Zebra"]);

        lib.sort_albums(AlbumSortKey::Album, false);
        assert_eq!(titles(&lib), vec!["Alpha", "Zebra"]);
        lib.sort_albums(AlbumSortKey::Album, true);
        assert_eq!(titles(&lib), vec!["Zebra", "Alpha"]);

        lib.sort_albums(AlbumSortKey::Artist, false);
        assert_eq!(lib.albums[0].artist, "Ann");
        lib.sort_albums(AlbumSortKey::Artist, true);
        assert_eq!(lib.albums[0].artist, "Zed");

        lib.sort_albums(AlbumSortKey::Year, false);
        assert_eq!(lib.albums[0].year, Some(1999));
        lib.sort_albums(AlbumSortKey::Year, true);
        assert_eq!(lib.albums[0].year, Some(2005));

        lib.sort_albums(AlbumSortKey::Tracks, false);
        assert_eq!(lib.albums[0].tracks.len(), 1);
        lib.sort_albums(AlbumSortKey::Tracks, true);
        assert_eq!(lib.albums[0].tracks.len(), 2);

        lib.sort_albums(AlbumSortKey::Duration, false);
        assert_eq!(lib.albums[0].duration, 60.0);
        lib.sort_albums(AlbumSortKey::Duration, true);
        assert_eq!(lib.albums[0].duration, 150.0);

        // Sorting rows never reorders the tracks inside an album.
        let alpha = lib.find_album(&album_key("Ann", "Alpha")).unwrap();
        assert_eq!(lib.albums[alpha].tracks.len(), 2);
    }

    #[test]
    fn album_search_follows_every_sort_order() {
        let mut zebra = track("1", "Zed", "Zebra", "Z1", 1);
        zebra.year = Some(1999);
        zebra.genre = Some("Jazz".into());
        zebra.duration = 60.0;
        let mut alpha = track("2", "Ann", "Alpha", "A1", 1);
        alpha.year = Some(2005);
        alpha.genre = Some("Rock".into());
        alpha.duration = 120.0;
        let mut alpha_second = track("3", "Ann", "Alpha", "A2", 2);
        alpha_second.year = Some(2005);
        let mut lib = Library::new(vec![zebra, alpha, alpha_second]);

        for sort in [
            AlbumSortKey::Album,
            AlbumSortKey::Artist,
            AlbumSortKey::Year,
            AlbumSortKey::Tracks,
            AlbumSortKey::Duration,
        ] {
            for desc in [false, true] {
                lib.sort_albums(sort, desc);
                for (query, expected) in [
                    ("zebra", "Zebra"),
                    ("alpha", "Alpha"),
                    ("zed", "Zebra"),
                    ("rock", "Alpha"),
                    ("jazz", "Zebra"),
                ] {
                    let rows = lib.filter_albums(query);
                    assert_eq!(rows.len(), 1);
                    assert_eq!(
                        lib.albums[rows[0]].title, expected,
                        "{sort:?}, desc={desc}, query={query}"
                    );
                }
            }
        }
    }

    #[test]
    fn genre_feeds_track_and_album_search() {
        let mut rock = track("1", "Artist", "Album", "Song", 1);
        rock.genre = Some("Rock".into());
        let mut pop = track("2", "Artist", "Album", "Other", 2);
        pop.genre = Some("Pop".into());
        let rock_id = rock.id.clone();
        let lib = Library::new(vec![rock, pop]);
        assert_eq!(
            lib.filter_tracks("rock"),
            vec![lib.find_track(&rock_id).unwrap()]
        );
        // Both tracks share one album, so the genre filters the album row too.
        let album = lib.find_album(&album_key("Artist", "Album")).unwrap();
        assert_eq!(lib.filter_albums("pop"), vec![album]);
        assert_eq!(lib.filter_albums("rock"), vec![album]);
        assert!(lib.filter_albums("jazz").is_empty());
    }

    #[test]
    fn groups_compilations_multidisc_and_release_ids() {
        let mut t1 = track("1", "Artist A", "Comp", "One", 1);
        t1.compilation = true;
        let mut t2 = track("2", "Artist B", "Comp", "Two", 2);
        t2.compilation = true;
        let mut d1 = track("3", "Artist A", "Double", "Disc one", 1);
        d1.album_artist = Some("Album Artist".into());
        d1.disc_no = Some(1);
        let mut d2 = track("4", "Artist A", "Double", "Disc two", 1);
        d2.album_artist = Some("Album Artist".into());
        d2.disc_no = Some(2);
        let mut r1 = track("5", "Artist A", "Release A", "R1", 1);
        r1.release_id = Some("rel-1".into());
        let mut r2 = track("6", "Artist A", "Release B", "R2", 1);
        r2.release_id = Some("rel-1".into());
        let comp_key = track_album_key(&t1);
        let t1_id = t1.id.clone();
        let t2_id = t2.id.clone();
        let double_key = track_album_key(&d1);
        let lib = Library::new(vec![r2, d2, t2, r1, t1, d1]);
        assert_eq!(lib.albums.len(), 3);

        let comp = &lib.albums[lib.find_album(&comp_key).unwrap()];
        assert_eq!(comp.artist, VARIOUS_ARTISTS);
        assert!(comp.compilation);
        assert_eq!(comp.tracks.len(), 2);
        assert_eq!(comp.tracks[0], lib.find_track(&t1_id).unwrap());
        assert_eq!(comp.tracks[1], lib.find_track(&t2_id).unwrap());

        let double = &lib.albums[lib.find_album(&double_key).unwrap()];
        assert_eq!(double.album_artist.as_deref(), Some("Album Artist"));
        assert_eq!(double.disc_count(&lib.tracks), 2);
        assert_eq!(double.tracks.len(), 2);
        assert_eq!(lib.tracks[double.tracks[0]].title, "Disc one");
        assert_eq!(lib.tracks[double.tracks[1]].title, "Disc two");

        let release = &lib.albums[lib.find_album("release\x1frel-1").unwrap()];
        assert_eq!(release.tracks.len(), 2);
        assert_eq!(release.release_id.as_deref(), Some("rel-1"));
    }

    #[test]
    fn search_matches_artist_album_title_and_tokens() {
        let lib = sample_library();
        assert_eq!(lib.filter_tracks("").len(), 6);
        assert_eq!(lib.filter_tracks("  ").len(), 6);
        assert_eq!(lib.filter_tracks("radiohead").len(), 3);
        assert_eq!(lib.filter_tracks("DAFT time").len(), 1);
        assert_eq!(lib.filter_tracks("ok paranoid").len(), 1);
        assert_eq!(lib.filter_tracks("группа").len(), 1);
        assert_eq!(lib.filter_tracks("КИНО кров").len(), 1);
        assert!(lib.filter_tracks("no such track").is_empty());

        assert_eq!(lib.filter_albums("radio").len(), 2);
        assert_eq!(lib.filter_artists("кино").len(), 1);
        assert_eq!(lib.filter_albums("discovery").len(), 1);

        let daft = lib.find_artist("Daft Punk").unwrap();
        assert_eq!(lib.artist_tracks(daft, "one").len(), 1);
        assert_eq!(lib.artist_tracks(daft, "").len(), 2);
        assert!(lib.album_tracks(999, "").is_empty());
    }

    #[test]
    fn library_survives_empty_input() {
        let lib = Library::new(Vec::new());
        assert!(lib.is_empty());
        assert!(lib.filter_tracks("x").is_empty());
        assert!(lib.filter_albums("x").is_empty());
        assert!(lib.filter_artists("x").is_empty());
    }

    #[test]
    fn clean_stem_strips_track_numbers() {
        assert_eq!(clean_stem("01 - My Song"), "My Song");
        assert_eq!(clean_stem("03. Interlude"), "Interlude");
        assert_eq!(clean_stem("12_Untitled"), "Untitled");
        assert_eq!(clean_stem("1999"), "1999");
        assert_eq!(clean_stem("Song (Live)"), "Song (Live)");
        assert_eq!(clean_stem("   "), "Unknown");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "volna-lib-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_wav(path: &Path, seconds: u32, sample_rate: u32) {
        write_wav_with_info(path, seconds, sample_rate, &[]);
    }

    fn write_wav_with_info(path: &Path, seconds: u32, sample_rate: u32, info: &[(&str, &str)]) {
        let data_len = sample_rate * seconds * 2;
        let mut info_payload: Vec<u8> = Vec::new();
        if !info.is_empty() {
            info_payload.extend_from_slice(b"INFO");
            for (id, value) in info {
                let mut bytes = value.as_bytes().to_vec();
                bytes.push(0);
                info_payload.extend_from_slice(id.as_bytes());
                info_payload.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                info_payload.extend_from_slice(&bytes);
                if bytes.len() % 2 == 1 {
                    info_payload.push(0);
                }
            }
        }
        let list_chunk_len = if info.is_empty() {
            0
        } else {
            8 + info_payload.len()
        };
        let riff_size = 4 + (8 + 16) + (8 + data_len as usize) + list_chunk_len;
        let mut out = Vec::with_capacity(riff_size + 8);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize(out.len() + data_len as usize, 0);
        if !info.is_empty() {
            out.extend_from_slice(b"LIST");
            out.extend_from_slice(&(info_payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&info_payload);
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn reads_wav_metadata_and_fallbacks() {
        let dir = temp_dir("meta");
        let plain = dir.join("01 - Untagged Track.wav");
        write_wav(&plain, 1, 8000);
        let track = read_track_from_path(&plain).unwrap();
        assert_eq!(track.title, "Untagged Track");
        assert_eq!(track.artist, UNKNOWN_ARTIST);
        assert_eq!(track.album, UNKNOWN_ALBUM);
        assert_eq!(track.format, "WAV");
        assert_eq!(track.sample_rate, Some(8000));
        assert!(
            (track.duration - 1.0).abs() < 0.05,
            "duration {}",
            track.duration
        );

        let tagged = dir.join("tagged.wav");
        write_wav_with_info(
            &tagged,
            1,
            8000,
            &[
                ("INAM", "Wave Song"),
                ("IART", "Wave Artist"),
                ("IPRD", "Wave Album"),
            ],
        );
        let track = read_track_from_path(&tagged).unwrap();
        assert_eq!(track.title, "Wave Song");
        assert_eq!(track.artist, "Wave Artist");
        assert_eq!(track.album, "Wave Album");
        assert!(!is_audio_file(Path::new("notes.txt")));
        assert!(read_track_from_path(&dir.join("missing.wav")).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_finds_files_ignores_hidden_and_other_types() {
        let dir = temp_dir("scan");
        fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        fs::create_dir_all(dir.join(".hidden")).unwrap();
        write_wav(&dir.join("Artist/Album/01 - First.wav"), 1, 8000);
        write_wav(&dir.join("Artist/Album/second.wav"), 1, 8000);
        write_wav(&dir.join(".hidden/secret.wav"), 1, 8000);
        fs::write(dir.join("readme.txt"), "not audio").unwrap();

        let ScanEvent::Finished {
            tracks,
            scanned_files,
            errors,
            warnings,
            ..
        } = scan_blocking(vec![dir.clone()], true, None)
        else {
            panic!("expected finished event");
        };
        assert_eq!(scanned_files, 2);
        assert_eq!(errors, 0);
        assert!(warnings.is_empty());
        assert_eq!(tracks.len(), 2);
        let lib = Library::new(tracks);
        assert_eq!(lib.tracks[0].title, "First");
        assert_eq!(lib.tracks[1].title, "second");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_reuses_cache_unless_forced() {
        let dir = temp_dir("cache");
        let music = dir.join("music");
        fs::create_dir_all(&music).unwrap();
        write_wav(&music.join("song.wav"), 1, 8000);
        let cache_path = dir.join("cache/library.json");

        let ScanEvent::Finished { tracks, .. } =
            scan_blocking(vec![music.clone()], false, Some(cache_path.clone()))
        else {
            panic!("expected finished event");
        };
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "song");

        // Tamper with the cached title to prove the cache entry is reused.
        let mut cache = load_cache(&cache_path).unwrap();
        cache.entries[0].track.title = "From Cache".into();
        save_cache(&cache_path, &cache.entries).unwrap();
        let ScanEvent::Finished { tracks, .. } =
            scan_blocking(vec![music.clone()], false, Some(cache_path.clone()))
        else {
            panic!("expected finished event");
        };
        assert_eq!(tracks[0].title, "From Cache");
        // Cached tracks helper works as well.
        assert_eq!(load_cached_tracks(&cache_path)[0].title, "From Cache");

        let ScanEvent::Finished { tracks, .. } =
            scan_blocking(vec![music.clone()], true, Some(cache_path.clone()))
        else {
            panic!("expected finished event");
        };
        assert_eq!(tracks[0].title, "song");
        assert!(load_cache(&dir.join("cache/missing.json")).is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn forced_rescan_identifies_a_renamed_favorite() {
        let dir = temp_dir("rename");
        let cache = dir.join("index.json");
        let before = dir.join("old.wav");
        let after = dir.join("new.wav");
        write_wav(&before, 1, 8000);
        let mut favorites = crate::favorites::Favorites::default();
        let stars = dir.join("stars.json");
        favorites.toggle(&stars, &Track::local_id(&before)).unwrap();
        scan_blocking(vec![dir.clone()], false, Some(cache.clone()));
        fs::rename(&before, &after).unwrap();
        let ScanEvent::Finished { renamed, .. } =
            scan_blocking(vec![dir.clone()], true, Some(cache))
        else {
            panic!()
        };
        favorites.follow_renames(&stars, &renamed).unwrap();
        assert!(
            crate::favorites::Favorites::load(&stars)
                .unwrap()
                .contains(&Track::local_id(&after))
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_handles_missing_roots() {
        let result = scan_blocking(vec![PathBuf::from("/no/such/music/dir")], true, None);
        let ScanEvent::Finished {
            tracks,
            scanned_files,
            ..
        } = result
        else {
            panic!("expected finished event");
        };
        assert!(tracks.is_empty());
        assert_eq!(scanned_files, 0);
    }
}
