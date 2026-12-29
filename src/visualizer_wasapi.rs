//! Isolated process-loopback capture of the active mpv child, never the default endpoint.
//! Unsupported Windows versions fail closed. No microphone or system mix fallback.
//! Microsoft documents a minimum OS build of 20348 for process-loopback activation.
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{self, CloseHandle, WAIT_TIMEOUT},
    Media::Audio::*,
    System::{
        Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0, PROPVARIANT_0_0_0},
        Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        Threading::{CreateEventW, WaitForSingleObject},
        Variant::VT_BLOB,
    },
};
use windows::core::{Interface, Ref, implement};

use crate::visualizer::{
    CaptureFormat, SpectrumPipeline, VisualizerHandle, decode_frames_mono, log_timing_line,
    open_timing_log, parse_waveformatex, wall_secs,
};

// windows-rs supplies IAgileObject/FTM for this thread-safe callback. Only
// a notification crosses apartments; GetActivateResult and all subsequent
// IAudioClient operations stay on the original MTA worker.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Completion(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct CaptureSetup {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Foundation::HANDLE,
    fmt: CaptureFormat,
    wait_timeout_ms: u32,
}

fn wait_timeout_ms(buffer_duration_hns: i64) -> u32 {
    ((buffer_duration_hns / 10_000) * 2).clamp(20, 500) as u32
}

pub fn spawn_capture(
    pid: u32,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) -> Option<VisualizerHandle> {
    if pid == 0 {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let (ready, result) = mpsc::sync_channel(1);
    let join = thread::Builder::new()
        .name("volna-visualizer".into())
        .spawn(move || {
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            let _apartment = Apartment;
            let Some(setup) = setup(pid) else { return };
            let _ = ready.send(());
            run_capture(setup, stop_worker, on_bands);
        })
        .ok()?;
    result.recv().ok()?;
    Some(VisualizerHandle::in_process(stop, join))
}

fn setup(pid: u32) -> Option<CaptureSetup> {
    unsafe {
        let mut activation = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        let mut variant = PROPVARIANT::default();
        variant.Anonymous.Anonymous = std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
            vt: VT_BLOB,
            Anonymous: PROPVARIANT_0_0_0 {
                blob: BLOB {
                    cbSize: size_of_val(&activation) as u32,
                    pBlobData: (&raw mut activation).cast(),
                },
            },
            ..Default::default()
        });
        let (notify, done) = mpsc::sync_channel(1);
        let handler: IActivateAudioInterfaceCompletionHandler = Completion(notify).into();
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&variant),
            &handler,
        )
        .ok()?;
        done.recv_timeout(Duration::from_secs(2)).ok()?;
        let mut status = windows::core::HRESULT::default();
        let mut iface = None;
        operation.GetActivateResult(&mut status, &mut iface).ok()?;
        status.ok().ok()?;
        let client: IAudioClient = iface?.cast().ok()?;
        // The virtual process-loopback device does not implement GetMixFormat.
        // Match Microsoft's ApplicationLoopback sample: explicit 44.1 kHz PCM16 stereo.
        let format = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: 44100,
            nAvgBytesPerSec: 176400,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let fmt = parse_waveformatex(std::slice::from_raw_parts((&raw const format).cast(), 18))?;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                0,
                0,
                &format,
                None,
            )
            .ok()?;
        let capture: IAudioCaptureClient = client.GetService().ok()?;
        let event = CreateEventW(None, false, false, None).ok()?;
        if client.SetEventHandle(event).is_err() || client.Start().is_err() {
            let _ = CloseHandle(event);
            return None;
        }
        Some(CaptureSetup {
            client,
            capture,
            event,
            fmt,
            wait_timeout_ms: wait_timeout_ms(100000),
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
                                mono.resize(mono.len() + num_frames as usize, 0.0);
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
                        Err(e) if e.code() == AUDCLNT_S_BUFFER_EMPTY => continue,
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
