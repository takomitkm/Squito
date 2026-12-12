# Virtual validation plan

Squito's first acceptance path is deterministic and does not require a physical audio device.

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
| Packaging | GitHub Actions | Windows x64 executable + source asset + WAV checks + JSON metrics ZIP |

## CI output

The workflow renders `left.wav`, `center.wav`, `right.wav`, and `sweep.wav`, then runs:

```powershell
python scripts/validate_outputs.py --directory test-output --report test-output/validation.json
```

The JSON report records sample rate, duration, frame count, per-channel RMS, peak levels, and sweep direction checks. The workflow uploads `Squito-windows-x64.zip` as an Actions artifact. A `v*` tag also publishes the ZIP as a GitHub Release asset.

## Limitations

- Synthetic `DeviceType` values test Squito's classifier logic, not whether every physical Windows driver reports correct endpoint metadata.
- Offline PCM rendering validates channel data, not speakers, headphone transducers, acoustic loudness, or perceived spatial movement.
- CI compiles the Windows backend but does not open a real audio endpoint.
- A later hardware pass is still needed for real WASAPI playback and driver-specific endpoint classification.

## Local verification performed while preparing this source archive

The Python WAV validator was exercised against four synthetic 44.1 kHz stereo PCM16 files. It reported `Virtual stereo validation: PASS` and generated a JSON metrics report. Rust compilation and `cargo test` were not run in this environment because the Rust toolchain is not installed; GitHub Actions will perform those checks after the source is pushed to the repository.
