//! Real audio visualiser: capture the local PipeWire-Pulse playback monitor
//! with `parec`, mix to mono, run an in-process FFT and emit smoothed
//! logarithmic spectrum bands. Playback itself stays untouched in mpv.

use crate::config::VisualizerMode;
use std::f32::consts::PI;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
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
struct SpectrumPipeline {
    pending: Vec<f32>,
    smoothed: Vec<f32>,
    /// Mono samples fed since creation; the stream position of `pending`'s
    /// last element is `fed - 1`.
    fed: usize,
}

impl SpectrumPipeline {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(FFT_SIZE * 2),
            smoothed: vec![0.0; BAND_COUNT],
            fed: 0,
        }
    }

    /// Feeds interleaved s16le stereo PCM. When the newest complete window
    /// is available it is processed exactly once and `on_bands` is called
    /// with the smoothed bands and the stream position of the analysed
    /// window's oldest sample. Short reads accumulate until a full window
    /// exists; an accumulated backlog is never replayed hop by hop.
    fn feed(&mut self, bytes: &[u8], mut on_bands: impl FnMut(Vec<f32>, usize)) {
        let mixed = mix_stereo_pcm(bytes);
        self.fed += mixed.len();
        self.pending.extend(mixed);
        if self.pending.len() >= FFT_SIZE {
            // Analyse the most recent window: bands always describe the
            // newest audio. Taking the oldest backlog instead would let the
            // displayed spectrum lag the capture frontier by up to a whole
            // read chunk (measured: ~35 ms with 8192-byte reads). One feed
            // processes it exactly once — a hop loop would re-take the same
            // trailing window and re-apply smoothing to it.
            let start = self.pending.len() - FFT_SIZE;
            let window_start = self.fed - self.pending.len() + start;
            let raw = spectrum_bands(&self.pending[start..], SAMPLE_RATE, BAND_COUNT);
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

fn local_pulse_server(explicit: Option<&str>, runtime: Option<&str>) -> Option<String> {
    let server = match explicit.filter(|v| !v.is_empty()) {
        Some(s) => s.to_owned(),
        None => format!("unix:{}/pulse/native", runtime?.trim_end_matches('/')),
    };
    let path = server.strip_prefix("unix:/")?;
    (!path.is_empty() && !server.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then_some(server)
}

/// Resolve the monitor using the *server's* sink→source relation. No guessed
/// suffix, microphone/default source, or server-discovery fallback is allowed.
fn resolve_monitor(mut query: impl FnMut(&[&str]) -> Option<serde_json::Value>) -> Option<String> {
    let info = query(&["info"])?;
    if !info["server_name"]
        .as_str()?
        .starts_with("PulseAudio (on PipeWire ")
    {
        // Legacy PulseAudio may rescue an orphaned stream onto a default
        // microphone. We only support a backend that honors both node flags.
        return None;
    }
    let sink = info["default_sink_name"].as_str()?;
    if sink.is_empty() {
        return None;
    }
    let sinks = query(&["list", "sinks"])?;
    let row = sinks
        .as_array()?
        .iter()
        .find(|row| row["name"].as_str() == Some(sink))?;
    let name = row["monitor_source"].as_str()?;
    if name.is_empty()
        || name.starts_with(['@', '-'])
        || name.bytes().all(|b| b.is_ascii_digit())
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(name.to_string())
}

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

fn monitor_capture_command(server: &str, monitor: &str) -> Command {
    let mut command = Command::new("parec");
    command
        .arg(format!("--server={server}"))
        .arg(format!("--device={monitor}"))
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

/// Starts discovery off the UI thread. Missing tools, unsupported backends,
/// or a vanished monitor leave the visualizer idle; playback is independent.
///
/// The callback receives the smoothed bands plus the instant of
/// emission, so the app can measure capture→analysis→receive latency. When
/// `VOLNA_VIS_TIMING` is set, per-emit stage timings (capture read duration
/// and interval, analysis duration, emit interval) are appended to the log.
pub fn spawn_audio_capture(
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
            let Some(monitor) = resolve_monitor(|args| {
                if stop_worker.load(Ordering::Acquire) { return None; }
                pactl_query(&server, args)
            }) else { return; };
            let mut stdout = {
                // Publication is atomic against shutdown, so even a fast
                // close during monitor discovery cannot orphan a recorder.
                let mut slot = child_worker.lock().unwrap_or_else(|e| e.into_inner());
                if stop_worker.load(Ordering::Acquire) { return; }
                let Ok(mut proc) = monitor_capture_command(&server, &monitor)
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
            if let Some(log) = log.as_mut() {
                // Single write_all per line: the app thread appends to the
                // same file and a write() must not split into syscalls,
                // or the two writers interleave mid-line.
                let line = format!("vis worker_start wall={:.6}\n", wall_secs());
                let _ = log.write_all(line.as_bytes());
            }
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
                            if let Some(log) = log.as_mut() {
                                let feed_us = feed_start.elapsed().as_secs_f64() * 1e6;
                                // Emit interval jitter: time between two
                                // processed windows (nominal = read gap).
                                let hop_us = last_emit
                                    .map(|t| emit.duration_since(t).as_secs_f64() * 1e6)
                                    .unwrap_or(-1.0);
                                last_emit = Some(emit);
                                let line = format!(
                                    "vis worker wall={:.6} read_us={read_us:.0} gap_us={gap_us:.0} feed_us={feed_us:.0} hop_us={hop_us:.0}\n",
                                    wall_secs()
                                );
                                let _ = log.write_all(line.as_bytes());
                            }
                            on_bands(bands, emit);
                        });
                    }
                    Err(_) => break,
                }
            }
            if let Some(log) = log.as_mut() {
                let line = format!("vis worker_stop wall={:.6}\n", wall_secs());
                let _ = log.write_all(line.as_bytes());
            }
            reap_capture(&child_worker);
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

    #[test]
    fn monitor_capture_requests_interactive_record_latency() {
        let cmd = monitor_capture_command("unix:/fixture/socket", "speaker.monitor");
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        for required in [
            "--server=unix:/fixture/socket",
            "--device=speaker.monitor",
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

    #[test]
    fn refuses_legacy_pulse_before_lookup_and_never_uses_default_source() {
        let native = serde_json::json!({"server_name":"pulseaudio","default_sink_name":"out","default_source_name":"microphone"});
        assert_eq!(
            resolve_monitor(|args| {
                assert_eq!(args, ["info"]);
                Some(native.clone())
            }),
            None
        );
        let info = serde_json::json!({"server_name":"PulseAudio (on PipeWire 1.x)","default_sink_name":"out","default_source_name":"mic"});
        let choose = |name| {
            resolve_monitor(|args| {
                Some(if args == ["info"] {
                    info.clone()
                } else {
                    serde_json::json!([{"name":"other","monitor_source":"other.monitor"},{"name":"out","monitor_source":name}])
                })
            })
        };
        assert_eq!(
            choose("actual_output_monitor").as_deref(),
            Some("actual_output_monitor")
        );
        for bad in ["", "@DEFAULT_SOURCE@", "3", "bad device", "-d"] {
            assert_eq!(choose(bad), None);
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
}
