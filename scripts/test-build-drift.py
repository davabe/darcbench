"""Synthetic offline checks for the CPU build experiment. No measurements."""

from contextlib import redirect_stderr, redirect_stdout
import copy
import io
import json
import math
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

tool = runpy.run_path(str(Path(__file__).with_name("study-build-drift.py")))
A, B = "a" * 64, "b" * 64
KEY = "json_roundtrip.single"


def fixture(index, arm, center):
    meta = dict(agent_version=tool["field"]["VERSION"], build_profile="release",
                build_target="x86_64-unknown-linux-musl", agent_build_hash="sha256:" + arm)
    reasons = ["custom_profile"] + [{"required_module_missing": {"module": module}} for module in
        ("memory.bandwidth", "storage.mixed", "network.transfer", "web.static")]
    verdict = dict(state="custom", validator_version="dbv/0.5.0", reasons=reasons)
    metrics = []
    for key, unit in tool["UNITS"].items():
        values = [999, 999] + list(range(center-3, center+4))
        metrics.append(dict(key=key, unit=unit, direction="higher_is_better", value=center,
                            summary={"n": 7}, outliers=[],
                            samples=[dict(warmup=i < 2, value=v, rep=i if i < 2 else i-2, duration_ms=300)
                                     for i, v in enumerate(values)]))
    module = dict(module=dict(id="cpu.mixed", version="4.0.0"), status="completed", cycle=0,
                  warnings=[{"code": "informational", "message": "private"}], metrics=metrics, context={
                      "threads": 8, "calibration_policy": "confirm_threshold_v1",
                      "target_rep_ms": 300, "darcbench.comparability": {"fingerprint": "one"},
                      "calibration": {key+".iterations": 123+index for key in tool["UNITS"]},
                      "sampling": dict(base_reps=7, max_reps=14, stability_bound=0.15, extended={}),
                  })
    run = dict(profile="custom", workload_profile="standard", state="completed", environment_digest="host",
               modules=[module["module"].copy()], events_digest=f"events-{index}", run_id=f"run-{index}",
               started_at=f"2026-12-30T00:0{index}:00Z", finished_at=f"2026-12-30T00:0{index}:30Z")
    bundle = dict(run=run, meta=meta, verdict=verdict, modules=[module],
                  scores=dict(scoring_model="dbs/0.3.0-dev", uncalibrated=True, total_is_standard=False),
                  environment=dict(platform=dict(scope="bare_metal", running_as_root=False),
                                   software={"production_likelihood": "unlikely"}),
                  telemetry=dict(samples=30, cpu_samples=30, cpu_temp_c_max=60,
                                 cpu_critical_margin_samples=30, cpu_critical_margin_c_min=16))
    checked = dict(signature_valid=True, digest=f"result-{index}", scores_recomputed_match=True,
                   score_card_matched=True, agent_build_hash=meta["agent_build_hash"],
                   evidence=dict.fromkeys(tool["offline"]["GAPS"], 0), verdict=copy.deepcopy(verdict),
                   event_log=dict(consistent=True, telemetry_recomputed=True, telemetry_ticks=30))
    checked["evidence"].update(contract_checked_modules=1, sampled_metrics=10, summary_only_metrics=0,
                               consistent=True)
    return bundle, checked


def data(order="ABBA", values=(100, 110, 132, 120)):
    return [fixture(i, A if arm == "A" else B, v) for i, (arm, v) in enumerate(zip(order, values))]


def study(rows, baseline=A, candidate=B):
    return tool["study"](rows, baseline, candidate, lambda x: x)


