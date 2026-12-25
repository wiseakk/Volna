//! Cover art extraction, palette extraction and the Kitty Graphics Protocol
//! encoder.
//!
//! Artwork is decoded in background threads. The source aspect ratio is
//! preserved by center-cropping to the target cell block, and the target pixel
//! size is derived from the terminal's real cell metrics (see
//! [`crate::terminal::CellSize`]) instead of assuming a fixed 10x20 cell.

use crate::config::CoverMode;
use crate::model::{Track, TrackSource, UNKNOWN_ALBUM, VARIOUS_ARTISTS, match_text};
use crate::online::{self, http_get_bytes, http_get_text, url_encode};
use crate::terminal::CellSize;
use image::imageops::FilterType;
use lofty::config::ParseOptions;
use lofty::file::TaggedFileExt;
use lofty::picture::PictureType;
use lofty::probe::Probe;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Maximum base64 payload per Kitty escape sequence.
pub const KITTY_CHUNK_SIZE: usize = 4096;
const MAX_LOCAL_COVER_BYTES: u64 = 24 * 1024 * 1024;

/// Decoded, resized cover art ready to be sent to the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverImage {
    pub cols: u16,
    pub rows: u16,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Raw RGB24 pixels, `pixel_width * pixel_height * 3` bytes.
    pub rgb: Vec<u8>,
}

impl CoverImage {
    pub fn width(&self) -> u32 {
        self.pixel_width
    }

    pub fn height(&self) -> u32 {
        self.pixel_height
    }
}

/// Dominant colours sampled from the artwork, brightest/most saturated first.
pub type Palette = Vec<[u8; 3]>;

#[derive(Debug)]
pub enum CoverEvent {
    Loaded {
        track_id: String,
        image: CoverImage,
        bytes: Arc<Vec<u8>>,
        palette: Palette,
    },
    NoCover {
        track_id: String,
    },
    Failed {
        track_id: String,
        message: String,
    },
}

// Keep the first successful decode so lookup can fall back past corrupted
// candidates without decoding a valid local image twice in the cover worker.
type DecodedCover = (Vec<u8>, image::DynamicImage);

fn decode_cover_candidate(bytes: &[u8]) -> Option<image::DynamicImage> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_LOCAL_COVER_BYTES {
        return None;
    }
    image::load_from_memory(bytes).ok()
}

/// Extracts embedded cover art bytes from a track source. Remote sources are
/// a no-op for now; a streaming provider would fetch artwork here.
pub fn extract_embedded_cover(source: &TrackSource) -> Option<Vec<u8>> {
    load_embedded_cover(source).map(|(bytes, _)| bytes)
}

fn load_embedded_cover(source: &TrackSource) -> Option<DecodedCover> {
    let TrackSource::Local { path } = source else {
        return None;
    };
    let options = ParseOptions::new().read_properties(false);
    let parsed = Probe::open(path).ok()?.options(options).read().ok()?;
    let primary_type = parsed.primary_tag_type();
    let pictures = parsed
        .primary_tag()
        .into_iter()
        .chain(
            parsed
                .tags()
                .iter()
                .filter(|tag| tag.tag_type() != primary_type),
        )
        .flat_map(|tag| tag.pictures());
    // Search all available tags, taking a decodable front cover first.
    // A damaged front cover must not hide another embedded image or sidecar.
    for priority in 0..=2 {
        let kind_priority = |kind| match kind {
            PictureType::CoverFront => 0,
            PictureType::Other | PictureType::Illustration => 1,
            _ => 2,
        };
        for picture in pictures
            .clone()
            .filter(|p| kind_priority(p.pic_type()) == priority)
        {
            let bytes = picture.data();
            if let Some(image) = decode_cover_candidate(bytes) {
                return Some((bytes.to_vec(), image));
            }
        }
    }
    None
}

/// Looks for exact track-name or conventional artwork next to a track.
pub fn extract_sidecar_cover(path: &Path) -> Option<Vec<u8>> {
    load_sidecar_cover(path, None).map(|(bytes, _)| bytes)
}

