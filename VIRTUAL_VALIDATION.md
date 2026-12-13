# Virtual validation plan

Squito's acceptance path is deterministic and does not require a physical audio device.

## Automated checks

| Area | Check | Expected result |
|---|---|---|
| Panning math | `pan = -1` | Right channel is silent |
| Panning math | `pan = 0` | Left and right gains are equal-power and equal |
| Panning math | `pan = +1` | Left channel is silent |
| Sweep | `-1 -> +1` | Early window is left-dominant; late window is right-dominant |
| Resampling | 44.1 kHz -> 48 kHz | Output frame count preserves duration within integer rounding |
| Device classifier | `Headphones`, `Headset` | Accepted |
| Device classifier | `Speaker`, `Handset` | Rejected |
| Device classifier | `Unknown` plus explicit headphone-like name | Accepted as best-effort fallback |
| Device classifier | `Unknown` plus generic audio name | Rejected |
| WAV output | Offline render | Stereo PCM16 WAV, no audio endpoint opened |
| Scheduler state | No headphone initially | No event scheduled |
| Scheduler state | Headphone appears | An event is scheduled |
| Scheduler state | Headphone disappears | Pending event cancelled |
| Scheduler state | Headphone reconnects | Fresh interval, never immediate replay |
| Scheduler state | Speaker becomes default | No event allowed |
| Scheduler state | Unknown generic endpoint | No event allowed |
| Scheduler randomness | Intervals | Stay within configured bounds |
| Scheduler randomness | Clip durations | Stay within configured bounds |
| Scheduler randomness | Source segments | Stay inside WAV frame range |
| Scheduler randomness | Pan values | Stay within `[-1, 1]` |
| Scheduler randomness | Pan patterns | All five patterns generated |
| Scheduler randomness | Sweep direction | Left-to-right increases; right-to-left decreases |
| Scheduler randomness | Repetition | Plans do not reuse a fixed interval or segment |
| Scheduler randomness | Overlap | Events never overlap |
| Scheduler timeline | Countdown | Fires only after the armed interval, exactly once |
| Scheduler timeline | Injected early/repeated countdown (red calibration) | Reported as invalid plan / overlap |
| Configuration | Zero interval, max below min, zero poll, volume above 0.20, fade above 250, clip longer than the source | Rejected, never clamped |
| Endpoint monitor | Appear, disappear, reconnect | One state transition reported per change |
| Playback endpoint | Default role changes mid-playback | Stream stays on the classified endpoint; it never follows the role |
| Packaging | GitHub Actions | Windows x64 executable + source asset + WAV checks + scheduler report + JSON metrics ZIP |

## CI output

The workflow renders `left.wav`, `center.wav`, `right.wav`, and `sweep.wav`, runs:

```powershell
python scripts/validate_outputs.py --directory test-output --report test-output/validation.json
```

then generates and validates a deterministic scheduler simulation:

```powershell
.\squito.exe simulate --file assets\sounds\mosquito-whine.wav --events 1000 --output test-output\scheduler-simulation.json
python scripts/validate_simulation.py --report test-output\scheduler-simulation.json --events 1000
```

The JSON reports record sample rate, duration, frame count, per-channel RMS, peak levels, sweep direction, interval/clip statistics, source-offset distribution, pan-pattern distribution, invalid-plan count, and overlap count. The workflow uploads `Squito-windows-x64.zip` as an Actions artifact. A `v*` tag also publishes the ZIP as a GitHub Release asset.

## Limitations

- Synthetic `DeviceType` values test Squito's classifier logic, not whether every physical Windows driver reports correct endpoint metadata.
- Offline PCM rendering validates channel data, not speakers, headphone transducers, acoustic loudness, or perceived spatial movement.
- Scheduler simulation validates planning logic and the device-eligibility state machine, including the countdown timeline, not real endpoint hot-plug events. The state transitions are driven deterministically in unit tests.
- CI compiles the Windows backend but does not open a real audio endpoint.
- A later hardware pass is still needed for real WASAPI playback, driver-specific endpoint classification, and live hot-plug behavior.

## Local verification performed while preparing this source archive

The Python WAV validator was exercised against four synthetic 44.1 kHz stereo PCM16 files. It reported `Virtual stereo validation: PASS` and generated a JSON metrics report. Rust compilation and `cargo test` were not run in this environment because the Rust toolchain is not installed; GitHub Actions will perform those checks after the source is pushed to the repository.
