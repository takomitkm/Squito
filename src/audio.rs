use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

/// Exact number of frames spanned by `ms` at `sample_rate`, before rounding.
///
/// The arithmetic is done in `u128` so that an out-of-range request is rejected by
/// validation instead of overflowing.
fn ms_frames_exact(ms: u64, sample_rate: u32) -> u128 {
    u128::from(ms) * u128::from(sample_rate)
}

/// Whole frames spanned by `ms` at `sample_rate`, rounded down.
pub fn ms_to_frames_floor(ms: u64, sample_rate: u32) -> u128 {
    ms_frames_exact(ms, sample_rate) / 1000
}

/// Whole frames spanned by `ms` at `sample_rate`, rounded up.
pub fn ms_to_frames_ceil(ms: u64, sample_rate: u32) -> u128 {
    ms_frames_exact(ms, sample_rate).div_ceil(1000)
}

/// Length of `frames` at `sample_rate` in whole milliseconds, rounded to nearest.
///
/// Rounding rather than truncating keeps a frame count that represents exactly `ms`
/// milliseconds from being reported as `ms - 1` when the sample rate does not divide
/// 1000 (for example 44.1 kHz).
pub fn frames_to_ms(frames: usize, sample_rate: u32) -> u64 {
    let rate = u128::from(sample_rate);
    if rate == 0 {
        return 0;
    }
    let ms = (frames as u128 * 1000 + rate / 2) / rate;
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Load a WAV file as mono PCM, keeping the recorded sample rate.
///
/// A multi-channel source is downmixed by averaging the channels of every frame, so
/// the frame count and frame boundaries of the source are preserved while any stereo
/// movement the recording contains is collapsed into the mono signal. Panning is then
/// applied exactly once, by the mono-to-stereo renderer, and never stacks on top of
/// the source's own stereo image.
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

/// Where a one-shot playback was rendered and how it ended.
#[derive(Debug, Clone)]
pub struct PlaybackReport {
    pub endpoint_name: String,
    pub endpoint_type: String,
    pub sample_format: SampleFormat,
    pub channels: usize,
    pub sample_rate: u32,
    /// Stereo frames handed to the output stream.
    pub frames: usize,
    pub end: PlaybackEnd,
}

/// How a one-shot playback ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackEnd {
    /// The whole clip was handed to the output stream.
    Completed,
    /// The shared stop flag was raised before the clip finished.
    Interrupted,
}

/// Play `clip` once through the current default output, provided it is positively
/// identified as headphones/headset. `stop` is the process-wide shared stop flag:
/// the caller registers the Ctrl+C handler once at startup and passes the same
/// flag to every event. This function never installs a handler itself and never
/// blocks on a device that is removed mid-playback.
///
/// The stream is opened on the endpoint that was classified and stays on it; it does
/// not follow the default-output role to another endpoint. Nothing is printed: the
/// caller decides how to present the returned report.
///
/// A failed playback attempt returns `Err`, which the continuous scheduler treats as
/// "return to device monitoring" rather than crashing.
pub fn play_on_recognized_headphones_until(
    clip: &AudioClip,
    settings: PanSettings,
    stop: &AtomicBool,
) -> Result<PlaybackReport> {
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
    let sample_format = supported.sample_format();
    let frame_count = frames.len();

    let end = match sample_format {
        SampleFormat::F32 => run_output::<f32>(&device, &config, channels, frames, stop)?,
        SampleFormat::I16 => run_output::<i16>(&device, &config, channels, frames, stop)?,
        SampleFormat::U16 => run_output::<u16>(&device, &config, channels, frames, stop)?,
        format => bail!("unsupported output sample format: {format:?}"),
    };

    Ok(PlaybackReport {
        endpoint_name: name,
        endpoint_type: kind,
        sample_format,
        channels,
        sample_rate: output_rate,
        frames: frame_count,
        end,
    })
}

/// How often playback observes the stream position, the stop flag and stream errors.
const WAIT_SLICE: Duration = Duration::from_millis(10);

/// An open output stream that owns one rendered clip.
///
/// The playback lifecycle is explicit and separate from signal handling:
/// [`ClipStream::open`] creates the stream, [`ClipStream::play_to_end`] performs the
/// single playback, and dropping the value terminates the stream.
struct ClipStream {
    stream: cpal::Stream,
    cursor: Arc<AtomicUsize>,
    total_frames: usize,
    /// Device sample rate, used to time the final drain.
    sample_rate: u32,
    failure: Arc<Mutex<Option<cpal::Error>>>,
}