fn load_sidecar_cover(path: &Path, album: Option<&str>) -> Option<DecodedCover> {
    const STEMS: &[&str] = &["cover", "front", "folder", "album", "artwork", "albumart"];
    const EXTS: &[&str] = &["jpg", "jpeg", "png"];
    let key = |name: &str| name.trim().to_lowercase();
    let track_name = path.file_stem().and_then(|s| s.to_str()).map(key);
    let album_name = album
        .map(key)
        .filter(|s| !s.is_empty() && *s != key(UNKNOWN_ALBUM));
    let entries = fs::read_dir(path.parent()?).ok()?;
    let mut candidates: Vec<(usize, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path();
        let Some(ext) = candidate.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
            continue;
        }
        let Some(stem) = candidate.file_stem().and_then(|s| s.to_str()).map(key) else {
            continue;
        };
        let rank = if track_name.as_ref() == Some(&stem) {
            0
        } else if album_name.as_ref() == Some(&stem) {
            1
        } else if let Some(generic) = STEMS.iter().position(|name| *name == stem) {
            generic + 2
        } else {
            // Do not guess by partial names or use arbitrary images in a
            // flat download directory shared by several albums.
            continue;
        };
        candidates.push((rank, candidate));
    }
    candidates.sort();
    candidates
        .iter()
        .find_map(|(_, path)| read_cover_file(path))
}

/// Full local cover lookup: embedded tags first, then sidecar files.
pub fn extract_local_cover(source: &TrackSource) -> Option<Vec<u8>> {
    load_local_cover(source, None).map(|(bytes, _)| bytes)
}

fn load_local_cover(source: &TrackSource, album: Option<&str>) -> Option<DecodedCover> {
    let TrackSource::Local { path } = source else {
        return None;
    };
    load_embedded_cover(source).or_else(|| load_sidecar_cover(path, album))
}

/// Decodes image bytes, center-crops to the target aspect ratio and resizes
/// for a `cols`x`rows` block using the real cell pixel dimensions.
/// Returns `None` for unsupported or corrupt image data.
pub fn decode_cover(bytes: &[u8], cols: u16, rows: u16, cell: CellSize) -> Option<CoverImage> {
    let size = cover_pixel_size(cols, rows, cell)?;
    let image = decode_cover_candidate(bytes)?;
    resize_cover(image, cols, rows, size)
}

fn cover_pixel_size(cols: u16, rows: u16, cell: CellSize) -> Option<(u32, u32)> {
    if cols == 0 || rows == 0 || cols > 100 || rows > 100 {
        return None;
    }
    let target_w = cell.px_width(cols);
    let target_h = cell.px_height(rows);
    if target_w == 0 || target_h == 0 || target_w > 4096 || target_h > 4096 {
        return None;
    }
    Some((target_w, target_h))
}

fn resize_cover(
    image: image::DynamicImage,
    cols: u16,
    rows: u16,
    (target_w, target_h): (u32, u32),
) -> Option<CoverImage> {
    let (w, h) = (image.width(), image.height());
    if w == 0 || h == 0 {
        return None;
    }
    let source_aspect = f64::from(w) / f64::from(h);
    let target_aspect = f64::from(target_w) / f64::from(target_h);
    let (crop_w, crop_h) = if source_aspect > target_aspect {
        (
            ((f64::from(h) * target_aspect).round() as u32)
                .max(1)
                .min(w),
            h,
        )
    } else {
        (
            w,
            ((f64::from(w) / target_aspect).round() as u32)
                .max(1)
                .min(h),
        )
    };
    let cropped = image.crop_imm((w - crop_w) / 2, (h - crop_h) / 2, crop_w, crop_h);
    let resized = cropped.resize_exact(target_w, target_h, FilterType::Triangle);
    let rgb = resized.to_rgb8();
    Some(CoverImage {
        cols,
        rows,
        pixel_width: target_w,
        pixel_height: target_h,
        rgb: rgb.into_raw(),
    })
}

