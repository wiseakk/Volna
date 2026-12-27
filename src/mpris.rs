//! Optional Linux desktop media controls. Only the helper owns the session bus;
//! the app always owns playback and never waits on the helper while rendering.

use crate::app::App;
use crate::config::RepeatMode;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum Control {
    Next,
    Previous,
    PlayPause,
    Play,
    Pause,
    Stop,
    Seek { micros: i64 },
    SetPosition { id: String, micros: i64 },
    SetVolume { volume: f64 },
    SetShuffle { shuffle: bool },
    SetLoop { mode: RepeatMode },
}

#[derive(Serialize)]
struct Metadata {
    id: String,
    title: String,
    artist: String,
    album: String,
    length: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    art_url: Option<String>,
}

#[derive(Serialize)]
struct Snapshot {
    metadata: Option<Metadata>,
    #[serde(skip)]
    artwork: Option<Arc<Vec<u8>>>,
    status: &'static str,
    position: i64,
    can_play: bool,
    can_pause: bool,
    can_seek: bool,
    can_next: bool,
    can_previous: bool,
    volume: f64,
    shuffle: bool,
    repeat: RepeatMode,
}

pub(crate) fn track_id(app: &App) -> Option<String> {
    let mut hash = DefaultHasher::new();
    app.active_track()?.id.hash(&mut hash);
    app.current.hash(&mut hash);
    Some(format!(
        "/org/mpris/MediaPlayer2/track/{:016x}",
        hash.finish()
    ))
}

fn micros(seconds: f64) -> i64 {
    (seconds.max(0.0) * 1_000_000.0).round() as i64
}

fn media_text(value: &str) -> String {
    // MPRIS strings cannot contain NUL; bound size even for unusual file tags.
    value.chars().filter(|&ch| ch != '\0').take(128).collect()
}

impl Snapshot {
    fn from_app(app: &App) -> Self {
        let loaded = app.active && !app.ended && !app.awaiting_load && app.active_track().is_some();
        let track = app.active_track().filter(|_| loaded);
        let artwork = track.and_then(|track| {
            let (cover_id, bytes) = app.cover_bytes.as_ref()?;
            (cover_id == &track.id).then(|| Arc::clone(bytes))
        });
        let metadata = track.map(|track| Metadata {
            id: track_id(app).unwrap_or_default(),
            title: media_text(&track.title),
            artist: media_text(&track.artist),
            album: media_text(&track.album),
            length: micros(app.duration),
            art_url: None,
        });
        let (can_next, can_previous) = app.media_skip_capabilities();
        Self {
            metadata,
            artwork,
            status: if app.is_playing() {
                "Playing"
            } else if loaded {
                "Paused"
            } else {
                "Stopped"
            },
            position: if loaded { micros(app.position) } else { 0 },
            can_play: !app.queue.is_empty(),
            can_pause: loaded,
            can_seek: loaded && app.duration > 0.0,
            can_next,
            can_previous,
            volume: if app.muted {
                0.0
            } else {
                f64::from(app.volume) / 100.0
            },
            shuffle: app.shuffle,
            repeat: app.repeat,
        }
    }
}

const MAX_ART_BYTES: usize = 24 * 1024 * 1024;

#[derive(Default)]
struct ArtworkStore {
    dir: Option<PathBuf>,
    current: Option<ArtworkAttempt>,
    revision: u64,
}

struct ArtworkAttempt {
    track_id: String,
    // Pin the original allocation to compare by identity, not by walking
    // potentially megabytes of unchanged image data on each update.
    bytes: Arc<Vec<u8>>,
    saved: Option<(PathBuf, String)>,
}

impl ArtworkStore {
    fn sync(&mut self, track_id: Option<&str>, bytes: Option<Arc<Vec<u8>>>) -> Option<&str> {
        if self
            .current
            .as_ref()
            .is_some_and(|cover| Some(cover.track_id.as_str()) != track_id)
        {
            self.clear();
        }
        // Keep already-published art when the same track temporarily loses
        // its TUI cover slot. A different track cannot reuse it.
        if let (Some(track_id), Some(bytes)) = (track_id, bytes)
            && !self
                .current
                .as_ref()
                .is_some_and(|cover| Arc::ptr_eq(&cover.bytes, &bytes))
        {
            if let Some(cover) = &mut self.current
                && cover.bytes.as_slice() == bytes.as_slice()
            {
                // Relayout can reload identical art into a new allocation.
                // Compare at that transition only; keep the published URL.
                cover.bytes = bytes;
            } else {
                self.clear();
                let saved = self.save(&bytes);
                self.current = Some(ArtworkAttempt {
                    track_id: track_id.to_owned(),
                    bytes,
                    saved,
                });
            }
        }
        self.current
            .as_ref()?
            .saved
            .as_ref()
            .map(|(_, url)| url.as_str())
    }

