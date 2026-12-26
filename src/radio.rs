//! Personal Wave: a transparent local taste model. No network, file I/O or audio analysis.
//! A star is a persistent positive signal; an explicit skip is a session-only negative.
//! Recent plays prevent repeats and space out artists. Discovery draws let unfamiliar
//! music through rather than indefinitely replaying artists with the most stars.
use crate::favorites::Favorites;
use crate::model::{Track, normalize_match_text, track_album_key};
use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

const HISTORY: usize = 32;

/// `recent` and `skips` contain track IDs, newest at the **back**. Only the latest
/// 32 of each matter. Current and explicitly skipped recordings are ineligible,
/// including alternate files. If nothing is eligible the wave stops rather than
/// replaying a reject. If every eligible track was heard, the oldest goes first.
pub fn recommend<'a>(
    tracks: &'a [Track],
    current: Option<&Track>,
    favorites: &Favorites,
    recent: &VecDeque<String>,
    skips: &VecDeque<String>,
    entropy: u64,
) -> Option<&'a Track> {
    select(
        tracks,
        current,
        |id| favorites.contains(id),
        recent,
        skips,
        entropy,
    )
}

#[derive(Hash, Eq, PartialEq, Ord, PartialOrd)]
enum Recording<'a> {
    Tags(String, String),
    Path(&'a Path),
}

fn useful_artist(s: &str) -> bool {
    !matches!(
        s,
        "" | "unknown" | "unknown artist" | "various artists" | "неизвестный исполнитель"
    )
}

fn key(t: &Track) -> Option<Recording<'_>> {
    let path = t.local_path()?;
    let artist = normalize_match_text(&t.artist);
    let title = normalize_match_text(&t.title);
    Some(
        if useful_artist(&artist) && !matches!(title.as_str(), "" | "unknown" | "unknown title") {
            Recording::Tags(artist, title)
        } else {
            Recording::Path(path)
        },
    )
}

#[derive(Default)]
struct Preferences {
    artists: HashMap<String, i32>,
    albums: HashMap<String, i32>,
    decades: HashMap<u32, i32>,
}

struct Tags {
    artist: String,
    album: Option<String>,
    decade: Option<u32>,
}

impl Tags {
    fn new(t: &Track) -> Self {
        let artist = normalize_match_text(&t.artist);
        let album = normalize_match_text(&t.album);
        let has_owner = useful_artist(&artist)
            || t.compilation
            || t.album_artist
                .as_deref()
                .is_some_and(|s| useful_artist(&normalize_match_text(s)));
        let album = (t
            .release_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
            || (has_owner && !matches!(album.as_str(), "" | "unknown" | "unknown album")))
        .then(|| track_album_key(t));
        Self {
            artist,
            album,
            decade: t.year.filter(|n| (1000..=9999).contains(n)).map(|n| n / 10),
        }
    }
}

impl Preferences {
    fn vote(&mut self, t: &Tags, dir: i32) {
        if useful_artist(&t.artist) {
            *self.artists.entry(t.artist.clone()).or_default() += dir;
        }
        if let Some(album) = &t.album {
            *self.albums.entry(album.clone()).or_default() += dir;
        }
        if let Some(y) = t.decade {
            *self.decades.entry(y).or_default() += dir;
        }
    }

    fn affinity(&self, t: &Tags) -> i32 {
        // Cap influence, so a huge album or repeated skip never defines the entire station.
        let artist = self
            .artists
            .get(&t.artist)
            .copied()
            .unwrap_or_default()
            .clamp(-3, 3);
        let album = t
            .album
            .as_ref()
            .and_then(|a| self.albums.get(a))
            .copied()
            .unwrap_or_default()
            .clamp(-3, 3);
        let decade = t
            .decade
            .and_then(|y| self.decades.get(&y))
            .copied()
            .unwrap_or_default()
            .clamp(-3, 3);
        30 * artist + 17 * album + 3 * decade
    }
}

fn hash<T: Hash>(entropy: u64, item: &T) -> u64 {
    // Fixed-key hasher for playlist ordering; unlike a HashMap iterator, this
    // produces the same draw after a library rescan in a different order.
    let mut h = DefaultHasher::new();
    entropy.hash(&mut h);
    item.hash(&mut h);
    h.finish()
}

struct Group<'a> {
    track: &'a Track,
    star: bool,
    age: Option<usize>,
    skip: bool,
    current: bool,
}