/// Extracts a small set of dominant colours. Pixels are quantised to a 4-bit
/// cube, then buckets are ranked by count with a bias toward colours that are
/// bright enough to be useful as accents and backgrounds.
pub fn palette_from_rgb(rgb: &[u8], width: u32, height: u32) -> Palette {
    if width == 0 || height == 0 || rgb.len() < 3 {
        return Vec::new();
    }
    let pixel_count = (width as usize * height as usize).max(1);
    let stride = (pixel_count / 4096).max(1);
    let mut buckets: HashMap<u32, (u64, u64, u64, u64)> = HashMap::new();
    for index in (0..pixel_count).step_by(stride) {
        let offset = index * 3;
        let Some(pixel) = rgb.get(offset..offset + 3) else {
            continue;
        };
        let (r, g, b) = (pixel[0], pixel[1], pixel[2]);
        let key = (u32::from(r >> 4) << 8) | (u32::from(g >> 4) << 4) | u32::from(b >> 4);
        let entry = buckets.entry(key).or_insert((0, 0, 0, 0));
        entry.0 += 1;
        entry.1 += u64::from(r);
        entry.2 += u64::from(g);
        entry.3 += u64::from(b);
    }
    let mut ranked: Vec<(u64, [u8; 3])> = buckets
        .into_values()
        .filter_map(|(count, r, g, b)| {
            if count == 0 {
                return None;
            }
            let color = [
                (r / count).min(255) as u8,
                (g / count).min(255) as u8,
                (b / count).min(255) as u8,
            ];
            Some((count, color))
        })
        .collect();
    ranked.sort_by(|a, b| {
        let score = |(count, c): &(u64, [u8; 3])| {
            let luma =
                0.2126 * f64::from(c[0]) + 0.7152 * f64::from(c[1]) + 0.0722 * f64::from(c[2]);
            let max = c.iter().copied().max().unwrap_or(0);
            let min = c.iter().copied().min().unwrap_or(0);
            let saturation = f64::from(max.saturating_sub(min));
            let brightness = 1.0 - ((luma - 150.0).abs() / 150.0).min(1.0);
            (*count as f64) * (0.35 + brightness) * (0.5 + saturation / 255.0)
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut palette: Palette = Vec::new();
    for (_, color) in ranked {
        if palette
            .iter()
            .any(|existing| distance(*existing, color) < 28)
        {
            continue;
        }
        palette.push(color);
        if palette.len() >= 5 {
            break;
        }
    }
    palette
}

fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
    let dr = i32::from(a[0]) - i32::from(b[0]);
    let dg = i32::from(a[1]) - i32::from(b[1]);
    let db = i32::from(a[2]) - i32::from(b[2]);
    (dr * dr + dg * dg + db * db) as u32
}

/// Metadata needed for cover lookup, local caching and online matching.
#[derive(Clone, Debug)]
pub struct CoverRequest {
    pub track_id: String,
    pub source: TrackSource,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub album_artist: Option<String>,
    pub release_id: Option<String>,
    pub compilation: bool,
}

impl CoverRequest {
    pub fn from_track(track: &Track) -> Self {
        Self {
            track_id: track.id.clone(),
            source: track.source.clone(),
            artist: track.artist.clone(),
            title: track.title.clone(),
            album: track.album.clone(),
            album_artist: track.album_artist.clone(),
            release_id: track.release_id.clone(),
            compilation: track.compilation,
        }
    }

    pub fn album_artist_name(&self) -> &str {
        self.album_artist
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(if self.compilation {
                VARIOUS_ARTISTS
            } else {
                self.artist.as_str()
            })
    }
}

pub fn cover_cache_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("covers")
}

/// Cache key based on the album identity so all tracks of an album share one
/// cached image (or one negative miss).
pub fn cover_cache_stem(req: &CoverRequest) -> String {
    let artist = req.album_artist_name();
    let album = if req.album != UNKNOWN_ALBUM && !req.album.trim().is_empty() {
        req.album.as_str()
    } else {
        req.title.as_str()
    };
    let identity = match req
        .release_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => format!("release|{id}"),
        None => format!("album|{artist}|{album}"),
    };
    online::cache_key(&identity)
}

fn cover_cache_file(cache_dir: &Path, req: &CoverRequest) -> PathBuf {
    cover_cache_dir(cache_dir).join(format!("{}.img", cover_cache_stem(req)))
}

fn cover_negative_file(cache_dir: &Path, req: &CoverRequest) -> PathBuf {
    online::media_miss_path(&cover_cache_dir(cache_dir), &cover_cache_stem(req))
}

fn read_cover_file(path: &Path) -> Option<DecodedCover> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_LOCAL_COVER_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let image = decode_cover_candidate(&bytes)?;
    Some((bytes, image))
}

fn write_cover_cache(cache_dir: &Path, req: &CoverRequest, bytes: &[u8]) {
    let dir = cover_cache_dir(cache_dir);
    if fs::create_dir_all(&dir).is_ok() {
        let path = cover_cache_file(cache_dir, req);
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
        let _ = fs::remove_file(cover_negative_file(cache_dir, req));
    }
}

fn write_cover_negative(cache_dir: &Path, req: &CoverRequest) {
    let dir = cover_cache_dir(cache_dir);
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(cover_negative_file(cache_dir, req), b"no cover");
    }
}

