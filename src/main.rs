use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use squito::{audio, device, pan::PanSettings};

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
            audio::play_on_recognized_headphones(&clip, config)?;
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
    }
    Ok(())
}
