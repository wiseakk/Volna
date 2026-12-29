//! Real audio visualiser: capture the local playback monitor, mix to mono,
//! run an in-process FFT and emit smoothed logarithmic spectrum bands.
//! Playback itself stays untouched in mpv.
//!
//! The capture front-end is platform specific (PipeWire-Pulse `parec` on
//! Linux, WASAPI loopback on Windows, CoreAudio process taps on macOS) but
//! every front-end decodes into the same mono f32 pipeline and writes the
//! same `vis worker ...` timing lines, so the analysis and the app-side
//! behaviour are identical everywhere.

use crate::config::VisualizerMode;
use std::f32::consts::PI;
#[cfg(target_os = "linux")]
use std::io::Read;
use std::io::Write;
use std::process::Child;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::thread;
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime};

pub const SAMPLE_RATE: u32 = 44_100;
pub const FFT_SIZE: usize = 1024;
pub const BAND_COUNT: usize = 24;

/// Smoothing coefficients applied once per processed window, at most one
/// per hop of accumulated audio (512 samples, ~11.6 ms). The attack is
/// deliberately fast so beats register within two hops (~23 ms); the decay
/// half-life is ~46 ms, giving a smooth fall-off without smearing
/// consecutive beats together.
const ATTACK: f32 = 0.65;
const DECAY: f32 = 0.84;

/// Sliding-window FFT + smoothing state for the capture pipeline. The worker
/// feeds raw PCM bytes in; each feed processes the newest complete window
/// once and emits one smoothed band vector. Extracted from the capture
/// thread so the latency tests can drive it with synthetic audio.
///
/// The sample rate is part of the state because non-Linux front-ends capture
/// at the device mix rate (48 kHz on most Windows/macOS setups) instead of
/// the fixed 44.1 kHz the Linux `parec` worker requests.
pub(crate) struct SpectrumPipeline {
    pending: Vec<f32>,
    smoothed: Vec<f32>,
    /// Mono samples fed since creation; the stream position of `pending`'s
    /// last element is `fed - 1`.
    fed: usize,
    sample_rate: u32,
}

impl SpectrumPipeline {
    /// Linux `parec` front-end entry point: fixed 44.1 kHz s16le stereo.
    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn new() -> Self {
        Self::with_sample_rate(SAMPLE_RATE)
    }

    pub(crate) fn with_sample_rate(sample_rate: u32) -> Self {
        Self {
            pending: Vec::with_capacity(FFT_SIZE * 2),
            smoothed: vec![0.0; BAND_COUNT],
            fed: 0,
            sample_rate,
        }
    }

    /// Feeds interleaved s16le stereo PCM. When the newest complete window
    /// is available it is processed exactly once and `on_bands` is called
    /// with the smoothed bands and the stream position of the analysed
    /// window's oldest sample. Short reads accumulate until a full window
    /// exists; an accumulated backlog is never replayed hop by hop.
    #[cfg(any(test, target_os = "linux"))]
    fn feed(&mut self, bytes: &[u8], on_bands: impl FnMut(Vec<f32>, usize)) {
        let mixed = mix_stereo_pcm(bytes);
        self.feed_mono(&mixed, on_bands);
    }

    /// Mono f32 sibling of the Linux s16le `feed` path for the WASAPI/
    /// CoreAudio front-ends, which decode their device format before
    /// reaching this point. Same windowing and smoothing rules, byte-for-byte
    /// identical output for the equivalent s16le stereo stream.
    pub(crate) fn feed_mono(&mut self, mono: &[f32], mut on_bands: impl FnMut(Vec<f32>, usize)) {
        self.fed += mono.len();
        self.pending.extend(mono);
        if self.pending.len() >= FFT_SIZE {
            // Analyse the most recent window: bands always describe the
            // newest audio. Taking the oldest backlog instead would let the
            // displayed spectrum lag the capture frontier by up to a whole
            // read chunk (measured: ~35 ms with 8192-byte reads). One feed
            // processes it exactly once — a hop loop would re-take the same
            // trailing window and re-apply smoothing to it.
            let start = self.pending.len() - FFT_SIZE;
            let window_start = self.fed - self.pending.len() + start;
            let raw = spectrum_bands(&self.pending[start..], self.sample_rate, BAND_COUNT);
            for (s, r) in self.smoothed.iter_mut().zip(raw) {
                *s = if r > *s {
                    *s + (r - *s) * ATTACK
                } else {
                    *s * DECAY + r * (1.0 - DECAY)
                };
            }
            on_bands(self.smoothed.clone(), window_start);
            // Drop the stale backlog, keeping the trailing FFT_SIZE/2
            // overlap so the next window slides forward once a hop of new
            // audio has accumulated.
            self.pending.drain(..self.pending.len() - FFT_SIZE / 2);
        }
    }
}

/// In-place radix-2 Cooley-Tukey FFT. Both slices must have the same
/// power-of-two length.
pub fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert_eq!(n, im.len());
    debug_assert!(n.is_power_of_two());
    if n < 2 {
        return;
    }
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let angle = -2.0 * PI / len as f32;
        let (wlen_re, wlen_im) = (angle.cos(), angle.sin());
        let mut i = 0usize;
        while i < n {
            let (mut w_re, mut w_im) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + len / 2] * w_re - im[i + k + len / 2] * w_im;
                let v_im = re[i + k + len / 2] * w_im + im[i + k + len / 2] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + len / 2] = u_re - v_re;
                im[i + k + len / 2] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                let next_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
                w_im = next_im;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Converts interleaved stereo s16le PCM bytes into mono `f32` samples.
pub fn mix_stereo_pcm(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for frame in bytes.as_chunks::<4>().0 {
        let left = i16::from_le_bytes([frame[0], frame[1]]) as f32;
        let right = i16::from_le_bytes([frame[2], frame[3]]) as f32;
        out.push((left + right) / (2.0 * 32768.0));
    }
    out
}

/// Layout of one PCM frame at a capture front-end. Built by the raw parsers
/// below from the platform's native format descriptions (WAVEFORMATEX on
/// Windows, `AudioStreamBasicDescription` on macOS) so the decode path is
/// platform-independent and unit-testable on any host.
///
/// The shared decode section below is compiled only where a front-end (or
/// the tests) needs it: the Linux `parec` worker decodes raw s16le itself
/// and never builds a [`CaptureFormat`].
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureFormat {
    pub sample_rate: u32,
    pub channels: usize,
    /// Bytes of one frame (all channels interleaved).
    pub frame_bytes: usize,
    /// Bytes of one sample (container width).
    pub sample_bytes: usize,
    /// Significant bits per sample (8/16/24/32/64).
    pub bits: u16,
    pub float: bool,
    /// True for 8-bit unsigned (offset-binary) PCM.
    pub unsigned: bool,
}

