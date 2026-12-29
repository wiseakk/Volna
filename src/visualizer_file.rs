//! Offline local-file spectrum for systems without isolated audio loopback.
//! Only reads the selected local file; never opens audio devices. Call on a
//! worker (where seeking/decoding cannot block UI or mpv IPC). The caller must
//! discard old results on track/seek/pause changes and pass actual mpv time-pos.
//! This describes source audio, not mpv's volume, filters or crossfade mix.
use crate::visualizer::{BAND_COUNT, FFT_SIZE, spectrum_bands};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::path::Path;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions},
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::{Time, TimeBase},
};

pub(crate) struct FileSpectrum {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: TimeBase,
    origin: u64,
    rate: u32,
    cache_start: u64,
    cache: Vec<f32>,
}

impl FileSpectrum {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        if !file.metadata()?.is_file() {
            bail!("visualizer source is not a regular file");
        }
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let source = MediaSourceStream::new(Box::new(file), Default::default());
        let probed = symphonia::default::get_probe().format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?;
        let format = probed.format;
        let track = format
            .default_track()
            .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .context("no supported default audio track")?;
        let params = &track.codec_params;
        let rate = params.sample_rate.context("unknown source sample rate")?;
        if !(8000..=192000).contains(&rate) {
            bail!("unsupported source sample rate: {rate}");
        }
        let time_base = params.time_base.unwrap_or(TimeBase::new(1, rate));
        let origin = params.start_ts;
        let track_id = track.id;
        let decoder = symphonia::default::get_codecs().make(params, &DecoderOptions::default())?;
        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            origin,
            rate,
            cache_start: 0,
            cache: Vec::new(),
        })
    }

    /// Source FFT window beginning at actual playback time (seconds). Keeps
    /// at most 1/2 second plus one FFT window of mono PCM; arbitrary seeks
    /// refill the small cache instead of analyzing or retaining the whole file.
    pub(crate) fn bands_at(&mut self, time_pos: f64) -> Result<Vec<f32>> {
        if !time_pos.is_finite()
            || time_pos < 0.0
            || time_pos > u64::MAX as f64 / self.rate as f64 / 2.0
        {
            bail!("invalid playback position");
        }
        let target = (time_pos * self.rate as f64).round() as u64;
        let end = target + FFT_SIZE as u64;
        if target < self.cache_start || end > self.cache_start + self.cache.len() as u64 {
            self.fill(target)?;
        }
        let offset = (target - self.cache_start) as usize;
        let window = self
            .cache
            .get(offset..offset + FFT_SIZE)
            .context("source ended before analysis window")?;
        Ok(spectrum_bands(window, self.rate, BAND_COUNT))
    }

    fn fill(&mut self, target: u64) -> Result<()> {
        self.cache.clear();
        self.cache_start = target;
        let seconds = target as f64 / self.rate as f64
            + self.time_base.calc_time(self.origin).seconds as f64
            + self.time_base.calc_time(self.origin).frac;
        self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(seconds.floor() as u64, seconds.fract()),
                track_id: Some(self.track_id),
            },
        )?;
        self.decoder.reset();
        let limit = self.rate as usize / 2 + FFT_SIZE;
        // A malformed file/failed seek must not spin unboundedly in the worker.
        for _ in 0..4096 {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(symphonia::core::errors::Error::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let ts = self
                .time_base
                .calc_time(packet.ts.saturating_sub(self.origin));
            let start = ((ts.seconds as f64 + ts.frac) * self.rate as f64).round() as u64;
            let decoded = self.decoder.decode(&packet)?;
            if decoded.spec().rate != self.rate
                || decoded.spec().channels.count() == 0
                || decoded.capacity() > self.rate as usize * 2
                || decoded.spec().channels.count() > 32
            {
                bail!("unsupported decoded audio layout");
            }
            let channels = decoded.spec().channels.count();
            let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
            samples.copy_interleaved_ref(decoded);
            let expected = target + self.cache.len() as u64;
            if start > expected {
                // Refuse to display a different portion (or stale audio)
                // rather than fabricating a spectrum at a discontinuity.
                bail!("source seek did not cover requested playback position");
            }
            let skip = expected - start;
            if skip >= samples.samples().len() as u64 / channels as u64 {
                continue;
            }
            for frame in samples
                .samples()
                .chunks_exact(channels)
                .skip(skip as usize)
                .take(limit - self.cache.len())
            {
                self.cache
                    .push(frame.iter().copied().sum::<f32>() / channels as f32);
            }
            if self.cache.len() >= limit {
                break;
            }
        }
        if self.cache.len() < FFT_SIZE {
            bail!("insufficient source samples");
        }
        Ok(())
    }
}

