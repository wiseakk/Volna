//! Application state, event handling and playback coordination.

use crate::catalog::{self, Browser};
use crate::config::*;
use crate::cover::{
    CoverEvent, CoverImage, CoverRequest, Palette, detect_kitty_support, kitty_delete_sequence,
    kitty_placement_sequences, spawn_cover_decode, spawn_cover_load,
};
use crate::favorites::Favorites;
use crate::library::{Library, ScanEvent, load_cached_tracks, spawn_scan};
use crate::lyrics::{LyricLoad, Lyrics, LyricsEvent};
use crate::mix::{MixEntry, known_recording, make_mix, make_random_mix};
use crate::model::{Track, TrackSource};
use crate::player::{DefaultResolver, FadeDirection, MediaResolver, Player, PlayerEvent};
use crate::soulseek::{self, BatchProgress, SearchResult, managed};
use crate::terminal::CellSize;
use crate::transfers::{Job, Transfers};
use crate::util::{compress_home, expand_tilde};
use crate::visualizer::VisualizerHandle;
#[cfg(not(feature = "soulseek-edition"))]
use crate::yandex;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const KITTY_IMAGE_ID: u32 = 7331;

/// Alias a ЙЦУКЕН command to the US key at the same physical position.
/// Text fields keep the original codepoint; this is for commands only.
fn russian_command_alias(key: KeyEvent) -> Option<KeyCode> {
    let KeyCode::Char(c) = key.code else {
        return None;
    };
    if key
        .modifiers
        .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    const RU: &str = "ёйцукенгшщзхъфывапролджэячсмитьбю";
    const US: &[u8; 33] = b"`qwertyuiop[]asdfghjkl;'zxcvbnm,.";
    const US_SHIFTED: &[u8; 33] = b"~QWERTYUIOP{}ASDFGHJKL:\"ZXCVBNM<>";
    let lower = c.to_lowercase().next()?;
    let slot = RU.chars().position(|ru| ru == lower)?;
    let table = if c.is_uppercase() || key.modifiers.contains(KeyModifiers::SHIFT) {
        US_SHIFTED
    } else {
        US
    };
    Some(KeyCode::Char(char::from(table[slot])))
}

