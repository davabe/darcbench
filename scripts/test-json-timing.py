#!/usr/bin/env python3
"""No-load fixtures for the private JSON timing diagnostic."""
from pathlib import Path
import runpy
import unittest

lab = runpy.run_path(str(Path(__file__).with_name("study-json-timing.py")))


def fixture(legacy=False):
    records = []
    for batch, arm in enumerate("ABBABAAB"):
        for index in range(9):
            ms = 900 if index < 2 else 120 if index in (2, 4, 6) else 100
            t = dict.fromkeys(lab["COUNTERS"])
            if arm == "B":
                t.update(thread_cpu_ns=90_000_000, migrations=0)
            t.update(wall_ns=ms * 10**6, window_ns=(ms + (arm == "B")) * 10**6)
            records.append(dict(schema="darcbench.json-timing/1" if legacy else "darcbench.json-timing/2",
                                version="1.2.1" if legacy else "4.0.0",
                                batch=batch, index=index, arm=arm, operations=2048,
                                warmup=index < 2, timing=t, peak_c=50, margin_c=45))
            if not legacy:
                records[-1].update(minor_faults=None if index < 2 else 0,
                                   rss_start_kib=10_000 if index < 2 else 4096,
                                   rss_end_kib=4096)
    return [*records, {"complete": True}]


def nested():
    rows = fixture()
    for row in rows[:-1]:
        row["schema"] = "darcbench.json-timing/3"
        t = row["timing"]
        use_clock = row["arm"] == "B"
        t.update(outer_ns=t["wall_ns"] + 100 if use_clock else None,
                 raw_ns=t["wall_ns"] + 500 if use_clock else None)
    return rows


