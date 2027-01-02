"""Offline fixtures for the Endurance window sensitivity study."""
from contextlib import redirect_stderr, redirect_stdout
import copy
import gc
import hashlib
import io
import json
import math
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
import weakref
from unittest.mock import patch

tool = runpy.run_path(str(Path(__file__).with_name("study-cycle-windows.py")))
CPU, RAM = tool["CPU"], tool["RAM"]
LATENCY = RAM + "/latency_random.single"
RATE = CPU + "/integer_sort.single"
HASH = "a" * 64


def synthetic(names=(CPU, RAM), n=2):
    kit = tool["kit"]
    plan = [{"id": m, "version": "4.0.0"} for m in names]
    modules = []
    for cycle in range(n):
        for item in plan:
            name = item["id"]
            suffix = "iterations" if name == CPU else "passes"
            ctx = dict(target_rep_ms=200, calibration_policy="confirm_threshold_v1", calibration={},
                       sampling=dict(base_reps=5, max_reps=5, extended={}, stability_bound=None))
            metrics = []
            for key, unit in tool["UNITS"][name].items():
                ctx["calibration"][key + "." + suffix] = 42
                direction = "lower_is_better" if key == "latency_random.single" else "higher_is_better"
                x = 125 if cycle % 2 else 100
                points = [9999, x-1, x, x+2, x-2, x+1]
                samples = [dict(rep=max(i-1, 0), warmup=i == 0, duration_ms=200, value=v)
                           for i, v in enumerate(points)]
                metrics.append(dict(key=key, direction=direction, unit=unit, value=x,
                                    samples=samples, summary={"n": 5}))
            modules.append(dict(module=item, metrics=metrics, context=ctx,
                                status="completed", cycle=cycle, warnings=[]))
    missing = {CPU, RAM, "network.transfer", "storage.mixed", "web.static"} - set(names)
    reasons = ["custom_profile"] + [{"required_module_missing": {"module": m}} for m in sorted(missing)]
    verdict = dict(state="custom", validator_version=kit["VALIDATOR"], reasons=reasons)
    meta = dict(agent_version=kit["VERSION"], build_profile="release", agent_build_hash="sha256:" + HASH)
    bundle = dict(modules=modules, verdict=verdict, meta=meta, telemetry=dict(samples=20),
                  scores=dict(uncalibrated=True, scoring_model=kit["MODEL"], profile="custom"),
                  run=dict(state="completed", profile="custom", workload_profile="endurance", modules=plan,
                           duration_ms=n*30000, event_count=100, cycle_target_minutes=n))
    evidence = dict.fromkeys(kit["GAPS"], 0)
    evidence.update(consistent=True, contract_checked_modules=len(modules), summary_only_metrics=0,
                    sampled_metrics=sum(len(m["metrics"]) for m in modules))
    checked = dict(signature_valid=True, scores_recomputed_match=True, score_card_matched=True,
                   agent_build_hash=meta["agent_build_hash"], verdict=copy.deepcopy(verdict), evidence=evidence,
                   event_log=dict(consistent=True, interrupted_streams=[], signed_prefix=100,
                                  telemetry_recomputed=True, telemetry_ticks=20))
    return bundle, checked


def constant(values, work=None):
    if work is None:
        work = [1] * len(values)
    return [([x] * 5, y) for x, y in zip(values, work, strict=True)]


