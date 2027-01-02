"""Independent storage 4.0 calibration and quota replay on local test runs.

Read just the saved bundle and diagnostics. No storage workloads are launched.
Use exact fractions and charge all three probes even when one clock is extreme.
"""
from fractions import Fraction
import json
from pathlib import Path
from statistics import median
import sys


MIB = 1 << 20
# Shape order is part of the seeded offset contract. The write allowance
# is expressed in quarters of 600 MiB/s times the target window.
QUARTERS = {
    "sequential_read.qd1": 0,
    "sequential_write.qd1": 8,
    "random_read_4k.qd1": 0,
    "random_read_4k.qd16": 0,
    "random_write_4k.qd1": 1,
    "random_write_4k.qd16": 6,
    "random_mixed_4k.qd16": 4,
    "latency_fsync.mean": 1,
}


def replay(key, target_ms, row):
    depth = 16 if key.endswith(".qd16") else 1
    block = MIB if key.startswith("sequential") else 4096
    tail = depth == 1 and key.startswith("random")
    share = 600 * MIB * target_ms // 1000
    cap = 2048 if block == MIB else 131072
    if QUARTERS[key]:
        cap = min(cap, share * QUARTERS[key] // (4 * block * depth) * depth)
    assert row["synchronous_jobs"] == depth and row["phase_operation_limit"] == cap
    assert row["ramp_operations"] == min(64, cap)
    sizes = row["probe_batches"]
    clocks = row["probe_elapsed_ns"]
    assert len(clocks) == len(sizes) == row["probe_count"]
    assert 3 <= len(clocks) <= 45 and len(clocks) % 3 == 0
    assert all(type(n) is int and n > 0 for n in [row["ramp_elapsed_ns"], *clocks, *sizes])
    assert sum(sizes) == row["probe_operations"] <= cap

    ns = target_ms * 1_000_000
    size = 16 if tail else depth
    limited = False
    for i in range(0, len(clocks), 3):
        assert sizes[i:i+3] == [size] * 3
        t = median(clocks[i:i+3])
        batches = size // depth
        projection = Fraction(ns * batches, t)
        if t * 4 < ns:
            next_batches = max(2 * batches, min(16 * batches, projection // 4))
            room = (cap - sum(sizes[:i+3])) // (3 * depth)
            limited |= next_batches > room
            if room >= 2 * batches:
                size = min(room, next_batches) * depth
                continue
        assert i == len(clocks) - 3
        projected = max(1, int(projection + Fraction(1, 2))) * depth
        selected = min(projected, cap)
        reason = "target"
        if projected >= cap:
            limited, reason = True, "phase_limit"
        elif tail and projected < 100:
            if Fraction(100 * t, size) <= 4 * ns:
                selected, reason = 100, "tail_floor"
            else:
                reason = "slow_tail"
        assert row["repetition_selection"] == reason
        assert row["operations_per_repetition"] == selected
        assert row["budget_limited"] is limited
        return dict(key=key, target_ms=target_ms, probe_count=len(sizes),
                    final_probe_operations=size, final_probe_elapsed_ns=clocks[-3:],
                    projected_operations=projected, operations_per_repetition=selected,
                    selection=reason, budget_limited=limited,
                    setup_ns=row["ramp_elapsed_ns"] + sum(clocks))
    raise AssertionError("missing confirmation group")


def mixed_writes(phase, attempt, ops):
    # Seed per synchronous worker. Skip the initial 512 buffer words,
    # then read every second draw after the random block index.
    step = 0x9E3779B97F4A7C15
    mask = (1 << 64) - 1

    def mix(n):
        n &= mask
        n = ((n ^ (n >> 30)) * 0xBF58476D1CE4E5B9) & mask
        n = ((n ^ (n >> 27)) * 0x94D049BB133111EB) & mask
        return n ^ (n >> 31)

    assert 0 < ops <= 131072 and ops % 16 == 0
    writes = 0
    for worker in range(16):
        tag = (6 << 56) | (phase << 48) | (attempt << 8) | worker
        seed = mix((0x0DA2C8E0C4A15EED ^ tag) + step)
        writes += sum(mix(seed + (514 + 2 * index) * step) % 100 >= 70
                      for index in range(ops // 16))
    return writes


def check_storage(module, diagnostic):
    if not __debug__:
        raise RuntimeError("assertions required")
    assert module["module"] == {"id": "storage.mixed", "version": "4.0.0"}
    ctx = module["context"]
    plan = ctx["plan"]
    assert plan["calibration_policy"] == "median_of_three_v1"
    records = ctx["io_counts"]
    assert records.keys() == QUARTERS.keys()
    warm, measured = plan["warmup_reps"], plan["measured_reps"]
    reps = warm + measured
    target = plan["target_rep_ms"]
    assert (warm, measured, target) in ((1, 5, 200), (2, 7, 300), (3, 11, 500))
    decisions = []
    spent = plan["fixture_bytes"]
    for key, quarters in QUARTERS.items():
        row = records[key]
        decision = replay(key, target, row)
        decisions.append(decision)
        n = decision["operations_per_repetition"]
        assert n == ctx["calibration"][key + ".operations"]
        total = row["ramp_operations"] + sum(row["probe_batches"]) + n * reps
        assert row["operations_all_phases"] == total
        if "mixed" in key:
            windows = [mixed_writes(2, i, n) for i in range(reps)]
            probes = sum(mixed_writes(1, i, k) for i, k in enumerate(row["probe_batches"]))
            writes = mixed_writes(0, 0, row["ramp_operations"]) + probes + sum(windows)
        else:
            windows = [n if quarters else 0] * reps
            writes = total if quarters else 0
        assert windows[warm:] == row["measured_write_counts"]
        assert row["writes_all_phases"] == writes
        payload = writes * (MIB if key.startswith("sequential") else 4096)
        assert payload == row["logical_write_bytes"]
        spent += payload
    assert spent == ctx["logical_write_bytes"] <= ctx["logical_write_limit_bytes"]
    assert ctx["logical_write_limit_bytes"] == plan["fixture_bytes"] + 5 * (600*MIB*target//1000) * (2+reps)
    assert decisions == diagnostic["storage_calibration"]


if __name__ == "__main__":
    folder = Path(sys.argv[1])
    bundle = json.loads((folder / "bundle.json").read_bytes())
    cycles = json.loads(Path(sys.argv[2]).read_bytes())["diagnostics"]["cycles"]
    storage, = [m for m in bundle["modules"] if m["module"]["id"] == "storage.mixed"]
    cycle, = cycles
    check_storage(storage, cycle)
    assert "<summary>Storage calibration</summary>" in (folder / "report.html").read_text(encoding="utf-8")
