use crate::util::{compress_home, expand_tilde, home_dir};
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "volna";
pub const STATE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverMode {
    #[default]
    Auto,
    Kitty,
    Off,
}

impl CoverMode {
    pub fn next(self) -> Self {
        match self {
            CoverMode::Auto => CoverMode::Kitty,
            CoverMode::Kitty => CoverMode::Off,
            CoverMode::Off => CoverMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CoverMode::Auto => "Auto",
            CoverMode::Kitty => "Kitty",
            CoverMode::Off => "Off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl CoverSize {
    pub fn next(self) -> Self {
        match self {
            CoverSize::Small => CoverSize::Medium,
            CoverSize::Medium => CoverSize::Large,
            CoverSize::Large => CoverSize::Small,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CoverSize::Small => "Small",
            CoverSize::Medium => "Medium",
            CoverSize::Large => "Large",
        }
    }

    /// Fraction of the available square that the artwork should occupy.
    pub fn factor(self) -> f64 {
        match self {
            CoverSize::Small => 0.62,
            CoverSize::Medium => 0.80,
            CoverSize::Large => 0.96,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    Title,
    #[default]
    Artist,
    Album,
    Year,
    Duration,
    DateAdded,
    TrackNo,
}

impl SortKey {
    pub const ALL: [SortKey; 7] = [
        SortKey::Title,
        SortKey::Artist,
        SortKey::Album,
        SortKey::Year,
        SortKey::Duration,
        SortKey::DateAdded,
        SortKey::TrackNo,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Title => "Title",
            SortKey::Artist => "Artist",
            SortKey::Album => "Album",
            SortKey::Year => "Year",
            SortKey::Duration => "Duration",
            SortKey::DateAdded => "Date added",
            SortKey::TrackNo => "Track number",
        }
    }
}

/// Sort criterion for the Albums list; the pill in the Albums header and the
/// `o` / `O` keys cycle it there, mirroring the Tracks sort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlbumSortKey {
    /// Album title, then artist.
    #[default]
    Album,
    Artist,
    Year,
    /// Track count, fewest first when ascending.
    Tracks,
    Duration,
}

impl AlbumSortKey {
    pub const ALL: [AlbumSortKey; 5] = [
        AlbumSortKey::Album,
        AlbumSortKey::Artist,
        AlbumSortKey::Year,
        AlbumSortKey::Tracks,
        AlbumSortKey::Duration,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            AlbumSortKey::Album => "Album",
            AlbumSortKey::Artist => "Artist",
            AlbumSortKey::Year => "Year",
            AlbumSortKey::Tracks => "Tracks",
            AlbumSortKey::Duration => "Duration",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlbumViewMode {
    #[default]
    Auto,
    Grid,
    List,
}

impl AlbumViewMode {
    pub fn next(self) -> Self {
        match self {
            AlbumViewMode::Auto => AlbumViewMode::Grid,
            AlbumViewMode::Grid => AlbumViewMode::List,
            AlbumViewMode::List => AlbumViewMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AlbumViewMode::Auto => "Auto",
            AlbumViewMode::Grid => "Grid",
            AlbumViewMode::List => "List",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    pub fn next(self) -> Self {
        match self {
            Density::Comfortable => Density::Compact,
            Density::Compact => Density::Comfortable,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Density::Comfortable => "Comfortable",
            Density::Compact => "Compact",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiniMode {
    Auto,
    On,
    #[default]
    Off,
}

impl MiniMode {
    pub fn next(self) -> Self {
        match self {
            MiniMode::Auto => MiniMode::On,
            MiniMode::On => MiniMode::Off,
            MiniMode::Off => MiniMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MiniMode::Auto => "Auto",
            MiniMode::On => "On",
            MiniMode::Off => "Off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnMode {
    #[default]
    Auto,
    Full,
    TitleArtist,
    TitleAlbum,
    TitleOnly,
}

impl ColumnMode {
    pub const ALL: [ColumnMode; 5] = [
        ColumnMode::Auto,
        ColumnMode::Full,
        ColumnMode::TitleArtist,
        ColumnMode::TitleAlbum,
        ColumnMode::TitleOnly,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|c| *c == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            ColumnMode::Auto => "Auto",
            ColumnMode::Full => "Title · Artist · Album",
            ColumnMode::TitleArtist => "Title · Artist",
            ColumnMode::TitleAlbum => "Title · Album",
            ColumnMode::TitleOnly => "Title only",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizerMode {
    #[default]
    Off,
    #[serde(alias = "mirror")]
    Bars,
    #[serde(alias = "trail")]
    Wave,
    Symbols,
}

impl VisualizerMode {
    pub const ALL: [VisualizerMode; 4] = [
        VisualizerMode::Off,
        VisualizerMode::Bars,
        VisualizerMode::Wave,
        VisualizerMode::Symbols,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|v| *v == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            VisualizerMode::Off => "Off",
            VisualizerMode::Bars => "Bars",
            VisualizerMode::Wave => "Wave",
            VisualizerMode::Symbols => "Symbols",
        }
    }
}

/// Configurable key bindings. Values are single characters (case sensitive),
/// or named keys such as `space`, `enter`, `tab`, `esc`, `f1`, with optional
/// `ctrl+` / `alt+` prefixes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyBindings {
    pub quit: String,
    pub help: String,
    pub focus_mode: String,
    pub search: String,
    pub play_pause: String,
    pub next: String,
    pub prev: String,
    pub sidebar: String,
    pub right_panel: String,
    pub visualizer: String,
    pub mini_mode: String,
    pub sort_cycle: String,
    pub sort_reverse: String,
    pub album_view: String,
    pub soulseek: String,
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            quit: "q".into(),
            help: "?".into(),
            focus_mode: "f".into(),
            search: "/".into(),
            play_pause: " ".into(),
            next: "n".into(),
            prev: "p".into(),
            sidebar: "[".into(),
            right_panel: "]".into(),
            visualizer: "v".into(),
            mini_mode: "M".into(),
            sort_cycle: "o".into(),
            sort_reverse: "O".into(),
            album_view: "V".into(),
            soulseek: "f6".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Quit,
    Help,
    FocusMode,
    Search,
    PlayPause,
    Next,
    Prev,
    Sidebar,
    RightPanel,
    Visualizer,
    MiniMode,
    SortCycle,
    SortReverse,
    AlbumView,
    Soulseek,
}

impl KeyBindings {
    fn bindings(&self) -> [(&str, KeyAction); 15] {
        [
            (&self.quit, KeyAction::Quit),
            (&self.help, KeyAction::Help),
            (&self.focus_mode, KeyAction::FocusMode),
            (&self.search, KeyAction::Search),
            (&self.play_pause, KeyAction::PlayPause),
            (&self.next, KeyAction::Next),
            (&self.prev, KeyAction::Prev),
            (&self.sidebar, KeyAction::Sidebar),
            (&self.right_panel, KeyAction::RightPanel),
            (&self.visualizer, KeyAction::Visualizer),
            (&self.mini_mode, KeyAction::MiniMode),
            (&self.sort_cycle, KeyAction::SortCycle),
            (&self.sort_reverse, KeyAction::SortReverse),
            (&self.album_view, KeyAction::AlbumView),
            (&self.soulseek, KeyAction::Soulseek),
        ]
    }

    pub fn action_for(&self, code: KeyCode, modifiers: KeyModifiers) -> Option<KeyAction> {
        self.bindings()
            .into_iter()
            .find(|(binding, _)| binding_matches(binding, code, modifiers))
            .map(|(_, action)| action)
    }
}

fn binding_matches(binding: &str, code: KeyCode, modifiers: KeyModifiers) -> bool {
    if binding.is_empty() {
        return false;
    }
    // A single space is a valid character binding; everything else ignores
    // surrounding whitespace.
    let raw = if binding == " " {
        "space"
    } else {
        binding.trim()
    };
    if raw.is_empty() {
        return false;
    }
    let mut rest = raw;
    let mut want_ctrl = false;
    let mut want_alt = false;
    loop {
        let lower = rest.to_ascii_lowercase();
        if let Some(after) = lower.strip_prefix("ctrl+") {
            want_ctrl = true;
            let cut = rest.len() - after.len();
            rest = &rest[cut..];
        } else if let Some(after) = lower.strip_prefix("alt+") {
            want_alt = true;
            let cut = rest.len() - after.len();
            rest = &rest[cut..];
        } else {
            break;
        }
    }
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    if ctrl != want_ctrl || alt != want_alt {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    let named = match lower.as_str() {
        "space" => Some(KeyCode::Char(' ')),
        "enter" | "return" => Some(KeyCode::Enter),
        "tab" => Some(KeyCode::Tab),
        "backtab" => Some(KeyCode::BackTab),
        "esc" | "escape" => Some(KeyCode::Esc),
        "up" => Some(KeyCode::Up),
        "down" => Some(KeyCode::Down),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" => Some(KeyCode::PageUp),
        "pagedown" => Some(KeyCode::PageDown),
        "backspace" => Some(KeyCode::Backspace),
        "delete" | "del" => Some(KeyCode::Delete),
        "f1" => Some(KeyCode::F(1)),
        "f2" => Some(KeyCode::F(2)),
        "f3" => Some(KeyCode::F(3)),
        "f4" => Some(KeyCode::F(4)),
        "f5" => Some(KeyCode::F(5)),
        "f6" => Some(KeyCode::F(6)),
        "f7" => Some(KeyCode::F(7)),
        "f8" => Some(KeyCode::F(8)),
        "f9" => Some(KeyCode::F(9)),
        "f10" => Some(KeyCode::F(10)),
        "f11" => Some(KeyCode::F(11)),
        "f12" => Some(KeyCode::F(12)),
        _ => None,
    };
    match named {
        Some(key) => code == key,
        None => {
            let mut chars = rest.chars();
            match (chars.next(), chars.next()) {
                (Some(expected), None) => code == KeyCode::Char(expected),
                _ => false,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "Off",
            RepeatMode::All => "All",
            RepeatMode::One => "One",
        }
    }
}

/// Optional per-color overrides from the `[colors]` table of `config.toml`.
/// Values may be `#rrggbb` or ANSI color names (`red`, `lightblue`, ...).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent2: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface_hi: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_accent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    pub music_dirs: Vec<PathBuf>,
    pub cover_mode: CoverMode,
    pub mouse: bool,
    pub colors: ColorOverrides,
    pub show_sidebar: bool,
    pub show_right_panel: bool,
    pub cover_size: CoverSize,
    pub fps: u16,
    pub density: Density,
    pub mini_mode: MiniMode,
    pub sidebar_width: u16,
    pub right_panel_width: u16,
    pub sort_key: SortKey,
    pub sort_desc: bool,
    pub album_sort_key: AlbumSortKey,
    pub album_sort_desc: bool,
    pub album_view: AlbumViewMode,
    pub online: bool,
    pub columns: ColumnMode,
    pub visualizer_mode: VisualizerMode,
    pub visualizer_fps: u16,
    pub crossfade_seconds: u8,
    pub keys: KeyBindings,
    /// Where the bundled slskd saves downloads. None keeps the default folder
    /// under the Volna data directory; external slskd instances decide for
    /// themselves and ignore this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soulseek_download_dir: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: "midnight".to_string(),
            music_dirs: vec![PathBuf::from("~/Music")],
            cover_mode: CoverMode::Auto,
            mouse: true,
            colors: ColorOverrides::default(),
            show_sidebar: true,
            show_right_panel: true,
            cover_size: CoverSize::Medium,
            fps: 30,
            density: Density::Comfortable,
            mini_mode: MiniMode::Auto,
            sidebar_width: 22,
            right_panel_width: 34,
            sort_key: SortKey::Artist,
            sort_desc: false,
            album_sort_key: AlbumSortKey::default(),
            album_sort_desc: false,
            album_view: AlbumViewMode::Auto,
            online: true,
            columns: ColumnMode::Auto,
            visualizer_mode: VisualizerMode::Off,
            visualizer_fps: 24,
            crossfade_seconds: 0,
            keys: KeyBindings::default(),
            soulseek_download_dir: None,
        }
    }
}

impl Config {
    pub fn expanded_music_dirs(&self) -> Vec<PathBuf> {
        dedup_dirs(
            self.music_dirs
                .iter()
                .map(|p| expand_tilde(&p.to_string_lossy())),
        )
    }

    /// Loads the configuration. Missing files are created with a documented
    /// default; broken files are backed up so the user does not lose them.
    pub fn load_or_init(path: &Path) -> (Config, Vec<String>) {
        let mut warnings = Vec::new();
        if !path.exists() {
            let config = Config::default();
            if let Err(err) = config.save(path) {
                warnings.push(format!("Could not create {}: {err}", path.display()));
            }
            return (config, warnings);
        }
        match fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))
            .and_then(|text| toml::from_str::<Config>(&text).context("parsing TOML"))
        {
            Ok(mut config) => {
                if config.music_dirs.is_empty() && !path.exists() {
                    config.music_dirs = Config::default().music_dirs;
                }
                (config, warnings)
            }
            Err(err) => {
                let backup = path.with_extension("toml.bak");
                if let Err(rename_err) = fs::rename(path, &backup) {
                    warnings.push(format!(
                        "Config is invalid ({err}); could not create backup: {rename_err}"
                    ));
                } else {
                    warnings.push(format!(
                        "Config was invalid ({err}); moved to {} and reset to defaults",
                        backup.display()
                    ));
                }
                let config = Config::default();
                let _ = config.save(path);
                (config, warnings)
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let body = toml::to_string_pretty(self).context("serializing config")?;
        let header = "# Volna configuration\n\
                      # Colors accept #rrggbb hex values or ANSI names (red, lightblue, ...).\n\
                      # Remove the '#' in [colors] to override colors of the active theme.\n\n";
        write_atomic(path, format!("{header}{body}").as_bytes())
    }

    pub fn compact_music_dir(path: &Path) -> String {
        compress_home(path)
    }
}

fn dedup_dirs<I: IntoIterator<Item = PathBuf>>(iter: I) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in iter {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp)
            .with_context(|| format!("creating temporary file {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("writing {}", tmp.display()))?;
        let _ = file.sync_all();
    }
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Session state persisted between launches (queue, position, volume, modes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedState {
    pub version: u32,
    pub queue: Vec<String>,
    pub current: Option<usize>,
    pub position: f64,
    pub volume: u8,
    pub muted: bool,
    pub repeat: RepeatMode,
    pub shuffle: bool,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            queue: Vec::new(),
            current: None,
            position: 0.0,
            volume: 70,
            muted: false,
            repeat: RepeatMode::Off,
            shuffle: false,
        }
    }
}

impl PersistedState {
    pub fn load(path: &Path) -> (Self, Option<String>) {
        if !path.exists() {
            return (Self::default(), None);
        }
        match fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|text| serde_json::from_str::<PersistedState>(&text).map_err(Into::into))
        {
            Ok(mut state) => {
                state.volume = state.volume.min(100);
                state.position = if state.position.is_finite() && state.position >= 0.0 {
                    state.position
                } else {
                    0.0
                };
                if state.current.is_some_and(|i| i >= state.queue.len()) {
                    state.current = None;
                }
                (state, None)
            }
            Err(err) => (
                Self::default(),
                Some(format!(
                    "Could not read saved session ({}): starting fresh",
                    err
                )),
            ),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_vec_pretty(self).context("serializing session state")?;
        write_atomic(path, &json)
    }
}

/// Resolved application paths. All persistent files live under XDG directories.
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn resolve() -> Self {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let cache_base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"));
        let data_base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        Self {
            config_dir: config_base.join(APP_NAME),
            cache_dir: cache_base.join(APP_NAME),
            data_dir: data_base.join(APP_NAME),
        }
    }

    pub fn with_base(config_dir: PathBuf, cache_dir: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            config_dir,
            cache_dir,
            data_dir,
        }
    }

    /// Default folder for Soulseek downloads when no override is configured.
    pub fn default_soulseek_downloads(&self) -> PathBuf {
        self.data_dir.join("downloads")
    }

    /// An explicit archive overrides Luna's default XDG download folder.
    pub fn luna_downloads(&self) -> Result<PathBuf, &'static str> {
        match std::env::var_os("VOLNA_LUNA_DIR").map(PathBuf::from) {
            Some(path) if path.is_absolute() => Ok(path),
            Some(_) => Err("VOLNA_LUNA_DIR must be an absolute path"),
            None => Ok(self.data_dir.with_file_name("luna-mod").join("Downloads")),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn state_file(&self) -> PathBuf {
        self.config_dir.join("state.json")
    }

    pub fn cache_file(&self) -> PathBuf {
        self.cache_dir.join("library.json")
    }
}

/// Fully resolved color palette used by the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub accent: Color,
    pub accent2: Color,
    pub text: Color,
    pub muted: Color,
    pub surface: Color,
    pub surface_hi: Color,
    pub border: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub on_accent: Color,
}

pub const THEMES: &[(&str, &str)] = &[
    ("midnight", "Midnight"),
    ("nord", "Nord"),
    ("gruvbox", "Gruvbox"),
    ("rose", "Rosé"),
    ("ocean", "Ocean"),
    ("catppuccin_mocha", "Catppuccin Mocha"),
    ("tokyo_night", "Tokyo Night"),
    ("dracula", "Dracula"),
    ("rose_pine", "Rosé Pine"),
    ("everforest", "Everforest"),
    ("kanagawa", "Kanagawa"),
    ("one_dark", "One Dark"),
    ("dynamic", "Dynamic (cover colors)"),
    ("from_cover", "From cover (Focus)"),
];

/// Upper bound for the raw-cover tint over the Focus background.
pub(crate) const FOCUS_TINT_MAX: f64 = 0.27;

fn relative_luminance(rgb: [u8; 3]) -> f64 {
    let linear = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2])
}

/// Keep the original cover hue when readable. Otherwise interpolate only as
/// far toward white as necessary. Cover-derived surfaces are always dark.
fn readable_cover_color(source: [u8; 3], bg_luma: f64, ratio: f64) -> [u8; 3] {
    let target = ratio * (bg_luma + 0.05) - 0.05;
    if relative_luminance(source) >= target {
        return source;
    }
    let tint = |n: u16| {
        source.map(|c| (u32::from(c) + (u32::from(255 - c) * u32::from(n)).div_ceil(255)) as u8)
    };
    let (mut lo, mut hi) = (0, 255);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if relative_luminance(tint(mid)) < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    tint(hi)
}

impl Theme {
    pub fn preset(name: &str) -> Self {
        match name {
            "nord" => Self {
                accent: rgb(0x88, 0xC0, 0xD0),
                accent2: rgb(0xB4, 0x8E, 0xAD),
                text: rgb(0xEC, 0xEF, 0xF4),
                muted: rgb(0x7B, 0x88, 0xA1),
                surface: rgb(0x2E, 0x34, 0x40),
                surface_hi: rgb(0x3B, 0x42, 0x52),
                border: rgb(0x43, 0x4C, 0x5E),
                success: rgb(0xA3, 0xBE, 0x8C),
                warning: rgb(0xEB, 0xCB, 0x8B),
                error: rgb(0xBF, 0x61, 0x6A),
                on_accent: rgb(0x2E, 0x34, 0x40),
            },
            "gruvbox" => Self {
                accent: rgb(0xFA, 0xBD, 0x2F),
                accent2: rgb(0xFE, 0x80, 0x19),
                text: rgb(0xEB, 0xDB, 0xB2),
                muted: rgb(0x92, 0x83, 0x74),
                surface: rgb(0x28, 0x28, 0x28),
                surface_hi: rgb(0x3C, 0x38, 0x36),
                border: rgb(0x50, 0x49, 0x45),
                success: rgb(0xB8, 0xBB, 0x26),
                warning: rgb(0xFA, 0xBD, 0x2F),
                error: rgb(0xFB, 0x49, 0x34),
                on_accent: rgb(0x28, 0x28, 0x28),
            },
            "rose" => Self {
                accent: rgb(0xEB, 0xBC, 0xBA),
                accent2: rgb(0xC4, 0xA7, 0xE7),
                text: rgb(0xE0, 0xDE, 0xF4),
                muted: rgb(0x6E, 0x6A, 0x86),
                surface: rgb(0x1F, 0x1D, 0x2E),
                surface_hi: rgb(0x26, 0x23, 0x3A),
                border: rgb(0x40, 0x3D, 0x52),
                success: rgb(0x9C, 0xCF, 0xD8),
                warning: rgb(0xF6, 0xC1, 0x77),
                error: rgb(0xEB, 0x6F, 0x92),
                on_accent: rgb(0x19, 0x17, 0x24),
            },
            "ocean" => Self {
                accent: rgb(0x4F, 0xC3, 0xF7),
                accent2: rgb(0x4D, 0xD0, 0xE1),
                text: rgb(0xE3, 0xF2, 0xFD),
                muted: rgb(0x78, 0x90, 0x9C),
                surface: rgb(0x10, 0x20, 0x27),
                surface_hi: rgb(0x17, 0x31, 0x3B),
                border: rgb(0x23, 0x42, 0x4F),
                success: rgb(0x66, 0xBB, 0x6A),
                warning: rgb(0xFF, 0xCA, 0x28),
                error: rgb(0xEF, 0x53, 0x50),
                on_accent: rgb(0x06, 0x23, 0x2B),
            },
            "catppuccin_mocha" => Self {
                accent: rgb(0xCB, 0xA6, 0xF7),
                accent2: rgb(0xF5, 0xC2, 0xE7),
                text: rgb(0xCD, 0xD6, 0xF4),
                muted: rgb(0x7F, 0x84, 0x9C),
                surface: rgb(0x1E, 0x1E, 0x2E),
                surface_hi: rgb(0x31, 0x32, 0x44),
                border: rgb(0x45, 0x47, 0x5A),
                success: rgb(0xA6, 0xE3, 0xA1),
                warning: rgb(0xF9, 0xE2, 0xAF),
                error: rgb(0xF3, 0x8B, 0xA8),
                on_accent: rgb(0x18, 0x18, 0x25),
            },
            "tokyo_night" => Self {
                accent: rgb(0x7A, 0xA2, 0xF7),
                accent2: rgb(0xBB, 0x9A, 0xF7),
                text: rgb(0xC0, 0xCA, 0xF5),
                muted: rgb(0x56, 0x5F, 0x89),
                surface: rgb(0x1A, 0x1B, 0x26),
                surface_hi: rgb(0x29, 0x2E, 0x42),
                border: rgb(0x3B, 0x42, 0x64),
                success: rgb(0x9E, 0xCE, 0x6A),
                warning: rgb(0xE0, 0xAF, 0x68),
                error: rgb(0xF7, 0x76, 0x8E),
                on_accent: rgb(0x16, 0x17, 0x20),
            },
            "dracula" => Self {
                accent: rgb(0xBD, 0x93, 0xF9),
                accent2: rgb(0xFF, 0x79, 0xC6),
                text: rgb(0xF8, 0xF8, 0xF2),
                muted: rgb(0x62, 0x72, 0xA4),
                surface: rgb(0x21, 0x22, 0x2C),
                surface_hi: rgb(0x34, 0x37, 0x46),
                border: rgb(0x44, 0x47, 0x5A),
                success: rgb(0x50, 0xFA, 0x7B),
                warning: rgb(0xF1, 0xFA, 0x8C),
                error: rgb(0xFF, 0x55, 0x55),
                on_accent: rgb(0x1B, 0x1D, 0x25),
            },
            "rose_pine" => Self {
                accent: rgb(0xEB, 0xBC, 0xBA),
                accent2: rgb(0xC4, 0xA7, 0xE7),
                text: rgb(0xE0, 0xDE, 0xF4),
                muted: rgb(0x6E, 0x6A, 0x86),
                surface: rgb(0x1F, 0x1D, 0x2E),
                surface_hi: rgb(0x26, 0x23, 0x3A),
                border: rgb(0x40, 0x3D, 0x52),
                success: rgb(0x9C, 0xCF, 0xD8),
                warning: rgb(0xF6, 0xC1, 0x77),
                error: rgb(0xEB, 0x6F, 0x92),
                on_accent: rgb(0x19, 0x17, 0x24),
            },
            "everforest" => Self {
                accent: rgb(0xA7, 0xC0, 0x80),
                accent2: rgb(0xE6, 0x9A, 0x5B),
                text: rgb(0xD3, 0xC6, 0xAA),
                muted: rgb(0x85, 0x92, 0x89),
                surface: rgb(0x2D, 0x35, 0x39),
                surface_hi: rgb(0x3A, 0x44, 0x48),
                border: rgb(0x4A, 0x55, 0x59),
                success: rgb(0x8E, 0xB3, 0x79),
                warning: rgb(0xDB, 0xBC, 0x7E),
                error: rgb(0xE6, 0x7E, 0x80),
                on_accent: rgb(0x25, 0x2B, 0x2E),
            },
            "kanagawa" => Self {
                accent: rgb(0x7E, 0x9C, 0xD8),
                accent2: rgb(0xD2, 0x7E, 0x99),
                text: rgb(0xDC, 0xD7, 0xBA),
                muted: rgb(0x72, 0x71, 0x69),
                surface: rgb(0x1F, 0x1F, 0x28),
                surface_hi: rgb(0x2D, 0x2C, 0x3A),
                border: rgb(0x42, 0x40, 0x52),
                success: rgb(0x98, 0xBB, 0x6C),
                warning: rgb(0xE6, 0xC3, 0x84),
                error: rgb(0xC3, 0x40, 0x43),
                on_accent: rgb(0x1B, 0x1B, 0x22),
            },
            "one_dark" => Self {
                accent: rgb(0x61, 0xAF, 0xEF),
                accent2: rgb(0xC6, 0x78, 0xDD),
                text: rgb(0xAB, 0xB2, 0xBF),
                muted: rgb(0x5C, 0x63, 0x7A),
                surface: rgb(0x28, 0x2C, 0x34),
                surface_hi: rgb(0x33, 0x39, 0x46),
                border: rgb(0x3E, 0x44, 0x52),
                success: rgb(0x98, 0xC3, 0x79),
                warning: rgb(0xE5, 0xC0, 0x7B),
                error: rgb(0xE0, 0x6C, 0x75),
                on_accent: rgb(0x1E, 0x22, 0x28),
            },
            _ => Self {
                accent: rgb(0x7A, 0xA2, 0xF7),
                accent2: rgb(0xBB, 0x9A, 0xF7),
                text: rgb(0xDC, 0xE3, 0xF5),
                muted: rgb(0x7B, 0x86, 0xA3),
                surface: rgb(0x18, 0x1D, 0x2B),
                surface_hi: rgb(0x23, 0x2B, 0x3F),
                border: rgb(0x2C, 0x35, 0x50),
                success: rgb(0x7E, 0xE2, 0xB8),
                warning: rgb(0xF6, 0xC1, 0x77),
                error: rgb(0xF7, 0x76, 0x8E),
                on_accent: rgb(0x10, 0x14, 0x1F),
            },
        }
    }

    /// Builds a theme from extracted cover-art colors. The background is
    /// derived by darkening the dominant colors so foreground text stays
    /// readable; presets remain the fallback when artwork has no palette.
    pub fn from_palette(palette: &[[u8; 3]], fallback: &Theme) -> Self {
        if palette.len() < 2 {
            return *fallback;
        }
        let to_color = |c: [u8; 3]| rgb(c[0], c[1], c[2]);
        let dim = |c: [u8; 3], factor: f64| -> [u8; 3] {
            [
                (f64::from(c[0]) * factor).round().clamp(0.0, 255.0) as u8,
                (f64::from(c[1]) * factor).round().clamp(0.0, 255.0) as u8,
                (f64::from(c[2]) * factor).round().clamp(0.0, 255.0) as u8,
            ]
        };
        let mix = |a: [u8; 3], b: [u8; 3], t: f64| -> [u8; 3] {
            [
                (f64::from(a[0]) + (f64::from(b[0]) - f64::from(a[0])) * t) as u8,
                (f64::from(a[1]) + (f64::from(b[1]) - f64::from(a[1])) * t) as u8,
                (f64::from(a[2]) + (f64::from(b[2]) - f64::from(a[2])) * t) as u8,
            ]
        };
        let accent = palette[0];
        let accent2 = palette.get(1).copied().unwrap_or(palette[0]);
        let deep = mix(dim(accent, 0.16), dim(accent2, 0.10), 0.5);
        let surface = mix(deep, [12, 13, 18], 0.55);
        let surface_hi = mix(surface, palette[2.min(palette.len() - 1)], 0.28);
        let border = mix(surface_hi, accent, 0.22);
        // A foreground can land on the flat player, a selected row, or any
        // point of the two-pigment Focus gradient. Bound each channel of the
        // brightest possible backdrop (including integer rounding), once per
        // theme change rather than evaluating contrast in the render loop.
        let upper = std::array::from_fn(|i| {
            let peak = accent[i].max(accent2[i]).max(surface[i]);
            let tinted = f64::from(surface[i]) + FOCUS_TINT_MAX * f64::from(peak - surface[i]);
            surface_hi[i].max(tinted.ceil() as u8)
        });
        let bg_luma = relative_luminance(upper);
        let ink = |source, min| to_color(readable_cover_color(source, bg_luma, min));
        Self {
            accent: ink(accent, 4.5),
            accent2: ink(accent2, 4.5),
            text: ink([0xEC, 0xEF, 0xF4], 4.5),
            muted: ink(mix([0x8A, 0x90, 0xA0], accent, 0.25), 4.5),
            surface: to_color(surface),
            surface_hi: to_color(surface_hi),
            border: ink(border, 3.0),
            success: ink([0x7E, 0xE2, 0xB8], 4.5),
            warning: ink([0xF6, 0xC1, 0x77], 4.5),
            error: ink([0xF7, 0x76, 0x8E], 4.5),
            on_accent: to_color(surface),
        }
    }

    /// Resolves a theme preset and applies user color overrides. Invalid
    /// override values are ignored so a typo never breaks the interface.
    pub fn resolve(name: &str, overrides: &ColorOverrides) -> Self {
        let mut theme = Self::preset(name);
        if let Some(c) = overrides.accent.as_deref().and_then(parse_color) {
            theme.accent = c;
        }
        if let Some(c) = overrides.accent2.as_deref().and_then(parse_color) {
            theme.accent2 = c;
        }
        if let Some(c) = overrides.text.as_deref().and_then(parse_color) {
            theme.text = c;
        }
        if let Some(c) = overrides.muted.as_deref().and_then(parse_color) {
            theme.muted = c;
        }
        if let Some(c) = overrides.surface.as_deref().and_then(parse_color) {
            theme.surface = c;
        }
        if let Some(c) = overrides.surface_hi.as_deref().and_then(parse_color) {
            theme.surface_hi = c;
        }
        if let Some(c) = overrides.border.as_deref().and_then(parse_color) {
            theme.border = c;
        }
        if let Some(c) = overrides.success.as_deref().and_then(parse_color) {
            theme.success = c;
        }
        if let Some(c) = overrides.warning.as_deref().and_then(parse_color) {
            theme.warning = c;
        }
        if let Some(c) = overrides.error.as_deref().and_then(parse_color) {
            theme.error = c;
        }
        if let Some(c) = overrides.on_accent.as_deref().and_then(parse_color) {
            theme.on_accent = c;
        }
        theme
    }

    pub fn rgb_accent(&self) -> (u8, u8, u8) {
        color_to_rgb(self.accent).unwrap_or((0x7A, 0xA2, 0xF7))
    }

    pub fn rgb_accent2(&self) -> (u8, u8, u8) {
        color_to_rgb(self.accent2).unwrap_or((0xBB, 0x9A, 0xF7))
    }

    /// Display name for a theme id (falls back to the id itself).
    pub fn display_name(id: &str) -> &str {
        THEMES
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, name)| *name)
            .unwrap_or(id)
    }

    /// Cycles through known theme ids; unknown ids start from the first.
    pub fn cycle(id: &str, step: i32) -> &'static str {
        let len = THEMES.len() as i32;
        let current = THEMES.iter().position(|(key, _)| *key == id).unwrap_or(0) as i32;
        let next = (current + step).rem_euclid(len) as usize;
        THEMES[next].0
    }
}

pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

pub fn color_to_rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

/// Parses `#rrggbb`, `#rgb`, or common ANSI color names.
pub fn parse_color(input: &str) -> Option<Color> {
    let s = input.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Color::Rgb(r, g, b));
        }
        if hex.len() == 3 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let expand = |c: char| c.to_digit(16).map(|v| (v * 17) as u8);
            let mut chars = hex.chars();
            let r = expand(chars.next()?)?;
            let g = expand(chars.next()?)?;
            let b = expand(chars.next()?)?;
            return Some(Color::Rgb(r, g, b));
        }
        return None;
    }
    Some(match s.as_str() {
        "reset" | "default" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" | "white" => Color::Gray,
        "darkgray" | "darkgrey" | "brightblack" => Color::DarkGray,
        "lightred" | "brightred" => Color::LightRed,
        "lightgreen" | "brightgreen" => Color::LightGreen,
        "lightyellow" | "brightyellow" => Color::LightYellow,
        "lightblue" | "brightblue" => Color::LightBlue,
        "lightmagenta" | "brightmagenta" => Color::LightMagenta,
        "lightcyan" | "brightcyan" => Color::LightCyan,
        "lightwhite" | "brightwhite" => Color::White,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "volna-config-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_colors() {
        assert_eq!(parse_color("#ff00aa"), Some(Color::Rgb(255, 0, 170)));
        assert_eq!(parse_color("#f0a"), Some(Color::Rgb(255, 0, 170)));
        assert_eq!(parse_color("lightblue"), Some(Color::LightBlue));
        assert_eq!(parse_color("nonsense"), None);
        assert_eq!(parse_color("#12"), None);
    }

    #[test]
    fn theme_cycle_and_overrides() {
        assert_eq!(Theme::cycle("midnight", 1), "nord");
        assert_eq!(Theme::cycle("ocean", 1), "catppuccin_mocha");
        assert_eq!(Theme::cycle("dynamic", 1), "from_cover");
        assert_eq!(Theme::cycle("from_cover", 1), "midnight");
        assert_eq!(Theme::cycle("unknown", -1), "from_cover");
        let overrides = ColorOverrides {
            accent: Some("#010203".into()),
            error: Some("not-a-color".into()),
            ..ColorOverrides::default()
        };
        let theme = Theme::resolve("nord", &overrides);
        assert_eq!(theme.accent, Color::Rgb(1, 2, 3));
        assert_eq!(theme.error, Theme::preset("nord").error);
    }

    #[test]
    fn config_roundtrip_and_recovery() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("config.toml");
        let (config, warnings) = Config::load_or_init(&path);
        assert!(warnings.is_empty());
        assert_eq!(config, Config::default());
        assert!(path.exists());

        let mut edited = config.clone();
        edited.theme = "nord".into();
        edited.music_dirs = vec![PathBuf::from("/music/one"), PathBuf::from("~/Other")];
        edited.cover_mode = CoverMode::Kitty;
        edited.colors.accent = Some("#abcdef".into());
        edited.save(&path).unwrap();
        let (loaded, warnings) = Config::load_or_init(&path);
        assert!(warnings.is_empty());
        assert_eq!(loaded, edited);

        fs::write(&path, "theme = [broken").unwrap();
        let (recovered, warnings) = Config::load_or_init(&path);
        assert_eq!(recovered, Config::default());
        assert!(!warnings.is_empty());
        assert!(path.with_extension("toml.bak").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn partial_config_uses_defaults() {
        let parsed: Config = toml::from_str("theme = \"ocean\"\n").unwrap();
        assert_eq!(parsed.theme, "ocean");
        assert_eq!(parsed.music_dirs, Config::default().music_dirs);
        assert!(parsed.mouse);
        assert_eq!(parsed.cover_mode, CoverMode::Auto);
    }

    #[test]
    fn state_roundtrip_and_sanitizing() {
        let dir = temp_dir("state");
        let path = dir.join("state.json");
        let state = PersistedState {
            queue: vec!["local:/a.flac".into(), "local:/b.flac".into()],
            current: Some(1),
            position: 42.5,
            volume: 80,
            repeat: RepeatMode::All,
            shuffle: true,
            ..PersistedState::default()
        };
        state.save(&path).unwrap();
        let (loaded, err) = PersistedState::load(&path);
        assert!(err.is_none());
        assert_eq!(loaded, state);

        let mut bad = state.clone();
        bad.volume = 200;
        bad.position = -3.0;
        bad.current = Some(9);
        bad.save(&path).unwrap();
        let (loaded, _) = PersistedState::load(&path);
        assert_eq!(loaded.volume, 100);
        assert_eq!(loaded.position, 0.0);
        assert_eq!(loaded.current, None);

        fs::write(&path, "{not json").unwrap();
        let (loaded, err) = PersistedState::load(&path);
        assert!(err.is_some());
        assert_eq!(loaded.queue.len(), 0);
        assert_eq!(loaded.volume, 70);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn repeat_and_cover_cycles() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);
        assert_eq!(CoverMode::Auto.next(), CoverMode::Kitty);
        assert_eq!(CoverMode::Kitty.next(), CoverMode::Off);
        assert_eq!(CoverMode::Off.next(), CoverMode::Auto);
    }

    #[test]
    fn defaults_cover_new_customization_and_compatible_partial_files() {
        let defaults = Config::default();
        assert_eq!(defaults.theme, "midnight");
        assert_eq!(defaults.cover_size, CoverSize::Medium);
        assert!(defaults.show_sidebar);
        assert!(defaults.show_right_panel);
        assert_eq!(defaults.fps, 30);
        assert_eq!(defaults.density, Density::Comfortable);
        assert_eq!(defaults.mini_mode, MiniMode::Auto);
        assert_eq!(defaults.sort_key, SortKey::Artist);
        assert!(!defaults.sort_desc);
        assert_eq!(defaults.album_view, AlbumViewMode::Auto);
        assert_eq!(defaults.columns, ColumnMode::Auto);
        assert_eq!(defaults.visualizer_mode, VisualizerMode::Off);
        assert_eq!(defaults.visualizer_fps, 24);
        assert!(defaults.online);
        assert_eq!(defaults.sidebar_width, 22);
        assert_eq!(defaults.right_panel_width, 34);
        assert_eq!(defaults.keys, KeyBindings::default());

        // A 0.1-style config without the new fields still parses.
        let old = r#"
theme = "nord"
music_dirs = ["~/Music"]
cover_mode = "kitty"
mouse = false
"#;
        let parsed: Config = toml::from_str(old).unwrap();
        assert_eq!(parsed.theme, "nord");
        assert_eq!(parsed.cover_mode, CoverMode::Kitty);
        assert!(!parsed.mouse);
        assert_eq!(parsed.cover_size, CoverSize::Medium);
        assert_eq!(parsed.mini_mode, MiniMode::Auto);
        assert_eq!(parsed.visualizer_mode, VisualizerMode::Off);
        assert!(parsed.online);
        assert_eq!(parsed.keys.visualizer, "v");
    }

    #[test]
    fn legacy_mirror_migrates_to_bars_and_roundtrips() {
        let c: Config = toml::from_str("visualizer_mode = 'mirror'\nfps = 45").unwrap();
        assert_eq!(c.visualizer_mode, VisualizerMode::Bars);
        assert_eq!(c.fps, 45);
        assert!(
            toml::to_string(&c)
                .unwrap()
                .contains("visualizer_mode = \"bars\"")
        );
        assert!(
            !VisualizerMode::ALL
                .iter()
                .any(|mode| mode.label() == "Mirror")
        );
    }

    #[test]
    fn legacy_trail_loads_as_wave_without_resetting_settings() {
        let dir = temp_dir("legacy-trail");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "visualizer_mode = 'trail'\nvisualizer_fps = 43\ntheme = 'nord'\n[ keys ]\nquit = 'X'\n",
        )
        .unwrap();

        let (config, warnings) = Config::load_or_init(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(config.visualizer_mode, VisualizerMode::Wave);
        assert_eq!(config.visualizer_fps, 43);
        assert_eq!(config.theme, "nord");
        assert_eq!(config.keys.quit, "X");
        assert!(!path.with_extension("toml.bak").exists());
        config.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("visualizer_mode = \"wave\"")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn serialized_config_contains_and_roundtrips_new_fields() {
        let dir = temp_dir("newfields");
        let path = dir.join("config.toml");
        let mut config = Config {
            theme: "catppuccin_mocha".into(),
            cover_size: CoverSize::Large,
            show_sidebar: false,
            show_right_panel: false,
            sidebar_width: 28,
            right_panel_width: 42,
            sort_key: SortKey::DateAdded,
            sort_desc: true,
            album_view: AlbumViewMode::Grid,
            columns: ColumnMode::TitleAlbum,
            visualizer_mode: VisualizerMode::Wave,
            visualizer_fps: 30,
            fps: 45,
            density: Density::Compact,
            mini_mode: MiniMode::Off,
            online: false,
            ..Config::default()
        };
        config.keys.focus_mode = "ctrl+f".into();
        config.keys.quit = "X".into();
        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for key in [
            "cover_size",
            "show_sidebar",
            "sort_key",
            "album_view",
            "columns",
            "visualizer_mode",
            "online",
            "focus_mode",
        ] {
            assert!(text.contains(key), "missing {key} in config output");
        }
        let (loaded, warnings) = Config::load_or_init(&path);
        assert!(warnings.is_empty());
        assert_eq!(loaded, config);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn every_theme_is_stable_and_dynamic_uses_palette() {
        assert!(THEMES.len() >= 13);
        for (id, label) in THEMES {
            assert!(!label.is_empty());
            let theme = Theme::resolve(id, &ColorOverrides::default());
            assert_ne!(theme.accent, theme.surface, "theme {id} has no contrast");
        }
        let mut id = "midnight";
        for _ in 0..THEMES.len() {
            id = Theme::cycle(id, 1);
        }
        assert_eq!(id, "midnight");

        let base = Theme::resolve("midnight", &ColorOverrides::default());
        let dynamic = Theme::from_palette(&[[220, 40, 60], [40, 90, 220]], &base);
        assert_ne!(dynamic.accent, base.accent);
        assert_ne!(dynamic.surface_hi, dynamic.surface);
        assert_eq!(
            Theme::from_palette(&[], &base),
            base,
            "no palette falls back to preset"
        );
    }

    #[test]
    fn new_enums_cycle_through_all_variants() {
        let mut size = CoverSize::Small;
        for _ in 0..3 {
            size = size.next();
        }
        assert_eq!(size, CoverSize::Small);
        let mut sort = SortKey::Title;
        for _ in 0..SortKey::ALL.len() {
            sort = sort.next();
        }
        assert_eq!(sort, SortKey::Title);
        let mut view = AlbumViewMode::Auto;
        view = view.next();
        assert_eq!(view, AlbumViewMode::Grid);
        view = view.next();
        assert_eq!(view, AlbumViewMode::List);
        view = view.next();
        assert_eq!(view, AlbumViewMode::Auto);
        let mut columns = ColumnMode::Auto;
        for _ in 0..ColumnMode::ALL.len() {
            columns = columns.next();
        }
        assert_eq!(columns, ColumnMode::Auto);
        // Visualizer cycle order: off -> bars -> wave -> symbols.
        // Starting from off, each next() lands on the following mode.
        let order = [
            VisualizerMode::Bars,
            VisualizerMode::Wave,
            VisualizerMode::Symbols,
            VisualizerMode::Off,
        ];
        let mut vis = VisualizerMode::Off;
        for expected in order {
            vis = vis.next();
            assert_eq!(vis, expected);
        }
        // Reverse stepping (cycle_visualizer(-1)) walks the same ring backwards.
        let mut rev = VisualizerMode::Off;
        for _ in 0..VisualizerMode::ALL.len() - 1 {
            rev = rev.next();
        }
        assert_eq!(rev, VisualizerMode::Symbols, "reverse from off is symbols");
        let mut mini = MiniMode::Auto;
        mini = mini.next();
        assert_eq!(mini, MiniMode::On);
        mini = mini.next();
        assert_eq!(mini, MiniMode::Off);
    }

    #[test]
    fn key_bindings_parse_characters_modifiers_and_named_keys() {
        let mut keys = KeyBindings::default();
        assert_eq!(
            keys.action_for(KeyCode::Char('f'), KeyModifiers::NONE),
            Some(KeyAction::FocusMode)
        );
        assert_eq!(
            keys.action_for(KeyCode::Char(' '), KeyModifiers::NONE),
            Some(KeyAction::PlayPause)
        );
        assert_eq!(
            keys.action_for(KeyCode::Char('F'), KeyModifiers::NONE),
            None,
            "character bindings are case sensitive"
        );
        keys.focus_mode = "ctrl+f".into();
        keys.quit = "q".into();
        keys.search = "f2".into();
        assert_eq!(
            keys.action_for(KeyCode::Char('f'), KeyModifiers::CONTROL),
            Some(KeyAction::FocusMode)
        );
        assert_eq!(
            keys.action_for(KeyCode::F(2), KeyModifiers::NONE),
            Some(KeyAction::Search)
        );
        assert_eq!(keys.action_for(KeyCode::Esc, KeyModifiers::NONE), None);
        // Empty bindings are ignored rather than matching every key.
        keys.quit.clear();
        assert_eq!(
            keys.action_for(KeyCode::Char('q'), KeyModifiers::NONE),
            None
        );
    }

    #[test]
    fn old_state_json_loads_with_defaults() {
        let dir = temp_dir("oldstate");
        let path = dir.join("state.json");
        fs::write(
            &path,
            r#"{"version":1,"queue":["a"],"volume":55,"repeat":"all"}"#,
        )
        .unwrap();
        let (state, err) = PersistedState::load(&path);
        assert!(err.is_none());
        assert_eq!(state.queue, vec!["a"]);
        assert_eq!(state.volume, 55);
        assert_eq!(state.repeat, RepeatMode::All);
        assert_eq!(state.current, None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dirs_are_expanded_and_deduped() {
        let config = Config {
            music_dirs: vec![
                PathBuf::from("/music/a"),
                PathBuf::from("/music/a"),
                PathBuf::from("/music/b"),
            ],
            ..Config::default()
        };
        let dirs = config.expanded_music_dirs();
        assert_eq!(
            dirs,
            vec![PathBuf::from("/music/a"), PathBuf::from("/music/b")]
        );
    }
}