#[derive(Debug)]
pub enum AppEvent {
    Input(Event),
    Player(PlayerEvent),
    Deck {
        generation: u64,
        event: PlayerEvent,
    },
    Scan(ScanEvent),
    Cover(CoverEvent),
    Lyrics(LyricsEvent),
    Catalog(u64, Result<catalog::Page, &'static str>),
    Imported(Result<&'static str, &'static str>),
    /// Bytes received so far for the running native Yandex download.
    #[cfg(not(feature = "soulseek-edition"))]
    YandexProgress(String, u64),
    #[cfg(not(feature = "soulseek-edition"))]
    YandexDownloaded(Result<String, &'static str>),
    Exported(Result<String, &'static str>),
    Soulseek(SearchResult),
    SoulseekLogin(managed::LoginResult),
    SoulseekDownload(DownloadUpdate),
    /// Smoothed spectrum bands plus the capture worker's monotonic emission
    /// instant (`None` for synthetic events in tests), used by the
    /// `VOLNA_VIS_TIMING` live-latency measurement.
    Audio(Vec<f32>, Option<Instant>),
    CapturedAudio(u64, Vec<f32>, Instant),
}

/// One step of a download worker: queued, moving through slskd, or broken.
#[derive(Clone, Debug)]
pub enum DownloadUpdate {
    Queued {
        batch: String,
        refused: usize,
    },
    Progress {
        batch: String,
        progress: BatchProgress,
    },
    Failed {
        batch: Option<String>,
        message: &'static str,
    },
}

/// Aggregate state of the download Volna is tracking, shown in the search modal.
#[derive(Clone, Debug)]
pub struct SoulseekDownload {
    pub batch: String,
    /// Files slskd refused to queue (already queued, locked or errored).
    pub refused: usize,
    pub progress: Option<BatchProgress>,
    pub finished: bool,
    pub error: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub enum LyricsState {
    Idle,
    Loading,
    Found(Lyrics),
    NotFound,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Tracks,
    Albums,
    Artists,
    Queue,
    Settings,
}

impl View {
    pub const ALL: [View; 5] = [
        View::Tracks,
        View::Albums,
        View::Artists,
        View::Queue,
        View::Settings,
    ];

    pub fn title(self) -> &'static str {
        match self {
            View::Tracks => "Tracks",
            View::Albums => "Albums",
            View::Artists => "Artists",
            View::Queue => "Queue",
            View::Settings => "Settings",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            View::Tracks => "♪",
            View::Albums => "▦",
            View::Artists => "★",
            View::Queue => "≡",
            View::Settings => "⚙",
        }
    }

    pub fn key(self) -> char {
        match self {
            View::Tracks => '1',
            View::Albums => '2',
            View::Artists => '3',
            View::Queue => '4',
            View::Settings => '5',
        }
    }

    pub fn index(self) -> usize {
        match self {
            View::Tracks => 0,
            View::Albums => 1,
            View::Artists => 2,
            View::Queue => 3,
            View::Settings => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    Tracks,
    Albums,
    Artists,
    Queue,
    Settings,
    Detail,
}

impl ListKind {
    pub fn index(self) -> usize {
        match self {
            ListKind::Tracks => 0,
            ListKind::Albums => 1,
            ListKind::Artists => 2,
            ListKind::Queue => 3,
            ListKind::Settings => 4,
            ListKind::Detail => 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detail {
    Album(String),
    Artist(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modal {
    Help {
        scroll: usize,
    },
    AddFolder {
        input: String,
    },
    Transfers(usize),
    Catalog(Browser),
    SoulseekLogin {
        credentials: managed::Credentials,
        secret_field: bool,
        remember: bool,
        waiting: bool,
        error: Option<&'static str>,
    },
    Soulseek {
        query: String,
        waiting: bool,
        response: Option<SearchResult>,
        scroll: usize,
        /// Index of the result the download keys act on.
        selected: usize,
        /// FLAC-only results list; Ctrl+F toggles the full audio whitelist.
        flac_only: bool,
        /// Result order; Ctrl+S cycles speed → size → name.
        sort: soulseek::SortMode,
        /// Tracks or Albums list; Ctrl+T switches tabs.
        tab: soulseek::SearchTab,
    },
    /// Path input for the Soulseek download folder setting.
    SoulseekDir {
        input: String,
    },
    CrateMix {
        seed_id: Option<String>,
        entropy: u64,
        seed_title: String,
        seed_artist: String,
        entries: Vec<MixEntry>,
        spin: u32,
        scroll: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsRow {
    Theme,
    CoverMode,
    CoverSize,
    Sidebar,
    SidebarWidth,
    RightPanel,
    RightPanelWidth,
    Columns,
    Crossfade,
    Visualizer,
    VisualizerFps,
    Fps,
    Density,
    MiniMode,
    Online,
    Mouse,
    Folder(usize),
    AddFolder,
    Rescan,
    SoulseekDir,
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragTarget {
    Scrollbar {
        target: ScrollbarTarget,
        grip: u16,
        last_y: u16,
    },
    Progress {
        last_x: u16,
    },
    Volume,
}

/// Which visual row model the current list scrollbar follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarTarget {
    List(ListKind),
    AlbumGrid,
    DiscDetail,
}

impl ScrollbarTarget {
    fn list_kind(self) -> ListKind {
        match self {
            Self::List(kind) => kind,
            Self::AlbumGrid => ListKind::Albums,
            Self::DiscDetail => ListKind::Detail,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ScrollbarHit {
    pub rect: Rect,
    pub target: ScrollbarTarget,
    pub total: usize,
    pub visible: usize,
    /// A track's displayed row index, including any preceding disc headings.
    pub track_rows: Vec<usize>,
}

impl ScrollbarHit {
    pub fn list(rect: Rect, kind: ListKind, total: usize) -> Self {
        Self {
            rect,
            target: ScrollbarTarget::List(kind),
            total,
            visible: usize::from(rect.height),
            track_rows: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub until: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListCursor {
    pub selected: usize,
    pub offset: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ScanStatus {
    pub scanning: bool,
    pub total: usize,
    pub scanned: usize,
}

#[derive(Clone, Debug, Default)]
pub struct FilterCache {
    pub dirty: bool,
    pub tracks: Vec<usize>,
    pub albums: Vec<usize>,
    pub artists: Vec<usize>,
    pub detail: Vec<usize>,
}

/// Positions of the timed lyric rows actually visible in the last frame.
#[derive(Clone, Debug)]
pub(crate) struct FocusLyricHits {
    pub track_id: String,
    pub rows: Vec<(Rect, f64)>,
}

#[derive(Clone, Debug, Default)]
pub struct HitAreas {
    pub sidebar_items: Vec<(Rect, View)>,
    pub tab_items: Vec<(Rect, View)>,
    pub back_button: Option<Rect>,
    pub search_box: Option<Rect>,
    /// Sort control pill in the Tracks list header (click cycles the key).
    pub sort_control: Option<Rect>,
    pub favorites_control: Option<Rect>,
    /// Direction half of the sort pill (click flips ↑/↓ only, key stays).
    pub sort_direction: Option<Rect>,
    /// Album view (grid/list) selector pill in the Albums list header.
    pub album_view_control: Option<Rect>,
    /// Collapse/expand arrow on the sidebar boundary.
    pub sidebar_toggle: Option<Rect>,
    /// Visible Soulseek entry: the sidebar row (wide screens) or the
    /// tab-strip item (narrow screens). Clicking it opens the search or the
    /// sign-in modal.
    pub soulseek_entry: Option<Rect>,
    pub list: Option<Rect>,
    pub(crate) scrollbar: Option<ScrollbarHit>,
    pub(crate) focus_lyrics: Option<FocusLyricHits>,
    pub(crate) focus_plain_area: Option<Rect>,
    pub progress_bar: Option<Rect>,
    pub volume_bar: Option<Rect>,
    pub play_button: Option<Rect>,
    pub prev_button: Option<Rect>,
    pub next_button: Option<Rect>,
    pub repeat_button: Option<Rect>,
    pub shuffle_button: Option<Rect>,
    pub mute_button: Option<Rect>,
    pub cover: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverTarget {
    pub track_id: String,
    pub cols: u16,
    pub rows: u16,
    pub cell: CellSize,
}

#[derive(Clone, Debug)]
pub struct PlacedCover {
    pub target: CoverTarget,
    pub x: u16,
    pub y: u16,
}

/// A decoded album-grid cover is cached per album and pixel/cell geometry so
/// resizing only requires re-decoding from the cached image bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AlbumCoverTarget {
    pub album_key: String,
    pub cols: u16,
    pub rows: u16,
    pub cell: CellSize,
}

/// One visible album-grid tile that should display artwork.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumGridCover {
    pub album_key: String,
    pub target: AlbumCoverTarget,
    pub rect: Rect,
}

const CROSSFADE_PRELOAD_LEAD: f64 = 2.0;
const CROSSFADE_START_TOLERANCE: f64 = 0.5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FadePhase {
    Loading,
    Ready,
    Starting,
    Mixing,
}

struct IncomingDeck {
    player: Player,
    generation: u64,
    index: usize,
    track_id: String,
    phase: FadePhase,
    position: f64,
    duration: f64,
}

#[derive(Clone, Debug)]
pub struct PlacedAlbumCover {
    pub image_id: u32,
    pub target: AlbumCoverTarget,
    pub x: u16,
    pub y: u16,
}

// Only schedule visible tiles. Each completion wakes the frame loop to
// schedule the next batch without queuing work for pages already scrolled past.
const MAX_ALBUM_LOADS: usize = 6;
const ALBUM_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Publishes whether Kitty cover art can be used for the given config.
pub fn kitty_enabled_for(config: &Config) -> bool {
    match config.cover_mode {
        CoverMode::Off => false,
        CoverMode::Kitty => true,
        CoverMode::Auto => detect_kitty_support(CoverMode::Auto),
    }
}

/// Appends a player failure to the diagnostics log beside the config so the
/// reason survives the toast and stays available after the fact. Writing
/// the log must never interfere with playback, so failures are ignored.
fn append_error_log(config_dir: &std::path::Path, message: &str) {
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = config_dir.join("volna-error.log");
    // A fresh profile may not have the config folder yet; the diagnostics
    // must not depend on the first state save having run.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{secs} {message}");
    }
}

fn shuffle_indices(slice: &mut [usize], state: &mut u64) {
    let len = slice.len();
    if len < 2 {
        return;
    }
    for i in (1..len).rev() {
        let j = (next_rand(state) % (i as u64 + 1)) as usize;
        slice.swap(i, j);
    }
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    if x == 0 {
        x = 0x9E37_79B9_7F4A_7C15;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn cycle_preset(presets: &[u16], current: u16, step: i32) -> u16 {
    if presets.is_empty() {
        return current;
    }
    let idx = presets
        .iter()
        .position(|p| *p == current)
        .unwrap_or_else(|| presets.iter().position(|p| *p >= current).unwrap_or(0))
        as i32;
    let len = presets.len() as i32;
    let next = (idx + step).rem_euclid(len) as usize;
    presets[next]
}

fn seed_rng() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678);
    nanos ^ ((u64::from(std::process::id())) << 32) ^ 0xA5A5_5A5A_1234_5678
}

/// Accumulated app-side state for the `VOLNA_VIS_TIMING` live-latency
/// measurement: receive interval since the previous audio event, plus a
/// periodic summary of how old the displayed bands are at frame time (the
/// analysis→draw stage). Inert unless the env var opens a log file.
struct VisTimingLog {
    file: std::fs::File,
    last_recv: Option<Instant>,
    draw_frames: u64,
    draw_age_sum_us: u64,
    draw_age_max_us: u64,
    last_draw_summary: Instant,
}

const SEEK_TIMEOUT: Duration = Duration::from_millis(750);

/// How long a started track may stay silent before Volna reports the load as
/// failed. mpv emits `end-file` promptly for missing or corrupt local files,
/// but an unreachable remote stream can produce no event at all; without this
/// watchdog the UI would show "Loading" forever. The watchdog only reports
/// and unblocks the interface: a late `file-loaded` still resumes playback.
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

struct InFlightSeek {
    id: u64,
    target: f64,
    fallback: f64,
    deadline: Instant,
    /// Overwrite a scrub burst instead of queueing obsolete exact seeks.
    queued: Option<f64>,
}

pub struct App {
    pub paths: Paths,
    pub config: Config,
    pub session_dirs: Option<Vec<PathBuf>>,
    pub theme: Theme,
    pub library: Library,
    pub view: View,
    pub detail: Option<Detail>,
    pub search: String,
    pub favorites: Favorites,
    pub favorites_only: bool,
    pub radio_enabled: bool,
    radio_anchor: Option<(usize, String)>,
    radio_recent: VecDeque<String>,
    radio_skips: VecDeque<String>,
    radio_roll: u64,
    pub search_focused: bool,
    pub cursors: [ListCursor; 6],
    pub queue: Vec<Track>,
    pub current: Option<usize>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub shuffle_order: Vec<usize>,
    pub active: bool,
    pub paused: bool,
    pub ended: bool,
    pub awaiting_load: bool,
    /// Deadline of the current `awaiting_load`; set only by `start_current`.
    load_deadline: Option<Instant>,
    pub pending_seek: Option<f64>,
    in_flight_seek: Option<InFlightSeek>,
    next_seek_id: u64,
    pub position: f64,
    pub duration: f64,
    pub volume: u8,
    pub muted: bool,
    pub mpv_error: Option<String>,
    pub scan: ScanStatus,
    pub modal: Option<Modal>,
    pub transfers: Transfers,
    catalog_request: u64,
    catalog_exporting: bool,
    soulseek_busy: bool,
    /// Read by the sidebar/tab entry to show the connection dot.
    pub(crate) soulseek_session: Option<std::sync::Arc<managed::Session>>,
    soulseek_login_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Download the current search modal shows progress for, if any.
    pub soulseek_download: Option<SoulseekDownload>,
    /// A download worker is running; slskd accepts one batch at a time.
    soulseek_download_busy: bool,
    pub toast: Option<Toast>,
    pub tick: u64,
    pub should_quit: bool,
    pub kitty_active: bool,
    pub cell_size: CellSize,
    pub cover_target: Option<CoverTarget>,
    pub cover_image: Option<CoverImage>,
    pub cover_attempted: Option<CoverTarget>,
    active_cover_pending: HashSet<String>,
    pub cover_bytes: Option<(String, std::sync::Arc<Vec<u8>>)>,
    pub cover_palette: Palette,
    pub cover_rect: Option<Rect>,
    pub cover_placed: Option<PlacedCover>,
    pub kitty_pre_out: String,
    /// Visible album-grid covers recorded by layout/draw, in row-major order.
    pub album_grid_slots: Vec<AlbumGridCover>,
    /// Artwork header slot for the open album detail screen, if visible.
    pub album_detail_slot: Option<AlbumGridCover>,
    /// Album cover bytes decoded into pixels, keyed by album identity.
    pub album_cover_bytes: HashMap<String, std::sync::Arc<Vec<u8>>>,
    /// Decoded album cover images, keyed by album + geometry.
    pub album_cover_images: HashMap<AlbumCoverTarget, CoverImage>,
    /// Outstanding grid cover requests: synthetic id -> target.
    album_cover_requests: HashMap<String, AlbumCoverTarget>,
    /// One outstanding request per album, even while the layout changes.
    album_cover_pending: HashMap<String, String>,
    next_album_request: u64,
    /// Albums with no usable cover in this session (until rescanned/online toggled).
    album_cover_missing: HashSet<String>,
    /// Currently displayed Kitty images in the album grid, keyed by album.
    album_grid_placed: HashMap<String, PlacedAlbumCover>,
    /// Stable Kitty image ids assigned to album tiles.
    album_cover_image_ids: HashMap<String, u32>,
    next_album_kitty_id: u32,
    pub hits: HitAreas,
    pub last_list_rows: usize,
    pub drag: Option<DragTarget>,
    pub filtered: FilterCache,
    pub player: Player,
    player_generation: u64,
    next_player_generation: u64,
    incoming_deck: Option<IncomingDeck>,
    retiring_player: Option<Player>,
    crossfade_failed: bool,
    pub tx: Sender<AppEvent>,
    pub pending_restore: Option<PersistedState>,
    pub pending_scan_force: Option<bool>,
    pub state_dirty: bool,
    pub last_state_save: Instant,
    pub last_tick: Instant,
    animation_start: Instant,
    pub(crate) row_wave_phase: usize,
    pub rng_state: u64,
    pub redraw_requested: bool,
    pub focus_mode: bool,
    pub lyrics: LyricsState,
    lyric_seek_anchor: Option<f64>,
    pub(crate) plain_lyric_offset: usize,
    pub lyrics_track_id: Option<String>,
    pub lyrics_attempted_id: Option<String>,
    pub visualizer_bands: Vec<f32>,
    crate_rng: u64,
    crate_autoplay: bool,
    pub visualizer_symbol_phase: u64,
    pub visualizer_handle: Option<VisualizerHandle>,
    visualizer_epoch: u64,
    #[cfg(target_os = "windows")]
    visualizer_file: Option<crate::visualizer_file::FileSpectrumWorker>,
    #[cfg(target_os = "macos")]
    visualizer_retries: u8,
    #[cfg(target_os = "macos")]
    visualizer_retry_after: Option<Instant>,
    visualizer_requested: bool,
    /// Set once the Windows/macOS capture setup has failed, so the toast
    /// explaining the idle spectrum appears at most one time per run.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    visualizer_unavailable_notified: bool,
    pub last_visualizer_update: Instant,
    vis_timing: Option<VisTimingLog>,
    pub album_grid_cols: usize,
    pub album_grid_tile_w: u16,
    pub album_grid_tile_h: u16,
    pub album_grid_offset_row: usize,
    pub album_detail_scroll: usize,
    pub detail_hit_rows: Vec<Option<usize>>,
}

impl App {
    pub fn new(
        paths: Paths,
        config: Config,
        initial_dirs: Option<Vec<PathBuf>>,
        force_rescan: bool,
        tx: Sender<AppEvent>,
    ) -> Self {
        let session_dirs = initial_dirs.map(|dirs| {
            dirs.into_iter()
                .map(|dir| {
                    if dir.is_absolute() {
                        dir
                    } else {
                        std::env::current_dir()
                            .map(|cwd| cwd.join(&dir))
                            .unwrap_or(dir)
                    }
                })
                .collect::<Vec<_>>()
        });
        let theme = Theme::resolve(&config.theme, &config.colors);
        let kitty_active = kitty_enabled_for(&config);
        let (state, state_warning) = PersistedState::load(&paths.state_file());
        let favorites_result = Favorites::load(&paths.config_dir.join("favorites.json"));
        let favorites_warning = favorites_result.is_err();
        let favorites = favorites_result.unwrap_or_default();
        let cached_tracks = load_cached_tracks(&paths.cache_file());
        let mut library = Library::with_sort(cached_tracks, config.sort_key, config.sort_desc);
        library.sort_albums(config.album_sort_key, config.album_sort_desc);
        let volume = state.volume.min(100);
        let muted = state.muted;
        let repeat = state.repeat;
        let shuffle = state.shuffle;
        let player_tx = tx.clone();
        let player = Player::spawn(volume, muted, move |event| {
            let _ = player_tx.send(AppEvent::Deck {
                generation: 0,
                event,
            });
        });
        let now = Instant::now();
        let mut app = Self {
            paths,
            config,
            session_dirs,
            theme,
            library,
            view: View::Tracks,
            detail: None,
            search: String::new(),
            favorites,
            favorites_only: false,
            radio_enabled: false,
            radio_anchor: None,
            radio_recent: VecDeque::new(),
            radio_skips: VecDeque::new(),
            radio_roll: seed_rng(),
            search_focused: false,
            cursors: [ListCursor::default(); 6],
            queue: Vec::new(),
            current: None,
            shuffle,
            repeat,
            shuffle_order: Vec::new(),
            active: false,
            paused: true,
            ended: false,
            awaiting_load: false,
            load_deadline: None,
            pending_seek: None,
            in_flight_seek: None,
            next_seek_id: 1,
            position: 0.0,
            duration: 0.0,
            volume,
            muted,
            mpv_error: None,
            scan: ScanStatus::default(),
            modal: None,
            transfers: Transfers::default(),
            catalog_request: 0,
            catalog_exporting: false,
            soulseek_busy: false,
            soulseek_session: None,
            soulseek_login_cancel: None,
            soulseek_download: None,
            soulseek_download_busy: false,
            toast: None,
            tick: 0,
            should_quit: false,
            kitty_active,
            cell_size: CellSize::default(),
            cover_target: None,
            cover_image: None,
            cover_attempted: None,
            active_cover_pending: HashSet::new(),
            cover_bytes: None,
            cover_palette: Vec::new(),
            cover_rect: None,
            cover_placed: None,
            kitty_pre_out: String::new(),
            album_grid_slots: Vec::new(),
            album_detail_slot: None,
            album_cover_bytes: HashMap::new(),
            album_cover_images: HashMap::new(),
            album_cover_requests: HashMap::new(),
            album_cover_pending: HashMap::new(),
            next_album_request: 0,
            album_cover_missing: HashSet::new(),
            album_grid_placed: HashMap::new(),
            album_cover_image_ids: HashMap::new(),
            next_album_kitty_id: KITTY_IMAGE_ID.saturating_add(1),
            hits: HitAreas::default(),
            last_list_rows: 10,
            drag: None,
            filtered: FilterCache {
                dirty: true,
                ..FilterCache::default()
            },
            player,
            player_generation: 0,
            next_player_generation: 1,
            incoming_deck: None,
            retiring_player: None,
            crossfade_failed: false,
            tx,
            pending_restore: None,
            pending_scan_force: None,
            state_dirty: false,
            last_state_save: now,
            last_tick: now,
            animation_start: now,
            row_wave_phase: 0,
            rng_state: seed_rng(),
            redraw_requested: false,
            focus_mode: false,
            lyrics: LyricsState::Idle,
            lyric_seek_anchor: None,
            plain_lyric_offset: 0,
            lyrics_track_id: None,
            lyrics_attempted_id: None,
            visualizer_bands: Vec::new(),
            crate_autoplay: false,
            crate_rng: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64)
                ^ u64::from(std::process::id()),
            visualizer_symbol_phase: 0,
            visualizer_handle: None,
            visualizer_epoch: 0,
            #[cfg(target_os = "windows")]
            visualizer_file: None,
            #[cfg(target_os = "macos")]
            visualizer_retries: 0,
            #[cfg(target_os = "macos")]
            visualizer_retry_after: None,
            visualizer_requested: false,
            visualizer_unavailable_notified: false,
            last_visualizer_update: now,
            vis_timing: crate::visualizer::open_timing_log().map(|file| VisTimingLog {
                file,
                last_recv: None,
                draw_frames: 0,
                draw_age_sum_us: 0,
                draw_age_max_us: 0,
                last_draw_summary: now,
            }),
            album_grid_cols: 0,
            album_grid_tile_w: 0,
            album_grid_tile_h: 0,
            album_grid_offset_row: 0,
            album_detail_scroll: 0,
            detail_hit_rows: Vec::new(),
        };
        // Defer the restore when the queue references tracks the cache does
        // not know yet (e.g. the cache was removed or is stale); the initial
        // scan reconciles the library and `pending_restore` is applied once
        // it has finished. Committing a partially mapped queue would drop
        // entries the scan is about to find.
        let known: HashSet<&str> = app
            .library
            .tracks
            .iter()
            .map(|track| track.id.as_str())
            .collect();
        let fully_known = state.queue.iter().all(|id| known.contains(id.as_str()));
        if !state.queue.is_empty() && !fully_known {
            app.pending_restore = Some(state);
            app.queue.clear();
            app.current = None;
            app.position = 0.0;
            app.duration = 0.0;
            app.active = false;
            app.paused = true;
        } else {
            let _ = app.restore_queue_from_state(&state, true);
        }
        let _ = app.start_scan(force_rescan);
        if let Some(warning) = state_warning {
            app.toast_warn(warning);
        } else if favorites_warning {
            app.toast_warn("Could not read favorites; original file left untouched");
        }
        app
    }

    // ---------------------------------------------------------------- toasts

    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>, secs: f64) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            until: Instant::now() + Duration::from_secs_f64(secs),
        });
    }

    pub fn toast_info(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Info, text, 2.5);
    }

    pub fn toast_success(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Success, text, 2.5);
    }

    pub fn toast_warn(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Warn, text, 4.0);
    }

    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.toast(ToastKind::Error, text, 5.0);
    }

    // --------------------------------------------------------------- queries

    pub fn active_track(&self) -> Option<&Track> {
        self.current.and_then(|idx| self.queue.get(idx))
    }

    pub fn is_playing(&self) -> bool {
        self.active && !self.paused && !self.ended && !self.awaiting_load
    }

    pub fn active_list(&self) -> Option<ListKind> {
        if self.detail.is_some() {
            return Some(ListKind::Detail);
        }
        match self.view {
            View::Tracks => Some(ListKind::Tracks),
            View::Albums => Some(ListKind::Albums),
            View::Artists => Some(ListKind::Artists),
            View::Queue => Some(ListKind::Queue),
            View::Settings => Some(ListKind::Settings),
        }
    }

    pub fn list_len(&self, kind: ListKind) -> usize {
        match kind {
            ListKind::Tracks => self.filtered.tracks.len(),
            ListKind::Albums => self.filtered.albums.len(),
            ListKind::Artists => self.filtered.artists.len(),
            ListKind::Queue => self.queue.len(),
            ListKind::Settings => self.settings_rows().len(),
            ListKind::Detail => self.filtered.detail.len(),
        }
    }

    pub fn cursor(&self, kind: ListKind) -> &ListCursor {
        &self.cursors[kind.index()]
    }

    pub fn cursor_mut(&mut self, kind: ListKind) -> &mut ListCursor {
        &mut self.cursors[kind.index()]
    }

    pub fn selected(&self, kind: ListKind) -> usize {
        self.cursors[kind.index()].selected
    }

    pub fn search_available(&self) -> bool {
        self.detail.is_some() || matches!(self.view, View::Tracks | View::Albums | View::Artists)
    }

    /// Music folders in effect for this session: CLI overrides win over config.
    pub fn effective_music_dirs(&self) -> Vec<PathBuf> {
        match &self.session_dirs {
            Some(dirs) => dirs.clone(),
            None => self.config.expanded_music_dirs(),
        }
    }

    pub fn settings_rows(&self) -> Vec<SettingsRow> {
        let mut rows = vec![
            SettingsRow::Theme,
            SettingsRow::CoverMode,
            SettingsRow::CoverSize,
            SettingsRow::Sidebar,
            SettingsRow::SidebarWidth,
            SettingsRow::RightPanel,
            SettingsRow::RightPanelWidth,
            SettingsRow::Columns,
            SettingsRow::Crossfade,
            SettingsRow::Visualizer,
            SettingsRow::VisualizerFps,
            SettingsRow::Fps,
            SettingsRow::Density,
            SettingsRow::MiniMode,
            SettingsRow::Online,
            SettingsRow::Mouse,
        ];
        for idx in 0..self.effective_music_dirs().len() {
            rows.push(SettingsRow::Folder(idx));
        }
        rows.push(SettingsRow::AddFolder);
        rows.push(SettingsRow::Rescan);
        rows.push(SettingsRow::SoulseekDir);
        rows.push(SettingsRow::Help);
        rows
    }

    pub fn detail_indices(&self) -> Vec<usize> {
        self.filtered.detail.clone()
    }

    /// Indices of the tracks that Enter would start playing in the active list.
    fn list_tracks_to_play(&self) -> Option<(Vec<Track>, usize)> {
        let kind = self.active_list()?;
        match kind {
            ListKind::Tracks | ListKind::Detail => {
                let indices = if kind == ListKind::Tracks {
                    &self.filtered.tracks
                } else {
                    &self.filtered.detail
                };
                let sel = self
                    .cursor(kind)
                    .selected
                    .min(indices.len().saturating_sub(1));
                if indices.is_empty() {
                    return None;
                }
                let tracks: Vec<Track> = indices
                    .iter()
                    .filter_map(|&i| self.library.tracks.get(i).cloned())
                    .collect();
                let start = sel.min(tracks.len().saturating_sub(1));
                Some((tracks, start))
            }
            _ => None,
        }
    }

    // --------------------------------------------------------------- filters

    pub fn prepare_lists(&mut self) {
        if self.detail.is_some() && !matches!(self.view, View::Albums | View::Artists) {
            self.detail = None;
            self.filtered.dirty = true;
        }
        if self.filtered.dirty {
            self.refresh_filters();
        }
        self.clamp_cursors();
    }

    fn refresh_filters(&mut self) {
        self.filtered.tracks = self.library.filter_tracks(&self.search);
        if self.favorites_only {
            self.filtered.tracks.retain(|&index| {
                self.library
                    .tracks
                    .get(index)
                    .is_some_and(|track| self.favorites.contains(&track.id))
            });
        }
        self.filtered.albums = self.library.filter_albums(&self.search);
        self.filtered.artists = self.library.filter_artists(&self.search);
        self.filtered.detail = match self.detail.clone() {
            Some(Detail::Album(key)) => self
                .library
                .find_album(&key)
                .map(|idx| self.library.album_tracks(idx, &self.search))
                .unwrap_or_default(),
            Some(Detail::Artist(name)) => self
                .library
                .find_artist(&name)
                .map(|idx| self.library.artist_tracks(idx, &self.search))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.filtered.dirty = false;
    }

    fn clamp_cursors(&mut self) {
        let lens = [
            self.filtered.tracks.len(),
            self.filtered.albums.len(),
            self.filtered.artists.len(),
            self.queue.len(),
            self.settings_rows().len(),
            self.filtered.detail.len(),
        ];
        for (cursor, len) in self.cursors.iter_mut().zip(lens) {
            if len == 0 {
                cursor.selected = 0;
                cursor.offset = 0;
            } else {
                cursor.selected = cursor.selected.min(len - 1);
                cursor.offset = cursor.offset.min(cursor.selected);
            }
        }
    }

    fn on_search_changed(&mut self) {
        self.filtered.dirty = true;
        for kind in [
            ListKind::Tracks,
            ListKind::Albums,
            ListKind::Artists,
            ListKind::Detail,
        ] {
            let cursor = self.cursor_mut(kind);
            cursor.selected = 0;
            cursor.offset = 0;
        }
        self.reset_detail_scroll();
    }

    // ---------------------------------------------------------------- events

    pub fn handle_event(&mut self, event: AppEvent) {
        match event {
            // These streams request a frame only when their samples are accepted.
            AppEvent::Audio(bands, stamp) => {
                return self.handle_audio_event(bands, stamp, Instant::now());
            }
            AppEvent::CapturedAudio(epoch, bands, stamp) => {
                if epoch == self.visualizer_epoch {
                    self.handle_audio_event(bands, Some(stamp), Instant::now());
                }
                return;
            }
            AppEvent::Lyrics(event) => return self.handle_lyrics_event(event),
            AppEvent::Input(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::Moved => return,
            AppEvent::Input(Event::Key(key)) if key.kind == KeyEventKind::Release => return,
            AppEvent::Input(input) => {
                if matches!(input, Event::Key(_) | Event::Mouse(_)) {
                    self.prepare_lists();
                }
                self.handle_input(input);
            }
            AppEvent::Deck { generation, event } => {
                if generation == self.player_generation {
                    // With crossfade active, mpv's volume property reflects
                    // the physical (master × gain) level, not the user knob.
                    if self.crossfade_length().is_none() || !matches!(event, PlayerEvent::Volume(_))
                    {
                        self.handle_event(AppEvent::Player(event));
                    }
                } else {
                    self.handle_incoming_deck(generation, event);
                }
                return;
            }
            AppEvent::Player(PlayerEvent::TimePos(position)) => {
                let previous = self.position;
                self.handle_player_event(PlayerEvent::TimePos(position));
                // Interpolation already refreshes the progress bar during playback.
                if self.is_playing() || self.position == previous {
                    return;
                }
            }
            AppEvent::Player(event) => self.handle_player_event(event),
            AppEvent::Scan(event) => self.handle_scan_event(event),
            AppEvent::Cover(event) => self.handle_cover_event(event),
            AppEvent::SoulseekLogin(result) => {
                self.soulseek_busy = false;
                self.soulseek_login_cancel = None;
                if let Some(Modal::SoulseekLogin {
                    waiting,
                    error,
                    remember,
                    ..
                }) = &mut self.modal
                    && *waiting
                {
                    *waiting = false;
                    match result {
                        Ok((session, saved)) => {
                            let save_failed = *remember && !saved;
                            self.soulseek_session = Some(std::sync::Arc::new(session));
                            self.show_soulseek_search();
                            if save_failed {
                                self.toast_info(
                                    "Keyring unavailable; signed in for this session only",
                                );
                            }
                        }
                        Err(message) => *error = Some(message),
                    }
                } else {
                    return;
                }
            }
            AppEvent::Catalog(id, result) => {
                let Some(Modal::Catalog(browser)) = &mut self.modal else {
                    return;
                };
                if browser.pending != Some(id) {
                    return;
                }
                browser.pending = None;
                match result {
                    Ok(mut page) => {
                        page.reconcile(&self.library.tracks);
                        browser.message = page.status_message();
                        browser.page = Some(std::sync::Arc::new(page));
                    }
                    Err(message) => browser.message = message.into(),
                }
            }
            AppEvent::Imported(result) => {
                let status = match result {
                    Ok(status) => {
                        if !self.start_scan(false) {
                            self.pending_scan_force = Some(false);
                        }
                        status
                    }
                    Err(message) => message,
                };
                self.transfers.finish(status);
                if let Some(Modal::Catalog(browser)) = &mut self.modal {
                    browser.message = status.into();
                } else {
                    if result.is_err() {
                        self.toast_error(status);
                    } else {
                        self.toast_success(status);
                    }
                }
                self.advance_transfers();
            }
            #[cfg(not(feature = "soulseek-edition"))]
            AppEvent::YandexProgress(track, bytes) => {
                self.transfers.yandex_progress = Some((track, bytes));
            }
            #[cfg(not(feature = "soulseek-edition"))]
            AppEvent::YandexDownloaded(result) => {
                self.transfers.yandex_progress = None;
                let (status, failed) = match result {
                    Ok(status) => {
                        if !self.start_scan(false) {
                            self.pending_scan_force = Some(false);
                        }
                        (status, false)
                    }
                    Err(message) => (message.to_owned(), true),
                };
                self.transfers.finish(&status);
                if let Some(Modal::Catalog(browser)) = &mut self.modal {
                    browser.message = status.clone();
                } else if failed {
                    self.toast_error(&status);
                } else {
                    self.toast_success(&status);
                }
                self.advance_transfers();
            }
            AppEvent::Exported(result) => {
                self.catalog_exporting = false;
                let message = result.unwrap_or_else(String::from);
                if let Some(Modal::Catalog(browser)) = &mut self.modal {
                    browser.message = message;
                } else {
                    self.toast_info(message);
                }
            }
            AppEvent::Soulseek(result) => {
                self.soulseek_busy = false;
                if let Some(Modal::Soulseek {
                    waiting, response, ..
                }) = &mut self.modal
                    && *waiting
                {
                    *waiting = false;
                    *response = Some(result);
                } else {
                    return;
                }
            }
            AppEvent::SoulseekDownload(update) => self.handle_soulseek_download(update),
        }
        self.redraw_requested = true;
    }

    fn handle_input(&mut self, event: Event) {
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Resize(_, _) => self.invalidate_hits(),
            _ => {}
        }
    }

    fn invalidate_hits(&mut self) {
        self.hits = HitAreas::default();
        self.drag = None;
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alias = russian_command_alias(key);
        let command = KeyEvent {
            code: alias.unwrap_or(key.code),
            ..key
        };
        if ctrl && matches!(command.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            self.should_quit = true;
            return;
        }
        if !ctrl && !alt && key.kind == KeyEventKind::Press {
            if (key.code == KeyCode::F(7) && self.modal.is_none())
                || (matches!(key.code, KeyCode::Tab | KeyCode::F(7))
                    && matches!(self.modal, Some(Modal::Soulseek { .. })))
            {
                self.modal = Some(Modal::Catalog(Browser::default()));
                self.invalidate_hits();
                return;
            }
            if matches!(key.code, KeyCode::Tab | KeyCode::F(6))
                && matches!(self.modal, Some(Modal::Catalog(_)))
            {
                self.modal = None;
                self.open_soulseek();
                return;
            }
        }
        if key.code == KeyCode::F(8)
            && key.kind == KeyEventKind::Press
            && !ctrl
            && !alt
            && matches!(
                self.modal,
                None | Some(Modal::Catalog(_) | Modal::Soulseek { .. })
            )
        {
            self.modal = Some(Modal::Transfers(0));
            self.invalidate_hits();
            return;
        }
        let editing_key = if ctrl && !alt { command } else { key };
        if let Some(modal) = &self.modal {
            let modal_key = if matches!(modal, Modal::Help { .. }) {
                command
            } else {
                editing_key
            };
            self.handle_modal_key(modal_key, ctrl, alt);
            return;
        }
        if key.code == KeyCode::F(6) && !ctrl && !alt && key.kind == KeyEventKind::Press {
            self.open_soulseek();
            return;
        }
        if self.search_focused {
            self.handle_search_key(editing_key, ctrl, alt);
            return;
        }
        if self.focus_mode && key.code == KeyCode::Esc {
            self.toggle_focus_mode();
            return;
        }
        // Exact user-configured bindings, including literal Cyrillic, win.
        if let Some(action) = self
            .config
            .keys
            .action_for(key.code, key.modifiers)
            .or_else(|| alias.and_then(|code| self.config.keys.action_for(code, key.modifiers)))
        {
            if self.focus_mode
                && matches!(
                    action,
                    KeyAction::Search
                        | KeyAction::SortCycle
                        | KeyAction::SortReverse
                        | KeyAction::AlbumView
                        | KeyAction::MiniMode
                )
            {
                return;
            }
            if key.kind == KeyEventKind::Repeat
                && matches!(
                    action,
                    KeyAction::FocusMode
                        | KeyAction::MiniMode
                        | KeyAction::Sidebar
                        | KeyAction::RightPanel
                        | KeyAction::Visualizer
                        | KeyAction::PlayPause
                )
            {
                return;
            }
            self.perform_action(action);
            return;
        }
        if !ctrl && !alt && matches!(command.code, KeyCode::Char('b' | 'B')) {
            if key.kind != KeyEventKind::Repeat {
                if command.code == KeyCode::Char('b') {
                    self.toggle_selected_favorite();
                } else {
                    self.toggle_favorites_view();
                }
            }
            return;
        }
        if command.code == KeyCode::Char('W') && !ctrl && !alt {
            if key.kind != KeyEventKind::Repeat {
                self.toggle_radio();
            }
            return;
        }
        if command.code == KeyCode::Char('R') && !ctrl {
            if key.kind != KeyEventKind::Repeat {
                if alt {
                    self.open_crate_mix();
                } else {
                    self.open_random_crate_mix();
                }
            }
            return;
        }
        if self.focus_mode {
            match command.code {
                KeyCode::F(1) => self.open_help(),
                KeyCode::Right if !ctrl && !alt => self.seek_relative(5.0),
                KeyCode::Left if !ctrl && !alt => self.seek_relative(-5.0),
                KeyCode::Char('.') if !ctrl && !alt => self.seek_relative(1.0),
                KeyCode::Char(',') if !ctrl && !alt => self.seek_relative(-1.0),
                KeyCode::Char('+') | KeyCode::Char('=') if !ctrl && !alt => {
                    let volume = self.volume.saturating_add(5).min(100);
                    self.set_volume(volume);
                }
                KeyCode::Char('-') | KeyCode::Char('_') if !ctrl && !alt => {
                    let volume = self.volume.saturating_sub(5);
                    self.set_volume(volume);
                }
                KeyCode::Char('m') if !ctrl && !alt => self.toggle_mute(),
                KeyCode::Char('s') if !ctrl && !alt => self.toggle_shuffle(),
                KeyCode::Char('r') if !ctrl && !alt => self.cycle_repeat(),
                _ => {}
            }
            return;
        }
        let album_grid = self.album_grid_active();
        match command.code {
            KeyCode::F(1) => self.open_help(),
            KeyCode::Esc => {
                if self.detail.is_some() {
                    self.close_detail();
                } else if !self.search.is_empty() {
                    self.search.clear();
                    self.on_search_changed();
                }
            }
            KeyCode::Char(c @ '1'..='5') if !ctrl && !alt => {
                let idx = (c as u8 - b'1') as usize;
                self.switch_view(View::ALL[idx]);
            }
            KeyCode::Tab => self.cycle_view(if shift { -1 } else { 1 }),
            KeyCode::BackTab => self.cycle_view(-1),
            KeyCode::Enter => self.activate_selection(),
            KeyCode::Right if self.view == View::Settings && self.detail.is_none() => {
                self.cycle_setting(1)
            }
            KeyCode::Left if self.view == View::Settings && self.detail.is_none() => {
                self.cycle_setting(-1)
            }
            KeyCode::Right if album_grid => self.move_selection(1),
            KeyCode::Left if album_grid => self.move_selection(-1),
            KeyCode::Right => self.seek_relative(5.0),
            KeyCode::Left => self.seek_relative(-5.0),
            KeyCode::Char('.') if !ctrl && !alt => self.seek_relative(1.0),
            KeyCode::Char(',') if !ctrl && !alt => self.seek_relative(-1.0),
            KeyCode::Up if shift => {
                if self.is_queue_view() {
                    self.queue_move_selected(-1);
                } else {
                    self.move_selection(-1);
                }
            }
            KeyCode::Down if shift => {
                if self.is_queue_view() {
                    self.queue_move_selected(1);
                } else {
                    self.move_selection(1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                let delta = if album_grid {
                    -(self.album_grid_cols.max(1) as i64)
                } else {
                    -1
                };
                self.move_selection(delta);
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                let delta = if album_grid {
                    self.album_grid_cols.max(1) as i64
                } else {
                    1
                };
                self.move_selection(delta);
            }
            KeyCode::PageUp => self.page_move(-1),
            KeyCode::PageDown => self.page_move(1),
            KeyCode::Home | KeyCode::Char('g') if !ctrl && !alt => self.select_edge(false),
            KeyCode::End | KeyCode::Char('G') => self.select_edge(true),
            KeyCode::Char('+') | KeyCode::Char('=') if !ctrl && !alt => {
                let volume = self.volume.saturating_add(5).min(100);
                self.set_volume(volume);
            }
            KeyCode::Char('-') | KeyCode::Char('_') if !ctrl && !alt => {
                let volume = self.volume.saturating_sub(5);
                self.set_volume(volume);
            }
            KeyCode::Char('m') if !ctrl && !alt => self.toggle_mute(),
            KeyCode::Char('s') if !ctrl && !alt => self.toggle_shuffle(),
            KeyCode::Char('r') if !ctrl && !alt => self.cycle_repeat(),
            KeyCode::Char('a') if !ctrl && !alt => self.add_selected_to_queue(),
            KeyCode::Char('A') if !ctrl && !alt => self.add_all_visible(),
            KeyCode::Char('x') | KeyCode::Delete if !ctrl && !alt => self.delete_selected(),
            KeyCode::Char('d') if !ctrl && !alt => self.delete_selected(),
            KeyCode::Char('c') if !ctrl && !alt => self.clear_queue_if_queue_view(),
            KeyCode::Char('J') if !ctrl && !alt => self.queue_move_selected(1),
            KeyCode::Char('K') if !ctrl && !alt => self.queue_move_selected(-1),
            _ => {}
        }
    }

    /// True when the Albums view is currently rendered as a grid.
    pub fn album_grid_active(&self) -> bool {
        self.view == View::Albums && self.detail.is_none() && self.album_grid_cols > 0
    }

    fn perform_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::Quit => self.should_quit = true,
            KeyAction::Help => self.open_help(),
            KeyAction::FocusMode => self.toggle_focus_mode(),
            KeyAction::Search => self.focus_search(),
            KeyAction::PlayPause => self.toggle_play(),
            KeyAction::Next => self.next_track(),
            KeyAction::Prev => self.prev_track(),
            KeyAction::Sidebar => self.toggle_sidebar(),
            KeyAction::RightPanel => self.toggle_right_panel(),
            KeyAction::Visualizer => self.cycle_visualizer(1),
            KeyAction::MiniMode => self.cycle_mini_mode(),
            KeyAction::SortCycle => self.cycle_sort(1),
            KeyAction::SortReverse => self.toggle_sort_direction(),
            KeyAction::AlbumView => self.cycle_album_view(),
            KeyAction::Soulseek => self.open_soulseek(),
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if matches!(self.modal, Some(Modal::SoulseekLogin { .. })) {
            self.handle_soulseek_login_key(key, ctrl, alt);
            return;
        }
        let Some(modal) = self.modal.clone() else {
            return;
        };
        match modal {
            Modal::Help { .. } => match key.code {
                KeyCode::Esc
                | KeyCode::Char('q')
                | KeyCode::Char('?')
                | KeyCode::F(1)
                | KeyCode::Enter => self.modal = None,
                KeyCode::Up | KeyCode::Char('k') => self.scroll_help(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_help(1),
                KeyCode::PageUp => self.scroll_help(-8),
                KeyCode::PageDown => self.scroll_help(8),
                KeyCode::Home | KeyCode::Char('g') => {
                    self.modal = Some(Modal::Help { scroll: 0 });
                }
                KeyCode::End | KeyCode::Char('G') => {
                    self.modal = Some(Modal::Help {
                        scroll: usize::MAX / 2,
                    });
                }
                _ => {}
            },
            Modal::CrateMix {
                seed_id,
                entropy,
                entries,
                spin,
                ..
            } => match key.code {
                KeyCode::Esc => {
                    self.modal = None;
                    self.invalidate_hits();
                }
                KeyCode::Tab if key.kind != KeyEventKind::Repeat => {
                    if let Some(seed_id) = seed_id {
                        let seed = self
                            .library
                            .tracks
                            .iter()
                            .chain(self.queue.iter())
                            .find(|track| track.id == seed_id)
                            .cloned();
                        if let Some(seed) = seed {
                            self.show_crate_mix(&seed, spin.wrapping_add(1));
                        } else {
                            self.modal = None;
                            self.toast_info("Crate Mix: seed no longer in the library");
                        }
                    } else {
                        self.show_random_crate_mix(entropy, spin.wrapping_add(1));
                    }
                }
                KeyCode::Up => self.scroll_crate_mix(-1),
                KeyCode::Down => self.scroll_crate_mix(1),
                KeyCode::PageUp => self.scroll_crate_mix(-6),
                KeyCode::PageDown => self.scroll_crate_mix(6),
                KeyCode::Home => self.scroll_crate_mix(isize::MIN),
                KeyCode::End => self.scroll_crate_mix(isize::MAX),
                KeyCode::Enter if key.kind != KeyEventKind::Repeat => {
                    self.accept_crate_mix(&entries, seed_id.is_none());
                }
                _ => {}
            },
            Modal::Transfers(offset) => match key.code {
                KeyCode::Esc | KeyCode::F(8) => self.modal = None,
                KeyCode::Up => self.modal = Some(Modal::Transfers(offset.saturating_sub(1))),
                KeyCode::Down => {
                    self.modal = Some(Modal::Transfers(
                        (offset + 1).min(
                            (self.transfers.pending.len() + self.transfers.history.len())
                                .saturating_sub(1),
                        ),
                    ))
                }
                KeyCode::Delete
                    if key.kind == KeyEventKind::Press && offset < self.transfers.pending.len() =>
                {
                    self.transfers.pending.remove(offset);
                    self.modal = Some(Modal::Transfers(offset.saturating_sub(1)));
                }
                _ => (),
            },
            Modal::Catalog(_) => self.handle_catalog_key(key, ctrl, alt),
            Modal::SoulseekLogin { .. } => unreachable!("checked above"),
            Modal::Soulseek { .. } => self.handle_soulseek_key(key, ctrl, alt),
            Modal::AddFolder { mut input } => match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter => self.submit_add_folder(&input),
                KeyCode::Backspace => {
                    input.pop();
                    self.modal = Some(Modal::AddFolder { input });
                }
                KeyCode::Char('u') if ctrl => {
                    input.clear();
                    self.modal = Some(Modal::AddFolder { input });
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    input.push(c);
                    self.modal = Some(Modal::AddFolder { input });
                }
                _ => {}
            },
            Modal::SoulseekDir { mut input } => match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter => self.submit_soulseek_dir(&input),
                KeyCode::Backspace => {
                    input.pop();
                    self.modal = Some(Modal::SoulseekDir { input });
                }
                KeyCode::Char('u') if ctrl => {
                    input.clear();
                    self.modal = Some(Modal::SoulseekDir { input });
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    input.push(c);
                    self.modal = Some(Modal::SoulseekDir { input });
                }
                _ => {}
            },
        }
    }

    fn open_soulseek(&mut self) {
        if let Some(session) = &self.soulseek_session
            && !session.alive()
        {
            // The bundled client died mid-session: reconnect through the
            // login flow (saved credentials sign straight back in) instead
            // of showing a search that can never succeed. Playback is never
            // touched, so this is a reconnect without restarting Volna.
            self.soulseek_session = None;
            self.toast_info("Soulseek connection lost; sign in again");
            self.show_soulseek_login(true);
            return;
        }
        if self.soulseek_session.is_some() || soulseek::external_selected(&self.paths.config_dir) {
            self.show_soulseek_search();
        } else {
            self.show_soulseek_login(true);
        }
    }

    fn handle_catalog_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let destination = self.effective_music_dirs().into_iter().next();
        #[cfg(not(feature = "soulseek-edition"))]
        let yandex_destination = self.yandex_download_dir();
        let Some(Modal::Catalog(browser)) = &mut self.modal else {
            return;
        };
        let count = browser.page.as_ref().map_or(0, |p| p.rows.len());
        let last = count.saturating_sub(1);
        let press = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc => self.modal = None,
            KeyCode::Down => browser.selected = (browser.selected + 1).min(last),
            KeyCode::Up => browser.selected = browser.selected.saturating_sub(1),
            KeyCode::Home => browser.selected = 0,
            KeyCode::End => browser.selected = last,
            KeyCode::PageUp => browser.selected = browser.selected.saturating_sub(8),
            KeyCode::PageDown => browser.selected = (browser.selected + 8).min(last),
            KeyCode::Enter if press && browser.pending.is_none() => {
                let query = browser.query.trim().to_owned();
                if query.is_empty() {
                    browser.message = "Enter a title or a Yandex link".into();
                    return;
                }
                self.catalog_request += 1;
                let id = self.catalog_request;
                let tx = self.tx.clone();
                browser.selected = 0;
                browser.page = None;
                browser.message = "Searching Yandex Music…".into();
                browser.pending = Some(id);
                if std::thread::Builder::new()
                    .name("volna-catalog".into())
                    .spawn(move || {
                        let _ = tx.send(AppEvent::Catalog(id, catalog::fetch(&query)));
                    })
                    .is_err()
                {
                    browser.pending = None;
                    browser.message = "Could not start search".into();
                }
            }
            KeyCode::Char('d') if ctrl && press && count > 0 => {
                let row = browser.page.as_ref().unwrap().rows[browser.selected].clone();
                if self.scan.scanning {
                    browser.message = "Library scan in progress. Try again when it finishes".into();
                    return;
                }
                match row.local {
                    catalog::Match::Original(_) => {
                        browser.message =
                            "Already local · Ctrl+A adds this track to playback".into();
                        return;
                    }
                    catalog::Match::Missing => {}
                    _ => {
                        browser.message = "Review possible local matches before importing".into();
                        return;
                    }
                }
                let source = match self.paths.luna_downloads() {
                    Ok(path) => path,
                    Err(message) => {
                        browser.message = message.into();
                        return;
                    }
                };
                let Some(destination) = destination else {
                    browser.message = "Add a music folder first".into();
                    return;
                };
                if !self.transfers.add(Job::Import {
                    row,
                    source,
                    destination,
                }) {
                    browser.message = "Already queued".into();
                    return;
                }
                browser.message = "Queued local Luna import · F8".into();
                self.advance_transfers();
            }
            #[cfg(feature = "soulseek-edition")]
            KeyCode::Char('w') if ctrl && press && count > 0 => {
                browser.message =
                    "Yandex downloads are not part of the Soulseek edition · use F6 Soulseek"
                        .into();
            }
            #[cfg(not(feature = "soulseek-edition"))]
            KeyCode::Char('w') if ctrl && press && count > 0 => {
                let row = browser.page.as_ref().unwrap().rows[browser.selected].clone();
                if self.scan.scanning {
                    browser.message = "Library scan in progress. Try again when it finishes".into();
                    return;
                }
                match row.local {
                    catalog::Match::Original(_) => {
                        browser.message =
                            "Already local · Ctrl+A adds this track to playback".into();
                        return;
                    }
                    catalog::Match::Ambiguous => {
                        browser.message = "Review possible local matches before downloading".into();
                        return;
                    }
                    _ => {}
                }
                let Some(folder) = yandex_destination else {
                    browser.message = "Add a music folder first".into();
                    return;
                };
                if !self.transfers.add(Job::Yandex {
                    row,
                    destination: folder,
                }) {
                    browser.message = "Already queued".into();
                    return;
                }
                browser.message = "Queued Yandex download · F8".into();
                self.advance_transfers();
            }
            KeyCode::Char('e') if ctrl && press && count > 0 => {
                if self.catalog_exporting {
                    browser.message = "Export already running".into();
                    return;
                }
                let page = browser.page.clone().unwrap();
                let dir = self.paths.data_dir.clone();
                let tx = self.tx.clone();
                self.catalog_exporting = std::thread::Builder::new()
                    .name("volna-export".into())
                    .spawn(move || {
                        let _ = tx.send(AppEvent::Exported(page.export(&dir)));
                    })
                    .is_ok();
                browser.message = if self.catalog_exporting {
                    "Checking local FLAC and exporting…"
                } else {
                    "Cannot start export"
                }
                .into();
            }
            KeyCode::Char('a') if ctrl && press && count > 0 => {
                let row = &browser.page.as_ref().unwrap().rows[browser.selected];
                let catalog::Match::Original(path) = &row.local else {
                    browser.message = "Only unique local Luna originals can be queued".into();
                    return;
                };
                let Some(track) = self
                    .library
                    .tracks
                    .iter()
                    .find(|t| t.local_path() == Some(path.as_path()) && path.is_file())
                    .cloned()
                else {
                    browser.message = "Local file unavailable. Rescan the library".into();
                    return;
                };
                browser.message = format!("Queued local FLAC · {}", track.title);
                self.queue_add_tracks(vec![track]);
            }
            _ if browser.pending.is_some() => (),
            _ => {
                match key.code {
                    KeyCode::Backspace => {
                        browser.query.pop();
                    }
                    KeyCode::Char('u') if ctrl => browser.query.clear(),
                    KeyCode::Char(c)
                        if !ctrl
                            && !alt
                            && !c.is_control()
                            && browser.query.chars().count() < 512 =>
                    {
                        browser.query.push(c)
                    }
                    _ => return,
                }
                browser.page = None;
                browser.selected = 0;
                browser.message.clear();
            }
        }
    }

    fn show_soulseek_search(&mut self) {
        self.modal = Some(Modal::Soulseek {
            query: String::new(),
            waiting: false,
            response: None,
            scroll: 0,
            selected: 0,
            flac_only: true,
            sort: soulseek::SortMode::Speed,
            tab: soulseek::SearchTab::Tracks,
        });
        self.invalidate_hits();
    }

    /// Download folder Volna knows about: the configured override, or the
    /// managed session's default. An external slskd without an override
    /// decides for itself, so the folder stays unknown.
    fn soulseek_download_dir_opt(&self) -> Option<PathBuf> {
        if let Some(session) = &self.soulseek_session {
            return Some(session.download_dir.clone());
        }
        if let Some(dir) = &self.config.soulseek_download_dir {
            return Some(expand_tilde(&dir.to_string_lossy()));
        }
        None
    }

    /// Folder handed to the bundled slskd at login; always resolvable.
    fn soulseek_download_dir(&self) -> PathBuf {
        self.soulseek_download_dir_opt()
            .unwrap_or_else(|| self.paths.default_soulseek_downloads())
    }

    fn show_soulseek_login(&mut self, load_saved: bool) {
        self.modal = Some(Modal::SoulseekLogin {
            credentials: managed::Credentials::default(),
            secret_field: false,
            remember: false,
            waiting: false,
            error: None,
        });
        self.invalidate_hits();
        if load_saved && managed::has_saved(&self.paths.config_dir) && managed::backend().is_some()
        {
            self.begin_soulseek_login(None, false);
        }
    }

    fn begin_soulseek_login(&mut self, credentials: Option<managed::Credentials>, remember: bool) {
        let download_dir = self.soulseek_download_dir();
        let Some(Modal::SoulseekLogin { waiting, error, .. }) = &mut self.modal else {
            return;
        };
        if self.soulseek_busy {
            *error = Some("Previous Soulseek request still running");
            return;
        }
        let tx = self.tx.clone();
        let config = self.paths.config_dir.clone();
        let cache = self.paths.cache_dir.clone();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        if std::thread::Builder::new()
            .name("volna-soulseek-login".into())
            .spawn(move || {
                let result = managed::connect(
                    credentials,
                    remember,
                    &config,
                    &cache,
                    &download_dir,
                    &worker_cancel,
                );
                // Linux parent-death is tied to the spawning thread, not only
                // the process. Keep that thread alive until the session drops.
                let (keep_parent, until_drop) = std::sync::mpsc::channel();
                let result = result.map(|(mut session, saved)| {
                    session.parent_lifetime = Some(keep_parent);
                    (session, saved)
                });
                if tx.send(AppEvent::SoulseekLogin(result)).is_ok() {
                    let _ = until_drop.recv();
                }
            })
            .is_ok()
        {
            self.soulseek_login_cancel = Some(cancelled);
            self.soulseek_busy = true;
            *waiting = true;
            *error = None;
        } else {
            *error = Some("Could not start Soulseek login");
        }
    }

    fn handle_soulseek_login_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if key.code == KeyCode::Esc {
            if let Some(cancelled) = self.soulseek_login_cancel.take() {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
            }
            self.modal = None;
            self.invalidate_hits();
            return;
        }
        let Some(Modal::SoulseekLogin {
            credentials,
            secret_field,
            remember,
            waiting,
            error,
        }) = &mut self.modal
        else {
            return;
        };
        if *waiting {
            return;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => *secret_field = !*secret_field,
            KeyCode::F(2) if key.kind == KeyEventKind::Press => *remember = !*remember,
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if credentials.username.trim().is_empty() {
                    *error = Some("Enter your Soulseek login");
                } else if !*secret_field && credentials.password.is_empty() {
                    *secret_field = true;
                } else if credentials.password.is_empty() {
                    *error = Some("Enter your Soulseek password");
                } else {
                    let remember = *remember;
                    let creds = managed::Credentials {
                        username: credentials.username.trim().to_owned(),
                        password: std::mem::take(&mut credentials.password),
                    };
                    self.begin_soulseek_login(Some(creds), remember);
                }
            }
            code => {
                let field = if *secret_field {
                    &mut credentials.password
                } else {
                    &mut credentials.username
                };
                match code {
                    KeyCode::Backspace => {
                        field.pop();
                    }
                    KeyCode::Char('u') if ctrl && !alt => field.clear(),
                    KeyCode::Char(c) if !ctrl && !alt && !c.is_control() && field.len() < 255 => {
                        field.push(c)
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_soulseek_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl
            && key.code == KeyCode::Char('l')
            && self.soulseek_session.is_some()
            && !self.soulseek_busy
            && !self.soulseek_download_busy
        {
            self.soulseek_session = None;
            self.show_soulseek_login(false);
            return;
        }
        if key.code == KeyCode::Esc {
            self.modal = None;
            self.invalidate_hits();
            return;
        }
        // Enter runs the search on both tabs; downloads stay on Ctrl+D and
        // Ctrl+A so retyping the query never queues anything by accident.
        if ctrl && !alt && key.kind == KeyEventKind::Press {
            // Plain letters type into the query; every Ctrl letter here is a
            // modal command. Ctrl+S reaches us safely: raw mode clears IXON.
            match key.code {
                KeyCode::Char('d') => return self.start_soulseek_download(),
                KeyCode::Char('a') => return self.start_soulseek_album_download(),
                KeyCode::Char('f') => {
                    if let Some(Modal::Soulseek { flac_only, .. }) = &mut self.modal {
                        *flac_only = !*flac_only;
                    }
                    self.refresh_soulseek_view();
                    return;
                }
                KeyCode::Char('s') => {
                    if let Some(Modal::Soulseek { sort, .. }) = &mut self.modal {
                        *sort = sort.next();
                    }
                    self.refresh_soulseek_view();
                    return;
                }
                KeyCode::Char('t') => {
                    if let Some(Modal::Soulseek { tab, .. }) = &mut self.modal {
                        *tab = tab.next();
                    }
                    self.refresh_soulseek_view();
                    return;
                }
                _ => {}
            }
        }
        let Some(Modal::Soulseek {
            query,
            waiting,
            response,
            scroll,
            selected,
            ..
        }) = &mut self.modal
        else {
            return;
        };
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let step = match key.code {
                    KeyCode::Up => -1,
                    KeyCode::Down => 1,
                    KeyCode::PageUp => -7,
                    _ => 7,
                };
                self.move_soulseek_selection(step);
            }
            KeyCode::Home => self.move_soulseek_selection(isize::MIN),
            KeyCode::End => self.move_soulseek_selection(isize::MAX),
            KeyCode::Enter if !*waiting && key.kind == KeyEventKind::Press => {
                let search = query.trim().to_owned();
                if search.chars().count() < 2 {
                    *response = Some(Err("Enter at least 2 characters"));
                    return;
                }
                if self.soulseek_busy {
                    *response = Some(Err("Previous search still running; try again shortly"));
                    return;
                }
                let tx = self.tx.clone();
                let config_dir = self.paths.config_dir.clone();
                let session = self.soulseek_session.clone();
                let worker = std::thread::Builder::new()
                    .name("volna-soulseek".into())
                    .spawn(move || {
                        let result = match session {
                            Some(session) => session.search(&search),
                            None => soulseek::search(&search, &config_dir),
                        };
                        let _ = tx.send(AppEvent::Soulseek(result));
                    });
                *scroll = 0;
                *selected = 0;
                if worker.is_ok() {
                    self.soulseek_busy = true;
                    *waiting = true;
                    *response = None;
                } else {
                    *response = Some(Err("Could not start Soulseek search"));
                }
            }
            KeyCode::Backspace if !*waiting => {
                query.pop();
            }
            KeyCode::Char('u') if ctrl && !alt && !*waiting => query.clear(),
            KeyCode::Char(c)
                if !ctrl
                    && !alt
                    && !*waiting
                    && !c.is_control()
                    && query.chars().count() < soulseek::QUERY_LIMIT =>
            {
                query.push(c)
            }
            _ => {}
        }
    }

    /// The visible list length of the active tab, used to clamp the cursor.
    fn soulseek_visible_len(&self) -> usize {
        let Some(Modal::Soulseek {
            response: Some(Ok(hits)),
            flac_only,
            sort,
            tab,
            ..
        }) = &self.modal
        else {
            return 0;
        };
        match tab {
            soulseek::SearchTab::Tracks => soulseek::view(hits, *flac_only, *sort).len(),
            soulseek::SearchTab::Albums => soulseek::albums(hits, *flac_only, *sort).len(),
        }
    }

    /// Moves the download cursor over the visible results; the window
    /// follows the cursor and the modal clamps it to the rendered rows.
    fn move_soulseek_selection(&mut self, delta: isize) {
        let last = self.soulseek_visible_len().saturating_sub(1) as isize;
        if let Some(Modal::Soulseek {
            selected, scroll, ..
        }) = &mut self.modal
        {
            *selected = ((*selected as isize) + delta).clamp(0, last) as usize;
            *scroll = *selected;
        }
    }

    /// Clamps the cursor and scroll window after the filter, sort or tab
    /// changed the visible list length.
    fn refresh_soulseek_view(&mut self) {
        let last = self.soulseek_visible_len().saturating_sub(1);
        if let Some(Modal::Soulseek {
            selected, scroll, ..
        }) = &mut self.modal
        {
            *selected = (*selected).min(last);
            *scroll = (*scroll).min(*selected);
        }
    }

    /// The visible hit the cursor rests on, if any.
    fn soulseek_selected_hit(&self) -> Option<soulseek::Hit> {
        let Some(Modal::Soulseek {
            selected,
            response: Some(Ok(hits)),
            flac_only,
            sort,
            tab: soulseek::SearchTab::Tracks,
            ..
        }) = &self.modal
        else {
            return None;
        };
        soulseek::view(hits, *flac_only, *sort)
            .get(*selected)
            .cloned()
    }

    /// The album the cursor rests on in the Albums tab, if any.
    fn soulseek_selected_album(&self) -> Option<soulseek::Album> {
        let Some(Modal::Soulseek {
            selected,
            response: Some(Ok(hits)),
            flac_only,
            sort,
            tab: soulseek::SearchTab::Albums,
            ..
        }) = &self.modal
        else {
            return None;
        };
        soulseek::albums(hits, *flac_only, *sort)
            .get(*selected)
            .cloned()
    }

    /// Queues the selected result with slskd and polls the batch until every
    /// transfer reaches a terminal state. One download at a time: slskd and
    /// the progress display both track a single batch.
    fn start_soulseek_download(&mut self) {
        // On the Albums tab the selected row is an album, so Ctrl+D takes
        // the whole album just like Ctrl+A.
        if matches!(
            &self.modal,
            Some(Modal::Soulseek {
                tab: soulseek::SearchTab::Albums,
                ..
            })
        ) {
            self.start_soulseek_album_download();
            return;
        }
        let Some(hit) = self.soulseek_selected_hit() else {
            return;
        };
        if hit.username.is_empty() {
            self.toast_warn("That result has no peer to download from");
            return;
        }
        let username = hit.username.clone();
        let files = vec![(hit.remote.clone(), hit.size)];
        self.download_soulseek_album(username, files);
    }

    /// Ctrl+A queues the selected album on the Albums tab (Ctrl+D redirects
    /// here as well). On the Tracks tab it queues every file the selected
    /// hit's peer shares in that hit's folder. Capped at slskd's 32-file
    /// batch limit.
    fn start_soulseek_album_download(&mut self) {
        if let Some(album) = self.soulseek_selected_album() {
            self.download_soulseek_album(album.username, album.files);
            return;
        }
        let Some(hit) = self.soulseek_selected_hit() else {
            return;
        };
        if hit.username.is_empty() {
            self.toast_warn("That result has no peer to download from");
            return;
        }
        let Some(Modal::Soulseek {
            response: Some(Ok(hits)),
            flac_only,
            ..
        }) = &self.modal
        else {
            return;
        };
        let username = hit.username.clone();
        let files = soulseek::album_files(hits, &hit, *flac_only);
        self.download_soulseek_album(username, files);
    }

    fn download_soulseek_album(&mut self, peer: String, files: Vec<(String, u64)>) {
        if peer.is_empty() {
            self.toast_warn("No peer for this selection");
            return;
        }
        let mut added = 0;
        for chunk in files.chunks(32) {
            if self.transfers.add(Job::Soulseek {
                peer: peer.clone(),
                files: chunk.to_vec(),
            }) {
                added += 1;
            }
        }
        if added == 0 {
            self.toast_warn("Already in transfers");
            return;
        }
        if self.transfers.active.is_some() {
            self.toast_info(format!("Queued {added} batch(es) · F8"));
        }
        self.advance_transfers();
    }

    fn advance_transfers(&mut self) {
        while self.transfers.active.is_none() {
            let Some(job) = self.transfers.pending.pop_front() else {
                return;
            };
            self.transfers.active = Some(job.clone());
            match job {
                Job::Soulseek { peer, files } => {
                    self.spawn_soulseek_download(peer, files);
                    if !self.soulseek_download_busy {
                        self.transfers.finish("Worker failed");
                    }
                }
                Job::Import {
                    row,
                    source,
                    destination,
                } => {
                    if self
                        .library
                        .tracks
                        .iter()
                        .any(|t| t.format == "FLAC" && t.luna_id.as_ref() == Some(&row.id))
                    {
                        self.transfers.finish("Already local");
                        continue;
                    }
                    let tx = self.tx.clone();
                    let cache = self.paths.cache_dir.join("luna-import.json");
                    if std::thread::Builder::new()
                        .name("volna-import".into())
                        .spawn(move || {
                            let result =
                                catalog::import_original(&row, &source, &destination, &cache);
                            let _ = tx.send(AppEvent::Imported(result));
                        })
                        .is_err()
                    {
                        self.transfers.finish("Worker failed");
                        self.toast_error("Cannot start import");
                    }
                }
                #[cfg(not(feature = "soulseek-edition"))]
                Job::Yandex { row, destination } => {
                    if self
                        .library
                        .tracks
                        .iter()
                        .any(|t| t.format == "FLAC" && t.luna_id.as_ref() == Some(&row.id))
                    {
                        self.transfers.finish("Already local");
                        continue;
                    }
                    let tx = self.tx.clone();
                    let config_dir = self.paths.config_dir.clone();
                    if std::thread::Builder::new()
                        .name("volna-yandex".into())
                        .spawn(move || {
                            // Progress rides its own channel; the forwarder
                            // thread drains it before the result is sent, so
                            // no stale progress can trail a finished download.
                            let (progress_tx, progress_rx) =
                                std::sync::mpsc::channel::<yandex::YandexUpdate>();
                            let forward = tx.clone();
                            let drain = std::thread::Builder::new()
                                .name("volna-yandex-progress".into())
                                .spawn(move || {
                                    for update in progress_rx {
                                        let _ = forward.send(AppEvent::YandexProgress(
                                            update.track,
                                            update.bytes,
                                        ));
                                    }
                                });
                            let result =
                                yandex::download(&row, &destination, &config_dir, progress_tx);
                            if let Ok(drain) = drain {
                                let _ = drain.join();
                            }
                            let _ = tx.send(AppEvent::YandexDownloaded(result));
                        })
                        .is_err()
                    {
                        self.transfers.finish("Worker failed");
                        self.toast_error("Cannot start Yandex download");
                    }
                }
            }
        }
    }

    /// Folder for native Yandex downloads: the configured Soulseek folder
    /// when it lives inside the library, otherwise the first music folder.
    /// Either way the rescan after the download picks the file up.
    #[cfg(not(feature = "soulseek-edition"))]
    fn yandex_download_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.config.soulseek_download_dir {
            let dir = expand_tilde(&dir.to_string_lossy());
            if self
                .effective_music_dirs()
                .iter()
                .any(|root| dir.starts_with(root))
            {
                return Some(dir);
            }
        }
        self.effective_music_dirs().into_iter().next()
    }

    /// Spawns the shared download worker: one batch from one peer, polled
    /// until every transfer reaches a terminal state.
    fn spawn_soulseek_download(&mut self, username: String, files: Vec<(String, u64)>) {
        self.soulseek_download = None;
        let directory = self.soulseek_download_dir_opt();
        let tx = self.tx.clone();
        let config_dir = self.paths.config_dir.clone();
        let session = self.soulseek_session.clone();
        let worker = std::thread::Builder::new()
            .name("volna-soulseek-download".into())
            .spawn(move || {
                // Managed sessions know their own endpoint; external mode
                // reads port and key from the environment or config, exactly
                // like the search worker.
                let endpoint = match &session {
                    Some(session) => Ok(session.endpoint()),
                    None => soulseek::endpoint(&config_dir),
                };
                let (port, key) = match endpoint {
                    Ok(endpoint) => endpoint,
                    Err(message) => {
                        let _ = tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
                            batch: None,
                            message,
                        }));
                        return;
                    }
                };
                let receipts=soulseek::ReceiptCheck::new(directory,&files);
                let (batch, refused) = match soulseek::enqueue_batch(port, &key, &username, &files)
                {
                    Ok(value) => value,
                    Err(message) => {
                        let _ = tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
                            batch: None,
                            message,
                        }));
                        return;
                    }
                };
                let _ = tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Queued {
                    batch: batch.clone(),
                    refused,
                }));
                // Never re-submit a POST on failure. Retry only the status read.
                let mut misses = 0;
                let mut last_change = Instant::now();
                let mut previous = None;
                loop {
                    match soulseek::poll_batch(port, &key, &batch,files.len()-refused,&receipts) {
                        Ok(progress) => {
                            misses = 0;
                            let done = progress.done;
                            let current = (progress.bytes, progress.completed, progress.failed);
                            if previous != Some(current) {
                                previous = Some(current);
                                last_change = Instant::now();
                            } else if !done && last_change.elapsed() >= Duration::from_secs(900) {
                                let _ = tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
                                    batch: Some(batch.clone()),
                                    message: "No progress for 15 min; slskd may still be downloading",
                                }));
                                break;
                            }
                            let _ = tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Progress {
                                batch: batch.clone(),
                                progress,
                            }));
                            if done {
                                break;
                            }
                        }
                        Err(error) => {
                            misses += 1;
                            let message=match error {
                                soulseek::PollError::Retry(_) if misses<5=>{
                                    std::thread::sleep(Duration::from_millis(700 * misses));
                                    continue;
                                }
                                soulseek::PollError::Stop(message) | soulseek::PollError::Retry(message)=>message,
                            };
                            let _=tx.send(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
                                batch:Some(batch.clone()),message
                            }));
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(700));
                }
            });
        if worker.is_ok() {
            self.soulseek_download_busy = true;
        } else {
            self.toast_error("Could not start the Soulseek download");
        }
    }

    fn handle_soulseek_download(&mut self, update: DownloadUpdate) {
        match update {
            DownloadUpdate::Queued { batch, refused } => {
                self.soulseek_download = Some(SoulseekDownload {
                    batch,
                    refused,
                    progress: None,
                    finished: false,
                    error: None,
                });
            }
            DownloadUpdate::Progress { batch, progress } => {
                let done = progress.done;
                let completed = progress.completed;
                let unverified = progress.unverified;
                let failed = progress.failed;
                let Some(state) = self.soulseek_download.as_mut() else {
                    return;
                };
                if state.batch != batch || state.finished {
                    return;
                }
                let refused = state.refused;
                state.progress = Some(progress);
                state.finished = done;
                if done {
                    self.soulseek_download_busy = false;
                    match (completed, failed) {
                        _ if unverified>0 => self.toast_warn(format!("Soulseek: {completed} checked, {unverified} unverified, {failed} failed, {refused} refused")),
                        _ if refused > 0 => self.toast_warn(format!(
                            "Soulseek: {completed} ok, {failed} failed, {refused} refused"
                        )),
                        (0, 0) => self.toast_warn("Soulseek download ended without transfers"),
                        (_, 0) => self.toast_success(format!(
                            "Downloaded {completed} {} from Soulseek",
                            if completed == 1 { "file" } else { "files" }
                        )),
                        (completed, failed) => self.toast_warn(format!(
                            "Soulseek download finished: {completed} ok, {failed} failed"
                        )),
                    }
                    self.transfers.finish(&format!(
                        "{completed} checked, {unverified} unverified, {failed} failed, {refused} refused"
                    ));
                    self.rescan_after_download();
                    self.advance_transfers();
                }
            }
            DownloadUpdate::Failed { batch, message } => {
                if let (Some(id), Some(active)) = (&batch, &self.soulseek_download)
                    && (id != &active.batch || active.finished)
                {
                    return;
                }
                self.soulseek_download_busy = false;
                let state = self
                    .soulseek_download
                    .get_or_insert_with(|| SoulseekDownload {
                        batch: batch.clone().unwrap_or_default(),
                        refused: 0,
                        progress: None,
                        finished: false,
                        error: None,
                    });
                if batch.as_deref().is_none_or(|batch| batch == state.batch) {
                    state.finished = true;
                    state.error = Some(message);
                }
                self.toast_error(message);
                self.transfers.finish(message);
                self.advance_transfers();
            }
        }
    }

    /// Rescans the library when downloads landed in a folder it watches; the
    /// cached scan picks up only the new files. Download folders often sit
    /// inside a watched root (e.g. `~/Music/Lossless/dwnlds` under
    /// `~/Music/Lossless`), so a prefix match on either side counts.
    fn rescan_after_download(&mut self) {
        let Some(dir) = self.soulseek_download_dir_opt() else {
            return;
        };
        let watched = self
            .effective_music_dirs()
            .iter()
            .any(|root| dir.starts_with(root) || root.starts_with(&dir));
        if !watched {
            return;
        }
        if !self.start_scan(false) {
            self.pending_scan_force = Some(false);
        }
    }

    fn open_crate_mix(&mut self) {
        let selection = if self.focus_mode {
            self.active_track()
        } else {
            self.active_list().and_then(|kind| {
                let row = self.selected(kind);
                match kind {
                    ListKind::Tracks => self
                        .filtered
                        .tracks
                        .get(row)
                        .and_then(|&index| self.library.tracks.get(index)),
                    ListKind::Detail => self
                        .filtered
                        .detail
                        .get(row)
                        .and_then(|&index| self.library.tracks.get(index)),
                    ListKind::Queue => self.queue.get(row),
                    _ => self.active_track(),
                }
            })
        };
        let Some(seed) = selection
            .filter(|track| track.local_path().is_some())
            .cloned()
        else {
            self.toast_info("Crate Mix: select a local track first");
            return;
        };
        self.show_crate_mix(&seed, 0);
    }

    pub fn toggle_favorites_view(&mut self) {
        let same_view = !self.focus_mode && self.view == View::Tracks && self.detail.is_none();
        let show = !same_view || !self.favorites_only;
        if self.focus_mode {
            self.toggle_focus_mode();
        }
        if !same_view {
            self.switch_view(View::Tracks);
        }
        self.favorites_only = show;
        *self.cursor_mut(ListKind::Tracks) = ListCursor::default();
        self.filtered.dirty = true;
        self.prepare_lists();
        self.invalidate_hits();
    }

    fn favorite_target(&self) -> Option<&Track> {
        if self.focus_mode {
            return self.active_track();
        }
        let kind = self.active_list()?;
        let row = self.selected(kind);
        match kind {
            ListKind::Tracks => self
                .filtered
                .tracks
                .get(row)
                .and_then(|&index| self.library.tracks.get(index)),
            ListKind::Detail => self
                .filtered
                .detail
                .get(row)
                .and_then(|&index| self.library.tracks.get(index)),
            ListKind::Queue => self.queue.get(row),
            _ => None,
        }
    }

    fn toggle_selected_favorite(&mut self) {
        self.prepare_lists();
        let Some(id) = self.favorite_target().map(|track| track.id.clone()) else {
            self.toast_info("Favorites: select a track first");
            return;
        };
        let path = self.paths.config_dir.join("favorites.json");
        match self.favorites.toggle(&path, &id) {
            Ok(starred) => {
                self.filtered.dirty = true;
                self.prepare_lists();
                self.invalidate_hits();
                if starred {
                    self.toast_success("Added to favorites");
                } else {
                    self.toast_info("Removed from favorites");
                }
            }
            Err(_) => self.toast_error("Couldn't save favorites; original data unchanged"),
        }
    }

    fn open_random_crate_mix(&mut self) {
        self.crate_rng = self.crate_rng.wrapping_add(0x9e3779b97f4a7c15);
        self.show_random_crate_mix(self.crate_rng, 0);
    }

    fn show_random_crate_mix(&mut self, entropy: u64, spin: u32) {
        let excluded = self
            .active_track()
            .map(std::slice::from_ref)
            .unwrap_or_default();
        let entries = make_random_mix(
            &self.library.tracks,
            excluded,
            entropy.wrapping_add(u64::from(spin).wrapping_mul(0xbf58476d1ce4e5b9)),
        );
        self.invalidate_hits();
        self.modal = Some(Modal::CrateMix {
            seed_id: None,
            entropy,
            seed_title: String::new(),
            seed_artist: String::new(),
            entries,
            spin,
            scroll: 0,
        });
    }

    fn mix_play_order(&self) -> Vec<usize> {
        if self.shuffle && self.shuffle_order.len() == self.queue.len() {
            let mut seen = HashSet::new();
            if self
                .shuffle_order
                .iter()
                .all(|&index| index < self.queue.len() && seen.insert(index))
            {
                return self.shuffle_order.clone();
            }
        }
        (0..self.queue.len()).collect()
    }

    fn mix_played_count(&self, order: &[usize]) -> usize {
        self.current
            .and_then(|current| order.iter().position(|&index| index == current))
            .map_or(0, |row| row + 1)
    }

    fn show_crate_mix(&mut self, seed: &Track, spin: u32) {
        let order = self.mix_play_order();
        let played = self.mix_played_count(&order);
        let history: Vec<_> = order[..played]
            .iter()
            .map(|&index| self.queue[index].clone())
            .collect();
        let entries = make_mix(seed, &self.library.tracks, &history, spin);
        self.invalidate_hits();
        self.modal = Some(Modal::CrateMix {
            seed_id: Some(seed.id.clone()),
            entropy: 0,
            seed_title: seed.title.clone(),
            seed_artist: seed.artist.clone(),
            entries,
            spin,
            scroll: 0,
        });
    }

    fn accept_crate_mix(&mut self, entries: &[MixEntry], allow_replay: bool) {
        // Never interrupt an audible overlap or an unfinished startup restore.
        if self
            .incoming_deck
            .as_ref()
            .is_some_and(|deck| matches!(deck.phase, FadePhase::Starting | FadePhase::Mixing))
        {
            self.toast_info("Crate Mix: wait for the crossfade to finish");
            return;
        }
        if self.pending_restore.is_some() && self.scan.scanning {
            self.toast_info("Crate Mix: wait for queue restoration");
            return;
        }
        let order = self.mix_play_order();
        let played = self.mix_played_count(&order);
        let exclusion: Vec<&Track> = if allow_replay {
            self.active_track().into_iter().collect()
        } else {
            order[..played]
                .iter()
                .map(|&index| &self.queue[index])
                .collect()
        };
        let old_ids: HashSet<_> = exclusion.iter().map(|track| track.id.as_str()).collect();
        let old_recordings: HashSet<_> =
            exclusion.into_iter().filter_map(known_recording).collect();
        let mut next_ids = HashMap::new();
        let mut next_recordings = HashMap::new();
        for &index in &order[played..] {
            next_ids
                .entry(self.queue[index].id.as_str())
                .or_insert(index);
            if let Some(recording) = known_recording(&self.queue[index]) {
                next_recordings.entry(recording).or_insert(index);
            }
        }
        let mut seen = HashSet::new();
        let mut used = HashSet::new();
        let tracks: Vec<(Option<usize>, Track)> = entries
            .iter()
            .filter(|entry| {
                !old_ids.contains(entry.track_id.as_str()) && seen.insert(entry.track_id.as_str())
            })
            .filter_map(|entry| {
                let fresh = self
                    .library
                    .tracks
                    .iter()
                    .find(|track| track.id == entry.track_id && track.local_path().is_some())?;
                let recording = known_recording(fresh);
                if recording
                    .as_ref()
                    .is_some_and(|key| old_recordings.contains(key))
                {
                    return None;
                }
                let present = next_ids
                    .get(entry.track_id.as_str())
                    .copied()
                    .or_else(|| recording.and_then(|key| next_recordings.get(&key).copied()));
                if present.is_some_and(|index| !used.insert(index)) {
                    return None;
                }
                Some((
                    present,
                    present.map_or(fresh, |index| &self.queue[index]).clone(),
                ))
            })
            .collect();
        self.modal = None;
        self.invalidate_hits();
        if tracks.is_empty() {
            self.toast_info("Crate Mix: no eligible tracks left");
            return;
        }
        let count = tracks.len();
        self.queue_mix_next(tracks, &order, played);
        self.radio_enabled = false;
        self.radio_anchor = None;
        self.crate_autoplay = true;
        self.toast_success(format!("Crate Mix: queued {count} · endless"));
    }

    fn extend_crate_tail(&mut self) {
        if !self.crate_autoplay
            || self.repeat != RepeatMode::Off
            || self.pending_restore.is_some()
            || self.next_after(self.current, false).is_some()
        {
            return;
        }
        let order = self.mix_play_order();
        let played = self.mix_played_count(&order);
        if played == 0 || played != order.len() {
            return;
        }
        // Exclude the last few recordings, falling back to excluding only
        // the current one when the whole library is smaller than the window.
        let recent: Vec<_> = order[played.saturating_sub(12)..played]
            .iter()
            .map(|&i| self.queue[i].clone())
            .collect();
        self.crate_rng = self.crate_rng.wrapping_add(0x9e3779b97f4a7c15);
        let entries = make_random_mix(&self.library.tracks, &recent, self.crate_rng);
        let pick = entries.into_iter().next().or_else(|| {
            if recent.len() <= 1 {
                return None;
            }
            make_random_mix(
                &self.library.tracks,
                &recent[recent.len() - 1..],
                self.crate_rng,
            )
            .into_iter()
            .next()
        });
        if let Some(track) = pick.and_then(|entry| {
            self.library
                .tracks
                .iter()
                .find(|track| track.id == entry.track_id && track.local_path().is_some())
                .cloned()
        }) {
            // Append (rather than insert) to preserve existing play order,
            // including the shuffle order and a manual queue tail.
            self.queue_add_tracks(vec![track]);
        } else {
            // No distinct local track exists. Don't spin on every frame.
            self.crate_autoplay = false;
        }
    }

    fn queue_mix_next(
        &mut self,
        tracks: Vec<(Option<usize>, Track)>,
        order: &[usize],
        played: usize,
    ) {
        let count = tracks.len();
        if self.queue.is_empty() {
            self.queue_add_tracks(tracks.into_iter().map(|(_, track)| track).collect());
            if self.shuffle {
                // Rule of the preview: its track order is the order we queue.
                self.shuffle_order = (0..self.queue.len()).collect();
            }
        } else {
            // The currently playing track and every other queue entry survive.
            // Reuse the first upcoming occurrence; duplicates added manually
            // remain at their original relative positions in the tail.
            let moved: HashSet<_> = tracks.iter().filter_map(|(index, _)| *index).collect();
            if self.shuffle {
                let mut shuffled = Vec::with_capacity(order.len() + count);
                shuffled.extend_from_slice(&order[..played]);
                for (existing, track) in tracks {
                    let index = existing.unwrap_or_else(|| {
                        let index = self.queue.len();
                        self.queue.push(track);
                        index
                    });
                    shuffled.push(index);
                }
                shuffled.extend(
                    order[played..]
                        .iter()
                        .copied()
                        .filter(|index| !moved.contains(index)),
                );
                self.shuffle_order = shuffled;
            } else {
                let tail = self.queue.split_off(played);
                self.queue
                    .extend(tracks.into_iter().map(|(_, track)| track));
                self.queue
                    .extend(tail.into_iter().enumerate().filter_map(|(row, track)| {
                        (!moved.contains(&(row + played))).then_some(track)
                    }));
            }
            self.cancel_deferred_restore();
            self.state_dirty = true;
        }
        // An existing silent preload can keep running if it is still next.
        if self.incoming_deck.is_some() && !self.incoming_matches_next() {
            self.cancel_crossfade();
        }
    }

    fn remember_radio(list: &mut VecDeque<String>, id: String, cap: usize) {
        list.retain(|seen| seen != &id);
        list.push_back(id);
        if list.len() > cap {
            list.pop_front();
        }
    }

    fn toggle_radio(&mut self) {
        if self.radio_enabled {
            self.radio_enabled = false;
            self.radio_anchor = None;
            self.toast_info("My Wave off");
            return;
        }
        if self.pending_restore.is_some() && self.scan.scanning {
            self.toast_info("My Wave: wait for queue restoration");
            return;
        }
        if !self.library.tracks.iter().any(|t| t.local_path().is_some()) {
            self.toast_info("My Wave needs local tracks");
            return;
        }
        self.crate_autoplay = false;
        self.radio_enabled = true;
        self.radio_anchor = None;
        self.toast_success("My Wave on · W to stop adding");
        self.prepare_radio();
    }

    fn prepare_radio(&mut self) {
        if !self.radio_enabled
            || self.modal.is_some()
            || self.repeat == RepeatMode::One
            || self.pending_restore.is_some()
            || self
                .incoming_deck
                .as_ref()
                .is_some_and(|deck| matches!(deck.phase, FadePhase::Starting | FadePhase::Mixing))
        {
            return;
        }
        let anchor = self
            .current
            .zip(self.active_track().map(|track| track.id.as_str()));
        if let Some((index, id)) = anchor {
            if self
                .radio_anchor
                .as_ref()
                .is_some_and(|(old_index, old_id)| *old_index == index && old_id == id)
            {
                return;
            }
            let id = id.to_owned();
            self.radio_anchor = Some((index, id.clone()));
            Self::remember_radio(&mut self.radio_recent, id, 18);
        } else if !self.queue.is_empty() {
            return;
        }

        self.radio_roll = self.radio_roll.wrapping_add(0x9e3779b97f4a7c15);
        let Some(track) = crate::radio::recommend(
            &self.library.tracks,
            self.active_track(),
            &self.favorites,
            &self.radio_recent,
            &self.radio_skips,
            self.radio_roll,
        )
        .cloned() else {
            if self.queue.is_empty() {
                self.radio_enabled = false;
                self.toast_info("My Wave has no eligible local tracks");
            }
            return;
        };
        let empty = self.queue.is_empty();
        let order = self.mix_play_order();
        let played = self.mix_played_count(&order);
        let recording = known_recording(&track);
        let existing = order[played..].iter().copied().find(|&index| {
            let item = &self.queue[index];
            item.id == track.id
                || recording
                    .as_ref()
                    .is_some_and(|key| known_recording(item).as_ref() == Some(key))
        });
        let resolved = existing.map_or(track, |index| self.queue[index].clone());
        self.queue_mix_next(vec![(existing, resolved)], &order, played);
        if empty {
            self.start_current(false, None);
        }
    }

    fn scroll_crate_mix(&mut self, delta: isize) {
        if let Some(Modal::CrateMix {
            entries, scroll, ..
        }) = &mut self.modal
        {
            *scroll = scroll
                .saturating_add_signed(delta)
                .min(entries.len().saturating_sub(1));
        }
    }

    fn scroll_help(&mut self, delta: i64) {
        if let Some(Modal::Help { scroll }) = &mut self.modal {
            *scroll = if delta < 0 {
                scroll.saturating_sub(delta.unsigned_abs() as usize)
            } else {
                scroll.saturating_add(delta as usize)
            };
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        match key.code {
            KeyCode::Esc => {
                if !self.search.is_empty() {
                    self.search.clear();
                    self.on_search_changed();
                }
                self.search_focused = false;
            }
            KeyCode::Enter => self.search_focused = false,
            KeyCode::Backspace => {
                if self.search.pop().is_some() {
                    self.on_search_changed();
                }
            }
            KeyCode::Char('u') if ctrl && !self.search.is_empty() => {
                self.search.clear();
                self.on_search_changed();
            }
            KeyCode::Char(c) if !ctrl && !alt && self.search.chars().count() < 120 => {
                self.search.push(c);
                self.on_search_changed();
            }
            _ => {}
        }
    }

    fn open_help(&mut self) {
        self.invalidate_hits();
        self.search_focused = false;
        self.modal = Some(Modal::Help { scroll: 0 });
    }

    // ----------------------------------------------------------------- mouse

    fn handle_mouse(&mut self, event: MouseEvent) {
        // Hover events are intentionally ignored. They arrive at a very high
        // rate and used to advance the animation tick and redraw the whole UI,
        // which made the visualiser jitter whenever the mouse moved.
        if matches!(event.kind, MouseEventKind::Moved) {
            return;
        }
        if let Some(Modal::Help { .. }) = self.modal {
            match event.kind {
                MouseEventKind::ScrollDown => self.scroll_help(3),
                MouseEventKind::ScrollUp => self.scroll_help(-3),
                _ => {}
            }
            return;
        }
        if let Some(Modal::Soulseek { .. }) = self.modal {
            match event.kind {
                MouseEventKind::ScrollDown => self.move_soulseek_selection(3),
                MouseEventKind::ScrollUp => self.move_soulseek_selection(-3),
                _ => {}
            }
            return;
        }
        if let Some(Modal::CrateMix { .. }) = self.modal {
            match event.kind {
                MouseEventKind::ScrollDown => self.scroll_crate_mix(3),
                MouseEventKind::ScrollUp => self.scroll_crate_mix(-3),
                _ => {}
            }
            return;
        }
        if self.modal.is_some() {
            return;
        }
        let pos = Position::new(event.column, event.row);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = None;
                if let Some(&(_, view)) = self
                    .hits
                    .sidebar_items
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                {
                    self.switch_view(view);
                    return;
                }
                if let Some(&(_, view)) = self
                    .hits
                    .tab_items
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                {
                    self.switch_view(view);
                    return;
                }
                if rect_contains(self.hits.soulseek_entry, pos) {
                    self.open_soulseek();
                    return;
                }
                if rect_contains(self.hits.back_button, pos) {
                    self.close_detail();
                    return;
                }
                if rect_contains(self.hits.sidebar_toggle, pos) {
                    self.toggle_sidebar();
                    return;
                }
                if rect_contains(self.hits.favorites_control, pos) {
                    self.toggle_favorites_view();
                    return;
                }
                if rect_contains(self.hits.sort_direction, pos) {
                    // Right half of the pill flips the direction only, the
                    // sort criterion stays untouched. Same as Shift+O.
                    self.toggle_sort_direction();
                    return;
                }
                if rect_contains(self.hits.sort_control, pos) {
                    // Clicking the left half cycles the sort key, same as `o`.
                    self.cycle_sort(1);
                    return;
                }
                if rect_contains(self.hits.album_view_control, pos) {
                    self.cycle_album_view();
                    return;
                }
                if rect_contains(self.hits.search_box, pos) && self.search_available() {
                    self.search_focused = true;
                    return;
                }
                if rect_contains(self.hits.play_button, pos) {
                    self.toggle_play();
                    return;
                }
                if rect_contains(self.hits.prev_button, pos) {
                    self.prev_track();
                    return;
                }
                if rect_contains(self.hits.next_button, pos) {
                    self.next_track();
                    return;
                }
                if rect_contains(self.hits.repeat_button, pos) {
                    self.cycle_repeat();
                    return;
                }
                if rect_contains(self.hits.shuffle_button, pos) {
                    self.toggle_shuffle();
                    return;
                }
                if rect_contains(self.hits.mute_button, pos) {
                    self.toggle_mute();
                    return;
                }
                if self.focus_mode
                    && let Some(hits) = &self.hits.focus_lyrics
                    && self
                        .active_track()
                        .is_some_and(|track| track.id == hits.track_id)
                    && let Some(&(_, seconds)) =
                        hits.rows.iter().find(|(rect, _)| rect.contains(pos))
                {
                    self.seek_absolute(seconds);
                    self.lyric_seek_anchor = Some(seconds);
                    return;
                }
                if let Some(rect) = self.hits.progress_bar
                    && rect.contains(pos)
                {
                    self.drag = Some(DragTarget::Progress { last_x: pos.x });
                    self.seek_fraction(pos.x, rect);
                    return;
                }
                if let Some(rect) = self.hits.volume_bar
                    && rect.contains(pos)
                {
                    self.drag = Some(DragTarget::Volume);
                    self.volume_fraction(pos.x, rect);
                    return;
                }
                if rect_contains(self.hits.cover, pos) {
                    self.toggle_play();
                    return;
                }
                if let Some(hit) = self.hits.scrollbar.as_ref()
                    && hit.rect.contains(pos)
                {
                    let target = hit.target;
                    let Some((hit, offset)) = self.scrollbar_state(target) else {
                        return;
                    };
                    let (top, size) =
                        crate::ui::scrollbar_thumb(hit.rect.height, hit.total, offset, hit.visible);
                    let row = pos.y - hit.rect.y;
                    self.search_focused = false;
                    let on_thumb = (top..top + size).contains(&row);
                    let grip = if on_thumb { row - top } else { size / 2 };
                    self.drag = Some(DragTarget::Scrollbar {
                        target,
                        grip,
                        last_y: pos.y,
                    });
                    // A grab keeps the exact offset, even when many offsets
                    // map to this same terminal row.
                    if !on_thumb {
                        self.drag_scrollbar(target, pos.y, grip);
                    }
                    return;
                }
                if let Some(rect) = self.hits.list
                    && rect.contains(pos)
                {
                    self.search_focused = false;
                    let Some(kind) = self.active_list() else {
                        return;
                    };
                    let len = self.list_len(kind);
                    let row = (pos.y - rect.y) as usize;
                    let index = if kind == ListKind::Albums && self.album_grid_cols > 0 {
                        let tile_w = self.album_grid_tile_w.max(1);
                        let tile_h = self.album_grid_tile_h.max(1);
                        let col = ((pos.x - rect.x) / tile_w) as usize;
                        let row = ((pos.y - rect.y) / tile_h) as usize;
                        let col = col.min(self.album_grid_cols.saturating_sub(1));
                        (self.album_grid_offset_row + row) * self.album_grid_cols + col
                    } else if kind == ListKind::Detail && !self.detail_hit_rows.is_empty() {
                        match self.detail_hit_rows.get(row).copied().flatten() {
                            Some(idx) => idx,
                            None => return,
                        }
                    } else {
                        self.cursor(kind).offset + row
                    };
                    if index < len {
                        let already = self.cursor(kind).selected == index;
                        self.cursor_mut(kind).selected = index;
                        if already {
                            self.activate_selection();
                        }
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.drag {
                Some(DragTarget::Scrollbar {
                    target,
                    grip,
                    last_y,
                }) => {
                    if last_y != pos.y {
                        self.drag = Some(DragTarget::Scrollbar {
                            target,
                            grip,
                            last_y: pos.y,
                        });
                        self.drag_scrollbar(target, pos.y, grip);
                    }
                }
                Some(DragTarget::Progress { last_x }) => {
                    if let Some(rect) = self.hits.progress_bar {
                        let x = pos
                            .x
                            .clamp(rect.x, rect.right().saturating_sub(1).max(rect.x));
                        if x != last_x {
                            self.drag = Some(DragTarget::Progress { last_x: x });
                            self.seek_fraction(x, rect);
                        }
                    }
                }
                Some(DragTarget::Volume) => {
                    if let Some(rect) = self.hits.volume_bar {
                        self.volume_fraction(event.column, rect);
                    }
                }
                None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => match self.drag.take() {
                Some(DragTarget::Scrollbar {
                    target,
                    grip,
                    last_y,
                }) if last_y != pos.y => {
                    self.drag_scrollbar(target, pos.y, grip);
                }
                Some(DragTarget::Progress { last_x }) => {
                    if let Some(rect) = self.hits.progress_bar {
                        let x = pos
                            .x
                            .clamp(rect.x, rect.right().saturating_sub(1).max(rect.x));
                        if x != last_x {
                            self.seek_fraction(x, rect);
                        }
                    }
                }
                _ => {}
            },
            kind @ (MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
                if self.focus_mode
                    && self.hits.focus_plain_area.is_some_and(|r| r.contains(pos)) =>
            {
                if let (Some(area), LyricsState::Found(lyrics)) =
                    (self.hits.focus_plain_area, &self.lyrics)
                    && !lyrics.synced
                    && self
                        .active_track()
                        .is_some_and(|track| track.id == lyrics.track_id)
                {
                    let max = lyrics
                        .lines
                        .len()
                        .saturating_sub(usize::from(area.height.saturating_sub(1)));
                    let offset = self.plain_lyric_offset.min(max);
                    self.plain_lyric_offset = if kind == MouseEventKind::ScrollUp {
                        offset.saturating_sub(3)
                    } else {
                        offset.saturating_add(3).min(max)
                    };
                    self.redraw_requested |= offset != self.plain_lyric_offset;
                }
            }
            MouseEventKind::ScrollDown if rect_contains(self.hits.list, pos) => {
                self.move_selection(3);
            }
            MouseEventKind::ScrollUp if rect_contains(self.hits.list, pos) => {
                self.move_selection(-3);
            }
            _ => {}
        }
    }

    fn scrollbar_state(&self, target: ScrollbarTarget) -> Option<(&ScrollbarHit, usize)> {
        let hit = self.hits.scrollbar.as_ref()?;
        let kind = target.list_kind();
        if hit.target != target
            || self.active_list() != Some(kind)
            || self.filtered.dirty
            || hit.visible == 0
            || hit.total <= hit.visible
        {
            return None;
        }
        // Ignore an old frame if its underlying list no longer matches.
        let len = self.list_len(kind);
        let offset = match target {
            ScrollbarTarget::List(_) if len == hit.total => self.cursor(kind).offset,
            ScrollbarTarget::AlbumGrid
                if self.album_grid_cols > 0 && len.div_ceil(self.album_grid_cols) == hit.total =>
            {
                self.album_grid_offset_row
            }
            ScrollbarTarget::DiscDetail if len == hit.track_rows.len() => self.album_detail_scroll,
            _ => return None,
        };
        Some((hit, offset))
    }

    fn drag_scrollbar(&mut self, target: ScrollbarTarget, y: u16, grip: u16) {
        let Some((hit, old_offset)) = self.scrollbar_state(target) else {
            return;
        };
        let rows = hit.visible;
        let rail = hit.rect;
        let (old_top, size) = crate::ui::scrollbar_thumb(rail.height, hit.total, old_offset, rows);
        let travel = rail.height - size;
        let top = y.saturating_sub(rail.y).saturating_sub(grip).min(travel);
        // Deliberate vertical motion to either end must reach the exact
        // offset even if the thumb was already drawn at that cell.
        if travel == 0 || (top == old_top && top != 0 && top != travel) {
            return;
        }
        // Invert the renderer's floor(offset * travel / max_offset).
        let offset =
            ((u128::from(top) * (hit.total - rows) as u128).div_ceil(u128::from(travel))) as usize;
        let end = offset + rows;
        // Keep the keyboard cursor visible so the next frame keeps the scroll.
        match target {
            ScrollbarTarget::List(kind) => {
                let cursor = self.cursor_mut(kind);
                cursor.offset = offset;
                cursor.selected = cursor.selected.clamp(offset, end - 1);
            }
            ScrollbarTarget::AlbumGrid => {
                let cols = self.album_grid_cols;
                let len = self.list_len(ListKind::Albums);
                let cursor = self.cursor_mut(ListKind::Albums);
                let row = (cursor.selected / cols).clamp(offset, end - 1);
                cursor.selected = (row * cols + cursor.selected % cols).min(len - 1);
                self.album_grid_offset_row = offset;
            }
            ScrollbarTarget::DiscDetail => {
                let start_track = hit.track_rows.partition_point(|&row| row < offset);
                let end_track = hit.track_rows.partition_point(|&row| row < end);
                if start_track < end_track {
                    let cursor = self.cursor_mut(ListKind::Detail);
                    cursor.selected = cursor.selected.clamp(start_track, end_track - 1);
                    self.album_detail_scroll = offset;
                }
            }
        }
    }

    fn seek_fraction(&mut self, x: u16, rect: Rect) {
        if rect.width == 0 || self.duration <= 0.0 {
            return;
        }
        let frac = fraction_in(x, rect);
        let target = frac * self.duration;
        self.seek_absolute(target);
    }

    fn volume_fraction(&mut self, x: u16, rect: Rect) {
        if rect.width == 0 {
            return;
        }
        let frac = fraction_in(x, rect);
        let volume = (frac * 100.0).round().clamp(0.0, 100.0) as u8;
        self.set_volume(volume);
    }

    fn is_queue_view(&self) -> bool {
        self.view == View::Queue && self.detail.is_none()
    }

    // ------------------------------------------------------------ navigation

    fn switch_view(&mut self, view: View) {
        self.view = view;
        self.detail = None;
        self.focus_mode = false;
        self.search.clear();
        self.search_focused = false;
        self.filtered.dirty = true;
        self.drag = None;
        self.album_grid_offset_row = 0;
        self.reset_detail_scroll();
    }

    fn cancel_scrollbar_drag(&mut self) {
        if matches!(self.drag, Some(DragTarget::Scrollbar { .. })) {
            self.drag = None;
        }
    }

    fn reset_detail_scroll(&mut self) {
        self.cancel_scrollbar_drag();
        self.album_detail_scroll = 0;
        self.detail_hit_rows.clear();
    }

    fn cycle_view(&mut self, step: i32) {
        let len = View::ALL.len() as i32;
        let next = (self.view.index() as i32 + step).rem_euclid(len) as usize;
        self.switch_view(View::ALL[next]);
    }

    fn focus_search(&mut self) {
        if self.search_available() {
            self.search_focused = true;
        } else {
            self.view = View::Tracks;
            self.detail = None;
            self.filtered.dirty = true;
            self.search.clear();
            self.on_search_changed();
            self.search_focused = true;
        }
    }

    fn close_detail(&mut self) {
        if self.detail.take().is_some() {
            self.filtered.dirty = true;
            self.album_grid_offset_row = 0;
            self.reset_detail_scroll();
        }
    }

    fn move_selection(&mut self, delta: i64) {
        let Some(kind) = self.active_list() else {
            return;
        };
        let len = self.list_len(kind);
        if len == 0 {
            return;
        }
        let cursor = self.cursor_mut(kind);
        cursor.selected = (cursor.selected as i64 + delta).clamp(0, len as i64 - 1) as usize;
    }

    fn page_move(&mut self, direction: i64) {
        let mut page = self.last_list_rows.saturating_sub(1).max(1) as i64;
        if self.album_grid_active() {
            page *= self.album_grid_cols.max(1) as i64;
        }
        self.move_selection(direction * page);
    }

    fn select_edge(&mut self, end: bool) {
        let Some(kind) = self.active_list() else {
            return;
        };
        let len = self.list_len(kind);
        if len == 0 {
            return;
        }
        self.cursor_mut(kind).selected = if end { len - 1 } else { 0 };
    }

    fn activate_selection(&mut self) {
        let Some(kind) = self.active_list() else {
            return;
        };
        match kind {
            ListKind::Tracks | ListKind::Detail => {
                if let Some((tracks, start)) = self.list_tracks_to_play() {
                    self.play_from_list(tracks, start);
                }
            }
            ListKind::Queue => {
                let sel = self.selected(ListKind::Queue);
                if sel < self.queue.len() {
                    self.jump_to_queue_index(sel, None);
                }
            }
            ListKind::Albums => {
                let sel = self.selected(ListKind::Albums);
                if let Some(&album_idx) = self.filtered.albums.get(sel) {
                    let key = self.library.albums[album_idx].key.clone();
                    self.detail = Some(Detail::Album(key));
                    self.filtered.dirty = true;
                    let cursor = self.cursor_mut(ListKind::Detail);
                    cursor.selected = 0;
                    cursor.offset = 0;
                    self.reset_detail_scroll();
                }
            }
            ListKind::Artists => {
                let sel = self.selected(ListKind::Artists);
                if let Some(&artist_idx) = self.filtered.artists.get(sel) {
                    let name = self.library.artists[artist_idx].name.clone();
                    self.detail = Some(Detail::Artist(name));
                    self.filtered.dirty = true;
                    let cursor = self.cursor_mut(ListKind::Detail);
                    cursor.selected = 0;
                    cursor.offset = 0;
                    self.reset_detail_scroll();
                }
            }
            ListKind::Settings => self.activate_setting(),
        }
    }

    fn add_selected_to_queue(&mut self) {
        let Some(kind) = self.active_list() else {
            return;
        };
        let sel = self.selected(kind);
        match kind {
            ListKind::Tracks | ListKind::Detail => {
                let lib_idx = if kind == ListKind::Tracks {
                    self.filtered.tracks.get(sel).copied()
                } else {
                    self.filtered.detail.get(sel).copied()
                };
                if let Some(track) = lib_idx.and_then(|i| self.library.tracks.get(i).cloned()) {
                    let title = track.title.clone();
                    self.queue_add_tracks(vec![track]);
                    self.toast_success(format!("Added to queue: {title}"));
                }
            }
            ListKind::Albums => {
                if let Some(&album_idx) = self.filtered.albums.get(sel) {
                    let album = self.library.albums[album_idx].clone();
                    let tracks: Vec<Track> = album
                        .tracks
                        .iter()
                        .filter_map(|&i| self.library.tracks.get(i).cloned())
                        .collect();
                    let count = tracks.len();
                    if count > 0 {
                        self.queue_add_tracks(tracks);
                        self.toast_success(format!("Added {count} tracks from “{}”", album.title));
                    }
                }
            }
            ListKind::Artists => {
                if let Some(&artist_idx) = self.filtered.artists.get(sel) {
                    let artist = self.library.artists[artist_idx].clone();
                    let tracks: Vec<Track> = artist
                        .tracks
                        .iter()
                        .filter_map(|&i| self.library.tracks.get(i).cloned())
                        .collect();
                    let count = tracks.len();
                    if count > 0 {
                        self.queue_add_tracks(tracks);
                        self.toast_success(format!("Added {count} tracks by {}", artist.name));
                    }
                }
            }
            ListKind::Queue => self.toast_info("Already in the queue"),
            ListKind::Settings => {}
        }
    }

    fn add_all_visible(&mut self) {
        let Some(kind) = self.active_list() else {
            return;
        };
        let tracks: Vec<Track> = match kind {
            ListKind::Tracks => self
                .filtered
                .tracks
                .iter()
                .filter_map(|&i| self.library.tracks.get(i).cloned())
                .collect(),
            ListKind::Detail => self
                .filtered
                .detail
                .iter()
                .filter_map(|&i| self.library.tracks.get(i).cloned())
                .collect(),
            ListKind::Albums => {
                let mut out = Vec::new();
                for &album_idx in &self.filtered.albums {
                    if let Some(album) = self.library.albums.get(album_idx) {
                        for &track_idx in &album.tracks {
                            if let Some(track) = self.library.tracks.get(track_idx) {
                                out.push(track.clone());
                            }
                        }
                    }
                }
                out
            }
            ListKind::Artists => {
                let mut out = Vec::new();
                for &artist_idx in &self.filtered.artists {
                    if let Some(artist) = self.library.artists.get(artist_idx) {
                        for &track_idx in &artist.tracks {
                            if let Some(track) = self.library.tracks.get(track_idx) {
                                out.push(track.clone());
                            }
                        }
                    }
                }
                out
            }
            ListKind::Queue | ListKind::Settings => Vec::new(),
        };
        if tracks.is_empty() {
            self.toast_info("Nothing to add");
            return;
        }
        let count = tracks.len();
        self.queue_add_tracks(tracks);
        self.toast_success(format!("Added {count} tracks to queue"));
    }

    fn delete_selected(&mut self) {
        let Some(kind) = self.active_list() else {
            return;
        };
        match kind {
            ListKind::Queue => {
                let sel = self.selected(ListKind::Queue);
                if sel < self.queue.len() {
                    self.queue_remove(sel);
                    self.toast_info("Removed from queue");
                }
            }
            ListKind::Settings => {
                let sel = self.selected(ListKind::Settings);
                if let Some(SettingsRow::Folder(index)) = self.settings_rows().get(sel).cloned() {
                    self.remove_music_folder(index);
                }
            }
            _ => {}
        }
    }

    fn clear_queue_if_queue_view(&mut self) {
        if self.is_queue_view() && !self.queue.is_empty() {
            self.queue_clear();
            self.toast_info("Queue cleared");
        }
    }

    fn queue_move_selected(&mut self, direction: i64) {
        if !self.is_queue_view() {
            return;
        }
        let sel = self.selected(ListKind::Queue);
        let target = sel as i64 + direction;
        if target < 0 || target as usize >= self.queue.len() {
            return;
        }
        let target = target as usize;
        self.queue_move(sel, target);
        self.cursor_mut(ListKind::Queue).selected = target;
    }

    // -------------------------------------------------------------- settings

    fn save_config(&mut self) {
        if let Err(err) = self.config.save(&self.paths.config_file()) {
            self.toast_error(format!("Could not save config: {err}"));
        }
    }

    pub(crate) fn uses_cover_theme(&self) -> bool {
        self.config.theme == "dynamic" || (self.config.theme == "from_cover" && self.focus_mode)
    }

    pub fn apply_theme(&mut self) {
        let base = Theme::resolve(&self.config.theme, &self.config.colors);
        // From cover recolours Focus only. A fixed theme always ignores artwork.
        self.theme = if self.uses_cover_theme() {
            Theme::from_palette(&self.cover_palette, &base)
        } else {
            base
        };
    }

    fn cycle_theme(&mut self, step: i32) {
        self.config.theme = Theme::cycle(&self.config.theme, step).to_string();
        self.apply_theme();
        self.save_config();
        self.toast_success(format!(
            "Theme: {}",
            Theme::display_name(&self.config.theme)
        ));
    }

    fn cycle_cover_mode(&mut self, step: i32) {
        let mode = self.config.cover_mode;
        self.config.cover_mode = if step >= 0 {
            mode.next()
        } else {
            mode.next().next()
        };
        let active = kitty_enabled_for(&self.config);
        if self.kitty_active && !active {
            self.clear_kitty_placements();
        }
        self.kitty_active = active;
        self.save_config();
        let note = match self.config.cover_mode {
            CoverMode::Auto if detect_kitty_support(CoverMode::Auto) => " (Kitty detected)",
            CoverMode::Auto => " (no Kitty terminal)",
            CoverMode::Kitty => " (forced)",
            CoverMode::Off => "",
        };
        self.toast_success(format!(
            "Cover art: {}{}",
            self.config.cover_mode.label(),
            note
        ));
    }

    fn toggle_mouse(&mut self) {
        self.config.mouse = !self.config.mouse;
        self.save_config();
        self.toast_info(format!(
            "Mouse: {}",
            if self.config.mouse { "On" } else { "Off" }
        ));
    }

    fn cycle_cover_size(&mut self, step: i32) {
        let size = self.config.cover_size;
        self.config.cover_size = if step >= 0 {
            size.next()
        } else {
            size.next().next()
        };
        self.save_config();
        self.toast_success(format!("Cover size: {}", self.config.cover_size.label()));
    }

    fn toggle_sidebar(&mut self) {
        self.invalidate_hits();
        self.config.show_sidebar = !self.config.show_sidebar;
        self.save_config();
        self.toast_info(format!(
            "Sidebar: {}",
            if self.config.show_sidebar {
                "Shown"
            } else {
                "Hidden"
            }
        ));
    }

    fn toggle_right_panel(&mut self) {
        self.invalidate_hits();
        self.config.show_right_panel = !self.config.show_right_panel;
        self.save_config();
        self.toast_info(format!(
            "Now Playing panel: {}",
            if self.config.show_right_panel {
                "Shown"
            } else {
                "Hidden"
            }
        ));
    }

    fn cycle_sort(&mut self, step: i32) {
        // On the Albums list the same keys cycle the album sort instead.
        if self.view == View::Albums && self.detail.is_none() {
            self.config.album_sort_key = if step >= 0 {
                self.config.album_sort_key.next()
            } else {
                self.config.album_sort_key.prev()
            };
            self.save_config();
            self.rebuild_library_order();
            self.toast_success(format!(
                "Albums sort: {} {}",
                self.config.album_sort_key.label(),
                if self.config.album_sort_desc {
                    "↓"
                } else {
                    "↑"
                }
            ));
            return;
        }
        self.config.sort_key = if step >= 0 {
            self.config.sort_key.next()
        } else {
            self.config.sort_key.prev()
        };
        self.save_config();
        self.rebuild_library_order();
        self.toast_success(format!(
            "Sort: {} {}",
            self.config.sort_key.label(),
            if self.config.sort_desc { "↓" } else { "↑" }
        ));
    }

    fn toggle_sort_direction(&mut self) {
        if self.view == View::Albums && self.detail.is_none() {
            self.config.album_sort_desc = !self.config.album_sort_desc;
            self.save_config();
            self.rebuild_library_order();
            self.toast_info(format!(
                "Albums sort: {} {}",
                self.config.album_sort_key.label(),
                if self.config.album_sort_desc {
                    "descending"
                } else {
                    "ascending"
                }
            ));
            return;
        }
        self.config.sort_desc = !self.config.sort_desc;
        self.save_config();
        self.rebuild_library_order();
        self.toast_info(format!(
            "Sort: {} {}",
            self.config.sort_key.label(),
            if self.config.sort_desc {
                "descending"
            } else {
                "ascending"
            }
        ));
    }

    /// Re-sorts the library using the persisted sort settings without touching
    /// the playback queue or library cache.
    pub fn rebuild_library_order(&mut self) {
        let tracks = std::mem::take(&mut self.library.tracks);
        let mut library = Library::with_sort(tracks, self.config.sort_key, self.config.sort_desc);
        library.sort_albums(self.config.album_sort_key, self.config.album_sort_desc);
        self.library = library;
        if let Some(detail) = self.detail.clone() {
            let still_exists = match &detail {
                Detail::Album(key) => self.library.find_album(key).is_some(),
                Detail::Artist(name) => self.library.find_artist(name).is_some(),
            };
            if !still_exists {
                self.detail = None;
            }
        }
        self.filtered.dirty = true;
        for kind in [
            ListKind::Tracks,
            ListKind::Albums,
            ListKind::Artists,
            ListKind::Detail,
        ] {
            let cursor = self.cursor_mut(kind);
            cursor.selected = 0;
            cursor.offset = 0;
        }
        self.album_grid_offset_row = 0;
        self.reset_detail_scroll();
        self.prepare_lists();
    }

    fn cycle_album_view(&mut self) {
        self.cancel_scrollbar_drag();
        self.config.album_view = self.config.album_view.next();
        self.save_config();
        self.album_grid_offset_row = 0;
        let cursor = self.cursor_mut(ListKind::Albums);
        cursor.selected = 0;
        cursor.offset = 0;
        self.toast_info(format!("Albums view: {}", self.config.album_view.label()));
    }

    fn cycle_columns(&mut self) {
        self.config.columns = self.config.columns.next();
        self.save_config();
        self.toast_info(format!("Columns: {}", self.config.columns.label()));
    }

    fn cycle_visualizer(&mut self, step: i32) {
        let mode = self.config.visualizer_mode;
        self.config.visualizer_mode = if step >= 0 {
            mode.next()
        } else {
            let mut m = mode;
            for _ in 0..VisualizerMode::ALL.len() - 1 {
                m = m.next();
            }
            m
        };
        self.save_config();
        self.toast_success(format!(
            "Visualizer: {}",
            self.config.visualizer_mode.label()
        ));
    }

    fn cycle_fps(&mut self) {
        const FPS: [u16; 6] = [10, 15, 24, 30, 45, 60];
        let current = self.config.fps.clamp(10, 60);
        let idx = FPS.iter().position(|f| *f >= current).unwrap_or(0);
        let next = if FPS.get(idx) == Some(&current) {
            FPS[(idx + 1) % FPS.len()]
        } else {
            FPS[idx]
        };
        self.config.fps = next;
        self.save_config();
        self.toast_info(format!("Animation FPS: {next}"));
    }

    fn cycle_visualizer_fps(&mut self) {
        const FPS: [u16; 5] = [12, 18, 24, 30, 60];
        let idx = FPS
            .iter()
            .position(|f| *f > self.config.visualizer_fps)
            .unwrap_or(0);
        let next = FPS[idx];
        self.config.visualizer_fps = next;
        self.save_config();
        self.toast_info(format!("Visualizer FPS: {next}"));
    }

    fn cycle_density(&mut self) {
        self.config.density = self.config.density.next();
        self.save_config();
        self.toast_info(format!("Density: {}", self.config.density.label()));
    }

    fn cycle_mini_mode(&mut self) {
        self.invalidate_hits();
        self.config.mini_mode = self.config.mini_mode.next();
        self.save_config();
        self.toast_info(format!("Mini mode: {}", self.config.mini_mode.label()));
    }

    fn toggle_online(&mut self) {
        self.config.online = !self.config.online;
        self.save_config();
        // Allow a fresh lyrics attempt for the current track when re-enabled.
        if self.config.online {
            self.lyrics_attempted_id = None;
            if matches!(self.lyrics, LyricsState::NotFound | LyricsState::Error(_)) {
                self.lyrics = LyricsState::Idle;
            }
            self.cover_attempted = None;
            // Let albums that previously missed retry online lookup.
            self.album_cover_missing.clear();
            self.album_cover_pending.clear();
            self.album_cover_requests.clear();
        }
        self.toast_info(format!(
            "Online covers & lyrics: {}",
            if self.config.online { "On" } else { "Off" }
        ));
    }

    fn cycle_sidebar_width(&mut self, step: i32) {
        const WIDTHS: [u16; 7] = [18, 20, 22, 24, 26, 28, 30];
        self.config.sidebar_width = cycle_preset(&WIDTHS, self.config.sidebar_width, step);
        self.save_config();
        self.toast_info(format!("Sidebar width: {}", self.config.sidebar_width));
    }

    fn cycle_right_width(&mut self, step: i32) {
        const WIDTHS: [u16; 9] = [28, 30, 32, 34, 36, 38, 40, 42, 44];
        self.config.right_panel_width = cycle_preset(&WIDTHS, self.config.right_panel_width, step);
        self.save_config();
        self.toast_info(format!(
            "Now Playing panel width: {}",
            self.config.right_panel_width
        ));
    }

    pub fn toggle_focus_mode(&mut self) {
        self.invalidate_hits();
        self.focus_mode = !self.focus_mode;
        if self.config.theme == "from_cover" {
            // Entering adopts the cover palette (or the preset when there is
            // none); leaving restores the normal theme.
            self.apply_theme();
        }
        if self.focus_mode {
            self.search_focused = false;
            self.toast_info(format!(
                "Focus Mode · {} or Esc to exit",
                self.config.keys.focus_mode
            ));
        }
    }

    /// Updates terminal cell metrics (from `TIOCGWINSZ` via crossterm).
    /// A change invalidates the placed image so it is re-encoded at the new
    /// size; the raw bytes are kept, so no file or tag parsing is repeated.
    pub fn set_cell_size(&mut self, cell: CellSize) {
        if self.cell_size == cell {
            return;
        }
        self.cell_size = cell;
        self.redraw_requested = true;
        self.clear_kitty_placements();
        // Keep cover_target and the raw bytes: prepare() sees the geometry
        // change, re-decodes from the cached bytes and re-places the artwork.
        self.cover_attempted = None;
        self.cover_image = None;
        // Decoded grid images are geometry-specific; their source bytes stay
        // cached so each visible tile can be re-decoded at the new cell size.
        self.album_cover_images.clear();
    }

    /// Ratatui clears every image on a viewport change. Retain cached pixels.
    pub fn invalidate_placement(&mut self) {
        self.clear_kitty_placements();
        self.invalidate_hits();
    }

    fn clear_kitty_placements(&mut self) {
        self.invalidate_active_cover();
        for (_, placed) in self.album_grid_placed.drain() {
            self.kitty_pre_out
                .push_str(&kitty_delete_sequence(Some(placed.image_id)));
        }
    }

    fn invalidate_album_covers(&mut self) {
        self.clear_kitty_placements();
        self.album_grid_slots.clear();
        self.album_detail_slot = None;
        self.album_cover_image_ids.clear();
        self.next_album_kitty_id = KITTY_IMAGE_ID + 1;
        self.album_cover_bytes.clear();
        self.album_cover_images.clear();
        self.album_cover_requests.clear();
        self.album_cover_pending.clear();
        self.album_cover_missing.clear();
    }

    pub fn layout_options(&self) -> crate::ui::LayoutOptions {
        crate::ui::LayoutOptions {
            show_sidebar: self.config.show_sidebar,
            show_right: self.config.show_right_panel,
            cover_size: self.config.cover_size,
            cell: self.cell_size,
            sidebar_width: self.config.sidebar_width,
            right_width: self.config.right_panel_width,
            mini: self.config.mini_mode,
            density: self.config.density,
            focus: self.focus_mode,
        }
    }

    fn submit_add_folder(&mut self, input: &str) {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            self.toast_error("Enter a folder path");
            return;
        }
        let expanded = expand_tilde(trimmed);
        let absolute = if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&expanded))
                .unwrap_or(expanded)
        };
        if !absolute.is_dir() {
            self.toast_error(format!("Not a folder: {}", absolute.display()));
            return;
        }
        let existing = self.effective_music_dirs();
        if existing.iter().any(|dir| dir == &absolute) {
            self.modal = None;
            self.toast_warn("Folder is already in the library");
            return;
        }
        let display = compress_home(&absolute);
        if let Some(dirs) = &mut self.session_dirs {
            dirs.push(absolute);
            self.modal = None;
            self.toast_success(format!("Added folder (this session): {display}"));
        } else {
            let stored = PathBuf::from(&display);
            self.config.music_dirs.push(stored);
            self.save_config();
            self.modal = None;
            self.toast_success(format!("Added folder: {display}"));
        }
        if !self.start_scan(false) {
            self.pending_scan_force = Some(false);
        }
    }

    /// Sets the Soulseek download folder. An empty input removes the
    /// override and restores the default folder under the data directory.
    fn submit_soulseek_dir(&mut self, input: &str) {
        if self.soulseek_download_busy || self.soulseek_busy {
            self.toast_warn("Wait for Soulseek to finish before changing the folder");
            return;
        }
        let trimmed = input.trim();
        if trimmed.is_empty() {
            self.config.soulseek_download_dir = None;
            self.save_config();
            self.modal = None;
            self.finish_download_dir_change("default folder");
            return;
        }
        let expanded = expand_tilde(trimmed);
        let absolute = if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&expanded))
                .unwrap_or(expanded)
        };
        // Downloads land in a fresh folder more often than in a music
        // library, so a missing directory is created instead of rejected.
        if std::fs::create_dir_all(&absolute).is_err() {
            self.toast_error(format!(
                "Could not use folder: {}",
                compress_home(&absolute)
            ));
            return;
        }
        let display = compress_home(&absolute);
        self.config.soulseek_download_dir = Some(PathBuf::from(&display));
        self.save_config();
        self.modal = None;
        self.finish_download_dir_change(&display);
    }

    fn finish_download_dir_change(&mut self, display: &str) {
        if self.soulseek_session.take().is_some() {
            self.toast_info("Folder changed. Reconnect with F6 to apply it");
        } else if soulseek::external_selected(&self.paths.config_dir) {
            self.toast_info("Library watch path changed. Set the destination in external slskd");
        } else {
            self.toast_success(format!("Soulseek downloads: {display}"));
        }
    }

    fn remove_music_folder(&mut self, index: usize) {
        if let Some(dirs) = &mut self.session_dirs {
            if index >= dirs.len() {
                return;
            }
            let removed = dirs.remove(index);
            self.toast_info(format!(
                "Removed folder (this session): {}",
                compress_home(&removed)
            ));
        } else {
            if index >= self.config.music_dirs.len() {
                return;
            }
            let removed = self.config.music_dirs.remove(index);
            self.save_config();
            self.toast_info(format!(
                "Removed folder: {}",
                compress_home(&expand_tilde(&removed.to_string_lossy()))
            ));
        }
        if !self.start_scan(false) {
            self.pending_scan_force = Some(false);
        }
    }

    fn cycle_crossfade(&mut self, step: i32) {
        let current = match self.config.crossfade_seconds {
            seconds @ 1..=3 => i32::from(seconds),
            _ => 0,
        };
        self.config.crossfade_seconds = (current + step.signum()).rem_euclid(4) as u8;
        self.save_config();
    }

    fn cycle_setting(&mut self, step: i32) {
        let sel = self.selected(ListKind::Settings);
        let Some(row) = self.settings_rows().get(sel).cloned() else {
            return;
        };
        match row {
            SettingsRow::Theme => self.cycle_theme(step),
            SettingsRow::CoverMode => self.cycle_cover_mode(step),
            SettingsRow::CoverSize => self.cycle_cover_size(step),
            SettingsRow::Sidebar => self.toggle_sidebar(),
            SettingsRow::SidebarWidth => self.cycle_sidebar_width(step),
            SettingsRow::RightPanel => self.toggle_right_panel(),
            SettingsRow::RightPanelWidth => self.cycle_right_width(step),
            SettingsRow::Columns => self.cycle_columns(),
            SettingsRow::Crossfade => self.cycle_crossfade(step),
            SettingsRow::Visualizer => self.cycle_visualizer(step),
            SettingsRow::VisualizerFps => self.cycle_visualizer_fps(),
            SettingsRow::Fps => self.cycle_fps(),
            SettingsRow::Density => self.cycle_density(),
            SettingsRow::MiniMode => self.cycle_mini_mode(),
            SettingsRow::Online => self.toggle_online(),
            SettingsRow::Mouse => self.toggle_mouse(),
            _ => {}
        }
    }

    fn activate_setting(&mut self) {
        let sel = self.selected(ListKind::Settings);
        let Some(row) = self.settings_rows().get(sel).cloned() else {
            return;
        };
        match row {
            SettingsRow::Theme => self.cycle_theme(1),
            SettingsRow::CoverMode => self.cycle_cover_mode(1),
            SettingsRow::CoverSize => self.cycle_cover_size(1),
            SettingsRow::Sidebar => self.toggle_sidebar(),
            SettingsRow::SidebarWidth => self.cycle_sidebar_width(1),
            SettingsRow::RightPanel => self.toggle_right_panel(),
            SettingsRow::RightPanelWidth => self.cycle_right_width(1),
            SettingsRow::Columns => self.cycle_columns(),
            SettingsRow::Crossfade => self.cycle_crossfade(1),
            SettingsRow::Visualizer => self.cycle_visualizer(1),
            SettingsRow::VisualizerFps => self.cycle_visualizer_fps(),
            SettingsRow::Fps => self.cycle_fps(),
            SettingsRow::Density => self.cycle_density(),
            SettingsRow::MiniMode => self.cycle_mini_mode(),
            SettingsRow::Online => self.toggle_online(),
            SettingsRow::Mouse => self.toggle_mouse(),
            SettingsRow::Folder(_) => {}
            SettingsRow::AddFolder => {
                self.modal = Some(Modal::AddFolder {
                    input: String::new(),
                });
            }
            SettingsRow::Rescan => {
                if self.start_scan(true) {
                    self.toast_info("Scanning library…");
                } else {
                    self.toast_info("Scan already in progress");
                }
            }
            SettingsRow::SoulseekDir => {
                let input = self
                    .config
                    .soulseek_download_dir
                    .as_ref()
                    .map(|dir| compress_home(dir))
                    .unwrap_or_default();
                self.modal = Some(Modal::SoulseekDir { input });
            }
            SettingsRow::Help => self.open_help(),
        }
    }

    // ------------------------------------------------------------------ scan

    fn start_scan(&mut self, force: bool) -> bool {
        if self.scan.scanning {
            return false;
        }
        self.scan = ScanStatus {
            scanning: true,
            total: 0,
            scanned: 0,
        };
        let roots = self.effective_music_dirs();
        let cache_path = self.paths.cache_file();
        let tx = self.tx.clone();
        spawn_scan(roots, force, Some(cache_path), move |event| {
            let _ = tx.send(AppEvent::Scan(event));
        });
        true
    }

    fn handle_scan_event(&mut self, event: ScanEvent) {
        match event {
            ScanEvent::Started { total } => {
                self.scan.scanning = true;
                self.scan.total = total;
                self.scan.scanned = 0;
            }
            ScanEvent::Progress { scanned, total } => {
                self.scan.scanning = true;
                self.scan.scanned = scanned;
                self.scan.total = total;
            }
            ScanEvent::Finished {
                renamed,
                tracks,
                scanned_files,
                errors,
                took,
                warnings,
            } => {
                self.scan.scanning = false;
                if self
                    .favorites
                    .follow_renames(&self.paths.config_dir.join("favorites.json"), &renamed)
                    .is_err()
                {
                    self.toast_warn("Could not update favorites after rename");
                }
                self.scan.scanned = scanned_files;
                self.scan.total = scanned_files;
                let count = tracks.len();
                let mut library =
                    Library::with_sort(tracks, self.config.sort_key, self.config.sort_desc);
                library.sort_albums(self.config.album_sort_key, self.config.album_sort_desc);
                self.refresh_queue_tracks_with(&library);
                if let Some(detail) = self.detail.clone() {
                    let still_exists = match &detail {
                        Detail::Album(key) => library.find_album(key).is_some(),
                        Detail::Artist(name) => library.find_artist(name).is_some(),
                    };
                    if !still_exists {
                        self.detail = None;
                    }
                }
                self.library = library;
                if let Some(Modal::Catalog(browser)) = &mut self.modal
                    && let Some(page) = &mut browser.page
                {
                    let page = std::sync::Arc::make_mut(page);
                    page.reconcile(&self.library.tracks);
                    browser.message = page.status_message();
                }
                self.invalidate_album_covers();
                self.filtered.dirty = true;
                self.prepare_lists();
                if let Some(state) = self.pending_restore.take() {
                    let ids: HashSet<&str> =
                        self.library.tracks.iter().map(|t| t.id.as_str()).collect();
                    let verified = state.queue.iter().any(|id| ids.contains(id.as_str()));
                    if verified {
                        let _ = self.restore_queue_from_state(&state, true);
                    } else {
                        // The scan could not account for any queued track
                        // (it failed or found nothing): keep the deferred
                        // snapshot so the session survives until a later
                        // scan can restore it.
                        self.pending_restore = Some(state);
                    }
                }
                if let Some(idx) = self.current
                    && !self.active
                    && let Some(dur) = self.queue.get(idx).map(|track| track.duration)
                {
                    self.duration = dur;
                    if self.duration > 0.0 {
                        self.position = self.position.min(self.duration);
                    }
                }
                if let Some(warning) = warnings.first() {
                    self.toast_warn(warning.clone());
                } else if errors > 0 {
                    self.toast_warn(format!(
                        "Library updated: {count} tracks · {errors} unreadable · {:.1}s",
                        took.as_secs_f64()
                    ));
                } else {
                    self.toast_success(format!(
                        "Library updated: {count} tracks · {:.1}s",
                        took.as_secs_f64()
                    ));
                }
                self.state_dirty = true;
                if let Some(force) = self.pending_scan_force.take() {
                    let _ = self.start_scan(force);
                }
            }
        }
    }

    fn refresh_queue_tracks_with(&mut self, library: &Library) {
        let mut map: HashMap<&str, &Track> = HashMap::with_capacity(library.tracks.len());
        for track in &library.tracks {
            map.insert(track.id.as_str(), track);
        }
        for item in &mut self.queue {
            if let Some(found) = map.get(item.id.as_str()) {
                *item = (*found).clone();
            }
        }
    }

    /// Restores queue/current/position from persisted state. Returns `false`
    /// when the queue references tracks that are not in the library yet.
    fn restore_queue_from_state(&mut self, state: &PersistedState, commit_empty: bool) -> bool {
        let mut map: HashMap<&str, usize> = HashMap::with_capacity(self.library.tracks.len());
        for (idx, track) in self.library.tracks.iter().enumerate() {
            map.insert(track.id.as_str(), idx);
        }
        let mut new_queue = Vec::new();
        let mut old_to_new: Vec<Option<usize>> = Vec::with_capacity(state.queue.len());
        for id in &state.queue {
            if let Some(&lib_idx) = map.get(id.as_str()) {
                old_to_new.push(Some(new_queue.len()));
                new_queue.push(self.library.tracks[lib_idx].clone());
            } else {
                old_to_new.push(None);
            }
        }
        if new_queue.is_empty() && !state.queue.is_empty() && !commit_empty {
            return false;
        }
        let current = state
            .current
            .and_then(|old| old_to_new.get(old).copied().flatten());
        self.queue = new_queue;
        self.current = current;
        self.active = false;
        self.paused = true;
        self.ended = false;
        self.awaiting_load = false;
        self.pending_seek = None;
        self.in_flight_seek = None;
        self.lyric_seek_anchor = None;
        self.position = if self.current.is_some() {
            state.position.max(0.0)
        } else {
            0.0
        };
        if let Some(idx) = self.current {
            self.duration = self.queue.get(idx).map(|t| t.duration).unwrap_or(0.0);
            if self.duration > 0.0 {
                self.position = self.position.min(self.duration);
            }
        } else {
            self.duration = 0.0;
        }
        self.rebuild_shuffle_order();
        self.state_dirty = false;
        true
    }

    // -------------------------------------------------------------- playback

    fn play_from_list(&mut self, tracks: Vec<Track>, start: usize) {
        if tracks.is_empty() {
            return;
        }
        self.cancel_deferred_restore();
        self.crate_autoplay = false;
        self.queue = tracks;
        let start = start.min(self.queue.len() - 1);
        self.current = Some(start);
        self.rebuild_shuffle_order();
        self.start_current(false, None);
    }

    fn jump_to_queue_index(&mut self, index: usize, start: Option<f64>) {
        if index >= self.queue.len() {
            return;
        }
        self.current = Some(index);
        self.start_current(false, start);
    }

    fn start_current(&mut self, paused: bool, start: Option<f64>) {
        self.sync_visualizer_process(false);
        self.cancel_crossfade();
        self.crossfade_failed = false;
        let Some(index) = self.current else {
            return;
        };
        let Some(track) = self.queue.get(index).cloned() else {
            self.current = None;
            return;
        };
        let start_pos = start.unwrap_or(0.0).max(0.0);
        self.duration = track.duration.max(0.0);
        self.position = if self.duration > 0.0 {
            start_pos.min(self.duration)
        } else {
            start_pos
        };
        self.paused = paused;
        self.ended = false;
        self.awaiting_load = true;
        self.pending_seek = None;
        self.in_flight_seek = None;
        self.lyric_seek_anchor = None;
        let resolver = DefaultResolver;
        match resolver.resolve(&track.source) {
            Ok(media) => {
                if self.mpv_error.is_some() || self.player.is_finished() {
                    let generation = self.next_player_generation;
                    self.next_player_generation = generation.wrapping_add(1);
                    let tx = self.tx.clone();
                    let replacement = Player::spawn(self.volume, self.muted, move |event| {
                        let _ = tx.send(AppEvent::Deck { generation, event });
                    });
                    self.sync_visualizer_process(false);
                    self.player_generation = generation;
                    let old = std::mem::replace(&mut self.player, replacement);
                    // Reap at most one retiring child; its events carry the old generation.
                    if let Some(mut other) = self.retiring_player.take() {
                        other.shutdown();
                    }
                    self.retire_player(old);
                    self.mpv_error = None;
                }
                self.active = true;
                self.load_deadline = Some(Instant::now() + LOAD_TIMEOUT);
                let start_opt = (start_pos > 0.0).then_some(start_pos);
                self.player.play(media, start_opt, paused);
            }
            Err(err) => {
                self.player.stop();
                self.active = false;
                self.paused = true;
                self.ended = false;
                self.awaiting_load = false;
                self.load_deadline = None;
                self.duration = track.duration.max(0.0);
                self.position = 0.0;
                self.toast_error(format!("Cannot play: {err}"));
            }
        }
        self.state_dirty = true;
    }

    pub(crate) fn media_skip_capabilities(&self) -> (bool, bool) {
        (
            self.compute_next().is_some(),
            self.active || self.compute_prev().is_some(),
        )
    }

    pub(crate) fn handle_media_control(&mut self, command: crate::mpris::Control) {
        use crate::mpris::Control;
        match command {
            Control::Next if self.compute_next().is_some() => self.next_track(),
            Control::Previous if self.active || self.compute_prev().is_some() => self.prev_track(),
            Control::PlayPause if !self.queue.is_empty() => self.toggle_play(),
            Control::Play if !self.queue.is_empty() && (!self.active || self.paused) => {
                self.toggle_play();
            }
            Control::Pause if self.active && !self.paused => self.toggle_play(),
            Control::Stop if self.active => {
                self.cancel_crossfade();
                self.lyric_seek_anchor = None;
                self.player.stop();
                self.active = false;
                self.paused = true;
                self.ended = false;
                self.awaiting_load = false;
                self.position = 0.0;
                self.pending_seek = None;
                self.in_flight_seek = None;
                self.state_dirty = true;
            }
            Control::Seek { micros } if self.active && self.duration > 0.0 => {
                self.seek_relative(micros as f64 / 1_000_000.0);
            }
            Control::SetPosition { id, micros }
                if self.active && crate::mpris::track_id(self).as_deref() == Some(id.as_str()) =>
            {
                let position = micros as f64 / 1_000_000.0;
                if (0.0..=self.duration).contains(&position) {
                    self.seek_absolute(position);
                }
            }
            Control::SetVolume { volume } if volume.is_finite() => {
                self.set_volume((volume.clamp(0.0, 1.0) * 100.0).round() as u8);
                if self.muted && volume > 0.0 {
                    self.toggle_mute();
                }
            }
            Control::SetShuffle { shuffle } if self.shuffle != shuffle => self.toggle_shuffle(),
            Control::SetLoop { mode } if self.repeat != mode => {
                self.repeat = mode;
                self.state_dirty = true;
            }
            _ => return,
        }
        self.redraw_requested = true;
    }

    fn toggle_play(&mut self) {
        if self.modal.is_some() {
            return;
        }
        if self.active {
            let paused = !self.paused;
            self.paused = paused;
            self.last_tick = Instant::now();
            self.player.set_pause(paused);
            if paused {
                self.cancel_crossfade();
            }
            self.state_dirty = true;
            return;
        }
        if self.current.is_none() && !self.queue.is_empty() {
            self.current = Some(0);
        }
        if self.current.is_some() {
            let resume = if self.position > 0.0
                && (self.duration <= 0.0 || self.position < self.duration - 0.25)
            {
                Some(self.position)
            } else {
                None
            };
            self.start_current(false, resume);
        } else {
            self.toast_info("Queue is empty — press Enter on a track or a to add it");
        }
    }

    fn next_after(&self, cur: Option<usize>, wrap: bool) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        if self.shuffle && self.shuffle_order.len() == len {
            let order = &self.shuffle_order;
            if let Some(c) = cur
                && let Some(pos) = order.iter().position(|&i| i == c)
            {
                if pos + 1 < len {
                    return Some(order[pos + 1]);
                }
                return if wrap { Some(order[0]) } else { None };
            }
            return Some(order[0]);
        }
        match cur {
            Some(c) if c + 1 < len => Some(c + 1),
            Some(_) => {
                if wrap {
                    Some(0)
                } else {
                    None
                }
            }
            None => Some(0),
        }
    }

    fn compute_next(&self) -> Option<usize> {
        self.next_after(self.current, self.repeat != RepeatMode::Off)
    }

    fn crossfade_length(&self) -> Option<f64> {
        match self.config.crossfade_seconds {
            seconds @ 1..=3 => Some(f64::from(seconds)),
            _ => None,
        }
    }

    fn crossfade_target(&self) -> Option<(usize, &Track)> {
        let seconds = self.crossfade_length()?;
        if self.repeat == RepeatMode::One {
            return None;
        }
        let current = self.active_track()?;
        let index = self.compute_next()?;
        let next = self.queue.get(index)?;
        let suitable = |track: &Track| {
            matches!(track.source, TrackSource::Local { .. })
                && track.duration > seconds * 2.0
                && track.duration.is_finite()
        };
        (next.id != current.id && suitable(current) && suitable(next)).then_some((index, next))
    }

    fn incoming_matches_next(&self) -> bool {
        self.incoming_deck.as_ref().is_some_and(|deck| {
            self.crossfade_target()
                .is_some_and(|(index, track)| index == deck.index && track.id == deck.track_id)
        })
    }

    fn retire_player(&mut self, mut player: Player) {
        player.request_shutdown();
        // Never start another incoming deck before the previous worker is
        // reaped. This keeps at most two mpv children alive.
        debug_assert!(self.retiring_player.is_none());
        self.retiring_player = Some(player);
    }

    fn cancel_crossfade(&mut self) {
        if let Some(deck) = self.incoming_deck.take() {
            if deck.phase == FadePhase::Mixing {
                // Stop both gain ramps before restoring the selected track.
                deck.player.set_gain(0.0);
                self.player.set_gain(1.0);
            }
            self.retire_player(deck.player);
        }
    }

    fn fail_crossfade(&mut self) {
        self.crossfade_failed = true;
        self.cancel_crossfade();
    }

    fn update_crossfade(&mut self) {
        if self
            .retiring_player
            .as_ref()
            .is_some_and(Player::is_finished)
        {
            self.retiring_player = None;
        }
        let Some(seconds) = self.crossfade_length() else {
            self.cancel_crossfade();
            return;
        };
        if !self.is_playing() || self.awaiting_load || self.in_flight_seek.is_some() {
            self.cancel_crossfade();
            return;
        }
        let remaining = self.duration - self.position;
        if let Some(deck) = self.incoming_deck.as_ref() {
            if !self.incoming_matches_next() {
                self.cancel_crossfade();
            } else if remaining <= seconds - CROSSFADE_START_TOLERANCE
                && deck.phase != FadePhase::Mixing
            {
                // Never turn a delayed, failed or stalled preload into a
                // short artificial fade. The normal EOF path still works.
                self.fail_crossfade();
            } else if remaining <= seconds && deck.phase == FadePhase::Ready {
                let deck = self.incoming_deck.as_mut().unwrap();
                deck.phase = FadePhase::Starting;
                deck.player.set_pause(false);
            }
            return;
        }

        if self.crossfade_failed
            || self.retiring_player.is_some()
            || !(seconds..=seconds + CROSSFADE_PRELOAD_LEAD).contains(&remaining)
        {
            return;
        }
        let Some((index, track)) = self.crossfade_target() else {
            return;
        };
        let Ok(media) = DefaultResolver.resolve(&track.source) else {
            self.crossfade_failed = true;
            return;
        };
        let track_id = track.id.clone();
        let duration = track.duration;
        let generation = self.next_player_generation;
        self.next_player_generation = generation.wrapping_add(1);
        let tx = self.tx.clone();
        let player = Player::spawn_with_gain(self.volume, self.muted, 0.0, move |event| {
            let _ = tx.send(AppEvent::Deck { generation, event });
        });
        player.play(media, None, true);
        self.incoming_deck = Some(IncomingDeck {
            player,
            generation,
            index,
            track_id,
            phase: FadePhase::Loading,
            position: 0.0,
            duration,
        });
    }

    fn handle_incoming_deck(&mut self, generation: u64, event: PlayerEvent) {
        let Some(seconds) = self.crossfade_length() else {
            return;
        };
        let Some(deck) = self
            .incoming_deck
            .as_mut()
            .filter(|d| d.generation == generation)
        else {
            return;
        };
        let event = match event {
            PlayerEvent::ForLoad(id, event) if deck.player.is_current_load(id) => *event,
            PlayerEvent::ForLoad(..) => return,
            event => event,
        };
        match event {
            PlayerEvent::FileLoaded if deck.phase == FadePhase::Loading => {
                deck.phase = FadePhase::Ready;
            }
            PlayerEvent::Duration(duration) if duration.is_finite() && duration > 0.0 => {
                deck.duration = duration;
            }
            PlayerEvent::TimePos(position) if position.is_finite() && position >= 0.0 => {
                deck.position = position;
                if deck.phase == FadePhase::Starting && position > 0.0 {
                    let remaining = self.duration - self.position;
                    if !self.is_playing()
                        || !self.incoming_matches_next()
                        || remaining <= seconds - CROSSFADE_START_TOLERANCE
                        || self.incoming_deck.as_ref().unwrap().duration <= seconds
                    {
                        self.fail_crossfade();
                        return;
                    }
                    // Both workers share the same Instant. Begin only once
                    // the incoming engine is actually advancing audio.
                    let start = Instant::now();
                    let duration = Duration::from_secs_f64(remaining.min(seconds));
                    let deck = self.incoming_deck.as_mut().unwrap();
                    deck.phase = FadePhase::Mixing;
                    self.player.fade(FadeDirection::Out, start, duration);
                    deck.player.fade(FadeDirection::In, start, duration);
                }
            }
            PlayerEvent::FileEnded { .. } | PlayerEvent::Error(_) => self.fail_crossfade(),
            _ => {}
        }
    }

    fn promote_crossfade(&mut self) -> bool {
        if !self.incoming_matches_next()
            || !self
                .incoming_deck
                .as_ref()
                .is_some_and(|deck| deck.phase == FadePhase::Mixing)
        {
            self.cancel_crossfade();
            return false;
        }
        let deck = self.incoming_deck.take().unwrap();
        let old = std::mem::replace(&mut self.player, deck.player);
        self.retire_player(old);
        self.sync_visualizer_process(false);
        self.player_generation = deck.generation;
        self.lyric_seek_anchor = None;
        self.current = Some(deck.index);
        self.duration = deck.duration;
        self.position = deck.position.min(deck.duration);
        self.last_tick = Instant::now();
        self.paused = false;
        self.ended = false;
        self.awaiting_load = false;
        self.load_deadline = None;
        self.active = true;
        self.pending_seek = None;
        self.in_flight_seek = None;
        self.mpv_error = None;
        self.crossfade_failed = false;
        self.state_dirty = true;
        self.player.set_gain(1.0);
        true
    }

    fn compute_prev(&self) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        let Some(cur) = self.current else {
            return Some(0);
        };
        if self.shuffle && self.shuffle_order.len() == len {
            let order = &self.shuffle_order;
            if let Some(pos) = order.iter().position(|&i| i == cur) {
                if pos > 0 {
                    return Some(order[pos - 1]);
                }
                return if self.repeat != RepeatMode::Off {
                    Some(order[len - 1])
                } else {
                    None
                };
            }
        }
        if cur > 0 {
            Some(cur - 1)
        } else if self.repeat != RepeatMode::Off {
            Some(len - 1)
        } else {
            None
        }
    }

    /// Queue indices that will play after the current track (for "Up Next").
    pub fn up_next(&self, limit: usize) -> Vec<usize> {
        if self.queue.is_empty() || self.repeat == RepeatMode::One {
            return Vec::new();
        }
        let wrap = self.repeat == RepeatMode::All;
        let mut out = Vec::new();
        let mut cur = self.current;
        let mut guard = 0usize;
        let max_guard = self.queue.len().min(64) + 2;
        while out.len() < limit && guard < max_guard {
            guard += 1;
            let Some(next) = self.next_after(cur, wrap) else {
                break;
            };
            if let Some(first) = out.first().copied() {
                if Some(next) == self.current || next == first {
                    break;
                }
            } else if Some(next) == self.current && cur.is_some() {
                break;
            }
            out.push(next);
            cur = Some(next);
        }
        out
    }

    fn next_track(&mut self) {
        self.extend_crate_tail();
        if self.radio_enabled
            && self.active
            && !self.awaiting_load
            && self.duration.is_finite()
            && self.duration > 0.0
            && self.position < self.duration * 0.75
            && let Some(id) = self.active_track().map(|track| track.id.clone())
        {
            Self::remember_radio(&mut self.radio_skips, id, 24);
        }
        if let Some(next) = self.compute_next() {
            self.jump_to_queue_index(next, None);
        } else {
            self.toast_info("End of queue");
        }
    }

    fn prev_track(&mut self) {
        if self.active && !self.awaiting_load && self.position > 3.0 {
            self.seek_absolute(0.0);
            return;
        }
        if let Some(prev) = self.compute_prev() {
            self.jump_to_queue_index(prev, None);
        } else if self.active {
            self.seek_absolute(0.0);
        }
    }

    fn on_track_ended(&mut self) {
        self.awaiting_load = false;
        self.extend_crate_tail();
        if self.repeat == RepeatMode::One && self.current.is_some() {
            self.start_current(false, None);
            return;
        }
        if let Some(next) = self.compute_next() {
            self.jump_to_queue_index(next, None);
        } else {
            self.active = false;
            self.ended = true;
            self.paused = true;
            if self.duration > 0.0 {
                self.position = self.duration;
            }
            self.state_dirty = true;
        }
    }

    fn handle_player_event(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::ForLoad(id, inner) => {
                if self.active && self.player.is_current_load(id) {
                    // A rejected loadfile does not necessarily unload the
                    // previous item. Never strand audible playback behind an error.
                    if matches!(*inner, PlayerEvent::Error(_)) {
                        self.player.stop();
                    }
                    self.handle_player_event(*inner);
                }
            }
            PlayerEvent::TimePos(position) => {
                if self.active && !self.awaiting_load && position.is_finite() && position >= 0.0 {
                    if let Some(seek) = self.in_flight_seek.as_mut() {
                        // Older samples are useful on failure but must not move
                        // the thumb away from the latest requested position.
                        seek.fallback = position;
                    } else {
                        self.apply_player_position(position, Instant::now());
                    }
                }
            }
            PlayerEvent::SeekFinished {
                id,
                position,
                success,
            } => {
                self.finish_seek(id, position, success, Instant::now());
            }
            PlayerEvent::Duration(duration) => {
                if duration.is_finite() && duration > 0.0 {
                    self.duration = duration;
                }
            }
            PlayerEvent::Pause(paused) => {
                if self.active && !self.awaiting_load && self.paused != paused {
                    self.last_tick = Instant::now();
                    self.paused = paused;
                }
            }
            PlayerEvent::Volume(volume) => {
                if volume.is_finite() {
                    self.volume = volume.round().clamp(0.0, 100.0) as u8;
                }
            }
            PlayerEvent::Mute(muted) => self.muted = muted,
            PlayerEvent::FileLoaded => {
                if !self.active || !self.awaiting_load {
                    return;
                }
                self.last_tick = Instant::now();
                self.mpv_error = None;
                self.awaiting_load = false;
                self.load_deadline = None;
                self.active = true;
                self.ended = false;
                if let Some(seek) = self.pending_seek.take() {
                    self.begin_seek(seek, self.position, Instant::now());
                }
            }
            PlayerEvent::FileEnded { reason, detail } => {
                if !self.active || self.current.is_none() {
                    return;
                }
                self.in_flight_seek = None;
                self.lyric_seek_anchor = None;
                match reason.as_str() {
                    "eof" => {
                        // Older mpv releases may not report playlist IDs.
                        // Do not advance a selection that hasn't loaded yet.
                        if self.awaiting_load {
                            return;
                        }
                        if !self.promote_crossfade() {
                            self.on_track_ended();
                        }
                    }
                    "error" => {
                        self.cancel_crossfade();
                        self.active = false;
                        self.paused = true;
                        self.ended = true;
                        self.awaiting_load = false;
                        self.load_deadline = None;
                        // mpv names the failure ("loading failed", "demux
                        // probing failed", …); surface it instead of hiding
                        // the cause behind a generic message.
                        let cause = detail.as_deref().unwrap_or("unknown mpv error");
                        self.toast_error(format!("Playback error: {cause}"));
                    }
                    _ => {
                        // "stop" and friends end the *previous* file when a
                        // new loadfile replaces it, so while a load is
                        // pending they must not cancel the wait. The new
                        // file-loaded (or the watchdog) resolves it. When no
                        // load is pending there is nothing to clear either:
                        // every stop path already resets the state itself.
                    }
                }
            }
            PlayerEvent::Error(message) => {
                self.cancel_crossfade();
                self.in_flight_seek = None;
                self.lyric_seek_anchor = None;
                self.active = false;
                self.paused = true;
                self.awaiting_load = false;
                self.load_deadline = None;
                self.mpv_error = Some(message.clone());
                append_error_log(&self.paths.config_dir, &message);
                self.toast_error(message);
            }
        }
    }

    fn apply_player_position(&mut self, position: f64, now: Instant) {
        if position.is_finite() && position >= 0.0 {
            self.last_tick = now;
            self.position = if self.duration > 0.0 {
                position.min(self.duration)
            } else {
                position
            };
        }
    }

    fn begin_seek(&mut self, position: f64, fallback: f64, now: Instant) {
        let id = self.next_seek_id;
        // mpv request IDs are signed and 0 is reserved for untracked replies.
        self.next_seek_id = id % i64::MAX as u64 + 1;
        self.in_flight_seek = Some(InFlightSeek {
            id,
            target: position,
            fallback,
            deadline: now + SEEK_TIMEOUT,
            queued: None,
        });
        self.player.seek_absolute_tracked(position, id);
    }

    fn finish_seek(&mut self, id: u64, position: Option<f64>, success: bool, now: Instant) {
        if !self
            .in_flight_seek
            .as_ref()
            .is_some_and(|seek| seek.id == id)
        {
            return;
        }
        let seek = self.in_flight_seek.take().unwrap();
        self.last_tick = now;
        if let Some(next) = seek.queued {
            self.begin_seek(next, position.unwrap_or(seek.fallback), now);
        } else {
            if !success {
                self.lyric_seek_anchor = None;
            }
            if let Some(actual) = position.or_else(|| (!success).then_some(seek.fallback)) {
                self.apply_player_position(actual, now);
            }
        }
        self.redraw_requested = true;
    }

    fn seek_absolute(&mut self, seconds: f64) {
        if !seconds.is_finite() || self.current.is_none() {
            return;
        }
        self.lyric_seek_anchor = None;
        self.cancel_crossfade();
        let max = if self.duration > 0.0 {
            self.duration
        } else {
            f64::MAX
        };
        let position = seconds.clamp(0.0, max);
        let fallback = self.position;
        let now = Instant::now();
        self.position = position;
        self.last_tick = now;
        if self.active {
            if self.awaiting_load {
                self.pending_seek = Some(position);
            } else if let Some(seek) = self.in_flight_seek.as_mut() {
                seek.queued = (position != seek.target).then_some(position);
            } else {
                self.begin_seek(position, fallback, now);
            }
        }
        self.state_dirty = true;
    }

    fn seek_relative(&mut self, delta: f64) {
        if self.current.is_none() {
            return;
        }
        self.seek_absolute(self.position + delta);
    }

    fn set_volume(&mut self, volume: u8) {
        let volume = volume.min(100);
        if volume != self.volume {
            self.volume = volume;
            self.player.set_volume(volume);
            if let Some(deck) = self.incoming_deck.as_ref() {
                deck.player.set_volume(volume);
            }
            self.state_dirty = true;
            self.toast_info(format!("Volume: {volume}%"));
        }
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.player.set_mute(self.muted);
        if let Some(deck) = self.incoming_deck.as_ref() {
            deck.player.set_mute(self.muted);
        }
        self.state_dirty = true;
        self.toast_info(if self.muted { "Muted" } else { "Sound on" });
    }

    fn cycle_repeat(&mut self) {
        self.repeat = self.repeat.next();
        self.state_dirty = true;
        self.toast_info(format!("Repeat: {}", self.repeat.label()));
    }

    fn rebuild_shuffle_order(&mut self) {
        if !self.shuffle {
            self.shuffle_order.clear();
            return;
        }
        let len = self.queue.len();
        let mut order: Vec<usize> = (0..len).collect();
        shuffle_indices(&mut order, &mut self.rng_state);
        if let Some(current) = self.current
            && let Some(pos) = order.iter().position(|&i| i == current)
        {
            order.swap(0, pos);
        }
        self.shuffle_order = order;
    }

    fn toggle_shuffle(&mut self) {
        self.shuffle = !self.shuffle;
        self.state_dirty = true;
        if self.shuffle {
            self.rebuild_shuffle_order();
            self.toast_success("Shuffle: On");
        } else {
            self.shuffle_order.clear();
            self.toast_info("Shuffle: Off");
        }
    }

    // ----------------------------------------------------------------- queue

    /// Manual queue edits supersede the deferred startup restore, so the
    /// user's queue (including an intentional clear) wins over the snapshot.
    fn cancel_deferred_restore(&mut self) {
        self.pending_restore = None;
    }

    fn queue_add_tracks(&mut self, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        self.cancel_deferred_restore();
        let old_len = self.queue.len();
        let added = tracks.len();
        self.queue.extend(tracks);
        let selected_new = self.current.is_none();
        if selected_new {
            self.current = Some(old_len);
            self.position = 0.0;
            self.duration = self.queue.get(old_len).map(|t| t.duration).unwrap_or(0.0);
            self.active = false;
            self.paused = true;
            self.ended = false;
            self.awaiting_load = false;
            self.pending_seek = None;
            self.in_flight_seek = None;
            self.lyric_seek_anchor = None;
        }
        if self.shuffle {
            if selected_new || self.shuffle_order.len() != old_len {
                self.rebuild_shuffle_order();
            } else {
                let mut tail: Vec<usize> = (old_len..old_len + added).collect();
                shuffle_indices(&mut tail, &mut self.rng_state);
                self.shuffle_order.extend(tail);
            }
        }
        self.state_dirty = true;
    }

    fn queue_remove(&mut self, index: usize) {
        if index >= self.queue.len() {
            return;
        }
        self.cancel_deferred_restore();
        let was_current = self.current == Some(index);
        self.queue.remove(index);
        if self.shuffle {
            let order = std::mem::take(&mut self.shuffle_order);
            self.shuffle_order = order
                .into_iter()
                .filter(|&i| i != index)
                .map(|i| if i > index { i - 1 } else { i })
                .collect();
        }
        if was_current {
            self.cancel_crossfade();
            self.player.stop();
            self.active = false;
            self.ended = false;
            self.awaiting_load = false;
            self.pending_seek = None;
            self.in_flight_seek = None;
            self.lyric_seek_anchor = None;
            self.paused = true;
            self.position = 0.0;
            self.current = if self.queue.is_empty() {
                None
            } else {
                Some(index.min(self.queue.len() - 1))
            };
            if let Some(current) = self.current {
                self.duration = self.queue.get(current).map(|t| t.duration).unwrap_or(0.0);
            } else {
                self.duration = 0.0;
            }
        } else if let Some(current) = self.current
            && index < current
        {
            self.current = Some(current - 1);
        }
        if self.queue.is_empty() {
            self.crate_autoplay = false;
            self.current = None;
            self.duration = 0.0;
            self.position = 0.0;
        }
        self.state_dirty = true;
    }

    fn queue_move(&mut self, from: usize, to: usize) {
        if from >= self.queue.len() || to >= self.queue.len() || from == to {
            return;
        }
        self.cancel_deferred_restore();
        let item = self.queue.remove(from);
        self.queue.insert(to, item);
        let remap = |i: usize| -> usize {
            if i == from {
                to
            } else if from < i && i <= to {
                i - 1
            } else if to <= i && i < from {
                i + 1
            } else {
                i
            }
        };
        if let Some(current) = self.current {
            self.current = Some(remap(current));
        }
        if self.shuffle {
            self.shuffle_order = self.shuffle_order.iter().map(|&i| remap(i)).collect();
        }
        self.state_dirty = true;
    }

    fn queue_clear(&mut self) {
        self.crate_autoplay = false;
        self.cancel_crossfade();
        self.cancel_deferred_restore();
        self.queue.clear();
        self.current = None;
        self.shuffle_order.clear();
        self.player.stop();
        self.active = false;
        self.paused = true;
        self.ended = false;
        self.awaiting_load = false;
        self.pending_seek = None;
        self.in_flight_seek = None;
        self.lyric_seek_anchor = None;
        self.position = 0.0;
        self.duration = 0.0;
        self.drag = None;
        self.state_dirty = true;
    }

    // ---------------------------------------------------------------- covers

    pub fn cover_ready(&self) -> bool {
        self.kitty_active && self.cover_target.is_some() && self.cover_image.is_some()
    }

    /// Updates cover target from the current terminal area and starts loads.
    pub fn prepare(&mut self, area: Rect) -> crate::ui::Layout {
        if self.active && !self.awaiting_load {
            self.extend_crate_tail();
        }
        self.prepare_radio();
        self.prepare_lists();
        let layout = crate::ui::compute_layout_with(area, self.layout_options());
        let visible = layout.focus
            && layout
                .focus_regions(self.config.visualizer_mode)
                .visualizer
                .is_some();
        self.sync_visualizer_process(visible && self.is_playing());
        self.sync_lyrics();

        // Album-grid slots are derived from the same layout the renderer uses,
        // so the first frame can already start asynchronous cover loading.
        self.album_grid_slots.clear();
        self.album_detail_slot = None;
        if !layout.focus && !layout.too_small {
            let main = layout.main;
            let toolbar_h = if self.search_available() && main.width < 46 {
                2
            } else {
                1
            };
            let body_y = main.y.saturating_add(toolbar_h);
            if self.view == View::Albums && self.detail.is_none() {
                self.album_grid_slots = crate::ui::album_grid_cover_slots(&layout, body_y, self);
            } else if matches!(self.detail, Some(Detail::Album(_))) {
                self.album_detail_slot = crate::ui::album_header_cover_slot(main, body_y, self);
            }
        }
        if self.kitty_active {
            self.prepare_album_covers();
        }

        self.cover_rect = layout.cover.map(|cover| cover.rect);
        let desired = if self.kitty_active {
            match (&layout.cover, self.active_track()) {
                (Some(cover), Some(track)) => Some(CoverTarget {
                    track_id: track.id.clone(),
                    cols: cover.cols,
                    rows: cover.rows,
                    cell: self.cell_size,
                }),
                _ => None,
            }
        } else {
            None
        };
        if desired != self.cover_target {
            self.invalidate_active_cover();
            if desired.as_ref().map(|t| &t.track_id)
                != self.cover_target.as_ref().map(|t| &t.track_id)
            {
                self.cover_bytes = None;
                self.cover_palette.clear();
                if self.config.theme == "from_cover" && self.focus_mode {
                    // The previous artwork is gone: fall back to the preset
                    // until the new cover (if any) arrives.
                    self.apply_theme();
                }
            }
            self.cover_image = None;
            self.cover_target = desired;
            self.cover_attempted = None;
        }
        if let Some(target) = self.cover_target.clone()
            && self.cover_attempted.as_ref() != Some(&target)
            // Permit a new track while a previous lookup finishes. Repeated
            // resizes of one track must share a single lookup or decode.
            && self.active_cover_pending.len() < 2
            && self.active_cover_pending.insert(target.track_id.clone())
        {
            self.cover_attempted = Some(target.clone());
            let tx = self.tx.clone();
            let (cols, rows, cell) = (target.cols, target.rows, target.cell);
            if let Some((cached_id, bytes)) = &self.cover_bytes
                && cached_id == &target.track_id
            {
                let bytes = std::sync::Arc::clone(bytes);
                let track_id = target.track_id.clone();
                spawn_cover_decode(track_id, bytes, cols, rows, cell, move |event| {
                    let _ = tx.send(AppEvent::Cover(event));
                });
            } else if let Some(track) = self.active_track().cloned() {
                let request = CoverRequest::from_track(&track);
                let cache_dir = Some(self.paths.cache_dir.clone());
                let online = self.config.online;
                spawn_cover_load(request, cache_dir, online, cols, rows, cell, move |event| {
                    let _ = tx.send(AppEvent::Cover(event));
                });
            }
        }
        layout
    }

    fn prepare_album_covers(&mut self) {
        for slot in self.album_grid_slots.iter().chain(&self.album_detail_slot) {
            if self.album_cover_requests.len() >= MAX_ALBUM_LOADS {
                break;
            }
            let key = &slot.album_key;
            let target = &slot.target;
            if self.album_cover_images.contains_key(target)
                || self.album_cover_missing.contains(key)
                || self.album_cover_pending.contains_key(key)
            {
                continue;
            }

            // Never reuse a request ID after a rescan or online retry.
            self.next_album_request += 1;
            let request_id = format!("album-cover|{}", self.next_album_request);
            let tx = self.tx.clone();
            let notify = move |event| {
                let _ = tx.send(AppEvent::Cover(event));
            };
            let (cols, rows, cell) = (target.cols, target.rows, target.cell);
            if let Some(bytes) = self.album_cover_bytes.get(key) {
                spawn_cover_decode(request_id.clone(), bytes.clone(), cols, rows, cell, notify);
            } else {
                let track = self
                    .library
                    .find_album(key)
                    .and_then(|idx| self.library.albums.get(idx))
                    .and_then(|album| album.tracks.first())
                    .and_then(|&track_idx| self.library.tracks.get(track_idx));
                let Some(track) = track else {
                    self.album_cover_missing.insert(key.clone());
                    continue;
                };
                let mut request = CoverRequest::from_track(track);
                request.track_id = request_id.clone();
                let cache_dir = Some(self.paths.cache_dir.clone());
                spawn_cover_load(
                    request,
                    cache_dir,
                    self.config.online,
                    cols,
                    rows,
                    cell,
                    notify,
                );
            }
            // Events are consumed on this thread only after prepare returns.
            self.album_cover_pending
                .insert(key.clone(), request_id.clone());
            self.album_cover_requests.insert(request_id, target.clone());
        }
    }

    // Keep on-screen assets even if a large viewport alone exceeds the budget.
    // Run only on completion, never on an animation tick.
    fn trim_album_cache(&mut self, budget: usize) {
        let bytes = self
            .album_cover_bytes
            .values()
            .map(|b| b.len())
            .sum::<usize>();
        let pixels = self
            .album_cover_images
            .values()
            .map(|i| i.rgb.len())
            .sum::<usize>();
        if bytes + pixels <= budget {
            return;
        }
        let visible = self.album_grid_slots.iter().chain(&self.album_detail_slot);
        self.album_cover_images
            .retain(|target, _| visible.clone().any(|slot| &slot.target == target));
        self.album_cover_bytes
            .retain(|key, _| visible.clone().any(|slot| &slot.album_key == key));
    }

    fn sync_visualizer_process(&mut self, requested: bool) {
        let target_pid = self.player.child_pid();
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let requested = requested && target_pid != 0;
        #[cfg(target_os = "windows")]
        if requested && let Some(worker) = &self.visualizer_file {
            if self.muted || self.volume == 0 {
                worker.set_position(f64::NAN);
                self.visualizer_bands.clear();
            } else {
                worker.set_position(self.position);
            }
        }
        #[cfg(target_os = "macos")]
        let retry = requested
            && self.visualizer_handle.is_none()
            && self
                .visualizer_retry_after
                .is_some_and(|t| Instant::now() >= t)
            && self.visualizer_retries <= 2;
        #[cfg(not(target_os = "macos"))]
        let retry = false;
        if requested == self.visualizer_requested && !retry {
            return;
        }
        self.visualizer_requested = requested;
        self.visualizer_epoch = self.visualizer_epoch.wrapping_add(1);
        let epoch = self.visualizer_epoch;
        if !requested {
            if let Some(handle) = self.visualizer_handle.take() {
                handle.shutdown();
            }
            #[cfg(target_os = "windows")]
            if let Some(worker) = self.visualizer_file.take() {
                worker.shutdown();
            }
            #[cfg(target_os = "macos")]
            {
                self.visualizer_retry_after = None;
                self.visualizer_retries = 0;
            }
            self.visualizer_bands.clear();
            return;
        }
        let tx = self.tx.clone();
        let handle = crate::visualizer::spawn_audio_capture(
            self.player.audio_client().to_owned(),
            target_pid,
            move |bands, emit| {
                let _ = tx.send(AppEvent::CapturedAudio(epoch, bands, emit));
            },
        );
        #[cfg(target_os = "windows")]
        if handle.is_none() {
            // Win10 lacks supported process-loopback on older builds. Analyze
            // the selected local file at mpv's playback position instead;
            // this is source audio, not the system mix or a microphone.
            let path = self
                .active_track()
                .and_then(|t| t.local_path())
                .map(std::path::Path::to_path_buf);
            let tx = self.tx.clone();
            self.visualizer_file = path.and_then(|path| {
                crate::visualizer_file::FileSpectrumWorker::spawn(path, move |bands, emit| {
                    let _ = tx.send(AppEvent::CapturedAudio(epoch, bands, emit));
                })
            });
            if let Some(worker) = &self.visualizer_file {
                worker.set_position(if self.muted || self.volume == 0 {
                    f64::NAN
                } else {
                    self.position
                });
                self.toast_info("Visualizer: isolated local-file spectrum");
                return;
            }
        }
        #[cfg(target_os = "macos")]
        if handle.is_none() && self.visualizer_retries < 2 {
            self.visualizer_retries += 1;
            self.visualizer_retry_after = Some(
                Instant::now() + Duration::from_millis(500 * u64::from(self.visualizer_retries)),
            );
            return;
        }
        #[cfg(target_os = "macos")]
        {
            self.visualizer_retry_after = None;
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if handle.is_none() && !self.visualizer_unavailable_notified {
            self.visualizer_unavailable_notified = true;
            self.toast_warn("Isolated audio capture unavailable; the visualiser stays idle");
        }
        self.visualizer_handle = handle;
    }

    pub(crate) fn lyric_position(&self) -> f64 {
        // mpv can report the paused audio clock just before the exact target
        // to compensate for the output buffer. This anchor affects only the
        // highlight after a lyric click, never playback or general timing.
        self.lyric_seek_anchor
            .filter(|&time| (0.0..=0.25).contains(&(time - self.position)))
            .unwrap_or(self.position)
    }

    fn sync_lyrics(&mut self) {
        let active_id = self.active_track().map(|t| t.id.as_str());
        if self.lyrics_track_id.as_deref() != active_id {
            self.lyrics_track_id = active_id.map(str::to_owned);
            self.lyrics = LyricsState::Idle;
            self.plain_lyric_offset = 0;
            self.hits.focus_plain_area = None;
            self.lyrics_attempted_id = None;
        }
        if !self.focus_mode {
            return;
        }
        let Some(track) = self.active_track() else {
            return;
        };
        if self.lyrics_attempted_id.as_deref() == Some(track.id.as_str()) {
            return;
        }
        let track = track.clone();
        self.lyrics_attempted_id = Some(track.id.clone());
        self.lyrics = LyricsState::Loading;
        let tx = self.tx.clone();
        let cache_dir = self.paths.cache_dir.clone();
        let online = self.config.online;
        crate::lyrics::spawn_lyrics_load(track, cache_dir, online, move |event| {
            let _ = tx.send(AppEvent::Lyrics(event));
        });
    }

    fn handle_lyrics_event(&mut self, event: LyricsEvent) {
        let expected = self.lyrics_track_id.as_deref();
        if expected != Some(event.track_id.as_str()) {
            return;
        }
        self.hits.focus_lyrics = None;
        self.hits.focus_plain_area = None;
        self.plain_lyric_offset = 0;
        self.lyrics = match event.result {
            LyricLoad::Found(lyrics) => LyricsState::Found(lyrics),
            LyricLoad::NotFound => LyricsState::NotFound,
            LyricLoad::Error(err) => LyricsState::Error(err),
        };
        self.redraw_requested |= self.focus_mode;
    }

    fn handle_audio_event(&mut self, bands: Vec<f32>, stamp: Option<Instant>, now: Instant) {
        // Log before the visibility/playing gate: the measurement covers the
        // full capture→analysis→receive chain regardless of whether the bands
        // are currently displayed. `pos` anchors the audio timeline for the
        // stimulus test (playback position at the moment of reception).
        if let Some(t) = self.vis_timing.as_mut() {
            let latency_us = stamp
                .map(|s| now.duration_since(s).as_secs_f64() * 1e6)
                .unwrap_or(-1.0);
            let interval_us = t
                .last_recv
                .map(|prev| now.duration_since(prev).as_secs_f64() * 1e6)
                .unwrap_or(-1.0);
            t.last_recv = Some(now);
            let bmax = bands.iter().copied().fold(0.0f32, f32::max);
            // Single write_all per line: the capture worker appends to the
            // same file and writeln! may split into several write() syscalls,
            // interleaving the two writers mid-line.
            let line = format!(
                "vis recv wall={:.6} latency_us={latency_us:.0} interval_us={interval_us:.0} bmax={bmax:.3} pos={:.3}\n",
                crate::visualizer::wall_secs(),
                self.position,
            );
            let _ = t.file.write_all(line.as_bytes());
        }
        if !self.visualizer_requested
            || !self.focus_mode
            || !self.is_playing()
            || self.config.visualizer_mode == VisualizerMode::Off
        {
            return;
        }
        let fps = self.config.visualizer_fps.clamp(8, 60);
        let interval = Duration::from_micros(1_000_000 / u64::from(fps));
        if now.duration_since(self.last_visualizer_update) < interval {
            return;
        }
        let phase = (now
            .saturating_duration_since(self.animation_start)
            .as_millis()
            / 120) as u64;
        let symbols_animated = self.config.visualizer_mode == VisualizerMode::Symbols
            && phase != self.visualizer_symbol_phase
            && bands.iter().any(|b| *b > 0.01);
        if self.visualizer_bands == bands && !symbols_animated {
            return;
        }
        self.visualizer_symbol_phase = phase;
        self.last_visualizer_update = now;
        self.visualizer_bands = bands;
        self.redraw_requested = true;
    }

    fn invalidate_active_cover(&mut self) {
        if self.cover_placed.take().is_some() {
            self.kitty_pre_out
                .push_str(&kitty_delete_sequence(Some(KITTY_IMAGE_ID)));
        }
    }

    pub fn take_pre_draw_kitty(&mut self) -> Option<String> {
        if self.modal.is_some() {
            self.clear_kitty_placements();
        }
        if self.kitty_pre_out.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.kitty_pre_out))
        }
    }

    pub fn take_post_draw_kitty(&mut self) -> Option<String> {
        if !self.kitty_active || self.modal.is_some() {
            return None;
        }
        let mut out = String::new();

        // Active cover in the Now Playing panel or Focus Mode.
        if let Some(target) = self.cover_target.clone()
            && let Some(rect) = self.cover_rect
        {
            let up_to_date = self.cover_placed.as_ref().is_some_and(|placed| {
                placed.target == target && placed.x == rect.x && placed.y == rect.y
            });
            if !up_to_date
                && let Some(image) = self.cover_image.as_ref()
                && image.cols == target.cols
                && image.rows == target.rows
            {
                if self.cover_placed.take().is_some() {
                    out.push_str(&kitty_delete_sequence(Some(KITTY_IMAGE_ID)));
                }
                for sequence in kitty_placement_sequences(KITTY_IMAGE_ID, image, rect.x, rect.y) {
                    out.push_str(&sequence);
                }
                self.cover_placed = Some(PlacedCover {
                    target,
                    x: rect.x,
                    y: rect.y,
                });
            }
        }

        // Album-grid tiles and the album-detail header. Delete images that
        // scrolled away, disappeared, or changed geometry before placing or
        // updating the visible ones.
        let slots = self.album_grid_slots.iter().chain(&self.album_detail_slot);
        self.album_grid_placed.retain(|album_key, placed| {
            let keep = slots
                .clone()
                .find(|slot| &slot.album_key == album_key)
                .is_some_and(|slot| {
                    placed.target == slot.target
                        && placed.x == slot.rect.x
                        && placed.y == slot.rect.y
                        && self.album_cover_images.contains_key(&slot.target)
                });
            if !keep {
                out.push_str(&kitty_delete_sequence(Some(placed.image_id)));
            }
            keep
        });
        for slot in slots {
            if self.album_grid_placed.contains_key(&slot.album_key) {
                continue;
            }
            let Some(image) = self.album_cover_images.get(&slot.target) else {
                continue;
            };
            if image.cols != slot.target.cols
                || image.rows != slot.target.rows
                || image.width() != slot.target.cell.px_width(slot.target.cols)
                || image.height() != slot.target.cell.px_height(slot.target.rows)
            {
                continue;
            }
            let image_id = if let Some(&id) = self.album_cover_image_ids.get(&slot.album_key) {
                id
            } else {
                let id = self.next_album_kitty_id;
                self.next_album_kitty_id = self.next_album_kitty_id.saturating_add(1);
                self.album_cover_image_ids
                    .insert(slot.album_key.clone(), id);
                id
            };
            for sequence in kitty_placement_sequences(image_id, image, slot.rect.x, slot.rect.y) {
                out.push_str(&sequence);
            }
            self.album_grid_placed.insert(
                slot.album_key.clone(),
                PlacedAlbumCover {
                    image_id,
                    target: slot.target.clone(),
                    x: slot.rect.x,
                    y: slot.rect.y,
                },
            );
        }

        if out.is_empty() { None } else { Some(out) }
    }

    pub fn kitty_cleanup_sequence(&mut self) -> Option<String> {
        // Include deletes already queued by a settings change before quit.
        self.clear_kitty_placements();
        self.take_pre_draw_kitty()
    }

    fn handle_album_cover_missing(&mut self, track_id: &str) -> bool {
        let Some(target) = self.album_cover_requests.remove(track_id) else {
            return false;
        };
        self.album_cover_pending.remove(&target.album_key);
        self.album_cover_missing.insert(target.album_key);
        self.redraw_requested = true;
        true
    }

    fn handle_cover_event(&mut self, event: CoverEvent) {
        match event {
            CoverEvent::Loaded {
                track_id,
                image,
                bytes,
                palette,
            } => {
                if let Some(target) = self.album_cover_requests.remove(&track_id) {
                    self.album_cover_pending.remove(&target.album_key);
                    self.album_cover_bytes
                        .insert(target.album_key.clone(), bytes);
                    if target.cell == self.cell_size
                        && target.cols == image.cols
                        && target.rows == image.rows
                        && target.cell.px_width(target.cols) == image.width()
                        && target.cell.px_height(target.rows) == image.height()
                    {
                        self.album_cover_images.insert(target, image);
                    }
                    self.trim_album_cache(ALBUM_CACHE_BYTES);
                    self.redraw_requested = true;
                    return;
                }
                self.active_cover_pending.remove(&track_id);
                if let Some(target) = &self.cover_target
                    && target.track_id == track_id
                {
                    self.cover_bytes = Some((track_id, bytes));
                    if target.cols != image.cols
                        || target.rows != image.rows
                        || target.cell.px_width(image.cols) != image.width()
                        || target.cell.px_height(image.rows) != image.height()
                    {
                        // The viewport changed while loading. Decode again
                        // from these bytes on the next scheduled frame.
                        self.cover_attempted = None;
                        return;
                    }
                    self.cover_attempted = Some(target.clone());
                    self.cover_palette = palette;
                    self.cover_image = Some(image);
                    if self.config.theme == "dynamic"
                        || (self.config.theme == "from_cover" && self.focus_mode)
                    {
                        self.apply_theme();
                    }
                }
            }
            CoverEvent::NoCover { track_id } | CoverEvent::Failed { track_id, .. } => {
                if self.handle_album_cover_missing(&track_id) {
                    return;
                }
                self.active_cover_pending.remove(&track_id);
                if self
                    .cover_target
                    .as_ref()
                    .is_some_and(|target| target.track_id == track_id)
                {
                    self.invalidate_active_cover();
                    self.cover_image = None;
                }
            }
        }
    }

    // ---------------------------------------------------------------- lifecycle

    fn snapshot_state(&self) -> PersistedState {
        PersistedState {
            version: STATE_VERSION,
            queue: self.queue.iter().map(|track| track.id.clone()).collect(),
            current: self.current,
            position: if self.current.is_some() {
                self.position
            } else {
                0.0
            },
            volume: self.volume,
            muted: self.muted,
            repeat: self.repeat,
            shuffle: self.shuffle,
        }
    }

    /// State written to disk. While the startup restore is deferred the saved
    /// session keeps its original queue instead of the empty interim one.
    fn persistable_state(&self) -> PersistedState {
        let mut state = self.snapshot_state();
        if let Some(pending) = &self.pending_restore {
            state.queue = pending.queue.clone();
            state.current = pending.current;
            state.position = pending.position;
        }
        state
    }

    fn save_state(&mut self) {
        let state = self.persistable_state();
        if let Err(err) = state.save(&self.paths.state_file()) {
            self.toast_error(format!("Could not save session: {err}"));
        }
        self.last_state_save = Instant::now();
        self.state_dirty = false;
    }

    pub fn shutdown(&mut self) {
        if let Some(handle) = self.visualizer_handle.take() {
            handle.shutdown();
        }
        #[cfg(target_os = "windows")]
        if let Some(worker) = self.visualizer_file.take() {
            worker.shutdown();
        }
        let state = self.persistable_state();
        let _ = state.save(&self.paths.state_file());
        self.cancel_crossfade();
        self.player.shutdown();
        if let Some(mut player) = self.retiring_player.take() {
            player.shutdown();
        }
    }

    /// True while something on screen changes without user input.
    pub fn should_animate(&self) -> bool {
        self.is_playing() || self.spinner_visible()
    }

    fn spinner_visible(&self) -> bool {
        self.scan.scanning
            || self.awaiting_load
            || (self.focus_mode && matches!(self.lyrics, LyricsState::Loading))
    }

    pub fn take_redraw_request(&mut self) -> bool {
        std::mem::take(&mut self.redraw_requested)
    }

    /// Advance the clock at the FPS cap. Request a draw only when an
    /// animation changes its visible glyph or a notification expires.
    pub fn on_frame(&mut self, now: Instant) {
        if let Some(seek) = self.in_flight_seek.as_ref()
            && now >= seek.deadline
        {
            self.finish_seek(seek.id, None, false, now);
        }
        // Load watchdog: mpv can stay silent forever on an unreachable
        // stream. Report the failure and unblock the interface without
        // losing the selection. Stop the load so a late reply cannot play unseen.
        if self.awaiting_load && self.load_deadline.is_some_and(|deadline| now >= deadline) {
            self.awaiting_load = false;
            self.load_deadline = None;
            self.active = false;
            self.paused = true;
            self.ended = false;
            self.player.stop();
            let detail = "Playback did not start: mpv stayed silent (the track may be unreachable)";
            self.mpv_error = Some(detail.to_string());
            append_error_log(&self.paths.config_dir, detail);
            self.toast_error("Playback did not start in time; the track may be unreachable");
            self.state_dirty = true;
            self.redraw_requested = true;
        }
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f64()
            .clamp(0.0, 0.5);
        self.last_tick = now;
        // Preserve the original 30 Hz glyph cadence at every configured FPS.
        let previous = self.tick;
        self.tick =
            (now.duration_since(self.animation_start).as_nanos() * 30 / 1_000_000_000) as u64;
        let playing = self.is_playing();
        let wave_steps = (self.tick / 3).saturating_sub(previous / 3);
        self.redraw_requested |= (self.spinner_visible() && self.tick / 2 != previous / 2)
            || (playing && wave_steps > 0);
        if playing {
            // Match the existing 10 Hz playback redraw; don't advance while a
            // paused track is repainted by another animation (e.g. scanning).
            self.row_wave_phase = self.row_wave_phase.wrapping_add(wave_steps as usize);
            if self.in_flight_seek.is_none() {
                self.position += dt;
                if self.duration > 0.0 {
                    self.position = self.position.min(self.duration);
                }
            }
        }
        self.update_crossfade();
        if self.toast.as_ref().is_some_and(|toast| now >= toast.until) {
            self.toast = None;
            self.redraw_requested = true;
        }
        let elapsed = self.last_state_save.elapsed();
        let periodic = self.is_playing() && elapsed >= Duration::from_secs(5);
        let debounced = self.state_dirty && elapsed >= Duration::from_millis(800);
        if periodic || debounced {
            self.save_state();
        }
        // Analysis→draw stage: how old the displayed bands are at frame
        // time. Non-empty bands imply an active capture (they are cleared on
        // shutdown), so this only accumulates while the visualiser runs.
        // Summarised every 2 s to keep the log readable at 30 fps.
        if let Some(t) = self.vis_timing.as_mut()
            && !self.visualizer_bands.is_empty()
        {
            let age_us = now
                .duration_since(self.last_visualizer_update)
                .as_secs_f64()
                .max(0.0)
                * 1e6;
            t.draw_frames += 1;
            t.draw_age_sum_us += age_us as u64;
            t.draw_age_max_us = t.draw_age_max_us.max(age_us as u64);
            if now.duration_since(t.last_draw_summary) >= Duration::from_secs(2) {
                let avg = if t.draw_frames > 0 {
                    t.draw_age_sum_us as f64 / t.draw_frames as f64
                } else {
                    0.0
                };
                let line = format!(
                    "vis draw wall={:.6} frames={} age_avg_us={avg:.0} age_max_us={}\n",
                    crate::visualizer::wall_secs(),
                    t.draw_frames,
                    t.draw_age_max_us,
                );
                let _ = t.file.write_all(line.as_bytes());
                t.draw_frames = 0;
                t.draw_age_sum_us = 0;
                t.draw_age_max_us = 0;
                t.last_draw_summary = now;
            }
        }
    }

    /// Convenience wrapper used by tests and embedders.
    pub fn on_tick(&mut self) {
        self.on_frame(Instant::now());
    }
}

