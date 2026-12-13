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
//!
//! [`simulate`] runs that same state machine and planner on a synthetic timeline:
//! no waiting, no audio device. It is how CI exercises the scheduler end to end; it
//! does not detect endpoints.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::audio::{self, frames_to_ms, ms_to_frames_ceil, ms_to_frames_floor, AudioClip};
use crate::device;
use crate::pan::PanSettings;

/// Deterministic seed used by the `simulate` command when the user does not
/// supply one, so that CI reports are reproducible across runs.
pub const DEFAULT_SIMULATION_SEED: u64 = 0x005E_EDC0_FFEE;

/// Number of candidate source offsets examined when preferring energetic
/// sections of the recording.
const SEGMENT_CANDIDATES: usize = 64;

/// A candidate clip must reach this fraction of the average segment energy to
/// be accepted immediately. Lower-energy candidates are rejected so the
/// scheduler does not randomly select silence.
const ENERGY_FLOOR: f64 = 0.5;

/// Maximum master amplitude, matching the existing panning ceiling.
pub const MAX_VOLUME: f32 = 0.20;

/// Longest interval the planner can represent: intervals are drawn in whole
/// milliseconds of a `u64`. Larger values are rejected, never wrapped.
pub const MAX_INTERVAL: Duration = Duration::from_secs(u64::MAX / 1000);

/// Longest device polling interval. A longer interval only delays detection of an
/// endpoint change; it cannot make the scheduler misbehave.
pub const MAX_POLL_MS: u64 = 60_000;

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
    pub fade_ms: u32,
}

