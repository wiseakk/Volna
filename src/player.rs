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
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Windows IPC transport. mpv serves `--input-ipc-server` as a named pipe
/// there (duplex, byte read mode, one thread per client, access restricted to
/// the current user). Overlapped I/O permits reading events while the worker
/// sends commands on the same connection; duplicate handles alone do not.
#[cfg(windows)]
mod windows_pipe {
    use std::io;

    // The module deliberately mirrors the Win32 C names; HANDLE stays as-is.
    #[allow(clippy::upper_case_acronyms)]
    type HANDLE = *mut std::ffi::c_void;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_TIMEOUT: u32 = 258;
    const WAIT_OBJECT_0: u32 = 0;
    const WRITE_TIMEOUT_MS: u32 = 2000;

    // OVERLAPPED's offset/pointer union occupies eight bytes on both Win32
    // and Win64; pointer-sized Internal fields precede it. Pipe offsets are zero.
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offsets: [u32; 2],
        event: HANDLE,
    }

    struct PendingIo(Overlapped);

    impl PendingIo {
        fn new() -> io::Result<Self> {
            let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(Overlapped {
                internal: 0,
                internal_high: 0,
                offsets: [0; 2],
                event,
            }))
        }

        // Win32's last-error value is thread-local and can be overwritten
        // by any intervening API call. Snapshot it immediately after initiation.
        // Ok(true) means pending; Ok(false) means completed synchronously.
        fn started(ok: i32) -> io::Result<bool> {
            if ok != 0 {
                return Ok(false);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING) {
                Ok(true)
            } else {
                Err(err)
            }
        }

        // Even when a write times out, the OS must finish (or acknowledge
        // cancellation) before the operation/borrowed buffer can be dropped.
        fn complete(
            &mut self,
            handle: HANDLE,
            started: io::Result<bool>,
            timeout: Option<u32>,
        ) -> io::Result<usize> {
            if started? {
                if let Some(timeout) = timeout {
                    let wait = unsafe { WaitForSingleObject(self.0.event, timeout) };
                    if wait != WAIT_OBJECT_0 {
                        let error = if wait == WAIT_TIMEOUT {
                            io::Error::new(io::ErrorKind::TimedOut, "mpv pipe write timed out")
                        } else {
                            io::Error::last_os_error()
                        };
                        unsafe {
                            // Cancel only this operation, never the reader.
                            CancelIoEx(handle, &self.0);
                            let mut discarded = 0;
                            GetOverlappedResult(handle, &mut self.0, &mut discarded, 1);
                        }
                        return Err(error);
                    }
                }
            }
            let mut transferred = 0;
            let ok = unsafe { GetOverlappedResult(handle, &mut self.0, &mut transferred, 1) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(transferred as usize)
            }
        }
    }

    impl Drop for PendingIo {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0.event) };
        }
    }
    const DUPLICATE_SAME_ACCESS: u32 = 2;
    const INVALID_HANDLE: isize = -1;

    // Peer-gone states: mpv treats them as normal disconnects, so report EOF.
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    const ERROR_NO_DATA: i32 = 232;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: HANDLE,
        ) -> HANDLE;
        fn ReadFile(
            h_file: HANDLE,
            lp_buffer: *mut std::ffi::c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: HANDLE,
            lp_buffer: *const std::ffi::c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn CloseHandle(h_object: HANDLE) -> i32;
        fn CreateEventW(
            attributes: *const std::ffi::c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> HANDLE;
        fn GetOverlappedResult(
            handle: HANDLE,
            overlapped: *mut Overlapped,
            transferred: *mut u32,
            wait: i32,
        ) -> i32;
        fn CancelIoEx(handle: HANDLE, overlapped: *const Overlapped) -> i32;
        fn WaitForSingleObject(handle: HANDLE, timeout: u32) -> u32;
        fn GetCurrentProcess() -> HANDLE;
        fn DuplicateHandle(
            h_source_process_handle: HANDLE,
            h_source_handle: HANDLE,
            h_target_process_handle: HANDLE,
            lp_target_handle: *mut HANDLE,
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_options: u32,
        ) -> i32;
    }

    /// One overlapped duplex pipe handle. Ownership moves with the value and
    /// exactly one thread uses a handle at a time, so the Drop-close below
    /// never races another user of the same handle.
    pub struct PipeHandle {
        handle: HANDLE,
    }

    // SAFETY: the handle is never aliased or touched by two threads at once;
    // it is moved into the reader thread (or duplicated for the writer) and
    // closed by whichever thread owns it last.
    unsafe impl Send for PipeHandle {}

    impl PipeHandle {
        pub fn connect(name: &str) -> io::Result<Self> {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if handle.is_null() || handle as isize == INVALID_HANDLE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            let mut duplicate: HANDLE = std::ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    self.handle,
                    GetCurrentProcess(),
                    &mut duplicate,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle: duplicate })
        }
    }

    impl Drop for PipeHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }

    impl io::Read for PipeHandle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let mut pending = PendingIo::new()?;
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr().cast(),
                    buf.len().min(u32::MAX as usize) as u32,
                    std::ptr::null_mut(),
                    &mut pending.0,
                )
            };
            match pending.complete(self.handle, PendingIo::started(ok), None) {
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
                    ) =>
                {
                    Ok(0)
                }
                result => result,
            }
        }
    }

    impl io::Write for PipeHandle {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let mut pending = PendingIo::new()?;
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    buf.as_ptr().cast(),
                    buf.len().min(u32::MAX as usize) as u32,
                    std::ptr::null_mut(),
                    &mut pending.0,
                )
            };
            pending.complete(self.handle, PendingIo::started(ok), Some(WRITE_TIMEOUT_MS))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;
        use std::time::{SystemTime, UNIX_EPOCH};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                open_mode: u32,
                pipe_mode: u32,
                instances: u32,
                out_buffer: u32,
                in_buffer: u32,
                timeout: u32,
                attributes: *const std::ffi::c_void,
            ) -> HANDLE;
            fn ConnectNamedPipe(handle: HANDLE, overlapped: *mut Overlapped) -> i32;
        }

        #[test]
        fn pending_read_does_not_block_command_write() {
            let name = format!(
                r"\\.\pipe\volna-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    FILE_FLAG_OVERLAPPED | 3,
                    0,
                    1,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            assert!(!handle.is_null() && handle as isize != INVALID_HANDLE);
            let mut server = PipeHandle { handle };
            let mut connect = PendingIo::new().unwrap();
            let ok = unsafe { ConnectNamedPipe(server.handle, &mut connect.0) };
            let connecting = PendingIo::started(ok);
            assert!(matches!(connecting, Ok(true)));
            let client = PipeHandle::connect(&name).unwrap();
            connect
                .complete(server.handle, connecting, Some(WRITE_TIMEOUT_MS))
                .unwrap();
            let mut writer = client.try_clone().unwrap();

            let mut reply = [0; 1];
            let mut read = PendingIo::new().unwrap();
            let read_ok = unsafe {
                ReadFile(
                    client.handle,
                    reply.as_mut_ptr().cast(),
                    1,
                    std::ptr::null_mut(),
                    &mut read.0,
                )
            };
            let reading = PendingIo::started(read_ok);
            let was_pending = matches!(reading, Ok(true));

            let peer = std::thread::spawn(move || {
                let mut cmd = [0; 1];
                let mut request = PendingIo::new()?;
                let ok = unsafe {
                    ReadFile(
                        server.handle,
                        cmd.as_mut_ptr().cast(),
                        1,
                        std::ptr::null_mut(),
                        &mut request.0,
                    )
                };
                let received = request.complete(
                    server.handle,
                    PendingIo::started(ok),
                    Some(WRITE_TIMEOUT_MS),
                )?;
                if received != 1 || cmd != *b"Q" {
                    return Err(io::Error::other("unexpected request"));
                }
                server.write_all(b"A")
            });

            // Do not panic while a request still owns the stack buffer:
            // always complete or cancel the pending read first.
            let wrote = writer.write_all(b"Q");
            let received = read.complete(client.handle, reading, Some(WRITE_TIMEOUT_MS));
            let peer_result = peer.join().unwrap();
            assert!(was_pending, "read must precede the command");
            wrote.unwrap();
            assert_eq!(received.unwrap(), 1);
            peer_result.unwrap();
            assert_eq!(reply, *b"A");
        }
    }
}

