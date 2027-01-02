#!/usr/bin/env python3
"""Contract tests for the field kit. No benchmark, network, or real sensors."""

import argparse
from contextlib import chdir
import copy
from itertools import permutations
import json
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

kit = runpy.run_path(str(Path(__file__).with_name("field-study.py")))
timing = runpy.run_path(str(Path(__file__).with_name("study-field-timing.py")))
replay = runpy.run_path(str(Path(__file__).with_name("verify-field-study.py")))
Stop = kit["Stop"]
TARGET = "x86_64-unknown-linux-musl"
HASH = "f" * 64
VERSIONS = {"cpu.mixed": "4.0.0", "memory.bandwidth": "4.0.0"}
ARCHIVES = ({**VERSIONS, "cpu.mixed": "2.0.0"}, {**VERSIONS, "cpu.mixed": "3.0.0"})
STALE = {**VERSIONS, "cpu.mixed": "1.2.1"}


def readiness():
    domains = {
        "l2": [{"level": 2, "kind": "unified", "size_bytes": 1 << 20, "shared_by": 2,
                "allowed_cpus": 2, "domains": 4}],
        "last_level": [{"level": 3, "kind": "unified", "size_bytes": 16 << 20, "shared_by": 8,
                        "allowed_cpus": 8, "domains": 1}],
    }
    inspect = {"redacted": True, "inventory": {
        "platform": {"scope": "bare_metal", "running_as_root": False},
        "software": {"production_likelihood": "unlikely"},
    }}
    doctor = {
        "agent_version": kit["VERSION"], "ui_bundled": True, "scoring_model": kit["MODEL"],
        "agent_build_hash": "sha256:" + HASH, "build_profile": "release", "build_target": TARGET,
        "scoring_calibrated": False, "profile": "custom", "workload_profile": "standard",
        "modules": list(VERSIONS), "module_versions": VERSIONS.copy(),
        "cpu_temp_c": 40, "cpu_critical_margin_c": 50,
        "preflight": {"passed": True, "risk": "heavy_load", "findings": [],
                      "estimated_network_bytes": 0, "estimated_bytes_written": 0,
                      "estimated_write_volume_bytes": 0},
        "effective_cpus": 8, "worker_limit": 8, "affinity_cpus": 8, "proc_stat_cpus": 8,
        "cgroup_cpu_quota": None, "memory_plan": {"threads": 8, "cache_domains": domains,
                                                 **dict.fromkeys(kit["SHAPE"], 512)},
    }
    return inspect, doctor


def measured(n):
    # A low, outlying measured value and two high warm-ups remain visible.
    numbers = [1] + [10] * 6 + [20] * (n - 7)
    return {
        "key": "metric", "summary": {"n": n}, "direction": "higher_is_better", "unit": "MiB/s",
        "value": 10 if n == 7 else 15, "outliers": [0],
        "samples": [{"rep": i if i < 2 else i - 2, "warmup": i < 2,
                     "value": value, "duration_ms": 270} for i, value in enumerate([99, 99] + numbers)],
    }


def observation(n=14):
    context = {"calibration": {"metric.passes": 3},
               "sampling": {"extended": {"metric": {"additional_reps": 7}} if n == 14 else {}}}
    return kit["measure"](measured(n), "memory.bandwidth", context)


def analysis_input(doctor):
    modules = []
    for name, (version, count) in kit["WORKLOADS"].items():
        suffix = "iterations" if name == "cpu.mixed" else "passes"
        keys = [f"metric{i}" for i in range(count)]
        context = {
            "plan": dict(doctor["memory_plan"]), "threads": 8, "target_rep_ms": 300,
            "sampling": {"base_reps": 7, "max_reps": 14, "stability_bound": 0.15,
                         "extended": {}},
            "calibration": {f"{key}.{suffix}": 2 for key in keys},
            "darcbench.comparability": {"fingerprint": name},
        }
        if name == "memory.bandwidth":
            context["cache_domains"] = doctor["memory_plan"]["cache_domains"]
        modules.append({"module": {"id": name, "version": version}, "status": "completed",
                        "warnings": [], "context": context,
                        "metrics": [dict(measured(7), key=key) for key in keys]})
    return {
        "meta": {"agent_build_hash": "sha256:" + HASH, "agent_version": kit["VERSION"],
                 "build_target": TARGET, "build_profile": "release"},
        "run": {"profile": "custom", "workload_profile": "standard", "state": "completed",
                "duration_ms": 42000, "modules": [m["module"] for m in modules]},
        "scores": {"scoring_model": kit["MODEL"], "uncalibrated": True,
                   "total_is_standard": False},
        "modules": modules,
    }