impl SchedulerConfig {
    /// Validate configuration ranges. Invalid values are rejected rather than
    /// silently clamped.
    pub fn validate(&self) -> Result<()> {
        // Intervals are drawn in whole milliseconds of a `u64`; a bound that does not
        // fit would wrap silently instead of being reported.
        if self.min_interval > MAX_INTERVAL || self.max_interval > MAX_INTERVAL {
            bail!(
                "intervals must not exceed {} seconds",
                MAX_INTERVAL.as_secs()
            );
        }
        // A zero-length interval cannot be told apart from a countdown that already
        // fired, so it is rejected rather than treated as "immediately".
        if self.min_interval.is_zero() {
            bail!("min-interval must be at least 1 millisecond");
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
        if self.poll_ms > MAX_POLL_MS {
            bail!("poll-ms must not exceed {MAX_POLL_MS}");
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
    source_len: usize,
    /// Inclusive range of clip lengths in whole frames. Every length in it maps to a
    /// duration inside the configured clip range and fits inside the source.
    clip_frames: (usize, usize),
    /// Prefix sums of squared samples: `energy_prefix[i]` is the total energy of
    /// `samples[0..i]`, so `energy_prefix[j] - energy_prefix[i]` is the energy of
    /// `samples[i..j]` in O(1).
    energy_prefix: Vec<f64>,
    rng: Rng,
}

impl EventPlanner {
    /// Validate the configuration against the source and prepare the planner.
    ///
    /// A configuration that cannot be satisfied by this source is rejected here, so a
    /// constructed planner can always produce a valid plan and never has to clamp.
    pub fn new(config: SchedulerConfig, clip: &AudioClip, rng: Rng) -> Result<Self> {
        config.validate()?;
        if clip.mono.is_empty() {
            bail!("source recording contains no audio samples");
        }
        let sample_rate = clip.sample_rate;
        let source_len = clip.mono.len();

        // Clip lengths are whole frames. Rounding the lower bound up and the upper
        // bound down keeps every length in the range inside the configured milliseconds
        // for any sample rate, including rates that do not divide 1000 evenly.
        let ceil_min = ms_to_frames_ceil(config.min_clip_ms, sample_rate);
        let floor_max = ms_to_frames_floor(config.max_clip_ms, sample_rate);
        // When both bounds are equal and not a whole number of frames the range is
        // empty; the nearest frame count (rounded half up) is the sensible length then.
        let nearest = (u128::from(config.min_clip_ms) * u128::from(sample_rate) + 500) / 1000;
        let (min_frames, max_frames) = if ceil_min <= floor_max {
            (ceil_min, floor_max)
        } else {
            (nearest, nearest)
        };
        if min_frames == 0 || max_frames == 0 {
            bail!("configured clip length rounds to zero frames at {sample_rate} Hz");
        }
        if max_frames > source_len as u128 {
            bail!(
                "configured max clip ({} ms) is longer than the source recording ({source_len} frames at {sample_rate} Hz)",
                config.max_clip_ms
            );
        }
        let frames =
            |value: u128| usize::try_from(value).context("clip length in frames is out of range");
        let clip_frames = (frames(min_frames)?, frames(max_frames)?);

        let mut energy_prefix = Vec::with_capacity(source_len + 1);
        energy_prefix.push(0.0);
        let mut acc = 0.0_f64;
        for &sample in &clip.mono {
            acc += (sample as f64) * (sample as f64);
            energy_prefix.push(acc);
        }
        Ok(Self {
            config,
            source_len,
            clip_frames,
            energy_prefix,
            rng,
        })
    }

    pub fn config(&self) -> &SchedulerConfig {
        &self.config
    }

    /// Inclusive range of clip lengths in frames that every plan stays within.
    pub fn clip_frame_range(&self) -> (usize, usize) {
        self.clip_frames
    }

    /// A fresh random wait between events, in `[min_interval, max_interval]`.
    ///
    /// Both bounds are whole milliseconds; [`SchedulerConfig::validate`] guarantees
    /// that they fit, so nothing is truncated here.
    pub fn random_interval(&mut self) -> Duration {
        let to_ms = |interval: Duration| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX);
        let min_ms = to_ms(self.config.min_interval);
        let max_ms = to_ms(self.config.max_interval);
        Duration::from_millis(self.rng.range_inclusive(min_ms, max_ms))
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
    /// the source cannot hold even the minimum clip, which a constructed planner
    /// rules out.
    pub fn plan_event(&mut self) -> Option<EventPlan> {
        if self.source_len == 0 {
            return None;
        }
        let (min_frames, max_frames) = self.clip_frames;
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

/// Polls a countdown may stay silent before the timeline is reported as invalid.
///
/// The bound keeps a state machine that never fires from turning the simulation into
/// an endless wait.
fn max_wait_steps(config: &SchedulerConfig) -> u64 {
    let steps = config.max_interval.as_millis() / u128::from(config.poll_ms.max(1)) + 2;
    u64::try_from(steps).unwrap_or(u64::MAX)
}

/// Whether `plan` keeps every promise: a clip inside the configured range and the
/// source, a pan inside `[-1, 1]`, and a trajectory that matches its pattern.
fn plan_is_valid(
    plan: &EventPlan,
    config: &SchedulerConfig,
    clip: &AudioClip,
    frame_range: (usize, usize),
) -> bool {
    let (min_frames, max_frames) = frame_range;
    let clip_ms = frames_to_ms(plan.clip_frames, clip.sample_rate);
    let pan_in_range = |value: f32| value.is_finite() && (-1.0..=1.0).contains(&value);
    let (start, end) = plan.pan;
    let trajectory_matches = match plan.pattern {
        PanPattern::StaticLeft => start == -1.0 && end == -1.0,
        PanPattern::StaticRight => start == 1.0 && end == 1.0,
        PanPattern::LeftToRight => start < end,
        PanPattern::RightToLeft => start > end,
        // `[-0.3, 0.3]` drawn in `f64`; the `f32` value can land on the bound.
        PanPattern::CenterJitter => {
            (-0.3_f32 - f32::EPSILON..=0.3_f32 + f32::EPSILON).contains(&start)
                && (-0.3_f32 - f32::EPSILON..=0.3_f32 + f32::EPSILON).contains(&end)
        }
    };
    clip_ms >= config.min_clip_ms
        && clip_ms <= config.max_clip_ms
        && plan.clip_frames >= min_frames
        && plan.clip_frames <= max_frames
        && plan
            .source_offset_frames
            .checked_add(plan.clip_frames)
            .is_some_and(|end_frame| end_frame <= clip.mono.len())
        && pan_in_range(start)
        && pan_in_range(end)
        && trajectory_matches
}

/// What the simulation timeline needs from a countdown.
///
/// [`SchedulerState`] is the only implementation used outside the tests. The tests
/// substitute deliberately broken countdowns to show that the timeline reports them,
/// so a clean report is evidence and not just a check that never fires.
trait Countdown {
    /// Advance by `dt`, returning [`TimeAction::Fire`] when the armed interval is due.
    fn advance(&mut self, dt: Duration) -> TimeAction;
    /// Arm a fresh interval.
    fn arm(&mut self, interval: Duration);
}

impl Countdown for SchedulerState {
    fn advance(&mut self, dt: Duration) -> TimeAction {
        SchedulerState::advance(self, dt)
    }

    fn arm(&mut self, interval: Duration) {
        match self.phase() {
            // The first interval: a recognized headphone has just been found.
            Phase::Disabled => {
                self.on_endpoint_change(true, interval);
            }
            // A later interval: the previous event has completed.
            Phase::Scheduled => self.on_event_completed(interval),
        }
    }
}

/// Generate `events` deterministic event plans and summarize them.
///
/// The plans are produced by the same [`EventPlanner`] and [`SchedulerState`] that
/// [`run`] uses, advanced on a synthetic monotonic clock: no real time passes and no
/// audio device is opened, so this can run in CI. The one synthetic input is the
/// device condition, a recognized headphone that is present throughout; endpoint
/// detection is covered by the unit tests, not simulated here.
///
/// Besides every plan's own bounds, the timeline checks the two promises that keep
/// events apart: a countdown fires only after its full interval, and it fires once.
pub fn simulate(
    config: &SchedulerConfig,
    clip: &AudioClip,
    events: u64,
    seed: u64,
) -> Result<SimulationReport> {
    simulate_timeline(config, clip, events, seed, SchedulerState::new())
}

/// [`simulate`] over an explicit countdown. See [`Countdown`] for why it is a parameter.
fn simulate_timeline<C: Countdown>(
    config: &SchedulerConfig,
    clip: &AudioClip,
    events: u64,
    seed: u64,
    mut countdown: C,
) -> Result<SimulationReport> {
    let mut planner = EventPlanner::new(config.clone(), clip, Rng::new(seed))?;
    let frame_range = planner.clip_frame_range();
    let poll = Duration::from_millis(config.poll_ms);
    let wait_limit = max_wait_steps(config);

    // Synthetic device condition: a recognized headphone is the default output from
    // the start and stays. Arming the countdown starts the first interval.
    let mut armed = planner.random_interval();
    let mut armed_at = Duration::ZERO;
    countdown.arm(armed);

    let mut now = Duration::ZERO;
    let mut intervals_ms = Vec::new();
    let mut clip_ms_values = Vec::new();
    let mut offsets = Vec::new();
    let mut patterns = PatternCounts::default();
    let mut pan_min = f64::INFINITY;
    let mut pan_max = f64::NEG_INFINITY;
    let mut invalid_plans = 0u64;
    let mut overlaps = 0u64;

    for _ in 0..events {
        // 1. Wait for the armed countdown, stepping it once per poll.
        let mut fired = false;
        for _ in 0..wait_limit {
            now += poll;
            if countdown.advance(poll) == TimeAction::Fire {
                fired = true;
                break;
            }
        }
        if !fired {
            // The countdown never fired. Report what was observed and stop rather
            // than wait forever; the missing events fail validation.
            invalid_plans += 1;
            break;
        }
        // A countdown may not fire before the interval it was armed with has passed.
        if now.saturating_sub(armed_at) < armed {
            invalid_plans += 1;
        }
        intervals_ms.push(u64::try_from(armed.as_millis()).unwrap_or(u64::MAX));

        // 2. Plan the event that is now due.
        let plan = match planner.plan_event() {
            Some(plan) => plan,
            None => {
                invalid_plans += 1;
                armed = planner.random_interval();
                armed_at = now;
                countdown.arm(armed);
                continue;
            }
        };
        let clip_ms = frames_to_ms(plan.clip_frames, clip.sample_rate);
        clip_ms_values.push(clip_ms);
        offsets.push(plan.source_offset_frames);
        patterns.record(plan.pattern);
        pan_min = pan_min.min(plan.pan.0 as f64).min(plan.pan.1 as f64);
        pan_max = pan_max.max(plan.pan.0 as f64).max(plan.pan.1 as f64);
        if !plan_is_valid(&plan, config, clip, frame_range) {
            invalid_plans += 1;
        }

        // 3. The event occupies the timeline until it ends. The countdown keeps
        // ticking meanwhile and must stay quiet: it is spent until the event
        // completes, so an event due now would overlap this one.
        let length = Duration::from_millis(clip_ms);
        let mut played = Duration::ZERO;
        while played < length {
            let step = (length - played).min(poll);
            now += step;
            played += step;
            if countdown.advance(step) == TimeAction::Fire {
                overlaps += 1;
            }
        }

        // 4. The event is complete and the endpoint is still present: a new,
        // independent interval starts now.
        armed = planner.random_interval();
        armed_at = now;
        countdown.arm(armed);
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

    Ok(SimulationReport {
        events: offsets.len() as u64,
        sample_rate: clip.sample_rate,
        source_frames: clip.mono.len(),
        config: ReportConfig {
            min_interval_ms: u64::try_from(config.min_interval.as_millis()).unwrap_or(u64::MAX),
            max_interval_ms: u64::try_from(config.max_interval.as_millis()).unwrap_or(u64::MAX),
            min_clip_ms: config.min_clip_ms,
            max_clip_ms: config.max_clip_ms,
            poll_ms: config.poll_ms,
            volume: config.volume,
            fade_ms: u64::from(config.fade_ms),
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
    })
}

fn entropy_seed() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    RandomState::new().build_hasher().finish()
}

/// A wait rounded to whole seconds, as shown on the console.
fn describe_wait(interval: Duration) -> String {
    let seconds = (interval.as_millis() + 500) / 1000;
    if seconds == 1 {
        String::from("1 second")
    } else {
        format!("{seconds} seconds")
    }
}

/// Sleep for one polling interval in short slices, so that Ctrl+C stays responsive
/// while the scheduler waits, and report how long the wait really lasted.
fn wait_poll(poll: Duration, stop: &AtomicBool) -> Duration {
    const SLICE: Duration = Duration::from_millis(50);
    let start = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let remaining = poll.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(SLICE));
    }
    start.elapsed()
}

/// Remembers the last observed endpoint state so each transition is reported once.
#[derive(Debug, Default)]
struct EndpointMonitor {
    /// `None` until the first endpoint has been observed.
    eligible: Option<bool>,
}

enum Transition {
    /// The default output became a recognized headphone.
    Appeared,
    /// The default output stopped being a recognized headphone.
    Disappeared,
    /// No change. `first_observation` marks the very first poll.
    Unchanged { first_observation: bool },
}

impl EndpointMonitor {
    fn observe(&mut self, eligible: bool) -> Transition {
        match self.eligible.replace(eligible) {
            // The first poll decides between "appeared" and "still waiting".
            None if eligible => Transition::Appeared,
            None => Transition::Unchanged {
                first_observation: true,
            },
            Some(previous) if previous == eligible => Transition::Unchanged {
                first_observation: false,
            },
            Some(true) => Transition::Disappeared,
            Some(false) => Transition::Appeared,
        }
    }

    /// Record that the endpoint was found gone outside of a regular poll.
    fn mark_absent(&mut self) {
        self.eligible = Some(false);
    }
}

/// Console output of the scheduler, grouped into blocks.
///
/// Related lines (a detection and the wait it scheduled, an event and the wait that
/// follows it) stay together; blocks are separated by a blank line.
#[derive(Debug, Default)]
struct Console {
    blocks: u64,
}

impl Console {
    /// Start a new block. Every block after the first is preceded by a blank line.
    fn block(&mut self) {
        if self.blocks > 0 {
            println!();
        }
        self.blocks += 1;
    }
}

/// Run the continuous scheduler in the foreground until Ctrl+C sets `stop`.
///
/// This is the only function in this module that touches real audio hardware.
/// Each cycle it looks at the default output endpoint, lets one polling interval
/// pass, and then asks the state machine whether an event is due. An event is kept
/// scheduled while a recognized headphone is the default output; the next event is
/// scheduled only after the previous one has ended.
///
/// A playback failure is reported and does not end the scheduler: it goes back to
/// watching the endpoint.
pub fn run(
    config: &SchedulerConfig,
    clip: &AudioClip,
    stop: &AtomicBool,
    seed: Option<u64>,
) -> Result<()> {
    let rng = Rng::new(seed.unwrap_or_else(entropy_seed));
    let mut planner = EventPlanner::new(config.clone(), clip, rng)?;
    let poll = Duration::from_millis(config.poll_ms);

    let mut state = SchedulerState::new();
    let mut monitor = EndpointMonitor::default();
    let mut console = Console::default();
    let mut event_number = 0u64;

    println!("Squito {}", env!("CARGO_PKG_VERSION"));
    println!("Running in foreground. Press Ctrl+C to stop.");
    println!();

    while !stop.load(Ordering::Relaxed) {
        // 1. Look at the default output endpoint and report what changed.
        let endpoint = device::current_default_endpoint();
        match monitor.observe(endpoint.is_headphone()) {
            Transition::Appeared => {
                // A fresh interval: a reconnect never replays immediately.
                let interval = planner.random_interval();
                state.on_endpoint_change(true, interval);
                console.block();
                println!("Headphones detected: {}", endpoint.name());
                println!("Next event scheduled in {}.", describe_wait(interval));
            }
            Transition::Disappeared => {
                // The pending event, if any, is cancelled.
                state.on_endpoint_change(false, Duration::ZERO);
                console.block();
                println!("Headphone disconnected. Scheduler paused.");
            }
            Transition::Unchanged {
                first_observation: true,
            } => {
                console.block();
                println!("No recognized headphone endpoint. Waiting...");
            }
            Transition::Unchanged {
                first_observation: false,
            } => {}
        }

        // 2. Let one polling interval pass, then settle the countdown.
        let elapsed = wait_poll(poll, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if state.advance(elapsed) != TimeAction::Fire {
            continue;
        }

        // 3. Play one event to completion.
        let plan = planner
            .plan_event()
            .context("the planner could not produce an event for this source")?;
        event_number += 1;
        let segment = clip.segment(plan.source_offset_frames, plan.clip_frames);
        let settings = PanSettings {
            pan_start: plan.pan.0,
            pan_end: plan.pan.1,
            volume: config.volume,
            fade_ms: config.fade_ms,
        };
        console.block();
        println!(
            "Event #{event_number}: {}, {} ms.",
            plan.pattern.label(),
            frames_to_ms(plan.clip_frames, clip.sample_rate)
        );

        let played = audio::play_on_recognized_headphones_until(&segment, settings, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(error) = &played {
            // Not fatal: report it and go back to watching the endpoint.
            eprintln!("Playback failed: {error:#}");
        }

        // 4. The next event is scheduled only if a recognized headphone is still the
        // default output; a fresh interval starts from the end of this event.
        if device::current_default_endpoint().is_headphone() {
            let interval = planner.random_interval();
            state.on_event_completed(interval);
            println!("Next event scheduled in {}.", describe_wait(interval));
        } else {
            state.on_endpoint_change(false, Duration::ZERO);
            monitor.mark_absent();
            println!("Headphone disconnected. Scheduler paused.");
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
            .expect("the default test configuration is valid")
    }

    // ---- configuration ----

    fn with_edit(edit: impl FnOnce(&mut SchedulerConfig)) -> SchedulerConfig {
        let mut value = config();
        edit(&mut value);
        value
    }

    #[test]
    fn config_validation_accepts_the_documented_defaults() {
        config().validate().expect("defaults are valid");
    }

    #[test]
    fn config_validation_rejects_invalid_values_instead_of_clamping() {
        let cases = [
            (
                "zero interval",
                with_edit(|c| c.min_interval = Duration::ZERO),
            ),
            (
                "max below min",
                with_edit(|c| c.max_interval = Duration::from_secs(10)),
            ),
            ("zero min clip", with_edit(|c| c.min_clip_ms = 0)),
            (
                "max clip below min clip",
                with_edit(|c| c.max_clip_ms = 100),
            ),
            ("zero poll", with_edit(|c| c.poll_ms = 0)),
            (
                "poll above the maximum",
                with_edit(|c| c.poll_ms = MAX_POLL_MS + 1),
            ),
            (
                "volume above the ceiling",
                with_edit(|c| c.volume = MAX_VOLUME + 0.01),
            ),
            ("volume not a number", with_edit(|c| c.volume = f32::NAN)),
            ("fade above the maximum", with_edit(|c| c.fade_ms = 251)),
            (
                "interval that cannot be represented",
                with_edit(|c| c.max_interval = MAX_INTERVAL + Duration::from_secs(1)),
            ),
        ];
        for (name, case) in cases {
            assert!(case.validate().is_err(), "{name} was accepted: {case:?}");
        }
    }

    #[test]
    fn planner_rejects_a_clip_longer_than_the_source() {
        let short = synthetic_clip(1, 44100, 0.0);
        let error = EventPlanner::new(config(), &short, Rng::new(1))
            .err()
            .expect("a 1 s source cannot hold a 1.8 s clip");
        assert!(
            format!("{error}").contains("longer than the source"),
            "{error}"
        );
    }

    #[test]
    fn planner_rejects_an_empty_source() {
        let empty = AudioClip {
            sample_rate: 44100,
            mono: Vec::new(),
        };
        assert!(EventPlanner::new(config(), &empty, Rng::new(1)).is_err());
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
    fn clip_lengths_stay_inside_the_configured_milliseconds_at_any_rate() {
        // 11 025 Hz is the interesting one: 500 ms is 5512.5 frames, so truncation
        // used to report 499 ms for a 500 ms request.
        for rate in [8_000, 11_025, 16_000, 22_050, 44_100, 48_000] {
            let clip = synthetic_clip(15, rate, 0.0);
            let mut planner = EventPlanner::new(config(), &clip, Rng::new(u64::from(rate)))
                .expect("valid configuration");
            let (min_frames, max_frames) = planner.clip_frame_range();
            assert!(min_frames >= 1 && max_frames >= min_frames);
            for _ in 0..500 {
                let plan = planner.plan_event().expect("expected a plan");
                let ms = frames_to_ms(plan.clip_frames, rate);
                assert!(
                    (500..=1800).contains(&ms),
                    "{rate} Hz: {} frames is {ms} ms",
                    plan.clip_frames
                );
                assert!(
                    plan.clip_frames >= min_frames && plan.clip_frames <= max_frames,
                    "{rate} Hz: {} outside {min_frames}..={max_frames}",
                    plan.clip_frames
                );
            }
        }
    }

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
        let mut planner =
            EventPlanner::new(config(), &clip, Rng::new(0xDEAD_BEEF)).expect("valid configuration");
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
        let mut planner =
            EventPlanner::new(config(), &clip, Rng::new(0xCAFE)).expect("valid configuration");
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
    fn simulation_of_the_real_state_machine_is_clean() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate(&config(), &clip, 1000, 0x5EED).expect("valid configuration");
        assert_eq!(report.overlaps, 0);
        assert_eq!(report.invalid_plans, 0);
        assert_eq!(report.events, 1000);
        assert_eq!(report.intervals_ms.count, 1000);
        assert_eq!(report.clip_duration_ms.count, 1000);
    }

    #[test]
    fn simulation_reports_a_countdown_that_fires_early_and_repeatedly() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate_timeline(&config(), &clip, 200, 0x0BAD_5EED, EagerCountdown)
            .expect("valid configuration");
        // Every interval is cut short...
        assert!(
            report.invalid_plans >= report.events,
            "an early event was not reported: {} invalid for {} events",
            report.invalid_plans,
            report.events
        );
        // ...and the event is still due while it is playing, which is an overlap.
        assert!(report.overlaps > 0, "an overlapping event was not reported");
        assert_eq!(report.events, 200, "an eager countdown never stalls");
    }

    #[test]
    fn simulation_reports_a_countdown_that_only_fires_early() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate_timeline(
            &config(),
            &clip,
            200,
            0x0BAD_5EED,
            EarlyCountdown::default(),
        )
        .expect("valid configuration");
        assert_eq!(report.events, 200);
        assert_eq!(
            report.invalid_plans, 200,
            "every event fired before its interval; each one must be reported"
        );
        assert_eq!(
            report.overlaps, 0,
            "one due event per interval is no overlap"
        );
    }

    #[test]
    fn simulation_accepts_a_well_behaved_custom_countdown() {
        // The real state machine, passed explicitly, must be as clean as through
        // `simulate`: the timeline does not depend on how the countdown is supplied.
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate_timeline(&config(), &clip, 100, 0x600D, SchedulerState::new())
            .expect("valid configuration");
        assert_eq!(report.events, 100);
        assert_eq!(report.invalid_plans, 0);
        assert_eq!(report.overlaps, 0);
    }

    #[test]
    fn simulation_gives_up_on_a_countdown_that_never_fires() {
        // The wait bound keeps a stalled countdown from turning the simulation into
        // an endless loop; the shortfall is reported and validation fails on it.
        let clip = synthetic_clip(15, 44100, 0.0);
        let report = simulate_timeline(&config(), &clip, 200, 0x5EED, StalledCountdown)
            .expect("valid configuration");
        assert_eq!(report.events, 0);
        assert_eq!(report.invalid_plans, 1);
        assert_eq!(report.overlaps, 0);
    }

    #[test]
    fn simulation_is_deterministic_for_a_seed() {
        let clip = synthetic_clip(15, 44100, 0.0);
        let first = simulate(&config(), &clip, 300, 0xA11CE).expect("valid configuration");
        let second = simulate(&config(), &clip, 300, 0xA11CE).expect("valid configuration");
        assert_eq!(first.intervals_ms.mean, second.intervals_ms.mean);
        assert_eq!(first.source_offset.mean, second.source_offset.mean);
        assert_eq!(
            first.pan_patterns.static_left,
            second.pan_patterns.static_left
        );

        let other = simulate(&config(), &clip, 300, 0xB0B).expect("valid configuration");
        assert_ne!(first.intervals_ms.mean, other.intervals_ms.mean);
    }

    #[test]
    fn simulation_rejects_an_unsatisfiable_configuration() {
        let clip = synthetic_clip(1, 44100, 0.0);
        assert!(simulate(&config(), &clip, 10, 1).is_err());
    }

    #[test]
    fn simulation_is_clean_at_a_rate_that_does_not_divide_1000() {
        let clip = synthetic_clip(15, 11_025, 0.0);
        let report = simulate(&config(), &clip, 1000, 0x5EED).expect("valid configuration");
        assert_eq!(report.invalid_plans, 0);
        assert_eq!(report.overlaps, 0);
        assert!(report.clip_duration_ms.min >= 500.0);
        assert!(report.clip_duration_ms.max <= 1800.0);
        assert!(report.intervals_ms.min >= 30_000.0);
        assert!(report.intervals_ms.max <= 150_000.0);
    }

    // ---- endpoint monitor ----

    #[test]
    fn endpoint_monitor_reports_each_transition_once() {
        let mut monitor = EndpointMonitor::default();
        assert!(matches!(
            monitor.observe(false),
            Transition::Unchanged {
                first_observation: true
            }
        ));
        assert!(matches!(
            monitor.observe(false),
            Transition::Unchanged {
                first_observation: false
            }
        ));
        assert!(matches!(monitor.observe(true), Transition::Appeared));
        assert!(matches!(
            monitor.observe(true),
            Transition::Unchanged {
                first_observation: false
            }
        ));
        assert!(matches!(monitor.observe(false), Transition::Disappeared));
        assert!(matches!(monitor.observe(true), Transition::Appeared));
    }

    #[test]
    fn endpoint_monitor_treats_headphones_at_startup_as_an_appearance() {
        let mut monitor = EndpointMonitor::default();
        assert!(matches!(monitor.observe(true), Transition::Appeared));
    }

    #[test]
    fn endpoint_monitor_marks_an_endpoint_found_gone_after_an_event() {
        // The post-event check may find the endpoint gone before the next poll does.
        // Recording it keeps the next poll from reporting "detected" twice.
        let mut monitor = EndpointMonitor::default();
        monitor.observe(true);
        monitor.mark_absent();
        assert!(matches!(
            monitor.observe(false),
            Transition::Unchanged {
                first_observation: false
            }
        ));
        assert!(matches!(monitor.observe(true), Transition::Appeared));
    }

    #[test]
    fn waits_are_described_in_whole_seconds() {
        assert_eq!(describe_wait(Duration::from_millis(500)), "1 second");
        assert_eq!(describe_wait(Duration::from_millis(1_499)), "1 second");
        assert_eq!(describe_wait(Duration::from_millis(1_500)), "2 seconds");
        assert_eq!(describe_wait(Duration::from_secs(74)), "74 seconds");
    }

    /// A countdown that does not count: it is due as soon as it is armed and is due
    /// again on every poll.
    struct EagerCountdown;

    impl Countdown for EagerCountdown {
        fn advance(&mut self, _dt: Duration) -> TimeAction {
            TimeAction::Fire
        }

        fn arm(&mut self, _interval: Duration) {}
    }

    /// A countdown that is due on the first poll after it is armed, then stays quiet
    /// until it is armed again: early, but never twice for one interval.
    #[derive(Default)]
    struct EarlyCountdown {
        due: bool,
    }

    impl Countdown for EarlyCountdown {
        fn advance(&mut self, _dt: Duration) -> TimeAction {
            if self.due {
                self.due = false;
                TimeAction::Fire
            } else {
                TimeAction::None
            }
        }

        fn arm(&mut self, _interval: Duration) {
            self.due = true;
        }
    }

    /// A countdown that never fires, to show the timeline gives up instead of
    /// waiting forever.
    struct StalledCountdown;

    impl Countdown for StalledCountdown {
        fn advance(&mut self, _dt: Duration) -> TimeAction {
            TimeAction::None
        }

        fn arm(&mut self, _interval: Duration) {}
    }

    #[test]
    fn planner_prefers_energetic_sections() {
        // Source is true silence for the first 50% and loud afterwards. No
        // selected segment may lie entirely inside the silent region, which is
        // the guarantee that prevents randomly choosing silence.
        let clip = synthetic_clip(15, 44100, 0.5);
        let mut planner =
            EventPlanner::new(config(), &clip, Rng::new(0x4242)).expect("valid configuration");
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
        let mut planner =
            EventPlanner::new(config(), &clip, Rng::new(0xBEEF)).expect("valid configuration");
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