/// Bounded, non-blocking request channel: a newer position supersedes a
/// previous one. NaN suspends analysis; shutdown invalidates the worker
/// without blocking the UI on a decoder or local filesystem operation.
pub(crate) struct FileSpectrumWorker {
    position: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::Thread,
}

impl FileSpectrumWorker {
    pub(crate) fn spawn(
        path: std::path::PathBuf,
        on_bands: impl Fn(Vec<f32>, std::time::Instant) + Send + 'static,
    ) -> Option<Self> {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicU64, Ordering},
            },
            time::{Duration, Instant},
        };
        let position = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let stopped = Arc::new(AtomicBool::new(false));
        let p = position.clone();
        let s = stopped.clone();
        let handle = std::thread::Builder::new()
            .name("volna-file-spectrum".into())
            .spawn(move || {
                let Ok(mut source) = FileSpectrum::open(&path) else {
                    if !s.load(Ordering::Acquire) {
                        on_bands(vec![0.0; BAND_COUNT], Instant::now());
                    }
                    return;
                };
                let mut last = f64::NAN.to_bits();
                while !s.load(Ordering::Acquire) {
                    let current = p.load(Ordering::Acquire);
                    if current != last {
                        last = current;
                        let seconds = f64::from_bits(current);
                        if seconds.is_finite() {
                            let bands = source
                                .bands_at(seconds)
                                .unwrap_or_else(|_| vec![0.0; BAND_COUNT]);
                            if !s.load(Ordering::Acquire) && p.load(Ordering::Acquire) == current {
                                on_bands(bands, Instant::now());
                            } else {
                                // Immediately process the replacement rather than
                                // wait through a frame interval after a slow seek.
                                continue;
                            }
                        }
                    }
                    std::thread::park_timeout(Duration::from_millis(20));
                }
            })
            .ok()?;
        let thread = handle.thread().clone();
        // Detach: the worker owns only the path and its own decoder; its
        // generation-scoped callback is invalidated independently by caller.
        drop(handle);
        Some(Self {
            position,
            stopped,
            thread,
        })
    }

    pub(crate) fn set_position(&self, seconds: f64) {
        use std::sync::atomic::Ordering;
        self.position.store(seconds.to_bits(), Ordering::Release);
        self.thread.unpark();
    }

    pub(crate) fn shutdown(self) {
        drop(self);
    }
}

impl Drop for FileSpectrumWorker {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.stopped.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn source_spectrum_tracks_seek_and_does_not_read_system_audio() {
        let rate = 44_100u32;
        let path = std::env::temp_dir().join(format!(
            "volna-source-spectrum-{}-{}.wav",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = File::create(&path).unwrap();
        let bytes = rate * 2 * 3;
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + bytes).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&rate.to_le_bytes()).unwrap();
        file.write_all(&(rate * 2).to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&bytes.to_le_bytes()).unwrap();
        let mut pcm = Vec::with_capacity(bytes as usize);
        for n in 0..rate * 3 {
            let sample = if n < rate || n >= rate * 2 {
                let f = if n < rate { 330.0 } else { 1800.0 };
                (10000.0 * (2.0 * std::f32::consts::PI * f * n as f32 / rate as f32).sin()) as i16
            } else {
                0
            };
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        file.write_all(&pcm).unwrap();
        drop(file);
        let mut vis = FileSpectrum::open(&path).unwrap();
        let low = vis.bands_at(0.25).unwrap();
        let silence = vis.bands_at(1.25).unwrap();
        let high = vis.bands_at(2.25).unwrap();
        let peak = |b: &[f32]| {
            b.iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap()
                .0
        };
        assert!(low.iter().any(|&v| v > 0.01));
        assert!(silence.iter().all(|&v| v < 1e-5));
        assert!(peak(&high) > peak(&low));
        assert_eq!(peak(&vis.bands_at(0.25).unwrap()), peak(&low));
        assert!(vis.cache.len() <= rate as usize / 2 + FFT_SIZE);
        drop(vis);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = FileSpectrumWorker::spawn(path.clone(), move |bands, _| {
            let _ = tx.send(bands);
        })
        .unwrap();
        worker.set_position(0.25);
        assert_eq!(
            peak(&rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap()),
            peak(&low)
        );
        worker.set_position(2.25);
        assert_eq!(
            peak(&rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap()),
            peak(&high)
        );
        worker.shutdown();
        // Windows locks an open local file until the worker drops its decoder.
        for _ in 0..100 {
            if std::fs::remove_file(&path).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("source file still held after shutdown");
    }
}
