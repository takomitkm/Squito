#!/usr/bin/env python3
"""Validate Squito's offline stereo renders without requiring an audio device."""
from __future__ import annotations
import argparse
import json
import math
import struct
import wave
from pathlib import Path


def read_wav(path: Path):
    with wave.open(str(path), "rb") as wav:
        channels = wav.getnchannels()
        rate = wav.getframerate()
        width = wav.getsampwidth()
        frames = wav.getnframes()
        raw = wav.readframes(frames)
    if channels != 2 or width != 2:
        raise SystemExit(f"{path}: expected 2-channel 16-bit PCM, got channels={channels}, width={width}")
    values = struct.unpack("<" + "h" * (len(raw) // 2), raw)
    left = [v / 32768.0 for v in values[0::2]]
    right = [v / 32768.0 for v in values[1::2]]
    return rate, left, right


def rms(values):
    if not values:
        return 0.0
    return math.sqrt(sum(x * x for x in values) / len(values))


def metrics(path: Path):
    rate, left, right = read_wav(path)
    return {
        "file": path.name,
        "sample_rate": rate,
        "frames": len(left),
        "duration_seconds": round(len(left) / rate, 6),
        "left_rms": rms(left),
        "right_rms": rms(right),
        "left_peak": max(abs(x) for x in left),
        "right_peak": max(abs(x) for x in right),
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--directory", type=Path, default=Path("test-output"))
    parser.add_argument("--report", type=Path, default=Path("test-output/validation.json"))
    args = parser.parse_args()

    paths = {name: args.directory / f"{name}.wav" for name in ("left", "center", "right", "sweep")}
    report = {name: metrics(path) for name, path in paths.items()}

    left = report["left"]
    assert left["left_rms"] > 1e-4, "left render is silent"
    assert left["right_rms"] < max(1e-5, left["left_rms"] * 1e-4), "hard-left render leaks into right channel"

    right = report["right"]
    assert right["right_rms"] > 1e-4, "right render is silent"
    assert right["left_rms"] < max(1e-5, right["right_rms"] * 1e-4), "hard-right render leaks into left channel"

    center = report["center"]
    assert center["left_rms"] > 1e-4, "center render is silent"
    ratio = center["left_rms"] / max(center["right_rms"], 1e-12)
    assert 0.995 <= ratio <= 1.005, f"center channel RMS differs: ratio={ratio}"

    rate, sweep_left, sweep_right = read_wav(paths["sweep"])
    window = max(1, len(sweep_left) // 10)
    start_left = rms(sweep_left[:window])
    start_right = rms(sweep_right[:window])
    end_left = rms(sweep_left[-window:])
    end_right = rms(sweep_right[-window:])
    assert start_left > start_right * 5, "sweep does not start on the left"
    assert end_right > end_left * 5, "sweep does not end on the right"
    report["sweep_direction_check"] = {
        "start_left_rms": start_left,
        "start_right_rms": start_right,
        "end_left_rms": end_left,
        "end_right_rms": end_right,
        "sample_rate": rate,
        "passed": True,
    }

    for item in report.values():
        if isinstance(item, dict) and "left_peak" in item:
            assert item["left_peak"] <= 1.0 and item["right_peak"] <= 1.0, "clipping detected"

    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2), encoding="utf-8")
    print(json.dumps(report, indent=2))
    print("Virtual stereo validation: PASS")


if __name__ == "__main__":
    main()
