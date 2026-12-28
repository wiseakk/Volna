//! Windows front-end: WASAPI loopback capture on the default render endpoint.
//!
//! The setup runs synchronously on the caller thread (a handful of COM calls,
//! sub-millisecond) so `None` can mean "capture unavailable" and the app can
//! toast once. The read loop lives on a worker thread that only waits on the
//! WASAPI event and drains packets; COM is initialised per-thread with the
//! cpal pattern (STA by default, `RPC_E_CHANGED_MODE` tolerated). Silence is
//! delivered as `AUDCLNT_BUFFERFLAGS_SILENT` packets, and a wait timeout
//! (stall) feeds zeros so the spectrum decays instead of freezing.
//!
//! Decoding and the analysis pipeline are shared with [`crate::visualizer`]:
//! the mix format is parsed into a [`CaptureFormat`] and frames are decoded
//! into mono f32, byte-for-byte compatible with the Linux front-end.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows::Win32::{
    Foundation::{self, CloseHandle, WAIT_TIMEOUT},
    Media::Audio::{
        self, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient,
        IAudioClient, IMMDevice, IMMDeviceEnumerator, eMultimedia, eRender,
    },
    System::{
        Com,
        Com::{
            CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

use crate::visualizer::{
    CaptureFormat, SpectrumPipeline, VisualizerHandle, decode_frames_mono, log_timing_line,
    open_timing_log, parse_waveformatex, wall_secs,
};

// COM initialised per-thread, cpal-style: STA by default; when another
// apartment already won the race (`RPC_E_CHANGED_MODE`) COM marshals across
// it, so the thread stays usable but must not uninitialise on the way out.
thread_local! {
    static COM_INIT: ComInit = ComInit::new();
}

struct ComInit {
    uninitialize: bool,
}

impl ComInit {
    fn new() -> Self {
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            uninitialize: result.is_ok(),
        }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

fn com_ready() {
    COM_INIT.with(|_| {});
}

/// Everything the read loop needs, prepared synchronously by [`setup`].
struct CaptureSetup {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Foundation::HANDLE,
    fmt: CaptureFormat,
    /// `2 × device period`, clamped to `[20, 500]` ms: long enough to ride
    /// out scheduling jitter, short enough to notice a stall or the stop flag.
    wait_timeout_ms: u32,
}

// SAFETY: the COM interfaces are created on the setup thread and moved to the
// worker thread exactly once, where `com_ready()` initialises a fresh
// apartment before any WASAPI call runs; no two threads ever touch the
// interfaces concurrently, and the event handle is a synchronisation primitive
// designed to cross threads. This mirrors cpal's WASAPI stream, which moves
// its `IAudioClient` to the audio thread the same way.
unsafe impl Send for CaptureSetup {}

/// Wait timeout in ms for a device period given in 100 ns units.
fn wait_timeout_ms(buffer_duration_hns: i64) -> u32 {
    ((buffer_duration_hns / 10_000) * 2).clamp(20, 500) as u32
}

/// WASAPI loopback capture of the default render endpoint. Returns `None`
/// when no endpoint exists, the mix format is unsupported, or the stream
/// cannot be started; playback is unaffected either way.
pub fn spawn_capture(
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) -> Option<VisualizerHandle> {
    let setup = setup()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let join: JoinHandle<()> = thread::Builder::new()
        .name("volna-visualizer".into())
        .spawn(move || {
            // The worker calls WASAPI interface methods, so it needs its own
            // apartment (cpal initialises COM on every thread that touches
            // WASAPI).
            com_ready();
            run_capture(setup, stop_worker, on_bands);
        })
        .ok()?;
    Some(VisualizerHandle::in_process(stop, join))
}

/// Synchronous WASAPI setup on the caller thread. Every failure path cleans
/// up the resources created so far and returns `None`.
fn setup() -> Option<CaptureSetup> {
    com_ready();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            match Com::CoCreateInstance(&Audio::MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(_) => return None,
            };
        let device: IMMDevice = match enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
            Ok(d) => d,
            Err(_) => return None,
        };
        let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(_) => return None,
        };
        let mix_ptr = match client.GetMixFormat() {
            Ok(p) if !p.is_null() => p,
            _ => return None,
        };
        // The mix format is the one format shared mode always supports; parse
        // the raw bytes with the host-independent parser, then free the
        // allocation the engine handed us.
        let fmt = {
            let cb_size = (*mix_ptr).cbSize as usize;
            let bytes = std::slice::from_raw_parts(mix_ptr as *const u8, 18 + cb_size);
            match parse_waveformatex(bytes) {
                Some(fmt) => fmt,
                None => {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    return None;
                }
            }
        };

        // Nominal device period drives both the buffer request and the wait
        // timeout; fall back to 10 ms when the driver does not report one.
        let mut default_period_hns: i64 = 0;
        let _ = client.GetDevicePeriod(Some(&mut default_period_hns), None);
        let buffer_duration_hns = if default_period_hns > 0 {
            default_period_hns
        } else {
            100_000
        };
        let wait_timeout_ms = wait_timeout_ms(buffer_duration_hns);

        let event = match CreateEventW(None, false, false, None) {
            Ok(h) => h,
            Err(_) => {
                CoTaskMemFree(Some(mix_ptr as *const _));
                return None;
            }
        };
        let result = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_LOOPBACK,
            buffer_duration_hns,
            0,
            mix_ptr,
            None,
        );
        // The engine copies the format during Initialize (stack-allocated
        // formats are standard in Microsoft's own samples), so the allocation
        // can go as soon as Initialize has succeeded.
        CoTaskMemFree(Some(mix_ptr as *const _));
        if result.is_err() {
            let _ = CloseHandle(event);
            return None;
        }
        if client.SetEventHandle(event).is_err() {
            let _ = CloseHandle(event);
            return None;
        }
        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(c) => c,
            Err(_) => {
                let _ = CloseHandle(event);
                return None;
            }
        };
        if client.Start().is_err() {
            let _ = CloseHandle(event);
            return None;
        }
        Some(CaptureSetup {
            client,
            capture,
            event,
            fmt,
            wait_timeout_ms,
        })
    }
}

