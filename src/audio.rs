use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

use crate::device::recognized_default_headphone;
use crate::pan::{render_stereo, resample_linear, PanSettings};

#[derive(Debug, Clone)]
pub struct AudioClip {
    pub sample_rate: u32,
    pub mono: Vec<f32>,
}

impl AudioClip {
    /// Extract a PCM segment starting at `start_frames` with `frames` length,
    /// preserving the original sample rate. The caller must ensure the range is
    /// inside the source; this is clamped defensively but never extends it.
    pub fn segment(&self, start_frames: usize, frames: usize) -> AudioClip {
        let start = start_frames.min(self.mono.len());
        let end = (start + frames).min(self.mono.len());
        AudioClip {
            sample_rate: self.sample_rate,
            mono: self.mono[start..end].to_vec(),
        }
    }
}

pub fn load_wav(path: impl AsRef<Path>) -> Result<AudioClip> {
    let path = path.as_ref();
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("could not open WAV file: {}", path.display()))?;
    let spec = reader.spec();
    if spec.channels == 0 {
        bail!("WAV file has zero channels");
    }
    if spec.sample_rate == 0 {
        bail!("WAV file has an invalid sample rate");
    }

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .map(|sample| sample.map_err(anyhow::Error::from))
            .collect::<Result<Vec<_>>>()?,
        hound::SampleFormat::Int => {
            let scale = 2_f32.powi(spec.bits_per_sample as i32 - 1);
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / scale)
                        .map_err(anyhow::Error::from)
                })
                .collect::<Result<Vec<_>>>()?
        }
    };

    let channels = spec.channels as usize;
    if !samples.len().is_multiple_of(channels) {
        bail!("WAV sample count is not aligned to its channel count");
    }
    let mono = if channels == 1 {
        samples
    } else {
        samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
            .collect()
    };

    if mono.is_empty() {
        bail!("WAV file contains no audio samples");
    }

    Ok(AudioClip {
        sample_rate: spec.sample_rate,
        mono,
    })
}

pub fn render_to_wav(
    clip: &AudioClip,
    output: impl AsRef<Path>,
    settings: PanSettings,
) -> Result<()> {
    settings.validate()?;
    let frames = render_stereo(&clip.mono, clip.sample_rate, settings);
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: clip.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(output.as_ref(), spec)
        .with_context(|| format!("could not create {}", output.as_ref().display()))?;

    for [left, right] in frames {
        writer.write_sample(float_to_i16(left))?;
        writer.write_sample(float_to_i16(right))?;
    }
    writer.finalize()?;
    Ok(())
}

fn float_to_i16(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
}

/// Play `clip` once through the current default output, provided it is positively
/// identified as headphones/headset. `stop` is the process-wide shared stop flag:
/// the caller registers the Ctrl+C handler once at startup and passes the same
/// flag to every event. This function never installs a handler itself and never
/// blocks on a device that is removed mid-playback.
///
/// A failed or interrupted playback attempt returns `Err`, which the continuous
/// scheduler treats as "return to device monitoring" rather than crashing.
pub fn play_on_recognized_headphones_until(
    clip: &AudioClip,
    settings: PanSettings,
    stop: &AtomicBool,
) -> Result<()> {
    settings.validate()?;
    if clip.mono.is_empty() {
        bail!("clip contains no audio samples");
    }
    let (device, name, kind) = recognized_default_headphone()?;
    let supported = device
        .default_output_config()
        .context("could not read default output configuration")?;
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    if channels < 2 {
        bail!("recognized output has only {channels} channel(s); stereo output is required");
    }

    let output_rate = config.sample_rate;
    let resampled = resample_linear(&clip.mono, clip.sample_rate, output_rate);
    let frames = render_stereo(&resampled, output_rate, settings);
    println!("Output: {name} [{kind}]");
    println!(
        "Format: {:?}, {} channels, {} Hz",
        supported.sample_format(),
        channels,
        output_rate
    );
    println!("Playing {:.2} s", frames.len() as f64 / output_rate as f64);

    match supported.sample_format() {
        SampleFormat::F32 => run_output::<f32>(&device, &config, channels, frames, stop),
        SampleFormat::I16 => run_output::<i16>(&device, &config, channels, frames, stop),
        SampleFormat::U16 => run_output::<u16>(&device, &config, channels, frames, stop),
        format => bail!("unsupported output sample format: {format:?}"),
    }
}

fn run_output<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    frames: Vec<[f32; 2]>,
    stop: &AtomicBool,
) -> Result<()>
where
    T: SizedSample + FromSample<f32>,
{
    let total_frames = frames.len();
    let cursor = Arc::new(AtomicUsize::new(0));
    let callback_cursor = Arc::clone(&cursor);
    let callback_frames = frames;
    let failed = Arc::new(AtomicBool::new(false));
    let callback_failed = Arc::clone(&failed);
    let error_callback = move |error| {
        eprintln!("Audio stream error: {error}");
        callback_failed.store(true, Ordering::Relaxed);
    };

    let stream = device.build_output_stream(
        *config,
        move |output: &mut [T], _| {
            for output_frame in output.chunks_mut(channels) {
                let index = callback_cursor.fetch_add(1, Ordering::Relaxed);
                if let Some([left, right]) = callback_frames.get(index).copied() {
                    if let Some(channel) = output_frame.get_mut(0) {
                        *channel = T::from_sample(left);
                    }
                    if let Some(channel) = output_frame.get_mut(1) {
                        *channel = T::from_sample(right);
                    }
                    for channel in output_frame.iter_mut().skip(2) {
                        *channel = T::from_sample(0.0);
                    }
                } else {
                    for channel in output_frame {
                        *channel = T::from_sample(0.0);
                    }
                }
            }
        },
        error_callback,
        None,
    )?;

    stream.play()?;
    while cursor.load(Ordering::Relaxed) < total_frames
        && !stop.load(Ordering::Relaxed)
        && !failed.load(Ordering::Relaxed)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let interrupted = stop.load(Ordering::Relaxed);
    let stream_failed = failed.load(Ordering::Relaxed);
    let _ = stream.pause();
    if interrupted {
        bail!("playback interrupted by Ctrl+C");
    }
    if stream_failed {
        bail!("output stream failed before playback completed");
    }
    Ok(())
}
