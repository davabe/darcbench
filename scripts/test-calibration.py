#!/usr/bin/env python3
"""Synthetic campaign checks. No physical measurements or network activity."""

from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import calibration as tool

SHA = hashlib.sha256(b"test agent").hexdigest()
VERSIONS, CATALOG, POINTS = tool.contracts()
KEY = "cpu.mixed/crypto_sha256.single"


def observation(host, index, value):
    name = f"{host}-{index}"
    modules = []
    for module, version in VERSIONS.items():
        metrics = [
            {"key": key.split("/")[1], "value": value, "unit": "test",
             "direction": point["direction"], "summary": {"n": 11, "median": value}}
            for key, point in POINTS.items() if key.startswith(module + "/")
        ]
        modules.append({
            "module": {"id": module, "version": version}, "status": "completed", "cycle": 0,
            "context": {"darcbench.comparability": {"fingerprint": module}}, "metrics": metrics,
        })
    bundle = {
        "meta": {"agent_version": tool.VERSION, "build_profile": "release",
                 "agent_build_hash": "sha256:" + SHA, "build_target": "x86_64-unknown-linux-musl"},
        "verdict": {"validator_version": tool.VALIDATOR, "state": "local"},
        "environment": {"platform": {"scope": "bare_metal"}},
        "scores": {"scoring_model": tool.MODEL, "reference_profile": "DARC-REF-1",
                   "uncalibrated": True, "total_is_standard": True},
        "run": {
            "run_id": name, "events_digest": "events-" + name, "environment_digest": host,
            "profile": "deep", "workload_profile": "deep", "state": "completed",
            "modules": [module["module"] for module in modules],
            "started_at": f"2026-01-01T{index:02d}:00:00Z",
            "finished_at": f"2026-01-01T{index:02d}:30:00Z",
        },
        "modules": modules,
    }
    verified = {
        "digest": "bundle-" + name, "verdict": {"validator_version": tool.VALIDATOR, "state": "self_reported"},
        "signature_valid": True, "scores_recomputed_match": True, "score_card_matched": True,
        "event_log": {"consistent": True, "telemetry_recomputed": True},
        "evidence": {"consistent": True, "contract_checked_modules": 11,
                     "sampled_metrics": 61, "summary_only_metrics": 19,
                     **dict.fromkeys(tool.GAPS, 0)},
    }
    return bundle, verified


def campaign(levels, change=None):
    hosts = {f"h{i}": [(f"h{i}", n, value) for n in range(10)]
             for i, value in enumerate(levels)}
    vendors = {host: "v1" if host == "h0" else "v2" for host in hosts}

    def load(row):
        bundle, result = observation(*row)
        if change and row[:2] == ("h0", 1):
            change(bundle, result)
        return bundle, result

    return tool.analyse(hosts, vendors, SHA, load)