/// Read loop: wait on the WASAPI event, drain every queued packet, decode to
/// mono and feed the shared pipeline. A silent packet or a wait timeout feeds
/// zeros so the displayed spectrum decays during silence instead of freezing.
fn run_capture(
    setup: CaptureSetup,
    stop: Arc<AtomicBool>,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) {
    let CaptureSetup {
        client,
        capture,
        event,
        fmt,
        wait_timeout_ms,
    } = setup;
    let mut pipeline = SpectrumPipeline::with_sample_rate(fmt.sample_rate);
    let mut log = open_timing_log();
    log_timing_line(
        &mut log,
        &format!("vis worker_start wall={:.6}", wall_secs()),
    );
    let mut last_read_end: Option<Instant> = None;
    let mut last_emit: Option<Instant> = None;
    let mut mono: Vec<f32> = Vec::with_capacity(8192);
    while !stop.load(Ordering::Relaxed) {
        let read_start = Instant::now();
        let wait_result = unsafe { WaitForSingleObject(event, wait_timeout_ms) };
        let timed_out = wait_result == WAIT_TIMEOUT;
        mono.clear();
        let mut failed = false;
        if !timed_out {
            unsafe {
                loop {
                    let frames = match capture.GetNextPacketSize() {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    };
                    let mut data: *mut u8 = ptr::null_mut();
                    let mut num_frames = frames;
                    let mut flags: u32 = 0;
                    match capture.GetBuffer(&mut data, &mut num_frames, &mut flags, None, None) {
                        Ok(()) => {
                            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                                // Silence: the buffer may be NULL, so synthesize
                                // zeros from the frame count alone.
                                mono.resize(num_frames as usize, 0.0);
                            } else if !data.is_null() && num_frames > 0 {
                                let bytes = std::slice::from_raw_parts(
                                    data,
                                    num_frames as usize * fmt.frame_bytes,
                                );
                                decode_frames_mono(&fmt, bytes, &mut mono);
                            }
                            let _ = capture.ReleaseBuffer(num_frames);
                        }
                        // A packet vanished between the size check and the
                        // read; retry the drain.
                        Err(e) if e.code() == Audio::AUDCLNT_S_BUFFER_EMPTY => continue,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
        }
        if failed {
            break;
        }
        let read_end = Instant::now();
        let read_us = read_end.duration_since(read_start).as_secs_f64() * 1e6;
        let gap_us = last_read_end
            .map(|t| read_end.duration_since(t).as_secs_f64() * 1e6)
            .unwrap_or(-1.0);
        last_read_end = Some(read_end);
        if timed_out {
            // Stall (or true silence the engine does not packetise): feed one
            // timeout window of zeros so the decay stays real-time-ish.
            let zeros = (wait_timeout_ms as f64 / 1000.0 * f64::from(fmt.sample_rate)) as usize;
            mono.resize(zeros, 0.0);
        }
        if mono.is_empty() {
            continue;
        }
        let feed_start = Instant::now();
        pipeline.feed_mono(&mono, &mut |bands, _| {
            let emit = Instant::now();
            let feed_us = feed_start.elapsed().as_secs_f64() * 1e6;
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
    unsafe {
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    log_timing_line(
        &mut log,
        &format!("vis worker_stop wall={:.6}", wall_secs()),
    );
}

#[cfg(test)]
mod tests {
    use super::wait_timeout_ms;

    #[test]
    fn wait_timeout_tracks_the_device_period() {
        // 2× the nominal period, clamped to [20, 500] ms: a 10 ms period
        // yields 20 ms, a pathological driver value must not produce an
        // infinite or sub-frame wait.
        assert_eq!(wait_timeout_ms(100_000), 20);
        assert_eq!(wait_timeout_ms(500_000), 100);
        assert_eq!(wait_timeout_ms(0), 20);
        assert_eq!(wait_timeout_ms(i64::MAX / 2), 500);
    }
}