class WindowStudy(unittest.TestCase):
    def test_plans_and_direction(self):
        for plan in ((CPU,), (RAM,), (CPU, RAM), (RAM, CPU)):
            report = tool["study"](*synthetic(plan))
            self.assertTrue(report["diagnostic_only"])
            self.assertEqual(report["metrics"], sum(len(tool["UNITS"][m]) for m in plan))
            self.assertEqual(len(report["windows"]), 22)
            one = report["windows"][0]
            self.assertEqual(one["pairs"], 1)
            self.assertEqual(one["any_metric"]["max_pct"], 25)
            if CPU in plan:
                self.assertEqual(one["metrics"][RATE]["better_above_3"], 1)
            if RAM in plan:
                self.assertEqual(one["metrics"][LATENCY]["worse_above_3"], 1)
            for view in report["windows"][1:18]:
                self.assertEqual(view["pairs"], 0)
                self.assertNotIn("metrics", view)
                self.assertNotIn("any_metric", view)

    def test_strict_thresholds_reversal_ties_and_work(self):
        seq = [100, 103, 75, 100, 104, 100, 100, 104, 100, 75]
        data = constant(seq, [1, 1, 1, 2, 2, 2, 1, 1, 3, 5])
        out = tool["window"]({RATE: data, LATENCY: data}, 10, 1)
        row = out["metrics"][RATE]
        self.assertEqual(row["above_pct"], {"1": 5, "3": 4, "5": 2, "10": 2})
        self.assertEqual((row["worse_above_3"], row["better_above_3"]), (2, 2))
        self.assertEqual((row["same_work"], row["varied_work"]), (3, 2))
        self.assertEqual((row["same_above_3"], row["varied_above_3"]), (2, 2))
        self.assertEqual(row["worst_left"], [2, 2])
        self.assertEqual(out["any_metric"]["above_pct"]["3"], 4)
        self.assertAlmostEqual(row["median_pct"], 4)
        self.assertAlmostEqual(row["max_pct"], 100/3)

    def test_take_max_across_metrics_before_quantiles(self):
        left, right = [100, 125, 100, 100], [100, 100, 80, 100]
        out = tool["window"]({RATE: constant(left), LATENCY: constant(right)}, 4, 1)
        self.assertEqual(out["any_metric"]["median_pct"], 25)
        self.assertEqual(out["metrics"][RATE]["median_pct"], 12.5)
        self.assertEqual(out["metrics"][LATENCY]["worse_above_3"], 1)

    def test_gaps_and_offsets_keep_all_unmatched_cycles_visible(self):
        for n in range(2, 101):
            values = {RATE: constant(range(1, n+1))}
            for k in tool["LENGTHS"]:
                for start, gap in ((0, 0), (k, 0), (0, k)):
                    view = tool["window"](values, n, k, offset=start, gap=gap)
                    self.assertEqual(view["skipped_prefix"] + view["skipped_between"]
                                     + view["unused_tail"] + 2*k*view["pairs"], n)
        data = constant([10, 10, 12, 5000, 5000, 5000, 11, 12, 12, 77], [1]*3 + [8]*3 + [1]*4)
        result = tool["window"]({RATE: data}, 10, 3, gap=3)
        self.assertEqual(result["unused_tail"], 1)
        self.assertEqual(result["metrics"][RATE]["same_work"], 1)
        self.assertEqual(result["any_metric"]["worst_right"], [6, 8])
        self.assertAlmostEqual(result["any_metric"]["max_pct"], 20)

    def test_no_pooling_and_sensitivity(self):
        # First window has seven low samples, but a majority of high cycle medians.
        data = [([1]*5, 1), ([1, 2, 2, 2, 2], 1), ([2, 1, 2, 2, 2], 1)] + constant([2]*3)
        def peak(reps):
            return tool["window"]({RATE: data}, 6, 3, reps=reps)["any_metric"]["max_pct"]
        self.assertEqual((peak(1), peak(3), peak(5)), (100, 0, 0))

    def test_nearest_rank_and_arithmetic_limits(self):
        for n, expected in [(19, 18), (20, 18), (21, 19), (40, 37)]:
            results = tool["stats"]([1 + i/100 for i in range(n)], range(n), 1, 0)
            self.assertAlmostEqual(results["p95_pct"], expected)
        with self.assertRaises(tool["Refusal"]):
            tool["window"]({RATE: constant([1e-300, 1e300])}, 2, 1)

    def test_earlier_storage_validator_needs_the_same_findings(self):
        bundle, checked = synthetic()
        bundle["verdict"]["validator_version"] = "dbv/0.4.0"
        report = tool["study"](bundle, checked)
        self.assertEqual(report["original_validator"], "dbv/0.4.0")
        self.assertEqual(report["replay_validator"], tool["kit"]["VALIDATOR"])
        checked["verdict"]["reasons"].pop()
        with self.assertRaises(tool["Refusal"]):
            tool["study"](bundle, checked)

    def test_degraded_cycle_refuses_before_printing_the_table(self):
        bundle, checked = synthetic((RAM, CPU), 3)
        item = bundle["modules"][3]
        item.update(status="degraded", warnings=[dict(code="high_variance", message="private")])
        for verdict in (bundle["verdict"], checked["verdict"]):
            verdict["reasons"].append({"unexpected": "private"})
        with self.assertRaises(tool["Refusal"]) as refusal:
            tool["study"](bundle, checked)
        self.assertEqual(str(refusal.exception), "Cycle 1 (zero-based) has a degraded cpu.mixed result. "
                         "Inspect the module warnings in the original report.")
        for field, value in [("cycle", True), ("cycle", "private"), ("module", {"id": "private"})]:
            bad = copy.deepcopy(bundle)
            bad["modules"][3][field] = value
            with self.subTest(field=field), self.assertRaises(tool["Refusal"]) as refusal:
                tool["study"](bad, checked)
            self.assertEqual(str(refusal.exception), "Incomplete cycle or unexpected module order")
        checked["signature_valid"] = False
        with self.assertRaisesRegex(tool["Refusal"], "^Incomplete verification"):
            tool["study"](bundle, checked)

    def test_metric_listing_uses_only_the_verified_plan(self):
        argv = ["study", "--agent", "./local", "--sha256", HASH, "private-path", "--list-metrics"]
        for plan in ((CPU,), (RAM,), (CPU, RAM), (RAM, CPU)):
            bundle, checked = synthetic(plan)
            out = io.StringIO()
            with redirect_stdout(out), patch.object(sys, "argv", argv), \
                    patch.dict(tool["kit"], identify=lambda *args: (bundle, checked, {})):
                tool["main"]()
            expected = []
            for module in plan:
                for key, unit in tool["UNITS"][module].items():
                    label = "lower_is_better" if key == "latency_random.single" else "higher_is_better"
                    expected.append(f"{module}/{key}\t{unit}\t{label}")
            self.assertEqual(out.getvalue().splitlines(), sorted(expected))
        bundle["modules"][-1]["metrics"][-1]["key"] = "private"
        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err, \
                patch.object(sys, "argv", argv), \
                patch.dict(tool["kit"], identify=lambda *args: (bundle, checked, {})), \
                self.assertRaises(SystemExit) as exit_info:
            tool["main"]()
        self.assertEqual(exit_info.exception.code, 1)
        self.assertFalse(out.getvalue())
        self.assertNotIn("private", err.getvalue())
        for flags in (["--table"], ["--metric", RATE]):
            with redirect_stderr(io.StringIO()), patch.object(sys, "argv", argv + flags), \
                    self.assertRaises(SystemExit) as exit_info:
                tool["main"]()
            self.assertEqual(exit_info.exception.code, 2)

    def test_bad_records(self):
        bundle, checked = synthetic()
        bad = [
            ("b.verdict.validator_version", "dbv/0.3.0"), ("c.verdict.validator_version", "dbv/0.4.0"),
            ("c.signature_valid", False), ("c.scores_recomputed_match", False),
            ("c.score_card_matched", False), ("c.event_log.interrupted_streams", [0]),
            ("c.event_log.consistent", False), ("c.event_log.telemetry_ticks", 0),
            ("c.event_log.signed_prefix", 1), ("c.event_log.telemetry_recomputed", False),
            ("c.evidence.sampled_metrics", 45), ("c.evidence.incomplete_modules", 1),
            ("c.evidence.changed_comparability_modules", 1), ("c.evidence.summary_only_metrics", 1),
            ("c.evidence.consistent", False), ("c.agent_build_hash", "different"),
            ("b.scores.uncalibrated", False), ("b.verdict.reasons", []), ("b.run.stopped_because", "stop"),
            ("b.run.state", "partial"), ("b.run.profile", "standard"), ("b.run.duration_ms", 0),
            ("b.modules.0.cycle", 1), ("b.modules.0.cycle", False), ("b.run.cycle_target_minutes", True),
            ("b.modules.0.metrics.0.samples.1.rep", False), ("b.modules.1.status", "partial"),
            ("b.modules.0.warnings", [{"code": "unknown"}]),
            ("b.modules.0.context.sampling.base_reps", 7), ("b.modules.0.metrics.0.value", 12),
            ("b.modules.0.metrics.0.direction", "lower_is_better"), ("b.modules.0.metrics.0.unit", "ns"),
            ("b.modules.0.metrics.0.samples.0.warmup", False), ("b.modules.0.metrics.0.samples.2.rep", 0),
            ("b.modules.0.metrics.0.samples.4.value", math.inf), ("b.modules.0.metrics.0.samples.1.duration_ms", 0),
        ]
        for path, value in bad:
            with self.subTest(path=path), self.assertRaises(tool["Refusal"]):
                obj = copy.deepcopy({"b": bundle, "c": checked})
                *keys, field = path.split(".")
                target = obj
                for key in keys:
                    target = target[int(key)] if key.isdigit() else target[key]
                target[field] = value
                tool["study"](obj["b"], obj["c"])
        with self.assertRaises(tool["Refusal"]):
            tool["study"](*synthetic(n=1))

    def test_table_selects_an_actual_worst_metric_with_ties(self):
        bundle, checked = synthetic(n=4)
        metrics = bundle["modules"][-2]["metrics"]
        highest = "integer_sort.single"
        # Only the last pair has this peak. Two metrics tie at that point.
        for m in metrics:
            if m["key"] in (highest, "integer_sort.multi"):
                m["value"] *= 2
                for s in m["samples"][1:]:
                    s["value"] *= 2
        bundle["modules"][-2]["context"]["calibration"][highest + ".iterations"] = 7
        report = tool["study"](bundle, checked)
        report["verifier_sha256"] = "b" * 64
        with redirect_stdout(io.StringIO()) as result:
            tool["table"](report)
        summary = result.getvalue()
        self.assertIn("cycles 2 and 3 (zero-based)", summary)
        self.assertIn("--metric cpu.mixed/integer_sort.multi", summary)
        self.assertIn("different build hashes", summary)
        with redirect_stdout(io.StringIO()) as picked:
            tool["table"](report, RATE)
        self.assertIn("equal work 1/1, with varied work 1/1", picked.getvalue())
        self.assertIn("150.00%", picked.getvalue())
        self.assertNotIn("--metric", picked.getvalue())
        with redirect_stdout(io.StringIO()) as latency:
            tool["table"](report, LATENCY)
        self.assertIn("equal work 2/2, with varied work no pairs", latency.getvalue())
        with self.assertRaises(tool["Refusal"]), redirect_stdout(io.StringIO()) as bad:
            tool["table"](report, "cpu.mixed/unknown")
        self.assertFalse(bad.getvalue())

    def test_private_recording_releases_inputs_before_json_expansion(self):
        kit = tool["kit"]
        replay = kit["replay"]

        class Tracked(bytearray):
            pass

        def read(path, limit):
            value = Tracked(b'{"ok":true}' if path.name == "bundle.json" else b"events")
            live[path.name] = weakref.ref(value)
            return value

        def verify(agent, digest, files):
            self.assertEqual(set(files), {"bundle.json", "events.ndjson"})
            self.assertTrue(all(ref() is files[k] for k, ref in live.items()))
            return {"verified": True}

        original = json.loads

        def parse(text, **options):
            gc.collect()
            self.assertEqual(set(live), {"bundle.json", "events.ndjson"})
            self.assertTrue(all(ref() is None for ref in live.values()))
            return original(text, **options)

        for method in ("verify", "identify"):
            live = {}
            with self.subTest(method=method), patch.dict(replay, read=read, verify=verify), \
                    patch.object(json, "loads", wraps=parse) as parser:
                result = kit[method](Path("agent"), Path("."), HASH, 1, 1)
                parser.assert_called_once()
                self.assertEqual(result[:2], ({"ok": True}, {"verified": True}))

    def test_private_recording_keeps_strict_utf8_and_json(self):
        kit = tool["kit"]
        replay = kit["replay"]

        def read(path, limit):
            return data if path.name == "bundle.json" else b"events"

        bad = (b'{"a":1,"\\u0061":2}', b'{"x":NaN}', b'1e999', b'\xff',
               b'\xef\xbb\xbf{}', '{}'.encode("utf-16"), b'{}{}')
        for method in ("verify", "identify"):
            for data in bad:
                with self.subTest(method=method, data=data), \
                        patch.dict(replay, read=read, verify=lambda *args: {}), \
                        self.assertRaises((ValueError, replay["kit"]["Stop"])):
                    kit[method](Path("agent"), Path("."), HASH, 1, 1)

    def test_snapshot_hashes_refer_to_the_verified_bytes(self):
        kit = tool["kit"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            raw = {"bundle.json": b'{"verified":true}\n', "events.ndjson": b"one\ntwo\n"}
            for name, data in raw.items():
                (root / name).write_bytes(data)

            def verify(agent, expected, buffers):
                self.assertEqual((agent, expected), (root / "agent", HASH))
                self.assertEqual(buffers, raw)
                for name in buffers:
                    (root / name).write_bytes(b"unrelated replacement")
                return {"signature_valid": True}

            with patch.dict(kit["replay"], verify=verify):
                got = kit["identify"](root / "agent", root, HASH, 1, 1)
            self.assertEqual(got[:2], ({"verified": True}, {"signature_valid": True}))
            for name, data in raw.items():
                self.assertEqual(got[2][name], {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()})

    def test_cli_does_not_print_private_input(self):
        args = ["study", "--agent", "./local", "--sha256", HASH, "private-path"]
        def invoke(load, *more):
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err), patch.object(sys, "argv", args + list(more)), \
                    patch.dict(tool["kit"], identify=load):
                try:
                    tool["main"]()
                except SystemExit as e:
                    self.assertEqual(e.code, 1)
            self.assertNotIn("private", out.getvalue() + err.getvalue())
            return out.getvalue(), err.getvalue()
        out, err = invoke(lambda *args: (*synthetic(), {}))
        self.assertFalse(err)
        self.assertEqual(json.loads(out)["cycles"], 2)
        self.assertEqual(json.loads(out)["recorded_agent_sha256"], HASH)
        self.assertEqual(json.loads(out)["verifier_sha256"], HASH)
        self.assertEqual(json.loads(out)["inputs"], {})
        out, err = invoke(lambda *args: (*synthetic(), {}), "--table")
        self.assertIn("Insufficient cycles", out)
        out, err = invoke(lambda *args: (*synthetic(), {}), "--table", "--metric", RATE)
        self.assertTrue(RATE in out and not err)
        out, err = invoke(lambda *args: (*synthetic(), {}), "--table", "--metric", "private")
        self.assertFalse(out)
        self.assertIn("Expected a module/metric", err)

        def fail(*args):
            raise ValueError("private data")
        out, err = invoke(fail)
        self.assertFalse(out)
        self.assertIn("Could not verify", err)


if __name__ == "__main__":
    unittest.main()