class CrossOver(unittest.TestCase):
    def test_order_does_not_invert_the_ratio_or_give_warmups_a_vote(self):
        for order, values in (("ABBA", (100, 110, 132, 120)), ("BAAB", (110, 100, 120, 132))):
            report = study(data(order, values))
            self.assertEqual(report["order"], order)
            self.assertTrue(report["diagnostic_only"])
            self.assertNotIn("private", json.dumps(report))
            self.assertEqual([x["gap_s"] for x in report["telemetry"]], [None, 30, 30, 30])
            metric = report["metrics"][KEY]
            self.assertEqual(metric["medians"], list(values))
            self.assertEqual(metric["iterations_per_rep"], [123, 124, 125, 126])
            self.assertTrue(metric["pairs_same_sign"] and metric["geometric_sign_survives_replacement"])
            for number in [metric["geometric_change_pct"], *metric["pair_b_over_a_pct"]]:
                self.assertAlmostEqual(number, 10)
            low, high = metric["one_replacement_per_run_pct"]
            self.assertAlmostEqual(low, (math.sqrt(109*131/(101*121))-1)*100)
            self.assertAlmostEqual(high, (math.sqrt(111*133/(99*119))-1)*100)

    def test_opposing_pairs_cancel_geometrically_and_the_table_flags_them(self):
        report = study(data(values=(100, 200, 50, 100)))
        row = report["metrics"][KEY]
        self.assertFalse(row["pairs_same_sign"] or row["geometric_sign_survives_replacement"])
        self.assertEqual(row["pair_b_over_a_pct"], [100, -50])
        self.assertAlmostEqual(row["geometric_change_pct"], 0)
        with redirect_stdout(io.StringIO()) as output:
            tool["table"](report)
        self.assertIn("remain incomparable", output.getvalue())
        self.assertTrue(next(x for x in output.getvalue().splitlines() if x.startswith(KEY)).endswith("*"))

    def test_the_replacement_interval_can_cross_zero_even_if_both_shifts_are_positive(self):
        row = study(data(values=(100, 101, 101, 100)))["metrics"][KEY]
        self.assertTrue(row["pairs_same_sign"])
        self.assertFalse(row["geometric_sign_survives_replacement"])

    def test_extended_series_retains_the_first_seven_diagnostic_and_equal_run_weights(self):
        rows = data()
        mod = rows[1][0]["modules"][0]
        mod["context"]["sampling"]["extended"][KEY] = {"additional_reps": 7}
        metric = next(m for m in mod["metrics"] if m["key"] == KEY)
        metric["samples"].extend(dict(warmup=False, rep=i, value=117, duration_ms=300) for i in range(7, 14))
        metric["summary"]["n"], metric["value"] = 14, 115
        row = study(rows)["metrics"][KEY]
        self.assertEqual(row["measurements"], [7, 14, 7, 7])
        self.assertAlmostEqual(row["first_seven_change_pct"], 10)
        self.assertAlmostEqual(row["geometric_change_pct"], (math.sqrt(1.15*1.1)-1)*100)

    def test_only_two_known_builds_and_balanced_blocks_in_real_time_order(self):
        for bad in ("AAAB", "AABB", "ABAB", "AAAA", "BBAA"):
            self.assertRaises(tool["Refusal"], study, data(bad))
        for hashes in ((A, A), (A, "c"*64), (A, B[:63]), (A, B.upper())):
            self.assertRaises(tool["Refusal"], study, data(), *hashes)
        self.assertRaises(tool["Refusal"], study, data()[:-1])
        self.assertRaises(tool["Refusal"], study, data()[::-1])

    def test_reject_changed_unverified_incomplete_and_reused_observations(self):
        rows = data()
        original, _ = rows[0]
        bundle, result = rows[2]
        mod = bundle["modules"][0]
        metric = mod["metrics"][0]
        for part, changes in (
            (result, dict(signature_valid=False, score_card_matched=False, scores_recomputed_match=None,
                          agent_build_hash=None, digest="result-0")),
            (result["event_log"], dict(consistent=False, telemetry_recomputed=False, telemetry_ticks=29)),
            (result["evidence"], dict(sampled_metrics=9, contract_checked_modules=0, cpu_allocation_gaps=1,
                                      missing_comparability_records=1, system_inventory_gaps=1)),
            (result["verdict"], dict(state="invalid", reasons=[])),
            (bundle["verdict"], dict(reasons=["custom_profile"])),
            (bundle["environment"]["platform"], dict(scope="virtual_machine", running_as_root=True)),
            (bundle["telemetry"], dict(cpu_temp_c_max=85, cpu_critical_margin_c_min=5, cpu_samples=0)),
            (bundle["meta"], dict(agent_build_hash="sha256:"+A, build_profile="debug",
                                  build_target="aarch64-unknown-linux-musl")),
            (bundle["run"], dict(environment_digest="other", state="cancelled", run_id="run-0",
                                 events_digest="events-1", workload_profile="quick", stopped_because="other",
                                 started_at=original["run"]["started_at"])),
            (mod, dict(warnings=[{"code": "unstable"}], status="degraded", cycle=1)),
            (mod["context"], dict(threads=7, target_rep_ms=200)),
            (mod["context"]["darcbench.comparability"], dict(fingerprint="other")),
            (metric, dict(key=KEY, value=0, unit="other", direction="lower_is_better")),
            (metric["samples"][2], dict(value=float("nan"), warmup=True)),
        ):
            for key, value in changes.items():
                with self.subTest(field=key), patch.dict(part, {key: value}):
                    self.assertRaisesRegex(tool["Refusal"], "Run 3", study, rows)

    def test_nanosecond_scale_gaps_retain_the_signed_order(self):
        rows = data()
        rows[0][0]["run"]["finished_at"] = "2026-12-30T00:00:30.000000003Z"
        rows[1][0]["run"]["started_at"] = "2026-12-30T00:00:30.000000004Z"
        self.assertEqual(study(rows)["telemetry"][1]["gap_s"], 1e-9)
        rows[1][0]["run"]["started_at"] = "2026-12-30T00:00:30.000000003Z"
        self.assertRaisesRegex(tool["Refusal"], "overlap", study, rows)

    def test_refusal_hides_private_file_names_and_does_not_invoke_an_unpinned_agent(self):
        with tempfile.TemporaryDirectory() as tmp:
            agent = Path(tmp) / "private"
            agent.write_text("test")
            argv = ["study", "--agent", str(agent), "--sha256", A, "--baseline", A, "--candidate", B,
                    *([str(agent)] * 4)]
            with patch.object(sys, "argv", argv), patch.object(subprocess, "run") as run, \
                 redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit) as code:
                tool["main"]()
            run.assert_not_called()
            self.assertEqual(code.exception.code, 2)
            self.assertNotIn("private", err.getvalue())
            self.assertIn("SHA-256 mismatch", err.getvalue())


if __name__ == "__main__":
    unittest.main()
