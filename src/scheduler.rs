//! Continuous randomized scheduler.
//!
//! The scheduling logic in this module is deliberately split so that the
//! planning/state-machine portion is pure and independent of real audio
//! hardware. `EventPlanner`, `PanPattern`, `SchedulerState` and `Rng` have no
//! CPAL dependency and can be exercised deterministically by unit tests and by
//! the `simulate` command. Only [`run`] touches devices and audio streams.
//!
//! Timing is monotonic: the scheduler never reads the wall clock. The runtime
//! loop measures elapsed time with [`std::time::Instant`] and feeds it to
//! [`SchedulerState::advance`], which counts down a [`Duration`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::Serialize;

use crate::audio::{self, AudioClip};
use crate::device;
use crate::pan::PanSettings;

/// Deterministic seed used by the `simulate` command when the user does not
/// supply one, so that CI reports are reproducible across runs.
pub const DEFAULT_SIMULATION_SEED: u64 = 0x5EED_C0FF_EE;

/// Number of candidate source offsets examined when preferring energetic
/// sections of the recording.
const SEGMENT_CANDIDATES: usize = 64;

/// A candidate clip must reach this fraction of the average segment energy to
/// be accepted immediately. Lower-energy candidates are rejected so the
/// scheduler does not randomly select silence.
const ENERGY_FLOOR: f64 = 0.5;

/// Maximum master amplitude, matching the existing panning ceiling.
pub const MAX_VOLUME: f32 = 0.20;

/// Configuration for the continuous scheduler and the simulation harness.
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulerConfig {
    /// Minimum wait between events (after the previous event completes).
    pub min_interval: Duration,
    /// Maximum wait between events.
    pub max_interval: Duration,
    /// Minimum clip length in milliseconds.
    pub min_clip_ms: u64,
    /// Maximum clip length in milliseconds.
    pub max_clip_ms: u64,
    /// Device polling interval in milliseconds.
    pub poll_ms: u64,
    /// Master amplitude, ceiling [`MAX_VOLUME`].
    pub volume: f32,
    /// Fade-in/fade-out duration in milliseconds (capped at 250).
    pub fade_ms: u64,
}

impl SchedulerConfig {
    /// Validate configuration ranges. Invalid values are rejected rather than
    /// silently clamped.
    pub fn validate(&self) -> Result<()> {
        if self.min_interval.is_zero() {
            bail!("min-interval must be at least 1 second");
        }
        if self.max_interval < self.min_interval {
            bail!("max-interval must be greater than or equal to min-interval");
        }
        if self.min_clip_ms == 0 {
            bail!("min-clip-ms must be at least 1");
        }
        if self.max_clip_ms < self.min_clip_ms {
            bail!("max-clip-ms must be greater than or equal to min-clip-ms");
        }
        if self.poll_ms == 0 {
            bail!("poll-ms must be at least 1");
        }
        if self.poll_ms > 60_000 {
            bail!("poll-ms must not exceed 60000");
        }
        if !self.volume.is_finite() || !(0.0..=MAX_VOLUME).contains(&self.volume) {
            bail!("volume must be between 0.0 and {MAX_VOLUME}");
        }
        if self.fade_ms > 250 {
            bail!("fade-ms must not exceed 250");
        }
        Ok(())
    }
}

/// Ensure the configured maximum clip fits inside the source recording, so the
/// planner can always produce a valid event plan. This rejects a configuration
/// that cannot be satisfied instead of silently clamping it.
pub fn validate_clip_range(
    config: &SchedulerConfig,
    sample_rate: u32,
    source_len: usize,
) -> Result<()> {
    let max_frames = (config.max_clip_ms as u64 * sample_rate as u64) / 1000;
    if max_frames as usize > source_len {
        bail!(
            "configured max clip ({} ms) is longer than the source recording ({} frames at {} Hz)",
            config.max_clip_ms,
            source_len,
            sample_rate
        );
    }
    Ok(())
}

