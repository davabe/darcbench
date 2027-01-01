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

    def test_breakdown_keeps_geometric_weights_and_stability_only_observations(self):
        for version in audit["MODELS"]:
            with self.subTest(model=version):
                b = measurements(version, cv=0.05)
                cpu = module(b, "cpu.mixed")
                cpu["metrics"][0]["value"] = 0
                cpu["metrics"][1]["unit"] = "unknown"
                cpu["metrics"][2]["unit"] = "MiB/s"
                ratio(b, "storage.mixed", 0.01)
                card, diag = calculate(b)
                b["scores"] = card
                detail = audit["trace"](b, card)
                check(b, dict(variation=diag), detail)
                self.assertEqual(detail["unreferenced"], 1)
                self.assertEqual(len(detail["stability"]["stability_only"]), 1)
                self.assertEqual(detail["cap"]["category"], "storage")
                self.assertTrue(detail["cap"]["applied"])
                self.assertAlmostEqual(detail["total"], 40)
                groups = detail["categories"]
                self.assertAlmostEqual(sum(x["mean_weight"] for x in groups), 1)
                for group in groups:
                    self.assertAlmostEqual(sum(x["category_share"] for x in group["metrics"]), 1)
                    self.assertAlmostEqual(sum(x["mean_weight"] for x in group["metrics"]),
                                           group["mean_weight"])
                    if group["category"] == "network":
                        self.assertEqual(group["mean_weight"] == 0, version == CURRENT)
                metric = {m["key"]: m for g in groups for m in g["metrics"]}
                self.assertIsNone(metric["cpu.mixed/" + cpu["metrics"][1]["key"]]["unit"])
                self.assertEqual(metric["cpu.mixed/" + cpu["metrics"][2]["key"]]["unit"], "MiB/s")
                for obj, field in [
                    (detail, "scored_cycle"), (detail["cap"], "category"),
                    (detail["stability"], "cv_count"), (groups[0], "mean_weight"),
                    (groups[0]["metrics"][0], "ratio"), (groups[0]["metrics"][0], "category_share"),
                    (detail["applications"][0]["inputs"][0], "availability"),
                ]:
                    previous = obj[field]
                    obj[field] = True
                    with self.assertRaises(Mismatch):
                        check(b, None, detail)
                    obj[field] = previous
                check(b, None, detail)

    def test_cap_names_the_first_minimum_even_for_a_near_tie(self):
        b = measurements()
        b["scores"] = calculate(b)[0]
        d = audit["trace"](b, b["scores"])
        first, second = d["categories"][:2]
        self.assertEqual(first["score"], second["score"])
        check(b, None, d)
        d["cap"]["category"] = second["category"]
        with self.assertRaises(Mismatch):
            check(b, None, d)
        second["score"] -= 1e-12
        with self.assertRaises(Mismatch):
            check(b, None, d)
        d["cap"]["score"] = second["score"]
        d["cap"]["limit"] = d["cap"]["score"] * d["cap"]["factor"]
        check(b, None, d)
        d["cap"]["category"] = first["category"]
        with self.assertRaises(Mismatch):
            check(b, None, d)

    def test_withheld_composite_carries_no_effective_weight(self):
        b = measurements()
        module(b, "wordpress.site")["status"] = "degraded"
        b["scores"] = calculate(b)[0]
        d = audit["trace"](b, b["scores"])
        app = next(a for a in d["applications"] if a["key"] == "wordpress_hosting")
        self.assertIsNone(app["score"])
        self.assertTrue(all(x["mean_weight"] is None for x in app["inputs"]))
        component = next(x for x in app["inputs"] if x["source"] == "wordpress.site")
        self.assertEqual(component["availability"], "degraded")
        self.assertIsNone(component["ratio"])

    def test_breakdown_requires_its_own_run_and_supported_schema(self):
        b = measurements()
        b["run"].update(run_id="sample", state="completed")
        b["scores"] = calculate(b)[0]
        result = dict(schema="darcbench.score-breakdown/1", **b["run"],
                      breakdown=audit["trace"](b, b["scores"]))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bundle.json").write_text(json.dumps(b))
            path = root / "view.json"
            for update in [{}, dict(schema="other"), dict(run_id="wrong"), dict(profile="quick"),
                           dict(state="failed"), dict(breakdown=None), dict(breakdown={})]:
                path.write_text(json.dumps({**result, **update}))
                p = subprocess.run([sys.executable, "-IB", PROGRAM, root, "--breakdown", path],
                                   capture_output=True, check=False, timeout=10)
                self.assertEqual(p.returncode, int(bool(update)))
                self.assertEqual(bool(p.stdout), not update)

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

    def test_cycle_dips_across_gaps_and_ties(self):
        rows = []
        for i in [0, 1, 2, 3, 4, 7, 8, 9, 10]:
            metrics = []
            for key, v in [("higher_is_better", 100 if i < 3 else 95 if i == 9 else 80),
                           ("lower_is_better", 10 if i != 8 else 20)]:
                if key == "higher_is_better" and i == 10:
                    continue
                metrics.append(dict(key=key, unit="u", direction=key, value=v, summary=dict(n=3),
                                    samples=[dict(warmup=j == 0, value=1 if not j else v)
                                             for j in range(4)]))
            rows.append(dict(module=dict(id="cpu.mixed", version="1.0.0"), cycle=i, metrics=metrics,
                             status="degraded" if i == 8 else "completed"))
        rows[3]["metrics"][0]["samples"][-1]["value"] = 95
        rows[7]["metrics"][0]["samples"][-1]["value"] = 92
        rows[5]["metrics"][1]["samples"][-1]["value"] = 20
        doc = dict(opening_cycles=3, later_cycles=6, threshold=0.95, rows=[
            dict(key="cpu.mixed/higher_is_better", opening_median=100, checked=5, below=4,
                 any_rep_below=5, all_reps_below=3,
                 longest=dict(first=3, last=4), worst_cycle=3, worst_ratio=0.8, includes_degraded=True),
            dict(key="cpu.mixed/lower_is_better", opening_median=10, checked=6, below=1,
                 any_rep_below=2, all_reps_below=1,
                 longest=dict(first=8, last=8), worst_cycle=8, worst_ratio=0.5, includes_degraded=True),
        ])
        verify = audit["check_cycle_dips"]
        verify(rows[::-1], doc)
        verify(rows, json.loads(json.dumps(doc)))
        for edit in [dict(below=5), dict(longest=dict(first=7, last=8)), dict(worst_cycle=8),
                     dict(any_rep_below=4), dict(all_reps_below=4),
                     dict(worst_ratio=0.7), dict(checked=6), dict(includes_degraded=False)]:
            altered = copy.deepcopy(doc)
            altered["rows"][0].update(edit)
            with self.assertRaises(Mismatch):
                verify(rows, altered)
        with self.assertRaises(Mismatch):
            verify(rows, dict(doc, rows=doc["rows"][::-1]))
        with self.assertRaises(Mismatch):
            verify(rows, dict(doc, rows=doc["rows"] * 2))
        rows[4]["metrics"][0]["samples"].clear()
        with self.assertRaises(Mismatch):
            verify(rows, doc)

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
