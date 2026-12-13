# Squito
<img width="744" height="1084" alt="image" src="https://github.com/user-attachments/assets/843c5bd0-6c2b-431f-92fd-6de58a8503ab" />

A minimal, GUI-less Windows audio player prototype. Squito plays a short mosquito-buzz WAV through the current default output only when that endpoint is positively classified as **Headphones** or **Headset**. It supports equal-power stereo panning and continuous left/right sweeps.

This is the second implementation slice: **a continuous randomized scheduler**. The scheduler stays in the foreground until `Ctrl+C`, polls the default output endpoint, plays a short randomized clip at randomized intervals, and pauses whenever the endpoint stops being a recognized headphone. One-shot playback and offline stereo rendering remain available as `play` and `render`.

## Device recognition

Squito uses CPAL's structured `DeviceDescription` metadata. On Windows, CPAL's WASAPI backend reads the audio endpoint form-factor property and maps `Headphones` / `Headset` to structured device types. If the type is `Unknown`, Squito falls back to conservative device-name matching (`headphone`, `headset`, `earphone`, `earbud`, `耳机`, `耳麦`, `入耳`, `头戴`). Explicitly classified speakers and other non-headphone types are rejected.

If the current default endpoint is not recognized, playback is refused (or the scheduler pauses). This avoids guessing from a generic USB/Bluetooth audio device name. `squito devices` prints the available output devices and their classification.

When playback starts, the output stream is opened on the concrete endpoint that was classified, identified by its endpoint ID. CPAL's default-output handle follows the system default *role* if it changes; Squito does not, so an event can never be rerouted to an endpoint that was never classified (for example speakers).

## Commands

```powershell
# Inspect output endpoints and classification
.\Squito.exe devices

# Play once, centered (only if the default output is recognized as headphones/headset)
.\Squito.exe play --file assets\sounds\mosquito-whine.wav --pan 0

# Hard left / hard right
.\Squito.exe play --file assets\sounds\mosquito-whine.wav --pan -1
.\Squito.exe play --file assets\sounds\mosquito-whine.wav --pan 1

# Continuous left-to-right sweep
.\Squito.exe play --file assets\sounds\mosquito-whine.wav --pan-start -1 --pan-end 1

# Run the continuous randomized scheduler (until Ctrl+C)
.\Squito.exe run

# Render stereo data offline; does not open an output device
.\Squito.exe render --file assets\sounds\mosquito-whine.wav --output test-output\sweep.wav --pan-start -1 --pan-end 1
```

`--volume` is normalized digital amplitude and is limited to `0.20`; its default is `0.05` for `run` and `0.08` for `play`/`render`. This is not a calibrated sound-pressure limit: actual acoustic loudness depends on the endpoint, amplifier, and headphones. Start with the default and keep system/headphone volume low.

`Ctrl+C` stops playback and the scheduler. Only `play` and `run` install the Ctrl+C handler; the other commands keep the console default. Squito does not install a service, driver, startup entry, scheduled task, or hidden persistence mechanism.

## Continuous scheduler (`run`)

```powershell
.\Squito.exe run [options]
```

The process stays in the foreground, polls the default output endpoint every `--poll-ms`, and schedules events at random intervals. Options and defaults:

| Option | Default |
|---|---|
| `--min-interval` | 30 s |
| `--max-interval` | 150 s |
| `--min-clip-ms` | 500 |
| `--max-clip-ms` | 1800 |
| `--poll-ms` | 1000 |
| `--volume` | 0.05 |
| `--fade-ms` | 12 |
| `--seed` | (none) |

Invalid ranges are rejected rather than clamped. Behavior:

1. When the default endpoint is a recognized headphone, the first event is scheduled after a random interval.
2. After every completed event a fresh independent interval is drawn.
3. If the default endpoint stops being a headphone (or disappears), the pending event is cancelled and the scheduler pauses.
4. When a recognized headphone appears again, a fresh interval starts. The scheduler never replays immediately just because an endpoint reconnects.
5. Each event plays a randomized short segment of the source at a randomized stereo panning pattern, with equal-power panning and fade-in/fade-out envelopes to avoid clicks.

Timing uses `std::time::Instant` (monotonic), never the wall clock. Scheduling, panning, and clip selection are deterministic and independent of real audio hardware, so they are covered by unit tests and the `simulate` command. The simulation drives the same state machine on a synthetic timeline and checks that a countdown fires only after its full interval and only once, which is what keeps events from overlapping.

## Randomized sound selection

The source recording is 15 seconds long; each event plays a short clip (default 500–1800 ms). The scheduler:

- Selects a random valid source offset and a duration in the configured clip range.
- Prefers sections with sufficient signal energy, so it does not randomly select silence.
- Preserves the original sample rate and valid frame boundaries.
- Never modifies the original source asset.

The source is stereo; the existing loader downmixes it to mono before panning, so the mono-to-stereo equal-power panning is applied exactly once. See [ASSETS.md](ASSETS.md) for the source license.

## Build

Requires stable Rust and a Windows MSVC toolchain. Fetch the licensed test sound first (CC BY-SA 4.0, Wikimedia Commons; see [ASSETS.md](ASSETS.md)):

```powershell
./scripts/fetch_asset.ps1
cargo test --all-targets
cargo build --release --target x86_64-pc-windows-msvc
```

The app is headless: there is no GUI or tray application in this phase.

## Virtual acceptance without physical audio hardware

The code separates deterministic PCM rendering from device playback. GitHub Actions runs unit tests, renders four stereo WAV files, and generates a scheduler simulation report — all without opening an audio device:

- `left.wav`: right channel must be silent.
- `center.wav`: left/right RMS must match.
- `right.wav`: left channel must be silent.
- `sweep.wav`: early energy must be left-dominant and late energy right-dominant.
- `scheduler-simulation.json`: 1,000 deterministic event plans, validating interval bounds, clip bounds, source-offset range, pan bounds, pan-pattern coverage, invalid-plan count, and event overlap count.

The Python validator records sample rate, frame count, duration, channel RMS, peak amplitude, and sweep direction in `validation.json`, and a second validator checks the scheduler report. CI also runs pure classification tests with synthetic CPAL `DeviceType` values (`Headphones`, `Headset`, `Speaker`, `Unknown`), builds the Windows x64 executable, and publishes `Squito-windows-x64.zip` as a workflow artifact. Pushing a `v*` tag also creates a GitHub Release and attaches that ZIP. See [VIRTUAL_VALIDATION.md](VIRTUAL_VALIDATION.md) for the validation matrix and limitations.

These checks validate the software-generated PCM data, classification rules, scheduler planning logic, and Windows compilation. They **do not** prove that a particular physical audio driver reports the correct form factor, that a real endpoint can be opened, that the sound is acoustically convincing, or that the scheduler survives real device hot-plug. Those require later testing on real hardware.

## Scope boundaries

- Windows 11 x64 first; other operating systems are intentionally deferred.
- Current default output only; the scheduler polls the default endpoint but does not enumerate or switch to other endpoints.
- No GUI, tray UI, service installation, scheduled task, auto-start, hidden persistence, driver installation, network activity, process injection, or other-process audio manipulation.
- No network activity at runtime. The CI workflow downloads the licensed test asset (CC BY-SA 4.0, Wikimedia Commons) at build time.