/// One mpv IPC connection: a Unix socket on Unix systems, a named-pipe
/// handle on Windows. Both carry newline-delimited JSON in both directions.
enum IpcStream {
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    Pipe(windows_pipe::PipeHandle),
}

impl IpcStream {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.try_clone().map(Self::Unix),
            #[cfg(windows)]
            Self::Pipe(pipe) => pipe.try_clone().map(Self::Pipe),
        }
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buf),
            #[cfg(windows)]
            Self::Pipe(pipe) => pipe.read(buf),
        }
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buf),
            #[cfg(windows)]
            Self::Pipe(pipe) => pipe.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
            #[cfg(windows)]
            Self::Pipe(pipe) => pipe.flush(),
        }
    }
}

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
    ForLoad(u64, Box<PlayerEvent>),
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
        /// mpv's `file_error` detail for `reason: "error"` events, when present.
        detail: Option<String>,
    },
    Error(String),
}

/// Request IDs at or above this base belong to `loadfile` commands; IDs below
/// it are the App's seek tracker. mpv replies with `request_id: 0` for
/// untracked commands, so the two ranges never collide in practice.
pub const LOAD_ID_BASE: u64 = 2_000_000_000;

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
        id: u64,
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

/// Published only while the matching mpv child owns this playback endpoint.
struct CaptureTarget {
    name: String,
    pid: Arc<AtomicU32>,
}
impl Drop for CaptureTarget {
    fn drop(&mut self) {
        self.pid.store(0, Ordering::Release);
    }
}

