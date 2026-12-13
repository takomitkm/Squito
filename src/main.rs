use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use squito::scheduler::{self, SchedulerConfig, DEFAULT_SIMULATION_SEED};
use squito::{
    audio::{self, PlaybackEnd},
    device,
    pan::PanSettings,
};

#[derive(Debug, Parser)]
#[command(
    name = "Squito",
    version,
    about = "Headless stereo mosquito-audio player"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List output devices and show which ones are positively identified as headphones/headsets.
    Devices,
    /// Play a WAV once, but only when the current default output is identified as headphones/headset.
    Play(AudioArgs),
    /// Render stereo WAV data offline without opening an audio device (for CI and virtual tests).
    Render(RenderArgs),
    /// Run the continuous randomized scheduler until Ctrl+C.
    Run(RunArgs),
    /// Generate a deterministic scheduler simulation report without touching audio hardware.
    Simulate(SimulateArgs),
}

#[derive(Debug, Args)]
struct AudioArgs {
    /// Input WAV file.
    #[arg(long, default_value = "assets/sounds/mosquito-whine.wav")]
    file: PathBuf,
    /// Static pan position, used when pan-start/pan-end are omitted.
    #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
    pan: f32,
    /// Start pan for a sweep (-1 left, 0 center, +1 right).
    #[arg(long, allow_negative_numbers = true)]
    pan_start: Option<f32>,
    /// End pan for a sweep (-1 left, 0 center, +1 right).
    #[arg(long, allow_negative_numbers = true)]
    pan_end: Option<f32>,
    /// Master amplitude. Limited to 0.20; default is deliberately conservative.
    #[arg(long, default_value_t = 0.08)]
    volume: f32,
    /// Fade-in and fade-out duration in milliseconds.
    #[arg(long, default_value_t = 8)]
    fade_ms: u32,
}

#[derive(Debug, Args)]
struct RenderArgs {
    /// Input WAV file.
    #[arg(long, default_value = "assets/sounds/mosquito-whine.wav")]
    file: PathBuf,
    /// Output stereo WAV file.
    #[arg(long)]
    output: PathBuf,
    /// Static pan position, used when pan-start/pan-end are omitted.
    #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
    pan: f32,
    /// Start pan for a sweep (-1 left, 0 center, +1 right).
    #[arg(long, allow_negative_numbers = true)]
    pan_start: Option<f32>,
    /// End pan for a sweep (-1 left, 0 center, +1 right).
    #[arg(long, allow_negative_numbers = true)]
    pan_end: Option<f32>,
    /// Master amplitude. Limited to 0.20; default is deliberately conservative.
    #[arg(long, default_value_t = 0.08)]
    volume: f32,
    /// Fade-in and fade-out duration in milliseconds.
    #[arg(long, default_value_t = 8)]
    fade_ms: u32,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Input WAV file.
    #[arg(long, default_value = "assets/sounds/mosquito-whine.wav")]
    file: PathBuf,
    /// Minimum wait between events, in seconds.
    #[arg(long, default_value_t = 30)]
    min_interval: u64,
    /// Maximum wait between events, in seconds.
    #[arg(long, default_value_t = 150)]
    max_interval: u64,
    /// Minimum clip length, in milliseconds.
    #[arg(long, default_value_t = 500)]
    min_clip_ms: u64,
    /// Maximum clip length, in milliseconds.
    #[arg(long, default_value_t = 1800)]
    max_clip_ms: u64,
    /// Device polling interval, in milliseconds.
    #[arg(long, default_value_t = 1000)]
    poll_ms: u64,
    /// Master amplitude. Limited to 0.20; default is deliberately conservative.
    #[arg(long, default_value_t = 0.05)]
    volume: f32,
    /// Fade-in and fade-out duration in milliseconds.
    #[arg(long, default_value_t = 12)]
    fade_ms: u32,
    /// Deterministic seed for reproducible scheduling (testing only).
    #[arg(long)]
    seed: Option<u64>,
}

#[derive(Debug, Args)]
struct SimulateArgs {
    /// Input WAV file.
    #[arg(long, default_value = "assets/sounds/mosquito-whine.wav")]
    file: PathBuf,
    /// Number of event plans to generate.
    #[arg(long, default_value_t = 1000)]
    events: u64,
    /// Output JSON report path.
    #[arg(long, default_value = "test-output/scheduler-simulation.json")]
    output: PathBuf,
    /// Deterministic seed for reproducible reports.
    #[arg(long, default_value_t = DEFAULT_SIMULATION_SEED)]
    seed: u64,
    /// Minimum wait between events, in seconds.
    #[arg(long, default_value_t = 30)]
    min_interval: u64,
    /// Maximum wait between events, in seconds.
    #[arg(long, default_value_t = 150)]
    max_interval: u64,
    /// Minimum clip length, in milliseconds.
    #[arg(long, default_value_t = 500)]
    min_clip_ms: u64,
    /// Maximum clip length, in milliseconds.
    #[arg(long, default_value_t = 1800)]
    max_clip_ms: u64,
    /// Master amplitude. Limited to 0.20; default is deliberately conservative.
    #[arg(long, default_value_t = 0.05)]
    volume: f32,
    /// Fade-in and fade-out duration in milliseconds.
    #[arg(long, default_value_t = 12)]
    fade_ms: u32,
}