class FieldStudy(unittest.TestCase):
    def test_warmup_projection_requires_agreement_and_bounds_work(self):
        propose = timing["proposal"]
        for warmups, count in [([200, 400], 100), ([301, 300], 100),
                               ([250, 200], 120), ([400, 360], 83),
                               ([10, 15], 125), ([500, 600], 80)]:
            self.assertEqual(propose(100, warmups), count)
        self.assertEqual(propose(2, [100, 120]), 3)
        self.assertEqual(propose(1, [500, 600]), 1)
        self.assertEqual(propose(1 << 24, [10, 15]), 1 << 24)
        for warmups in ([1], [0, 300], [True, 10], [30, float("nan")]):
            self.assertRaises(ValueError, propose, 2, warmups)

    @staticmethod
    def timing_report(versions=VERSIONS):
        metrics = {f"{name}.m{i}": dict(observation(7), work_per_rep=100)
                   for name, (_, n) in kit["WORKLOADS"].items() for i in range(n)}
        runs = [{"metrics": copy.deepcopy(metrics), "module_versions": versions.copy()} for _ in range(5)]
        for run in runs:
            run["metrics"]["cpu.mixed.m0"].update(duration_ms=310)
        return dict(schema="darcbench.field/2", version=kit["VERSION"], mode="collect",
                    module_versions=versions.copy(),
                    status="complete", runs=runs, summary=kit["summarise"](runs))

    def test_versioned_reports_identify_current_and_archived_plans(self):
        for versions in (VERSIONS, *ARCHIVES):
            with self.subTest(versions=versions):
                report = self.timing_report(versions)
                result = timing["study"](report)
                self.assertEqual(result["module_versions"], versions)
                self.assertIs(result["archive_only"], versions in ARCHIVES)
                for action in ("review", "drift"):
                    view = timing[action](report)
                    self.assertIn("cpu.mixed@" + versions["cpu.mixed"], view)
                    self.assertEqual("Archive only" in view, versions in ARCHIVES)
        for versions in ({**VERSIONS, "memory.bandwidth": "3.0.0"}, {**VERSIONS, "cpu.mixed": "3.0.1"},
                         {**VERSIONS, "cpu.mixed": "4.0.1"}):
            self.assertRaisesRegex(ValueError, "unsupported", timing["study"], self.timing_report(versions))

    def test_versioned_reports_require_one_supported_plan_across_all_attempts(self):
        for versions, other in permutations((VERSIONS, *ARCHIVES), 2):
            report = self.timing_report(versions)
            for index, item in enumerate([report, *report["runs"]]):
                with (self.subTest(versions=versions, other=other, index=index),
                      patch.dict(item, module_versions=other)):
                    for action in ("study", "review", "drift"):
                        self.assertRaisesRegex(ValueError, "differ from the report plan", timing[action], report)

    def test_review_separates_unversioned_archives_from_current_measurements(self):
        report = self.timing_report()

        def rejected():
            for action in ("study", "review", "drift"):
                self.assertRaises(ValueError, timing[action], report)

        with patch.dict(report, module_versions=STALE):
            rejected()
        with patch.dict(report["runs"][1], module_versions=STALE):
            rejected()
        with patch.dict(report["runs"][0]):
            del report["runs"][0]["module_versions"]
            rejected()
        for item in [report, *report["runs"]]:
            item["module_versions"] = STALE
        rejected()
        report["schema"] = "darcbench.field/1"
        rejected()
        del report["module_versions"]
        rejected()
        for run in report["runs"]:
            del run["module_versions"]
        self.assertIsNone(timing["study"](report)["module_versions"])
        self.assertIs(timing["study"](report)["archive_only"], True)
        self.assertIn("Archive only", timing["review"](report))
        self.assertIn("Archive only", timing["drift"](report))
        report["schema"] = "darcbench.field/2"
        rejected()

    def test_projection_reports_harm_and_preserves_the_observations(self):
        report = self.timing_report()
        runs = report["runs"]
        original = copy.deepcopy(report)
        result = timing["study"](report)
        self.assertEqual(report, original)
        self.assertEqual(result["all"]["improved"], 110)
        self.assertEqual(result["all"]["worsened"], 5)
        self.assertEqual(result["cpu.mixed"]["projected_abs_error_fraction"]["over_10_percent"], 5)
        self.assertEqual(result["all"]["observed_abs_error_fraction"]["over_10_percent"], 0)
        self.assertRaises(ValueError, timing["study"], dict(report, status="incomplete"))
        self.assertRaises(ValueError, timing["study"], dict(report, summary={}))
        runs[-1]["metrics"].pop("cpu.mixed.m0")
        self.assertRaises(ValueError, timing["study"], report)

    def test_replacement_range_matches_brute_force_for_both_schedules(self):
        import statistics
        for values in ([1] * 7, [1, 2, 3, 4, 5, 6, 7], [8] * 4 + [10] * 3,
                       [1, 8, 10, 8, 10, 10, 10] * 2, list(range(14, 0, -1))):
            medians = [statistics.median([*values[:i], x, *values[i + 1:]])
                       for i in range(len(values)) for x in [0.1, *values, 100]]
            self.assertEqual(kit["replacement_range"](values), [min(medians), max(medians)])
        self.assertEqual(observation(7)["median_after_one_replacement"], [10, 10])
        self.assertEqual(observation(14)["median_after_one_replacement"], [10, 20])

    def test_terminal_review_ranks_by_cv_and_names_the_most_sensitive_attempt(self):
        report = self.timing_report()
        item = report["runs"][2]["metrics"]["memory.bandwidth.m0"]
        item.update(median=8, first_seven=8, median_after_one_replacement=[8, 10])
        report["summary"] = kit["summarise"](report["runs"])
        original = copy.deepcopy(report)
        rows = timing["review"](report).splitlines()[-23:]
        self.assertEqual(rows[0].split()[0], "memory.bandwidth.m0")
        self.assertEqual(rows[0].split()[-3:], ["25.00%", "3", "0"])
        self.assertEqual(report, original)
        self.assertRaises(ValueError, timing["review"], dict(report, status="incomplete"))
        for invalid in ([9, 10], [0, 9], [8, float("inf")], [8], None):
            with patch.dict(item, median_after_one_replacement=invalid):
                self.assertRaises(ValueError, timing["review"], report)
        del item["median_after_one_replacement"]
        self.assertRaises(ValueError, timing["review"], report)
        self.assertEqual(timing["study"](report)["all"]["series"], 115)

    def test_terminal_review_rejects_control_characters_and_invalid_counts(self):
        report = self.timing_report()
        for run in report["runs"]:
            metrics = run["metrics"]
            metrics["cpu.mixed.\x1b[31m"] = metrics.pop("cpu.mixed.m0")
        report["summary"] = kit["summarise"](report["runs"])
        self.assertRaises(ValueError, timing["review"], report)
        self.assertRaises(ValueError, timing["drift"], report)
        report = self.timing_report()
        report["runs"][0]["metrics"]["cpu.mixed.m0"]["n"] = 6
        report["summary"] = kit["summarise"](report["runs"])
        self.assertRaises(ValueError, timing["review"], report)

    def test_drift_retains_reversals_and_inverts_latency_ratios(self):
        report = self.timing_report()
        for run, value in zip(report["runs"], (10, 8, 12.5, 10, 8)):
            for key in ("cpu.mixed.m0", "memory.bandwidth.m0"):
                item = run["metrics"][key]
                item.update(median=value, first_seven=value, median_after_one_replacement=[value, value])
            run["metrics"]["memory.bandwidth.m0"].update(unit="ns", direction="lower_is_better")
        report["summary"] = kit["summarise"](report["runs"])
        original = copy.deepcopy(report)
        rows = [line.split() for line in timing["drift"](report).splitlines()[-23:]]
        changes = {row[0]: row[5:9] for row in rows}
        self.assertEqual(changes["cpu.mixed.m0"], ["-20.00%", "+25.00%", "+0.00%", "-20.00%"])
        self.assertEqual(changes["memory.bandwidth.m0"], ["+25.00%", "-20.00%", "+0.00%", "+25.00%"])
        self.assertEqual(report, original)

    def test_drift_surfaces_a_hidden_outlier_and_paired_extension_effect(self):
        report = self.timing_report()
        runs = report["runs"]
        # One low sample leaves all run medians, MAD and replacement bounds unchanged.
        for run in runs:
            for item in run["metrics"].values():
                item.update(within_cv=0, outliers=0)
        runs[2]["metrics"]["memory.bandwidth.m1"] = observation(7)
        report["summary"] = kit["summarise"](runs)
        row = timing["drift"](report).splitlines()[-23].split()
        self.assertEqual(row[:5], ["memory.bandwidth.m1", "0.00%", "0.00%",
                                  f"{observation(7)['within_cv']:.2%}", "3"])
        self.assertEqual(row[5:], ["+0.00%"] * 4 + ["0"])
        runs[1]["metrics"]["cpu.mixed.m1"] = observation(14)
        report["summary"] = kit["summarise"](runs)
        row = timing["drift"](report).splitlines()[-23].split()
        self.assertEqual(row[:3], ["cpu.mixed.m1", "0.00%", "20.33%"])
        self.assertEqual(row[4:], ["2", "+50.00%", "+0.00%", "+0.00%", "+0.00%", "1"])

    def test_drift_refuses_missing_or_impossible_observations(self):
        archive = self.timing_report(ARCHIVES[0])
        for run in archive["runs"]:
            for item in run["metrics"].values():
                del item["median_after_one_replacement"], item["warmup_ms"]
        self.assertIn("R5", timing["drift"](archive))
        report = self.timing_report()
        for index in (0, 2, 4):
            run = report["runs"][index]
            with patch.dict(run["metrics"]):
                del run["metrics"]["cpu.mixed.m0"]
                self.assertRaisesRegex(ValueError, "Metric set", timing["drift"], report)
        # A changed low within-run value can leave both the median and maximum unchanged.
        item = report["runs"][1]["metrics"]["cpu.mixed.m0"]
        for field, bad in (("within_cv", -1), ("within_cv", False), ("within_cv", float("inf")),
                           ("within_cv", 3), ("within_cv", float("nan")), ("unit", ""),
                           ("median", None), ("median", 0), ("first_seven", True),
                           ("first_seven", 9), ("duration_ms", float("nan"))):
            with self.subTest(field=field, bad=bad), patch.dict(item, {field: bad}):
                for mode in ("study", "review", "drift"):
                    self.assertRaises(ValueError, timing[mode], report)
        for field, bad in (("unit", "ns"), ("direction", "lower_is_better")):
            with patch.dict(item, {field: bad}), self.assertRaisesRegex(timing["kit"]["Stop"], "definition"):
                timing["drift"](report)
        for run in report["runs"]:
            run["metrics"]["cpu.mixed.m0"]["direction"] = "unknown"
        report["summary"] = kit["summarise"](report["runs"])
        self.assertRaisesRegex(ValueError, "direction", timing["drift"], report)

    def test_drift_cli_rejects_duplicate_fields_without_echoing_them(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "report.json"
            command = [sys.executable, "-I", timing["__file__"], "--drift", path]
            report = json.dumps(self.timing_report())
            path.write_text(report)
            result = subprocess.run(command, text=True, capture_output=True, check=True)
            self.assertIn("R5", result.stdout)
            path.write_text(report.replace('"median":', '"median":"PRIVATE","median":', 1))
            result = subprocess.run(command, text=True, capture_output=True)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, "")
            self.assertNotIn("PRIVATE", result.stderr)

    def test_packaged_output_is_normalised_before_the_agent_sees_it(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            package = root / "release"
            package.mkdir()
            with chdir(package):
                for part in ("preview", "measurements"):
                    output = kit["study_output"](Path("..") / part)
                    self.assertEqual(output, root / part)
                    self.assertNotIn("..", (output / "state").parts)
                    self.assertFalse(output.exists())

    def test_output_must_not_normalise_through_a_link_or_missing_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "real").mkdir(mode=0o700)
            (root / "link").symlink_to(root / "real", target_is_directory=True)
            for component in ("link", "missing"):
                for name in ("preview", "../preview"):
                    with self.subTest(component=component, name=name):
                        with self.assertRaises((OSError, Stop)):
                            kit["study_output"](root / component / name)
            self.assertFalse((root / "preview").exists())
            self.assertFalse((root / "real/preview").exists())

    def test_admission(self):
        inspect, doctor = readiness()
        baseline = copy.deepcopy(doctor)
        doctor["memory_plan"]["budget_bytes"] = 42
        self.assertEqual(kit["admit"](inspect, doctor, baseline), "bare_metal")
        for key, value in (("effective_cpus", 4), ("proc_stat_cpus", 12), ("cpu_temp_c", None),
                           ("cpu_temp_c", 46), ("cpu_critical_margin_c", 9), ("cgroup_cpu_quota", 2),
                           ("scoring_calibrated", True), ("profile", "standard"),
                           ("workload_profile", "quick"), ("modules", ["cpu.mixed"])):
            with self.subTest(key=key), self.assertRaises(Stop):
                kit["admit"](inspect, {**doctor, key: value}, baseline)
        for item, key, value in [
            (inspect["inventory"]["platform"], "scope", "virtual_machine"),
            (inspect["inventory"]["platform"], "running_as_root", True),
            (inspect["inventory"]["software"], "production_likelihood", "possible"),
            (doctor["memory_plan"], "cache_bytes", 4096),
            (doctor["preflight"], "passed", False),
            (doctor["preflight"], "estimated_network_bytes", 1),
            (doctor["preflight"], "estimated_write_volume_bytes", 1),
            (doctor["preflight"], "risk", "production_risk"),
            (doctor["preflight"], "findings", [{"check": "system.load", "blocking": False,
                                                 "severity": "warning"}]),
        ]:
            with self.subTest(key=key), patch.dict(item, {key: value}), self.assertRaises(Stop):
                kit["admit"](inspect, doctor, baseline)

    def test_cache_coverage_is_required_before_any_load(self):
        inspect, doctor = readiness()
        plan = doctor["memory_plan"]
        plan["cache_review"] = {"multi_small": True}
        self.assertEqual(kit["admit"](inspect, doctor, None), "bare_metal")
        baseline = copy.deepcopy(doctor)
        plan["cache_domains"]["l2"][0]["size_bytes"] *= 2
        with self.assertRaisesRegex(Stop, "Cache domains changed"):
            kit["admit"](inspect, doctor, baseline)
        for invalid in [None, {}, {"l2": [], "last_level": []}]:
            with patch.dict(plan, cache_domains=invalid), self.assertRaisesRegex(Stop, "Cache domain coverage"):
                kit["admit"](inspect, doctor, None)

    def test_versions_are_required_before_any_load(self):
        inspect, doctor = readiness()
        for versions in (*ARCHIVES, STALE, {"cpu.mixed": "4.0.0"}, {**VERSIONS, "other": "1.0.0"}):
            with self.subTest(versions=versions), self.assertRaisesRegex(Stop, "doctor.*cpu.mixed@4.0.0"):
                kit["admit"](inspect, dict(doctor, module_versions=versions), None)
        del doctor["module_versions"]
        self.assertRaisesRegex(Stop, "workload versions", kit["admit"], inspect, doctor, None)

    @staticmethod
    def package(root):
        folder = root / "hwmon/hwmon1"
        folder.mkdir(parents=True)
        (folder / "name").write_text("coretemp")
        (folder / "temp1_label").write_text("Package id 0")
        (folder / "temp1_input").write_text("40000")
        return folder

    def test_refusal_summary_preserves_both_gates_without_echoing_messages(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "doctor.json"
            hw = root / "hwmon0"
            hw.mkdir()
            (hw / "name").write_text("coretemp")
            for core in (0, 1, 2, 8, 9, 10):
                (hw / f"temp{core+2}_label").write_text(f"Core {core}")
            path.write_text(json.dumps({"cpu_temp_c": None, "preflight": {
                "risk": "production_risk", "findings": [{"message": "private"}]}}))
            self.assertEqual(kit["refusal_summary"](path, root),
                             " (production risk, CPU temperature unavailable, "
                             "Intel core channels visible without a package channel)")
            (hw / "temp1_label").write_text("Package id 0")
            self.assertEqual(kit["refusal_summary"](path, root),
                             " (production risk, CPU temperature unavailable)")
            path.write_text(json.dumps({"preflight": {"risk": "production_risk", "findings": [
                {"check": "system.production", "message": "PRIVATE"},
                {"check": "system.listener_coverage"}, {"check": "system.load"},
                {"check": "state.directory", "blocking": True, "message": "PRIVATE"},
                {"check": "storage.results_inodes", "blocking": True, "message": "PRIVATE"},
                {"check": "PRIVATE", "blocking": True}, {"check": "PRIVATE", "blocking": True},
                {"check": "PRIVATE"}]}}))
            self.assertEqual(kit["refusal_summary"](path, root),
                             " (production risk, system.production, system.listener_coverage, "
                             "system.load, state.directory, storage.results_inodes, other blocker)")
            for invalid in (b"", b"null", b"[]", b"{}", b'{"preflight":null}', b"\xff"):
                path.write_bytes(invalid)
                self.assertEqual(kit["refusal_summary"](path, root), "")

    def test_production_categories_cannot_echo_agent_data_or_change_admission(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "doctor.json"
            plan = {"findings": [{"check": "system.production", "message": "PRIVATE"}]}
            for indicators, expected in [
                ({"hosting_panel": True, "service_listener": False}, ", hosting panel"),
                ({"service_listener": True}, ", service listener"),
                ({"hosting_panel": True, "service_listener": True}, ", hosting panel, service listener"),
                ({"service_listener": 1, "hosting_panel": "PRIVATE", "PRIVATE": True}, ""),
                (["PRIVATE"], ""),
            ]:
                path.write_text(json.dumps({"preflight": plan, "production_indicators": indicators}))
                self.assertEqual(kit["refusal_summary"](path, Path(tmp)),
                                 f" (system.production{expected})")
            path.write_text(json.dumps({"preflight": {"findings": []},
                                        "production_indicators": {"service_listener": True}}))
            self.assertEqual(kit["refusal_summary"](path, Path(tmp)), "")

    def test_doctor_exit_remains_fatal_with_diagnostics(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with patch.object(subprocess, "Popen") as spawn:
                spawn.return_value.returncode = 2
                spawn.return_value.poll.return_value = 2
                def output(*args, **kwargs):
                    kwargs["stdout"].write(b'{"preflight":{"risk":"production_risk"}}')
                    return spawn.return_value
                spawn.side_effect = output
                with self.assertRaisesRegex(Stop, "doctor exited with 2 .*production risk"):
                    kit["invoke"](Path("agent"), root, "doctor", kit["PLAN"])
                self.assertEqual(spawn.call_count, 1)
                self.assertEqual(json.loads((root / "doctor.status.json").read_bytes())["exit"], 2)

    def core_fixture(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        cpus = root / "devices/system/cpu"
        cpus.mkdir(parents=True)
        for field in ("online", "present"):
            (cpus / field).write_text("0-23")
        for socket in range(2):
            device = root / f"devices/platform/coretemp.{socket}"
            device.mkdir(parents=True)
            hw = root / f"class/hwmon/hwmon{socket}"
            hw.mkdir(parents=True)
            (hw / "name").write_text("coretemp")
            (hw / "device").symlink_to(device)
            for offset, core in enumerate((0, 1, 2, 8, 9, 10)):
                first = offset * 2 + (1 - socket)
                for cpu in (first, first + 12):
                    path = cpus / f"cpu{cpu}/topology"
                    path.mkdir(parents=True)
                    (path / "physical_package_id").write_text(str(socket))
                    (path / "core_id").write_text(str(core))
                    (path / "die_id").write_text("0")
                    (path / "thread_siblings_list").write_text(f"{first},{first+12}")
                for name, value in dict(label=f"Core {core}", input="35000", crit="96000",
                                        max="80000", crit_alarm="0").items():
                    (hw / f"temp{core+2}_{name}").write_text(value)
        return root / "class", hw

    def test_core_only_sparse_ids_and_independent_margins(self):
        root, hw = self.core_fixture()
        (hw / "temp2_crit").write_text("55000")
        (hw / "temp2_max").write_text("52000")
        (hw / "temp12_input").write_text("62000")
        result = kit["observe"](kit["monitors"](root))
        self.assertEqual(result["cpu_core_coverage"], dict(channels=12, alarm=False, at_max=False))
        self.assertEqual((result["max_c"], result["min_critical_margin_c"]), (62, 20))
        kit["check_temperature"](result, baseline_c=60)

    def test_core_only_accepts_channels_in_discovery_order(self):
        root, _ = self.core_fixture()
        for hw in (root / "hwmon").iterdir():
            for path in sorted(hw.glob("temp1[0-2]_*")):
                channel, _, suffix = path.name.partition("_")
                path.rename(hw / f"temp{int(channel.removeprefix('temp')) - 5}_{suffix}")
        (hw / "temp7_input").write_text("62000")
        result = kit["observe"](kit["monitors"](root))
        self.assertEqual(result["cpu_core_coverage"], dict(channels=12, alarm=False, at_max=False))
        self.assertEqual((result["max_c"], result["min_critical_margin_c"]), (62, 34))
        (hw / "temp7_label").write_text("Core 0")
        self.assertRaisesRegex(Stop, "Duplicate core label", kit["monitors"], root)

    def test_core_only_topology_and_limits_cannot_change(self):
        root, hw = self.core_fixture()
        sensors = kit["monitors"](root)
        cpus = root.parent / "devices/system/cpu"
        for path, value in [(hw / "temp12_label", "Core 0"), (hw / "temp12_max", "79000"),
                            (hw / "temp12_crit", "95000"), (hw / "name", "other"),
                            (hw / "temp2_input", "0"), (hw / "temp2_crit_alarm", "2"),
                            (cpus / "online", "0-22"), (cpus / "cpu0/topology/die_id", "1"),
                            (cpus / "cpu0/topology/thread_siblings_list", "0")]:
            original = path.read_text()
            path.write_text(value)
            with self.subTest(path=path), self.assertRaises(Stop):
                kit["observe"](sensors)
            path.write_text(original)
        for path in hw.glob("temp12_*"):
            path.unlink()
        self.assertRaises(Stop, kit["monitors"], root)

    def test_core_only_preserves_valid_terminal_readings(self):
        root, hw = self.core_fixture()
        sensors = kit["monitors"](root)
        for key, value, flag in (("crit_alarm", "1", "alarm"), ("input", "80000", "at_max")):
            path = hw / f"temp2_{key}"
            original = path.read_text()
            path.write_text(value)
            reading = kit["observe"](sensors)
            self.assertTrue(reading["cpu_core_coverage"][flag])
            self.assertRaises(Stop, kit["check_temperature"], reading)
            path.write_text(original)

    def test_core_only_requires_agreement_with_inventory(self):
        inspect, doctor = readiness()
        inspect["inventory"]["cpu"] = {"physical_cores": 12}
        doctor.update(cpu_core_coverage=dict(channels=12, alarm=False, at_max=False),
                      cpu_critical_margin_partial=False)
        self.assertRaisesRegex(Stop, "thermal source", kit["admit"], inspect, doctor, None)
        declaration = dict(check="cpu.core_channels", severity="info", blocking=False)
        doctor["preflight"]["findings"] = [declaration]
        with patch.dict(doctor["preflight"], findings=[declaration, declaration]):
            self.assertRaisesRegex(Stop, "Duplicate", kit["admit"], inspect, doctor, None)
        self.assertRaisesRegex(Stop, "Thermal source changed", kit["admit"], inspect, doctor,
                               readiness()[1])
        self.assertEqual(kit["admit"](inspect, doctor, None), "bare_metal")
        for field, value in [("channels", 11), ("alarm", True), ("at_max", True)]:
            with patch.dict(doctor["cpu_core_coverage"], {field: value}), self.assertRaises(Stop):
                kit["admit"](inspect, doctor, None)
        for field, value in [("cpu_critical_margin_partial", True), ("cpu_critical_margin_c", None)]:
            with patch.dict(doctor, {field: value}), self.assertRaises(Stop):
                kit["admit"](inspect, doctor, None)

    def test_thermal_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = self.package(root)
            sensors = kit["monitors"](root)
            temp = folder / "temp1_input"
            temp.write_text("0")
            self.assertRaises(Stop, kit["observe"], sensors)
            for value in (85000, 91000):
                temp.write_text(str(value))
                self.assertRaises(Stop, kit["check_temperature"], kit["observe"](sensors))
            temp.write_text("80000")
            warm = kit["observe"](sensors)
            self.assertEqual(warm["max_c"], 80)
            self.assertIsNone(warm["min_critical_margin_c"])
            kit["check_temperature"](warm)
            self.assertRaises(Stop, kit["check_temperature"], warm, baseline_c=76)
            for suffix, value in (("fault", "1"), ("enable", "0")):
                flag = temp.with_name("temp1_" + suffix)
                flag.write_text(value)
                self.assertRaises(Stop, kit["observe"], sensors)
                flag.unlink()

    def test_last_start_check_stays_stricter_than_the_running_guard(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = self.package(root)
            (folder / "temp1_crit").write_text("80000")
            sensors = kit["monitors"](root)
            for value, baseline, start, running in [
                (69000, 64, True, True),     # Exactly 5 C above the first start.
                (69001, 64, False, True),
                (69999, 66, True, True),
                (70000, 66, False, True),    # Exactly 10 C of headroom.
                (73000, 66, False, True),
                (75000, 66, False, False),   # Exactly 5 C of headroom.
            ]:
                (folder / "temp1_input").write_text(str(value))
                reading = kit["observe"](sensors)
                self.assertEqual(reading["min_critical_margin_c"], (80000 - value) / 1000)
                for base, allowed in [(baseline, start), (None, running)]:
                    with self.subTest(value=value, base=base):
                        if allowed:
                            kit["check_temperature"](reading, baseline_c=base)
                        else:
                            self.assertRaises(Stop, kit["check_temperature"], reading, baseline_c=base)

    def test_observer_rejects_reused_channels_and_lost_limits(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = self.package(root)
            crit = folder / "temp1_crit"
            for value in ("0", "88", "150001"):
                crit.write_text(value)
                self.assertRaises(Stop, kit["monitors"], root)
            crit.write_text("88000")
            zone = root / "thermal/thermal_zone0"
            zone.mkdir(parents=True)
            (zone / "type").write_text("x86_pkg_temp")
            (zone / "temp").write_text("50000")
            sensors = kit["monitors"](root)
            self.assertEqual(kit["observe"](sensors), dict(max_c=50, min_critical_margin_c=48,
                                                           sensors=2, critical_limits=1))
            for path, replacement in [(folder / "name", "other"), (folder / "temp1_label", "Core 0"),
                                      (zone / "type", "other"), (crit, "90000")]:
                old = path.read_text()
                path.write_text(replacement)
                self.assertRaises(Stop, kit["observe"], sensors)
                path.write_text(old)
            crit.unlink()
            self.assertRaises(Stop, kit["observe"], sensors)

    def test_k10temp_follows_the_label_and_never_pairs_a_tctl_fallback(self):
        for channels, peak, margin in [
            (dict(Tdie=60000, Tctl=87000), 60, 35),   # Linux 4.18 to 5.6.
            (dict(Tctl=87000, Tdie=60000), 60, 35),   # Linux 5.7 to 5.14, or a Tctl offset.
            (dict(Tctl=70000, Tccd1=91000), 70, None),  # Linux 5.15 and later.
        ]:
            with self.subTest(channels=channels), tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp) / "hwmon/hwmon0"
                folder.mkdir(parents=True)
                (folder / "name").write_text("k10temp")
                for i, (label, value) in enumerate(channels.items(), 1):
                    for field, text in dict(label=label, input=value, crit=95000).items():
                        (folder / f"temp{i}_{field}").write_text(str(text))
                sensors = kit["monitors"](Path(tmp))
                self.assertEqual(kit["observe"](sensors), dict(
                    max_c=peak, min_critical_margin_c=margin, sensors=1,
                    critical_limits=int(margin is not None)))
                (folder / "temp1_label").write_text("other")
                (folder / "temp2_label").write_text("other")
                self.assertRaisesRegex(Stop, "identity changed", kit["observe"], sensors)

    def test_md_snapshot_rejects_maintenance_gaps_and_degraded_arrays(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc = root / "proc"
            snapshot = lambda: kit["md_snapshot"](root, proc)
            self.assertEqual(snapshot(), ())
            proc.write_text("Personalities : [raid1]\nmd9 : active raid1\n")
            self.assertRaisesRegex(Stop, "coverage", snapshot)
            md = root / "md9/md"
            md.mkdir(parents=True)
            (md / "level").write_text("raid0")
            self.assertEqual(snapshot(), (("md9", "raid0"),))
            (md / "level").write_text("raid1")
            self.assertRaises(Stop, snapshot)
            (md / "degraded").write_text("0")
            for state in ("check", "resync", "repair", "recover", "reshape", "frozen", "PRIVATE"):
                (md / "sync_action").write_text(state)
                self.assertRaisesRegex(Stop, "busy, degraded or unreadable", snapshot)
            (md / "sync_action").write_text("idle")
            self.assertEqual(snapshot(), (("md9", "raid1"),))
            for count in ("1", "", "invalid"):
                (md / "degraded").write_text(count)
                self.assertRaises(Stop, snapshot)

    def test_field_rechecks_the_signed_array_status(self):
        inventory = readiness()[0]["inventory"]
        md = dict(arrays=2, checking=0, rebuilding=0, degraded=0, unknown=0)
        inventory["storage"] = {"md_raid": md}
        self.assertEqual(kit["check_machine"](inventory), "bare_metal")
        for field, value in [("checking", 1), ("unknown", 1), ("degraded", 1),
                             ("rebuilding", 1), ("arrays", 0), ("checking", False)]:
            with patch.dict(md, {field: value}), self.assertRaisesRegex(Stop, "RAID"):
                kit["check_machine"](inventory)
        md["mismatch_reports"] = 1
        self.assertEqual(kit["check_machine"](inventory), "bare_metal")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "doctor.json"
            plan = readiness()[1]["preflight"]
            plan["findings"] = [{"check": "storage.md_raid", "severity": "info",
                                 "blocking": False, "message": "PRIVATE"}]
            self.assertRaisesRegex(Stop, "safety", kit["check_preflight"], plan)
            path.write_text(json.dumps({"preflight": plan, "md_raid": {"PRIVATE": True}}))
            self.assertEqual(kit["refusal_summary"](path, Path(tmp)), " (storage.md_raid)")

    def test_md_guard_refuses_before_launch_and_interrupts_during_collection(self):
        for scenario, calls in [("before", [Stop("RAID")]),
                                ("during", [(), Stop("RAID")]),
                                ("changed", [(), (("md1", "raid1"),)]),
                                ("after", [(), Stop("RAID")])]:
            with self.subTest(case=scenario), tempfile.TemporaryDirectory() as tmp, \
                    patch.object(subprocess, "Popen") as spawn, \
                    patch.dict(kit["invoke"].__globals__, {"md_snapshot": unittest.mock.Mock(side_effect=calls)}):
                directory = Path(tmp)
                self.package(directory)
                proc = spawn.return_value
                proc.poll.return_value = 0 if scenario == "after" else None
                proc.returncode = 0 if scenario == "after" else 130
                with self.assertRaisesRegex(Stop, "RAID"):
                    kit["invoke"]("agent", directory, "run", kit["PLAN"], kit["monitors"](directory))
                if scenario == "before":
                    spawn.assert_not_called()
                elif scenario == "after":
                    proc.send_signal.assert_not_called()
                else:
                    proc.send_signal.assert_called_once_with(signal.SIGINT)
                    proc.wait.assert_called_once_with(timeout=90)

    @patch.dict(kit["invoke"].__globals__, {"md_snapshot": lambda: ()})
    def test_wall_clock_limits_final_wait_and_rejects_late_success(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "Popen") as spawn:
            directory = Path(tmp)
            self.package(directory)
            proc = spawn.return_value
            proc.returncode = 0
            proc.poll.side_effect = [None, 0, 0]
            times = [0, 899, 899.75, 900, 900]
            with patch.object(kit["time"], "monotonic", side_effect=times):
                with self.assertRaisesRegex(Stop, "wall time"):
                    kit["invoke"]("agent", directory, "run", kit["PLAN"], kit["monitors"](directory))
            proc.wait.assert_called_once_with(timeout=0.25)
            proc.send_signal.assert_not_called()
            self.assertEqual(json.loads((directory / "run.status.json").read_bytes())["seconds"], 900)

    @patch.dict(kit["invoke"].__globals__, {"md_snapshot": lambda: ()})
    def test_observer_overrun_interrupts_before_wait_and_keeps_the_reading(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "Popen") as spawn:
            directory = Path(tmp)
            self.package(directory)
            proc = spawn.return_value
            proc.returncode = 130
            proc.poll.return_value = None
            with patch.object(kit["time"], "monotonic", side_effect=[0, 899.9, 900.01, 902]):
                with self.assertRaisesRegex(Stop, "wall time"):
                    kit["invoke"]("agent", directory, "run", kit["PLAN"], kit["monitors"](directory))
            proc.send_signal.assert_called_once_with(signal.SIGINT)
            proc.wait.assert_called_once_with(timeout=90)
            self.assertEqual(json.loads((directory / "temperatures.ndjson").read_bytes())["max_c"], 40)

    @patch.dict(kit["invoke"].__globals__, {"md_snapshot": lambda: ()})
    def test_guard_interrupts_and_waits_for_the_agent(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "Popen") as spawn:
            directory = Path(tmp)
            folder = self.package(directory)
            (folder / "temp1_input").write_text("86000")
            sensors = kit["monitors"](directory)
            proc = spawn.return_value
            proc.poll.return_value = None
            proc.returncode = 130
            self.assertRaises(Stop, kit["invoke"], "agent", directory, "run", kit["PLAN"], sensors)
            proc.send_signal.assert_called_once_with(signal.SIGINT)
            proc.wait.assert_called_once()
            self.assertEqual(json.loads((directory / "temperatures.ndjson").read_text())["max_c"], 86)
            self.assertEqual(json.loads((directory / "run.status.json").read_bytes())["exit"], 130)

    @patch.dict(kit["invoke"].__globals__, {"md_snapshot": lambda: ()})
    def test_channel_replacement_interrupts_the_agent(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "Popen") as spawn:
            directory = Path(tmp)
            folder = self.package(directory)
            sensors = kit["monitors"](directory)
            (folder / "temp1_label").write_text("Core 0")
            proc = spawn.return_value
            proc.poll.return_value = None
            proc.returncode = 130
            with self.assertRaisesRegex(Stop, "CPU sensor identity changed"):
                kit["invoke"]("agent", directory, "run", kit["PLAN"], sensors)
            proc.send_signal.assert_called_once_with(signal.SIGINT)
            proc.wait.assert_called_once_with(timeout=90)
            self.assertEqual(json.loads((directory / "run.status.json").read_bytes())["exit"], 130)

    def test_summary_weights_runs_equally_and_retains_extensions(self):
        runs = [{"metrics": {"metric": observation(n)}} for n in (7, 7, 7, 14, 14)]
        runs[-1]["metrics"]["metric"].update(duration_ms=150, work_per_rep=1)
        result = kit["summarise"](runs)["metric"]
        self.assertEqual((result["measured"], result["extensions"]), (49, 2))
        self.assertEqual((result["selected"]["median"], result["selected"]["max"]), (10, 15))
        self.assertEqual(result["first_seven"]["cv"], 0)
        self.assertGreater(result["selected"]["cv"], 0)
        self.assertAlmostEqual(result["median_abs_timing_error_fraction"], 0.1)
        self.assertEqual(result["max_abs_timing_error_fraction"], 0.5)
        self.assertEqual((result["work_per_rep_min"], result["work_per_rep_max"]), (1, 3))
        self.assertEqual(result["median_within_cv"], observation(7)["within_cv"])
        self.assertEqual(result["max_within_cv"], observation(14)["within_cv"])
        self.assertRaises(Stop, kit["summarise"], runs[:-1])
        runs[0]["metrics"]["metric"]["unit"] = "GiB/s"
        self.assertRaises(Stop, kit["summarise"], runs)

    def test_within_run_dispersion_retains_outliers_but_excludes_warmups(self):
        metric = measured(7)
        metric["samples"][0]["duration_ms"] = 410
        context = {"sampling": {"extended": {}}, "calibration": {"metric.iterations": 2}}
        result = kit["measure"](metric, "cpu.mixed", context)
        self.assertEqual(result["warmup_ms"], [410, 270])
        self.assertEqual(result["duration_ms"], 270)
        self.assertAlmostEqual(result["within_cv"], (81 / 7) ** 0.5 / (61 / 7))
        self.assertEqual(result["within_scaled_relative_mad"], 0)
        self.assertEqual(result["interior_gap_fraction"], 0)

    def test_interior_gap_ignores_lone_extremes_and_retains_repeated_shifts(self):
        gap = kit["interior_gap"]
        self.assertEqual(gap([1, 10, 10, 10, 10, 10, 100]), 0)
        # Either side may have only two measurements. Order is immaterial.
        self.assertAlmostEqual(gap([10, 8, 10, 10, 8, 10, 10]), 0.2)
        self.assertAlmostEqual(gap([8] * 12 + [10] * 2), 0.2)
        self.assertAlmostEqual(gap([8, 8, 10, 10, 11, 11, 100]), 0.2)

    def test_no_reordering_or_missing_samples(self):
        for key, value in (("rep", 0), ("warmup", True), ("value", float("nan")), ("duration_ms", 0)):
            metric = measured(7)
            metric["samples"][4][key] = value
            self.assertRaises(Stop, kit["measure"], metric, "memory.bandwidth",
                              {"sampling": {"extended": {}}})
        self.assertRaises(Stop, kit["measure"], measured(14), "memory.bandwidth",
                          {"sampling": {"extended": {}}})

    def test_analysis_binds_results_to_the_build_and_preflight(self):
        _, doctor = readiness()
        bundle = analysis_input(doctor)
        modules = bundle["modules"]
        result, _ = kit["analyse"](bundle, doctor, HASH, TARGET)
        self.assertEqual(len(result["metrics"]), 23)
        self.assertEqual(result["module_versions"], VERSIONS)
        # Even a consistent older plan and result from the same RC are ineligible.
        for versions in (*ARCHIVES, STALE):
            with patch.dict(modules[0]["module"], version=versions["cpu.mixed"]):
                with self.assertRaisesRegex(Stop, "bundle.*cpu.mixed@4.0.0"):
                    kit["analyse"](bundle, doctor, HASH, TARGET)
        self.assertRaises(Stop, kit["analyse"], bundle, doctor, "e" * 64, TARGET)
        self.assertRaises(Stop, kit["analyse"], bundle, doctor, HASH, "other")
        with patch.dict(modules[1]["context"], cache_domains=None):
            with self.assertRaisesRegex(Stop, "Actual cache domains changed"):
                kit["analyse"](bundle, doctor, HASH, TARGET)
        modules[1]["context"]["plan"]["single_bytes"] += 1
        self.assertRaises(Stop, kit["analyse"], bundle, doctor, HASH, TARGET)

    def test_signed_package_peak_and_margins_between_observer_readings(self):
        check = kit["check_signed_thermals"]
        signed = dict(findings=[])
        summary = dict(samples=4, cpu_temp_c_max=62)
        bundle = dict(telemetry=summary)
        check({}, signed, bundle)  # Thermal zone without a critical limit
        doctor = dict(cpu_critical_margin_c=50)
        self.assertRaises(Stop, check, doctor, signed, bundle)
        summary.update(cpu_critical_margin_c_min=31, cpu_critical_margin_samples=4)
        check(doctor, signed, bundle)
        for key, bad in [("cpu_temp_c_max", 85), ("cpu_temp_c_max", None),
                         ("cpu_temp_c_max", float("nan")), ("samples", 0),
                         ("cpu_critical_margin_samples", 3), ("cpu_critical_margin_c_min", 5),
                         ("cpu_critical_margin_c_min", float("inf"))]:
            with self.subTest(key=key), patch.dict(summary, {key: bad}), self.assertRaises(Stop):
                check(doctor, signed, bundle)
        summary["cpu_critical_margin_c_min"] = 4
        self.assertRaises(Stop, check, {}, signed, bundle)

    def test_signed_core_summary_matches_doctor_and_retains_every_margin(self):
        coverage = dict(channels=12, alarm=False, at_max=False)
        doctor = dict(cpu_core_coverage=coverage)
        signed = dict(findings=[dict(check="cpu.core_channels")])
        summary = dict(cpu_core_coverage=coverage, samples=3, cpu_critical_margin_samples=3,
                       cpu_temp_c_max=61, cpu_critical_margin_c_min=35)
        check = kit["check_signed_thermals"]
        bundle = dict(telemetry=summary)
        check(doctor, signed, bundle)
        self.assertRaises(Stop, check, doctor, dict(findings=[]), bundle)
        for name, value in [("samples", 0), ("cpu_critical_margin_samples", 2),
                            ("cpu_critical_margin_partial", True), ("cpu_temp_c_max", 85),
                            ("cpu_critical_margin_c_min", 5), ("cpu_core_coverage", None),
                            ("cpu_core_coverage", dict(coverage, alarm=True)),
                            ("cpu_core_coverage", dict(coverage, channels=11))]:
            with self.subTest(field=name), patch.dict(summary, {name: value}), self.assertRaises(Stop):
                check(doctor, signed, bundle)

    def test_core_observer_disagreement_stops_before_run_and_preserves_start(self):
        inspect, doctor = readiness()
        inspect["inventory"]["cpu"] = {"physical_cores": 12}
        doctor["preflight"]["findings"] = [dict(check="cpu.core_channels", severity="info", blocking=False)]
        doctor.update(cpu_core_coverage=dict(channels=12, alarm=False, at_max=False),
                      cpu_critical_margin_partial=False)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            args = argparse.Namespace(output=root, binary=root / "agent", sha256=HASH, target=TARGET, collect=True)
            inputs = iter([inspect, doctor])
            observed = dict(max_c=42, min_critical_margin_c=54, sensors=11, critical_limits=11,
                            cpu_core_coverage=dict(channels=11, alarm=False, at_max=False))
            with patch.dict(kit["study"].__globals__, {
                "digest": lambda _: HASH, "invoke": lambda *_: next(inputs), "MIN_FREE": 0,
                "monitors": lambda: ["fixture"], "observe": lambda _: observed,
                "collect": lambda *_: self.fail("Unexpected workload"),
            }), self.assertRaisesRegex(Stop, "disagree"):
                kit["study"](args, {"runs": []})
            self.assertEqual(json.loads((root / "attempt-01/starting-temperatures.json").read_bytes()), observed)

    def test_five_local_attempts_or_an_early_stop(self):
        inspect, doctor = readiness()
        metric = observation()
        for case in ("preview", "complete", "drift", "refused", "cancelled", "missing domains",
                     "different executable", "unknown executable", "debug", "wrong target",
                     "not cooled", "low margin", "replaced sensor"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                args = argparse.Namespace(binary=Path(tmp) / "agent", output=Path(tmp),
                                          collect=case != "preview", sha256=HASH, target=TARGET)
                report = {"runs": []}
                calls = []
                waits = []

                def invoke(binary, folder, action, arguments=(), sensors=None):
                    calls.append(action)
                    if action == "inspect":
                        return inspect
                    if action == "doctor":
                        self.assertEqual(arguments, [*kit["PLAN"], "--expect-agent-sha256", HASH])
                        if case == "different executable":
                            return dict(doctor, agent_build_hash="sha256:" + "a" * 64)
                        if case == "unknown executable":
                            return {k: v for k, v in doctor.items() if k != "agent_build_hash"}
                        if case == "debug":
                            return dict(doctor, build_profile="debug")
                        if case == "wrong target":
                            return dict(doctor, build_target="x86_64-unknown-linux-gnu")
                        if case == "refused":
                            raise Stop("refused")
                        if case == "missing domains":
                            return {**doctor, "memory_plan": {**doctor["memory_plan"], "cache_domains": None}}
                        return doctor
                    if action == "verify":
                        self.assertTrue(all(p.is_file() for p in arguments[::2]))
                        return {}
                    self.assertEqual((action, arguments), ("run", [*kit["PLAN"], "--expect-agent-sha256", HASH]))
                    name = f"run_{calls.count('run'):032x}"
                    directory = Path(tmp) / "state/runs" / name
                    directory.mkdir(parents=True)
                    data = {"run": {"run_id": name}, "environment": inspect["inventory"],
                            "telemetry": dict(samples=2, cpu_temp_c_max=55,
                                              cpu_critical_margin_samples=2,
                                              cpu_critical_margin_c_min=40)}
                    (directory / "bundle.json").write_text(json.dumps(data))
                    (directory / "events.ndjson").write_text(json.dumps(
                        {"type": "run.preflight.completed", **doctor["preflight"]}))
                    if case == "cancelled":
                        raise Stop("cancelled")
                    return data

                def analyse(*_):
                    return {"metrics": {"metric": metric}}, calls.count("run") if case == "drift" else 1

                with patch.dict(kit["study"].__globals__, {
                    "digest": lambda _: HASH, "invoke": invoke, "analyse": analyse,
                    "verified": lambda _: None, "MIN_FREE": 0,
                    "monitors": lambda: ["other" if case == "replaced sensor" and waits else "sensor"],
                    "observe": lambda _: {"max_c": 46 if case == "not cooled" else 45,
                                          "min_critical_margin_c": 10 if case == "low margin" else 11},
                }), patch.object(kit["time"], "sleep", side_effect=waits.append):
                    if case in ("preview", "complete"):
                        kit["study"](args, report)
                        self.assertEqual(report["status"], case)
                    else:
                        self.assertRaises(Stop, kit["study"], args, report)
                        self.assertNotIn("summary", report)
                n = {"preview": 0, "complete": 5, "drift": 2, "refused": 0,
                     "different executable": 0, "unknown executable": 0, "debug": 0, "wrong target": 0,
                     "cancelled": 1, "missing domains": 0, "not cooled": 0, "low margin": 0,
                     "replaced sensor": 1}[case]
                self.assertEqual(waits, [1800] * (1 if case == "replaced sensor" else max(n - 1, 0)))
                self.assertEqual((calls.count("run"), calls.count("verify")), (n, n))

    def test_reject_unverified_evidence(self):
        evidence = dict(contract_checked_modules=2, sampled_metrics=23, summary_only_metrics=0,
                        unknown_contract_modules=0, incomplete_modules=0, unattempted_modules=0,
                        changed_comparability_modules=0, missing_comparability_records=0,
                        cpu_allocation_gaps=0, consistent=True)
        replay = dict(consistent=True, telemetry_recomputed=True)
        result = dict(signature_valid=True, scores_recomputed_match=True, score_card_matched=True,
                      evidence=evidence, event_log=replay)
        kit["verified"](result)
        for part in (result, evidence, replay):
            for key, value in part.items():
                if not isinstance(value, dict):
                    with self.subTest(key=key), patch.dict(part, {key: not value}):
                        self.assertRaises(Stop, kit["verified"], result)


class FieldReplay(unittest.TestCase):
    """Build a private five-attempt fixture. Stub only the Rust verifier."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.args = argparse.Namespace(directory=self.root, binary=self.root / "agent",
                                       commit="c" * 40, sha256=HASH, label="H01")
        self.attempt = self.root / "attempt-02"
        self.agent_output = {
            "signature_valid": True, "scores_recomputed_match": True, "score_card_matched": True,
            "agent_build_hash": "sha256:" + HASH, "path": "bundle.json",
            "event_log": dict(consistent=True, telemetry_recomputed=True, events=3, telemetry_ticks=2),
            "evidence": dict(contract_checked_modules=2, sampled_metrics=23, summary_only_metrics=0,
                             unknown_contract_modules=0, incomplete_modules=0, unattempted_modules=0,
                             changed_comparability_modules=0, missing_comparability_records=0,
                             cpu_allocation_gaps=0, consistent=True),
        }
        self.report = dict(schema=kit["SCHEMA"], version=kit["VERSION"], target=TARGET, label="H01",
                           module_versions=VERSIONS, agent_sha256=HASH, commit=self.args.commit,
                           mode="collect", status="complete", scope="bare_metal", workers=8, runs=[])
        inspect, doctor = readiness()
        self.bundles = []
        for number in range(1, 6):
            folder = self.root / f"attempt-{number:02d}"
            folder.mkdir()
            name = f"run_{number:032x}"
            dest = self.root / "state/runs" / name
            dest.mkdir(parents=True)
            bundle = analysis_input(doctor)
            bundle.update(environment=inspect["inventory"], signature={"public_key": "private-fixture"},
                          telemetry=dict(samples=2, cpu_temp_c_max=55, cpu_critical_margin_samples=2,
                                         cpu_critical_margin_c_min=40))
            bundle["run"].update(
                run_id=name, started_at=f"2026-04-21T0{number}:00:00Z",
                finished_at=f"2026-04-21T0{number}:00:42.125000001Z", duration_ms=42000 + number,
                environment_digest="same", events_digest=f"digest{number}", event_count=1)
            self.bundles.append(bundle)
            row, _ = kit["analyse"](bundle, doctor, HASH, TARGET)
            self.report["runs"].append(row)
            initial = dict(max_c=43, min_critical_margin_c=31, sensors=1, critical_limits=1)
            tick = dict(initial, seconds=1.0)
            signed = dict(doctor["preflight"], type="run.preflight.completed")
            kit["document"](folder / "inspect.json", inspect)
            kit["document"](folder / "doctor.json", doctor)
            kit["document"](folder / "analysis.json", row)
            kit["document"](folder / "starting-temperatures.json", initial)
            kit["document"](folder / "verify.json", dict(self.agent_output, path="/private/original"))
            (folder / "temperatures.ndjson").write_text(json.dumps(tick) + "\n")
            for action in ("inspect", "doctor", "run", "verify"):
                kit["document"](folder / f"{action}.status.json",
                                dict(exit=0, started_unix=99, seconds=45 if action == "run" else 0.25))
            records = [signed, {"type": "report.ready"}, {"type": "run.completed"}]
            (dest / "events.ndjson").write_text("".join(json.dumps(r) + "\n" for r in records))
            self.store(number)
        self.report["summary"] = kit["summarise"](self.report["runs"])
        kit["document"](self.root / "report.json", self.report)
        self.enterContext(patch.dict(replay["review"].__globals__, {
            "verify": lambda *args: copy.deepcopy(self.agent_output),
        }))
        self.enterContext(patch.object(replay["platform"], "machine", return_value="x86_64"))

    def store(self, number=2):
        folder = self.root / f"attempt-{number:02d}"
        bundle = self.bundles[number - 1]
        name = bundle["run"]["run_id"]
        dest = self.root / "state/runs" / name
        for path in (folder / "run.json", dest / "bundle.json"):
            path.write_text(json.dumps(bundle))
        meta = {"run": name, "files": {path.name: kit["digest"](path) for path in dest.iterdir()}}
        (folder / "evidence.json").write_text(json.dumps(meta))

    def rejected(self, reason):
        with self.assertRaisesRegex(replay["kit"]["Stop"], reason):
            replay["review"](self.args)

    def test_reconstruct_uses_signed_data_in_order_without_modifying_files(self):
        def tree():
            return {p: kit["digest"](p) for p in self.root.rglob("*") if p.is_file()}
        before = tree()
        report, counts = replay["review"](self.args)
        self.assertEqual(report, self.report)
        self.assertEqual(tree(), before)
        self.assertEqual((counts["runs"], counts["metric_series"], counts["measured"],
                          counts["warmups"], counts["shortest_recorded_rest_seconds"]),
                         (5, 115, 805, 230, 3557))
        self.assertFalse(counts["report_signed"])
        self.assertNotIn("private", json.dumps(counts))
        self.assertNotIn("run_", json.dumps(counts))
        self.assertNotIn(self.args.label, json.dumps(counts))
        self.assertNotIn(HASH, json.dumps(counts))
        self.assertEqual(len(timing["drift"](report).splitlines()), 31)

    def test_summary_cannot_authorise_a_changed_order_or_fabricated_measurements(self):
        report = self.root / "report.json"
        self.report["runs"].reverse()
        report.write_text(json.dumps(self.report))
        self.rejected("order")
        self.report["runs"].reverse()
        self.report["runs"][2]["metrics"]["cpu.mixed.metric0"]["median"] = 999
        self.report["summary"] = kit["summarise"](self.report["runs"])
        report.write_text(json.dumps(self.report))
        self.rejected("Report rows")

    def test_signer_inventory_fingerprints_reuse_and_recorded_rest(self):
        b = self.bundles[1]
        for part, key, value, reason in [
            ("signature", "public_key", "other", "Signer"),
            ("run", "environment_digest", "other", "inventory"),
            ("run", "events_digest", "digest1", "Repeated"),
            ("run", "started_at", "2026-04-21T01:30:42.125Z", "required rest"),
            ("run", "finished_at", "2026-04-21T02:00:00Z", "out of order"),
        ]:
            with self.subTest(key=key), patch.dict(b[part], {key: value}):
                self.store()
                self.rejected(reason)
        b["run"]["started_at"] = "2026-04-21T01:30:42.125000001Z"
        self.store()
        _, result = replay["review"](self.args)
        self.assertEqual(result["shortest_recorded_rest_seconds"], 1800)
        b["modules"][0]["context"]["darcbench.comparability"]["fingerprint"] = "other"
        self.store()
        self.rejected("comparison")

    def test_extra_missing_or_repeated_runs_and_links_are_rejected(self):
        extra = self.root / "state/runs/run_extra"
        extra.mkdir()
        self.rejected("Unaccounted")
        extra.rmdir()
        first = self.root / "attempt-01/evidence.json"
        second = self.attempt / "evidence.json"
        second.write_bytes(first.read_bytes())
        self.rejected("repeated")
        second.unlink()
        second.symlink_to(first)
        self.rejected("regular")
        self.attempt.rename(self.root / "missing")
        self.rejected("five attempts")


    def test_recheck_refuses_edited_documents_and_fresh_verification_failures(self):
        with patch.dict(self.agent_output, signature_valid=False):
            self.rejected("Signature")
        with patch.dict(self.agent_output, digest="different"):
            self.rejected("Saved verification")
        for name, text, reason in (
            ("run.json", "{}", "Run output"),
            ("analysis.json", "{}", "Analysis"),
            ("run.status.json", '{"exit":false,"seconds":45,"started_unix":99}', "unsuccessful"),
            ("temperatures.ndjson", '{"seconds":0,"sensors":true,"critical_limits":1}', "coverage"),
        ):
            path = self.attempt / name
            original = path.read_bytes()
            with self.subTest(file=name):
                path.write_text(text)
                self.rejected(reason)
                path.write_bytes(original)
        events = next((self.root / "state/runs").glob("*2/events.ndjson"))
        events.write_bytes(events.read_bytes() + b"\n")
        self.rejected("checksums")

    def test_read_boundaries_and_strict_json(self):
        self.assertFalse(replay["same"]([False, True], [0, 1]))
        self.assertFalse(replay["same"](0.0, -0.0))
        for bad in (b'{"a":1,"a":2}', b'NaN', b'1e999', b'\xff'):
            with self.subTest(bad=bad), self.assertRaises((ValueError, replay["kit"]["Stop"])):
                replay["decode"](bad)
        path = self.attempt / "doctor.json"
        with self.assertRaisesRegex(replay["kit"]["Stop"], "review limit"):
            replay["read"](path, path.stat().st_size - 1)
        link = self.root / "link"
        link.symlink_to(self.root)
        with self.assertRaisesRegex(replay["kit"]["Stop"], "links"):
            replay["study_root"](link / ".." / self.root.name)

    def test_verifier_is_pinned_and_receives_only_the_two_snapshots(self):
        binary = self.args.binary
        binary.write_text("placeholder")
        files = {"bundle.json": b"{}", "events.ndjson": b"{}\n"}

        def inspect(cmd, cwd, env, **options):
            self.assertEqual(cmd, [binary, "--home", cwd / "state", "--json", "verify",
                                   "bundle.json", "--events", "events.ndjson"])
            self.assertEqual(set(env), {"HOME", "PATH", "LC_ALL"})
            self.assertEqual({p.name: p.read_bytes() for p in cwd.iterdir()}, files)
            self.assertEqual(options["stderr"], subprocess.DEVNULL)
            self.assertTrue(options["check"])
            return subprocess.CompletedProcess(cmd, 0, stdout=b'{"replayed":true}')

        with patch.object(subprocess, "run", side_effect=inspect) as launch:
            with self.assertRaisesRegex(replay["kit"]["Stop"], "digest"):
                replay["verify"](binary, HASH, files)
            launch.assert_not_called()
            self.assertEqual(replay["verify"](binary, kit["digest"](binary), files), {"replayed": True})
            self.assertFalse(launch.call_args.kwargs["cwd"].exists())

    def test_cli_keeps_private_data_and_tracebacks_out_of_errors(self):
        (self.root / "report.json").write_bytes(b'{"SECRET":1,"SECRET":2}')
        result = subprocess.run(
            [sys.executable, "-I", replay["__file__"], "--binary", self.args.binary,
             "--sha256", HASH, "--commit", self.args.commit, "--json", self.root],
            capture_output=True, check=False)
        self.assertEqual(result.returncode, 2)
        self.assertFalse(result.stdout)
        self.assertNotIn(b"SECRET", result.stderr)
        self.assertNotIn(b"Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
