# Agent instructions for Squito

## Current scope

- Target Windows 11 x64 only.
- Keep the application headless and explicitly user-launched.
- Current slice is one-shot WAV playback plus offline stereo rendering.
- Identify the default output as `Headphones` or `Headset` using CPAL `DeviceDescription` metadata; use conservative name matching only for `Unknown`.
- Refuse playback when the endpoint is not positively classified.
- Keep device classification, PCM rendering, and output-stream code separated.

## Out of scope unless explicitly requested

- macOS, Linux, Android, or iOS adapters.
- Random playback scheduling or headphone hot-plug monitoring.
- GUI, tray UI, service installation, scheduled tasks, auto-start, hidden persistence, process injection, or privilege escalation.

## Validation

- Run `cargo test --all-targets` and `cargo clippy --all-targets`.
- Use `squito render` to generate deterministic stereo WAV files without opening an audio device.
- Validate hard-left, center, hard-right, and left-to-right sweep output using channel RMS/peak metrics.
- Do not claim physical playback or driver metadata has been tested when no physical audio endpoint is available.
- Use `scripts/fetch_asset.ps1` to fetch the licensed source sound (CC BY-SA 4.0, Wikimedia Commons); preserve `ASSETS.md` and its attribution/license information when changing the asset.
- Keep GitHub Actions producing the Windows x64 ZIP and its `validation.json` report.
