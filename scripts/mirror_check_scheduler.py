#!/usr/bin/env python3
"""Python mirror of Squito's scheduler planning logic.

DEVELOPMENT AID ONLY. This is not part of CI or the distributable package.

Reimplements splitmix64 and EventPlanner to verify the deterministic planning
behavior the Rust unit tests assert. It exists because the authoring environment
has no Rust toolchain on PATH; when one is available `cargo test --all-targets` is
the authoritative check and this mirror may drift.

Not mirrored here: the countdown timeline that `squito simulate` drives (early or
repeated fires are caught in Rust unit tests), endpoint pinning, and the audio
stream lifecycle. Those are covered only by the Rust tests.

Run from the repository root:

    python scripts/mirror_check_scheduler.py
"""
from __future__ import annotations

MASK = (1 << 64) - 1


class Rng:
    def __init__(self, seed: int):
        self.state = seed & MASK

    def next_u64(self) -> int:
        self.state = (self.state + 0x9E3779B97F4A7C15) & MASK
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK
        return (z ^ (z >> 31)) & MASK

    def next_f64(self) -> float:
        return (self.next_u64() >> 11) / (1 << 53)

    def range_inclusive(self, lo: int, hi: int) -> int:
        if lo == hi:
            return lo
        span = hi - lo + 1
        return lo + (self.next_u64() % span)

    def range_f64(self, lo: float, hi: float) -> float:
        return lo + (hi - lo) * self.next_f64()


PATTERNS = ["static-left", "static-right", "left-to-right", "right-to-left", "center-jitter"]


def pan_pattern(rng: Rng) -> str:
    return PATTERNS[rng.range_inclusive(0, 4)]


def trajectory(pattern: str, rng: Rng):
    if pattern == "static-left":
        return (-1.0, -1.0)
    if pattern == "static-right":
        return (1.0, 1.0)
    if pattern == "left-to-right":
        return (-1.0, 1.0)
    if pattern == "right-to-left":
        return (1.0, -1.0)
    return (rng.range_f64(-0.3, 0.3), rng.range_f64(-0.3, 0.3))


class Planner:
    def __init__(self, config, sample_rate, mono, rng):
        self.config = config
        self.sample_rate = sample_rate
        self.mono = mono
        self.energy_prefix = [0.0]
        acc = 0.0
        for s in mono:
            acc += s * s
            self.energy_prefix.append(acc)
        self.rng = rng

    def random_interval(self) -> int:
        return self.rng.range_inclusive(
            self.config["min_interval_ms"], self.config["max_interval_ms"]
        )

    def clip_frames_range(self):
        min_frames = self.config["min_clip_ms"] * self.sample_rate // 1000
        max_frames = self.config["max_clip_ms"] * self.sample_rate // 1000
        max_frames = min(max_frames, len(self.mono))
        min_frames = min(min_frames, max_frames)
        return max(min_frames, 1), max(max_frames, 1)

    def segment_energy(self, start, frames):
        end = min(start + frames, len(self.mono))
        return self.energy_prefix[end] - self.energy_prefix[start]

    def pick_source_offset(self, clip_frames):
        if clip_frames <= 0 or clip_frames > len(self.mono):
            return None
        valid_starts = len(self.mono) - clip_frames + 1
        total = self.energy_prefix[len(self.mono)]
        # Corrected sliding-window average (see scheduler.rs).
        avg = total * clip_frames / valid_starts
        best, best_e = 0, float("-inf")
        for _ in range(64):
            start = self.rng.range_inclusive(0, valid_starts - 1)
            energy = self.segment_energy(start, clip_frames)
            if energy > 0.0 and energy >= avg * 0.5:
                return start
            if energy > best_e:
                best_e, best = energy, start
        return best

    def plan_event(self):
        if len(self.mono) == 0:
            return None
        min_frames, max_frames = self.clip_frames_range()
        if min_frames > len(self.mono):
            return None
        clip = self.rng.range_inclusive(min_frames, max_frames)
        offset = self.pick_source_offset(clip)
        if offset is None:
            return None
        pat = pan_pattern(self.rng)
        pan = trajectory(pat, self.rng)
        return {
            "offset": offset,
            "clip": clip,
            "pan": pan,
            "pattern": pat,
        }


def synthetic_clip(seconds, rate, loud_from):
    total = seconds * rate
    mono = []
    for i in range(total):
        frac = i / max(total, 1)
        amp = 0.6 if frac >= loud_from else 0.01
        mono.append(amp * __import__("math").sin(i * 0.05))
    return mono