/// Deterministic splitmix64 PRNG. Seeding with the same value reproduces the
/// same sequence, which the scheduler tests and the `simulate` harness rely on.
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0, 1)` with 53 bits of precision.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform integer in `[lo, hi]` inclusive.
    pub fn range_inclusive(&mut self, lo: u64, hi: u64) -> u64 {
        debug_assert!(lo <= hi, "range_inclusive requires lo <= hi");
        if lo == hi {
            return lo;
        }
        let span = hi - lo + 1;
        lo + (self.next_u64() % span)
    }

    /// Uniform float in `[lo, hi)`.
    pub fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

/// Supported stereo movement patterns for a single event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanPattern {
    StaticLeft,
    StaticRight,
    LeftToRight,
    RightToLeft,
    CenterJitter,
}

impl PanPattern {
    /// Choose a uniformly random pattern.
    pub fn random(rng: &mut Rng) -> Self {
        match rng.range_inclusive(0, 4) {
            0 => PanPattern::StaticLeft,
            1 => PanPattern::StaticRight,
            2 => PanPattern::LeftToRight,
            3 => PanPattern::RightToLeft,
            _ => PanPattern::CenterJitter,
        }
    }

    /// Return the `(start_pan, end_pan)` trajectory for this pattern. All values
    /// are within `[-1, 1]`; `CenterJitter` stays close to the center.
    pub fn trajectory(&self, rng: &mut Rng) -> (f32, f32) {
        match self {
            PanPattern::StaticLeft => (-1.0, -1.0),
            PanPattern::StaticRight => (1.0, 1.0),
            PanPattern::LeftToRight => (-1.0, 1.0),
            PanPattern::RightToLeft => (1.0, -1.0),
            PanPattern::CenterJitter => {
                let start = rng.range_f64(-0.3, 0.3) as f32;
                let end = rng.range_f64(-0.3, 0.3) as f32;
                (start, end)
            }
        }
    }

    /// Human-readable label used in console output and the simulation report.
    pub fn label(&self) -> &'static str {
        match self {
            PanPattern::StaticLeft => "static-left",
            PanPattern::StaticRight => "static-right",
            PanPattern::LeftToRight => "left-to-right",
            PanPattern::RightToLeft => "right-to-left",
            PanPattern::CenterJitter => "center-jitter",
        }
    }
}

/// A single randomized event: which part of the source to play, for how long,
/// and which stereo trajectory to apply.
#[derive(Debug, Clone, Copy)]
pub struct EventPlan {
    pub source_offset_frames: usize,
    pub clip_frames: usize,
    pub pan: (f32, f32),
    pub pattern: PanPattern,
}

/// Plans randomized events. Holds an energy profile of the source so it can
/// prefer loud sections over silence; it never mutates the source clip.
pub struct EventPlanner {
    config: SchedulerConfig,
    sample_rate: u32,
    source_len: usize,
    /// Prefix sums of squared samples: `energy_prefix[i]` is the total energy of
    /// `samples[0..i]`, so `energy_prefix[j] - energy_prefix[i]` is the energy of
    /// `samples[i..j]` in O(1).
    energy_prefix: Vec<f64>,
    rng: Rng,
}

impl EventPlanner {
    pub fn new(config: SchedulerConfig, clip: &AudioClip, rng: Rng) -> Self {
        let mut energy_prefix = Vec::with_capacity(clip.mono.len() + 1);
        energy_prefix.push(0.0);
        let mut acc = 0.0_f64;
        for &sample in &clip.mono {
            acc += (sample as f64) * (sample as f64);
            energy_prefix.push(acc);
        }
        Self {
            config,
            sample_rate: clip.sample_rate,
            source_len: clip.mono.len(),
            energy_prefix,
            rng,
        }
    }

    pub fn config(&self) -> &SchedulerConfig {
        &self.config
    }

    /// A fresh random wait between events, in `[min_interval, max_interval]`.
    pub fn random_interval(&mut self) -> Duration {
        let min_ms = self.config.min_interval.as_millis() as u64;
        let max_ms = self.config.max_interval.as_millis() as u64;
        Duration::from_millis(self.rng.range_inclusive(min_ms, max_ms))
    }

    fn clip_frames_range(&self) -> (usize, usize) {
        let min_frames = (self.config.min_clip_ms as u64 * self.sample_rate as u64 / 1000) as usize;
        let max_frames = (self.config.max_clip_ms as u64 * self.sample_rate as u64 / 1000) as usize;
        let max_frames = max_frames.min(self.source_len).max(1);
        let min_frames = min_frames.min(max_frames).max(1);
        (min_frames, max_frames)
    }

    fn segment_energy(&self, start: usize, frames: usize) -> f64 {
        let end = (start + frames).min(self.source_len);
        self.energy_prefix[end] - self.energy_prefix[start]
    }

    /// Choose a source offset for a clip of `clip_frames`, preferring offsets
    /// whose segment carries sufficient energy. Falls back to the most energetic
    /// candidate examined when none clears the floor (e.g. a fully silent source).
    fn pick_source_offset(&mut self, clip_frames: usize) -> Option<usize> {
        if clip_frames == 0 || clip_frames > self.source_len {
            return None;
        }
        let valid_starts = self.source_len - clip_frames + 1;
        let total_energy = self.energy_prefix[self.source_len];
        // Average energy of a sliding window of exactly `clip_frames` frames.
        // Multiplying by `clip_frames` matters: dividing the total energy by the
        // count of valid starts alone would understate the floor by that factor
        // and accept near-silent segments.
        let avg_energy = total_energy * clip_frames as f64 / valid_starts as f64;

        let mut best = 0usize;
        let mut best_energy = f64::NEG_INFINITY;
        for _ in 0..SEGMENT_CANDIDATES {
            let start = self.rng.range_inclusive(0, valid_starts as u64 - 1) as usize;
            let energy = self.segment_energy(start, clip_frames);
            if energy > 0.0 && energy >= avg_energy * ENERGY_FLOOR {
                return Some(start);
            }
            if energy > best_energy {
                best_energy = energy;
                best = start;
            }
        }
        Some(best)
    }

    /// Generate an independent randomized event plan. Returns `None` only when
    /// the source cannot hold even the minimum clip.
    pub fn plan_event(&mut self) -> Option<EventPlan> {
        if self.source_len == 0 {
            return None;
        }
        let (min_frames, max_frames) = self.clip_frames_range();
        if min_frames > self.source_len {
            return None;
        }
        let clip_frames =
            self.rng
                .range_inclusive(min_frames as u64, max_frames as u64) as usize;
        let source_offset_frames = self.pick_source_offset(clip_frames)?;
        let pattern = PanPattern::random(&mut self.rng);
        let pan = pattern.trajectory(&mut self.rng);
        Some(EventPlan {
            source_offset_frames,
            clip_frames,
            pan,
            pattern,
        })
    }
}

/// Whether the scheduler currently has an event scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No recognized headphone endpoint; nothing is scheduled.
    Disabled,
    /// A recognized headphone is the default output and an event is scheduled.
    Scheduled,
}

/// Result of re-evaluating device eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAction {
    None,
    /// The default output became a recognized headphone and an event was scheduled.
    Scheduled,
    /// The default output is no longer a recognized headphone; the pending event was cancelled.
    Cancelled,
}

/// Result of advancing the countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeAction {
    None,
    /// The scheduled event's countdown reached zero; it is time to play.
    Fire,
}

/// Pure, hardware-independent device-eligibility state machine.
///
/// Countdowns are expressed as a monotonic [`Duration`] remaining time, so the
/// state machine can be driven deterministically in tests without a clock.
#[derive(Debug, Clone, Copy)]
pub struct SchedulerState {
    phase: Phase,
    remaining: Duration,
}

impl SchedulerState {
    pub fn new() -> Self {
        Self {
            phase: Phase::Disabled,
            remaining: Duration::ZERO,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn remaining(&self) -> Duration {
        self.remaining
    }

    /// Re-evaluate device eligibility. When a headphone appears a fresh interval
    /// is scheduled; when it disappears a pending event is cancelled. Reconnects
    /// always start a fresh interval and never fire immediately.
    pub fn on_endpoint_change(&mut self, eligible: bool, interval: Duration) -> DeviceAction {
        match (self.phase, eligible) {
            (Phase::Scheduled, false) => {
                self.phase = Phase::Disabled;
                self.remaining = Duration::ZERO;
                DeviceAction::Cancelled
            }
            (Phase::Disabled, true) => {
                self.phase = Phase::Scheduled;
                self.remaining = interval;
                DeviceAction::Scheduled
            }
            _ => DeviceAction::None,
        }
    }

    /// Advance the countdown by `dt`. Returns [`TimeAction::Fire`] when the
    /// scheduled event is due. While `dt` is shorter than the remaining time the
    /// countdown is simply reduced. A countdown that already fired (remaining
    /// zero) stays quiet until re-armed by [`on_event_completed`], so a single
    /// event never fires more than once.
    pub fn advance(&mut self, dt: Duration) -> TimeAction {
        if self.phase != Phase::Scheduled {
            return TimeAction::None;
        }
        if self.remaining.is_zero() {
            // Spent countdown awaiting re-arm; it is not due again.
            return TimeAction::None;
        }
        if dt >= self.remaining {
            self.remaining = Duration::ZERO;
            TimeAction::Fire
        } else {
            self.remaining -= dt;
            TimeAction::None
        }
    }

    /// Re-arm the countdown with a fresh interval after a completed event.
    /// Callers must only invoke this while the endpoint is still eligible.
    pub fn on_event_completed(&mut self, interval: Duration) {
        if self.phase == Phase::Scheduled {
            self.remaining = interval;
        }
    }
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self::new()
    }
}

/// Numeric summary (min/max/mean/count) for a series of values.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Stats {
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub count: u64,
}

/// Distribution of chosen source offsets.
#[derive(Debug, Clone, Serialize)]
pub struct OffsetStats {
    pub min: usize,
    pub max: usize,
    pub mean: f64,
    pub bucket_count: usize,
    pub bucket_width_frames: usize,
    pub histogram: Vec<u64>,
}

/// Counts of each generated panning pattern.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct PatternCounts {
    pub static_left: u64,
    pub static_right: u64,
    pub left_to_right: u64,
    pub right_to_left: u64,
    pub center_jitter: u64,
}

impl PatternCounts {
    fn record(&mut self, pattern: PanPattern) {
        match pattern {
            PanPattern::StaticLeft => self.static_left += 1,
            PanPattern::StaticRight => self.static_right += 1,
            PanPattern::LeftToRight => self.left_to_right += 1,
            PanPattern::RightToLeft => self.right_to_left += 1,
            PanPattern::CenterJitter => self.center_jitter += 1,
        }
    }
}

/// Configuration snapshot embedded in the report for self-contained validation.
#[derive(Debug, Clone, Serialize)]
pub struct ReportConfig {
    pub min_interval_ms: u64,
    pub max_interval_ms: u64,
    pub min_clip_ms: u64,
    pub max_clip_ms: u64,
    pub poll_ms: u64,
    pub volume: f32,
    pub fade_ms: u64,
}

/// The scheduler simulation report written by the `simulate` command.
#[derive(Debug, Serialize)]
pub struct SimulationReport {
    pub events: u64,
    pub sample_rate: u32,
    pub source_frames: usize,
    pub config: ReportConfig,
    pub intervals_ms: Stats,
    pub clip_duration_ms: Stats,
    pub source_offset: OffsetStats,
    pub pan_patterns: PatternCounts,
    pub pan_min: f64,
    pub pan_max: f64,
    pub invalid_plans: u64,
    pub overlaps: u64,
}

fn stats(values: &[u64]) -> Stats {
    if values.is_empty() {
        return Stats {
            min: 0.0,
            max: 0.0,
            mean: 0.0,
            count: 0,
        };
    }
    let min = *values.iter().min().unwrap() as f64;
    let max = *values.iter().max().unwrap() as f64;
    let sum: u128 = values.iter().map(|&v| v as u128).sum();
    let mean = sum as f64 / values.len() as f64;
    Stats {
        min,
        max,
        mean,
        count: values.len() as u64,
    }
}

/// Generate `events` deterministic event plans and summarize them. This opens no
/// audio device and never blocks on real time, so it can run in CI.
pub fn simulate(
    config: &SchedulerConfig,
    clip: &AudioClip,
    events: u64,
    seed: u64,
) -> SimulationReport {
    let mut planner = EventPlanner::new(config.clone(), clip, Rng::new(seed));

    let mut intervals_ms = Vec::with_capacity(events as usize);
    let mut clip_ms_values = Vec::with_capacity(events as usize);
    let mut offsets = Vec::with_capacity(events as usize);
    let mut patterns = PatternCounts::default();
    let mut pan_min = f64::INFINITY;
    let mut pan_max = f64::NEG_INFINITY;
    let mut invalid_plans = 0u64;
    let mut overlaps = 0u64;
    let mut prev_end_ms: Option<u64> = None;

    for _ in 0..events {
        let interval_ms = planner.random_interval().as_millis() as u64;
        intervals_ms.push(interval_ms);

        match planner.plan_event() {
            Some(plan) => {
                let clip_ms = (plan.clip_frames as u64 * 1000) / clip.sample_rate as u64;
                clip_ms_values.push(clip_ms);
                offsets.push(plan.source_offset_frames);
                patterns.record(plan.pattern);
                pan_min = pan_min.min(plan.pan.0 as f64).min(plan.pan.1 as f64);
                pan_max = pan_max.max(plan.pan.0 as f64).max(plan.pan.1 as f64);

                let inside_source = plan.source_offset_frames + plan.clip_frames <= clip.mono.len();
                if !inside_source
                    || plan.clip_frames == 0
                    || plan.pan.0 < -1.0
                    || plan.pan.0 > 1.0
                    || plan.pan.1 < -1.0
                    || plan.pan.1 > 1.0
                {
                    invalid_plans += 1;
                }

                // Events are serialized: the next event starts only after the
                // previous one completes plus its interval, so overlaps are
                // structurally impossible; report the count anyway.
                let start_ms = prev_end_ms.unwrap_or(0) + interval_ms;
                let end_ms = start_ms + clip_ms;
                if let Some(prev_end) = prev_end_ms {
                    if start_ms < prev_end {
                        overlaps += 1;
                    }
                }
                prev_end_ms = Some(end_ms);
            }
            None => {
                invalid_plans += 1;
            }
        }
    }

    if pan_min.is_infinite() {
        pan_min = 0.0;
        pan_max = 0.0;
    }

    let bucket_count = 10usize;
    let bucket_width_frames = (clip.mono.len() / bucket_count).max(1);
    let mut histogram = vec![0u64; bucket_count];
    for &offset in &offsets {
        let bucket = (offset / bucket_width_frames).min(bucket_count - 1);
        histogram[bucket] += 1;
    }
    let offset_mean = if offsets.is_empty() {
        0.0
    } else {
        offsets.iter().map(|&o| o as u64).sum::<u64>() as f64 / offsets.len() as f64
    };

    SimulationReport {
        events,
        sample_rate: clip.sample_rate,
        source_frames: clip.mono.len(),
        config: ReportConfig {
            min_interval_ms: config.min_interval.as_millis() as u64,
            max_interval_ms: config.max_interval.as_millis() as u64,
            min_clip_ms: config.min_clip_ms,
            max_clip_ms: config.max_clip_ms,
            poll_ms: config.poll_ms,
            volume: config.volume,
            fade_ms: config.fade_ms,
        },
        intervals_ms: stats(&intervals_ms),
        clip_duration_ms: stats(&clip_ms_values),
        source_offset: OffsetStats {
            min: offsets.iter().copied().min().unwrap_or(0),
            max: offsets.iter().copied().max().unwrap_or(0),
            mean: offset_mean,
            bucket_count,
            bucket_width_frames,
            histogram,
        },
        pan_patterns: patterns,
        pan_min,
        pan_max,
        invalid_plans,
        overlaps,
    }
}

fn entropy_seed() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    RandomState::new().build_hasher().finish()
}

/// Run the continuous scheduler in the foreground until Ctrl+C sets `stop`.
///
/// This is the only function in this module that touches real audio hardware.
/// It polls the default output endpoint every `poll_ms`, keeps an event
/// scheduled while a recognized headphone is present, plays each event to
/// completion, and schedules the next event only after the previous one ends.
pub fn run(
    config: &SchedulerConfig,
    clip: &AudioClip,
    stop: &AtomicBool,
    seed: Option<u64>,
) -> Result<()> {
    let rng = Rng::new(seed.unwrap_or_else(entropy_seed));
    let mut planner = EventPlanner::new(config.clone(), clip, rng);
    let mut state = SchedulerState::new();
    let mut last_eligible = false;
    let mut initial_wait_printed = false;
    let mut event_number = 0u64;
    let poll = Duration::from_millis(config.poll_ms);

    println!("Squito {}", env!("CARGO_PKG_VERSION"));
    println!("Running in foreground. Press Ctrl+C to stop.");
    println!();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // Sleep for one poll cycle in small slices so Ctrl+C stays responsive
        // while we are waiting for the next event.
        let cycle_start = Instant::now();
        let mut slept = Duration::ZERO;
        while slept < poll {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let step = (poll - slept).min(Duration::from_millis(50));
            std::thread::sleep(step);
            slept += step;
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let elapsed = cycle_start.elapsed();

        let endpoint = device::current_default_endpoint();
        let eligible = endpoint.is_headphone();

        if eligible != last_eligible {
            if eligible {
                let interval = planner.random_interval();
                state.on_endpoint_change(true, interval);
                println!("Headphones detected: {}", endpoint.name());
                println!("Next event scheduled in {} seconds.", interval.as_secs());
            } else {
                state.on_endpoint_change(false, Duration::ZERO);
                println!("Headphone disconnected. Scheduler paused.");
                initial_wait_printed = true;
            }
            last_eligible = eligible;
            // The interval counts from the moment the change was detected, not
            // from the start of the poll cycle that observed it.
            continue;
        } else if !eligible && !initial_wait_printed {
            println!("No recognized headphone endpoint. Waiting...");
            initial_wait_printed = true;
        }

        match state.advance(elapsed) {
            TimeAction::Fire => {
                if state.phase() == Phase::Scheduled && eligible {
                    let plan = match planner.plan_event() {
                        Some(plan) => plan,
                        None => {
                            bail!("source recording is too short for the configured clip range");
                        }
                    };
                    event_number += 1;
                    let clip_ms = (plan.clip_frames as u64 * 1000) / clip.sample_rate as u64;
                    let segment = clip.segment(plan.source_offset_frames, plan.clip_frames);
                    let settings = PanSettings {
                        pan_start: plan.pan.0,
                        pan_end: plan.pan.1,
                        volume: config.volume,
                        fade_ms: config.fade_ms as u32,
                    };
                    println!(
                        "Event #{}: {}, {} ms.",
                        event_number,
                        plan.pattern.label(),
                        clip_ms
                    );

                    match audio::play_on_recognized_headphones_until(&segment, settings, stop) {
                        Ok(()) => {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if device::current_default_endpoint().is_headphone() {
                                let next = planner.random_interval();
                                state.on_event_completed(next);
                                println!("Next event scheduled in {} seconds.", next.as_secs());
                            } else {
                                state.on_endpoint_change(false, Duration::ZERO);
                                last_eligible = false;
                                initial_wait_printed = true;
                                println!("Headphone disconnected. Scheduler paused.");
                            }
                        }
                        Err(error) => {
                            // Ctrl+C is a graceful stop, not a playback failure.
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            eprintln!("Playback failed: {error:#}");
                            // Return to device monitoring; the endpoint may still
                            // be present, in which case a fresh interval is armed.
                            if device::current_default_endpoint().is_headphone() {
                                let next = planner.random_interval();
                                state.on_event_completed(next);
                                println!("Next event scheduled in {} seconds.", next.as_secs());
                            } else {
                                state.on_endpoint_change(false, Duration::ZERO);
                                last_eligible = false;
                                initial_wait_printed = true;
                                println!("Headphone disconnected. Scheduler paused.");
                            }
                        }
                    }
                }
            }
            TimeAction::None => {}
        }
    }

    println!("Stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::classify_device;
    use cpal::DeviceType;
    use std::collections::HashSet;

    fn config() -> SchedulerConfig {
        SchedulerConfig {
            min_interval: Duration::from_secs(30),
            max_interval: Duration::from_secs(150),
            min_clip_ms: 500,
            max_clip_ms: 1800,
            poll_ms: 1000,
            volume: 0.05,
            fade_ms: 12,
        }
    }

    /// A synthetic source: quiet until `loud_from` (a fraction), loud after.
    fn synthetic_clip(seconds: u32, rate: u32, loud_from: f32) -> AudioClip {
        let total = (seconds as usize).saturating_mul(rate as usize);
        let mut mono = Vec::with_capacity(total);
        for i in 0..total {
            let frac = i as f32 / total.max(1) as f32;
            let amp = if frac >= loud_from { 0.6 } else { 0.01 };
            mono.push(amp * (i as f32 * 0.05).sin());
        }
        AudioClip {
            sample_rate: rate,
            mono,
        }
    }

    fn planner(seed: u64) -> EventPlanner {
        EventPlanner::new(config(), &synthetic_clip(15, 44100, 0.0), Rng::new(seed))
    }

    // ---- device state ----

    #[test]
    fn initially_no_headphone_means_no_event() {
        let mut state = SchedulerState::new();
        assert_eq!(state.phase(), Phase::Disabled);
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::None);
    }

    #[test]
    fn headphone_appearing_schedules_event() {
        let mut state = SchedulerState::new();
        let action = state.on_endpoint_change(true, Duration::from_secs(74));
        assert_eq!(action, DeviceAction::Scheduled);
        assert_eq!(state.phase(), Phase::Scheduled);
        assert_eq!(state.remaining(), Duration::from_secs(74));
    }

    #[test]
    fn headphone_disappearing_cancels_pending() {
        let mut state = SchedulerState::new();
        state.on_endpoint_change(true, Duration::from_secs(74));
        let action = state.on_endpoint_change(false, Duration::ZERO);
        assert_eq!(action, DeviceAction::Cancelled);
        assert_eq!(state.phase(), Phase::Disabled);
        assert_eq!(state.remaining(), Duration::ZERO);
    }

    #[test]
    fn headphone_reconnect_starts_fresh_interval() {
        let mut state = SchedulerState::new();
        state.on_endpoint_change(true, Duration::from_secs(74));
        state.on_endpoint_change(false, Duration::ZERO);
        state.on_endpoint_change(true, Duration::from_secs(41));
        assert_eq!(state.phase(), Phase::Scheduled);
        assert_eq!(state.remaining(), Duration::from_secs(41));
    }

    #[test]
    fn speaker_default_allows_no_event() {
        let mut state = SchedulerState::new();
        let eligible = classify_device(DeviceType::Speaker, "Headphones (misreported name)");
        assert!(!eligible);
        let action = state.on_endpoint_change(eligible, Duration::from_secs(30));
        assert_eq!(action, DeviceAction::None);
        assert_eq!(state.phase(), Phase::Disabled);
    }

    #[test]
    fn unknown_generic_endpoint_allows_no_event() {
        let mut state = SchedulerState::new();
        let eligible = classify_device(DeviceType::Unknown, "USB Audio Device");
        assert!(!eligible);
        let action = state.on_endpoint_change(eligible, Duration::from_secs(30));
        assert_eq!(action, DeviceAction::None);
        assert_eq!(state.phase(), Phase::Disabled);
    }

    #[test]
    fn reconnect_does_not_replay_immediately() {
        // A pending event cancelled by a disconnect, followed by a reconnect,
        // must schedule a fresh interval rather than firing immediately.
        let mut state = SchedulerState::new();
        state.on_endpoint_change(true, Duration::ZERO);
        state.on_endpoint_change(false, Duration::ZERO);
        state.on_endpoint_change(true, Duration::from_secs(45));
        assert_eq!(state.remaining(), Duration::from_secs(45));
        assert_eq!(state.advance(Duration::from_millis(1)), TimeAction::None);
    }

    #[test]
    fn countdown_fires_once_then_stays_quiet_until_rearmed() {
        let mut state = SchedulerState::new();
        state.on_endpoint_change(true, Duration::from_secs(2));
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::None);
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::Fire);
        // A spent countdown does not fire again on its own.
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::None);
        // Re-arming restarts the countdown and enables firing again.
        state.on_event_completed(Duration::from_secs(2));
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::None);
        assert_eq!(state.advance(Duration::from_secs(1)), TimeAction::Fire);
    }

    // ---- random scheduler ----

    #[test]
    fn intervals_stay_within_bounds() {
        let mut planner = planner(0x1234_5678);
        let min = config().min_interval.as_millis() as u64;
        let max = config().max_interval.as_millis() as u64;
        for _ in 0..2000 {
            let ms = planner.random_interval().as_millis() as u64;
            assert!(
                ms >= min && ms <= max,
                "interval {ms} outside [{min}, {max}]"
            );
        }
    }

    #[test]
    fn clip_durations_stay_within_bounds() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let mut planner = EventPlanner::new(config(), &clip, Rng::new(0xDEAD_BEEF));
        let min_frames = (config().min_clip_ms * 44100 / 1000) as usize;
        let max_frames = (config().max_clip_ms * 44100 / 1000) as usize;
        for _ in 0..2000 {
            let plan = planner.plan_event().expect("expected a plan");
            assert!(
                plan.clip_frames >= min_frames && plan.clip_frames <= max_frames,
                "clip {} outside [{min_frames}, {max_frames}]",
                plan.clip_frames
            );
        }
    }

    #[test]
    fn segments_stay_inside_wav_frames() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let mut planner = EventPlanner::new(config(), &clip, Rng::new(0xCAFE));
        for _ in 0..2000 {
            let plan = planner.plan_event().expect("expected a plan");
            assert!(
                plan.source_offset_frames + plan.clip_frames <= clip.mono.len(),
                "segment {}..{} exceeds {}",
                plan.source_offset_frames,
                plan.source_offset_frames + plan.clip_frames,
                clip.mono.len()
            );
        }
    }

    #[test]
    fn pans_stay_within_range() {
        let mut planner = planner(0xF00D);
        for _ in 0..2000 {
            let plan = planner.plan_event().expect("expected a plan");
            assert!(
                (-1.0..=1.0).contains(&plan.pan.0),
                "start pan {}",
                plan.pan.0
            );
            assert!((-1.0..=1.0).contains(&plan.pan.1), "end pan {}", plan.pan.1);
        }
    }

    #[test]
    fn all_patterns_are_generated() {
        let mut planner = planner(0x5EED);
        let mut seen = [false; 5];
        for _ in 0..5000 {
            let plan = planner.plan_event().expect("expected a plan");
            let idx = match plan.pattern {
                PanPattern::StaticLeft => 0,
                PanPattern::StaticRight => 1,
                PanPattern::LeftToRight => 2,
                PanPattern::RightToLeft => 3,
                PanPattern::CenterJitter => 4,
            };
            seen[idx] = true;
        }
        assert!(
            seen.iter().all(|&s| s),
            "not all pan patterns generated: {seen:?}"
        );
    }

    #[test]
    fn sweep_trajectories_have_correct_direction() {
        let mut rng = Rng::new(0xABCD);
        for _ in 0..500 {
            let (start, end) = PanPattern::LeftToRight.trajectory(&mut rng);
            assert!(
                start < end,
                "left-to-right must increase, got {start} -> {end}"
            );
            let (start, end) = PanPattern::RightToLeft.trajectory(&mut rng);
            assert!(
                start > end,
                "right-to-left must decrease, got {start} -> {end}"
            );
        }
    }

    #[test]
    fn plans_are_not_repeated_identically() {
        let mut planner = planner(0x7777);
        let mut offsets = HashSet::new();
        let mut intervals = HashSet::new();
        for _ in 0..2000 {
            let plan = planner.plan_event().expect("expected a plan");
            offsets.insert(plan.source_offset_frames);
            intervals.insert(planner.random_interval().as_millis() as u64);
        }
        assert!(
            offsets.len() > 100,
            "source offsets are not varying: {}",
            offsets.len()
        );
        assert!(
            intervals.len() > 100,
            "intervals are not varying: {}",
            intervals.len()
        );
    }

    #[test]
    fn simulation_never_overlaps_events() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate(&config(), &clip, 1000, 0x5EED);
        assert_eq!(report.overlaps, 0);
        assert_eq!(report.invalid_plans, 0);
        assert_eq!(report.events, 1000);
    }

    #[test]
    fn planner_prefers_energetic_sections() {
        // Source is true silence for the first 50% and loud afterwards. No
        // selected segment may lie entirely inside the silent region, which is
        // the guarantee that prevents randomly choosing silence.
        let clip = synthetic_clip(15, 44100, 0.5);
        let mut planner = EventPlanner::new(config(), &clip, Rng::new(0x4242));
        let silent_region_end = clip.mono.len() / 2;
        for _ in 0..500 {
            let plan = planner.plan_event().expect("expected a plan");
            let end = plan.source_offset_frames + plan.clip_frames;
            assert!(
                end > silent_region_end,
                "selected silent segment {}-{}",
                plan.source_offset_frames,
                end
            );
        }
    }

    #[test]
    fn energy_preference_rejects_near_silence() {
        // Source is true silence for the first 40% and loud afterwards. A
        // segment that lies entirely in the silent region has zero energy and
        // must never be accepted while energetic candidates exist.
        let total = 15 * 44100;
        let mut mono = vec![0.0_f32; total];
        for (i, sample) in mono.iter_mut().enumerate() {
            if i >= total * 2 / 5 {
                *sample = 0.6 * (i as f32 * 0.05).sin();
            }
        }
        let clip = AudioClip {
            sample_rate: 44100,
            mono,
        };
        let mut planner = EventPlanner::new(config(), &clip, Rng::new(0xBEEF));
        let silent_region_end = total * 2 / 5;
        for _ in 0..500 {
            let plan = planner.plan_event().expect("expected a plan");
            let end = plan.source_offset_frames + plan.clip_frames;
            // The selected segment must contain signal energy; a segment fully
            // inside the silent region would have none.
            assert!(
                end > silent_region_end,
                "selected silent segment {}-{}",
                plan.source_offset_frames,
                end
            );
        }
    }
}
