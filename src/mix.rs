//! Crate Mix: metadata-only sequencing for the local library.
use crate::model::{Track, VARIOUS_ARTISTS, normalize_match_text};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

const LIMIT: usize = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MixEntry {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub reason: &'static str,
}

fn recording(track: &Track) -> (String, String) {
    (
        normalize_match_text(&track.artist),
        normalize_match_text(&track.title),
    )
}

pub(crate) fn known_recording(track: &Track) -> Option<(String, String)> {
    let (artist, title) = recording(track);
    (known_artist(&artist) && !title.is_empty()).then_some((artist, title))
}

fn known_artist(artist: &str) -> bool {
    !matches!(
        artist,
        "" | "unknown" | "unknown artist" | "various artists"
    )
}

fn album_owner(track: &Track, artist: &str) -> String {
    if let Some(name) = track
        .album_artist
        .as_deref()
        .map(normalize_match_text)
        .filter(|s| !matches!(s.as_str(), "" | "unknown" | "unknown artist"))
    {
        name
    } else if track.compilation {
        normalize_match_text(VARIOUS_ARTISTS)
    } else if known_artist(artist) {
        artist.to_owned()
    } else {
        String::new()
    }
}

struct Anchor<'a> {
    track: &'a Track,
    artist: String,
    album: String,
    owner: String,
}

impl Anchor<'_> {
    fn affinity(&self, t: &Track, artist: &str) -> (u8, &'static str) {
        let id = |t: &Track| {
            t.release_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        };
        let release = if id(self.track) && id(t) {
            self.track
                .release_id
                .as_deref()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(t.release_id.as_deref().unwrap_or("").trim())
        } else {
            !matches!(self.album.as_str(), "" | "unknown" | "unknown album")
                && !self.owner.is_empty()
                && normalize_match_text(&t.album) == self.album
                && album_owner(t, artist) == self.owner
        };
        if release {
            return (5, "Same release");
        }
        if known_artist(artist) && artist == self.artist {
            return (4, "Same artist");
        }
        if let (Some(a), Some(b)) = (self.track.year, t.year)
            && (1000..=9999).contains(&a)
            && (1000..=9999).contains(&b)
        {
            if a.abs_diff(b) <= 3 {
                return (3, "Nearby year");
            }
            if a / 10 == b / 10 {
                return (2, "Same decade");
            }
        }
        (1, "Library discovery")
    }
}

// Stable jitter between comparably ranked cuts, independent of input ordering
// and of the randomized HashMap seed. This is only a playlist tie breaker.
fn tie_break(seed: u64, bytes: &[u8]) -> u64 {
    let folded = bytes
        .iter()
        .fold(seed, |h, &b| (h ^ u64::from(b)).wrapping_mul(1099511628211));
    mix_word(folded)
}

