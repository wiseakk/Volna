use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const UNKNOWN_ARTIST: &str = "Unknown Artist";
pub const UNKNOWN_ALBUM: &str = "Unknown Album";
pub const VARIOUS_ARTISTS: &str = "Various Artists";

/// Where a track's audio comes from.
///
/// The player and the UI only deal with `Track` values; a future streaming
/// service simply produces tracks with a different `TrackSource` and registers
/// a resolver for it (see `player::MediaResolver`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackSource {
    Local {
        path: PathBuf,
    },
    /// Placeholder for streaming services (Yandex Music, etc.).
    Remote {
        service: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
}

/// A single playable item. This is the central data type shared by the
/// library, the queue and the UI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Track {
    pub id: String,
    pub source: TrackSource,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Genre tag from the file, when present; feeds the live search filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    /// MusicBrainz release id (if the file carries one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub luna_id: Option<String>,
    #[serde(default)]
    pub luna_replacement: bool,
    /// Compilation/various-artists flag from the file tags.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compilation: bool,
    /// Approximate time the file entered the library (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<i64>,
    /// Duration in seconds.
    pub duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// Short human readable format name, e.g. "FLAC".
    pub format: String,
}

impl Track {
    pub fn local_id(path: &Path) -> String {
        format!("local:{}", path.to_string_lossy())
    }

    pub fn local_path(&self) -> Option<&Path> {
        match &self.source {
            TrackSource::Local { path } => Some(path),
            TrackSource::Remote { .. } => None,
        }
    }

    /// A compact technical line for the "Now Playing" panel.
    pub fn technical_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.format.is_empty() {
            parts.push(self.format.clone());
        }
        if let Some(rate) = self.sample_rate {
            parts.push(format_sample_rate(rate));
        }
        if let Some(bitrate) = self.bitrate.filter(|b| *b > 0) {
            parts.push(format!("{bitrate} kbps"));
        }
        parts.join(" · ")
    }

    /// Directory of a local file, used for secondary labels.
    pub fn folder_name(&self) -> Option<String> {
        self.local_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    }
}

pub fn format_sample_rate(rate: u32) -> String {
    if rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f64 / 1000.0)
    }
}

/// Content-addressed style key for grouping albums: artist + album.
pub fn album_key(artist: &str, album: &str) -> String {
    format!(
        "{}\u{1f}{}",
        artist.trim().to_lowercase(),
        album.trim().to_lowercase()
    )
}

/// Album grouping key for a track. MusicBrainz release ids take precedence so
/// releases with the same title by an album artist stay together, followed by
/// album artist + album title (this keeps compilations together even when the
/// per-track artist differs).
pub fn track_album_key(track: &Track) -> String {
    if let Some(release) = track
        .release_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return format!("release\u{1f}{}", release.to_lowercase());
    }
    let album_artist = track
        .album_artist
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let artist = album_artist.unwrap_or(if track.compilation {
        VARIOUS_ARTISTS
    } else {
        track.artist.as_str()
    });
    album_key(artist, &track.album)
}

/// Lowercase, punctuation-free text used for fuzzy metadata matching against
/// online services (covers and lyrics).
pub fn normalize_match_text(input: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in input.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

/// True when two titles/artists refer to the same thing. Accepts containment
/// for suffix variants ("Song (Remastered)") while requiring a reasonably long
/// common substring to avoid false matches.
pub fn match_text(expected: &str, candidate: &str) -> bool {
    let a = normalize_match_text(expected);
    let b = normalize_match_text(candidate);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    short.chars().count() >= 3 && long.contains(short.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_id_contains_path() {
        let id = Track::local_id(Path::new("/music/a.flac"));
        assert_eq!(id, "local:/music/a.flac");
    }

    #[test]
    fn technical_line_formats_units() {
        let track = Track {
            id: "x".into(),
            source: TrackSource::Local {
                path: PathBuf::from("/a.flac"),
            },
            title: "t".into(),
            artist: "a".into(),
            album: "b".into(),
            genre: None,
            album_artist: None,
            track_no: Some(1),
            disc_no: None,
            year: Some(2024),
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            added_at: None,
            duration: 100.0,
            sample_rate: Some(44_100),
            bitrate: Some(1000),
            format: "FLAC".into(),
        };
        assert_eq!(track.technical_line(), "FLAC · 44.1 kHz · 1000 kbps");
        assert_eq!(format_sample_rate(48_000), "48 kHz");
    }
}
