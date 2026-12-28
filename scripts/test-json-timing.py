#!/usr/bin/env python3
"""No-load fixtures for the private JSON timing diagnostic."""
from pathlib import Path
import runpy
import unittest

lab = runpy.run_path(str(Path(__file__).with_name("study-json-timing.py")))


def fixture():
    records = []
    for batch, arm in enumerate("ABBABAAB"):
        for index in range(9):
            ms = 900 if index < 2 else 120 if index in (2, 4, 6) else 100
            t = dict.fromkeys(lab["COUNTERS"])
            if arm == "B":
                t.update(thread_cpu_ns=90_000_000, migrations=0)
            t.update(wall_ns=ms * 10**6, window_ns=(ms + (arm == "B")) * 10**6)
            records.append(dict(schema="darcbench.json-timing/1", version="1.2.1",
                                batch=batch, index=index, arm=arm, operations=2048,
                                warmup=index < 2, timing=t, peak_c=50, margin_c=45))
    return [*records, {"complete": True}]


class Timing(unittest.TestCase):
    def test_wait_and_extra_cpu_can_have_identical_wall_times(self):
        rows = fixture()
        wait = lab["analyse"](rows)
        self.assertEqual(len(wait["batches"]), 8)
        first = wait["batches"][1]["diagnostic"]
        self.assertEqual(first["slow_count"], 3)
        self.assertEqual(first["switches"], 5)
        self.assertEqual(first["missing"]["migrations"], 0)
        self.assertEqual(first["missing"]["start_khz"], 7)
        self.assertAlmostEqual(first["gap_fraction"], 1/6)
        self.assertEqual(first["contrast"], dict(wall_ms=20, thread_cpu_ms=0, residual_ms=20))
        for r in rows[:-1]:
            if r["arm"] == "B" and r["timing"]["wall_ns"] == 120_000_000:
                r["timing"]["thread_cpu_ns"] += 20_000_000
        extra = lab["analyse"](rows)["batches"][1]["diagnostic"]
        self.assertEqual(extra["contrast"], dict(wall_ms=20, thread_cpu_ms=20, residual_ms=0))

    def test_adjacent_pairs_preserve_sign_and_exclude_warmups(self):
        result = lab["analyse"](fixture())
        self.assertEqual(len(result["paired_b_over_a_minus_one"]), 4)
        for pair in result["paired_b_over_a_minus_one"]:
            self.assertEqual(pair["median_wall_ms"], 0)
            self.assertAlmostEqual(pair["median_window_ms"], 0.01)

    def test_missing_or_inconsistent_clock_cannot_support_attribution(self):
        for value in (None, 0, 200_000_000):
            rows = fixture()
            rows[12]["timing"]["thread_cpu_ns"] = value
            d = lab["analyse"](rows)["batches"][1]["diagnostic"]
            self.assertIsNone(d["contrast"])
            self.assertEqual(d["invalid_cpu"] + d["missing"]["thread_cpu_ns"], 1)

    def test_no_interior_split_for_a_lone_extreme(self):
        times = [dict.fromkeys(lab["COUNTERS"]) | dict(wall_ns=n, thread_cpu_ns=1)
                 for n in [1, 2, 2, 2, 2, 2, 100]]
        d = lab["decompose"](times)
        self.assertEqual(d["gap_fraction"], 0)
        self.assertIsNone(d["contrast"])

    def test_reject_incomplete_mixed_unsafe_and_reordered_traces(self):
        for change in (dict(operations=1), dict(warmup=True), dict(arm="B"), dict(index=5),
                       dict(batch=False), dict(version="unknown"), dict(peak_c=85),
                       dict(margin_c=5), dict(peak_c=float("nan"))):
            rows = fixture()
            rows[3].update(change)
            self.assertRaises(ValueError, lab["analyse"], rows)
        for change in (dict(thread_cpu_ns=1), dict(window_ns=1), dict(wall_ns=True)):
            rows = fixture()
            rows[3]["timing"].update(change)
            self.assertRaises(ValueError, lab["analyse"], rows)
        self.assertRaises(ValueError, lab["analyse"], fixture()[:-1])
        self.assertRaises(ValueError, lab["analyse"], fixture() + fixture())
        self.assertRaises(ValueError, lab["unique"], [("x", 1), ("x", 1)])


if __name__ == "__main__":
    unittest.main()