fn select<'a>(
    tracks: &'a [Track],
    current: Option<&Track>,
    liked: impl Fn(&str) -> bool,
    recent: &VecDeque<String>,
    skips: &VecDeque<String>,
    entropy: u64,
) -> Option<&'a Track> {
    let history = |ids: &VecDeque<String>| {
        let mut out = HashMap::new();
        for (age, id) in ids.iter().rev().take(HISTORY).enumerate() {
            out.entry(id.clone()).or_insert(age);
        }
        out
    };
    let recent = history(recent);
    let skips = history(skips);
    let current_key = current.and_then(key);
    // Canonicalize identical paths before merging equivalent artist/title tags.
    // Even inconsistent tags on two rows for one file must not add another ticket.
    let mut path_keys = HashMap::new();
    for t in tracks {
        if let (Some(path), Some(k)) = (t.local_path(), key(t)) {
            use std::collections::hash_map::Entry;
            match path_keys.entry(path) {
                Entry::Vacant(slot) => {
                    slot.insert(k);
                }
                Entry::Occupied(mut slot) if k < *slot.get() => {
                    slot.insert(k);
                }
                Entry::Occupied(_) => {}
            }
        }
    }
    let mut groups = HashMap::new();
    for t in tracks {
        let Some((path, k)) = t
            .local_path()
            .and_then(|p| path_keys.get(p).map(|k| (p, k)))
        else {
            continue;
        };
        let g = groups.entry(k).or_insert(Group {
            track: t,
            star: false,
            age: None,
            skip: false,
            current: false,
        });
        if (&t.id, t.local_path()) < (&g.track.id, g.track.local_path()) {
            g.track = t;
        }
        g.star |= liked(&t.id);
        if let Some(age) = recent.get(&t.id) {
            g.age = Some(g.age.map_or(*age, |a| a.min(*age)));
        }
        g.skip |= skips.contains_key(&t.id);
        g.current |= current.is_some_and(|c| c.id == t.id || c.local_path() == Some(path))
            || current_key.as_ref() == Some(k);
    }
    let mut taste = Preferences::default();
    let mut artist_recency = HashMap::<String, usize>::new();
    let rows: Vec<_> = groups
        .into_iter()
        .map(|(key, g)| {
            let tags = Tags::new(g.track);
            // One vote per recording, not one per encode or button press.
            if g.star {
                taste.vote(&tags, 1);
            }
            if g.skip {
                taste.vote(&tags, -2);
            }
            if useful_artist(&tags.artist) && (g.current || g.age.is_some()) {
                let age = if g.current {
                    0
                } else {
                    g.age.unwrap_or(HISTORY)
                };
                artist_recency
                    .entry(tags.artist.clone())
                    .and_modify(|a| *a = (*a).min(age))
                    .or_insert(age);
            }
            (key, g, tags)
        })
        .collect();
    let explore = hash(entropy, &"discovery").is_multiple_of(5);
    rows.into_iter()
        .filter(|(_, g, _)| !g.current && !g.skip)
        .max_by_key(|(key, g, t)| {
            let jitter = hash(entropy, key);
            let spacing = match artist_recency.get(&t.artist) {
                Some(0) => 16,
                Some(1) => 9,
                Some(2) => 4,
                _ => 0,
            };
            let taste_score = taste.affinity(t) + if g.star { 18 } else { 0 };
            // One in five draws ignores taste to allow exploration, keeping recency/spacing.
            let score = (jitter % 100) as i32 - spacing + if explore { 0 } else { taste_score };
            (g.age.unwrap_or(usize::MAX), score, jitter, Reverse(*key))
        })
        .map(|(_, g, _)| g.track)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TrackSource;

    fn cut(id: &str, artist: &str, album: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            source: TrackSource::Local { path: id.into() },
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            genre: None,
            album_artist: None,
            track_no: None,
            disc_no: None,
            year: None,
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            added_at: None,
            duration: 123.,
            sample_rate: None,
            bitrate: None,
            format: "FLAC".into(),
        }
    }

    fn pick(
        tracks: &[Track],
        current: Option<&Track>,
        likes: &[&str],
        recent: &[&str],
        skips: &[&str],
        seed: u64,
    ) -> Option<String> {
        let ids = |xs: &[&str]| xs.iter().map(|&s| s.to_owned()).collect();
        select(
            tracks,
            current,
            |id| likes.contains(&id),
            &ids(recent),
            &ids(skips),
            seed,
        )
        .map(|t| t.id.clone())
    }

    #[test]
    fn only_local_and_never_repeat_current_or_alternate_encode() {
        let a = cut("a", "Альфа", "Первый", "Начало");
        let alias = cut("b", "АЛЬФА", "Первый", "Начало!");
        let mut remote = cut("cloud", "Other", "", "Online");
        remote.source = TrackSource::Remote {
            service: "test".into(),
            id: "remote".into(),
            url: None,
        };
        let mut tracks = vec![a.clone(), alias, remote];
        assert_eq!(pick(&tracks, Some(&a), &[], &[], &[], 1), None);
        tracks.push(cut("c", "Новый", "", "Трек"));
        assert_eq!(
            pick(&tracks, Some(&a), &[], &[], &[], 1).as_deref(),
            Some("c")
        );
    }

    #[test]
    fn stars_influence_unstarred_neighbors_not_just_favorites() {
        let a = cut("seed", "Утро", "Свет", "Первый");
        let tracks = [
            a.clone(),
            cut("next", "Утро", "Свет", "Второй"),
            cut("other", "Шторм", "Ночь", "Третий"),
        ];
        let counts = |likes: &[&str]| {
            (0..256)
                .filter(|&s| {
                    pick(&tracks, None, likes, &["seed"], &[], s).as_deref() == Some("next")
                })
                .count()
        };
        assert!(counts(&["seed"]) > counts(&[]) + 35);
        assert!(counts(&["seed"]) < 256, "occasionally explore other music");
    }

    #[test]
    fn skips_penalize_artist_but_do_not_ban_forever() {
        let tracks = [
            cut("s", "A", "", "One"),
            cut("sib", "A", "", "Two"),
            cut("other", "B", "", "Three"),
        ];
        let counts = |skips: &[&str]| {
            (0..256)
                .filter(|&s| pick(&tracks, None, &[], &["s"], skips, s).as_deref() == Some("sib"))
                .count()
        };
        assert!(counts(&["s"]) + 25 < counts(&[]));
        for seed in 0..50 {
            assert_ne!(
                pick(&tracks, None, &[], &[], &["s"], seed).as_deref(),
                Some("s")
            );
        }
    }

    #[test]
    fn no_extra_raffle_ticket_for_duplicate_and_scan_order_is_irrelevant() {
        let a = cut("a", "A", "X", "One");
        let b = cut("b", "B", "Y", "Two");
        let c = cut("c", "C", "Z", "Three");
        let copy = cut("zz_copy", "a", "X", "ONE");
        let orig = [a.clone(), b.clone(), c.clone()];
        let perm = [c, copy, b, a];
        for seed in 0..64 {
            assert_eq!(
                pick(&orig, None, &[], &[], &[], seed),
                pick(&perm, None, &[], &[], &[], seed)
            );
        }
    }

    #[test]
    fn history_excludes_copies_and_prefers_oldest_when_everything_heard() {
        let tracks = [
            cut("a", "A", "", "One"),
            cut("z", "A", "", "One"),
            cut("b", "B", "", "Two"),
            cut("c", "C", "", "Three"),
        ];
        for seed in 0..32 {
            assert_eq!(
                pick(&tracks, None, &[], &["z", "b"], &[], seed).as_deref(),
                Some("c")
            );
            assert_eq!(
                pick(&tracks, None, &[], &["z", "b", "c"], &[], seed).as_deref(),
                Some("a")
            );
        }
    }

    #[test]
    fn metadata_poor_tracks_remain_distinct_and_one_track_can_start() {
        let tracks = [
            cut("a", "Unknown Artist", "Unknown Album", "01"),
            cut("b", "Unknown Artist", "Unknown Album", "01"),
        ];
        assert_eq!(
            recommend(
                &tracks[..1],
                None,
                &Favorites::default(),
                &VecDeque::new(),
                &VecDeque::new(),
                0
            )
            .map(|t| t.id.as_str()),
            Some("a")
        );
        assert_eq!(
            pick(&tracks, Some(&tracks[0]), &[], &[], &[], 1).as_deref(),
            Some("b")
        );
        assert_eq!(pick(&[], None, &[], &[], &[], 7), None);
    }
    #[test]
    fn same_file_is_not_replayed_even_with_inconsistent_scanner_rows() {
        let a = cut("a", "Первый", "X", "Название");
        let mut alias = cut("alias", "Другой", "Y", "Не то же имя");
        alias.source = a.source.clone();
        let other = cut("b", "B", "Z", "Песня");
        let tracks = [alias, other, a.clone()];
        for seed in 0..16 {
            assert_eq!(
                pick(&tracks, Some(&a), &[], &[], &[], seed).as_deref(),
                Some("b")
            );
            assert_eq!(
                pick(&tracks, None, &[], &[], &["alias"], seed).as_deref(),
                Some("b")
            );
        }
    }

    #[test]
    fn last_32_skips_are_session_only_and_rejects_do_not_loop() {
        let tracks = [cut("a", "A", "", "1")];
        assert_eq!(pick(&tracks, None, &[], &[], &["a"], 42), None);
        let mut skips = vec!["a"];
        skips.extend(["missing"; 32]);
        assert_eq!(
            pick(&tracks, None, &[], &[], &skips, 42).as_deref(),
            Some("a")
        );
    }
}