/// WAVEFORMATEX tag values (mmreg.h); the `windows` crate exports only some
/// of them, and the parser works on raw bytes so it stays host-independent.
#[cfg(any(test, target_os = "windows"))]
const WAVE_FORMAT_PCM: u16 = 0x0001;
#[cfg(any(test, target_os = "windows"))]
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
#[cfg(any(test, target_os = "windows"))]
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// KSDATAFORMAT_SUBTYPE_PCM / KSDATAFORMAT_SUBTYPE_IEEE_FLOAT GUID bytes.
/// Both share the tail `00 00 10 00 80 00 00 AA 00 38 9B 71`; only the first
/// u32 differs (1 = PCM, 3 = IEEE float).
#[cfg(any(test, target_os = "windows"))]
const SUBTYPE_TAIL: [u8; 12] = [
    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Parses a raw WAVEFORMATEX (optionally WAVEFORMATEXTENSIBLE) byte blob as
/// returned by `IAudioClient::GetMixFormat`. Layout: tag u16 @0, channels
/// u16 @2, rate u32 @4, average bytes u32 @8, block align u16 @12, bits
/// u16 @14, cbSize u16 @16; extensible adds valid bits u16 @18, channel
/// mask u32 @20 and the 16-byte sub-format GUID @24 (40 bytes total).
///
/// The mapping mirrors cpal's WASAPI front-end: 8-bit PCM is unsigned
/// offset-binary, 24 valid bits in a 4-byte container are upper-aligned
/// (shifted by 8 before normalising), float comes only from the IEEE float
/// tag or sub-format.
#[cfg(any(test, target_os = "windows"))]
pub(crate) fn parse_waveformatex(bytes: &[u8]) -> Option<CaptureFormat> {
    if bytes.len() < 18 {
        return None;
    }
    let tag = u16::from_le_bytes([bytes[0], bytes[1]]);
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
    let sample_rate = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let frame_bytes = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    let bits = u16::from_le_bytes([bytes[14], bytes[15]]);
    let cb_size = u16::from_le_bytes([bytes[16], bytes[17]]) as usize;

    // Valid bit depth and float-ness: from the extensible sub-format when
    // present, otherwise directly from the tag.
    let (valid_bits, float) = if tag == WAVE_FORMAT_EXTENSIBLE {
        if bytes.len() < 40 || cb_size < 22 {
            return None;
        }
        let valid = u16::from_le_bytes([bytes[18], bytes[19]]);
        let subtype = &bytes[24..40];
        let tail_ok = subtype[4..] == SUBTYPE_TAIL;
        let data1 = u32::from_le_bytes(subtype[0..4].try_into().ok()?);
        let float = match data1 {
            0x0000_0001 if tail_ok => false,
            0x0000_0003 if tail_ok => true,
            _ => return None,
        };
        (valid, float)
    } else {
        match tag {
            WAVE_FORMAT_PCM => (bits, false),
            WAVE_FORMAT_IEEE_FLOAT => (bits, true),
            _ => return None,
        }
    };

    finish_capture_format(sample_rate, channels, frame_bytes, valid_bits, float)
}

/// Parses a raw `AudioStreamBasicDescription` byte blob (40 bytes: f64 rate
/// @0, u32 formatID @8, u32 flags @12, u32 bytesPerPacket @16, u32
/// framesPerPacket @20, u32 bytesPerFrame @24, u32 channelsPerFrame @28,
/// u32 bitsPerChannel @32, u32 reserved @36) as read from the CoreAudio tap
/// format property. Only linear PCM is supported; the IsFloat /
/// IsSignedInteger / IsNonInterleaved flags decide the decode path.
#[cfg(any(test, target_os = "macos"))]
pub(crate) fn parse_asbd(bytes: &[u8]) -> Option<CaptureFormat> {
    if bytes.len() < 40 {
        return None;
    }
    let rate = f64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let format_id = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let flags = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    let frame_bytes = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let channels = u32::from_le_bytes(bytes[28..32].try_into().ok()?);
    let bits = u32::from_le_bytes(bytes[32..36].try_into().ok()?);
    if format_id != 0x6C70_636D {
        // kAudioFormatLinearPCM
        return None;
    }
    let float = flags & 0x1 != 0;
    let signed = flags & 0x4 != 0;
    let valid_bits = bits as u16;
    // 8-bit PCM is always unsigned offset-binary; everything else integer
    // must carry the signed flag.
    if !float && valid_bits != 8 && !signed {
        return None;
    }
    // Process taps always deliver interleaved buffers; a non-interleaved
    // ASBD would need a planar decode path we do not have, so refuse rather
    // than guess (the visualiser then stays idle, playback unaffected).
    if flags & 0x20 != 0 {
        return None;
    }
    finish_capture_format(
        rate.round() as u32,
        channels as usize,
        frame_bytes as usize,
        valid_bits,
        float,
    )
}

/// Shared validation + [`CaptureFormat`] construction for both parsers.
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
fn finish_capture_format(
    sample_rate: u32,
    channels: usize,
    frame_bytes: usize,
    valid_bits: u16,
    float: bool,
) -> Option<CaptureFormat> {
    if sample_rate == 0
        || channels == 0
        || frame_bytes == 0
        || !frame_bytes.is_multiple_of(channels)
    {
        return None;
    }
    let sample_bytes = frame_bytes / channels;
    let supported = matches!(
        (float, valid_bits, sample_bytes),
        (true, 32, 4)
            | (true, 64, 8)
            | (false, 8, 1)
            | (false, 16, 2)
            | (false, 24, 3)
            | (false, 24, 4)
            | (false, 32, 4)
    );
    if !supported {
        return None;
    }
    Some(CaptureFormat {
        sample_rate,
        channels,
        frame_bytes,
        sample_bytes,
        bits: valid_bits,
        float,
        unsigned: !float && valid_bits == 8,
    })
}

/// Decodes one sample slice into a normalised `-1.0..=1.0` value.
///
/// Integer scales match the Linux s16 path (16-bit divides by 32768, the
/// same scale `mix_stereo_pcm` uses); 24 valid bits in a 4-byte container
/// are upper-aligned and shifted by 8 before normalising, mirroring cpal's
/// WASAPI I24 handling. 8-bit PCM is unsigned offset-binary.
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
pub(crate) fn decode_sample(fmt: &CaptureFormat, bytes: &[u8]) -> f32 {
    if bytes.len() < fmt.sample_bytes {
        return 0.0;
    }
    if fmt.float {
        return match fmt.bits {
            32 => f32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            64 => f64::from_le_bytes(bytes[0..8].try_into().unwrap()) as f32,
            _ => 0.0,
        };
    }
    if fmt.unsigned {
        return (f32::from(bytes[0]) - 128.0) / 128.0;
    }
    match (fmt.bits, fmt.sample_bytes) {
        (16, 2) => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0,
        (24, 3) => {
            let raw = (bytes[0] as i32) | ((bytes[1] as i32) << 8) | ((bytes[2] as i32) << 16);
            // Sign-extend the 24-bit value to 32 bits.
            let raw = if raw & 0x0080_0000 != 0 {
                raw | !0x00FF_FFFF
            } else {
                raw
            };
            raw as f32 / 8388608.0
        }
        (24, 4) => (i32::from_le_bytes(bytes[0..4].try_into().unwrap()) >> 8) as f32 / 8388608.0,
        (32, 4) => i32::from_le_bytes(bytes[0..4].try_into().unwrap()) as f32 / 2147483648.0,
        _ => 0.0,
    }
}

/// Decodes an interleaved byte stream into mono `f32` samples appended to
/// `out`, averaging the channels of every frame. Trailing partial frames
/// are ignored (the front-ends always hand over whole frames).
#[cfg(any(test, target_os = "windows"))]
pub(crate) fn decode_frames_mono(fmt: &CaptureFormat, bytes: &[u8], out: &mut Vec<f32>) {
    if fmt.frame_bytes == 0 {
        return;
    }
    let mut offset = 0;
    while offset + fmt.frame_bytes <= bytes.len() {
        out.push(decode_frame_mono(
            fmt,
            &bytes[offset..offset + fmt.frame_bytes],
        ));
        offset += fmt.frame_bytes;
    }
}

/// Decodes a single interleaved frame into one normalised mono sample (the
/// channel average). Allocation-free sibling of [`decode_frames_mono`] for
/// real-time callbacks that cannot grow a `Vec`. Compiled wherever the
/// Windows buffer decoder or the macOS IOProc needs it.
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
pub(crate) fn decode_frame_mono(fmt: &CaptureFormat, frame: &[u8]) -> f32 {
    let mut sum = 0.0f32;
    for channel in 0..fmt.channels {
        let start = channel * fmt.sample_bytes;
        sum += decode_sample(fmt, &frame[start..start + fmt.sample_bytes]);
    }
    sum / fmt.channels as f32
}

/// Appends one timing line to the `VOLNA_VIS_TIMING` log as a single
/// `write_all`, so the capture worker and the app thread cannot interleave
/// mid-line. Shared by every platform worker.
pub(crate) fn log_timing_line(log: &mut Option<std::fs::File>, text: &str) {
    if let Some(file) = log.as_mut() {
        let mut line = Vec::with_capacity(text.len() + 1);
        line.extend_from_slice(text.as_bytes());
        line.push(b'\n');
        let _ = file.write_all(&line);
    }
}

/// Computes log-spaced normalised spectrum bands (0.0..=1.0) from mono
/// samples. The input is zero-padded/truncated to [`FFT_SIZE`].
pub fn spectrum_bands(samples: &[f32], sample_rate: u32, band_count: usize) -> Vec<f32> {
    if band_count == 0 {
        return Vec::new();
    }
    let n = FFT_SIZE;
    let mut re = vec![0.0f32; n];
    let mut im = vec![0.0f32; n];
    let take = samples.len().min(n);
    if take > 0 {
        let scale = 2.0 * PI / (take.max(2) - 1) as f32;
        for i in 0..take {
            let window = 0.5 - 0.5 * (scale * i as f32).cos();
            re[i] = samples[samples.len() - take + i] * window;
        }
    }
    fft(&mut re, &mut im);
    let bins = n / 2;
    let nyquist = f64::from(sample_rate) / 2.0;
    let low = 45.0f64;
    let high = (16_000.0f64).min(nyquist * 0.95);
    let high = high.max(low * 1.5);
    let ratio = (high / low).powf(1.0 / band_count as f64);
    let mut out = Vec::with_capacity(band_count);
    for band in 0..band_count {
        let f0 = low * ratio.powi(band as i32);
        let f1 = (f0 * ratio).min(nyquist);
        let b0 = ((f0 / nyquist) * bins as f64).floor() as usize;
        let b1 = (((f1 / nyquist) * bins as f64).ceil() as usize).clamp(b0 + 1, bins);
        let mut peak = 0.0f32;
        for bin in b0..b1 {
            let mag = (re[bin] * re[bin] + im[bin] * im[bin]).sqrt() * 2.0 / n as f32;
            peak = peak.max(mag);
        }
        // Roughly -60 dB .. 0 dB mapped to 0 .. 1 with a mild high tilt so
        // music with less energy up top still shows movement.
        let db = 20.0 * (peak + 1e-9).log10();
        let tilt = 1.0 + (band as f32 / band_count.max(1) as f32) * 0.55;
        let norm = ((db + 58.0) / 58.0 * tilt).clamp(0.0, 1.0);
        out.push(norm.powf(0.85));
    }
    out
}

pub struct VisualizerHandle {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    join: Option<JoinHandle<()>>,
}

impl VisualizerHandle {
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        reap_capture(&self.child);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    /// Handle for front-ends that run in-process (WASAPI/CoreAudio workers
    /// have no child recorder to reap): shutdown sets the stop flag and joins
    /// the worker, whose exit path tears the platform capture down.
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) fn in_process(stop: Arc<AtomicBool>, join: JoinHandle<()>) -> Self {
        Self {
            stop,
            child: Arc::new(Mutex::new(None)),
            join: Some(join),
        }
    }
}

