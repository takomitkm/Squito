use anyhow::{bail, Result};

#[derive(Debug, Clone, Copy)]
pub struct PanSettings {
    pub pan_start: f32,
    pub pan_end: f32,
    pub volume: f32,
    pub fade_ms: u32,
}

impl PanSettings {
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [("pan_start", self.pan_start), ("pan_end", self.pan_end)] {
            if !value.is_finite() || !(-1.0..=1.0).contains(&value) {
                bail!("{name} must be between -1.0 and 1.0");
            }
        }
        if !self.volume.is_finite() || !(0.0..=0.20).contains(&self.volume) {
            bail!("volume must be between 0.0 and 0.20");
        }
        if self.fade_ms > 250 {
            bail!("fade_ms must not exceed 250 ms");
        }
        Ok(())
    }
}

/// Equal-power stereo panning. -1 = hard left, 0 = center, +1 = hard right.
pub fn equal_power_gains(pan: f32) -> (f32, f32) {
    let pan = pan.clamp(-1.0, 1.0);
    let angle = (pan + 1.0) * std::f32::consts::FRAC_PI_4;
    (angle.cos(), angle.sin())
}

pub fn pan_at_frame(frame: usize, total_frames: usize, start: f32, end: f32) -> f32 {
    if total_frames <= 1 {
        return end.clamp(-1.0, 1.0);
    }
    let t = frame as f32 / (total_frames - 1) as f32;
    (start + (end - start) * t).clamp(-1.0, 1.0)
}

/// Render mono PCM into stereo interleaved frames. This function is deterministic
/// and does not open an audio device, so it can be tested in CI without hardware.
pub fn render_stereo(samples: &[f32], sample_rate: u32, settings: PanSettings) -> Vec<[f32; 2]> {
    if samples.is_empty() {
        return Vec::new();
    }

    let fade_frames = ((sample_rate as u64 * settings.fade_ms as u64) / 1000) as usize;
    let last = samples.len().saturating_sub(1);

    samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let pan = pan_at_frame(index, samples.len(), settings.pan_start, settings.pan_end);
            let (left_gain, right_gain) = equal_power_gains(pan);

            let mut envelope = 1.0_f32;
            if fade_frames > 0 {
                let fade_in = (index as f32 / fade_frames as f32).min(1.0);
                let remaining = last.saturating_sub(index);
                let fade_out = (remaining as f32 / fade_frames as f32).min(1.0);
                envelope = fade_in.min(fade_out);
            }

            let value = sample.clamp(-1.0, 1.0) * settings.volume * envelope;
            [
                (value * left_gain).clamp(-1.0, 1.0),
                (value * right_gain).clamp(-1.0, 1.0),
            ]
        })
        .collect()
}

/// Linear resampling used when the source WAV rate differs from the output device rate.
pub fn resample_linear(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    if input.is_empty() || source_rate == 0 || target_rate == 0 {
        return Vec::new();
    }
    if source_rate == target_rate {
        return input.to_vec();
    }

    let output_len =
        ((input.len() as u64 * target_rate as u64) / source_rate as u64).max(1) as usize;
    let ratio = source_rate as f64 / target_rate as f64;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * ratio;
            let left = position.floor() as usize;
            let right = (left + 1).min(input.len() - 1);
            let fraction = (position - left as f64) as f32;
            let a = input[left.min(input.len() - 1)];
            let b = input[right];
            a + (b - a) * fraction
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(start: f32, end: f32) -> PanSettings {
        PanSettings {
            pan_start: start,
            pan_end: end,
            volume: 0.1,
            fade_ms: 0,
        }
    }

    #[test]
    fn hard_left_is_left_only() {
        let (left, right) = equal_power_gains(-1.0);
        assert!((left - 1.0).abs() < 1e-6);
        assert!(right.abs() < 1e-6);
    }

    #[test]
    fn hard_right_is_right_only() {
        let (left, right) = equal_power_gains(1.0);
        assert!(left.abs() < 1e-6);
        assert!((right - 1.0).abs() < 1e-6);
    }

    #[test]
    fn center_is_equal_power() {
        let (left, right) = equal_power_gains(0.0);
        assert!((left - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((right - left).abs() < 1e-6);
    }

    #[test]
    fn sweep_interpolates_endpoints_and_midpoint() {
        assert_eq!(pan_at_frame(0, 101, -1.0, 1.0), -1.0);
        assert!(pan_at_frame(50, 101, -1.0, 1.0).abs() < 1e-6);
        assert_eq!(pan_at_frame(100, 101, -1.0, 1.0), 1.0);
    }

    #[test]
    fn renderer_keeps_left_and_right_channels_independent() {
        let source = vec![0.5; 16];
        let left = render_stereo(&source, 48_000, settings(-1.0, -1.0));
        assert!(left.iter().all(|frame| frame[1].abs() < 1e-7));
        assert!(left.iter().any(|frame| frame[0] > 0.0));

        let right = render_stereo(&source, 48_000, settings(1.0, 1.0));
        assert!(right.iter().all(|frame| frame[0].abs() < 1e-7));
        assert!(right.iter().any(|frame| frame[1] > 0.0));
    }

    #[test]
    fn renderer_produces_equal_channels_at_center() {
        let source = vec![0.5; 32];
        let center = render_stereo(&source, 48_000, settings(0.0, 0.0));
        assert!(center
            .iter()
            .all(|frame| (frame[0] - frame[1]).abs() < 1e-7));
    }

    #[test]
    fn resampler_preserves_duration_approximately() {
        let source = vec![0.0; 44_100];
        let result = resample_linear(&source, 44_100, 48_000);
        assert_eq!(result.len(), 48_000);
    }
}
