//! Microphone capture with cpal. The cpal stream is not `Send` on every
//! platform, so it lives on its own thread for the length of a recording.
//!
//! With chunking on, the recording is also cut at natural pauses while the
//! user is still talking, and each piece is handed to `on_chunk` right away.

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const TARGET_RATE: u32 = 16_000;
/// Analysis frame: 50 ms.
const FRAMES_PER_SEC: usize = 20;
/// A piece is at least this long before we look for a pause to cut at...
const CHUNK_MIN_FRAMES: usize = 4 * FRAMES_PER_SEC;
/// ...and is cut at the quietest recent moment if no pause comes by this length.
const CHUNK_MAX_FRAMES: usize = 15 * FRAMES_PER_SEC;
/// A pause is this many quiet frames in a row (300 ms).
const PAUSE_FRAMES: usize = 6;
/// When forced to cut, look this far back for the quietest frame (1.5 s).
const FORCED_CUT_WINDOW: usize = 30;
/// Below this loudness (RMS) in every 50 ms window, a recording is treated as
/// silence and not uploaded. Whisper tends to invent text for pure silence.
const SPEECH_RMS: f32 = 0.006;

pub struct Recording {
    /// Mono samples at 16 kHz.
    pub samples: Vec<f32>,
}

impl Recording {
    pub fn seconds(&self) -> f32 {
        self.samples.len() as f32 / TARGET_RATE as f32
    }

    /// Whether any 50 ms window is loud enough to be speech.
    pub fn has_speech(&self) -> bool {
        self.samples
            .chunks(TARGET_RATE as usize / FRAMES_PER_SEC)
            .any(|w| rms(w) >= SPEECH_RMS)
    }

    /// This recording followed by `next`.
    pub fn append(mut self, next: Recording) -> Recording {
        self.samples.extend(next.samples);
        self
    }

    pub fn to_wav(&self) -> Result<Vec<u8>> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: TARGET_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut w = hound::WavWriter::new(&mut cursor, spec)?;
            for s in &self.samples {
                w.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
            }
            w.finalize()?;
        }
        Ok(cursor.into_inner())
    }
}

pub type OnChunk = Box<dyn Fn(Recording) + Send + 'static>;

pub struct Recorder {
    stop_tx: Sender<()>,
    handle: JoinHandle<Result<Recording>>,
}

impl Recorder {
    /// Starts recording from the default input device. `on_level` gets a 0..1
    /// loudness value about 20 times a second, for the pill's meter. With
    /// `on_chunk`, finished pieces are handed over while recording continues.
    pub fn start(on_level: impl Fn(f32) + Send + 'static, on_chunk: Option<OnChunk>) -> Result<Self> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let handle =
            std::thread::spawn(move || record_thread(stop_rx, ready_tx, on_level, on_chunk));
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self { stop_tx, handle }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("microphone did not start")),
        }
    }

    /// Stops recording and returns the audio not yet handed to `on_chunk`
    /// (all of it when chunking is off).
    pub fn stop(self) -> Result<Recording> {
        let _ = self.stop_tx.send(());
        self.handle
            .join()
            .map_err(|_| anyhow!("recording thread panicked"))?
    }
}

fn rms(w: &[f32]) -> f32 {
    if w.is_empty() {
        return 0.0;
    }
    (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt()
}

/// Finds where to cut the current piece, from per-frame loudness.
struct Chunker {
    /// Background noise level, tracked so the pause threshold adapts to the room.
    noise_floor: f32,
}

impl Chunker {
    fn new() -> Self {
        Self { noise_floor: 0.01 }
    }

    fn observe(&mut self, frame_rms: f32) {
        if frame_rms < self.noise_floor {
            self.noise_floor = frame_rms.max(0.0005);
        } else {
            // Rise slowly, so speech doesn't drag the floor up.
            self.noise_floor += (frame_rms - self.noise_floor) * 0.002;
        }
    }

    fn quiet(&self) -> f32 {
        (self.noise_floor * 3.0).clamp(0.003, 0.05)
    }

    /// How many frames of the current piece to cut off now, if any.
    fn find_cut(&self, frames: &[f32]) -> Option<usize> {
        let n = frames.len();
        if n >= CHUNK_MIN_FRAMES {
            let quiet = self.quiet();
            if frames[n - PAUSE_FRAMES..].iter().all(|r| *r < quiet) {
                // Cut in the middle of the pause.
                return Some(n - PAUSE_FRAMES / 2);
            }
        }
        if n >= CHUNK_MAX_FRAMES {
            let start = n - FORCED_CUT_WINDOW;
            let (i, _) = frames[start..]
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(b.1))
                .unwrap();
            return Some(start + i + 1);
        }
        None
    }
}