class Timing(unittest.TestCase):
    def test_nested_clocks_account_for_both_directions_and_keep_the_inner_gate(self):
        rows = nested()
        rows[9]["timing"].update(thread_cpu_ns=2**55)  # warm-up
        t = rows[11]["timing"]
        t["thread_cpu_ns"] = t["raw_ns"]
        rows[12]["timing"].update(raw_ns=80_000_000)
        rows[13]["timing"].update(raw_ns=None)
        result = lab["analyse"](rows)
        self.assertEqual(result["schema"], "darcbench.json-timing/3")
        first = result["batches"][0]
        self.assertIn("memory", first)
        self.assertNotIn("diagnostic", first)
        d = result["batches"][1]["diagnostic"]
        self.assertIsNone(d["contrast"])
        self.assertEqual(d["invalid_cpu"], 1)
        c = d["clock_bracket"]
        self.assertEqual((c["raw_readings"], c["positive_cpu"], c["paired"]), (6, 7, 6))
        self.assertEqual((c["cpu_above_outer"], c["cpu_above_raw"], c["cpu_above_wall_within_raw"]), (1, 1, 1))
        self.assertEqual((c["raw_above_outer"], c["raw_below_wall"]), (5, 1))
        self.assertLess(c["median_wall_vs_raw_ppm"], c["median_outer_vs_raw_ppm"])
        self.assertLess(c["median_outer_vs_raw_ppm"], 0)
        self.assertNotIn("clock_bracket", lab["analyse"](fixture())["batches"][1]["diagnostic"])

    def test_missing_raw_clock_does_not_invent_a_reading_or_change_a_contrast(self):
        rows = nested()
        for r in rows[:-1]:
            r["timing"]["raw_ns"] = None
        d = lab["analyse"](rows)["batches"][1]["diagnostic"]
        c = d.pop("clock_bracket")
        self.assertEqual(d, lab["analyse"](fixture())["batches"][1]["diagnostic"])
        self.assertEqual((c["raw_readings"], c["positive_cpu"], c["paired"]), (0, 7, 0))
        self.assertIsNone(c["median_wall_vs_raw_ppm"])
        self.assertIsNone(c["median_outer_vs_raw_ppm"])
        rows = nested()
        for r in rows[11:18]:
            r["timing"].update(raw_ns=100_000_000, wall_ns=99_999_990, outer_ns=100_000_015)
        rows[11]["timing"]["thread_cpu_ns"] = 0
        rows[12]["timing"]["thread_cpu_ns"] = None
        d = lab["analyse"](rows)["batches"][1]["diagnostic"]
        self.assertIsNone(d["contrast"])
        c = d["clock_bracket"]
        self.assertEqual((c["raw_readings"], c["positive_cpu"], c["paired"]), (7, 5, 5))
        self.assertEqual(c["median_wall_vs_raw_ppm"], -0.1)
        self.assertEqual(c["median_outer_vs_raw_ppm"], 0.15)

    def test_strict_schema_and_window_nesting_including_warmups(self):
        for i, change in [(0, dict(outer_ns=1)), (2, dict(raw_ns=123)), (9, dict(outer_ns=None)),
                          (10, dict(outer_ns=1)), (17, dict(outer_ns=10**9)), (11, dict(raw_ns=0)),
                          (14, dict(raw_ns=True)), (16, dict(raw_ns=90_000_000_000))]:
            rows = nested()
            rows[i]["timing"].update(change)
            self.assertRaises(ValueError, lab["analyse"], rows)
        rows = nested()
        rows[1]["timing"].pop("raw_ns")
        self.assertRaises(ValueError, lab["analyse"], rows)
        rows = nested()
        for row in rows[:-1]:
            row["version"] = "3.0.0"
        self.assertRaises(ValueError, lab["analyse"], rows)
        rows = nested()
        rows[0] = fixture()[0]
        self.assertRaises(ValueError, lab["analyse"], rows)

    def test_memory_in_both_arms_excludes_warmups_and_preserves_signed_rss(self):
        rows = fixture()
        for row in rows[11:18]:
            row["minor_faults"] = 11 * row["operations"]
        rows[14]["rss_start_kib"] = 7000
        rows[17]["rss_end_kib"] = 4000
        result = lab["analyse"](rows)
        self.assertEqual(result["version"], "4.0.0")
        self.assertEqual(result["batches"][0]["memory"], dict(
            missing_minor_faults=0, minor_faults_per_operation=0,
            rss_change_kib=0, max_sampled_rss_kib=4096))
        self.assertEqual(result["batches"][1]["memory"], dict(
            missing_minor_faults=0, minor_faults_per_operation=11,
            rss_change_kib=-96, max_sampled_rss_kib=7000))
        rows[16]["minor_faults"] = None
        memory = lab["analyse"](rows)["batches"][1]["memory"]
        self.assertIsNone(memory["minor_faults_per_operation"])
        self.assertEqual(memory["missing_minor_faults"], 1)

    def test_historical_schema_stays_separate(self):
        old = fixture(legacy=True)
        result = lab["analyse"](old)
        self.assertEqual(result["version"], "1.2.1")
        self.assertNotIn("memory", result["batches"][1])
        rows = fixture()
        rows[9] = old[9]
        self.assertRaises(ValueError, lab["analyse"], rows)
        old[9]["minor_faults"] = 0
        self.assertRaises(ValueError, lab["analyse"], old)
        for legacy, wrong_version in [(True, "2.0.0"), (True, "3.0.0"), (True, "4.0.0"),
                                      (False, "1.2.1"), (False, "3.0.1"), (False, "4.0.1")]:
            rows = fixture(legacy=legacy)
            for row in rows[:-1]:
                row["version"] = wrong_version
            self.assertRaises(ValueError, lab["analyse"], rows)

    def test_same_trace_format_preserves_each_workload_and_refuses_mixing(self):
        versions = ("2.0.0", "3.0.0", "4.0.0")
        for version in versions:
            rows = fixture()
            for row in rows[:-1]:
                row["version"] = version
            result = lab["analyse"](rows)
            self.assertEqual(result["schema"], "darcbench.json-timing/2")
            self.assertEqual(result["version"], version)
            self.assertTrue(all("memory" in batch for batch in result["batches"]))
            for other in versions:
                if other == version:
                    continue
                for index in (0, 9, -2):
                    with self.subTest(version=version, other=other, index=index):
                        rows[index]["version"] = other
                        self.assertRaisesRegex(ValueError, "one schema and CPU workload version",
                                               lab["analyse"], rows)
                        rows[index]["version"] = version

    def test_reject_unsafe_rss_and_malformed_faults_even_in_warmups(self):
        for change in (dict(rss_start_kib=0), dict(rss_end_kib=None), dict(rss_end_kib=True),
                       dict(rss_end_kib=10_000 + (128 << 10)), dict(minor_faults=False),
                       dict(minor_faults=-1), dict(minor_faults=2**64), dict(minor_faults=1.5)):
            rows = fixture()
            rows[9].update(change)
            self.assertRaises(ValueError, lab["analyse"], rows)
        rows = fixture()
        rows[0]["rss_start_kib"] = 256 << 10
        self.assertRaises(ValueError, lab["analyse"], rows)
        rows = fixture()
        del rows[20]["minor_faults"]
        self.assertRaises(ValueError, lab["analyse"], rows)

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

    def test_positive_clock_excess_keeps_its_units_and_withholds_the_batch(self):
        for legacy in (True, False):
            rows = fixture(legacy=legacy)
            # A warm-up lies outside both clocks. It cannot influence the report.
            rows[9]["timing"]["thread_cpu_ns"] = 2_000_000_000
            for index, delta in [(11, 600), (12, 500), (13, 0)]:
                t = rows[index]["timing"]
                t["thread_cpu_ns"] = t["wall_ns"] + delta
            rows[11]["timing"]["window_ns"] = rows[11]["timing"]["wall_ns"] + 599
            d = lab["analyse"](rows)["batches"][1]["diagnostic"]
            self.assertIsNone(d["contrast"])
            self.assertEqual(d["invalid_cpu"], 2)
            self.assertEqual(d["clock_excess"], dict(observed=7, zero=0, above_wall=2,
                             above_window=1, median_excess_ns=550, max_excess_ns=600,
                             max_excess_ppm=5))

    def test_missing_zero_and_equal_times_remain_distinct_without_a_gap(self):
        rows = fixture()
        for t, cpu in zip((r["timing"] for r in rows[11:18]),
                          [None, 0, 100, 100, 100, 100, 100]):
            t.update(wall_ns=100, window_ns=100, thread_cpu_ns=cpu)
        d = lab["analyse"](rows)["batches"][1]["diagnostic"]
        self.assertEqual(d["invalid_cpu"], 1)
        self.assertEqual(d["missing"]["thread_cpu_ns"], 1)
        self.assertIsNone(d["contrast"])
        self.assertEqual(d["clock_excess"], dict(observed=6, zero=1, above_wall=0,
                         above_window=0, median_excess_ns=None, max_excess_ns=None,
                         max_excess_ppm=None))

    def test_no_interior_split_for_a_lone_extreme(self):
        times = [dict.fromkeys(lab["COUNTERS"]) | dict(wall_ns=n, window_ns=n, thread_cpu_ns=1)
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