/// Resolves cover bytes in the documented order: embedded art → sidecar
/// files → local cache → MusicBrainz/Cover Art Archive → iTunes Search API.
pub fn load_cover_bytes(
    req: &CoverRequest,
    cache_dir: Option<&Path>,
    online_enabled: bool,
) -> Option<Vec<u8>> {
    resolve_cover(req, cache_dir, online_enabled).map(|(bytes, _)| bytes)
}

fn resolve_cover(
    req: &CoverRequest,
    cache_dir: Option<&Path>,
    online_enabled: bool,
) -> Option<DecodedCover> {
    if let Some(art) = load_local_cover(&req.source, Some(&req.album)) {
        return Some(art);
    }
    let cache_dir = cache_dir?;
    if let Some(art) = read_cover_file(&cover_cache_file(cache_dir, req)) {
        return Some(art);
    }
    if !online_enabled || online::recent_media_miss(&cover_negative_file(cache_dir, req)) {
        return None;
    }
    match fetch_cover_online(req) {
        Ok(Some(bytes)) => {
            let image = decode_cover_candidate(&bytes)?;
            write_cover_cache(cache_dir, req, &bytes);
            Some((bytes, image))
        }
        Ok(None) => {
            write_cover_negative(cache_dir, req);
            None
        }
        Err(_) => None,
    }
}

fn artist_matches(req: &CoverRequest, candidate: &str) -> bool {
    match_text(&req.artist, candidate) || match_text(req.album_artist_name(), candidate)
}

fn mb_release_id(req: &CoverRequest) -> Result<Option<String>, String> {
    if let Some(id) = req
        .release_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(id.to_string()));
    }
    if req.album == UNKNOWN_ALBUM || req.album.trim().is_empty() {
        return Ok(None);
    }
    let query = format!(
        "release:\"{}\" AND artist:\"{}\"",
        req.album.trim(),
        req.album_artist_name().trim()
    );
    let url = format!(
        "https://musicbrainz.org/ws/2/release/?query={}&fmt=json&limit=5",
        url_encode(&query)
    );
    online::throttle("musicbrainz", Duration::from_millis(1100));
    let text = http_get_text(&url, &[], 8)?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid MusicBrainz response: {e}"))?;
    let releases = value
        .get("releases")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut best: Option<(u8, String)> = None;
    for release in releases {
        let Some(id) = release.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(title) = release.get("title").and_then(|v| v.as_str()) else {
            continue;
        };
        if !match_text(&req.album, title) {
            continue;
        }
        let artists = release
            .get("artist-credit")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(|n| n.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        if !artist_matches(req, &artists) {
            continue;
        }
        let score = if title.eq_ignore_ascii_case(&req.album) {
            1
        } else {
            0
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, id.to_string()));
        }
    }
    Ok(best.map(|(_, id)| id))
}

fn fetch_cover_art_archive(release_id: &str) -> Result<Option<Vec<u8>>, String> {
    online::throttle("coverartarchive", Duration::from_millis(300));
    let url = format!("https://coverartarchive.org/release/{release_id}/front-500");
    classify_artwork_response(http_get_bytes(&url, &[], 10))
}

fn fetch_itunes_cover(req: &CoverRequest) -> Result<Option<Vec<u8>>, String> {
    let album_known = req.album != UNKNOWN_ALBUM && !req.album.trim().is_empty();
    let term = if album_known {
        format!("{} {}", req.artist, req.album)
    } else {
        format!("{} {}", req.artist, req.title)
    };
    let entity = if album_known { "album" } else { "song" };
    let url = format!(
        "https://itunes.apple.com/search?term={}&media=music&entity={}&limit=8",
        url_encode(&term),
        entity
    );
    online::throttle("itunes", Duration::from_millis(400));
    let text = http_get_text(&url, &[], 8)?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid iTunes response: {e}"))?;
    let results = value
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut artwork: Option<String> = None;
    for item in results {
        let Some(artist) = item.get("artistName").and_then(|v| v.as_str()) else {
            continue;
        };
        if !artist_matches(req, artist) {
            continue;
        }
        if album_known {
            let Some(collection) = item.get("collectionName").and_then(|v| v.as_str()) else {
                continue;
            };
            if !match_text(&req.album, collection) {
                continue;
            }
        } else {
            let Some(track) = item.get("trackName").and_then(|v| v.as_str()) else {
                continue;
            };
            if !match_text(&req.title, track) {
                continue;
            }
        }
        if let Some(url) = item.get("artworkUrl100").and_then(|v| v.as_str()) {
            artwork = Some(url.to_string());
            break;
        }
    }
    let Some(artwork) = artwork else {
        return Ok(None);
    };
    let hi_res = artwork
        .replace("100x100bb", "600x600bb")
        .replace("100x100-75", "600x600-75");
    classify_artwork_response(http_get_bytes(&hi_res, &[], 10))
}

