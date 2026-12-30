#!/usr/bin/env python3
"""Arithmetic regressions independent of the agent and of machine performance."""
from collections import defaultdict
import copy
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest

PROGRAM = Path(__file__).with_name("check-score.py")
audit = runpy.run_path(str(PROGRAM))
CURRENT = audit["CURRENT"]
PREVIOUS = audit["PREVIOUS"]
Mismatch = audit["Mismatch"]
calculate = audit["calculate"]
check = audit["check"]


def measurements(version=CURRENT, profile="deep", select=None, *, cv=0.0):
    points = audit["contract"](version)[1]["reference"]["points"]
    modules = defaultdict(list)
    for full_key, point in points.items():
        name, key = full_key.split("/")
        if select is None or name in select:
            modules[name].append(dict(key=key, value=point["value"], direction=point["direction"],
                                      summary=dict(n=7, cv=cv)))
    return dict(run=dict(profile=profile), scores=dict(scoring_model=version), modules=[
        dict(module=dict(id=k), metrics=v, status="completed", cycle=0) for k, v in modules.items()
    ])


def module(bundle, name):
    return next(m for m in bundle["modules"] if m["module"]["id"] == name)


def ratio(bundle, name, scale):
    for metric in module(bundle, name)["metrics"]:
        metric["value"] *= scale if metric["direction"] == "higher_is_better" else 1 / scale


