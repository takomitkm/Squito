# Agent instructions for Squito

## Current scope

- Target Windows 11 x64 only.
- Keep the application headless and explicitly user-launched.
- Current slice is a continuous randomized scheduler plus one-shot WAV playback and offline stereo rendering.
- Identify the default output as `Headphones` or `Headset` using CPAL `DeviceDescription` metadata; use conservative name matching only for `Unknown`.
- Open the output stream on the concrete endpoint ID that was classified. Do not build it from CPAL's default-output handle, which follows the default role if it changes.
- Refuse playback when the endpoint is not positively classified; pause the scheduler when the endpoint disappears.
- Register the Ctrl+C handler only in commands that observe the stop flag (`play`, `run`).
- Keep device classification, PCM rendering, scheduler planning, and output-stream code separated.
- Scheduler timing uses `Instant` (monotonic), never the wall clock.
- Scheduling, panning, and clip selection are deterministic and independent of real audio hardware; validate them with unit tests and the `simulate` command.

## Out of scope unless explicitly requested

- macOS, Linux, Android, or iOS adapters.
- GUI, tray UI, service installation, scheduled tasks, auto-start, hidden persistence, process injection, or privilege escalation.
- Driver installation, network communication, or manipulation of other processes' audio.

## Validation

- Run `cargo test --all-targets` and `cargo clippy --all-targets`.
- Use `squito render` to generate deterministic stereo WAV files without opening an audio device.
- Use `squito simulate` to generate a deterministic scheduler report without opening an audio device or waiting on real time. It drives the same state machine on a synthetic timeline, so it also checks that a countdown fires only after its full interval and only once.
- Validate hard-left, center, hard-right, and left-to-right sweep output using channel RMS/peak metrics.
- Validate the scheduler report (interval/clip bounds, source-offset range, pan bounds, pattern coverage, invalid/overlap counts) with `scripts/validate_simulation.py`.
- Do not claim physical playback, driver metadata, or live hot-plug behavior has been tested when no physical audio endpoint is available.
- Use `scripts/fetch_asset.ps1` to fetch the licensed source sound (CC BY-SA 4.0, Wikimedia Commons); preserve `ASSETS.md` and its attribution/license information when changing the asset.
- Keep GitHub Actions producing the Windows x64 ZIP and its `validation.json` and `scheduler-simulation.json` reports.
