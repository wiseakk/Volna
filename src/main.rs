//! Volna entry point: CLI parsing, terminal setup and the event loop.

use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseEventKind,
};
use crossterm::{SynchronizedUpdate, execute};
use ratatui::layout::Rect;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use volna::app::{App, AppEvent};
use volna::config::{Config, Paths};
use volna::cover::kitty_delete_sequence;
use volna::terminal::CellSize;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(feature = "soulseek-edition")]
const HELP_TEXT: &str = "\
Volna — a modern terminal music player (Soulseek edition)

USAGE:
    volna [OPTIONS] [MUSIC_DIR...]

OPTIONS:
    -h, --help       Show this help
    -V, --version    Show version
        --rescan     Ignore the cached library and rescan every file
    --             Treat all following arguments as music directories

ARGS:
    MUSIC_DIR...     Folders to use for this run instead of the folders saved
                     in the config (they are not written to config.toml)

FILES:
    ~/.config/volna/config.toml     Appearance and music folders
    ~/.config/volna/state.json      Queue, position, volume, mode
    ~/.cache/volna/library.json     Scanned library cache

KEYS:
    F6 Soulseek · F7 Yandex catalogue · F8 transfers
    Space play/pause · Enter play/open · n/p next/prev
    ←/→ seek 5s · ,/. seek 1s · +/- volume · m mute
    s shuffle · r repeat · a add to queue · A add all shown
    1-5 views · Tab cycle · / search · ? help · q quit
    f Focus Mode · v visualizer · V album layout · o/O sort
    M mini mode · [ / ] toggle sidebar / Now Playing panel

This edition ships slskd right next to Volna: press F6, sign in to
Soulseek and download — no separate slskd install, no API key entry.
Yandex token extraction and native Yandex downloads are not part of
this edition; catalogue search, local import and playback stay.

Playback uses the mpv shipped next to Volna, falling back to `mpv` from
PATH. Lyrics/cover lookups use `curl`, and the audio visualizer captures
system audio: `parec` on Linux, WASAPI loopback on Windows, CoreAudio
process tap on macOS.
";

#[cfg(not(feature = "soulseek-edition"))]
const HELP_TEXT: &str = "\
Volna — a modern terminal music player

USAGE:
    volna [OPTIONS] [MUSIC_DIR...]

OPTIONS:
    -h, --help       Show this help
    -V, --version    Show version
        --rescan     Ignore the cached library and rescan every file
        --extract-yandex-token
                     Find the Yandex token in Luna Mod / Chromium storage
                     and save it to the config dir. Optional: --force to
                     replace an existing token, or a leveldb folder path.
    --force          With --extract-yandex-token, overwrite an old token
    --             Treat all following arguments as music directories

ARGS:
    MUSIC_DIR...     Folders to use for this run instead of the folders saved
                     in the config (they are not written to config.toml)

FILES:
    ~/.config/volna/config.toml     Appearance and music folders
    ~/.config/volna/state.json      Queue, position, volume, mode
    ~/.cache/volna/library.json     Scanned library cache

KEYS:
    F6 Soulseek · F7 Yandex catalogue · F8 transfers
    Space play/pause · Enter play/open · n/p next/prev
    ←/→ seek 5s · ,/. seek 1s · +/- volume · m mute
    s shuffle · r repeat · a add to queue · A add all shown
    1-5 views · Tab cycle · / search · ? help · q quit
    f Focus Mode · v visualizer · V album layout · o/O sort
    M mini mode · [ / ] toggle sidebar / Now Playing panel

Playback uses the mpv shipped next to Volna, falling back to `mpv` from
PATH. Lyrics/cover lookups use `curl`, and the audio visualizer captures
system audio: `parec` on Linux, WASAPI loopback on Windows, CoreAudio
process tap on macOS.
";

struct Cli {
    dirs: Option<Vec<PathBuf>>,
    force_rescan: bool,
}

#[cfg(not(feature = "soulseek-edition"))]
struct ExtractToken {
    explicit: Option<PathBuf>,
    force: bool,
}

enum CliAction {
    Run(Cli),
    #[cfg(not(feature = "soulseek-edition"))]
    ExtractToken(ExtractToken),
    PrintHelp,
    PrintVersion,
    Error(String),
}

fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> CliAction {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut force_rescan = false;
    let mut positional_only = false;
    let mut saw_dir_arg = false;
    #[cfg(not(feature = "soulseek-edition"))]
    let mut extract_token = false;
    #[cfg(not(feature = "soulseek-edition"))]
    let mut token_force = false;
    for arg in args {
        if positional_only {
            dirs.push(expand_arg(&arg));
            saw_dir_arg = true;
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return CliAction::PrintHelp,
            "-V" | "--version" => return CliAction::PrintVersion,
            "--rescan" => force_rescan = true,
            #[cfg(not(feature = "soulseek-edition"))]
            "--extract-yandex-token" => extract_token = true,
            #[cfg(not(feature = "soulseek-edition"))]
            "--force" if extract_token => token_force = true,
            "--" => positional_only = true,
            other if other.starts_with('-') && other.len() > 1 => {
                return CliAction::Error(format!("Unknown option: {other}"));
            }
            other => {
                dirs.push(expand_arg(other));
                saw_dir_arg = true;
            }
        }
    }
    #[cfg(not(feature = "soulseek-edition"))]
    if extract_token {
        // The token scan takes at most one argument: the leveldb folder.
        if dirs.len() > 1 {
            return CliAction::Error(
                "--extract-yandex-token takes at most one directory argument".to_string(),
            );
        }
        return CliAction::ExtractToken(ExtractToken {
            explicit: dirs.pop(),
            force: token_force,
        });
    }
    CliAction::Run(Cli {
        dirs: if saw_dir_arg { Some(dirs) } else { None },
        force_rescan,
    })
}

fn expand_arg(arg: &str) -> PathBuf {
    volna::util::expand_tilde(arg)
}