class ScoreTests(unittest.TestCase):
    def test_originals(self):
        files = sorted((PROGRAM.parent.parent / "corpus/2026-08").glob("*.json"))
        self.assertEqual(len(files), 6)
        for file in files:
            with self.subTest(original=file.name):
                check(audit["read"](file))

    def test_all_versions_at_reference_level(self):
        for version in audit["MODELS"]:
            with self.subTest(version=version):
                b = measurements(version)
                result, view = calculate(b)
                self.assertEqual(result["total"], 1000)
                self.assertEqual(len(result["categories"]), 7)
                self.assertTrue(result["total_is_standard"])
                self.assertTrue(result["uncalibrated"])
                self.assertTrue(all(v["score"] == 1000 for v in result["composites"]))
                self.assertEqual(view["median_cv"], 0)
                self.assertEqual(len(result["facets"]), 2)
                self.assertEqual(result["efficiency_score"] is None, version == CURRENT)

    def test_network_is_visible_but_neutral_only_in_the_current_model(self):
        for v in audit["MODELS"]:
            b = measurements(v, "custom", {"network.transfer"}, cv=0.8)
            card, detail = calculate(b)
            self.assertEqual(card["total"] is None, v == CURRENT)
            self.assertEqual(card["median_cv"] is None, v == CURRENT)
            self.assertEqual(detail["categories"][0]["included_in_stability"], v != CURRENT)
            self.assertEqual(detail["categories"][0]["median_cv"], 0.8)
            if v == CURRENT:
                self.assertEqual(card["stability_multiplier"], 0.95)
                self.assertIsNone(card["balance_index"])
                self.assertFalse(card["weak_link_applied"])

    def test_actual_basket_determines_mean_and_weak_link(self):
        b = measurements(CURRENT, "custom", {"cpu.mixed", "storage.mixed", "network.transfer"})
        ratio(b, "cpu.mixed", 2)
        ratio(b, "network.transfer", 0.0001)
        c = calculate(b)[0]
        self.assertAlmostEqual(c["total"], 1000 * 2 ** (0.26 / 0.46))
        self.assertAlmostEqual(c["balance_index"], 1 / 2 ** 0.5)
        self.assertFalse(c["weak_link_applied"])
        ratio(b, "storage.mixed", 0.01)
        c = calculate(b)[0]
        self.assertTrue(c["weak_link_applied"])
        self.assertAlmostEqual(c["total"], 40)
        self.assertGreater(c["uncapped_total"], c["total"])

    def test_incomplete_module_keeps_total_and_loses_direct_applications(self):
        for kind in ("degraded", "missing", "duplicate", "untimed"):
            b = measurements()
            service = module(b, "wordpress.site")
            if kind == "degraded":
                service["status"] = "degraded"
            elif kind == "missing":
                service["metrics"].pop()
            elif kind == "duplicate":
                service["metrics"].append(service["metrics"][0])
            else:
                service["metrics"][0]["summary"]["n"] = 0
            c = calculate(b)[0]
            self.assertEqual(c["total"], 1000)
            self.assertFalse(c["total_is_standard"])
            self.assertNotIn("wordpress_hosting", {a["key"] for a in c["composites"]})
            self.assertIn("database_server", {a["key"] for a in c["composites"]})

    def test_partial_cycle_updates_peak_but_not_stability_or_retention(self):
        b = measurements(CURRENT, "endurance", {"cpu.mixed", "memory.bandwidth"}, cv=0.01)
        second = copy.deepcopy(b)
        for m in second["modules"]:
            m["cycle"] = 1
        ratio(second, "memory.bandwidth", 0.5)
        b["modules"].extend(second["modules"])
        last = copy.deepcopy(module(b, "cpu.mixed"))
        last.update(cycle=2, status="degraded")
        last["metrics"][0]["summary"]["cv"] = 0.9
        b["modules"].append(last)
        card, detail = calculate(b)
        peak = detail["categories"][0]["peak"]
        self.assertTrue(peak["summary_only"] and peak["degraded"])
        self.assertEqual((peak["cycle"], peak["cv"]), (2, 0.9))
        self.assertEqual((detail["scored_cycle"], detail["median_cv"]), (1, 0.01))
        self.assertEqual(card["sustained"]["cycles"], 2)
        self.assertEqual(card["sustained"]["scored_cycle"], 1)
        self.assertEqual(card["sustained"]["by_metric"]["memory.bandwidth/latency_random.single"], 0.5)

    def test_unknown_unusable_and_unscored_metrics(self):
        b = measurements(CURRENT, "custom", {"memory.bandwidth"}, cv=None)
        m = b["modules"][0]
        m["warnings"] = [{"code": "thermal_throttle"}, {"code": "validation_failed"}]
        m["metrics"][0]["value"] = 0
        m["metrics"].append(dict(key="extra", value=2.0, direction="lower_is_better",
                                 summary=dict(n=5, cv=0.9)))
        c, v = calculate(b)
        self.assertEqual(c["instability_flags"], 1)
        self.assertEqual(len(c["unreferenced_metrics"]), 2)
        self.assertIsNone(c["median_cv"])
        self.assertIsNone(v["categories"][0]["peak"])
        self.assertEqual(c["total"], 950)
        m["status"] = "failed"
        c, v = calculate(b)
        self.assertIsNone(c["total"])
        self.assertEqual(c["instability_flags"], 0)
        self.assertIsNone(v)

    def test_mutations_cannot_be_hidden_behind_a_correct_total(self):
        b = measurements()
        b["scores"], view = calculate(b)
        check(b, dict(variation=view))
        for mutation in [
            lambda c: c.update(total_is_standard=1),
            lambda c: c["categories"][0].update(weight=1),
            lambda c: c["categories"][0].update(metric_count=0),
            lambda c: c["categories"][0].update(modules=[]),
            lambda c: c["facets"].clear(),
            lambda c: c["composites"][0].update(weight_coverage=0.5),
            lambda c: c.update(stability_multiplier=0.8),
            lambda c: c.update(uncapped_total=999),
            lambda c: c.update(weak_link_applied=True),
            lambda c: c.update(reference_profile="other"),
            lambda c: c.update(scoring_model="dbs/unrecognised"),
        ]:
            changed = copy.deepcopy(b)
            mutation(changed["scores"])
            with self.assertRaises(Mismatch):
                check(changed)
        view["categories"][0]["peak"]["cycle"] = 8
        with self.assertRaises(Mismatch):
            check(b, dict(variation=view))

    def test_rejects_invalid_cycle_count_status_and_direction(self):
        for change in [
            lambda m: m.update(cycle=False),
            lambda m: m.update(cycle=2**32),
            lambda m: m.update(status="other"),
            lambda m: m["metrics"][0]["summary"].update(n=True),
            lambda m: m["metrics"][0].update(direction="lower_is_better"),
        ]:
            b = measurements(select={"cpu.mixed"})
            change(b["modules"][0])
            with self.assertRaises(Mismatch):
                calculate(b)

    def test_refuse_duplicate_fields_nonfinite_values_and_bad_shapes_without_echo(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bundle.json"
            for payload in ['{"scores":{},"scores":{}}', '{"a":NaN}', '{"a":1e999}',
                            '{"scores":{"scoring_model":"private-marker"}}']:
                path.write_text(payload)
                p = subprocess.run([sys.executable, "-I", str(PROGRAM), tmp],
                                   capture_output=True, timeout=5)
                self.assertEqual(p.returncode, 1)
                self.assertNotIn(b"private-marker", p.stdout + p.stderr)
                self.assertNotIn(b"Traceback", p.stderr)


if __name__ == "__main__":
    unittest.main()