// SplitMix64 output permutation. Used for playlist randomness, not security.
fn mix_word(word: u64) -> u64 {
    let x = (word ^ (word >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

struct Cut<'a> {
    track: &'a Track,
    recording: (String, String),
    score: u8,
    reason: &'static str,
    roll: u64,
}

/// Preview a finite set of local tracks. No I/O, listening history, queue
/// mutation, or analysis of media. Only immutable metadata enters the ranker.
/// `spin` changes the ordering among comparable candidates.
pub fn make_mix(seed: &Track, tracks: &[Track], queue: &[Track], spin: u32) -> Vec<MixEntry> {
    if seed.local_path().is_none() {
        return Vec::new();
    }
    let artist = normalize_match_text(&seed.artist);
    let anchor = Anchor {
        track: seed,
        album: normalize_match_text(&seed.album),
        owner: album_owner(seed, &artist),
        artist,
    };
    let mut ids = HashSet::new();
    let mut songs = HashSet::new();
    for t in queue.iter().chain(std::iter::once(seed)) {
        ids.insert(t.id.as_str());
        let key = recording(t);
        if !key.1.is_empty() {
            songs.insert(key);
        }
    }

    let salt = tie_break(14695981039346656037 ^ u64::from(spin), seed.id.as_bytes());
    let mut cuts: Vec<_> = tracks
        .iter()
        .filter(|t| t.local_path().is_some() && !ids.contains(t.id.as_str()))
        .filter_map(|t| {
            let recording = recording(t);
            if !recording.1.is_empty() && songs.contains(&recording) {
                return None;
            }
            let (score, reason) = anchor.affinity(t, &recording.0);
            Some(Cut {
                track: t,
                recording,
                score,
                reason,
                roll: tie_break(salt, t.id.as_bytes()),
            })
        })
        .collect();

    // Remove repeated encodes deterministically: if one duplicate carries
    // richer release tags, keep the better match. Different artists' covers
    // retain distinct recording keys even if their titles are identical.
    cuts.sort_unstable_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.roll.cmp(&a.roll))
            .then(a.track.id.cmp(&b.track.id))
    });
    cuts.retain(|c| {
        if ids.contains(c.track.id.as_str())
            || (!c.recording.1.is_empty() && songs.contains(&c.recording))
        {
            return false;
        }
        ids.insert(c.track.id.as_str());
        if !c.recording.1.is_empty() {
            songs.insert(c.recording.clone());
        }
        true
    });

    let mut result = Vec::with_capacity(cuts.len().min(LIMIT));
    let mut previous = None::<String>;
    let mut counts = HashMap::<String, u8>::new();
    for _ in 0..LIMIT {
        let Some((index, _)) = cuts.iter().enumerate().max_by_key(|(_, cut)| {
            let artist = &cut.recording.0;
            let n = counts.get(artist).copied().unwrap_or(0);
            // Defer a repeated artist if there is another choice. Nudge
            // previously used artists downward without losing all affinity.
            (
                previous.as_ref() != Some(artist),
                cut.score.saturating_sub(n.min(2)),
                cut.score,
                Reverse(n),
                cut.roll,
                Reverse(cut.track.id.as_str()),
            )
        }) else {
            break;
        };
        let cut = cuts.swap_remove(index);
        *counts.entry(cut.recording.0.clone()).or_default() += 1;
        previous = Some(cut.recording.0);
        result.push(MixEntry {
            track_id: cut.track.id.clone(),
            title: cut.track.title.clone(),
            artist: cut.track.artist.clone(),
            reason: cut.reason,
        });
    }
    result
}

fn uniform_index(state: &mut u64, span: usize) -> usize {
    let bound = span as u64;
    let threshold = bound.wrapping_neg() % bound;
    loop {
        *state = state.wrapping_add(0x9e3779b97f4a7c15);
        let sample = mix_word(*state);
        // Reject the short tail in the generator's range to avoid modulo bias.
        if sample >= threshold {
            return (sample % bound) as usize;
        }
    }
}