/// Wall-clock seconds since the Unix epoch, used to correlate live timing
/// log lines with an external stimulus. Returns 0.0 if the clock is not
/// set past the epoch.
pub fn wall_secs() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Opens the live-timing log controlled by the `VOLNA_VIS_TIMING` env var.
/// The variable's value is used as the log file path; `1` or an empty value
/// selects a default file in the system temp directory. Returns `None` when
/// the variable is unset, which keeps every timing measurement inert. The
/// capture worker and the app each append short lines to the same file;
/// small O_APPEND writes do not interleave on Linux.
pub fn open_timing_log() -> Option<std::fs::File> {
    let value = std::env::var("VOLNA_VIS_TIMING").ok()?;
    let path = match value.trim() {
        "" | "1" => std::env::temp_dir().join("volna-vis-timing.log"),
        other => std::path::PathBuf::from(other),
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

fn reap_capture(slot: &Mutex<Option<Child>>) {
    if let Some(mut child) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
fn local_pulse_server(explicit: Option<&str>, runtime: Option<&str>) -> Option<String> {
    let server = match explicit.filter(|v| !v.is_empty()) {
        Some(s) => s.to_owned(),
        None => format!("unix:{}/pulse/native", runtime?.trim_end_matches('/')),
    };
    let path = server.strip_prefix("unix:/")?;
    (!path.is_empty() && !server.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then_some(server)
}

/// Select the exact player stream and its actual sink. Never capture the
/// whole system or fall back to a microphone.
#[cfg(target_os = "linux")]
fn resolve_monitor(
    audio_client: &str,
    mut query: impl FnMut(&[&str]) -> Option<serde_json::Value>,
) -> Option<(String, u32)> {
    let inputs = query(&["list", "sink-inputs"])?;
    let mut matched = inputs
        .as_array()?
        .iter()
        .filter(|row| row["properties"]["application.name"].as_str() == Some(audio_client));
    let row = matched.next()?;
    if matched.next().is_some() {
        return None;
    }
    let stream = u32::try_from(row["index"].as_u64()?).ok()?;
    let sink = row["sink"].as_u64()?;
    let sinks = query(&["list", "sinks"])?;
    let row = sinks
        .as_array()?
        .iter()
        .find(|row| row["index"].as_u64() == Some(sink))?;
    let name = row["monitor_source"].as_str()?;
    if name.is_empty()
        || name.starts_with(['@', '-'])
        || name.bytes().all(|b| b.is_ascii_digit())
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some((name.to_owned(), stream))
}

#[cfg(target_os = "linux")]
fn pactl_query(server: &str, args: &[&str]) -> Option<serde_json::Value> {
    let out = Command::new("timeout")
        .args(["--kill-after=0.15s", "0.65s", "pactl"])
        .arg(format!("--server={server}"))
        .arg("--format=json")
        .args(args)
        .env("PULSE_SERVER", server)
        .env_remove("PULSE_SOURCE")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

#[cfg(target_os = "linux")]
fn monitor_capture_command(server: &str, monitor: &str, stream: u32) -> Command {
    let mut command = Command::new("parec");
    command
        .arg(format!("--server={server}"))
        .arg(format!("--device={monitor}"))
        .arg(format!("--monitor-stream={stream}"))
        .env("PULSE_SERVER", server)
        .env_remove("PULSE_SOURCE");
    command.args([
        "--property=node.dont-fallback=true",
        "--property=node.dont-reconnect=true",
        "--format=s16le",
        "--rate=44100",
        "--channels=2",
        // Request a small recording fragment from the server. With no
        // request, a Pulse monitor may deliver ~2 s of stale audio at once.
        "--latency-msec=20",
        "--client-name=volna-visualizer",
    ]);
    command
}

/// Starts capture off the UI thread and returns a handle, or `None` when
/// the platform front-end cannot start. Missing tools, unsupported APIs or
/// a vanished monitor leave the visualiser idle; playback is independent.
///
/// Front-ends:
/// - Linux: `parec` restricted to the active Volna playback stream,
/// - Windows: WASAPI process loopback for active mpv,
/// - macOS: CoreAudio inclusive mpv process tap over a private aggregate device.
///
/// The callback receives the smoothed bands plus the instant of
/// emission, so the app can measure capture→analysis→receive latency. When
/// `VOLNA_VIS_TIMING` is set, per-emit stage timings (capture read duration
/// and interval, analysis duration, emit interval) are appended to the log.
pub fn spawn_audio_capture(
    audio_client: String,
    target_pid: u32,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) -> Option<VisualizerHandle> {
    #[cfg(not(target_os = "linux"))]
    let _ = audio_client;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = target_pid;
    #[cfg(target_os = "linux")]
    {
        spawn_linux_capture(audio_client, on_bands)
    }
    #[cfg(target_os = "windows")]
    {
        crate::visualizer_wasapi::spawn_capture(target_pid, on_bands)
    }
    #[cfg(target_os = "macos")]
    {
        crate::visualizer_macos::spawn_capture(target_pid, on_bands)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = on_bands;
        None
    }
}

/// Linux front-end: discovery runs off the UI thread; a missing tool, an
/// unsupported backend or a vanished monitor leaves the visualiser idle.
#[cfg(target_os = "linux")]
fn spawn_linux_capture(
    audio_client: String,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) -> Option<VisualizerHandle> {
    let explicit = std::env::var("PULSE_SERVER").ok();
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok();
    let server = local_pulse_server(explicit.as_deref(), runtime.as_deref())?;
    let stop = Arc::new(AtomicBool::new(false));
    let child = Arc::new(Mutex::new(None));
    let stop_worker = Arc::clone(&stop);
    let child_worker = Arc::clone(&child);
    let join = thread::Builder::new()
        .name("volna-visualizer".into())
        .spawn(move || {
            if !pactl_query(&server, &["info"])
                .and_then(|v| v["server_name"].as_str().map(str::to_owned))
                .is_some_and(|name| name.starts_with("PulseAudio (on PipeWire "))
            { return; }
            while !stop_worker.load(Ordering::Acquire) {
                let Some((monitor, stream)) = resolve_monitor(&audio_client, |args| {
                    if stop_worker.load(Ordering::Acquire) { return None; }
                    pactl_query(&server, args)
                }) else {
                    thread::sleep(std::time::Duration::from_millis(120));
                    continue;
                };
            let mut stdout = {
                // Publication is atomic against shutdown, so even a fast
                // close during monitor discovery cannot orphan a recorder.
                let mut slot = child_worker.lock().unwrap_or_else(|e| e.into_inner());
                if stop_worker.load(Ordering::Acquire) { return; }
                let Ok(mut proc) = monitor_capture_command(&server, &monitor, stream)
                    .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
                    else { return; };
                let Some(pipe) = proc.stdout.take() else {
                    let _ = proc.kill(); let _ = proc.wait(); return;
                };
                *slot = Some(proc);
                pipe
            };
            let mut pipeline = SpectrumPipeline::new();
            let mut buf = [0u8; 8192];
            let mut log = open_timing_log();
            log_timing_line(
                &mut log,
                &format!("vis worker_start wall={:.6}", wall_secs()),
            );
            let mut last_read_end: Option<Instant> = None;
            let mut last_emit: Option<Instant> = None;
            while !stop_worker.load(Ordering::Relaxed) {
                let read_start = Instant::now();
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => {
                        let read_end = Instant::now();
                        let read_us = read_end.duration_since(read_start).as_secs_f64() * 1e6;
                        // Capture interval jitter: wall time between the end
                        // of consecutive reads. Server scheduling and pipe
                        // boundaries determine the size; 8192 is only a cap.
                        let gap_us = last_read_end
                            .map(|t| read_end.duration_since(t).as_secs_f64() * 1e6)
                            .unwrap_or(-1.0);
                        last_read_end = Some(read_end);
                        let feed_start = Instant::now();
                        pipeline.feed(&buf[..read], &mut |bands, _| {
                            let emit = Instant::now();
                            let feed_us = feed_start.elapsed().as_secs_f64() * 1e6;
                            // Emit interval jitter: time between two
                            // processed windows (nominal = read gap).
                            let hop_us = last_emit
                                .map(|t| emit.duration_since(t).as_secs_f64() * 1e6)
                                .unwrap_or(-1.0);
                            last_emit = Some(emit);
                            log_timing_line(
                                &mut log,
                                &format!(
                                    "vis worker wall={:.6} read_us={read_us:.0} gap_us={gap_us:.0} feed_us={feed_us:.0} hop_us={hop_us:.0}",
                                    wall_secs()
                                ),
                            );
                            on_bands(bands, emit);
                        });
                    }
                    Err(_) => break,
                }
            }
            log_timing_line(
                &mut log,
                &format!("vis worker_stop wall={:.6}", wall_secs()),
            );
            reap_capture(&child_worker);
            if !stop_worker.load(Ordering::Acquire) {
                on_bands(Vec::new(), Instant::now());
                thread::sleep(std::time::Duration::from_millis(120));
            }
            }
        }).ok()?;
    Some(VisualizerHandle {
        stop,
        child,
        join: Some(join),
    })
}

/// Resamples arbitrary band data to a target width with linear interpolation.
pub fn resample_bands(bands: &[f32], width: usize) -> Vec<f32> {
    if width == 0 {
        return Vec::new();
    }
    if bands.is_empty() {
        return vec![0.0; width];
    }
    let mut out = Vec::with_capacity(width);
    for i in 0..width {
        let t = if width <= 1 {
            0.0
        } else {
            i as f64 / (width - 1) as f64
        };
        let pos = t * (bands.len() - 1) as f64;
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(bands.len() - 1);
        let frac = (pos - lo as f64) as f32;
        out.push(bands[lo] * (1.0 - frac) + bands[hi] * frac);
    }
    out
}

/// A gently rolled spectrum silhouette rather than a time-domain trace.
/// Weighted RMS spreads a narrow peak over neighboring bands without letting
/// one loud bin dominate the full width; no extra temporal lag is introduced.
pub fn wave_envelope(bands: &[f32], width: usize) -> impl Iterator<Item = f32> + '_ {
    const WEIGHTS: [f32; 9] = [1.0, 4.0, 7.0, 10.0, 12.0, 10.0, 7.0, 4.0, 1.0];
    let smoothed: Vec<f32> = (0..bands.len())
        .map(|band| {
            let energy: f32 = WEIGHTS
                .iter()
                .enumerate()
                .filter_map(|(i, weight)| {
                    let neighbor = (band + i).checked_sub(WEIGHTS.len() / 2)?;
                    let level = *bands.get(neighbor)?;
                    Some(weight * level * level)
                })
                .sum();
            (energy / 56.0).sqrt()
        })
        .collect();
    (0..width).map(move |col| {
        if smoothed.is_empty() {
            return 0.0;
        }
        let x = col as f32 / width.saturating_sub(1).max(1) as f32;
        let pos = x * (smoothed.len() - 1) as f32;
        let lo = pos as usize;
        let hi = (lo + 1).min(smoothed.len() - 1);
        let t = pos.fract();
        let a = smoothed[lo];
        let b = smoothed[hi];
        // Cubic interpolation with locally bounded heights; neither a narrow
        // tick nor ringing beyond the source peak/valley.
        let prev = smoothed[lo.saturating_sub(1)];
        let next = smoothed[(hi + 1).min(smoothed.len() - 1)];
        let delta = b - a;
        let m0 = (b - prev) * 0.5;
        let m1 = (next - a) * 0.5;
        let value = a + t * (m0 + t * (3.0 * delta - 2.0 * m0 - m1 + t * (m0 + m1 - 2.0 * delta)));
        // Ease the outside shoulders into the floor of the strip.
        let edge = (x.min(1.0 - x) / 0.13).min(1.0);
        let taper = edge * edge * (3.0 - 2.0 * edge);
        taper * value.clamp(a.min(b), a.max(b))
    })
}

/// Single-character bar glyph for a 0..=1 value and total height.
pub fn bar_glyph(value: f32, height: u16) -> char {
    const LEVELS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if height == 0 {
        return ' ';
    }
    let scaled = (f64::from(value.clamp(0.0, 1.0)) * f64::from(height)).clamp(0.0, 9.0);
    let idx = scaled.round() as usize;
    LEVELS[idx.min(LEVELS.len() - 1)]
}

/// Choose a width-one character deterministically per cell and animation step.
/// Only part of a column changes at a time; the audio controls its geometry.
pub fn symbol_glyph(col: usize, row: u16, phase: u64) -> char {
    const GLYPHS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz@#%*+=:/";
    let seed = (col as u64).wrapping_mul(0x9E3779B1) ^ u64::from(row).wrapping_mul(0x85EBCA77);
    let step = phase.wrapping_add(seed & 1) / 2;
    let mut x = seed ^ step.wrapping_mul(0xD6E8FEB86659FD93);
    x = (x ^ (x >> 32)).wrapping_mul(0x9E3779B97F4A7C15);
    GLYPHS[((x ^ (x >> 32)) % GLYPHS.len() as u64) as usize] as char
}

/// Whether a mode should display the visualiser.
pub fn is_enabled(mode: VisualizerMode) -> bool {
    !matches!(mode, VisualizerMode::Off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn monitor_capture_requests_interactive_record_latency() {
        let cmd = monitor_capture_command("unix:/fixture/socket", "speaker.monitor", 31);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        for required in [
            "--server=unix:/fixture/socket",
            "--device=speaker.monitor",
            "--monitor-stream=31",
            "--property=node.dont-fallback=true",
            "--property=node.dont-reconnect=true",
        ] {
            assert!(args.contains(&required), "missing {required}");
        }
        // Without an explicit record latency, Pulse-compatible servers can
        // buffer seconds of PCM before the FFT receives even one sample.
        let latency_ms = cmd
            .get_args()
            .find_map(|arg| arg.to_str()?.strip_prefix("--latency-msec="))
            .and_then(|value| value.parse::<u32>().ok());
        assert!(
            matches!(latency_ms, Some(1..=20)),
            "record stream needs a positive interactive latency, got {latency_ms:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_remote_server_and_no_socket_discovery() {
        assert_eq!(
            local_pulse_server(None, Some("/test/runtime")).as_deref(),
            Some("unix:/test/runtime/pulse/native")
        );
        for bad in [
            "tcp:some-host:4713",
            "unix:relative",
            "unix:/sock tcp:remote",
            "unix:/",
        ] {
            assert_eq!(local_pulse_server(Some(bad), Some("/test/runtime")), None);
        }
        assert_eq!(local_pulse_server(None, None), None);
        assert_eq!(local_pulse_server(None, Some("relative")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_current_deck_is_resolved_on_its_actual_sink() {
        let inputs = serde_json::json!([
            {"index":30,"sink":1,"properties":{"application.name":"browser"}},
            {"index":31,"sink":2,"properties":{"application.name":"volna-fixture"}},
            {"index":32,"sink":1,"properties":{"application.name":"volna-other-deck"}}
        ]);
        let lookup = |client, name| {
            resolve_monitor(client, |args| match args {
                ["list", "sink-inputs"] => Some(inputs.clone()),
                ["list", "sinks"] => Some(serde_json::json!([
                    {"index":1,"monitor_source":"system.monitor"},
                    {"index":2,"monitor_source":name}
                ])),
                _ => panic!("must never ask for default source or sink"),
            })
        };
        assert_eq!(
            lookup("volna-fixture", "headphones.monitor"),
            Some(("headphones.monitor".into(), 31))
        );
        assert_eq!(lookup("volna-missing", "headphones.monitor"), None);
        for bad in ["", "@DEFAULT_SOURCE@", "3", "bad device", "-d"] {
            assert_eq!(lookup("volna-fixture", bad), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn closing_focus_reaps_the_capture_process() {
        let child = Command::new("sleep").arg("5").spawn().unwrap();
        let proc = std::path::PathBuf::from(format!("/proc/{}", child.id()));
        let handle = VisualizerHandle {
            stop: Arc::new(AtomicBool::new(false)),
            child: Arc::new(Mutex::new(Some(child))),
            join: None,
        };
        handle.shutdown();
        assert!(
            !proc.exists(),
            "capture process still present after shutdown"
        );
    }

    #[test]
    fn fft_finds_sine_frequency() {
        let n = FFT_SIZE;
        let freq = 1000.0f32;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * freq * i as f32 / SAMPLE_RATE as f32).sin() * 0.5)
            .collect();
        let bands = spectrum_bands(&samples, SAMPLE_RATE, BAND_COUNT);
        assert_eq!(bands.len(), BAND_COUNT);
        assert!(bands.iter().all(|b| (0.0..=1.0).contains(b)));
        let (peak_idx, peak) = bands
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
            .unwrap();
        assert!(peak > 0.5, "peak {peak} at {peak_idx}");
        // Peak should land inside the ~500Hz..2kHz range.
        let low = 45.0f64;
        let ratio = (16_000.0f64 / low).powf(1.0 / BAND_COUNT as f64);
        let freq_of = |i: usize| low * ratio.powi(i as i32);
        let f = freq_of(peak_idx);
        assert!(
            (500.0..=2200.0).contains(&f),
            "peak band {peak_idx} = {f} Hz"
        );

        let silence = spectrum_bands(&vec![0.0; n], SAMPLE_RATE, BAND_COUNT);
        assert!(silence.iter().all(|v| *v < 0.05));
    }

    #[test]
    fn mixes_pcm_and_resamples() {
        // Stereo frame: 1000 and 3000 -> average 2000 / 32768.
        let bytes = [0xE8u8, 0x03, 0xB8, 0x0B];
        let samples = mix_stereo_pcm(&bytes);
        assert_eq!(samples.len(), 1);
        assert!((samples[0] - 2000.0 / 32768.0).abs() < 1e-4);
        assert_eq!(resample_bands(&[0.0, 1.0], 3), vec![0.0, 0.5, 1.0]);
        assert_eq!(resample_bands(&[], 2), vec![0.0, 0.0]);
        assert_eq!(bar_glyph(1.0, 8), '█');
        assert_eq!(bar_glyph(0.0, 4), ' ');
        assert!(!is_enabled(VisualizerMode::Off));
        assert!(is_enabled(VisualizerMode::Bars));
        assert!(is_enabled(VisualizerMode::Symbols));
    }

    /// Builds `len` mono samples of synthetic capture audio starting at
    /// stream position `start`: silence, then an amplitude-0.9 tone burst
    /// ("beat") from `onset` for `burst` samples.
    fn synth_pcm(start: usize, len: usize, onset: usize, burst: usize, freq: f32) -> Vec<u8> {
        let mut out = Vec::with_capacity(len * 4);
        for i in start..start + len {
            let sample = if i >= onset && i < onset + burst {
                (2.0 * PI * freq * i as f32 / SAMPLE_RATE as f32).sin() * 0.9
            } else {
                0.0
            };
            let v = (sample * 32767.0).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// Log-spaced band index containing `freq` (45 Hz .. 16 kHz).
    fn band_of(freq: f32) -> usize {
        let low = 45.0f64;
        let ratio = (16_000.0f64 / low).powf(1.0 / BAND_COUNT as f64);
        ((freq as f64 / low).ln() / ratio.ln()).floor().max(0.0) as usize
    }

    /// Latency probe for the capture pipeline. Shapes synthetic audio like
    /// real `parec` reads (8192-byte chunks = 2048 mono samples): 0.3 s of
    /// silence, then a sudden tone burst. The app-side FPS throttle keeps
    /// roughly one emission per interval, so the *first* emission of each
    /// chunk is what a viewer sees. Reports (run with `--nocapture`) and
    /// loosely bounds:
    /// - window staleness of the kept emission (capture frontier − window
    ///   end), in samples,
    /// - samples between burst onset and the first kept emission showing it,
    /// - CPU cost per band update.
    #[test]
    fn measures_beat_response_latency() {
        use std::time::Instant;
        const CHUNK: usize = 2048; // mono samples per 8192-byte read
        let onset = 13_230; // 0.3 s of silence
        let burst = 4096; // ~93 ms of tone, long enough to cross the threshold
        let freq = 1000.0f32;
        let band = band_of(freq);
        let horizon = onset + burst + CHUNK * 8;

        let mut pipeline = SpectrumPipeline::new();
        let mut fed = 0usize;
        let mut start = 0usize;
        // Per chunk: (capture frontier, kept-emission staleness, kept value).
        let mut chunks: Vec<(usize, usize, f32)> = Vec::new();
        let cpu = Instant::now();
        let mut emissions = 0usize;

        while start < horizon {
            let n = CHUNK.min(horizon - start);
            let bytes = synth_pcm(start, n, onset, burst, freq);
            let chunk_fed = fed + n;
            let mut kept: Option<(usize, f32)> = None;
            pipeline.feed(&bytes, |bands, window_start| {
                emissions += 1;
                let stale = chunk_fed.saturating_sub(window_start + FFT_SIZE);
                if kept.is_none() {
                    kept = Some((stale, bands[band]));
                }
            });
            fed = chunk_fed;
            if let Some((stale, value)) = kept {
                chunks.push((fed, stale, value));
            }
            start += n;
        }
        let cpu_per_emission_us = cpu.elapsed().as_secs_f64() * 1e6 / emissions.max(1) as f64;

        let onset_chunk = chunks
            .iter()
            .position(|&(f, _, _)| f > onset)
            .expect("onset within horizon");
        let detected = chunks
            .iter()
            .position(|&(_, _, v)| v >= 0.5)
            .expect("tone must light up a band");
        let latency_samples = chunks[detected].0 - onset;
        let latency_ms = latency_samples as f64 * 1000.0 / SAMPLE_RATE as f64;
        let stale_at_detect = chunks[detected].1;
        let stale_at_onset = chunks[onset_chunk].1;

        println!("beat response latency probe:");
        println!(
            "  chunk: {CHUNK} samples (~{:.1} ms of audio per read)",
            CHUNK as f64 * 1000.0 / SAMPLE_RATE as f64
        );
        println!(
            "  onset chunk {} (frontier {}), detected at chunk {} (frontier {})",
            onset_chunk + 1,
            chunks[onset_chunk].0,
            detected + 1,
            chunks[detected].0
        );
        println!(
            "  onset -> visible: {} samples = {:.1} ms",
            latency_samples, latency_ms
        );
        println!(
            "  kept-emission window staleness: {} samples at onset chunk, {} at detection ({:.1} ms / {:.1} ms)",
            stale_at_onset,
            stale_at_detect,
            stale_at_onset as f64 * 1000.0 / SAMPLE_RATE as f64,
            stale_at_detect as f64 * 1000.0 / SAMPLE_RATE as f64
        );
        println!(
            "  emissions: {} total, CPU {:.1} µs per band update",
            emissions, cpu_per_emission_us
        );

        // Loose bounds that hold across pipeline revisions; the printed
        // numbers above are what the report compares.
        assert!(
            detected <= onset_chunk + 2,
            "beat took too long to register"
        );
        assert!(
            stale_at_detect <= CHUNK,
            "window lagged the capture frontier"
        );
        assert!(cpu_per_emission_us < 1000.0, "band update too expensive");
    }

    /// Regression: a single oversized read (several hops at once) must
    /// process the newest complete window exactly once. The hop loop used
    /// to re-take the same trailing window on every drained hop and
    /// re-apply smoothing to it, so one big PCM block emitted a burst of
    /// duplicate frames instead of a single up-to-date one.
    #[test]
    fn big_block_processes_newest_window_once_without_replaying_smoothing() {
        let mut pipeline = SpectrumPipeline::new();
        // 16384 bytes = 4096 mono samples = 8 hops: silence, then a tone
        // filling the newest 1024-sample window.
        let bytes = synth_pcm(0, 4096, 3072, 1024, 1000.0);
        let band = band_of(1000.0);

        let mut emissions: Vec<(usize, f32)> = Vec::new();
        pipeline.feed(&bytes, |bands, window_start| {
            emissions.push((window_start, bands[band]));
        });

        // One frame per feed: no replaying of older hops.
        assert_eq!(
            emissions.len(),
            1,
            "big block replayed the same window: {} emissions",
            emissions.len()
        );

        // The single frame describes the newest window (stream [3072..4096))
        // and smoothing was applied to it exactly once from the zero state:
        // s = 0 + (raw - 0) * ATTACK. Re-applying the attack to the same raw
        // would have yielded ATTACK * raw * (2 - ATTACK) instead.
        let (window_start, value) = emissions[0];
        assert_eq!(window_start, 3072);
        let window_samples = mix_stereo_pcm(&synth_pcm(0, 1024, 0, 1024, 1000.0));
        let raw = spectrum_bands(&window_samples, SAMPLE_RATE, BAND_COUNT);
        let expected = ATTACK * raw[band];
        assert!(
            (value - expected).abs() < 1e-6,
            "band value {value} != single smoothing application {expected} of the newest window"
        );

        // Accumulation between short reads is preserved: a sub-hop read
        // emits nothing, and the following hop-sized read emits exactly one
        // frame for the window that slid to the newest samples.
        let mut after: Vec<usize> = Vec::new();
        pipeline.feed(&synth_pcm(4096, 300, 9000, 0, 1000.0), |_, w| {
            after.push(w);
        });
        assert!(after.is_empty(), "short read must accumulate, not emit");
        pipeline.feed(&synth_pcm(4396, 400, 9000, 0, 1000.0), |_, w| {
            after.push(w);
        });
        assert_eq!(after, vec![4396 + 400 - FFT_SIZE]);
    }

    /// The analysed window must always be the most recent audio: a tone in
    /// the newest chunk shows up in that chunk's first emission with zero
    /// window staleness.
    #[test]
    fn window_is_always_the_newest_audio() {
        let mut pipeline = SpectrumPipeline::new();
        // One 8192-byte read (2048 samples): the first half silence, the
        // second half a full-scale tone. The newest 1024-sample window is
        // entirely tone.
        let bytes = synth_pcm(0, 2048, 1024, 1024, 1000.0);
        let band = band_of(1000.0);
        let fed: usize = 2048;
        let mut seen: Option<(usize, f32)> = None;
        pipeline.feed(&bytes, |bands, window_start| {
            if seen.is_none() {
                seen = Some((fed.saturating_sub(window_start + FFT_SIZE), bands[band]));
            }
        });
        let (stale, value) = seen.expect("a hop completed");
        assert_eq!(stale, 0, "window lagged the capture frontier");
        assert!(
            value >= 0.5,
            "tone in the newest samples must light up, got {value}"
        );
    }

    /// Builds a raw WAVEFORMATEX/WAVEFORMATEXTENSIBLE byte blob for tests.
    #[allow(clippy::too_many_arguments)] // test fixture mirrors the C layout field by field
    fn wfx_bytes(
        tag: u16,
        channels: u16,
        rate: u32,
        align: u16,
        bits: u16,
        cb_size: u16,
        valid: Option<u16>,
        subformat: Option<[u8; 16]>,
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&align.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(&cb_size.to_le_bytes());
        if let Some(valid) = valid {
            v.extend_from_slice(&valid.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(subformat.as_ref().unwrap());
        }
        v
    }

    /// KSDATAFORMAT_SUBTYPE_PCM / _IEEE_FLOAT GUID bytes.
    fn subformat_pcm() -> [u8; 16] {
        let mut g = [0u8; 16];
        g[0..4].copy_from_slice(&1u32.to_le_bytes());
        g[6..8].copy_from_slice(&0x0010u16.to_le_bytes());
        g[8..16].copy_from_slice(&[0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
        g
    }

    fn subformat_float() -> [u8; 16] {
        let mut g = subformat_pcm();
        g[0..4].copy_from_slice(&3u32.to_le_bytes());
        g
    }

    #[test]
    fn waveformatex_parser_maps_device_formats() {
        // Plain 16-bit PCM stereo 44.1 kHz — the classic GetMixFormat result.
        let fmt = parse_waveformatex(&wfx_bytes(1, 2, 44_100, 4, 16, 0, None, None)).unwrap();
        assert_eq!(
            fmt,
            CaptureFormat {
                sample_rate: 44_100,
                channels: 2,
                frame_bytes: 4,
                sample_bytes: 2,
                bits: 16,
                float: false,
                unsigned: false,
            }
        );
        // 8-bit PCM is unsigned offset-binary.
        let fmt = parse_waveformatex(&wfx_bytes(1, 1, 44_100, 1, 8, 0, None, None)).unwrap();
        assert!(fmt.unsigned && !fmt.float && fmt.bits == 8);
        // Extensible 32-bit float stereo 48 kHz.
        let fmt = parse_waveformatex(&wfx_bytes(
            0xFFFE,
            2,
            48_000,
            8,
            32,
            22,
            Some(32),
            Some(subformat_float()),
        ))
        .unwrap();
        assert!(fmt.float && fmt.bits == 32 && fmt.sample_rate == 48_000);
        // Extensible 24-valid-bits in a 4-byte container (upper aligned).
        let fmt = parse_waveformatex(&wfx_bytes(
            0xFFFE,
            2,
            48_000,
            8,
            32,
            22,
            Some(24),
            Some(subformat_pcm()),
        ))
        .unwrap();
        assert!(!fmt.float && fmt.bits == 24 && fmt.sample_bytes == 4);
        // Rejections: unknown tag, unknown sub-format, ragged frame, short blob.
        assert!(parse_waveformatex(&wfx_bytes(2, 2, 44_100, 4, 16, 0, None, None)).is_none());
        assert!(
            parse_waveformatex(&wfx_bytes(
                0xFFFE,
                2,
                48_000,
                8,
                32,
                22,
                Some(32),
                Some([0xAB; 16]),
            ))
            .is_none()
        );
        assert!(parse_waveformatex(&wfx_bytes(1, 3, 44_100, 4, 16, 0, None, None)).is_none());
        assert!(parse_waveformatex(&[0x01, 0x00]).is_none());
    }

    /// Builds a raw AudioStreamBasicDescription byte blob for tests.
    fn asbd_bytes(
        rate: f64,
        format_id: u32,
        flags: u32,
        frame_bytes: u32,
        channels: u32,
        bits: u32,
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&format_id.to_le_bytes());
        v.extend_from_slice(&flags.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&frame_bytes.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v
    }

    #[test]
    fn asbd_parser_maps_tap_formats() {
        const LINEAR_PCM: u32 = 0x6C70_636D;
        // Float32 stereo interleaved 48 kHz — the usual tap format.
        let fmt = parse_asbd(&asbd_bytes(48_000.0, LINEAR_PCM, 0x1, 8, 2, 32)).unwrap();
        assert!(fmt.float && fmt.bits == 32 && fmt.channels == 2);
        // Signed 16-bit stereo.
        let fmt = parse_asbd(&asbd_bytes(44_100.0, LINEAR_PCM, 0x4, 4, 2, 16)).unwrap();
        assert!(!fmt.float && fmt.bits == 16);
        // Non-interleaved is refused: taps always deliver interleaved
        // buffers, so there is no planar decode path to fall back on.
        assert!(parse_asbd(&asbd_bytes(48_000.0, LINEAR_PCM, 0x1 | 0x20, 4, 2, 32)).is_none());
        // 8-bit is unsigned offset-binary even without the signed flag.
        let fmt = parse_asbd(&asbd_bytes(44_100.0, LINEAR_PCM, 0x0, 1, 1, 8)).unwrap();
        assert!(fmt.unsigned);
        // Rejections: non-PCM format ID, signed integer without the flag.
        assert!(parse_asbd(&asbd_bytes(48_000.0, 0x2000_0000, 0x1, 8, 2, 32)).is_none());
        assert!(parse_asbd(&asbd_bytes(44_100.0, LINEAR_PCM, 0x0, 4, 2, 16)).is_none());
        assert!(parse_asbd(&asbd_bytes(48_000.0, LINEAR_PCM, 0x1, 8, 0, 32)).is_none());
        assert!(parse_asbd(&[0u8; 16]).is_none());
    }

    #[test]
    fn decode_sample_normalizes_every_supported_layout() {
        let f16 = CaptureFormat {
            sample_rate: 44_100,
            channels: 1,
            frame_bytes: 2,
            sample_bytes: 2,
            bits: 16,
            float: false,
            unsigned: false,
        };
        assert!((decode_sample(&f16, &32767i16.to_le_bytes()) - 32767.0 / 32768.0).abs() < 1e-6);
        assert!((decode_sample(&f16, &(-32768i16).to_le_bytes()) + 1.0).abs() < 1e-6);
        let f8 = CaptureFormat {
            unsigned: true,
            bits: 8,
            sample_bytes: 1,
            frame_bytes: 1,
            ..f16
        };
        assert!(decode_sample(&f8, &[128]).abs() < 1e-6);
        assert!((decode_sample(&f8, &[0]) + 1.0).abs() < 1e-6);
        assert!((decode_sample(&f8, &[255]) - 127.0 / 128.0).abs() < 1e-6);
        // Packed 24-bit, both polarities. 0.5 = 0x40_00_00.
        let f24p = CaptureFormat {
            bits: 24,
            sample_bytes: 3,
            frame_bytes: 3,
            ..f16
        };
        let pos = [0x00u8, 0x00, 0x40];
        assert!((decode_sample(&f24p, &pos) - 0.5).abs() < 1e-6);
        // Full-scale negative is 0x80_00_00 (0xFF_FF_FF is only -1 LSB).
        let neg = [0x00u8, 0x00, 0x80];
        assert!((decode_sample(&f24p, &neg) + 1.0).abs() < 1e-6);
        assert!(decode_sample(&f24p, &[0xFFu8; 3]).abs() < 1e-6);
        // 24 valid bits in a 4-byte container: upper aligned, shift by 8.
        let f24c = CaptureFormat {
            bits: 24,
            sample_bytes: 4,
            frame_bytes: 4,
            ..f16
        };
        let v = (8388607i32 << 8) | 0xFF; // full-scale positive, junk in the low byte
        assert!((decode_sample(&f24c, &v.to_le_bytes()) - 8388607.0 / 8388608.0).abs() < 1e-6);
        let v = -8388608i32 << 8; // full-scale negative
        assert!((decode_sample(&f24c, &v.to_le_bytes()) + 1.0).abs() < 1e-6);
        // 32-bit integer and float pass-through.
        let f32i = CaptureFormat {
            bits: 32,
            sample_bytes: 4,
            frame_bytes: 4,
            ..f16
        };
        assert!((decode_sample(&f32i, &2147483647i32.to_le_bytes()) - 1.0).abs() < 1e-6);
        let ff = CaptureFormat {
            float: true,
            bits: 32,
            sample_bytes: 4,
            frame_bytes: 4,
            ..f16
        };
        assert!((decode_sample(&ff, &0.25f32.to_le_bytes()) - 0.25).abs() < 1e-6);
        let f64f = CaptureFormat {
            float: true,
            bits: 64,
            sample_bytes: 8,
            frame_bytes: 8,
            ..f16
        };
        assert!((decode_sample(&f64f, &(-0.5f64).to_le_bytes()) + 0.5).abs() < 1e-6);
    }

    #[test]
    fn decode_frames_averages_channels_and_ignores_partial_frames() {
        let fmt = CaptureFormat {
            sample_rate: 44_100,
            channels: 2,
            frame_bytes: 4,
            sample_bytes: 2,
            bits: 16,
            float: false,
            unsigned: false,
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&16384i16.to_le_bytes());
        bytes.extend_from_slice(&32767i16.to_le_bytes());
        bytes.push(0x01); // partial trailing frame: ignored
        let mut out = Vec::new();
        decode_frames_mono(&fmt, &bytes, &mut out);
        assert_eq!(out.len(), 1);
        let expected = (16384.0 + 32767.0) / 2.0 / 32768.0;
        assert!((out[0] - expected).abs() < 1e-6, "got {}", out[0]);
    }

    /// The mono front-ends must produce exactly the same pipeline stream as
    /// the s16le byte path for equivalent audio: same windows, same bands.
    #[test]
    fn feed_mono_matches_the_s16_byte_path() {
        let mono_in: Vec<f32> = (0..4096)
            .map(|i| {
                let phase = 2.0 * PI * 1000.0 * i as f32 / SAMPLE_RATE as f32;
                phase.sin() * 0.7 * ((i / 512) % 2) as f32
            })
            .collect();
        // Equivalent stereo s16 stream: both channels carry the same sample.
        let mut bytes = Vec::with_capacity(mono_in.len() * 4);
        for &s in &mono_in {
            let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut a = SpectrumPipeline::new();
        let mut b = SpectrumPipeline::new();
        let mut emissions_a: Vec<(usize, Vec<f32>)> = Vec::new();
        let mut emissions_b: Vec<(usize, Vec<f32>)> = Vec::new();
        a.feed(&bytes, |bands, w| emissions_a.push((w, bands)));
        b.feed_mono(&mono_in, |bands, w| emissions_b.push((w, bands)));
        assert_eq!(emissions_a.len(), emissions_b.len());
        assert!(!emissions_a.is_empty());
        for (i, ((wa, ba), (wb, bb))) in emissions_a.iter().zip(&emissions_b).enumerate() {
            assert_eq!(wa, wb, "window position diverged at emission {i}");
            for (x, y) in ba.iter().zip(bb) {
                assert!(
                    (x - y).abs() < 1e-3,
                    "band {x} != {y} at emission {i} (s16 quantisation noise)"
                );
            }
        }
    }

    /// A pipeline built for a different capture rate still tracks a 1 kHz
    /// tone in the same band neighbourhood (the log-spaced band layout is
    /// rate-independent below 16 kHz; only the FFT bin mapping changes).
    /// The argmax is allowed to slip one band: at coarse bin resolutions
    /// (96 kHz → 93.75 Hz/bin) the Hann main lobe crosses the bin shared by
    /// two adjacent bands, and the high-band tilt then breaks the tie one
    /// band up. The tone's own band must still light up strongly.
    #[test]
    fn pipeline_tracks_tone_at_device_sample_rates() {
        for rate in [44_100u32, 48_000, 96_000] {
            let mut pipeline = SpectrumPipeline::with_sample_rate(rate);
            let samples: Vec<f32> = (0..FFT_SIZE * 2)
                .map(|i| (2.0 * PI * 1000.0 * i as f32 / rate as f32).sin() * 0.9)
                .collect();
            let band = band_of(1000.0);
            let mut peak: Option<(usize, f32, f32)> = None;
            pipeline.feed_mono(&samples, |bands, _| {
                let (idx, value) = bands
                    .iter()
                    .copied()
                    .enumerate()
                    .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                    .unwrap();
                peak = Some((idx, value, bands[band]));
            });
            let (idx, value, own) = peak.expect("an emission arrived");
            assert!(value >= 0.5, "tone invisible at {rate} Hz: {value}");
            assert!(own >= 0.5, "tone band {} dark at {rate} Hz: {own}", band);
            assert!(
                idx <= band + 1 && idx + 1 >= band,
                "peak band {} drifted from {band} at {rate} Hz",
                idx
            );
        }
    }
}