fn rect_contains(rect: Option<Rect>, position: Position) -> bool {
    rect.is_some_and(|rect| rect.contains(position))
}

fn fraction_in(x: u16, rect: Rect) -> f64 {
    if rect.width == 0 {
        return 0.0;
    }
    let offset = f64::from(x.saturating_sub(rect.x)) + 0.5;
    (offset / f64::from(rect.width)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{CacheEntry, file_identity, read_track_from_path, save_cache};
    use crate::model::TrackSource;
    use crossterm::event::{MouseEvent, MouseEventKind};
    use std::sync::mpsc::{self, Receiver, channel};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn wait_for_scan(rx: &Receiver<AppEvent>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::Scan(ScanEvent::Finished { .. })) => return,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn test_app(tag: &str) -> (App, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "volna-app-test-{}-{tag}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let empty_music = base.join("music");
        std::fs::create_dir_all(&empty_music).unwrap();
        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        let (tx, rx) = channel();
        let app = App::new(paths, Config::default(), Some(vec![empty_music]), false, tx);
        wait_for_scan(&rx);
        (app, base)
    }

    fn finish(app: &mut App, base: PathBuf) {
        app.shutdown();
        let _ = std::fs::remove_dir_all(base);
    }

    fn track(id: &str, artist: &str, album: &str, title: &str) -> Track {
        let path = PathBuf::from(format!("/m/{id}.flac"));
        Track {
            id: format!("local:{}", path.display()),
            source: TrackSource::Local { path },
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
            duration: 120.0,
            sample_rate: Some(44_100),
            bitrate: Some(900),
            format: "FLAC".into(),
        }
    }

    fn sample_tracks() -> Vec<Track> {
        vec![
            track("a", "Alpha", "First", "One"),
            track("b", "Beta", "Second", "Two"),
            track("c", "Gamma", "Third", "Three"),
            track("d", "Delta", "Fourth", "Four"),
            track("e", "Epsilon", "Fifth", "Five"),
        ]
    }

    /// The Soulseek entry opens the sign-in modal, or the search modal when
    /// an external slskd is selected through the environment.
    fn assert_soulseek_modal_open(app: &App) {
        if crate::soulseek::external_selected(&app.paths.config_dir) {
            assert!(matches!(app.modal, Some(Modal::Soulseek { .. })));
        } else {
            assert!(matches!(app.modal, Some(Modal::SoulseekLogin { .. })));
        }
    }

    #[test]
    fn soulseek_opens_from_f6_and_from_a_rebound_key() {
        let (mut app, base) = test_app("soulseek-keyboard");
        // Default binding: F6.
        app.handle_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE));
        assert_soulseek_modal_open(&app);
        app.modal = None;
        // Rebind to a letter through config; the letter opens the same modal.
        app.config.keys.soulseek = "l".into();
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_soulseek_modal_open(&app);
        finish(&mut app, base);
    }

    #[test]
    fn dead_soulseek_session_reopens_login_without_touching_playback() {
        let (mut app, base) = test_app("soulseek-dead-session");
        let runtime = base.join("slskd-runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let mut child = crate::soulseek::managed::spawn_shell("exit 0");
        crate::soulseek::managed::wait_until_exited(&mut child);
        app.soulseek_session = Some(std::sync::Arc::new(crate::soulseek::managed::test_session(
            child,
            &runtime,
            base.join("downloads"),
        )));
        // Playback state that must survive the reconnect untouched.
        app.queue = sample_tracks();
        app.current = Some(0);
        app.paused = true;
        app.open_soulseek();
        assert!(
            app.soulseek_session.is_none(),
            "dead session must be dropped so a fresh one can sign in"
        );
        assert!(matches!(app.modal, Some(Modal::SoulseekLogin { .. })));
        assert_eq!(app.queue.len(), 5);
        assert_eq!(app.current, Some(0));
        assert!(app.paused);
        finish(&mut app, base);
    }

    #[test]
    fn crossfade_setting_off_stops_the_incoming_deck_at_the_next_frame() {
        let (mut app, base) = test_app("crossfade-setting-off");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.duration = 120.0;
        app.position = 118.0;
        app.config.crossfade_seconds = 3;
        app.incoming_deck = Some(IncomingDeck {
            player: Player::spawn_with_gain(app.volume, app.muted, 0.0, |_| {}),
            generation: 1,
            index: 1,
            track_id: app.queue[1].id.clone(),
            phase: FadePhase::Mixing,
            position: 1.0,
            duration: 120.0,
        });
        app.view = View::Settings;
        app.cursor_mut(ListKind::Settings).selected = app
            .settings_rows()
            .iter()
            .position(|row| *row == SettingsRow::Crossfade)
            .unwrap();
        app.handle_event(AppEvent::Input(Event::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::NONE,
        ))));
        assert_eq!(app.config.crossfade_seconds, 0);
        assert_eq!(
            Config::load_or_init(&app.paths.config_file())
                .0
                .crossfade_seconds,
            0
        );
        app.on_frame(app.last_tick + Duration::from_millis(32));
        assert!(app.is_playing());
        assert_eq!(app.current, Some(0));
        assert!(app.incoming_deck.is_none() && app.retiring_player.is_some());
        finish(&mut app, base);
    }

    #[test]
    fn queue_operations_keep_current_and_shuffle_consistent() {
        let (mut app, base) = test_app("queue");
        let tracks = sample_tracks();
        app.shuffle = true;
        app.queue_add_tracks(tracks[0..3].to_vec());
        assert_eq!(app.queue.len(), 3);
        assert_eq!(app.current, Some(0));
        assert_eq!(app.shuffle_order.len(), 3);
        assert_eq!(app.shuffle_order[0], 0);
        let mut sorted = app.shuffle_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]);
        assert!(!app.active);
        assert_eq!(app.duration, 120.0);

        app.queue_add_tracks(tracks[3..5].to_vec());
        assert_eq!(app.queue.len(), 5);
        assert_eq!(app.shuffle_order.len(), 5);
        assert_eq!(app.shuffle_order[0], 0);
        let mut sorted = app.shuffle_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);

        app.active = true;
        app.queue_remove(0);
        assert_eq!(app.queue.len(), 4);
        assert_eq!(app.current, Some(0));
        assert!(!app.active);
        assert_eq!(app.shuffle_order.len(), 4);
        let mut sorted = app.shuffle_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);

        let moved_title = app.queue[3].title.clone();
        app.queue_move(3, 1);
        assert_eq!(app.queue[1].title, moved_title);
        let mut sorted = app.shuffle_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);

        app.current = Some(1);
        let current_title = app.queue[1].title.clone();
        app.queue_move(1, 3);
        assert_eq!(app.current, Some(3));
        assert_eq!(app.queue[3].title, current_title);

        app.queue_clear();
        assert!(app.queue.is_empty());
        assert_eq!(app.current, None);
        assert!(app.shuffle_order.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn crossfade_target_is_opt_in_and_respects_the_eof_queue_order() {
        let (mut app, base) = test_app("crossfade-target");
        app.queue = sample_tracks();
        app.current = Some(0);
        assert!(app.crossfade_target().is_none());
        app.config.crossfade_seconds = 3;
        assert_eq!(app.crossfade_target().unwrap().0, 1);
        app.shuffle = true;
        app.shuffle_order = vec![0, 3, 2, 4, 1];
        assert_eq!(app.crossfade_target().unwrap().0, 3);
        app.current = Some(1);
        assert!(app.crossfade_target().is_none());
        app.repeat = RepeatMode::All;
        assert_eq!(app.crossfade_target().unwrap().0, 0);
        app.repeat = RepeatMode::One;
        assert!(app.crossfade_target().is_none());
        app.repeat = RepeatMode::All;
        app.queue[0].duration = 2.5;
        assert!(app.crossfade_target().is_none());
        finish(&mut app, base);
    }

    #[test]
    fn short_crossfade_arms_at_configured_boundary_and_preserves_user_volume() {
        for seconds in [1, 2, 3] {
            let fade_end = 120.0 - f64::from(seconds);
            let (mut app, base) = test_app("crossfade-two-seconds");
            app.config.crossfade_seconds = seconds;
            app.queue = sample_tracks();
            let path = base.join("incoming.invalid");
            std::fs::write(&path, b"not playable; only used to reach the worker").unwrap();
            app.queue[1].source = TrackSource::Local { path };
            app.current = Some(0);
            app.active = true;
            app.paused = false;
            app.duration = 120.0;
            app.volume = 70;
            app.position = fade_end - 2.1; // Too early to preload.
            app.update_crossfade();
            assert!(app.incoming_deck.is_none());
            app.position = fade_end - 1.9; // Inside the two-second preload window.
            app.update_crossfade();
            let generation = app.incoming_deck.as_ref().unwrap().generation;
            app.handle_incoming_deck(generation, PlayerEvent::FileLoaded);
            app.position = fade_end - 0.1; // A little early: still paused.
            app.update_crossfade();
            assert!(
                app.incoming_deck
                    .as_ref()
                    .is_some_and(|deck| deck.phase == FadePhase::Ready)
            );
            app.position = fade_end + 0.1;
            app.update_crossfade();
            assert!(
                app.incoming_deck
                    .as_ref()
                    .is_some_and(|deck| deck.phase == FadePhase::Starting)
            );
            app.handle_incoming_deck(generation, PlayerEvent::TimePos(0.1));
            assert!(
                app.incoming_deck
                    .as_ref()
                    .is_some_and(|deck| deck.phase == FadePhase::Mixing)
            );
            app.handle_event(AppEvent::Deck {
                generation: 0,
                event: PlayerEvent::Volume(24.0),
            });
            assert_eq!(app.volume, 70);
            finish(&mut app, base);
        }
    }

    #[test]
    fn crossfade_promotes_playing_deck_on_natural_eof_and_ignores_old_events() {
        let (mut app, base) = test_app("crossfade-promote");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.config.crossfade_seconds = 3;
        app.position = 117.1;
        app.duration = 120.0;
        app.volume = 70;
        app.incoming_deck = Some(IncomingDeck {
            player: Player::spawn_with_gain(70, true, 0.0, |_| {}),
            generation: 1,
            index: 1,
            track_id: app.queue[1].id.clone(),
            phase: FadePhase::Starting,
            position: 0.0,
            duration: 120.0,
        });
        let send = |app: &mut App, generation, event| {
            app.handle_event(AppEvent::Deck { generation, event })
        };
        send(&mut app, 1, PlayerEvent::TimePos(0.1));
        assert!(
            app.incoming_deck
                .as_ref()
                .is_some_and(|deck| deck.phase == FadePhase::Mixing)
        );
        assert_eq!(app.current, Some(0));
        send(&mut app, 0, PlayerEvent::Volume(17.0));
        send(&mut app, 1, PlayerEvent::Volume(33.0));
        assert_eq!(app.volume, 70);
        send(&mut app, 1, PlayerEvent::TimePos(2.85));
        send(
            &mut app,
            0,
            PlayerEvent::FileEnded {
                reason: "eof".into(),
                detail: None,
            },
        );
        assert_eq!(app.current, Some(1));
        assert_eq!(app.position, 2.85);
        assert!(app.is_playing() && app.incoming_deck.is_none() && app.retiring_player.is_some());
        // Retiring mpv can still deliver buffered end/position events.
        send(
            &mut app,
            0,
            PlayerEvent::FileEnded {
                reason: "eof".into(),
                detail: None,
            },
        );
        send(&mut app, 0, PlayerEvent::TimePos(119.0));
        assert_eq!(app.current, Some(1));
        assert_eq!(app.position, 2.85);
        finish(&mut app, base);
    }

    #[test]
    fn crossfade_incoming_failure_leaves_current_playing_then_uses_normal_eof_path() {
        let (mut app, base) = test_app("crossfade-fallback");
        app.config.crossfade_seconds = 3;
        app.queue = sample_tracks();
        let path = base.join("incoming.invalid");
        std::fs::write(&path, b"not playable; only used to reach the worker").unwrap();
        app.queue[1].source = TrackSource::Local { path };
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.duration = 120.0;
        app.position = 116.0;
        app.update_crossfade();
        let generation = app.incoming_deck.as_ref().unwrap().generation;
        app.handle_incoming_deck(generation, PlayerEvent::Error("fixture failure".into()));
        assert!(app.is_playing() && app.incoming_deck.is_none() && app.crossfade_failed);
        assert_eq!((app.current, app.position), (Some(0), 116.0));
        app.handle_player_event(PlayerEvent::FileEnded {
            reason: "eof".into(),
            detail: None,
        });
        assert_eq!(app.current, Some(1));
        assert!(app.awaiting_load && !app.crossfade_failed);
        assert_eq!(app.position, 0.0);
        finish(&mut app, base);
    }

    #[test]
    fn load_watchdog_reports_silence_and_unblocks_the_interface() {
        let (mut app, base) = test_app("load-watchdog");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.awaiting_load = true;
        // A deadline already in the past; the next frame must fire the watchdog.
        app.load_deadline = Some(Instant::now() - Duration::from_secs(1));
        app.on_frame(Instant::now());
        // The wait is released, playback is parked, and the cause is surfaced.
        assert!(!app.awaiting_load && app.load_deadline.is_none());
        assert!(!app.active && app.paused && !app.ended);
        assert!(app.mpv_error.is_some());
        let toast = app.toast.as_ref().expect("watchdog should toast");
        assert_eq!(toast.kind, ToastKind::Error);
        assert!(toast.text.contains("did not start"));
        app.handle_player_event(PlayerEvent::FileLoaded);
        assert!(
            !app.active && app.paused,
            "late load must not revive a timed-out track"
        );
        finish(&mut app, base);
    }

    #[test]
    fn missing_selection_stops_the_old_audio_and_timeout_stops_late_audio() {
        let (mut app, base) = test_app("stop-audio");
        let (player, stopped) = Player::test_stop_probe();
        app.player = player;
        app.queue = sample_tracks();
        app.queue[0].source = TrackSource::Local {
            path: base.join("absent.wav"),
        };
        app.active = true;
        app.paused = false;
        app.jump_to_queue_index(0, None);
        stopped
            .recv_timeout(Duration::from_secs(2))
            .expect("previous file must be stopped");
        assert!(!app.active && app.paused);
        app.active = true;
        app.paused = false;
        app.awaiting_load = true;
        app.load_deadline = Some(Instant::now() - Duration::from_secs(1));
        app.on_frame(Instant::now());
        stopped
            .recv_timeout(Duration::from_secs(2))
            .expect("timed-out load must be stopped");
        finish(&mut app, base);
    }

    #[test]
    fn old_load_completion_cannot_skip_selection_or_revive_a_clear() {
        let (mut app, base) = test_app("load-identity");
        app.queue = sample_tracks();
        let local = base.join("fixture.wav");
        std::fs::write(&local, b"synthetic path fixture").unwrap();
        for t in &mut app.queue {
            t.source = TrackSource::Local {
                path: local.clone(),
            };
        }
        app.jump_to_queue_index(0, None);
        app.jump_to_queue_index(1, None);
        let old_eof = PlayerEvent::ForLoad(
            crate::player::LOAD_ID_BASE,
            Box::new(PlayerEvent::FileEnded {
                reason: "eof".into(),
                detail: None,
            }),
        );
        app.handle_player_event(old_eof.clone());
        assert_eq!(app.current, Some(1));
        assert!(app.awaiting_load);
        app.queue_clear();
        app.handle_player_event(old_eof);
        app.handle_player_event(PlayerEvent::FileLoaded);
        assert!(app.current.is_none() && !app.active);
        finish(&mut app, base);
    }

    #[test]
    fn selecting_play_after_ipc_failure_replaces_worker_and_ignores_retired_events() {
        let (mut app, base) = test_app("retry-dead-mpv");
        app.queue = sample_tracks();
        app.current = Some(0);
        let local = base.join("fixture.wav");
        std::fs::write(&local, b"synthetic path fixture").unwrap();
        app.queue[0].source = TrackSource::Local { path: local };
        let old_generation = app.player_generation;
        app.handle_player_event(PlayerEvent::Error("mpv connection closed".into()));
        app.start_current(false, None);
        assert_ne!(app.player_generation, old_generation);
        app.handle_event(AppEvent::Deck {
            generation: old_generation,
            event: PlayerEvent::Error("broken pipe".into()),
        });
        assert!(app.active && app.awaiting_load && app.mpv_error.is_none());
        finish(&mut app, base);
    }

    #[test]
    fn load_watchdog_ignores_a_fresh_load_and_late_file_loaded_still_resumes() {
        let (mut app, base) = test_app("load-watchdog-late");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.awaiting_load = true;
        app.load_deadline = Some(Instant::now() + LOAD_TIMEOUT);
        // A frame well inside the window must not fire.
        app.on_frame(Instant::now() + Duration::from_secs(1));
        assert!(app.awaiting_load && app.mpv_error.is_none());
        // A late file-loaded resolves the wait normally.
        app.handle_player_event(PlayerEvent::FileLoaded);
        assert!(!app.awaiting_load && app.load_deadline.is_none());
        assert!(app.active && app.mpv_error.is_none());
        finish(&mut app, base);
    }

    #[test]
    fn file_ended_error_surfaces_mpv_detail() {
        let (mut app, base) = test_app("file-ended-detail");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.awaiting_load = true;
        app.load_deadline = Some(Instant::now() + LOAD_TIMEOUT);
        app.handle_player_event(PlayerEvent::FileEnded {
            reason: "error".into(),
            detail: Some("loading failed".into()),
        });
        // The wait is released and the concrete mpv cause is shown.
        assert!(!app.awaiting_load && app.load_deadline.is_none());
        assert!(!app.active && app.paused && app.ended);
        let toast = app.toast.as_ref().expect("error should toast");
        assert_eq!(toast.kind, ToastKind::Error);
        assert!(toast.text.contains("loading failed"));
        finish(&mut app, base);
    }

    #[test]
    fn replacing_stop_does_not_cancel_a_pending_load() {
        let (mut app, base) = test_app("replace-stop");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.awaiting_load = true;
        app.load_deadline = Some(Instant::now() + LOAD_TIMEOUT);
        // mpv ends the *previous* file with reason "stop" when loadfile
        // replaces it; that must not clear the pending wait.
        app.handle_player_event(PlayerEvent::FileEnded {
            reason: "stop".into(),
            detail: None,
        });
        assert!(app.awaiting_load && app.load_deadline.is_some());
        finish(&mut app, base);
    }

    #[test]
    fn next_prev_respect_repeat_and_shuffle() {
        let (mut app, base) = test_app("next");
        app.queue = sample_tracks();
        app.current = Some(1);
        app.shuffle = true;
        app.shuffle_order = vec![1, 3, 0, 4, 2];

        assert_eq!(app.compute_next(), Some(3));
        assert_eq!(app.compute_prev(), None);
        assert_eq!(app.next_after(Some(2), false), None);
        assert_eq!(app.next_after(Some(2), true), Some(1));
        assert_eq!(app.compute_prev(), None);

        app.current = Some(2);
        app.repeat = RepeatMode::One;
        assert!(app.up_next(4).is_empty());
        assert_eq!(app.compute_next(), Some(1));

        app.current = Some(1);
        app.repeat = RepeatMode::All;
        assert_eq!(app.up_next(3), vec![3, 0, 4]);
        app.repeat = RepeatMode::Off;
        assert_eq!(app.up_next(2), vec![3, 0]);

        app.shuffle = false;
        app.current = Some(4);
        assert_eq!(app.compute_next(), None);
        app.repeat = RepeatMode::All;
        assert_eq!(app.compute_next(), Some(0));
        assert_eq!(app.compute_prev(), Some(3));
        finish(&mut app, base);
    }

    #[test]
    fn restore_queue_maps_ids_and_clamps_position() {
        let (mut app, base) = test_app("restore");
        let tracks = sample_tracks();
        app.library = Library::new(tracks[0..3].to_vec());
        let state = PersistedState {
            queue: vec![
                tracks[1].id.clone(),
                "local:/missing.flac".into(),
                tracks[2].id.clone(),
            ],
            current: Some(2),
            position: 999.0,
            volume: 80,
            repeat: RepeatMode::All,
            shuffle: true,
            ..PersistedState::default()
        };
        app.shuffle = state.shuffle;
        app.repeat = state.repeat;
        assert!(app.restore_queue_from_state(&state, false));
        assert_eq!(app.queue.len(), 2);
        assert_eq!(app.queue[0].id, tracks[1].id);
        assert_eq!(app.queue[1].id, tracks[2].id);
        assert_eq!(app.current, Some(1));
        assert_eq!(app.position, 120.0);
        assert_eq!(app.duration, 120.0);
        assert!(!app.active);
        assert!(app.paused);
        assert_eq!(app.shuffle_order.len(), 2);
        assert_eq!(app.shuffle_order[0], 1);

        let missing = PersistedState {
            queue: vec!["local:/nowhere.flac".into()],
            current: Some(0),
            ..PersistedState::default()
        };
        app.queue = vec![tracks[0].clone()];
        assert!(!app.restore_queue_from_state(&missing, false));
        assert_eq!(app.queue.len(), 1);
        assert!(app.restore_queue_from_state(&missing, true));
        assert!(app.queue.is_empty());
        assert_eq!(app.current, None);
        assert_eq!(app.position, 0.0);
        finish(&mut app, base);
    }

    fn write_test_wav(path: &std::path::Path, seconds: u32, sample_rate: u32) {
        let data_len = sample_rate * seconds * 2;
        let mut out = Vec::with_capacity((data_len + 44) as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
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
        std::fs::write(path, out).unwrap();
    }

    /// Temporary session with a music folder holding a 1s WAV and no cache.
    fn seeded_session(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "volna-app-test-{}-{tag}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();
        write_test_wav(&music.join("song.wav"), 1, 8000);
        base
    }

    /// App with a persisted session but no library cache, so the first scan
    /// rebuilds the library from disk. Returns the app, events and state file.
    fn app_without_cache(
        base: &std::path::Path,
        state: &PersistedState,
    ) -> (App, Receiver<AppEvent>, PathBuf) {
        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        let state_file = paths.state_file();
        state.save(&state_file).unwrap();
        let music = base.join("music");
        let (tx, rx) = channel();
        let app = App::new(paths, Config::default(), Some(vec![music]), false, tx);
        (app, rx, state_file)
    }

    /// Delivers scan events to the app until the scan has finished.
    fn deliver_scan_until_finished(app: &mut App, rx: &Receiver<AppEvent>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::Scan(event)) => event,
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    assert!(Instant::now() < deadline, "scan did not finish in time");
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("scan channel disconnected before finishing");
                }
            };
            let finished = matches!(event, ScanEvent::Finished { .. });
            app.handle_event(AppEvent::Scan(event));
            if finished {
                return;
            }
        }
    }

    #[test]
    fn queue_survives_missing_cache_until_scan_finishes() {
        let base = seeded_session("cachemiss");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec![wav_id.clone()],
            current: Some(0),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);

        // Without a cache the restore waits for the scan instead of
        // committing an empty queue.
        assert!(app.pending_restore.is_some());
        assert!(app.queue.is_empty());

        // Autosave during the scan must not overwrite the persisted session.
        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, vec![wav_id.clone()]);
        assert_eq!(saved.current, Some(0));
        assert!((saved.position - 0.5).abs() < 1e-9);

        deliver_scan_until_finished(&mut app, &rx);

        assert!(app.pending_restore.is_none());
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].id, wav_id);
        assert_eq!(app.current, Some(0));
        assert!((app.position - 0.5).abs() < 1e-9);
        assert!(
            (app.duration - 1.0).abs() < 0.05,
            "duration {}",
            app.duration
        );

        // The restored session is persisted again after the scan.
        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, vec![wav_id]);
        assert_eq!(saved.current, Some(0));
        assert!((saved.position - 0.5).abs() < 1e-9);
        finish(&mut app, base);
    }

    #[test]
    fn deferred_restore_prunes_missing_tracks_and_remaps_current() {
        let base = seeded_session("prune");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec!["local:/gone/removed.wav".into(), wav_id.clone()],
            current: Some(1),
            position: 0.7,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());

        deliver_scan_until_finished(&mut app, &rx);

        // The deleted track is pruned and the current index is remapped.
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].id, wav_id);
        assert_eq!(app.current, Some(0));
        assert!((app.position - 0.7).abs() < 1e-9);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, vec![wav_id]);
        assert_eq!(saved.current, Some(0));
        finish(&mut app, base);
    }

    #[test]
    fn intentionally_cleared_queue_is_not_restored() {
        let base = seeded_session("cleared");
        let (mut app, rx, state_file) = app_without_cache(&base, &PersistedState::default());
        assert!(app.pending_restore.is_none());
        assert!(app.queue.is_empty());

        deliver_scan_until_finished(&mut app, &rx);
        assert!(app.queue.is_empty());
        assert_eq!(app.current, None);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert!(saved.queue.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn manual_queue_changes_cancel_deferred_restore() {
        // A manual change during the scan wins over the deferred snapshot.
        let base = seeded_session("manual-add");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec![wav_id],
            current: Some(0),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, _) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());
        let added = sample_tracks()[0].clone();
        app.queue_add_tracks(vec![added.clone()]);
        assert!(app.pending_restore.is_none());

        deliver_scan_until_finished(&mut app, &rx);
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].id, added.id);
        assert_eq!(app.current, Some(0));
        finish(&mut app, base);

        // An intentional clear during the scan is never undone by the restore.
        let base = seeded_session("manual-clear");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec![wav_id],
            current: Some(0),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);
        app.queue_clear();
        assert!(app.pending_restore.is_none());

        deliver_scan_until_finished(&mut app, &rx);
        assert!(app.queue.is_empty());
        assert_eq!(app.current, None);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert!(saved.queue.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn stale_partial_cache_restores_full_queue_after_scan() {
        let base = seeded_session("stale-cache");
        let music = base.join("music");
        // Ten tracks on disk, but the cache only knows the first two.
        let mut ids = Vec::new();
        let mut entries = Vec::new();
        for i in 0..10 {
            let path = music.join(format!("song{i:02}.wav"));
            write_test_wav(&path, 1, 8000);
            let track = read_track_from_path(&path).unwrap();
            ids.push(track.id.clone());
            if i < 2 {
                let meta = std::fs::metadata(&path).unwrap();
                let mtime = meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
                let (device, inode) = file_identity(&meta);
                entries.push(CacheEntry {
                    device,
                    inode,
                    path,
                    mtime_secs: mtime.as_secs() as i64,
                    mtime_nanos: mtime.subsec_nanos(),
                    size: meta.len(),
                    track,
                });
            }
        }
        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        save_cache(&paths.cache_file(), &entries).unwrap();

        let state = PersistedState {
            queue: ids.clone(),
            current: Some(4),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);

        // The stale cache knows only 2 of the 10 queued tracks: the restore
        // must wait for the scan instead of committing the partial queue.
        assert!(app.pending_restore.is_some());
        assert!(app.queue.is_empty());
        assert_eq!(app.library.tracks.len(), 2);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, ids);

        deliver_scan_until_finished(&mut app, &rx);

        assert!(app.pending_restore.is_none());
        let restored: Vec<String> = app.queue.iter().map(|t| t.id.clone()).collect();
        assert_eq!(restored, ids);
        assert_eq!(app.current, Some(4));
        assert!((app.position - 0.5).abs() < 1e-9);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, ids);
        finish(&mut app, base);
    }

    #[test]
    fn shutdown_before_scan_finishes_keeps_session() {
        let base = seeded_session("shutdown-race");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec![wav_id.clone()],
            current: Some(0),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());

        // Exiting while the scan is still running must persist the original
        // session, not the empty interim queue.
        app.shutdown();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, vec![wav_id.clone()]);
        assert_eq!(saved.current, Some(0));
        assert!((saved.position - 0.5).abs() < 1e-9);

        // Let the scan thread finish before the temp directory is removed.
        deliver_scan_until_finished(&mut app, &rx);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deleted_current_track_does_not_leak_position_to_others() {
        let base = seeded_session("deleted-current");
        let music = base.join("music");
        write_test_wav(&music.join("a.wav"), 2, 8000);
        // b.wav was deleted before the restart; a.wav and c.wav remain.
        write_test_wav(&music.join("c.wav"), 3, 8000);
        let a_id = Track::local_id(&music.join("a.wav"));
        let b_id = Track::local_id(&music.join("b.wav"));
        let c_id = Track::local_id(&music.join("c.wav"));
        let state = PersistedState {
            queue: vec![a_id.clone(), b_id, c_id.clone()],
            current: Some(1),
            position: 1.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());

        deliver_scan_until_finished(&mut app, &rx);

        // The deleted current track is pruned; its old position belonged to
        // it and must not be applied to another track.
        assert_eq!(app.queue.len(), 2);
        assert_eq!(app.queue[0].id, a_id);
        assert_eq!(app.queue[1].id, c_id);
        assert_eq!(app.current, None);
        assert_eq!(app.position, 0.0);
        assert_eq!(app.duration, 0.0);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue.len(), 2);
        assert_eq!(saved.current, None);
        finish(&mut app, base);
    }

    #[test]
    fn scan_errors_prune_unreadable_tracks_and_keep_session() {
        let base = seeded_session("scan-errors");
        let music = base.join("music");
        write_test_wav(&music.join("good.wav"), 1, 8000);
        std::fs::write(music.join("broken.wav"), b"definitely not audio").unwrap();
        let good_id = Track::local_id(&music.join("good.wav"));
        let broken_id = Track::local_id(&music.join("broken.wav"));
        let state = PersistedState {
            queue: vec![broken_id, good_id.clone()],
            current: Some(1),
            position: 0.5,
            ..PersistedState::default()
        };
        let (mut app, rx, state_file) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());

        deliver_scan_until_finished(&mut app, &rx);

        // The unreadable track is pruned; the readable one keeps its position
        // through the remapped index.
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].id, good_id);
        assert_eq!(app.current, Some(0));
        assert!((app.position - 0.5).abs() < 1e-9);
        assert!(!app.scan.scanning);

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue.len(), 1);
        finish(&mut app, base);
    }

    #[test]
    fn scan_that_finds_nothing_keeps_deferred_session() {
        let base = seeded_session("scan-nothing");
        let wav_id = Track::local_id(&base.join("music").join("song.wav"));
        let state = PersistedState {
            queue: vec![wav_id.clone()],
            current: Some(0),
            position: 0.5,
            ..PersistedState::default()
        };
        // Point the session at an empty folder, e.g. an unavailable mount.
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        let state_file = paths.state_file();
        state.save(&state_file).unwrap();
        let (tx, rx) = channel();
        let mut app = App::new(paths, Config::default(), Some(vec![empty]), false, tx);
        assert!(app.pending_restore.is_some());

        deliver_scan_until_finished(&mut app, &rx);

        // The scan verified nothing: the deferred session must survive so a
        // later scan (or a repaired mount) can still restore it.
        assert!(app.pending_restore.is_some());
        assert!(app.queue.is_empty());

        app.save_state();
        let (saved, _) = PersistedState::load(&state_file);
        assert_eq!(saved.queue, vec![wav_id]);
        finish(&mut app, base);
    }

    #[test]
    fn duplicate_queue_entries_survive_restore() {
        let base = seeded_session("duplicates");
        let music = base.join("music");
        write_test_wav(&music.join("x.wav"), 1, 8000);
        write_test_wav(&music.join("y.wav"), 1, 8000);
        let x_id = Track::local_id(&music.join("x.wav"));
        let y_id = Track::local_id(&music.join("y.wav"));
        let state = PersistedState {
            queue: vec![x_id.clone(), y_id.clone(), x_id.clone(), x_id.clone()],
            current: Some(2),
            position: 0.5,
            shuffle: true,
            ..PersistedState::default()
        };
        let (mut app, rx, _) = app_without_cache(&base, &state);
        assert!(app.pending_restore.is_some());

        deliver_scan_until_finished(&mut app, &rx);

        // Repeated entries stay separate queue entries.
        let ids: Vec<String> = app.queue.iter().map(|t| t.id.clone()).collect();
        assert_eq!(ids, vec![x_id.clone(), y_id.clone(), x_id.clone(), x_id]);
        assert_eq!(app.current, Some(2));
        assert!((app.position - 0.5).abs() < 1e-9);
        assert_eq!(app.shuffle_order.len(), 4);
        let mut sorted = app.shuffle_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        finish(&mut app, base);
    }

    #[test]
    fn my_wave_plans_once_preserves_the_playing_deck_and_reuses_the_existing_queue() {
        let (mut app, base) = test_app("wave-personal-stable-queue");
        app.queue = sample_tracks();
        app.library = Library::new(app.queue.clone());
        app.current = Some(0);
        app.position = 41.0;
        app.duration = 120.0;
        app.active = true;
        app.paused = false;
        app.shuffle = true;
        app.shuffle_order = vec![0, 4, 3, 1, 2];
        app.toggle_radio();
        assert!(app.radio_enabled);
        assert_eq!(app.queue.len(), 5);
        assert_eq!(app.current, Some(0));
        assert_eq!(app.position, 41.0);
        assert!(app.active && !app.paused);
        assert_eq!(app.radio_recent.len(), 1);
        let planned = app.shuffle_order.clone();
        let roll = app.radio_roll;
        app.prepare_radio();
        assert_eq!(app.shuffle_order, planned);
        assert_eq!(app.radio_roll, roll);
        app.toggle_radio();
        assert!(!app.radio_enabled);
        assert_eq!(app.shuffle_order, planned);
        finish(&mut app, base);
    }

    #[test]
    fn favorites_keys_filter_search_and_persist_without_touching_queue() {
        let (mut app, base) = test_app("favorite-filter-restart");
        app.library = Library::new(sample_tracks());
        app.filtered.dirty = true;
        app.prepare_lists();
        let id = app.favorite_target().unwrap().id.clone();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Char('и')));
        assert!(app.favorites.contains(&id));
        assert!(
            Favorites::load(&app.paths.config_dir.join("favorites.json"))
                .unwrap()
                .contains(&id)
        );
        app.handle_key(key(KeyCode::Char('И')));
        assert!(app.favorites_only);
        assert_eq!(app.filtered.tracks.len(), 1);
        app.search = "NO MATCH".into();
        app.filtered.dirty = true;
        app.prepare_lists();
        assert!(app.filtered.tracks.is_empty());
        app.search.clear();
        app.filtered.dirty = true;
        app.handle_key(key(KeyCode::Char('b')));
        assert!(app.favorites.is_empty());
        assert!(app.filtered.tracks.is_empty());
        assert!(app.queue.is_empty() && app.current.is_none());
        finish(&mut app, base);
    }

    #[test]
    fn closing_soulseek_discards_late_results_without_touching_playback() {
        let (mut app, base) = test_app("soulseek-stale");
        app.queue = sample_tracks();
        app.current = Some(2);
        app.search = "Local filter".into();
        app.search_focused = true;
        app.show_soulseek_search();
        app.soulseek_busy = true;
        if let Some(Modal::Soulseek { waiting, .. }) = &mut app.modal {
            *waiting = true;
        } else {
            panic!("F6 should open Soulseek");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.show_soulseek_search();
        app.handle_event(AppEvent::Soulseek(Err("late search")));
        assert!(matches!(
            app.modal,
            Some(Modal::Soulseek { response: None, .. })
        ));
        assert!(!app.soulseek_busy);
        assert_eq!(app.queue.len(), 5);
        assert_eq!(app.current, Some(2));
        assert_eq!(app.search, "Local filter");
        finish(&mut app, base);
    }

    fn soulseek_hits(count: usize) -> std::sync::Arc<[soulseek::Hit]> {
        (0..count)
            .map(|idx| soulseek::Hit {
                name: format!("track {idx}.flac"),
                artist: String::new(),
                title: format!("track {idx}"),
                album: String::new(),
                dir: "music".into(),
                size: 1024,
                speed: 0,
                free_slot: false,
                remote: format!("music/track {idx}.flac"),
                username: "peer".into(),
            })
            .collect()
    }

    /// Two FLAC results plus one mp3, for filter-toggle tests.
    fn mixed_soulseek_hits() -> std::sync::Arc<[soulseek::Hit]> {
        let hit = |name: &str, size: u64| soulseek::Hit {
            name: name.into(),
            artist: String::new(),
            title: name.split_once('.').map_or(name, |(stem, _)| stem).into(),
            album: String::new(),
            dir: String::new(),
            size,
            speed: 0,
            free_slot: false,
            remote: name.into(),
            username: "peer".into(),
        };
        vec![hit("a.flac", 100), hit("b.flac", 200), hit("c.mp3", 50)].into()
    }

    #[test]
    fn soulseek_filter_and_sort_keys_update_the_modal() {
        let (mut app, base) = test_app("soulseek-filter-sort");
        app.show_soulseek_search();
        if let Some(Modal::Soulseek { response, .. }) = &mut app.modal {
            *response = Some(Ok(mixed_soulseek_hits()));
        } else {
            panic!("F6 should open Soulseek");
        }
        let state = |app: &App| match &app.modal {
            Some(Modal::Soulseek {
                flac_only,
                sort,
                selected,
                ..
            }) => (*flac_only, *sort, *selected),
            _ => (false, soulseek::SortMode::Name, usize::MAX),
        };
        // FLAC only by default: the mp3 stays hidden.
        assert_eq!(state(&app), (true, soulseek::SortMode::Speed, 0));
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(state(&app).2, 1, "two FLAC results");
        // Ctrl+F shows every audio format; the cursor stays clamped.
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(state(&app), (false, soulseek::SortMode::Speed, 1));
        // Ctrl+S cycles speed → size → name → speed.
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(state(&app).1, soulseek::SortMode::Size);
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(state(&app).1, soulseek::SortMode::Name);
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(state(&app).1, soulseek::SortMode::Speed);
        // Plain letters still type into the query.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        if let Some(Modal::Soulseek { query, .. }) = &app.modal {
            assert_eq!(query, "a");
        }
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_album_download_ctrl_a_queues_while_busy() {
        let (mut app, base) = test_app("soulseek-album-busy");
        app.show_soulseek_search();
        if let Some(Modal::Soulseek { response, .. }) = &mut app.modal {
            *response = Some(Ok(soulseek_hits(2)));
        } else {
            panic!("F6 should open Soulseek");
        }
        app.soulseek_download_busy = true;
        app.transfers.active = Some(Job::Soulseek {
            peer: "another".into(),
            files: vec![("song".into(), 1)],
        });
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.soulseek_download.is_none());
        assert_eq!(app.transfers.pending.len(), 1);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_selection_moves_with_keys_and_clamps_to_results() {
        let (mut app, base) = test_app("soulseek-selection");
        app.show_soulseek_search();
        if let Some(Modal::Soulseek { response, .. }) = &mut app.modal {
            *response = Some(Ok(soulseek_hits(3)));
        } else {
            panic!("F6 should open Soulseek");
        }
        let selected = |app: &App| match &app.modal {
            Some(Modal::Soulseek { selected, .. }) => *selected,
            _ => usize::MAX,
        };
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(selected(&app), 1);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(selected(&app), 0);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(selected(&app), 0);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(selected(&app), 2);
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(selected(&app), 2);
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(selected(&app), 0);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_tab_switch_clamps_selection_and_albums_tab_searches() {
        let (mut app, base) = test_app("soulseek-tab");
        app.show_soulseek_search();
        if let Some(Modal::Soulseek { response, .. }) = &mut app.modal {
            *response = Some(Ok(soulseek_hits(3)));
        } else {
            panic!("F6 should open Soulseek");
        }
        let state = |app: &App| match &app.modal {
            Some(Modal::Soulseek { tab, selected, .. }) => (*tab, *selected),
            _ => (soulseek::SearchTab::Albums, usize::MAX),
        };
        assert_eq!(state(&app), (soulseek::SearchTab::Tracks, 0));
        // The three hits sit in one folder, so the Albums tab shows a
        // single row and End clamps the cursor to it.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(state(&app), (soulseek::SearchTab::Albums, 0));
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(state(&app).1, 0, "one album row, not three tracks");
        // Back on Tracks the full list is navigable again.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(state(&app), (soulseek::SearchTab::Tracks, 2));
        // Enter on the Albums tab now runs the search like Tracks: the empty
        // query is too short, so the modal reports it instead of downloading.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        if let Some(Modal::Soulseek {
            response: Some(Err(message)),
            ..
        }) = &app.modal
        {
            assert_eq!(*message, "Enter at least 2 characters");
        } else {
            panic!("Enter on Albums should run the search");
        }
        // A failed search cleared the rows, so Ctrl+A must queue nothing.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.transfers.active.is_none());
        assert!(app.transfers.pending.is_empty());
        // Enter on Tracks behaves the same as on Albums.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        if let Some(Modal::Soulseek {
            response: Some(Err(message)),
            ..
        }) = &app.modal
        {
            assert_eq!(*message, "Enter at least 2 characters");
        } else {
            panic!("Enter on Tracks should run the search");
        }
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_download_ctrl_d_queues_while_busy() {
        let (mut app, base) = test_app("soulseek-download-busy");
        app.show_soulseek_search();
        if let Some(Modal::Soulseek { response, .. }) = &mut app.modal {
            *response = Some(Ok(soulseek_hits(1)));
        } else {
            panic!("F6 should open Soulseek");
        }
        app.soulseek_download_busy = true;
        app.transfers.active = Some(Job::Soulseek {
            peer: "another".into(),
            files: vec![("song".into(), 1)],
        });
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.soulseek_download.is_none());
        assert_eq!(app.transfers.pending.len(), 1);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_download_done_toasts_and_rescans_watched_folder() {
        let base = seeded_session("soulseek-rescan");
        let (mut app, rx, _state_file) = app_without_cache(&base, &PersistedState::default());
        deliver_scan_until_finished(&mut app, &rx);
        // Downloads land inside the watched music folder, so the finished
        // batch must trigger a rescan.
        app.config.soulseek_download_dir = Some(base.join("music"));
        app.show_soulseek_search();
        app.soulseek_download_busy = true;
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Queued {
            batch: "batch-1".into(),
            refused: 0,
        }));
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Progress {
            batch: "batch-1".into(),
            progress: BatchProgress {
                unverified: 0,
                total: 1,
                completed: 0,
                failed: 0,
                bytes: 512,
                total_bytes: 1024,
                speed: 0.0,
                done: false,
            },
        }));
        assert!(app.soulseek_download_busy);
        assert!(!app.scan.scanning);
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Progress {
            batch: "batch-1".into(),
            progress: BatchProgress {
                unverified: 0,
                total: 1,
                completed: 1,
                failed: 0,
                bytes: 1024,
                total_bytes: 1024,
                speed: 0.0,
                done: true,
            },
        }));
        assert!(!app.soulseek_download_busy);
        assert!(app.scan.scanning, "watched folder should trigger a rescan");
        assert!(matches!(
            &app.toast,
            Some(Toast {
                kind: ToastKind::Success,
                text,
                ..
            }) if text == "Downloaded 1 file from Soulseek"
        ));
        deliver_scan_until_finished(&mut app, &rx);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_download_outside_library_does_not_rescan() {
        let base = seeded_session("soulseek-unwatched");
        let (mut app, rx, _state_file) = app_without_cache(&base, &PersistedState::default());
        deliver_scan_until_finished(&mut app, &rx);
        // A download folder outside the music dirs must not trigger a scan.
        app.config.soulseek_download_dir = Some(base.join("elsewhere"));
        app.show_soulseek_search();
        app.soulseek_download_busy = true;
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Queued {
            batch: "batch-1".into(),
            refused: 0,
        }));
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Progress {
            batch: "batch-1".into(),
            progress: BatchProgress {
                unverified: 0,
                total: 1,
                completed: 1,
                failed: 0,
                bytes: 1024,
                total_bytes: 1024,
                speed: 0.0,
                done: true,
            },
        }));
        assert!(!app.scan.scanning);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_download_in_library_subfolder_rescans() {
        let base = seeded_session("soulseek-subfolder");
        let (mut app, rx, _state_file) = app_without_cache(&base, &PersistedState::default());
        deliver_scan_until_finished(&mut app, &rx);
        // Downloads often land in a subfolder of the library root; the
        // prefix match must still treat it as watched.
        app.config.soulseek_download_dir = Some(base.join("music").join("dwnlds"));
        app.show_soulseek_search();
        app.soulseek_download_busy = true;
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Queued {
            batch: "batch-1".into(),
            refused: 0,
        }));
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Progress {
            batch: "batch-1".into(),
            progress: BatchProgress {
                unverified: 0,
                total: 1,
                completed: 1,
                failed: 0,
                bytes: 1024,
                total_bytes: 1024,
                speed: 0.0,
                done: true,
            },
        }));
        assert!(
            app.scan.scanning,
            "a subfolder of the watched root should trigger a rescan"
        );
        deliver_scan_until_finished(&mut app, &rx);
        finish(&mut app, base);
    }

    #[test]
    fn soulseek_download_failure_reports_error_and_clears_busy() {
        let (mut app, base) = test_app("soulseek-download-fail");
        app.show_soulseek_search();
        app.soulseek_download_busy = true;
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
            batch: Some("batch-1".into()),
            message: "peer vanished",
        }));
        assert!(!app.soulseek_download_busy);
        let state = app.soulseek_download.as_ref().expect("state recorded");
        assert!(state.finished);
        assert_eq!(state.error, Some("peer vanished"));
        assert!(matches!(
            &app.toast,
            Some(Toast {
                kind: ToastKind::Error,
                text,
                ..
            }) if text == "peer vanished"
        ));
        // A failure without a queued batch still surfaces to the user.
        app.handle_event(AppEvent::SoulseekDownload(DownloadUpdate::Failed {
            batch: None,
            message: "slskd is unreachable",
        }));
        let state = app.soulseek_download.as_ref().expect("state recorded");
        assert!(state.finished);
        assert_eq!(state.error, Some("slskd is unreachable"));
        finish(&mut app, base);
    }

    #[test]
    fn random_crate_from_last_track_uses_whole_library_without_interrupting_it() {
        let (mut app, base) = test_app("whole-library-random");
        app.queue = sample_tracks();
        app.library = Library::new(app.queue.clone());
        app.current = Some(4);
        app.position = 19.5;
        app.focus_mode = true;
        app.active = true;
        app.paused = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
        assert!(
            matches!(&app.modal, Some(Modal::CrateMix {seed_id: None, entries, ..})
            if entries.len() == 4 && entries.iter().all(|e| e.reason == "Random draw"))
        );
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current, Some(4));
        assert_eq!(app.position, 19.5);
        assert!(app.active && !app.paused);
        assert_eq!(app.queue.len(), 9);
        assert_eq!(app.compute_next(), Some(5));
        finish(&mut app, base);
    }

    #[test]
    fn endless_crate_fills_only_the_playback_tail_and_keeps_albums_finite() {
        let (mut app, base) = test_app("endless-crate-tail");
        let tracks = sample_tracks();
        app.library = Library::new(tracks.clone());
        app.queue = vec![tracks[0].clone()];
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.open_random_crate_mix();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let initial = app.queue.len();
        assert!(initial > 1);
        let area = Rect::new(0, 0, 120, 32);
        app.prepare(area);
        assert_eq!(app.queue.len(), initial, "don't append until the tail");
        for _ in 0..(tracks.len() * 2) {
            app.current = Some(app.queue.len() - 1);
            let current = app.active_track().unwrap().id.clone();
            let len = app.queue.len();
            app.prepare(area);
            assert_eq!(app.queue.len(), len + 1, "append exactly one local track");
            assert_ne!(app.queue.last().unwrap().id, current);
            assert_eq!(app.compute_next(), Some(len));
            app.prepare(area);
            assert_eq!(app.queue.len(), len + 1, "redraws must not add duplicates");
        }
        app.current = Some(app.queue.len() - 1);
        let len = app.queue.len();
        app.on_track_ended(); // EOF can arrive before another render.
        assert_eq!(app.queue.len(), len + 1);
        assert_eq!(app.current, Some(len));
        let album = vec![tracks[0].clone(), tracks[1].clone()];
        app.play_from_list(album, 1);
        app.active = true;
        app.prepare(area);
        app.on_track_ended();
        assert_eq!(app.queue.len(), 2);
        assert!(app.ended);
        finish(&mut app, base);
    }

    #[test]
    fn endless_crate_appends_in_shuffled_playback_order_on_manual_next() {
        let (mut app, base) = test_app("endless-crate-shuffle");
        let tracks = sample_tracks();
        app.library = Library::new(tracks.clone());
        app.queue = vec![tracks[0].clone()];
        app.current = Some(0);
        app.shuffle = true;
        app.shuffle_order = vec![0];
        app.open_random_crate_mix();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let len = app.queue.len();
        app.shuffle_order.rotate_right(1);
        app.current = app.shuffle_order.last().copied();
        app.next_track();
        assert_eq!(app.queue.len(), len + 1);
        assert_eq!(app.shuffle_order.last(), Some(&len));
        assert_eq!(app.current, Some(len));
        app.queue_clear();
        app.queue_add_tracks(vec![tracks[0].clone()]);
        app.active = true;
        app.on_track_ended();
        assert_eq!(app.queue.len(), 1);
        assert!(app.ended);
        finish(&mut app, base);
    }

    #[test]
    fn crate_mix_preview_cancel_and_accept_preserve_playback() {
        let (mut app, base) = test_app("crate-mix-append");
        app.library = Library::new(sample_tracks());
        app.filtered.dirty = true;
        app.refresh_filters();
        app.queue = vec![sample_tracks()[0].clone(), sample_tracks()[1].clone()];
        app.current = Some(0);
        app.position = 33.25;
        app.active = true;
        app.paused = false;
        app.focus_mode = true;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // Physical R on ЙЦУКЕН, in Focus, chooses the playing track.
        app.handle_key(key(KeyCode::Char('К')));
        assert!(
            matches!(&app.modal, Some(Modal::CrateMix {seed_id, entries, ..})
            if seed_id.is_none() && entries.len() == 4)
        );
        app.handle_key(key(KeyCode::Tab));
        assert!(matches!(&app.modal, Some(Modal::CrateMix { spin: 1, .. })));
        assert_eq!(app.queue.len(), 2);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.queue.len(), 2);

        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.queue.len(), 5);
        assert_eq!(app.current, Some(0));
        assert_eq!(app.position, 33.25);
        assert!(app.active && !app.paused && app.focus_mode);
        finish(&mut app, base);
    }

    #[test]
    fn crate_mix_keeps_the_numbered_order_when_shuffle_was_on_with_an_empty_queue() {
        let (mut app, base) = test_app("crate-mix-empty-shuffle");
        let tracks = sample_tracks();
        app.library = Library::new(tracks.clone());
        app.shuffle = true;
        app.show_crate_mix(&tracks[0], 0);
        let Some(Modal::CrateMix { entries, .. }) = &app.modal else {
            panic!("expected preview");
        };
        let expected: Vec<_> = entries.iter().map(|entry| entry.track_id.clone()).collect();
        let entries = entries.clone();
        app.accept_crate_mix(&entries, false);
        let queued: Vec<_> = app
            .shuffle_order
            .iter()
            .map(|&index| app.queue[index].id.clone())
            .collect();
        assert_eq!(queued, expected);
        assert!(app.paused && !app.active);
        finish(&mut app, base);
    }

    #[test]
    fn crate_mix_moves_existing_cuts_next_during_shuffle_without_duplication() {
        let (mut app, base) = test_app("crate-mix-shuffle-next");
        app.queue = sample_tracks();
        app.library = Library::new(app.queue.clone());
        app.current = Some(2);
        app.shuffle = true;
        app.shuffle_order = vec![3, 2, 0, 4, 1];
        app.position = 41.0;
        app.active = true;
        app.paused = false;
        app.focus_mode = true;
        let old_queue = app.queue.clone();

        app.open_crate_mix();
        let Some(Modal::CrateMix { entries, .. }) = &app.modal else {
            panic!("expected preview");
        };
        assert_eq!(entries.len(), 3); // Already-played 3 and current 2 don't recur.
        let entries = entries.clone();
        let wanted = app
            .queue
            .iter()
            .position(|track| track.id == entries[0].track_id);
        app.accept_crate_mix(&entries, false);

        assert_eq!(app.queue, old_queue);
        assert_eq!(&app.shuffle_order[..2], &[3, 2]);
        assert_eq!(app.compute_next(), wanted);
        assert_eq!(app.current, Some(2));
        assert_eq!(app.position, 41.0);
        finish(&mut app, base);
    }

    #[test]
    fn crate_mix_search_keeps_r_literal_and_removed_preview_rows_are_safe() {
        let (mut app, base) = test_app("crate-mix-rescan");
        let originals = sample_tracks();
        app.library = Library::new(originals.clone());
        app.filtered.dirty = true;
        app.refresh_filters();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.search_focused = true;
        app.handle_key(key(KeyCode::Char('К')));
        assert_eq!(app.search, "К");
        assert!(app.modal.is_none());

        app.search.clear();
        app.search_focused = false;
        app.filtered.dirty = true;
        app.refresh_filters();
        app.handle_key(key(KeyCode::Char('R')));
        assert!(matches!(&app.modal, Some(Modal::CrateMix {entries, ..}) if !entries.is_empty()));
        app.library = Library::new(vec![]);
        app.handle_key(key(KeyCode::Enter));
        assert!(app.queue.is_empty());
        assert!(app.modal.is_none());
        assert!(app.current.is_none());
        assert!(!app.active);
        finish(&mut app, base);
    }

    #[test]
    fn animation_uses_elapsed_time_and_ignores_input_bursts() {
        let (mut app, base) = test_app("frames");
        app.scan.scanning = false;
        app.active = true;
        app.paused = false;
        app.duration = 0.25;
        let start = app.last_tick;
        for _ in 0..100 {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 7,
                row: 3,
                modifiers: KeyModifiers::NONE,
            })));
        }
        assert!(!app.take_redraw_request());
        app.on_frame(start + Duration::from_millis(10));
        assert_eq!(app.tick, 0);
        assert!(!app.take_redraw_request());
        app.on_frame(start + Duration::from_millis(100));
        assert_eq!(app.tick, 3);
        assert!(app.take_redraw_request());
        assert!((app.position - 0.1).abs() < 1e-6);
        app.on_frame(start + Duration::from_millis(300));
        assert_eq!(app.tick, 9);
        assert_eq!(app.position, app.duration);
        app.take_redraw_request();
        app.paused = true;
        app.on_frame(start + Duration::from_millis(400));
        assert!(!app.take_redraw_request());
        app.handle_event(AppEvent::Input(Event::Resize(72, 20)));
        assert!(app.take_redraw_request());
        app.set_cell_size(CellSize {
            width: 8,
            height: 16,
        });
        assert!(app.take_redraw_request());
        app.set_cell_size(CellSize {
            width: 8,
            height: 16,
        });
        assert!(!app.take_redraw_request());
        finish(&mut app, base);
    }

    #[test]
    fn repeated_resize_preserves_placement_and_help_temporarily_hides_it() {
        let (mut app, base) = test_app("placement");
        app.kitty_active = true;
        let target = CoverTarget {
            track_id: "track".into(),
            cols: 1,
            rows: 1,
            cell: app.cell_size,
        };
        app.cover_target = Some(target);
        app.cover_rect = Some(Rect::new(1, 2, 1, 1));
        app.cover_image = Some(CoverImage {
            cols: 1,
            rows: 1,
            pixel_width: 1,
            pixel_height: 1,
            rgb: vec![0; 3],
        });
        assert!(app.take_post_draw_kitty().is_some());
        app.handle_event(AppEvent::Input(Event::Resize(120, 32)));
        assert!(app.take_pre_draw_kitty().is_none());
        assert!(app.take_post_draw_kitty().is_none());
        app.open_help();
        assert!(app.take_pre_draw_kitty().is_some());
        assert!(app.take_pre_draw_kitty().is_none());
        assert!(app.take_post_draw_kitty().is_none());
        app.modal = None;
        assert!(app.take_post_draw_kitty().is_some());
        assert!(app.take_post_draw_kitty().is_none());
        finish(&mut app, base);
    }

    #[test]
    fn focus_ignores_library_actions_and_invalidates_previous_mouse_targets() {
        let (mut app, base) = test_app("focus-keys");
        let key = |code| AppEvent::Input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        app.config.keys.focus_mode = "z".into();
        app.config.keys.search = "u".into();
        let original = (
            app.config.sort_key,
            app.config.album_view,
            app.config.mini_mode,
        );
        app.hits.list = Some(Rect::new(1, 2, 20, 10));
        app.drag = Some(DragTarget::Volume);
        app.handle_event(key(KeyCode::Char('z')));
        assert!(app.focus_mode);
        assert!(app.hits.list.is_none() && app.drag.is_none());
        for c in ['u', 'o', 'V', 'M', '2'] {
            app.handle_event(key(KeyCode::Char(c)));
        }
        assert!(!app.search_focused);
        assert_eq!(
            original,
            (
                app.config.sort_key,
                app.config.album_view,
                app.config.mini_mode
            )
        );
        app.handle_event(key(KeyCode::F(1)));
        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        app.handle_event(key(KeyCode::Esc));
        assert!(app.focus_mode);
        app.handle_event(key(KeyCode::Esc));
        assert!(!app.focus_mode);
        app.hits.list = Some(Rect::new(1, 2, 20, 10));
        app.handle_event(AppEvent::Input(Event::Resize(72, 20)));
        assert!(app.hits.list.is_none());
        finish(&mut app, base);
    }

    #[test]
    fn symbol_animation_is_rate_limited_and_freezes_on_pause() {
        let (mut app, base) = test_app("symbols-cadence");
        app.active = true;
        app.paused = false;
        app.focus_mode = true;
        app.visualizer_requested = true;
        app.config.visualizer_mode = VisualizerMode::Symbols;
        let origin = app.animation_start;
        let frame = || vec![0.6];
        app.handle_audio_event(frame(), None, origin + Duration::from_millis(170));
        assert!(app.take_redraw_request());
        let phase = app.visualizer_symbol_phase;
        app.handle_audio_event(frame(), None, origin + Duration::from_millis(228));
        assert!(!app.take_redraw_request());
        app.handle_audio_event(frame(), None, origin + Duration::from_millis(310));
        assert!(app.take_redraw_request());
        assert_ne!(app.visualizer_symbol_phase, phase);
        let phase = app.visualizer_symbol_phase;
        app.paused = true;
        app.handle_audio_event(frame(), None, origin + Duration::from_millis(990));
        assert_eq!(app.visualizer_symbol_phase, phase);
        assert!(!app.take_redraw_request());
        finish(&mut app, base);
    }

    #[test]
    fn audio_updates_only_a_visible_playing_visualizer() {
        let (mut app, base) = test_app("audio");
        app.config.visualizer_mode = crate::config::VisualizerMode::Bars;
        app.active = true;
        app.paused = false;
        app.last_visualizer_update -= Duration::from_secs(1);
        app.handle_event(AppEvent::Audio(vec![0.4], None));
        assert!(app.visualizer_bands.is_empty());
        assert!(!app.take_redraw_request());
        app.focus_mode = true;
        app.visualizer_requested = true;
        app.paused = true;
        app.handle_event(AppEvent::Audio(vec![0.6], None));
        assert!(!app.take_redraw_request());
        app.paused = false;
        app.handle_event(AppEvent::Audio(vec![0.8], None));
        assert!(app.take_redraw_request());
        assert_eq!(app.visualizer_bands, vec![0.8]);
        app.handle_audio_event(
            vec![0.2],
            None,
            app.last_visualizer_update + Duration::from_millis(1),
        );
        assert!(!app.take_redraw_request());
        finish(&mut app, base);
    }

    #[test]
    fn search_and_keyboard_editing_work() {
        let (mut app, base) = test_app("search");
        app.library = Library::new(sample_tracks());
        app.filtered.dirty = true;

        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.search_focused);
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert_eq!(app.search, "be");
        app.prepare_lists();
        let visible: Vec<&str> = app
            .filtered
            .tracks
            .iter()
            .map(|&i| app.library.tracks[i].title.as_str())
            .collect();
        // "Beta" (artist) and "Three" (no), "Two" belongs to Beta.
        assert_eq!(visible, vec!["Two"]);

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.search, "bex");
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.search, "be");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.search.is_empty());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.search_focused);

        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.modal.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE));
        assert_eq!(app.view, View::Settings);
        finish(&mut app, base);
    }

    fn input_key(app: &mut App, c: char, modifiers: KeyModifiers) {
        app.handle_event(AppEvent::Input(Event::Key(KeyEvent::new(
            KeyCode::Char(c),
            modifiers,
        ))));
    }

    #[test]
    fn russian_layout_normal_commands_keep_physical_keys_and_case() {
        let (mut app, base) = test_app("ru-normal-commands");
        app.library = Library::new(sample_tracks());
        app.filtered.dirty = true;
        let plain = |app: &mut App, c| input_key(app, c, KeyModifiers::NONE);

        plain(&mut app, 'о'); // j
        assert_eq!(app.cursor(ListKind::Tracks).selected, 1);
        plain(&mut app, 'л'); // k
        assert_eq!(app.cursor(ListKind::Tracks).selected, 0);
        plain(&mut app, 'П'); // Shift+g, represented by an uppercase codepoint
        assert_eq!(
            app.cursor(ListKind::Tracks).selected,
            app.filtered.tracks.len() - 1
        );
        plain(&mut app, 'п');
        assert_eq!(app.cursor(ListKind::Tracks).selected, 0);

        let key_before = app.config.sort_key;
        let desc_before = app.config.sort_desc;
        plain(&mut app, 'щ'); // o
        assert_ne!(app.config.sort_key, key_before);
        assert_eq!(app.config.sort_desc, desc_before);
        let key_after = app.config.sort_key;
        input_key(&mut app, 'щ', KeyModifiers::SHIFT); // O, split codepoint+modifier
        assert_ne!(app.config.sort_desc, desc_before);
        assert_eq!(app.config.sort_key, key_after);

        let sidebar = app.config.show_sidebar;
        let right = app.config.show_right_panel;
        plain(&mut app, 'х'); // [
        plain(&mut app, 'ъ'); // ]
        assert_ne!(app.config.show_sidebar, sidebar);
        assert_ne!(app.config.show_right_panel, right);

        plain(&mut app, 'а'); // f
        assert!(app.focus_mode);
        let visualizer = app.config.visualizer_mode;
        plain(&mut app, 'м'); // v
        assert_ne!(app.config.visualizer_mode, visualizer);
        plain(&mut app, 'а');
        assert!(!app.focus_mode);
        finish(&mut app, base);
    }

    #[test]
    fn russian_layout_keeps_search_and_folder_text_but_accepts_control_keys() {
        let (mut app, base) = test_app("ru-editing");
        let text = |app: &mut App, s: &str| {
            for c in s.chars() {
                input_key(app, c, KeyModifiers::NONE);
            }
        };
        text(&mut app, "/");
        assert!(app.search_focused);
        text(&mut app, "Чай, ёлка. Фокус");
        assert_eq!(app.search, "Чай, ёлка. Фокус");
        assert!(!app.should_quit);
        input_key(&mut app, 'г', KeyModifiers::CONTROL); // Ctrl+u
        assert!(app.search.is_empty());
        assert!(app.search_focused);

        app.search_focused = false;
        app.modal = Some(Modal::AddFolder {
            input: String::new(),
        });
        text(&mut app, "/Музыка/Ёж");
        assert!(matches!(&app.modal, Some(Modal::AddFolder { input }) if input == "/Музыка/Ёж"));
        input_key(&mut app, 'г', KeyModifiers::CONTROL);
        assert!(matches!(&app.modal, Some(Modal::AddFolder { input }) if input.is_empty()));
        input_key(&mut app, 'с', KeyModifiers::CONTROL); // Ctrl+c follows the Latin behavior
        assert!(app.should_quit);
        finish(&mut app, base);
    }

    #[test]
    fn russian_layout_respects_literal_custom_bindings_modifiers_and_help() {
        let (mut app, base) = test_app("ru-custom-keys");
        app.config.keys.help = "а".into();
        input_key(&mut app, 'а', KeyModifiers::NONE);
        assert!(
            !app.focus_mode,
            "literal Cyrillic binding takes precedence over f"
        );
        assert!(matches!(app.modal, Some(Modal::Help { scroll: 0 })));
        input_key(&mut app, 'о', KeyModifiers::NONE); // j
        assert!(matches!(app.modal, Some(Modal::Help { scroll: 1 })));
        input_key(&mut app, 'й', KeyModifiers::NONE); // q
        assert!(app.modal.is_none());
        assert!(!app.should_quit);

        input_key(&mut app, 'м', KeyModifiers::SUPER); // must not be a bare v
        assert_eq!(app.config.visualizer_mode, VisualizerMode::Off);
        app.config.keys.focus_mode = "alt+f".into();
        input_key(&mut app, 'а', KeyModifiers::ALT);
        assert!(app.focus_mode);
        finish(&mut app, base);
    }

    #[test]
    fn sort_pill_halves_cycle_key_and_flip_direction_independently() {
        let (mut app, base) = test_app("sort-pills");
        app.view = View::Tracks;
        // Mirror the two-segment pill geometry draw_toolbar registers:
        // left half "‹ Artist ", right half "↑ ›".
        app.hits.sort_control = Some(Rect::new(20, 1, 11, 1));
        app.hits.sort_direction = Some(Rect::new(31, 1, 3, 1));
        let key_before = app.config.sort_key;
        let desc_before = app.config.sort_desc;

        // The direction half flips ↑/↓ and leaves the criterion untouched.
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 32,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.config.sort_key, key_before);
        assert_eq!(app.config.sort_desc, !desc_before);

        // The criterion half advances the key and keeps the direction.
        let desc_after = app.config.sort_desc;
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 24,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.config.sort_desc, desc_after);
        assert_eq!(app.config.sort_key, key_before.next());

        finish(&mut app, base);
    }

    #[test]
    fn mouse_clicks_update_view_selection_seek_and_volume() {
        let (mut app, base) = test_app("mouse");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.duration = 100.0;
        app.hits.sidebar_items = vec![(Rect::new(0, 10, 12, 1), View::Albums)];
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 10,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.view, View::Albums);

        app.view = View::Queue;
        app.hits.list = Some(Rect::new(5, 5, 20, 5));
        let click_row = |app: &mut App, row: u16| {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 7,
                row,
                modifiers: KeyModifiers::NONE,
            })));
        };
        click_row(&mut app, 7);
        assert_eq!(app.selected(ListKind::Queue), 2);
        assert_eq!(app.current, Some(0));
        click_row(&mut app, 7);
        assert_eq!(app.current, Some(2));

        app.active = false;
        app.awaiting_load = false;
        app.duration = 100.0;
        app.position = 0.0;
        app.hits.progress_bar = Some(Rect::new(10, 30, 10, 1));
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 15,
            row: 30,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.drag, Some(DragTarget::Progress { last_x: 15 }));
        assert!((app.position - 55.0).abs() < 0.001);
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 12,
            row: 30,
            modifiers: KeyModifiers::NONE,
        })));
        assert!((app.position - 25.0).abs() < 0.001);
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 12,
            row: 30,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.drag, None);

        app.hits.volume_bar = Some(Rect::new(10, 32, 10, 1));
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 18,
            row: 32,
            modifiers: KeyModifiers::NONE,
        })));
        assert_eq!(app.volume, 85);
        finish(&mut app, base);
    }

    #[test]
    fn mouse_seek_does_not_snap_back_to_pre_seek_timestamp() {
        let (mut app, base) = test_app("mouse-seek-stale");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.duration = 100.0;
        app.position = 2.0;
        app.active = true;
        app.paused = true;
        app.hits.progress_bar = Some(Rect::new(10, 30, 10, 1));
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column: 15,
                row: 30,
                modifiers: KeyModifiers::NONE,
            })));
        }
        assert!((app.position - 55.0).abs() < 1e-9);
        app.handle_event(AppEvent::Player(PlayerEvent::TimePos(2.1)));
        assert!(
            (app.position - 55.0).abs() < 1e-9,
            "old audio timestamp overwrote the seek preview: {}",
            app.position
        );
        finish(&mut app, base);
    }

    #[test]
    fn seek_scrub_coalesces_until_matching_completion_and_reconciles_paused_position() {
        let (mut app, base) = test_app("seek-coalesced");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.duration = 100.0;
        app.position = 2.0;
        app.active = true;
        app.paused = true;
        app.hits.progress_bar = Some(Rect::new(10, 30, 10, 1));
        let send = |app: &mut App, kind, column| {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column,
                row: 30,
                modifiers: KeyModifiers::NONE,
            })));
        };
        let down = MouseEventKind::Down(MouseButton::Left);
        let drag = MouseEventKind::Drag(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);
        send(&mut app, down, 13);
        let first = app.in_flight_seek.as_ref().unwrap().id;
        for col in [13, 14, 14, 15, 16, 16] {
            send(&mut app, drag, col);
        }
        send(&mut app, up, 17);
        let seek = app.in_flight_seek.as_ref().unwrap();
        assert_eq!(seek.id, first);
        assert!((seek.queued.unwrap() - 75.0).abs() < 1e-9);
        assert!((app.position - 75.0).abs() < 1e-9);
        app.handle_player_event(PlayerEvent::SeekFinished {
            id: first,
            position: Some(35.0),
            success: true,
        });
        let last = app.in_flight_seek.as_ref().unwrap().id;
        assert_ne!(last, first);
        assert!(app.in_flight_seek.as_ref().unwrap().queued.is_none());
        app.handle_player_event(PlayerEvent::SeekFinished {
            id: first,
            position: Some(35.0),
            success: true,
        });
        app.handle_player_event(PlayerEvent::TimePos(35.0));
        assert!(
            (app.position - 75.0).abs() < 1e-9,
            "an older seek is not the final one"
        );
        app.handle_player_event(PlayerEvent::SeekFinished {
            id: last,
            position: Some(74.85),
            success: true,
        });
        assert!(app.in_flight_seek.is_none());
        assert!(
            (app.position - 74.85).abs() < 1e-9,
            "accept the real paused timestamp"
        );
        app.handle_player_event(PlayerEvent::TimePos(74.86));
        assert!((app.position - 74.86).abs() < 1e-9);
        finish(&mut app, base);
    }

    #[test]
    fn seek_timeout_unblocks_latest_target_and_rejected_seek_reconciles_engine_clock() {
        let (mut app, base) = test_app("seek-timeout");
        app.queue = sample_tracks();
        app.current = Some(0);
        app.duration = 100.0;
        app.position = 2.0;
        app.active = true;
        app.paused = true;
        app.seek_relative(50.0);
        app.handle_player_event(PlayerEvent::TimePos(2.4));
        app.seek_relative(1.0);
        let deadline = app.in_flight_seek.as_ref().unwrap().deadline;
        app.on_frame(deadline);
        let seek = app.in_flight_seek.as_ref().unwrap();
        assert_eq!(seek.target, 53.0);
        assert_eq!(seek.fallback, 2.4);
        let id = seek.id;
        app.handle_player_event(PlayerEvent::SeekFinished {
            id,
            position: None,
            success: false,
        });
        assert!(app.in_flight_seek.is_none());
        assert_eq!(app.position, 2.4);
        finish(&mut app, base);
    }

    #[test]
    fn album_grid_covers_cache_place_update_and_remove() {
        let (mut app, base) = test_app("grid-cover");
        app.config.cover_mode = CoverMode::Kitty;
        app.kitty_active = true;
        app.config.album_view = AlbumViewMode::Grid;
        app.config.online = false;
        app.library = Library::new(vec![
            track("a", "Alpha", "Album One", "One"),
            track("b", "Beta", "Album Two", "Two"),
        ]);
        app.filtered.dirty = true;
        app.view = View::Albums;
        app.prepare_lists();
        let area = Rect::new(0, 0, 110, 32);
        app.prepare(area);
        assert_eq!(app.album_grid_slots.len(), 2);
        assert_eq!(app.album_cover_requests.len(), 2);

        let slot = app.album_grid_slots[0].clone();
        let request_id = app
            .album_cover_requests
            .iter()
            .find(|(_, target)| **target == slot.target)
            .map(|(id, _)| id.clone())
            .expect("request for first slot");
        let pixel_width = slot.target.cell.px_width(slot.target.cols);
        let pixel_height = slot.target.cell.px_height(slot.target.rows);
        let image = CoverImage {
            cols: slot.target.cols,
            rows: slot.target.rows,
            pixel_width,
            pixel_height,
            rgb: vec![7; (pixel_width * pixel_height * 3) as usize],
        };
        let bytes = std::sync::Arc::new(vec![1, 2, 3]);
        app.handle_cover_event(CoverEvent::Loaded {
            track_id: request_id.clone(),
            image,
            bytes,
            palette: Vec::new(),
        });
        assert!(app.album_cover_images.contains_key(&slot.target));
        assert!(app.album_cover_bytes.contains_key(&slot.album_key));
        assert!(!app.album_cover_requests.contains_key(&request_id));
        assert!(!app.album_cover_pending.contains_key(&slot.album_key));

        let out = app.take_post_draw_kitty().expect("kitty placement");
        let placed = app
            .album_grid_placed
            .get(&slot.album_key)
            .cloned()
            .expect("placed album cover");
        assert_eq!(placed.x, slot.rect.x);
        assert_eq!(placed.y, slot.rect.y);
        assert!(out.contains(&format!("i={}", placed.image_id)));
        assert!(out.contains(&format!("\x1b[{};{}H", placed.y + 1, placed.x + 1)));
        assert!(app.take_post_draw_kitty().is_none());

        // A duplicate size notification must not retransmit any pixels.
        app.handle_event(AppEvent::Input(Event::Resize(110, 32)));
        assert!(app.take_pre_draw_kitty().is_none());
        assert!(app.take_post_draw_kitty().is_none());
        app.open_help();
        let delete = kitty_delete_sequence(Some(placed.image_id));
        assert_eq!(app.take_pre_draw_kitty().as_deref(), Some(delete.as_str()));
        assert!(app.take_post_draw_kitty().is_none());
        app.modal = None;
        assert_eq!(app.take_post_draw_kitty(), Some(out.clone()));
        app.invalidate_placement();
        assert_eq!(app.take_pre_draw_kitty(), Some(delete.clone()));
        assert_eq!(app.take_post_draw_kitty(), Some(out));

        app.album_cover_bytes
            .insert("offscreen".into(), std::sync::Arc::new(vec![42]));
        app.trim_album_cache(0);
        assert_eq!(app.album_cover_bytes.len(), 1);
        assert!(app.album_cover_bytes.contains_key(&slot.album_key));
        assert!(app.album_cover_images.contains_key(&slot.target));

        // A missing album is negative-cached for the session.
        let second = app.album_grid_slots[1].clone();
        let second_request = app
            .album_cover_requests
            .iter()
            .find(|(_, target)| **target == second.target)
            .map(|(id, _)| id.clone())
            .expect("request for second slot");
        app.handle_cover_event(CoverEvent::NoCover {
            track_id: second_request,
        });
        assert!(app.album_cover_missing.contains(&second.album_key));
        app.prepare(area);
        assert!(app.album_cover_requests.is_empty());

        // Leaving the grid deletes the image; returning reuses the cached
        // decode without another request.
        let first_id = placed.image_id;
        app.view = View::Tracks;
        app.prepare(area);
        assert!(app.album_grid_slots.is_empty());
        let cleanup = app.take_post_draw_kitty().expect("stale image delete");
        assert!(cleanup.contains(&kitty_delete_sequence(Some(first_id))));
        assert!(app.album_grid_placed.is_empty());

        app.view = View::Albums;
        app.prepare(area);
        assert!(app.album_cover_requests.is_empty());
        let cached = app.take_post_draw_kitty().expect("cached placement");
        assert!(cached.contains(&format!("i={first_id}")));

        // A cell-size change deletes old placements, drops geometry-specific
        // decodes, and re-decodes from the cached source bytes.
        let new_cell = CellSize {
            width: 8,
            height: 16,
        };
        app.set_cell_size(new_cell);
        let pre = app.take_pre_draw_kitty().expect("delete before redraw");
        assert!(pre.contains(&kitty_delete_sequence(Some(first_id))));
        assert!(app.album_cover_images.is_empty());
        app.prepare(area);
        let new_slot = app.album_grid_slots[0].clone();
        assert_eq!(new_slot.target.cell, new_cell);
        let new_request = app
            .album_cover_requests
            .iter()
            .find(|(_, target)| **target == new_slot.target)
            .map(|(id, _)| id.clone())
            .expect("re-decode request");
        let new_width = new_cell.px_width(new_slot.target.cols);
        let new_height = new_cell.px_height(new_slot.target.rows);
        app.handle_cover_event(CoverEvent::Loaded {
            track_id: new_request,
            image: CoverImage {
                cols: new_slot.target.cols,
                rows: new_slot.target.rows,
                pixel_width: new_width,
                pixel_height: new_height,
                rgb: vec![9; (new_width * new_height * 3) as usize],
            },
            bytes: app.album_cover_bytes[&new_slot.album_key].clone(),
            palette: Vec::new(),
        });
        assert!(app.album_cover_images.contains_key(&new_slot.target));
        let out = app.take_post_draw_kitty().expect("re-placed cover");
        assert!(out.contains(&format!("i={first_id}")));
        // Quit can arrive between switching off graphics and the next frame.
        app.clear_kitty_placements();
        app.kitty_active = false;
        assert_eq!(app.kitty_cleanup_sequence(), Some(delete));
        finish(&mut app, base);
    }

    #[test]
    fn late_active_cover_keeps_bytes_but_never_places_old_pixels() {
        let (mut app, base) = test_app("active-resize");
        app.kitty_active = true;
        app.config.online = false;
        app.queue = sample_tracks();
        app.current = Some(0);
        let area = Rect::new(0, 0, 140, 38);
        app.prepare(area);
        let old = app.cover_target.clone().unwrap();
        app.set_cell_size(CellSize {
            width: 8,
            height: 16,
        });
        app.prepare(area);
        let width = old.cell.px_width(old.cols);
        let height = old.cell.px_height(old.rows);
        app.handle_cover_event(CoverEvent::Loaded {
            track_id: old.track_id,
            image: CoverImage {
                cols: old.cols,
                rows: old.rows,
                pixel_width: width,
                pixel_height: height,
                rgb: vec![0; (width * height * 3) as usize],
            },
            bytes: std::sync::Arc::new(vec![1, 2, 3]),
            palette: vec![],
        });
        assert!(app.cover_bytes.is_some());
        assert!(app.cover_attempted.is_none());
        assert!(app.take_post_draw_kitty().is_none());
        app.prepare(area);
        assert_eq!(app.cover_attempted, app.cover_target);
        finish(&mut app, base);
    }

    #[test]
    fn album_requests_survive_resize_and_ignore_previous_scan() {
        let (mut app, base) = test_app("grid-pending");
        app.kitty_active = true;
        app.config.album_view = AlbumViewMode::Grid;
        app.config.online = false;
        app.library = Library::new(
            (0..40)
                .map(|i| {
                    let name = i.to_string();
                    track(&name, "Artist", &name, "Song")
                })
                .collect(),
        );
        app.filtered.dirty = true;
        app.view = View::Albums;
        let area = Rect::new(0, 0, 220, 80);
        app.prepare(area);
        assert!(app.album_cover_requests.len() < app.album_grid_slots.len());
        let old_requests = app.album_cover_requests.clone();
        assert!(!old_requests.is_empty());
        app.prepare(Rect::new(0, 0, 100, 19));
        assert_eq!(app.album_cover_requests, old_requests);
        app.invalidate_album_covers();
        app.prepare(area);
        let fresh = app.album_cover_requests.clone();
        for track_id in old_requests.into_keys() {
            app.handle_cover_event(CoverEvent::NoCover { track_id });
        }
        assert!(app.album_cover_missing.is_empty());
        assert_eq!(app.album_cover_requests, fresh);
        finish(&mut app, base);
    }

    #[test]
    fn album_grid_loads_cover_asynchronously_from_local_art() {
        use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "volna-app-test-{}-grid-async-{nanos}",
            std::process::id()
        ));
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 16, Rgb([200, 40, 60])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        std::fs::write(music.join("cover.png"), png.into_inner()).unwrap();

        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        let (tx, rx) = channel();
        let config = Config {
            cover_mode: CoverMode::Kitty,
            album_view: AlbumViewMode::Grid,
            online: false,
            ..Config::default()
        };
        let mut app = App::new(paths, config, Some(vec![music.clone()]), false, tx);
        wait_for_scan(&rx);
        let mut album_track = track("cov", "Artist", "Album", "Song");
        let path = music.join("song.flac");
        album_track.id = Track::local_id(&path);
        album_track.source = TrackSource::Local { path };
        app.library = Library::new(vec![album_track]);
        app.filtered.dirty = true;
        app.view = View::Albums;
        app.prepare_lists();
        app.prepare(Rect::new(0, 0, 110, 32));
        assert_eq!(app.album_grid_slots.len(), 1);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut loaded = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(event @ AppEvent::Cover(_)) => {
                    app.handle_event(event);
                    if !app.album_cover_images.is_empty() {
                        loaded = true;
                        break;
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(loaded, "album cover should load from the sidecar image");
        let slot = app.album_grid_slots[0].clone();
        assert!(app.album_cover_images.contains_key(&slot.target));
        assert!(app.album_cover_bytes.contains_key(&slot.album_key));
        let out = app.take_post_draw_kitty().expect("kitty placement");
        assert!(out.contains("a=T"));
        assert!(
            app.kitty_cleanup_sequence()
                .is_some_and(|seq| seq.contains("7332"))
        );
        finish(&mut app, base);
    }

    #[test]
    fn from_cover_theme_is_focus_scoped() {
        let (mut app, base) = test_app("from-cover");
        app.config.theme = "from_cover".into();
        app.apply_theme();
        // Without a palette the resolved preset (the midnight fallback) stands.
        let fallback = Theme::preset("midnight");
        assert_eq!(app.theme.accent, fallback.accent);
        assert_eq!(app.theme.surface, fallback.surface);

        // Entering Focus without a cover keeps the normal theme.
        app.toggle_focus_mode();
        assert!(app.focus_mode);
        assert_eq!(app.theme.accent, fallback.accent);

        // A palette in Focus recolours everything from the artwork.
        app.cover_palette = vec![[220, 40, 60], [40, 90, 220], [10, 200, 120]];
        app.apply_theme();
        let derived = Theme::from_palette(&app.cover_palette, &fallback);
        assert_eq!(app.theme, derived);
        assert_ne!(app.theme.surface, fallback.surface);

        // Leaving Focus restores the normal theme.
        app.toggle_focus_mode();
        assert!(!app.focus_mode);
        assert_eq!(app.theme.accent, fallback.accent);
        assert_eq!(app.theme.surface, fallback.surface);

        // Re-entering Focus adopts a cached palette immediately.
        app.toggle_focus_mode();
        assert_eq!(app.theme, derived);
        app.toggle_focus_mode();

        // Palette changes outside Focus never touch the normal theme.
        app.cover_palette = vec![[10, 200, 120], [220, 40, 60]];
        app.apply_theme();
        assert_eq!(app.theme.accent, fallback.accent);

        // The dynamic theme keeps recolouring everywhere, Focus or not.
        app.config.theme = "dynamic".into();
        app.apply_theme();
        assert_eq!(
            app.theme,
            Theme::from_palette(&app.cover_palette, &fallback)
        );
        finish(&mut app, base);
    }
}