/// Handle to the mpv background worker.
pub struct Player {
    audio_client: String,
    child_pid: Arc<AtomicU32>,
    load_id: Cell<u64>,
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
        static CLIENT_SEQ: AtomicU32 = AtomicU32::new(0);
        let audio_client = format!(
            "volna-{}-{}",
            std::process::id(),
            CLIENT_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let child_pid = Arc::new(AtomicU32::new(0));
        let target = CaptureTarget {
            name: audio_client.clone(),
            pid: child_pid.clone(),
        };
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
                    target,
                )
            })
            .ok();
        Self {
            audio_client,
            child_pid,
            load_id: Cell::new(LOAD_ID_BASE - 1),
            cmd_tx: Some(cmd_tx),
            worker,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_stop_probe() -> (Self, Receiver<()>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (sent, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    PlayerCommand::Stop => {
                        let _ = sent.send(());
                    }
                    PlayerCommand::Shutdown => break,
                    _ => {}
                }
            }
        });
        (
            Self {
                audio_client: "test".into(),
                child_pid: Arc::new(AtomicU32::new(0)),
                load_id: Cell::new(LOAD_ID_BASE - 1),
                cmd_tx: Some(cmd_tx),
                worker: Some(worker),
            },
            received,
        )
    }

    pub(crate) fn audio_client(&self) -> &str {
        &self.audio_client
    }
    pub(crate) fn child_pid(&self) -> u32 {
        self.child_pid.load(Ordering::Acquire)
    }
    pub(crate) fn is_current_load(&self, id: u64) -> bool {
        self.load_id.get() == id
    }

    fn send(&self, cmd: PlayerCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
    }

    /// Loads a track, replacing whatever is currently playing. `start` is an
    /// optional resume position in seconds.
    pub fn play(&self, media: ResolvedMedia, start: Option<f64>, paused: bool) {
        let id = self.load_id.get().wrapping_add(1).max(LOAD_ID_BASE);
        self.load_id.set(id);
        self.send(PlayerCommand::Play {
            id,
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
/// headers) are applied atomically while the file is loaded. A `request_id`
/// lets the IPC tracker match mpv's reply to this exact command.
pub fn loadfile_command(
    media: &ResolvedMedia,
    pause: bool,
    start: Option<f64>,
    request_id: Option<u64>,
) -> Value {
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
    let mut command = json!({
        "command": ["loadfile", media.url, "replace", "-1", options.join(",")]
    });
    if let Some(id) = request_id {
        command["request_id"] = json!(id);
    }
    command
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
            let detail = value
                .get("file_error")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(PlayerEvent::FileEnded { reason, detail })
        }
        _ => None,
    }
}

/// Tracks the two kinds of tracked IPC replies: seek commands (App IDs below
/// `LOAD_ID_BASE`) and `loadfile` commands (IDs at or above `LOAD_ID_BASE`).
/// A command reply acknowledges acceptance, not arrival at the seek point.
/// Wait for the seek and playback-restart from the same IPC stream. A load
/// reply only proves mpv accepted the command; `file-loaded` confirms it. The
/// UI submits at most one tracked seek at a time during normal operation.
#[derive(Default)]
struct IpcObserver {
    entry: Option<i64>,
    entries: VecDeque<(i64, u64)>,
    pending: VecDeque<(i64, PlayerEvent)>,
    legacy: bool,
    accepted: Option<(u64, bool, Option<f64>)>,
}

impl IpcObserver {
    fn handle(&mut self, value: &Value, emit: &dyn Fn(PlayerEvent)) {
        if let Some(id) = value.get("request_id").and_then(Value::as_u64)
            && id != 0
        {
            if id >= LOAD_ID_BASE {
                // Loadfile reply: success is still pending `file-loaded`;
                // anything else means mpv rejected the command outright.
                match value.get("error").and_then(Value::as_str) {
                    Some("success") | None => {
                        if let Some(entry) = value
                            .pointer("/data/playlist_entry_id")
                            .and_then(Value::as_i64)
                        {
                            self.entries.push_back((entry, id));
                            if self.entries.len() > 32 {
                                self.entries.pop_front();
                            }
                            self.pending.retain(|(e, event)| {
                                if *e == entry {
                                    emit(PlayerEvent::ForLoad(id, Box::new(event.clone())));
                                    false
                                } else {
                                    true
                                }
                            });
                        } else {
                            self.legacy = true;
                            for (_, e) in self.pending.drain(..) {
                                emit(e);
                            }
                        }
                    }
                    Some(err) => emit(PlayerEvent::ForLoad(
                        id,
                        Box::new(PlayerEvent::Error(format!(
                            "mpv refused the load request: {err}"
                        ))),
                    )),
                }
                return;
            }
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
        if value["event"] == "start-file" {
            self.entry = value["playlist_entry_id"].as_i64();
        }
        if let Some(event) = parse_mpv_event(value) {
            if !self.legacy
                && matches!(
                    event,
                    PlayerEvent::FileLoaded | PlayerEvent::FileEnded { .. }
                )
                && let Some(entry) = (if matches!(event, PlayerEvent::FileLoaded) {
                    self.entry
                } else {
                    value["playlist_entry_id"].as_i64()
                })
            {
                if let Some((_, id)) = self.entries.iter().find(|(e, _)| *e == entry) {
                    emit(PlayerEvent::ForLoad(*id, Box::new(event)));
                } else {
                    if self.pending.len() >= 32 {
                        self.pending.pop_front();
                    }
                    self.pending.push_back((entry, event));
                }
                return;
            }
            if let PlayerEvent::TimePos(position) = event
                && let Some((_, true, reported)) = self.accepted.as_mut()
            {
                *reported = Some(position);
            }
            emit(event);
        }
    }
}

/// Platform IPC endpoint for `--input-ipc-server`: a Unix socket path, or a
/// Windows named pipe (mpv accepts both spellings).
#[cfg(unix)]
fn ipc_endpoint() -> PathBuf {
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

#[cfg(windows)]
fn ipc_endpoint() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(r"\\.\pipe\volna-{}-{nanos}", std::process::id())
}

#[cfg(unix)]
fn unreachable_dir(path: &Path) -> bool {
    // Helper kept tiny: parent must exist for the IPC socket.
    !path.parent().is_some_and(|p| p.is_dir())
}

/// Release archives ship an mpv binary next to the Volna executable
/// (Windows: `mpv/mpv.exe`, Unix: `mpv`). Prefer it over whatever happens
/// to sit on PATH so a double-clicked launcher works without any
/// environment setup; fall back to PATH for source builds and for the
/// Linux archive, which relies on a system mpv.
fn bundled_mpv() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    #[cfg(windows)]
    let path = dir.join("mpv").join("mpv.exe");
    #[cfg(not(windows))]
    let path = dir.join("mpv");
    path.is_file().then_some(path)
}

fn mpv_program() -> PathBuf {
    bundled_mpv().unwrap_or_else(|| PathBuf::from("mpv"))
}

/// Human-readable exit status. Windows loader-level failures (a missing or
/// mismatched DLL, for example) surface as NTSTATUS codes, so the raw value
/// is also shown in hex — the spelling Event Viewer and debuggers use.
#[cfg(windows)]
fn describe_exit(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("{status} (0x{:X})", code as u32),
        None => status.to_string(),
    }
}

