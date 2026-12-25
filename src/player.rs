//! Audio playback engine: mpv controlled through its JSON IPC socket.
//!
//! The engine is deliberately decoupled from the library and the UI:
//! * [`MediaResolver`] turns a [`TrackSource`] into a URL playable by mpv.
//!   Adding a streaming service later means adding a resolver, not touching
//!   the engine or the interface.
//! * Commands go to the engine through a channel, events come back through a
//!   callback, so the UI never blocks on audio or IPC.

use crate::model::TrackSource;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Media ready to be handed to the audio engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedMedia {
    /// Path or URL passed to mpv's `loadfile`.
    pub url: String,
    /// Optional HTTP headers for remote streams.
    pub http_headers: Vec<(String, String)>,
}

/// Resolves a track source into something mpv can play. Future services
/// (Yandex Music, "My Wave", ...) implement this trait.
pub trait MediaResolver: Send + Sync {
    fn resolve(&self, source: &TrackSource) -> Result<ResolvedMedia, String>;
}

/// Default resolver: local files are passed through, remote entries are only
/// playable when they already carry a URL.
#[derive(Clone, Debug, Default)]
pub struct DefaultResolver;

impl MediaResolver for DefaultResolver {
    fn resolve(&self, source: &TrackSource) -> Result<ResolvedMedia, String> {
        match source {
            TrackSource::Local { path } => {
                if !path.is_file() {
                    return Err(format!("File not found: {}", path.display()));
                }
                Ok(ResolvedMedia {
                    url: path.to_string_lossy().into_owned(),
                    http_headers: Vec::new(),
                })
            }
            TrackSource::Remote {
                service: _,
                id: _,
                url: Some(url),
            } => Ok(ResolvedMedia {
                url: url.clone(),
                http_headers: Vec::new(),
            }),
            TrackSource::Remote {
                service,
                id,
                url: None,
            } => Err(format!(
                "Streaming service '{service}' is not available yet (track {id})"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlayerEvent {
    TimePos(f64),
    SeekFinished {
        id: u64,
        position: Option<f64>,
        success: bool,
    },
    Duration(f64),
    Pause(bool),
    Volume(f64),
    Mute(bool),
    FileLoaded,
    FileEnded {
        reason: String,
    },
    Error(String),
}

#[derive(Clone, Copy)]
pub(crate) enum FadeDirection {
    In,
    Out,
}

#[derive(Clone, Copy)]
struct GainFade {
    direction: FadeDirection,
    start: Instant,
    duration: Duration,
}

impl GainFade {
    fn sample(self, now: Instant) -> (f64, bool) {
        let phase = (now.saturating_duration_since(self.start).as_secs_f64()
            / self.duration.as_secs_f64())
        .clamp(0.0, 1.0);
        let angle = phase * std::f64::consts::FRAC_PI_2;
        let gain = match self.direction {
            FadeDirection::In => angle.sin(),
            FadeDirection::Out if phase == 1.0 => 0.0,
            FadeDirection::Out => angle.cos(),
        };
        (gain, phase == 1.0)
    }
}

enum PlayerCommand {
    Play {
        media: ResolvedMedia,
        pause: bool,
        start: Option<f64>,
    },
    SetPause(bool),
    SeekAbsolute {
        seconds: f64,
        id: u64,
    },
    SeekRelative(f64),
    SetVolume(u8),
    SetGain(f64),
    Fade(FadeDirection, Instant, Duration),
    SetMute(bool),
    Stop,
    Shutdown,
}

/// Handle to the mpv background worker. Cloning is not needed: the UI keeps a
/// single handle and sends commands through it.
pub struct Player {
    cmd_tx: Option<Sender<PlayerCommand>>,
    worker: Option<JoinHandle<()>>,
}

impl Player {
    pub fn spawn(
        initial_volume: u8,
        initial_muted: bool,
        on_event: impl Fn(PlayerEvent) + Send + Sync + 'static,
    ) -> Self {
        Self::spawn_with_gain(initial_volume, initial_muted, 1.0, on_event)
    }

    pub(crate) fn spawn_with_gain(
        initial_volume: u8,
        initial_muted: bool,
        initial_gain: f64,
        on_event: impl Fn(PlayerEvent) + Send + Sync + 'static,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let callback: Arc<dyn Fn(PlayerEvent) + Send + Sync> = Arc::new(on_event);
        let worker = thread::Builder::new()
            .name("volna-mpv".into())
            .spawn(move || {
                worker_main(
                    cmd_rx,
                    initial_volume,
                    initial_muted,
                    initial_gain,
                    callback,
                )
            })
            .ok();
        Self {
            cmd_tx: Some(cmd_tx),
            worker,
        }
    }

    fn send(&self, cmd: PlayerCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
    }

    /// Loads a track, replacing whatever is currently playing. `start` is an
    /// optional resume position in seconds.
    pub fn play(&self, media: ResolvedMedia, start: Option<f64>, paused: bool) {
        self.send(PlayerCommand::Play {
            media,
            pause: paused,
            start,
        });
    }

    pub fn set_pause(&self, paused: bool) {
        self.send(PlayerCommand::SetPause(paused));
    }

    pub fn seek_absolute(&self, seconds: f64) {
        self.seek_absolute_tracked(seconds, 0);
    }

    pub(crate) fn seek_absolute_tracked(&self, seconds: f64, id: u64) {
        if seconds.is_finite() && seconds >= 0.0 {
            self.send(PlayerCommand::SeekAbsolute { seconds, id });
        }
    }

    pub fn seek_relative(&self, delta: f64) {
        if delta.is_finite() {
            self.send(PlayerCommand::SeekRelative(delta));
        }
    }

    pub fn set_volume(&self, volume: u8) {
        self.send(PlayerCommand::SetVolume(volume.min(100)));
    }

    pub(crate) fn set_gain(&self, gain: f64) {
        self.send(PlayerCommand::SetGain(gain));
    }

    pub(crate) fn fade(&self, direction: FadeDirection, start: Instant, duration: Duration) {
        self.send(PlayerCommand::Fade(direction, start, duration));
    }

    pub fn set_mute(&self, muted: bool) {
        self.send(PlayerCommand::SetMute(muted));
    }

    pub fn stop(&self) {
        self.send(PlayerCommand::Stop);
    }

    /// Gracefully stops mpv and joins the worker thread.
    pub fn shutdown(&mut self) {
        self.stop_worker();
    }

    pub(crate) fn request_shutdown(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PlayerCommand::Shutdown);
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn stop_worker(&mut self) {
        self.request_shutdown();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// Builds mpv's `loadfile` command. Per-file options (`pause`, `start`,
/// headers) are applied atomically while the file is loaded.
pub fn loadfile_command(media: &ResolvedMedia, pause: bool, start: Option<f64>) -> Value {
    let mut options = vec![format!("pause={}", if pause { "yes" } else { "no" })];
    if let Some(secs) = start.filter(|s| s.is_finite() && *s > 0.0) {
        options.push(format!("start={secs:.3}"));
    }
    if !media.http_headers.is_empty() {
        let headers = media
            .http_headers
            .iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .collect::<Vec<_>>()
            .join(",");
        options.push(format!("http-header-fields={headers}"));
    }
    json!({
        "command": ["loadfile", media.url, "replace", "-1", options.join(",")]
    })
}

/// Parses a single JSON line emitted by mpv. Returns `None` for responses and
/// events the player does not care about.
pub fn parse_mpv_line(line: &str) -> Option<PlayerEvent> {
    parse_mpv_event(&serde_json::from_str(line).ok()?)
}

fn parse_mpv_event(value: &Value) -> Option<PlayerEvent> {
    match value.get("event")?.as_str()? {
        "property-change" => {
            let id = value.get("id")?.as_u64()?;
            let data = value.get("data")?;
            match id {
                1 => data.as_f64().map(PlayerEvent::TimePos),
                2 => data.as_f64().map(PlayerEvent::Duration),
                3 => data.as_bool().map(PlayerEvent::Pause),
                4 => data.as_f64().map(PlayerEvent::Volume),
                5 => data.as_bool().map(PlayerEvent::Mute),
                _ => None,
            }
        }
        "file-loaded" => Some(PlayerEvent::FileLoaded),
        "end-file" => {
            let reason = value
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            Some(PlayerEvent::FileEnded { reason })
        }
        _ => None,
    }
}

/// A command reply acknowledges acceptance, not arrival at the seek point.
/// Wait for the seek and playback-restart from the same IPC stream. The UI
/// submits at most one tracked seek at a time during normal operation.
#[derive(Default)]
struct SeekObserver {
    accepted: Option<(u64, bool, Option<f64>)>,
}

impl SeekObserver {
    fn handle(&mut self, value: &Value, emit: &dyn Fn(PlayerEvent)) {
        if let Some(id) = value.get("request_id").and_then(Value::as_u64)
            && id != 0
        {
            if value.get("error").and_then(Value::as_str) == Some("success") {
                self.accepted = Some((id, false, None));
            } else {
                self.accepted = None;
                emit(PlayerEvent::SeekFinished {
                    id,
                    position: None,
                    success: false,
                });
            }
            return;
        }
        match value.get("event").and_then(Value::as_str) {
            Some("start-file" | "end-file") => self.accepted = None,
            Some("seek") => {
                if let Some((_, started, _)) = self.accepted.as_mut() {
                    *started = true;
                }
            }
            Some("playback-restart") => {
                if let Some((id, true, position)) = self.accepted {
                    self.accepted = None;
                    emit(PlayerEvent::SeekFinished {
                        id,
                        position,
                        success: true,
                    });
                }
            }
            _ => {}
        }
        if let Some(event) = parse_mpv_event(value) {
            if let PlayerEvent::TimePos(position) = event
                && let Some((_, true, reported)) = self.accepted.as_mut()
            {
                *reported = Some(position);
            }
            emit(event);
        }
    }
}

fn socket_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!("volna-{}-{nanos}.sock", std::process::id());
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(runtime).join(&name);
        if candidate.as_os_str().len() < 100 {
            return candidate;
        }
    }
    std::env::temp_dir().join(name)
}

fn unreachable_dir(path: &Path) -> bool {
    // Helper kept tiny: parent must exist for the IPC socket.
    !path.parent().is_some_and(|p| p.is_dir())
}

fn spawn_mpv(socket: &Path, volume: f64, muted: bool) -> std::io::Result<Child> {
    let mut cmd = Command::new("mpv");
    let ipc = format!("--input-ipc-server={}", socket.to_string_lossy());
    let volume_arg = format!("--volume={:.3}", volume.clamp(0.0, 100.0));
    let mute_arg = format!("--mute={}", if muted { "yes" } else { "no" });
    cmd.args([
        "--no-config",
        "--no-video",
        "--no-terminal",
        "--force-window=no",
        "--audio-display=no",
        "--idle=yes",
        "--keep-open=no",
        "--really-quiet",
        "--msg-level=all=no",
        "--load-scripts=no",
        "--osc=no",
        "--input-terminal=no",
        "--input-default-bindings=no",
        "--resume-playback=no",
        "--save-position-on-quit=no",
        "--gapless-audio=no",
        "--audio-client-name=volna",
        &volume_arg,
        &mute_arg,
        &ipc,
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn write_json(writer: &mut UnixStream, value: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

fn mpv_volume(volume: u8, gain: f64) -> f64 {
    // mpv's software knob is cubic in amplitude, so invert it when applying
    // a gain. Otherwise two nominally equal-power ramps dip in the middle.
    f64::from(volume) * gain.clamp(0.0, 1.0).cbrt()
}

fn write_volume(writer: &mut UnixStream, volume: u8, gain: f64) -> std::io::Result<()> {
    write_json(
        writer,
        &json!({"command": ["set_property", "volume", mpv_volume(volume, gain)]}),
    )
}

fn worker_main(
    cmd_rx: Receiver<PlayerCommand>,
    initial_volume: u8,
    initial_muted: bool,
    initial_gain: f64,
    on_event: Arc<dyn Fn(PlayerEvent) + Send + Sync>,
) {
    let socket = socket_path();
    if unreachable_dir(&socket) {
        cleanup_orphans(&socket, None);
        on_event(PlayerEvent::Error(
            "mpv IPC socket directory is not available".into(),
        ));
        drain_until_shutdown(cmd_rx);
        return;
    }
    let mut child = match spawn_mpv(
        &socket,
        mpv_volume(initial_volume, initial_gain),
        initial_muted,
    ) {
        Ok(child) => child,
        Err(err) => {
            on_event(PlayerEvent::Error(
                if err.kind() == std::io::ErrorKind::NotFound {
                    "mpv is not installed. Install mpv to enable playback.".into()
                } else {
                    format!("Could not start mpv: {err}")
                },
            ));
            drain_until_shutdown(cmd_rx);
            return;
        }
    };

    let stream = connect_with_retry(&socket, &mut child);
    let Some(stream) = stream else {
        let message = child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| format!("mpv exited during startup ({status})"))
            .unwrap_or_else(|| "Could not connect to mpv IPC socket".to_string());
        cleanup_orphans(&socket, Some(&mut child));
        on_event(PlayerEvent::Error(message));
        drain_until_shutdown(cmd_rx);
        return;
    };

    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(err) => {
            cleanup_orphans(&socket, Some(&mut child));
            on_event(PlayerEvent::Error(format!("mpv IPC error: {err}")));
            drain_until_shutdown(cmd_rx);
            return;
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let reader_handle = {
        let shutdown = Arc::clone(&shutdown);
        let on_event = Arc::clone(&on_event);
        thread::Builder::new()
            .name("volna-mpv-reader".into())
            .spawn(move || {
                let reader = BufReader::new(stream);
                let mut seek = SeekObserver::default();
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Ok(value) = serde_json::from_str(&line) {
                        seek.handle(&value, &*on_event);
                    }
                }
                if !shutdown.load(Ordering::SeqCst) {
                    on_event(PlayerEvent::Error("mpv connection closed".into()));
                }
            })
            .ok()
    };

    // Observe the properties the interface needs.
    for (id, property) in [
        (1, "time-pos"),
        (2, "duration"),
        (3, "pause"),
        (4, "volume"),
        (5, "mute"),
    ] {
        let cmd = json!({"command": ["observe_property", id, property]});
        if let Err(err) = write_json(&mut writer, &cmd) {
            on_event(PlayerEvent::Error(format!("mpv IPC write failed: {err}")));
            break;
        }
    }

    let mut volume = initial_volume;
    let mut gain = initial_gain;
    let mut fade: Option<GainFade> = None;
    let mut last_update = Instant::now();
    loop {
        // Device gain advances on the player worker, independent of the UI FPS.
        let now = Instant::now();
        if let Some(transition) = fade
            && now.saturating_duration_since(last_update) >= Duration::from_millis(20)
        {
            let (sample, complete) = transition.sample(now);
            gain = sample;
            last_update = now;
            if complete {
                fade = None;
            }
            if let Err(err) = write_volume(&mut writer, volume, gain) {
                on_event(PlayerEvent::Error(format!("mpv is not responding: {err}")));
                break;
            }
        }
        let cmd = if fade.is_some() {
            match cmd_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(cmd) = cmd_rx.recv() else { break };
            cmd
        };
        let result = match cmd {
            PlayerCommand::Shutdown => break,
            PlayerCommand::Play {
                media,
                pause,
                start,
            } => write_json(&mut writer, &loadfile_command(&media, pause, start)),
            PlayerCommand::SetPause(paused) => write_json(
                &mut writer,
                &json!({"command": ["set_property", "pause", paused]}),
            ),
            PlayerCommand::SeekAbsolute { seconds, id } => write_json(
                &mut writer,
                &json!({"command": ["seek", format!("{seconds:.3}"), "absolute+exact"], "request_id": id}),
            ),
            PlayerCommand::SeekRelative(delta) => write_json(
                &mut writer,
                &json!({"command": ["seek", format!("{delta:.3}"), "relative+exact"]}),
            ),
            PlayerCommand::SetVolume(next) => {
                volume = next;
                write_volume(&mut writer, volume, gain)
            }
            PlayerCommand::SetGain(next) => {
                fade = None;
                gain = next;
                write_volume(&mut writer, volume, gain)
            }
            PlayerCommand::Fade(direction, start, duration) => {
                fade = Some(GainFade {
                    direction,
                    start,
                    duration,
                });
                Ok(())
            }
            PlayerCommand::SetMute(muted) => write_json(
                &mut writer,
                &json!({"command": ["set_property", "mute", muted]}),
            ),
            PlayerCommand::Stop => write_json(&mut writer, &json!({"command": ["stop"]})),
        };
        if let Err(err) = result {
            on_event(PlayerEvent::Error(format!("mpv is not responding: {err}")));
            break;
        }
    }

    shutdown.store(true, Ordering::SeqCst);
    let _ = write_json(&mut writer, &json!({"command": ["quit"]}));
    drop(writer);
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&socket);
    if let Some(handle) = reader_handle {
        let _ = handle.join();
    }
}

fn connect_with_retry(socket: &PathBuf, child: &mut Child) -> Option<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Some(stream),
            Err(err) => {
                let exited = matches!(child.try_wait(), Ok(Some(_)));
                if exited || Instant::now() >= deadline {
                    let _ = err;
                    return None;
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

fn cleanup_orphans(socket: &PathBuf, child: Option<&mut Child>) {
    if let Some(child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = std::fs::remove_file(socket);
}

fn drain_until_shutdown(cmd_rx: Receiver<PlayerCommand>) {
    while let Ok(cmd) = cmd_rx.recv() {
        if matches!(cmd, PlayerCommand::Shutdown) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossfade_gain_is_equal_power_and_clamps_to_exact_endpoints() {
        let start = Instant::now();
        let duration = Duration::from_secs(3);
        let out = GainFade {
            direction: FadeDirection::Out,
            start,
            duration,
        };
        let incoming = GainFade {
            direction: FadeDirection::In,
            start,
            duration,
        };
        assert_eq!(out.sample(start), (1.0, false));
        assert_eq!(incoming.sample(start), (0.0, false));
        let middle = start + Duration::from_millis(1500);
        let sum = out.sample(middle).0.powi(2) + incoming.sample(middle).0.powi(2);
        assert!((sum - 1.0).abs() < 1e-12);
        let at_master = |fade: GainFade| (mpv_volume(70, fade.sample(middle).0) / 70.0).powi(3);
        assert!((at_master(out).powi(2) + at_master(incoming).powi(2) - 1.0).abs() < 1e-12);
        assert_eq!(mpv_volume(70, 0.0), 0.0);
        assert_eq!(mpv_volume(70, 1.0), 70.0);
        assert_eq!(out.sample(start + duration), (0.0, true));
        assert_eq!(incoming.sample(start + duration), (1.0, true));
    }

    #[test]
    fn parses_property_events() {
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":1,"data":12.5}"#),
            Some(PlayerEvent::TimePos(12.5))
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":2,"data":180}"#),
            Some(PlayerEvent::Duration(180.0))
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":3,"data":true}"#),
            Some(PlayerEvent::Pause(true))
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":4,"data":70.0}"#),
            Some(PlayerEvent::Volume(70.0))
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":5,"data":false}"#),
            Some(PlayerEvent::Mute(false))
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"property-change","id":1,"data":null}"#),
            None
        );
    }

    #[test]
    fn parses_lifecycle_events() {
        assert_eq!(
            parse_mpv_line(r#"{"event":"file-loaded"}"#),
            Some(PlayerEvent::FileLoaded)
        );
        assert_eq!(
            parse_mpv_line(r#"{"event":"end-file","reason":"eof"}"#),
            Some(PlayerEvent::FileEnded {
                reason: "eof".into()
            })
        );
        assert_eq!(parse_mpv_line(r#"{"error":"success","event":"x"}"#), None);
        assert_eq!(parse_mpv_line("not json"), None);
    }

    #[test]
    fn seek_ipc_waits_for_restart_after_matching_seek_and_preserves_engine_sample() {
        use std::cell::RefCell;
        let mut seek = SeekObserver::default();
        let events = RefCell::new(Vec::new());
        let cb = |event| events.borrow_mut().push(event);
        for line in [
            json!({"request_id": 9, "error": "success"}),
            json!({"event": "property-change", "id": 1, "data": 2.1}),
            json!({"event": "playback-restart"}),
        ] {
            seek.handle(&line, &cb);
        }
        assert_eq!(*events.borrow(), vec![PlayerEvent::TimePos(2.1)]);
        for line in [
            json!({"event": "seek"}),
            json!({"event": "property-change", "id": 1, "data": 49.86}),
            json!({"event": "playback-restart"}),
            json!({"request_id": 10, "error": "error running command"}),
        ] {
            seek.handle(&line, &cb);
        }
        assert_eq!(
            events.into_inner(),
            [
                PlayerEvent::TimePos(2.1),
                PlayerEvent::TimePos(49.86),
                PlayerEvent::SeekFinished {
                    id: 9,
                    position: Some(49.86),
                    success: true
                },
                PlayerEvent::SeekFinished {
                    id: 10,
                    position: None,
                    success: false
                },
            ]
        );
    }

    #[test]
    fn builds_loadfile_command() {
        let media = ResolvedMedia {
            url: "/music/a b.flac".into(),
            http_headers: vec![],
        };
        let cmd = loadfile_command(&media, true, Some(12.3456));
        assert_eq!(
            cmd,
            json!({"command": ["loadfile", "/music/a b.flac", "replace", "-1", "pause=yes,start=12.346"]})
        );
        let cmd = loadfile_command(&media, false, None);
        assert_eq!(
            cmd,
            json!({"command": ["loadfile", "/music/a b.flac", "replace", "-1", "pause=no"]})
        );
    }

    #[test]
    fn default_resolver_checks_files() {
        let resolver = DefaultResolver;
        let local = TrackSource::Local {
            path: PathBuf::from("/definitely/not/here.flac"),
        };
        assert!(resolver.resolve(&local).is_err());
        let remote = TrackSource::Remote {
            service: "yandex".into(),
            id: "123".into(),
            url: None,
        };
        assert!(resolver.resolve(&remote).is_err());
        let remote_with_url = TrackSource::Remote {
            service: "yandex".into(),
            id: "123".into(),
            url: Some("https://example.test/stream".into()),
        };
        assert_eq!(
            resolver.resolve(&remote_with_url).unwrap().url,
            "https://example.test/stream"
        );
    }
}