impl ClipStream {
    /// Create the output stream for `frames`. The stream is not started yet.
    fn open<T>(
        device: &cpal::Device,
        config: &StreamConfig,
        channels: usize,
        frames: Vec<[f32; 2]>,
    ) -> Result<Self>
    where
        T: SizedSample + FromSample<f32>,
    {
        let total_frames = frames.len();
        let cursor = Arc::new(AtomicUsize::new(0));
        let callback_cursor = Arc::clone(&cursor);
        let callback_frames = frames;
        let failure = Arc::new(Mutex::new(None));
        let callback_failure = Arc::clone(&failure);
        let error_callback = move |error: cpal::Error| {
            // Keep the first error: it is the one that explains why playback stopped.
            if let Ok(mut slot) = callback_failure.lock() {
                slot.get_or_insert(error);
            }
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
        Ok(Self {
            stream,
            cursor,
            total_frames,
            sample_rate: config.sample_rate,
            failure,
        })
    }

    /// The first error reported by the output stream, if any.
    fn failure(&self) -> Option<cpal::Error> {
        self.failure.lock().ok()?.clone()
    }

    /// Play the clip once. Returns once every frame has been submitted, the shared
    /// stop flag is raised, or the stream reports an error.
    fn play_to_end(&self, stop: &AtomicBool) -> Result<PlaybackEnd> {
        self.stream.play()?;
        while self.cursor.load(Ordering::Relaxed) < self.total_frames
            && !stop.load(Ordering::Relaxed)
            && self.failure().is_none()
        {
            std::thread::sleep(WAIT_SLICE);
        }

        if self.cursor.load(Ordering::Relaxed) < self.total_frames {
            // A stop request wins over a stream error that arrived at the same time:
            // Ctrl+C is a normal stop, not a playback failure.
            if stop.load(Ordering::Relaxed) {
                return Ok(PlaybackEnd::Interrupted);
            }
            let detail = self
                .failure()
                .map(|error| format!(": {error}"))
                .unwrap_or_default();
            bail!("output stream failed before playback completed{detail}");
        }

        // The last frames are still queued in the endpoint buffer. Keep the stream
        // running briefly so the fade-out is played rather than cut off, but stop
        // waiting as soon as Ctrl+C is pressed.
        let drain = drain_time(&self.stream, self.sample_rate);
        let mut drained = Duration::ZERO;
        while drained < drain && !stop.load(Ordering::Relaxed) {
            let step = WAIT_SLICE.min(drain - drained);
            std::thread::sleep(step);
            drained += step;
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(PlaybackEnd::Interrupted);
        }
        Ok(PlaybackEnd::Completed)
    }
}

impl Drop for ClipStream {
    fn drop(&mut self) {
        // Stop the device promptly; the CPAL stream is torn down right after this. A
        // stream whose device is gone already rejects commands.
        let _ = self.stream.pause();
    }
}

/// Time to keep the stream running after the last frame was submitted.
///
/// Two stream periods cover the endpoint buffer being refilled one last time; the
/// fallback and the ceiling keep an unusual report from stalling or cutting playback.
fn drain_time(stream: &cpal::Stream, sample_rate: u32) -> Duration {
    const MARGIN: Duration = Duration::from_millis(20);
    const FALLBACK: Duration = Duration::from_millis(60);
    const MAX: Duration = Duration::from_millis(300);

    let two_periods = match stream.buffer_size() {
        Ok(period) if sample_rate > 0 => Some(Duration::from_secs_f64(
            2.0 * f64::from(period) / f64::from(sample_rate),
        )),
        _ => None,
    };
    (two_periods.unwrap_or(FALLBACK) + MARGIN).min(MAX)
}

fn run_output<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    frames: Vec<[f32; 2]>,
    stop: &AtomicBool,
) -> Result<PlaybackEnd>
where
    T: SizedSample + FromSample<f32>,
{
    let playback = ClipStream::open::<T>(device, config, channels, frames)?;
    playback.play_to_end(stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rates that divide 1000 evenly, rates that do not, and one absurd rate.
    const RATES: [u32; 10] = [
        1_700, 8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 44_101, 48_000, 192_000,
    ];

    #[test]
    fn exact_frame_counts_convert_exactly() {
        assert_eq!(frames_to_ms(22_050, 44_100), 500);
        assert_eq!(frames_to_ms(79_380, 44_100), 1_800);
        assert_eq!(frames_to_ms(48_000, 48_000), 1_000);
        assert_eq!(frames_to_ms(24_000, 48_000), 500);
        assert_eq!(frames_to_ms(0, 48_000), 0);
        assert_eq!(frames_to_ms(1_000, 0), 0);
    }

    #[test]
    fn rounded_up_frame_counts_are_never_shorter_than_requested() {
        for rate in RATES {
            for ms in [1_u64, 2, 7, 250, 499, 500, 501, 999, 1_000, 1_800, 4_321] {
                let ceil = ms_to_frames_ceil(ms, rate);
                let floor = ms_to_frames_floor(ms, rate);
                assert!(ceil >= floor, "{ms} ms at {rate} Hz: {floor} > {ceil}");
                assert!(ceil - floor <= 1, "{ms} ms at {rate} Hz: {floor}..{ceil}");
                assert!(
                    frames_to_ms(ceil as usize, rate) >= ms,
                    "{ms} ms at {rate} Hz: {ceil} frames round down too far"
                );
                assert!(
                    frames_to_ms(floor as usize, rate) <= ms,
                    "{ms} ms at {rate} Hz: {floor} frames round up too far"
                );
            }
        }
    }

    #[test]
    fn rounding_keeps_a_truncated_millisecond_from_falling_below_its_length() {
        // 500 ms at 11 025 Hz is 5512.5 frames. Truncating the frame count and then
        // the millisecond value reported 499 ms for a 500 ms request.
        assert_eq!(ms_to_frames_floor(500, 11_025), 5_512);
        assert_eq!(ms_to_frames_ceil(500, 11_025), 5_513);
        assert_eq!(frames_to_ms(5_512, 11_025), 500);
        assert_eq!(frames_to_ms(5_513, 11_025), 500);
    }

    #[test]
    fn frame_math_does_not_overflow_for_absurd_requests() {
        // The caller must be able to compare this against a source length and reject
        // it; a wrapped value would look small and valid.
        assert!(ms_to_frames_floor(u64::MAX, 192_000) > usize::MAX as u128);
    }
}