fn classify_artwork_response(response: Result<Vec<u8>, String>) -> Result<Option<Vec<u8>>, String> {
    match response {
        // A signature alone would accept truncated JPEG/PNG and persist it
        // before the renderer discovers that it cannot be decoded.
        Ok(bytes) if image::load_from_memory(&bytes).is_ok() => Ok(Some(bytes)),
        Ok(_) => Err("artwork response is not a decodable image".into()),
        Err(err) if online::is_not_found_error(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Online cover lookup: MusicBrainz + Cover Art Archive, falling back to the
/// iTunes Search API. `Ok(None)` means no provider matched (negative-cached);
/// `Err` means the network/parser failed and should be retried later.
pub fn fetch_cover_online(req: &CoverRequest) -> Result<Option<Vec<u8>>, String> {
    let mut last_error: Option<String> = None;
    match mb_release_id(req) {
        Ok(Some(release_id)) => match fetch_cover_art_archive(&release_id) {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => {}
            Err(err) => last_error = Some(err),
        },
        Ok(None) => {}
        Err(err) => last_error = Some(err),
    }
    match fetch_itunes_cover(req) {
        Ok(Some(bytes)) => Ok(Some(bytes)),
        Ok(None) => match last_error {
            // If every online provider failed due to network errors, do not
            // poison the negative cache.
            Some(err) if !err.starts_with("no match") => Err(err),
            _ => Ok(None),
        },
        Err(err) => Err(err),
    }
}

/// Extracts, decodes and samples cover art in a background thread so the UI
/// never blocks on disk I/O or image decoding.
pub fn spawn_cover_load(
    request: CoverRequest,
    cache_dir: Option<PathBuf>,
    online_enabled: bool,
    cols: u16,
    rows: u16,
    cell: CellSize,
    on_event: impl Fn(CoverEvent) + Clone + Send + 'static,
) {
    let report_failure = on_event.clone();
    let failed_id = request.track_id.clone();
    let result = thread::Builder::new()
        .name("volna-cover".into())
        .spawn(move || {
            let track_id = request.track_id.clone();
            let Some((bytes, image)) =
                resolve_cover(&request, cache_dir.as_deref(), online_enabled)
            else {
                on_event(CoverEvent::NoCover { track_id });
                return;
            };
            let resized = cover_pixel_size(cols, rows, cell)
                .and_then(|size| resize_cover(image, cols, rows, size));
            emit_cover_result(track_id, Arc::new(bytes), resized, on_event);
        });
    if let Err(err) = result {
        report_failure(CoverEvent::Failed {
            track_id: failed_id,
            message: err.to_string(),
        });
    }
}

/// Re-decodes already extracted bytes at a new size. Used on terminal resize
/// and cover-size changes so the file is not read and parsed again.
pub fn spawn_cover_decode(
    track_id: String,
    bytes: Arc<Vec<u8>>,
    cols: u16,
    rows: u16,
    cell: CellSize,
    on_event: impl Fn(CoverEvent) + Clone + Send + 'static,
) {
    let report_failure = on_event.clone();
    let failed_id = track_id.clone();
    let result = thread::Builder::new()
        .name("volna-cover-decode".into())
        .spawn(move || {
            emit_decoded(track_id, bytes, cols, rows, cell, on_event);
        });
    if let Err(err) = result {
        report_failure(CoverEvent::Failed {
            track_id: failed_id,
            message: err.to_string(),
        });
    }
}

fn emit_decoded(
    track_id: String,
    bytes: Arc<Vec<u8>>,
    cols: u16,
    rows: u16,
    cell: CellSize,
    on_event: impl Fn(CoverEvent) + Send + 'static,
) {
    let image = decode_cover(&bytes, cols, rows, cell);
    emit_cover_result(track_id, bytes, image, on_event);
}

fn emit_cover_result(
    track_id: String,
    bytes: Arc<Vec<u8>>,
    result: Option<CoverImage>,
    on_event: impl Fn(CoverEvent) + Send + 'static,
) {
    match result {
        Some(image) => {
            let palette = palette_from_rgb(&image.rgb, image.width(), image.height());
            on_event(CoverEvent::Loaded {
                track_id,
                image,
                bytes,
                palette,
            });
        }
        None => on_event(CoverEvent::Failed {
            track_id,
            message: "Unsupported cover image format".into(),
        }),
    }
}

/// Standard base64 (RFC 4648) with padding.
pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds the escape sequences that move the cursor to `(x, y)` and transmit
/// plus display `cover` as image `image_id`.
///
/// Raw RGB (`f=24`) is used; the payload is split into base64 chunks of at
/// most 4096 bytes. `C=1` keeps the cursor in place and `q=2` silences replies
/// so terminal responses never leak into the input stream.
pub fn kitty_placement_sequences(image_id: u32, cover: &CoverImage, x: u16, y: u16) -> Vec<String> {
    let encoded = base64_encode(&cover.rgb);
    let chunks: Vec<&str> = encoded
        .as_bytes()
        .chunks(KITTY_CHUNK_SIZE)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
        .collect();
    let mut sequences = Vec::with_capacity(chunks.len() + 1);
    sequences.push(format!(
        "\x1b[{};{}H",
        y.saturating_add(1),
        x.saturating_add(1)
    ));
    for (index, chunk) in chunks.iter().enumerate() {
        let more = if index + 1 < chunks.len() { 1 } else { 0 };
        if index == 0 {
            sequences.push(format!(
                "\x1b_Ga=T,f=24,s={},v={},c={},r={},i={},C=1,q=2,m={};{}\x1b\\",
                cover.width(),
                cover.height(),
                cover.cols,
                cover.rows,
                image_id,
                more,
                chunk
            ));
        } else {
            sequences.push(format!("\x1b_Gm={more};{chunk}\x1b\\"));
        }
    }
    sequences
}

/// Uppercase selectors also release unreferenced pixel data in Kitty.
pub fn kitty_delete_sequence(image_id: Option<u32>) -> String {
    match image_id {
        Some(id) => format!("\x1b_Ga=d,d=I,i={id},q=2;\x1b\\"),
        None => "\x1b_Ga=d,d=A,q=2;\x1b\\".to_string(),
    }
}

pub fn detect_kitty_support(mode: CoverMode) -> bool {
    match mode {
        CoverMode::Off => false,
        CoverMode::Kitty => true,
        CoverMode::Auto => {
            if let Ok(force) = std::env::var("VOLNA_KITTY") {
                match force.to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => return true,
                    "0" | "false" | "no" | "off" => return false,
                    _ => {}
                }
            }
            is_kitty_terminal(
                &std::env::var("TERM").unwrap_or_default(),
                &std::env::var("TERM_PROGRAM").unwrap_or_default(),
                std::env::var_os("KITTY_WINDOW_ID").is_some(),
                std::env::var_os("TMUX").is_some(),
                std::env::var_os("WEZTERM_PANE").is_some()
                    || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
                    || std::env::var_os("KONSOLE_VERSION").is_some(),
            )
        }
    }
}

/// Environment-based heuristic. Inside tmux, Kitty graphics need explicit
/// passthrough configuration, so it is opt-in via `VOLNA_KITTY=1`.
pub fn is_kitty_terminal(
    term: &str,
    term_program: &str,
    has_kitty_window: bool,
    in_tmux: bool,
    extra_env: bool,
) -> bool {
    if in_tmux {
        return false;
    }
    let term = term.to_ascii_lowercase();
    if term.is_empty() || term == "dumb" {
        return false;
    }
    let program = term_program.to_ascii_lowercase();
    has_kitty_window
        || term.contains("kitty")
        || term.contains("ghostty")
        || term.contains("wezterm")
        || program.contains("kitty")
        || program.contains("ghostty")
        || program.contains("wezterm")
        || extra_env
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    fn png(color: [u8; 3]) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb(color)))
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "volna-local-art-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, data).unwrap();
            path
        }

        fn track(&self, name: &str, album: &str) -> CoverRequest {
            let wav = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
            assert_eq!(wav.len(), 46);
            let path = self.write(name, wav);
            CoverRequest {
                track_id: "fixture".into(),
                source: TrackSource::Local { path },
                artist: "Fixture Artist".into(),
                title: "Test Track".into(),
                album: album.into(),
                album_artist: None,
                release_id: None,
                compilation: false,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_tag_art(req: &CoverRequest, pictures: &[(PictureType, &[u8])]) {
        use lofty::config::WriteOptions;
        use lofty::picture::Picture;
        use lofty::tag::{Tag, TagExt, TagType};
        let TrackSource::Local { path } = &req.source else {
            panic!("expected local fixture");
        };
        let mut tag = Tag::new(TagType::Id3v2);
        for (kind, bytes) in pictures {
            let mut p = Picture::from_reader(&mut Cursor::new(bytes)).unwrap();
            p.set_pic_type(*kind);
            tag.push_picture(p);
        }
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn local_named_art_uses_only_exact_track_or_album_names_before_generic_folder_art() {
        let fix = Fixture::new();
        let req = fix.track("01 Первый трек.wav", "Второй Альбом");
        // A flat folder of audio from several albums.
        fix.track("00 another track.wav", "Another Album");
        let generic = png([220, 0, 0]);
        let album = png([0, 220, 0]);
        let track = png([0, 0, 220]);
        let shared = fix.write("cover.PNG", &generic);
        fix.write("Another Album.png", &generic);
        fix.write("Второй Альбом (Deluxe).png", &generic);
        let named_album = fix.write("второй АЛЬБОМ.PnG", &album);
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == album));
        let named_track = fix.write("01 ПЕРВЫЙ ТРЕК.PNG", &track);
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == track));
        for candidate in [shared, named_album, named_track] {
            fs::remove_file(candidate).unwrap();
        }
        assert!(load_cover_bytes(&req, None, false).is_none());
    }

    #[test]
    fn local_art_skips_corrupt_candidates_and_falls_back_to_positive_cache() {
        let fix = Fixture::new();
        let req = fix.track("user track.wav", UNKNOWN_ALBUM);
        let art = png([127, 124, 22]);
        fix.write("ALBUM.JPG", b"not an image");
        let valid = fix.write("FoLdEr.PnG", &art);
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == art));
        let cache_dir = fix.0.join("cache");
        write_cover_cache(&cache_dir, &req, &art);
        fs::remove_file(valid).unwrap();
        assert!(load_cover_bytes(&req, Some(&cache_dir), false).is_some_and(|b| b == art));
        write_cover_cache(&cache_dir, &req, b"damaged cache");
        assert!(load_cover_bytes(&req, Some(&cache_dir), false).is_none());
    }

    #[test]
    fn local_embedded_art_has_priority_but_broken_front_does_not_hide_valid_art() {
        let fix = Fixture::new();
        let req = fix.track("embedded.wav", "Embedded Album");
        let tag_art = png([0, 220, 0]);
        let file_art = png([0, 0, 220]);
        fix.write("cover.png", &file_art);
        set_tag_art(&req, &[(PictureType::CoverFront, &tag_art)]);
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == tag_art));
        set_tag_art(
            &req,
            &[
                (PictureType::CoverFront, &tag_art[..8]),
                (PictureType::Other, &tag_art),
            ],
        );
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == tag_art));
        set_tag_art(&req, &[(PictureType::CoverFront, &tag_art[..8])]);
        assert!(load_cover_bytes(&req, None, false).is_some_and(|b| b == file_art));
    }

    #[test]
    fn malformed_artwork_is_not_a_cacheable_miss() {
        let mut truncated = vec![0xFF, 0xD8];
        truncated.resize(32, 0);
        for bytes in [vec![], b"<html>proxy error</html>".to_vec(), truncated] {
            assert!(classify_artwork_response(Ok(bytes)).is_err());
        }
        for status in [404, 410] {
            let err = format!("curl: (22) The requested URL returned error: {status}");
            assert_eq!(classify_artwork_response(Err(err)), Ok(None));
        }
        for err in [
            "curl: (28) Operation timed out after 404 milliseconds",
            "connection reset",
        ] {
            assert_eq!(classify_artwork_response(Err(err.into())), Err(err.into()));
        }
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([120, 10, 5])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        assert_eq!(classify_artwork_response(Ok(png.clone())), Ok(Some(png)));
    }

    #[test]
    fn base64_matches_reference_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0, 1, 2, 255]), "AAEC/w==");
    }

    #[test]
    fn kitty_detection_heuristics() {
        assert!(is_kitty_terminal("xterm-kitty", "", false, false, false));
        assert!(is_kitty_terminal("xterm-ghostty", "", false, false, false));
        assert!(is_kitty_terminal(
            "xterm-256color",
            "WezTerm",
            false,
            false,
            false
        ));
        assert!(is_kitty_terminal("xterm-256color", "", true, false, false));
        assert!(is_kitty_terminal("xterm-256color", "", false, false, true));
        assert!(!is_kitty_terminal("xterm-kitty", "", true, true, false));
        assert!(!is_kitty_terminal("dumb", "", true, false, false));
        assert!(!is_kitty_terminal(
            "xterm-256color",
            "",
            false,
            false,
            false
        ));
        assert!(!detect_kitty_support(CoverMode::Off));
        assert!(detect_kitty_support(CoverMode::Kitty));
    }

    #[test]
    fn kitty_placement_chunks_payload_and_keeps_params() {
        // 64x64 raw RGB = 12288 bytes -> 16384 base64 chars -> 4 chunks.
        let cover = CoverImage {
            cols: 4,
            rows: 4,
            pixel_width: 40,
            pixel_height: 80,
            rgb: vec![128u8; 64 * 64 * 3],
        };
        let sequences = kitty_placement_sequences(42, &cover, 3, 5);
        assert_eq!(sequences.len(), 1 + 4);
        assert_eq!(sequences[0], "\x1b[6;4H");
        assert!(sequences[1].starts_with("\x1b_Ga=T,f=24,s=40,v=80,c=4,r=4,i=42,C=1,q=2,m=1;"));
        assert!(sequences[1].ends_with("\x1b\\"));
        assert!(sequences[2].starts_with("\x1b_Gm=1;"));
        assert!(sequences[3].starts_with("\x1b_Gm=1;"));
        assert!(sequences[4].starts_with("\x1b_Gm=0;"));
        for sequence in &sequences[1..] {
            let payload = sequence
                .trim_start_matches("\x1b_G")
                .split_once(';')
                .unwrap()
                .1
                .trim_end_matches("\x1b\\");
            assert!(payload.len() <= KITTY_CHUNK_SIZE);
            assert_eq!(payload.len() % 4, 0);
        }
        // Small image fits in one chunk with m=0.
        let tiny = CoverImage {
            cols: 1,
            rows: 1,
            pixel_width: 10,
            pixel_height: 20,
            rgb: vec![1, 2, 3],
        };
        let seq = kitty_placement_sequences(7, &tiny, 0, 0);
        assert_eq!(seq.len(), 2);
        assert_eq!(seq[0], "\x1b[1;1H");
        assert!(seq[1].starts_with("\x1b_Ga=T,f=24,s=10,v=20,c=1,r=1,i=7,C=1,q=2,m=0;AQID\x1b\\"));
        assert_eq!(
            kitty_delete_sequence(Some(7)),
            "\x1b_Ga=d,d=I,i=7,q=2;\x1b\\"
        );
        assert_eq!(kitty_delete_sequence(None), "\x1b_Ga=d,d=A,q=2;\x1b\\");
    }

    fn png_bytes(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let image = RgbImage::from_pixel(width, height, Rgb(color));
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn decodes_and_resizes_cover_with_real_cell_metrics() {
        let png = png_bytes(8, 4, [10, 20, 30]);
        let cell = CellSize {
            width: 10,
            height: 20,
        };
        let cover = decode_cover(&png, 2, 1, cell).unwrap();
        assert_eq!(cover.cols, 2);
        assert_eq!(cover.rows, 1);
        assert_eq!(cover.width(), 20);
        assert_eq!(cover.height(), 20);
        assert_eq!(cover.rgb.len(), 20 * 20 * 3);
        assert_eq!(&cover.rgb[..3], &[10, 20, 30]);

        // A 12x24 cell makes a 2x1 block 24x24 pixels; the square source is
        // still cropped and resized without distortion.
        let wide = CellSize {
            width: 12,
            height: 24,
        };
        let cover = decode_cover(&png, 2, 1, wide).unwrap();
        assert_eq!(cover.width(), 24);
        assert_eq!(cover.height(), 24);

        assert!(decode_cover(&png, 0, 1, cell).is_none());
        assert!(decode_cover(b"not an image", 2, 2, cell).is_none());
    }

    #[test]
    fn palette_is_deterministic_and_useful() {
        let red = png_bytes(32, 32, [220, 30, 40]);
        let cell = CellSize::default();
        let cover = decode_cover(&red, 4, 2, cell).unwrap();
        let palette = palette_from_rgb(&cover.rgb, cover.width(), cover.height());
        assert!(!palette.is_empty());
        assert!(palette[0][0] > 150);
    }
}
