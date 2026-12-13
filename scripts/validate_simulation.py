#!/usr/bin/env python3
"""Validate the scheduler simulation JSON report produced by `squito simulate`.

Checks that every randomized event plan falls inside the configured bounds, that
no plan is invalid, that events never overlap, and that every supported panning
pattern was exercised. Pure data validation: it does not open an audio device or
pretend that physical endpoints were tested.
"""
from __future__ import annotations
import argparse
import json
from pathlib import Path

PATTERNS = ("static_left", "static_right", "left_to_right", "right_to_left", "center_jitter")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--report", type=Path, default=Path("test-output/scheduler-simulation.json"))
    parser.add_argument("--events", type=int, default=1000)
    args = parser.parse_args()

    report = json.loads(args.report.read_text(encoding="utf-8"))

    assert report["events"] == args.events, (
        f"simulation produced {report['events']} events, expected exactly {args.events}; "
        "a shortfall means the countdown timeline stalled"
    )
    assert report["invalid_plans"] == 0, f"invalid plans: {report['invalid_plans']}"
    assert report["overlaps"] == 0, f"overlapping events: {report['overlaps']}"

    cfg = report["config"]
    intervals = report["intervals_ms"]
    assert intervals["count"] == report["events"], "interval count != event count"
    assert intervals["min"] >= cfg["min_interval_ms"], (
        f"interval min {intervals['min']} below configured {cfg['min_interval_ms']}"
    )
    assert intervals["max"] <= cfg["max_interval_ms"], (
        f"interval max {intervals['max']} above configured {cfg['max_interval_ms']}"
    )

    clips = report["clip_duration_ms"]
    assert clips["count"] == report["events"], "clip count != event count"
    assert clips["min"] >= cfg["min_clip_ms"], (
        f"clip min {clips['min']} below configured {cfg['min_clip_ms']}"
    )
    assert clips["max"] <= cfg["max_clip_ms"], (
        f"clip max {clips['max']} above configured {cfg['max_clip_ms']}"
    )

    # Every source segment must lie inside the WAV frame range. The reported
    # maximum offset came from a plan whose clip is at least min_clip_ms long,
    # so offset_max + min_clip_frames <= source_frames must hold for every plan.
    source_frames = report["source_frames"]
    offset = report["source_offset"]
    assert offset["min"] >= 0, "source offset below zero"
    min_clip_frames = cfg["min_clip_ms"] * report["sample_rate"] // 1000
    assert offset["max"] + min_clip_frames <= source_frames, (
        f"source offset {offset['max']} plus minimum clip {min_clip_frames} exceeds "
        f"source length {source_frames}"
    )
    assert len(offset["histogram"]) == offset["bucket_count"], "histogram bucket count mismatch"
    assert sum(offset["histogram"]) == report["events"], "histogram does not cover all events"

    # All pan values must be within [-1, 1].
    assert report["pan_min"] >= -1.0 and report["pan_max"] <= 1.0, (
        f"pan range [{report['pan_min']}, {report['pan_max']}] outside [-1, 1]"
    )

    patterns = report["pan_patterns"]
    total_patterns = sum(patterns[name] for name in PATTERNS)
    assert total_patterns == report["events"], "pattern counts do not sum to event count"
    missing = [name for name in PATTERNS if patterns[name] == 0]
    assert not missing, f"patterns never generated: {missing}"

    print(f"Scheduler simulation validation: PASS ({report['events']} events, "
          f"{report['intervals_ms']['mean']:.1f} ms mean interval, "
          f"{report['clip_duration_ms']['mean']:.1f} ms mean clip)")


if __name__ == "__main__":
    main()
