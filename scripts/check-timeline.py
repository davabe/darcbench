"""Independent end-to-end check for report --timeline on a test recording.

Use the original event timestamps and signed cycle membership directly.
This test reads the whole set of telemetry ticks for transparent comparisons.
Production reads the log incrementally. Run only on fixtures or local runs.
"""
from bisect import bisect_left
import json
from pathlib import Path
from statistics import median
import sys


def cycle_memory(bundle: dict, ticks: list[dict]):
    run = bundle["run"]
    windows = bundle["telemetry"].get("cycle_windows", [])
    size = len(windows) // 3
    attempts = bundle["modules"]
    plan = run["modules"]
    if (size < 3 or run["state"] != "completed" or run.get("stopped_because") is not None
            or not plan or len(attempts) != len(windows) * len(plan)
            or bundle["telemetry"].get("agent_rss") is None):
        return None
    minima, counts = [], []
    for i, w in enumerate(windows):
        for j, expected in enumerate(plan):
            value = attempts[i * len(plan) + j]
            if (value["module"] != expected or value["cycle"] != i
                    or value["status"] != "completed" or value.get("error") is not None):
                return None
        samples = [t.get("agent_rss_bytes") for t in ticks[w["start"]:w["end"]]]
        if len(samples) < 3 or any(x is None or x <= 0 or x % 1024 for x in samples):
            return None
        minima.append(min(samples))
        counts.append(len(samples))
    return dict(cycles=len(windows), group_cycles=size, min_ticks=min(counts), max_ticks=max(counts),
                opening_mib=median(minima[:size]) / (1 << 20),
                closing_mib=median(minima[-size:]) / (1 << 20))


def external_activity(ticks, assigned, threshold):
    """Group selected tick indices without using timestamps as array indices."""
    available = {
        i: tick.get("cpu_external_busy_pct", 0.0)
        for i, tick in enumerate(ticks)
        if not tick.get("cpu_unavailable") and not tick.get("cpu_external_unavailable")
    }
    hits = [i for i, pct in available.items() if pct > threshold]
    starts = [i for i in hits if available.get(i - 1, 0.0) <= threshold]
    ends = [i for i in hits if available.get(i + 1, 0.0) <= threshold]
    assert len(starts) == len(ends)

    def group(start, end):
        peak = max(range(start, end + 1), key=available.get)
        times = [t["mono_ms"] for t in ticks[start:end + 1]]
        return dict(
            first_tick=start, last_tick=end, first_ms=times[0], last_ms=times[-1],
            max_gap_ms=max((b - a for a, b in zip(times, times[1:])), default=0),
            peak_tick=peak, peak_ms=ticks[peak]["mono_ms"], peak_pct=available[peak],
            peak_cycle=assigned.get(peak),
        )

    groups = [group(start, end) for start, end in zip(starts[:256], ends[:256])]
    result = dict(above_pct=threshold, available_ticks=len(available), above_ticks=len(hits),
                  total_groups=len(starts), groups=groups)
    if len(starts) > len(groups):
        highest = max(hits, key=available.get)
        position = bisect_left(ends, highest)
        if position >= len(groups):
            result["unlisted_maximum"] = dict(
                group_number=position + 1, group=group(starts[position], ends[position])
            )
    return result


def check_timeline(directory: Path, view: dict, external_above=None) -> None:
    if not __debug__:
        raise RuntimeError("assertions required")
    bundle = json.loads((directory / "bundle.json").read_bytes())
    duration = bundle["run"]["duration_ms"]
    with (directory / "events.ndjson").open("rb") as events:
        ticks = [e for e in map(json.loads, events) if e["type"] == "module.telemetry"]
    assert len(ticks) == bundle["telemetry"]["samples"]
    if not ticks or not view["telemetry_recomputed"]:
        assert view.get("timeline") is None
        return

    actual = view["timeline"]
    assert actual.get("cycle_rss") == cycle_memory(bundle, ticks)
    width = max(5, (duration + 95_999) // 96_000) * 1000
    times = [t["mono_ms"] for t in ticks]
    assert 0 <= times[0] <= times[-1] <= duration
    assert (actual["ticks"], actual["duration_ms"], actual["window_ms"]) == (len(ticks), duration, width)
    gap = max(zip(times, times[1:]), key=lambda ab: ab[1] - ab[0], default=None)
    assert actual["longest_gap"] == (None if gap is None else dict(start_ms=gap[0], end_ms=gap[1]))
    assigned = {
        index: cycle["cycle"]
        for cycle in bundle["telemetry"].get("cycle_windows", [])
        for index in range(cycle["start"], cycle["end"])
    }
    if external_above is None:
        assert "external_cpu" not in actual
    else:
        assert 0.0 <= external_above <= 100.0
        assert actual["external_cpu"] == external_activity(ticks, assigned, external_above)
    starts = [bisect_left(times, start) for start in range(0, max(1, duration), width)]
    ends = [*starts[1:], len(times)]
    assert len(actual["windows"]) == len(starts) <= 96

    for first, end, w in zip(starts, ends, actual["windows"]):
        batch = ticks[first:end]
        assert w["ticks"] == len(batch)
        assert w["first_ms"] == (times[first] if batch else None)
        assert w["last_ms"] == (times[end - 1] if batch else None)
        cycles = [assigned[i] for i in range(first, end) if i in assigned]
        assert w["cycle_ticks"] == len(cycles)
        assert w["first_cycle"] == min(cycles, default=None)
        assert w["last_cycle"] == max(cycles, default=None)
        assert w["partial_margin_ticks"] == sum(t.get("cpu_critical_margin_partial", False) for t in batch)

        def observed(key, values):
            expected = dict(n=len(values), min=min(values), max=max(values)) if values else None
            assert w[key] == expected, (key, first, end)

        cpu = [t for t in batch if not t.get("cpu_unavailable")]
        for key in ("cpu_busy_pct", "cpu_steal_pct"):
            observed(key, [t[key] for t in cpu])
        observed("cpu_external_busy_pct", [
            t.get("cpu_external_busy_pct", 0.0) for t in cpu if not t.get("cpu_external_unavailable")
        ])
        for key in ("cpu_freq_mhz", "cpu_temp_c", "cpu_critical_margin_c"):
            observed(key, [t[key] for t in batch if t.get(key) is not None])
        observed("agent_rss_mib", [
            t["agent_rss_bytes"] / (1024 * 1024) for t in batch if t.get("agent_rss_bytes") is not None
        ])


if __name__ == "__main__":
    check_timeline(Path(sys.argv[1]), json.loads(Path(sys.argv[2]).read_bytes()),
                   float(sys.argv[3]) if len(sys.argv) == 4 else None)
