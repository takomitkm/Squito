# Squito
<img width="744" height="1084" alt="image" src="https://github.com/user-attachments/assets/843c5bd0-6c2b-431f-92fd-6de58a8503ab" />

A minimal, GUI-less Windows audio player prototype. Squito plays a short mosquito-buzz WAV through the current default output only when that endpoint is positively classified as **Headphones** or **Headset**. It supports equal-power stereo panning and continuous left/right sweeps.

This is the first implementation slice: **one-shot playback and offline stereo rendering**. Automatic device hot-plug monitoring, random scheduling, tray UI, startup registration, and macOS/Linux support are not included.

## Device recognition

Squito uses CPAL's structured `DeviceDescription` metadata. On Windows, CPAL's WASAPI backend reads the audio endpoint form-factor property and maps `Headphones` / `Headset` to structured device types. If the type is `Unknown`, Squito falls back to conservative device-name matching (`headphone`, `headset`, `earphone`, `earbud`, `耳机`, `耳麦`, `入耳`, `头戴`). Explicitly classified speakers and other non-headphone types are rejected.

If the current default endpoint is not recognized, playback is refused. This avoids guessing from a generic USB/Bluetooth audio device name. `squito devices` prints the available output devices and their classification.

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

# Render stereo data offline; does not open an output device
.\Squito.exe render --file assets\sounds\mosquito-whine.wav --output test-output\sweep.wav --pan-start -1 --pan-end 1
```

`--volume` is normalized digital amplitude and is limited to `0.20`; its default is `0.08`. This is not a calibrated sound-pressure limit: actual acoustic loudness depends on the endpoint, amplifier, and headphones. Start with the default and keep system/headphone volume low.

`Ctrl+C` stops playback. Squito does not install a service, driver, startup entry, scheduled task, or hidden persistence mechanism.

## Build

Requires stable Rust and a Windows MSVC toolchain. Fetch the licensed test sound first (CC BY-SA 4.0, Wikimedia Commons; see [ASSETS.md](ASSETS.md)):

```powershell
./scripts/fetch_asset.ps1
cargo test --all-targets
cargo build --release --target x86_64-pc-windows-msvc
```

The app is headless: there is no GUI or tray application in this phase.

## Virtual acceptance without physical audio hardware

The code separates deterministic PCM rendering from device playback. GitHub Actions runs unit tests and renders four stereo WAV files without opening an audio device:

- `left.wav`: right channel must be silent.
- `center.wav`: left/right RMS must match.
- `right.wav`: left channel must be silent.
- `sweep.wav`: early energy must be left-dominant and late energy right-dominant.

The Python validator records sample rate, frame count, duration, channel RMS, peak amplitude, and sweep direction in `validation.json`. CI also runs pure classification tests with synthetic CPAL `DeviceType` values (`Headphones`, `Headset`, `Speaker`, `Unknown`), builds the Windows x64 executable, and publishes `Squito-windows-x64.zip` as a workflow artifact. Pushing a `v*` tag also creates a GitHub Release and attaches that ZIP. See [VIRTUAL_VALIDATION.md](VIRTUAL_VALIDATION.md) for the validation matrix and limitations.

These checks validate the software-generated PCM data, classification rules, and Windows compilation. They **do not** prove that a particular physical audio driver reports the correct form factor, that a real endpoint can be opened, or that the sound is acoustically convincing. Those require later testing on real hardware.

## Scope boundaries

- Windows 11 x64 first; other operating systems are intentionally deferred.
- Current default output only; no live hot-plug watcher yet.
- No random scheduler or hidden background persistence.
- No network activity at runtime. The CI workflow downloads the licensed test asset (CC BY-SA 4.0, Wikimedia Commons) at build time.