/// Draw a random pack without a reference track. Sample uniformly without
/// replacement from the local library, after exclusions and recording dedup.
/// A caller-provided entropy value makes draws reproducible for tests. Album,
/// artist frequency, release year, play history and metadata never weight the
/// draw; artist/title are only used to collapse known duplicate recordings.
pub fn make_random_mix(tracks: &[Track], excluded: &[Track], mut entropy: u64) -> Vec<MixEntry> {
    let mut ids: HashSet<_> = excluded.iter().map(|track| track.id.as_str()).collect();
    let mut paths: HashSet<_> = excluded.iter().filter_map(Track::local_path).collect();
    let mut recordings: HashSet<_> = excluded.iter().filter_map(known_recording).collect();

    // Canonical representative per recording, independent of scan order and
    // the draw. Two encodes must not give a song two chances in the pool.
    let mut candidates: Vec<_> = tracks
        .iter()
        .filter_map(|track| track.local_path().map(|path| (track, path)))
        .collect();
    candidates.sort_unstable_by(|(a, ap), (b, bp)| {
        a.id.cmp(&b.id)
            .then_with(|| ap.cmp(bp))
            .then_with(|| a.artist.cmp(&b.artist))
            .then_with(|| a.title.cmp(&b.title))
    });
    candidates.retain(|(track, path)| {
        if ids.contains(track.id.as_str()) || paths.contains(path) {
            return false;
        }
        let key = known_recording(track);
        if key.is_some_and(|key| !recordings.insert(key)) {
            return false;
        }
        ids.insert(track.id.as_str());
        paths.insert(*path);
        true
    });

    // A partial Fisher–Yates shuffle chooses each next eligible recording
    // with equal probability. No sorting/filtering by taste after it.
    let count = candidates.len().min(LIMIT);
    for i in 0..count {
        let j = i + uniform_index(&mut entropy, candidates.len() - i);
        candidates.swap(i, j);
    }
    candidates
        .into_iter()
        .take(count)
        .map(|(track, _)| MixEntry {
            track_id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            reason: "Random draw",
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TrackSource, UNKNOWN_ALBUM, UNKNOWN_ARTIST};
    use std::collections::HashSet;

    fn local(id: &str, artist: &str, title: &str, album: &str, year: Option<u32>) -> Track {
        Track {
            id: id.into(),
            source: TrackSource::Local {
                path: format!("/fixture/{id}.flac").into(),
            },
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            genre: None,
            year,
            album_artist: None,
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            track_no: None,
            disc_no: None,
            added_at: None,
            duration: f64::NAN,
            sample_rate: None,
            bitrate: None,
            format: "FLAC".into(),
        }
    }

    #[test]
    fn random_pack_without_seed_draws_twelve_under_any_library_order() {
        let mut pool: Vec<_> = (0..64)
            .map(|n| {
                local(
                    &format!("id{n}"),
                    "One artist",
                    &format!("song{n}"),
                    "one",
                    None,
                )
            })
            .collect();
        let initial = make_random_mix(&pool, &[], 23);
        assert_eq!(initial.len(), 12);
        assert!(initial.iter().all(|e| e.reason == "Random draw"));
        let ids = |entries: &[MixEntry]| {
            entries
                .iter()
                .map(|e| e.track_id.clone())
                .collect::<HashSet<_>>()
        };
        assert_eq!(ids(&initial).len(), 12);
        assert_ne!(ids(&initial), ids(&make_random_mix(&pool, &[], 24)));
        pool.rotate_right(11);
        pool.reverse();
        assert_eq!(initial, make_random_mix(&pool, &[], 23));
    }

    #[test]
    fn random_pack_ignores_album_era_track_length_and_artist_frequency() {
        let pool: Vec<_> = (0..30)
            .map(|n| {
                local(
                    &format!("id{n}"),
                    "Anchor",
                    &format!("song{n}"),
                    "A",
                    Some(1990),
                )
            })
            .collect();
        let initial = make_random_mix(&pool, &[], 51);
        assert_eq!(initial.len(), 12);
        let mut new_tags = pool;
        for (i, t) in new_tags.iter_mut().enumerate() {
            t.album = format!("unrelated{i}");
            t.year = Some(1980 + i as u32);
            t.artist = format!("artist{i}");
            t.duration = if i % 2 == 0 { 0.0 } else { 205.5 };
        }
        let order =
            |entries: Vec<MixEntry>| entries.into_iter().map(|e| e.track_id).collect::<Vec<_>>();
        assert_eq!(order(initial), order(make_random_mix(&new_tags, &[], 51)));
    }

    #[test]
    fn random_pack_excludes_remote_id_and_known_alternate_encodes() {
        let queued = local("ex", "Жар", "Угол", "Q", None);
        let mut remote = local("remote", "R", "Тест", "Z", None);
        remote.source = TrackSource::Remote {
            service: "test".into(),
            id: "remote".into(),
            url: None,
        };
        let pool = vec![
            queued.clone(),
            remote.clone(),
            local("queue-copy", "жар", "УГОЛ!", "S", None),
            local("known-1", "Луна", "Ветер", "A", None),
            local("known-2", "луна", "Ветер!", "B", None),
            local("cover", "Гость", "Ветер", "X", None),
            local("missing-1", UNKNOWN_ARTIST, "Track 01", "", None),
            local("missing-2", UNKNOWN_ARTIST, "Track 01", "", None),
        ];
        for entropy in [0, 1, 7, 919] {
            let entries = make_random_mix(&pool, std::slice::from_ref(&queued), entropy);
            let actual: HashSet<_> = entries.iter().map(|r| r.track_id.as_str()).collect();
            assert_eq!(
                actual,
                HashSet::from(["known-1", "cover", "missing-1", "missing-2"])
            );
        }
        assert!(make_random_mix(&[queued.clone(), remote], &[queued], 11).is_empty());
    }

    #[test]
    fn random_pack_does_not_duplicate_a_path_with_missing_tags() {
        let a = local("one", "", "", "", None);
        let mut alias = a.clone();
        alias.id = "different-id".into();
        assert_eq!(
            make_random_mix(&[a.clone(), alias.clone()], &[], 77).len(),
            1
        );
        assert!(make_random_mix(&[alias], &[a], 77).is_empty());
    }

    #[test]
    fn excludes_seed_queue_remote_and_reencodes_not_covers_by_other_artists() {
        let seed = local("s", "ВЕТЕР", "Тёплый—свет", "A", None);
        let queued = local("q", "Анна", "Море", "B", None);
        let mut remote = local("remote", "Гость", "Тест", "Z", None);
        remote.source = TrackSource::Remote {
            service: "test".into(),
            id: "remote".into(),
            url: None,
        };
        let pool = vec![
            seed.clone(),
            queued.clone(),
            remote.clone(),
            local("seed-copy", "ветер", "тёплый свет", "C", None),
            local("queue-copy", " АННА ", "МОРЕ!", "D", None),
            local("new-artist", "Другой", "Тёплый свет", "C", None),
            local("one", "Часы", "Тишина", "A", None),
            local("other-file", "часы", "Тишина !", "Q", None),
        ];
        let result = make_mix(&seed, &pool, &[queued], 0);
        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|e| e.track_id == "new-artist"));
        assert!(
            result
                .iter()
                .any(|e| e.track_id == "one" || e.track_id == "other-file")
        );
        assert!(make_mix(&remote, &pool, &[], 0).is_empty());
    }

    #[test]
    fn affinity_labels_match_metadata_not_generic_album_name() {
        let seed = local("s", "Artist A", "Seed", "Greatest", Some(2005));
        for (t, reason) in [
            (
                local("a", "Artist A", "Two", "Greatest", Some(2005)),
                "Same release",
            ),
            (local("a", "Artist A", "Two", "Other", None), "Same artist"),
            (
                local("a", "Artist B", "Two", "Other", Some(2007)),
                "Nearby year",
            ),
            (
                local("a", "Artist B", "Two", "Other", Some(2000)),
                "Same decade",
            ),
            (
                local("a", "Artist B", "Two", "Greatest", None),
                "Library discovery",
            ),
        ] {
            assert_eq!(
                make_mix(&seed, &[t], &[], 3).first().map(|e| e.reason),
                Some(reason)
            );
        }
    }

    #[test]
    fn honors_tagged_release_even_on_a_compilation() {
        let mut seed = local("s", "A", "One", "Compilation", None);
        let mut adjacent = local("a", "B", "Two", "Different Display Title", None);
        seed.release_id = Some("release-01".into());
        adjacent.release_id = Some("RELEASE-01".into());
        let pool = vec![local("b", "A", "Three", "Elsewhere", None), adjacent];
        assert_eq!(make_mix(&seed, &pool, &[], 0)[0].reason, "Same release");
    }

    #[test]
    fn strongest_first_then_interleave_instead_of_one_artist_block() {
        let seed = local("seed", "Artist A", "Seed", "A", Some(2001));
        let pool: Vec<_> = (0..8)
            .map(|i| {
                local(
                    &i.to_string(),
                    if i < 4 { "Artist A" } else { "Artist B" },
                    &format!("t{i}"),
                    "A",
                    Some(2001),
                )
            })
            .collect();
        let mix = make_mix(&seed, &pool, &[], 0);
        assert_eq!(mix.len(), 8);
        assert_eq!(mix[0].reason, "Same release");
        assert!(mix.windows(2).all(|p| p[0].artist != p[1].artist));
    }

    #[test]
    fn bounded_deterministic_including_scan_order_and_spins() {
        let seed = local("seed", "Seed artist", "Seed", "Album", None);
        let mut pool: Vec<_> = (0..40)
            .map(|i| {
                local(
                    &format!("id{i}"),
                    &format!("artist{i}"),
                    &format!("t{i}"),
                    "",
                    None,
                )
            })
            .collect();
        let mix = make_mix(&seed, &pool, &[], 7);
        assert_eq!(mix.len(), 12);
        assert_eq!(
            mix.iter()
                .map(|t| &t.track_id)
                .collect::<HashSet<_>>()
                .len(),
            12
        );
        pool.reverse();
        assert_eq!(mix, make_mix(&seed, &pool, &[], 7));
        assert_ne!(mix, make_mix(&seed, &pool, &[], 8));
    }

    #[test]
    fn placeholders_and_unusable_years_do_not_forge_affinity() {
        let seed = local("seed", UNKNOWN_ARTIST, "Seed", UNKNOWN_ALBUM, Some(0));
        let a = local("a", UNKNOWN_ARTIST, "First", UNKNOWN_ALBUM, Some(0));
        let b = local("b", "", "Second", "", None);
        let mix = make_mix(&seed, &[a, b], &[], 0);
        assert_eq!(mix.len(), 2);
        assert!(mix.iter().all(|e| e.reason == "Library discovery"));
        assert!(make_mix(&seed, &[], &[], 0).is_empty());
    }
}