fn record_thread(
    stop_rx: Receiver<()>,
    ready_tx: Sender<Result<()>>,
    on_level: impl Fn(f32),
    on_chunk: Option<OnChunk>,
) -> Result<Recording> {
    let buf: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(48_000 * 30)));
    let setup = (|| -> Result<(cpal::Stream, u32, u16)> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .context("no microphone found")?;
        let supported = device.default_input_config()?;
        let rate = supported.sample_rate().0;
        let channels = supported.channels();
        let config: cpal::StreamConfig = supported.config();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, &config, buf.clone())?,
            SampleFormat::I16 => build::<i16>(&device, &config, buf.clone())?,
            SampleFormat::U16 => build::<u16>(&device, &config, buf.clone())?,
            SampleFormat::I32 => build::<i32>(&device, &config, buf.clone())?,
            other => return Err(anyhow!("unsupported sample format {other:?}")),
        };
        stream.play()?;
        Ok((stream, rate, channels))
    })();

    let (stream, rate, channels) = match setup {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let msg = e.to_string();
            let _ = ready_tx.send(Err(e));
            return Err(anyhow!(msg));
        }
    };

    let channels = channels as usize;
    // Raw (interleaved, device-rate) samples per 50 ms analysis frame.
    let frame_len = (rate as usize / FRAMES_PER_SEC).max(1) * channels;
    let to_recording = |raw: &[f32]| Recording {
        samples: resample(&downmix(raw, channels), rate, TARGET_RATE),
    };

    let mut chunker = Chunker::new();
    // Raw index up to which frames were measured. With chunking, audio already
    // handed to `on_chunk` is removed from `buf`, so the current piece always
    // starts at index 0 and memory stays bounded on long dictations.
    let mut analyzed = 0usize;
    let mut frames: Vec<f32> = Vec::new(); // loudness of each frame in the current piece

    loop {
        match stop_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut b = buf.lock().unwrap();
                while analyzed + frame_len <= b.len() {
                    let r = rms(&b[analyzed..analyzed + frame_len]);
                    chunker.observe(r);
                    frames.push(r);
                    analyzed += frame_len;
                }
                if let Some(last) = frames.last() {
                    on_level((last * 8.0).min(1.0));
                }
                if let Some(cb) = &on_chunk {
                    if let Some(cut) = chunker.find_cut(&frames) {
                        let end = cut * frame_len;
                        let piece: Vec<f32> = b.drain(..end).collect();
                        drop(b);
                        analyzed -= end;
                        frames.drain(..cut);
                        cb(to_recording(&piece));
                    }
                }
            }
        }
    }
    drop(stream);

    let raw = std::mem::take(&mut *buf.lock().unwrap());
    Ok(to_recording(&raw))
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    buf: Arc<Mutex<Vec<f32>>>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mut b = buf.lock().unwrap();
            b.extend(data.iter().map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s)));
        },
        |err| eprintln!("audio stream error: {err}"),
        None,
    )?;
    Ok(stream)
}

fn downmix(raw: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return raw.to_vec();
    }
    raw.chunks(channels)
        .map(|f| f.iter().sum::<f32>() / f.len() as f32)
        .collect()
}

/// Resampler for speech going to Whisper. When downsampling it averages the
/// input samples that fall in each output slot (a box filter), which keeps
/// most aliasing out; when upsampling it interpolates linearly.
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let ratio = from as f64 / to as f64;
    let out_len = (input.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let start = i as f64 * ratio;
            if ratio > 1.0 {
                let a = start as usize;
                let b = (((i + 1) as f64 * ratio) as usize).clamp(a + 1, input.len());
                input[a..b].iter().sum::<f32>() / (b - a) as f32
            } else {
                let idx = start as usize;
                let frac = (start - idx as f64) as f32;
                let a = input[idx];
                let b = *input.get(idx + 1).unwrap_or(&a);
                a + (b - a) * frac
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOUD: f32 = 0.1;
    const QUIET: f32 = 0.001;

    fn settled() -> Chunker {
        let mut c = Chunker::new();
        for _ in 0..40 {
            c.observe(QUIET);
        }
        c
    }

    #[test]
    fn no_cut_before_minimum_length() {
        let c = settled();
        let mut frames = vec![LOUD; CHUNK_MIN_FRAMES - 10];
        frames.extend([QUIET; PAUSE_FRAMES]);
        assert_eq!(c.find_cut(&frames), None);
    }

    #[test]
    fn cuts_in_the_middle_of_a_pause() {
        let c = settled();
        let mut frames = vec![LOUD; CHUNK_MIN_FRAMES];
        frames.extend([QUIET; PAUSE_FRAMES]);
        let n = frames.len();
        assert_eq!(c.find_cut(&frames), Some(n - PAUSE_FRAMES / 2));
    }

    #[test]
    fn no_cut_while_still_talking() {
        let c = settled();
        let frames = vec![LOUD; CHUNK_MIN_FRAMES + 40];
        assert_eq!(c.find_cut(&frames), None);
    }

    #[test]
    fn forced_cut_at_quietest_recent_frame() {
        let c = settled();
        let mut frames = vec![LOUD; CHUNK_MAX_FRAMES];
        let dip = CHUNK_MAX_FRAMES - 10;
        frames[dip] = 0.02; // a short dip, not a full pause
        assert_eq!(c.find_cut(&frames), Some(dip + 1));
    }

    #[test]
    fn pause_threshold_adapts_to_background_noise() {
        // In a noisy room (floor ~0.02), 0.03 counts as a pause.
        let mut c = Chunker::new();
        for _ in 0..40 {
            c.observe(0.02);
        }
        let mut frames = vec![0.2; CHUNK_MIN_FRAMES];
        frames.extend([0.03; PAUSE_FRAMES]);
        assert!(c.find_cut(&frames).is_some());
    }

    #[test]
    fn silence_is_not_speech() {
        assert!(!Recording { samples: vec![0.0005; 16_000] }.has_speech());
        let mut s = vec![0.0; 16_000];
        s[8000..8800].iter_mut().enumerate().for_each(|(i, v)| *v = if i % 2 == 0 { 0.2 } else { -0.2 });
        assert!(Recording { samples: s }.has_speech());
    }
}
