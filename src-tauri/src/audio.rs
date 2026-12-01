//! Microphone capture with cpal. The cpal stream is not `Send` on every
//! platform, so it lives on its own thread for the length of a recording.

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const TARGET_RATE: u32 = 16_000;

pub struct Recording {
    /// Mono samples at 16 kHz.
    pub samples: Vec<f32>,
}

impl Recording {
    pub fn seconds(&self) -> f32 {
        self.samples.len() as f32 / TARGET_RATE as f32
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

pub struct Recorder {
    stop_tx: Sender<()>,
    handle: JoinHandle<Result<Recording>>,
}

impl Recorder {
    /// Starts recording from the default input device. `on_level` gets a 0..1
    /// loudness value about 20 times a second, for the pill's meter.
    pub fn start(on_level: impl Fn(f32) + Send + 'static) -> Result<Self> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let handle = std::thread::spawn(move || record_thread(stop_rx, ready_tx, on_level));
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self { stop_tx, handle }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("microphone did not start")),
        }
    }

    pub fn stop(self) -> Result<Recording> {
        let _ = self.stop_tx.send(());
        self.handle
            .join()
            .map_err(|_| anyhow!("recording thread panicked"))?
    }
}

fn record_thread(
    stop_rx: Receiver<()>,
    ready_tx: Sender<Result<()>>,
    on_level: impl Fn(f32),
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

    // Report loudness until told to stop.
    let window = (rate as usize / 20) * channels as usize;
    loop {
        match stop_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let b = buf.lock().unwrap();
                let tail = &b[b.len().saturating_sub(window)..];
                if !tail.is_empty() {
                    let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
                    on_level((rms * 8.0).min(1.0));
                }
            }
        }
    }
    drop(stream);

    let raw = std::mem::take(&mut *buf.lock().unwrap());
    let mono = downmix(&raw, channels as usize);
    Ok(Recording {
        samples: resample(&mono, rate, TARGET_RATE),
    })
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