fn write_raw(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut stdout = io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn set_mouse_capture(enabled: bool) {
    let mut stdout = io::stdout();
    if enabled {
        let _ = execute!(stdout, EnableMouseCapture);
    } else {
        let _ = execute!(stdout, DisableMouseCapture);
    }
    let _ = stdout.flush();
}

fn main() -> ExitCode {
    let cli = match parse_cli(std::env::args().skip(1)) {
        CliAction::PrintHelp => {
            print!("{HELP_TEXT}");
            return ExitCode::SUCCESS;
        }
        CliAction::PrintVersion => {
            println!("volna {VERSION}");
            return ExitCode::SUCCESS;
        }
        #[cfg(not(feature = "soulseek-edition"))]
        CliAction::ExtractToken(job) => {
            let paths = Paths::resolve();
            return match volna::yandex_token::extract(
                job.force,
                job.explicit.as_deref(),
                &paths.config_dir,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("volna: {err}");
                    ExitCode::from(1)
                }
            };
        }
        CliAction::Error(message) => {
            eprintln!("volna: {message}\nTry `volna --help` for usage.");
            return ExitCode::from(2);
        }
        CliAction::Run(cli) => cli,
    };

    if let Some(dirs) = &cli.dirs {
        for dir in dirs {
            if !dir.is_dir() {
                eprintln!("volna: not a directory: {}", dir.display());
                return ExitCode::from(2);
            }
        }
    }

    let paths = Paths::resolve();
    let (config, config_warnings) = Config::load_or_init(&paths.config_file());
    for warning in &config_warnings {
        eprintln!("volna: {warning}");
    }

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(paths, config, cli.dirs, cli.force_rescan, tx.clone());

    // Install terminal. `try_init` enables raw mode and enters the alternate
    // screen; it also registers a panic hook that restores the terminal.
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(err) => {
            eprintln!("volna: cannot initialise terminal: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Chain a cleanup hook after ratatui's so a panic also removes cover art.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Delete images before ratatui restores the user's primary screen.
        let cleanup = format!("{}\x1b[?25h", kitty_delete_sequence(None));
        write_raw(&cleanup);
        previous_hook(info);
    }));

    let mut mouse_enabled = false;
    if app.config.mouse {
        set_mouse_capture(true);
        mouse_enabled = true;
    }

    // Input thread: crossterm's blocking reader cannot be cancelled, but the
    // process exits as soon as the main loop finishes.
    let input_tx = tx.clone();
    thread::Builder::new()
        .name("volna-input".into())
        .spawn(move || {
            while let Ok(ev) = event::read() {
                // Hover events fire at a very high rate; Volna has no hover
                // effects, so drop them before they can wake the UI loop.
                if let Event::Mouse(mouse) = &ev
                    && matches!(mouse.kind, MouseEventKind::Moved)
                {
                    continue;
                }
                if let Event::Key(key) = &ev
                    && key.kind == KeyEventKind::Release
                {
                    continue;
                }
                if input_tx.send(AppEvent::Input(ev)).is_err() {
                    break;
                }
            }
        })
        .ok();

    let mut media = volna::mpris::Bridge::start();
    let result = run_loop(&mut terminal, &mut app, &rx, &mut mouse_enabled, &mut media);
    drop(media);

    // Cleanup order: remove covers, release mouse, save session, leave the
    // alternate screen, then make sure the cursor is visible again.
    if let Some(cleanup) = app.kitty_cleanup_sequence() {
        write_raw(&cleanup);
    }
    if mouse_enabled {
        set_mouse_capture(false);
    }
    app.shutdown();
    ratatui::restore();
    let _ = execute!(io::stdout(), Show);
    let _ = io::stdout().flush();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("volna: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &mpsc::Receiver<AppEvent>,
    mouse_enabled: &mut bool,
    media: &mut Option<volna::mpris::Bridge>,
) -> io::Result<()> {
    let mut next_frame = Instant::now();
    let mut last_area = Rect::default();
    let mut stdout = io::stdout();
    app.redraw_requested = true;
    while !app.should_quit {
        let now = Instant::now();
        if now >= next_frame {
            let fps = u64::from(app.config.fps.clamp(10, 60));
            next_frame = now + Duration::from_nanos(1_000_000_000u64.div_ceil(fps));
            if app.config.mouse != *mouse_enabled {
                set_mouse_capture(app.config.mouse);
                *mouse_enabled = app.config.mouse;
            }
            if let Ok(ws) = crossterm::terminal::window_size() {
                app.set_cell_size(CellSize::from_window(
                    ws.columns, ws.rows, ws.width, ws.height,
                ));
                app.redraw_requested |=
                    (ws.columns, ws.rows) != (last_area.width, last_area.height);
            }
            app.on_frame(now);
            if media
                .as_mut()
                .is_some_and(|bridge| !bridge.update(app, now))
            {
                *media = None;
            }
            if app.take_redraw_request() {
                // Include Ratatui's automatic resize/clear, the diff and Kitty
                // placement in a single terminal update, even on draw errors.
                stdout.sync_update(|out| -> io::Result<()> {
                    terminal.try_draw(|frame| -> io::Result<()> {
                        let area = frame.area();
                        if last_area != area {
                            app.invalidate_placement();
                            last_area = area;
                        }
                        let layout = app.prepare(area);
                        if let Some(pre) = app.take_pre_draw_kitty() {
                            out.write_all(pre.as_bytes())?;
                        }
                        volna::ui::draw_with_layout(frame, app, layout);
                        Ok(())
                    })?;
                    if let Some(post) = app.take_post_draw_kitty() {
                        // Placement moves the cursor. Preserve the search caret.
                        write!(out, "\x1b7{post}\x1b8")?;
                    }
                    Ok(())
                })??;
            }
        }

        // Recheck the deadline after every event, even with a nonempty queue.
        let wait = next_frame.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(event) => app.handle_event(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_flags_and_dirs() {
        match parse_cli(["--rescan".to_string(), "/tmp/music".to_string()]) {
            CliAction::Run(cli) => {
                assert!(cli.force_rescan);
                assert_eq!(cli.dirs, Some(vec![PathBuf::from("/tmp/music")]));
            }
            _ => panic!("expected run"),
        }
        assert!(matches!(
            parse_cli(["--help".to_string()]),
            CliAction::PrintHelp
        ));
        assert!(matches!(
            parse_cli(["--version".to_string()]),
            CliAction::PrintVersion
        ));
        assert!(matches!(
            parse_cli(["--bogus".to_string()]),
            CliAction::Error(_)
        ));
    }

    #[test]
    #[cfg(not(feature = "soulseek-edition"))]
    fn cli_parses_token_extraction() {
        match parse_cli(["--extract-yandex-token".to_string()]) {
            CliAction::ExtractToken(job) => {
                assert!(!job.force);
                assert_eq!(job.explicit, None);
            }
            _ => panic!("expected token extraction"),
        }
        match parse_cli([
            "--extract-yandex-token".to_string(),
            "--force".to_string(),
            "/tmp/leveldb".to_string(),
        ]) {
            CliAction::ExtractToken(job) => {
                assert!(job.force);
                assert_eq!(job.explicit, Some(PathBuf::from("/tmp/leveldb")));
            }
            _ => panic!("expected token extraction"),
        }
        // --force without the extraction flag stays an unknown option.
        assert!(matches!(
            parse_cli(["--force".to_string()]),
            CliAction::Error(_)
        ));
        // More than one directory is rejected.
        assert!(matches!(
            parse_cli([
                "--extract-yandex-token".to_string(),
                "/a".to_string(),
                "/b".to_string()
            ]),
            CliAction::Error(_)
        ));
    }

    #[test]
    #[cfg(feature = "soulseek-edition")]
    fn cli_rejects_yandex_flags_in_soulseek_edition() {
        // The Yandex token flags are unknown options in this edition.
        assert!(matches!(
            parse_cli(["--extract-yandex-token".to_string()]),
            CliAction::Error(_)
        ));
        assert!(matches!(
            parse_cli(["--force".to_string()]),
            CliAction::Error(_)
        ));
        // Ordinary flags still parse.
        match parse_cli(["--rescan".to_string(), "/tmp/music".to_string()]) {
            CliAction::Run(cli) => {
                assert!(cli.force_rescan);
                assert_eq!(cli.dirs, Some(vec![PathBuf::from("/tmp/music")]));
            }
            _ => panic!("expected run"),
        }
    }
}