#[cfg(not(windows))]
fn describe_exit(status: &std::process::ExitStatus) -> String {
    status.to_string()
}

#[cfg(unix)]
fn spawn_mpv(
    program: &Path,
    socket: &Path,
    volume: f64,
    muted: bool,
    client: &str,
) -> std::io::Result<Child> {
    let cmd = Command::new(program);
    let ipc = format!("--input-ipc-server={}", socket.to_string_lossy());
    spawn_mpv_inner(cmd, ipc, volume, muted, client)
}

#[cfg(windows)]
fn spawn_mpv(
    program: &Path,
    pipe: &str,
    volume: f64,
    muted: bool,
    client: &str,
) -> std::io::Result<Child> {
    let cmd = Command::new(program);
    let ipc = format!("--input-ipc-server={pipe}");
    spawn_mpv_inner(cmd, ipc, volume, muted, client)
}

fn spawn_mpv_inner(
    mut cmd: Command,
    ipc: String,
    volume: f64,
    muted: bool,
    client: &str,
) -> std::io::Result<Child> {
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
        // No video window; Lua-free mpv does not recognize --osc.
        "--input-terminal=no",
        "--input-default-bindings=no",
        "--resume-playback=no",
        "--save-position-on-quit=no",
        "--gapless-audio=no",
        &format!("--audio-client-name={client}"),
        &volume_arg,
        &mute_arg,
        &ipc,
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn write_json(writer: &mut IpcStream, value: &Value) -> std::io::Result<()> {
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

fn write_volume(writer: &mut IpcStream, volume: u8, gain: f64) -> std::io::Result<()> {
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
    target: CaptureTarget,
) {
    let endpoint = ipc_endpoint();
    #[cfg(unix)]
    if unreachable_dir(&endpoint) {
        cleanup_orphans(&endpoint, None);
        on_event(PlayerEvent::Error(
            "mpv IPC socket directory is not available".into(),
        ));
        drain_until_shutdown(cmd_rx);
        return;
    }
    let program = mpv_program();
    let mut child = match spawn_mpv(
        &program,
        &endpoint,
        mpv_volume(initial_volume, initial_gain),
        initial_muted,
        &target.name,
    ) {
        Ok(child) => child,
        Err(err) => {
            // Name the binary that was tried: the archive ships one next to
            // the player, source builds fall back to PATH, and the two
            // failures look identical without the path.
            on_event(PlayerEvent::Error(
                if err.kind() == std::io::ErrorKind::NotFound {
                    format!(
                        "mpv was not found at {}. The full Volna archive ships \
                         mpv next to the player; otherwise install mpv and \
                         try again.",
                        program.display()
                    )
                } else {
                    format!("Could not start mpv at {}: {err}", program.display())
                },
            ));
            drain_until_shutdown(cmd_rx);
            return;
        }
    };

    target.pid.store(child.id(), Ordering::Release);
    let stream = connect_with_retry(&endpoint, &mut child);
    let Some(stream) = stream else {
        let message = child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| {
                format!(
                    "mpv exited during startup ({}); binary: {}",
                    describe_exit(&status),
                    program.display()
                )
            })
            .unwrap_or_else(|| "Could not connect to mpv IPC".to_string());
        cleanup_orphans(&endpoint, Some(&mut child));
        target.pid.store(0, Ordering::Release);
        on_event(PlayerEvent::Error(message));
        drain_until_shutdown(cmd_rx);
        return;
    };

    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(err) => {
            cleanup_orphans(&endpoint, Some(&mut child));
            target.pid.store(0, Ordering::Release);
            on_event(PlayerEvent::Error(format!("mpv IPC error: {err}")));
            drain_until_shutdown(cmd_rx);
            return;
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let reader_handle = {
        let live_pid = target.pid.clone();
        let shutdown = Arc::clone(&shutdown);
        let on_event = Arc::clone(&on_event);
        thread::Builder::new()
            .name("volna-mpv-reader".into())
            .spawn(move || {
                let reader = BufReader::new(stream);
                let mut observer = IpcObserver::default();
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Ok(value) = serde_json::from_str(&line) {
                        observer.handle(&value, &*on_event);
                    }
                }
                live_pid.store(0, Ordering::Release);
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
                id,
                media,
                pause,
                start,
            } => {
                // Track the load so mpv's reply (or rejection) is attributable
                // to this exact command instead of a generic request_id 0.

                write_json(
                    &mut writer,
                    &loadfile_command(&media, pause, start, Some(id)),
                )
            }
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
    #[cfg(unix)]
    let _ = std::fs::remove_file(&endpoint);
    if let Some(handle) = reader_handle {
        let _ = handle.join();
    }
}

#[cfg(unix)]
fn connect_with_retry(socket: &Path, child: &mut Child) -> Option<IpcStream> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Some(IpcStream::Unix(stream)),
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

#[cfg(windows)]
fn connect_with_retry(pipe: &str, child: &mut Child) -> Option<IpcStream> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        match windows_pipe::PipeHandle::connect(pipe) {
            Ok(handle) => return Some(IpcStream::Pipe(handle)),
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

#[cfg(unix)]
fn cleanup_orphans(socket: &Path, child: Option<&mut Child>) {
    if let Some(child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = std::fs::remove_file(socket);
}

#[cfg(windows)]
fn cleanup_orphans(pipe: &str, child: Option<&mut Child>) {
    // Named pipes leave no filesystem residue once mpv exits.
    let _ = pipe;
    if let Some(child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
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
    // PathBuf is only imported at module level under cfg(unix) above, but
    // the resolver tests below are platform-independent.
    use std::path::PathBuf;

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires VOLNA_TEST_MPV set to the packaged macOS binary"]
    fn packaged_mpv_accepts_startup_arguments() {
        let path = std::env::temp_dir().join(format!("volna-test-{}.sock", std::process::id()));
        let mut child = spawn_mpv_inner(
            Command::new(std::env::var_os("VOLNA_TEST_MPV").unwrap()),
            format!("--input-ipc-server={}", path.display()),
            0.0,
            true,
            "volna-test",
        )
        .unwrap();
        let start = Instant::now();
        let ok = loop {
            if child.try_wait().unwrap().is_some() || start.elapsed().as_secs() >= 5 {
                break false;
            }
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                break true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(path);
        assert!(ok, "bundled mpv did not open its IPC socket");
    }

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
                reason: "eof".into(),
                detail: None,
            })
        );
        // Real mpv failure events carry a `file_error` detail.
        assert_eq!(
            parse_mpv_line(
                r#"{"event":"end-file","reason":"error","file_error":"loading failed"}"#
            ),
            Some(PlayerEvent::FileEnded {
                reason: "error".into(),
                detail: Some("loading failed".into()),
            })
        );
        assert_eq!(parse_mpv_line(r#"{"error":"success","event":"x"}"#), None);
        assert_eq!(parse_mpv_line("not json"), None);
    }

    #[test]
    fn lifecycle_correlates_entry_even_when_reply_arrives_last() {
        let mut obs = IpcObserver::default();
        let mut events = Vec::new();
        for v in [
            json!({"event":"start-file","playlist_entry_id":3}),
            json!({"event":"file-loaded"}),
            json!({"request_id":LOAD_ID_BASE,"error":"success","data":{"playlist_entry_id":3}}),
            json!({"request_id":LOAD_ID_BASE+1,"error":"success","data":{"playlist_entry_id":4}}),
            json!({"event":"start-file","playlist_entry_id":4}),
            json!({"event":"end-file","reason":"eof","playlist_entry_id":3}),
            json!({"event":"file-loaded"}),
        ] {
            let out = std::cell::RefCell::new(Vec::new());
            obs.handle(&v, &|e| out.borrow_mut().push(e));
            events.extend(out.into_inner());
        }
        let ids: Vec<_> = events
            .into_iter()
            .map(|ev| match ev {
                PlayerEvent::ForLoad(id, _) => id,
                _ => 0,
            })
            .collect();
        assert_eq!(ids, [LOAD_ID_BASE, LOAD_ID_BASE, LOAD_ID_BASE + 1]);
    }

    #[test]
    fn ipc_observer_tracks_load_replies_separately_from_seeks() {
        use std::cell::RefCell;
        let mut observer = IpcObserver::default();
        let events = RefCell::new(Vec::new());
        let cb = |event| events.borrow_mut().push(event);
        // A successful load reply is silent; file-loaded confirms the load.
        observer.handle(
            &json!({"request_id": LOAD_ID_BASE, "error": "success",
                    "data": {"playlist_entry_id": 3}}),
            &cb,
        );
        assert!(events.borrow().is_empty());
        // A rejected load surfaces immediately as an error.
        observer.handle(
            &json!({"request_id": LOAD_ID_BASE + 1, "error": "invalid argument"}),
            &cb,
        );
        // Seek replies keep their own tracking below the load range. A seek
        // only completes once mpv emits its `seek` event and then restarts.
        observer.handle(&json!({"request_id": 9, "error": "success"}), &cb);
        observer.handle(&json!({"event": "seek"}), &cb);
        observer.handle(&json!({"event": "playback-restart"}), &cb);
        assert_eq!(
            *events.borrow(),
            [
                PlayerEvent::ForLoad(
                    LOAD_ID_BASE + 1,
                    Box::new(PlayerEvent::Error(
                        "mpv refused the load request: invalid argument".into()
                    ))
                ),
                PlayerEvent::SeekFinished {
                    id: 9,
                    position: None,
                    success: true,
                },
            ]
        );
    }

    #[test]
    fn seek_ipc_waits_for_restart_after_matching_seek_and_preserves_engine_sample() {
        use std::cell::RefCell;
        let mut seek = IpcObserver::default();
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
        let cmd = loadfile_command(&media, true, Some(12.3456), None);
        assert_eq!(
            cmd,
            json!({"command": ["loadfile", "/music/a b.flac", "replace", "-1", "pause=yes,start=12.346"]})
        );
        let cmd = loadfile_command(&media, false, None, None);
        assert_eq!(
            cmd,
            json!({"command": ["loadfile", "/music/a b.flac", "replace", "-1", "pause=no"]})
        );
        let cmd = loadfile_command(&media, false, None, Some(LOAD_ID_BASE));
        assert_eq!(
            cmd,
            json!({
                "command": ["loadfile", "/music/a b.flac", "replace", "-1", "pause=no"],
                "request_id": LOAD_ID_BASE,
            })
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