class Calibration(unittest.TestCase):
    def test_contracts_and_cv_boundary(self):
        report = campaign([95, 100, 105])
        self.assertTrue(report["manual_review_required"])
        self.assertEqual(report["rejected_by_cv"], [])
        self.assertEqual(report["anchors"][KEY]["between_host_cv"], .05)
        self.assertEqual(report["coverage"][KEY], 30)
        self.assertEqual(len(report["anchors"]), 80)
        self.assertEqual(len(report["coverage"]), 91)
        self.assertEqual(sum(r["diagnostic"] for r in report["anchors"].values()), 2)
        self.assertEqual(len(campaign([94, 100, 106])["rejected_by_cv"]), 80)

    def test_host_medians_then_campaign_median_and_outliers_retained(self):
        def outlier(bundle, result):
            for m in bundle["modules"]:
                for metric in m["metrics"]:
                    metric["value"] = metric["summary"]["median"] = 10000
        row = campaign([99, 101, 103, 104], outlier)["anchors"][KEY]
        self.assertEqual(row["host_medians"]["h0"], 99)
        self.assertTrue(row["within_host_cv"]["h0"] > 1)
        self.assertEqual(row["median_of_medians"], 102)

    def test_host_medians_are_not_pooled(self):
        # The pooled median is 104.5. Each host contributes one median.
        hosts = {"a": [107] * 10, "b": [97] * 5 + [103] * 5, "c": [96] * 5 + [106] * 5}
        series = {h: [(h, i, v) for i, v in enumerate(values)] for h, values in hosts.items()}
        report = tool.analyse(series, {"a": "v1", "b": "v1", "c": "v2"}, SHA,
                              lambda row: observation(*row))
        self.assertEqual(report["anchors"][KEY]["median_of_medians"], 101)

    def test_calibration_requires_current_cpu_even_when_plan_and_result_agree(self):
        self.assertEqual(VERSIONS["cpu.mixed"], "4.0.0")
        for version in ("1.2.1", "2.0.0", "3.0.0", "4.0.1"):
            def change(bundle, result):
                # The synthetic plan and module result refer to the same version record.
                cpu = next(m for m in bundle["run"]["modules"] if m["id"] == "cpu.mixed")
                cpu["version"] = version

            with self.subTest(version=version), self.assertRaisesRegex(ValueError, "h0, run 2: wrong workloads"):
                campaign([100, 100, 100], change)

    def test_refuses_ineligible_bundles(self):
        changes = [
            lambda b, r: r.update(signature_valid=False),
            lambda b, r: r.update(score_card_matched=False),
            lambda b, r: r["event_log"].update(telemetry_recomputed=False),
            lambda b, r: r["verdict"].update(state="partial"),
            lambda b, r: r["verdict"].update(validator_version="dbv/0.3.0"),
            lambda b, r: b["verdict"].update(validator_version="dbv/0.3.0"),
            lambda b, r: r["evidence"].update(unresolved_storage_targets=1),
            lambda b, r: r["evidence"].update(sampled_metrics=0),
            lambda b, r: r.update(digest="bundle-h0-0"),
            lambda b, r: b["run"].update(run_id="h0-0"),
            lambda b, r: b["run"].update(events_digest="events-h0-0"),
            lambda b, r: b["run"].update(environment_digest="other"),
            lambda b, r: b["run"].update(profile="custom"),
            lambda b, r: b["run"].update(started_at="2026-01-01T00:59:59Z"),
            lambda b, r: b["meta"].update(agent_build_hash="other"),
            lambda b, r: b["scores"].update(scoring_model="dbs/0.2.0-dev"),
            lambda b, r: b["environment"]["platform"].update(scope="container"),
            lambda b, r: b["modules"][0].update(status="degraded"),
            lambda b, r: b["modules"][0]["context"]["darcbench.comparability"].update(fingerprint="x"),
            lambda b, r: b["modules"][0]["metrics"].pop(),
            lambda b, r: b["modules"][0]["metrics"].append(b["modules"][0]["metrics"][0]),
            lambda b, r: b["modules"][0]["metrics"][0].update(unit="changed"),
            lambda b, r: b["modules"][0]["metrics"][0].update(value=0, summary={"n": 1, "median": 0}),
        ]
        for index, change in enumerate(changes):
            with self.subTest(index=index), self.assertRaisesRegex(ValueError, "h0, run 2"):
                campaign([100, 100, 100], change)

    def test_manifest_and_offline_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            agent, path = root / "agent", root / "manifest.csv"
            agent.write_bytes(b"test agent")
            rows = []
            for h in range(3):
                for i in range(10):
                    directory = root / f"h{h}-{i}"
                    directory.mkdir()
                    (directory / "bundle.json").write_text(json.dumps(observation(f"h{h}", i, 100)[0]))
                    (directory / "events.ndjson").touch()
                    rows.append(f"h{h},v{h % 2},{directory.name}")

            def write(series):
                path.write_text("host,vendor,directory\n" + "\n".join(series) + "\n")

            for series in (rows[:20], rows[:-1], rows + [rows[0]],
                           [s.replace("v1", "v0") for s in rows],
                           [rows[1]] + rows[1:], [rows[0].replace("v0", "v2")] + rows[1:]):
                write(series)
                with self.subTest(size=len(series)), self.assertRaises(ValueError):
                    tool.manifest(path)
            write(rows)

            def replay(command, **options):
                self.assertEqual(command[:3], [agent, "--json", "verify"])
                self.assertEqual(command[4], "--events")
                self.assertTrue(options["check"])
                host, index = command[5].parent.name.split("-")
                bundle, result = observation(host, int(index), 100)
                self.assertEqual(json.loads(command[3].read_bytes()), bundle)
                return subprocess.CompletedProcess(command, 0, stdout=json.dumps(result))

            argv = ["calibration.py", str(path), "--agent", str(agent), "--sha256", SHA]
            with patch.object(sys, "argv", argv), patch.object(subprocess, "run", side_effect=replay) as run:
                output = io.StringIO()
                with redirect_stdout(output):
                    self.assertEqual(tool.main(), 0)
                self.assertEqual(json.loads(output.getvalue())["runs"], 30)
                self.assertEqual(run.call_count, 30)
                argv[-1] = "0" * 64
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as failure:
                    tool.main()
                self.assertEqual(failure.exception.code, 2)
                self.assertEqual(run.call_count, 30)


if __name__ == "__main__":
    unittest.main()