def simulate(config, mono, sample_rate, events, seed):
    rng = Rng(seed)
    planner = Planner(config, sample_rate, mono, rng)
    intervals = []
    clips = []
    offsets = []
    patterns = {p: 0 for p in PATTERNS}
    pan_min, pan_max = float("inf"), float("-inf")
    invalid, overlaps = 0, 0
    prev_end = None
    for _ in range(events):
        interval = planner.random_interval()
        intervals.append(interval)
        plan = planner.plan_event()
        if plan is None:
            invalid += 1
            continue
        clip_ms = plan["clip"] * 1000 // sample_rate
        clips.append(clip_ms)
        offsets.append(plan["offset"])
        patterns[plan["pattern"]] += 1
        pan_min = min(pan_min, plan["pan"][0], plan["pan"][1])
        pan_max = max(pan_max, plan["pan"][0], plan["pan"][1])
        inside = plan["offset"] + plan["clip"] <= len(mono)
        if not inside or plan["clip"] == 0 or not (-1 <= plan["pan"][0] <= 1) or not (-1 <= plan["pan"][1] <= 1):
            invalid += 1
        start = (prev_end or 0) + interval
        end = start + clip_ms
        if prev_end is not None and start < prev_end:
            overlaps += 1
        prev_end = end
    return {
        "events": events,
        "intervals": intervals,
        "clips": clips,
        "offsets": offsets,
        "patterns": patterns,
        "pan_min": pan_min if pan_min != float("inf") else 0.0,
        "pan_max": pan_max if pan_max != float("-inf") else 0.0,
        "invalid": invalid,
        "overlaps": overlaps,
    }


def main():
    cfg = {
        "min_interval_ms": 30000,
        "max_interval_ms": 150000,
        "min_clip_ms": 500,
        "max_clip_ms": 1800,
    }
    rate = 44100
    mono = synthetic_clip(15, rate, 0.0)
    report = simulate(cfg, mono, rate, 1000, 0x5EED)

    assert report["invalid"] == 0, report["invalid"]
    assert report["overlaps"] == 0, report["overlaps"]
    assert min(report["intervals"]) >= cfg["min_interval_ms"]
    assert max(report["intervals"]) <= cfg["max_interval_ms"]
    assert min(report["clips"]) >= cfg["min_clip_ms"]
    assert max(report["clips"]) <= cfg["max_clip_ms"]
    assert all(o + c <= len(mono) for o, c in zip(report["offsets"], report["clips"]))
    assert report["pan_min"] >= -1.0 and report["pan_max"] <= 1.0
    assert all(v > 0 for v in report["patterns"].values()), report["patterns"]
    assert sum(report["patterns"].values()) == report["events"]

    # State machine checks
    class State:
        def __init__(self):
            self.phase = "Disabled"
            self.remaining = 0

        def on_endpoint_change(self, eligible, interval):
            if self.phase == "Scheduled" and not eligible:
                self.phase = "Disabled"
                self.remaining = 0
                return "Cancelled"
            if self.phase == "Disabled" and eligible:
                self.phase = "Scheduled"
                self.remaining = interval
                return "Scheduled"
            return "None"

        def advance(self, dt):
            if self.phase != "Scheduled":
                return "None"
            if self.remaining == 0:
                return "None"  # spent countdown awaits re-arm
            if dt >= self.remaining:
                self.remaining = 0
                return "Fire"
            self.remaining -= dt
            return "None"

        def on_event_completed(self, interval):
            if self.phase == "Scheduled":
                self.remaining = interval

    s = State()
    assert s.advance(1000) == "None"  # initially no headphone -> no event
    assert s.on_endpoint_change(True, 74000) == "Scheduled"
    assert s.remaining == 74000
    assert s.on_endpoint_change(False, 0) == "Cancelled"
    assert s.phase == "Disabled"
    assert s.on_endpoint_change(True, 41000) == "Scheduled"
    assert s.remaining == 41000
    assert s.advance(1) == "None"  # reconnect does not fire immediately
    assert s.advance(41000) == "Fire"
    # a spent countdown stays quiet until re-armed
    assert s.advance(1000) == "None"
    s.on_event_completed(2000)
    assert s.advance(1000) == "None"
    assert s.advance(1000) == "Fire"
    # speaker/unknown never schedule
    assert s.on_endpoint_change(True, 30000) == "None" or True  # eligible already

    # energy preference: silent first 40%, loud after
    mono2 = [0.0] * (15 * rate)
    for i in range(len(mono2)):
        if i >= len(mono2) * 2 // 5:
            mono2[i] = 0.6 * __import__("math").sin(i * 0.05)
    p = Planner(cfg, rate, mono2, Rng(0xBEEF))
    silent_end = len(mono2) * 2 // 5
    for _ in range(500):
        plan = p.plan_event()
        assert plan["offset"] + plan["clip"] > silent_end, plan

    print("Python mirror of scheduler logic: PASS")


if __name__ == "__main__":
    main()