    fn save(&mut self, bytes: &[u8]) -> Option<(PathBuf, String)> {
        if bytes.len() > MAX_ART_BYTES {
            return None;
        }
        let extension = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            "jpg"
        } else {
            return None;
        };
        if self.dir.is_none() {
            self.dir = create_art_dir();
        }
        self.revision = self.revision.wrapping_add(1);
        let path = self
            .dir
            .as_ref()?
            .join(format!("cover-{}.{extension}", self.revision));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path).ok()?;
        if file.write_all(bytes).is_err() {
            let _ = fs::remove_file(&path);
            return None;
        }
        drop(file);
        let url = file_url(&path);
        Some((path, url))
    }

    fn clear(&mut self) {
        if let Some((file, _)) = self.current.take().and_then(|cover| cover.saved) {
            let _ = fs::remove_file(file);
        }
    }
}

impl Drop for ArtworkStore {
    fn drop(&mut self) {
        self.clear();
        if let Some(dir) = self.dir.take() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn create_art_dir() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    for base in runtime
        .into_iter()
        .chain(std::iter::once(std::env::temp_dir()))
    {
        // Keep exported URI sizes below the helper's bounded frame size.
        if !base.is_absolute() || base.as_os_str().len() > 512 {
            continue;
        }
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        let dir = base.join(format!("volna-mpris-art-{}-{clock}", std::process::id()));
        // Atomic fresh directory: never use a preexisting file/symlink.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        if builder.create(&dir).is_ok() {
            return Some(dir);
        }
    }
    None
}

fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            url.push(char::from(byte));
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

pub struct Bridge {
    child: Child,
    snapshots: Option<SyncSender<Snapshot>>,
    writer: Option<JoinHandle<()>>,
    controls: Receiver<Control>,
    next_publish: Instant,
}

impl Bridge {
    /// Linux desktop sessions only. If Python/Gio or the session bus is
    /// missing, MPRIS is unavailable but playback is unaffected.
    pub fn start() -> Option<Self> {
        if !cfg!(target_os = "linux")
            || std::env::var_os("VOLNA_MPRIS").is_some_and(|value| value == "0")
            || !std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .is_ok_and(|value| value.starts_with("unix:"))
        {
            return None;
        }
        let mut child = Command::new("python3")
            .args(["-I", "-u", "-c", include_str!("mpris_service.py")])
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let (snapshots, updates) = mpsc::sync_channel::<Snapshot>(1);
        let (send_control, controls) = mpsc::sync_channel::<Control>(16);
        // Both pipes are touched only in these helpers. The renderer never
        // serializes, writes, reads, or waits on them.
        let mut stdin = child.stdin.take().expect("piped helper stdin");
        let stdout = child.stdout.take().expect("piped helper stdout");
        let writer = thread::Builder::new()
            .name("volna-mpris-out".into())
            .spawn(move || {
                let mut artwork = ArtworkStore::default();
                for mut snapshot in updates {
                    let track_id = snapshot.metadata.as_ref().map(|data| data.id.as_str());
                    let url = artwork
                        .sync(track_id, snapshot.artwork.take())
                        .map(str::to_owned);
                    if let Some(metadata) = &mut snapshot.metadata {
                        metadata.art_url = url;
                    }
                    let Ok(mut frame) = serde_json::to_vec(&snapshot) else {
                        continue;
                    };
                    frame.push(b'\n');
                    if stdin.write_all(&frame).is_err() {
                        break;
                    }
                }
            });
        let reader = thread::Builder::new()
            .name("volna-mpris-in".into())
            .spawn(move || {
                for frame in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(command) = serde_json::from_str::<Control>(&frame) {
                        let _ = send_control.try_send(command);
                    }
                }
            });
        if writer.is_err() || reader.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self {
            child,
            snapshots: Some(snapshots),
            writer: writer.ok(),
            controls,
            next_publish: Instant::now(),
        })
    }

    pub fn update(&mut self, app: &mut App, now: Instant) -> bool {
        for command in self.controls.try_iter().take(16) {
            app.handle_media_control(command);
        }
        if now >= self.next_publish {
            // Reap a missing/unavailable helper without waiting or generating
            // more frames for it. It is not relaunched during this run.
            if !matches!(self.child.try_wait(), Ok(None)) {
                return false;
            }
            self.next_publish = now + Duration::from_millis(200);
            if let Some(snapshots) = &self.snapshots {
                let _ = snapshots.try_send(Snapshot::from_app(app));
            }
        }
        true
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.snapshots.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Wait for the publisher to remove its private artwork files.
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