fn settings(
    pan: f32,
    pan_start: Option<f32>,
    pan_end: Option<f32>,
    volume: f32,
    fade_ms: u32,
) -> Result<PanSettings> {
    if pan_start.is_some() != pan_end.is_some() {
        bail!("--pan-start and --pan-end must be supplied together");
    }
    let (start, end) = match (pan_start, pan_end) {
        (Some(start), Some(end)) => (start, end),
        _ => (pan, pan),
    };
    let settings = PanSettings {
        pan_start: start,
        pan_end: end,
        volume,
        fade_ms,
    };
    settings.validate()?;
    Ok(settings)
}

fn scheduler_config(
    min_interval: u64,
    max_interval: u64,
    min_clip_ms: u64,
    max_clip_ms: u64,
    poll_ms: u64,
    volume: f32,
    fade_ms: u32,
) -> Result<SchedulerConfig> {
    let config = SchedulerConfig {
        min_interval: Duration::from_secs(min_interval),
        max_interval: Duration::from_secs(max_interval),
        min_clip_ms,
        max_clip_ms,
        poll_ms,
        volume,
        fade_ms,
    };
    config.validate()?;
    Ok(config)
}

/// One shared stop flag with the Ctrl+C handler registered once.
///
/// Only the commands that actually run until Ctrl+C (`play`, `run`) install the
/// handler. The handler consumes every console control event on Windows, so a
/// command that does not observe the flag would ignore Ctrl+C entirely.
fn stop_flag() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed))
        .context("could not install Ctrl+C handler")?;
    Ok(stop)
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Devices => {
            let devices = device::list_output_devices()?;
            if devices.is_empty() {
                println!("No output devices found.");
            }
            for item in devices {
                let default = if item.is_default { " [default]" } else { "" };
                let status = if item.is_headphone {
                    "HEADPHONE: yes"
                } else {
                    "HEADPHONE: no"
                };
                println!("{}{} — {} — {}", item.name, default, item.kind, status);
            }
        }
        Command::Play(args) => {
            let clip = audio::load_wav(&args.file)?;
            let config = settings(
                args.pan,
                args.pan_start,
                args.pan_end,
                args.volume,
                args.fade_ms,
            )?;
            let stop = stop_flag()?;
            match audio::play_on_recognized_headphones_until(&clip, config, &stop) {
                Ok(report) => {
                    println!(
                        "Output: {} [{}]",
                        report.endpoint_name, report.endpoint_type
                    );
                    println!(
                        "Format: {:?}, {} channels, {} Hz",
                        report.sample_format, report.channels, report.sample_rate
                    );
                    println!(
                        "Playing {:.2} s",
                        report.frames as f64 / f64::from(report.sample_rate)
                    );
                    if report.end == PlaybackEnd::Interrupted {
                        println!("Stopping on Ctrl+C");
                    }
                }
                Err(error) => {
                    if stop.load(Ordering::Relaxed) {
                        // Ctrl+C is a normal, graceful stop for the one-shot
                        // command too; it is not a playback failure.
                        println!("Stopping on Ctrl+C");
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        Command::Render(args) => {
            let clip = audio::load_wav(&args.file)?;
            let config = settings(
                args.pan,
                args.pan_start,
                args.pan_end,
                args.volume,
                args.fade_ms,
            )?;
            audio::render_to_wav(&clip, &args.output, config)?;
            println!(
                "Rendered {} stereo frames at {} Hz to {}",
                clip.mono.len(),
                clip.sample_rate,
                args.output.display()
            );
        }
        Command::Run(args) => {
            let clip = audio::load_wav(&args.file)?;
            let config = scheduler_config(
                args.min_interval,
                args.max_interval,
                args.min_clip_ms,
                args.max_clip_ms,
                args.poll_ms,
                args.volume,
                args.fade_ms,
            )?;
            // The planner validates the configuration against the source and
            // rejects one that cannot be satisfied.
            let stop = stop_flag()?;
            scheduler::run(&config, &clip, &stop, args.seed)?;
        }
        Command::Simulate(args) => {
            let clip = audio::load_wav(&args.file)?;
            let config = scheduler_config(
                args.min_interval,
                args.max_interval,
                args.min_clip_ms,
                args.max_clip_ms,
                1000,
                args.volume,
                args.fade_ms,
            )?;

            let report = scheduler::simulate(&config, &clip, args.events, args.seed)?;
            if let Some(parent) = args.output.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("could not create {}", parent.display()))?;
            }
            let json = serde_json::to_string_pretty(&report)
                .context("could not serialize simulation report")?;
            std::fs::write(&args.output, json)
                .with_context(|| format!("could not write {}", args.output.display()))?;
            println!(
                "Wrote scheduler simulation report to {}",
                args.output.display()
            );
        }
    }
    Ok(())
}
