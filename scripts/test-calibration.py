#!/usr/bin/env python3
"""Synthetic campaign checks. No physical measurements or network activity."""

from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import json
from pathlib import Path
from statistics import mean, median, stdev
import subprocess
import sys
import tempfile
import unittest
from itertools import product
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import calibration as tool

SHA = hashlib.sha256(b"test agent").hexdigest()
VERSIONS, CATALOG, POINTS = tool.contracts()
KEY = "cpu.mixed/crypto_sha256.single"


def inspection():
    return {
        "redacted": True,
        "inventory": {
            "platform": dict(scope="bare_metal", running_as_root=False, os="linux",
                             architecture="x86_64", distribution="debian", distribution_version="12",
                             kernel_release="6.1.0-25-amd64", cgroup_cpu_budgets=[], cgroup_cpu_limit=None),
            "cpu": dict(physical_cores=8, logical_cpus=16, affinity_cpu_count=16,
                        proc_stat_cpu_count=16, smt_enabled=True, governor="performance"),
            "storage": {
                "md_raid": dict(arrays=1, checking=0, degraded=0, rebuilding=0, unknown=0),
                "devices": [dict(name=name, transport="nvme", rotational=False)
                            for name in ("nvme0n1", "nvme1n1")],
            },
            "software": {"production_likelihood": "unlikely"},
        },
    }


def context(bundle, name):
    return next(m["context"] for m in bundle["modules"] if m["module"]["id"] == name)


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
        "environment": inspection()["inventory"],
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
    for module in ("cpu.mixed", "memory.bandwidth"):
        context(bundle, module)["threads"] = 16
    context(bundle, "storage.mixed")["scratch_mount"] = {
        "filesystem": "ext4", "mount_options": ["relatime", "rw"],
        "device": {"name": "md0", "metadata_version": "1.2",
                   "raid1": [{"extent": {"name": d["name"]}} for d in bundle["environment"]["storage"]["devices"]]},
    }
    verified = {
        "agent_build_hash": "sha256:" + SHA,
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


class ReferenceScreen(unittest.TestCase):
    def test_preview_never_qualifies_or_requires_workload_evidence(self):
        item = inspection()
        item["inventory"]["platform"]["hostname"] = "private-name"
        result = tool.reference["check"](json.dumps(item).encode())
        self.assertNotIn("private-name", json.dumps(result))
        self.assertFalse(result["conflicts"] or result["unconfirmed"])
        self.assertFalse(result["scratch_binding_checked"] or result["inspection_signed"])
        self.assertTrue(result["manual_review_required"])
        self.assertNotIn("mirror", result["matches"])
        self.assertEqual(len(result["matches"]), len(set(result["matches"])))

    def test_unknowns_are_not_mismatches_or_successes(self):
        item = inspection()["inventory"]
        item["platform"].pop("cgroup_cpu_budgets")
        item["platform"].update(scope="unknown", kernel_release=None)
        item["cpu"].update(smt_enabled=None, physical_cores=None, governor="unknown")
        item["storage"]["md_raid"].update(unknown=1, mismatch_reports=1)
        result = tool.reference["screen"](item)
        self.assertEqual(result["conflicts"], [])
        self.assertTrue(result["md_mismatch_reported"])
        self.assertEqual(set(result["unconfirmed"]), {
            "bare_metal", "kernel", "smt", "physical_cores", "governor", "cpu_quota", "md_status",
        })
        self.assertTrue(set(result["matches"]).isdisjoint(result["unconfirmed"]))

    def test_malformed_or_sensitive_json_never_gets_a_result(self):
        item = inspection()
        marker = b"private-name"
        valid = json.dumps(item).encode()
        command = [sys.executable, "-IB", tool.reference["__file__"], "--json"]
        for raw in (b"", b"[]", b'{"redacted":false}', b"\xff", b" " * (4 << 20) + valid,
                    b'{"private-name":1,"private-name":2,' + valid[1:],
                    b'{"private-name":NaN,' + valid[1:], b'{"private-name":1e400,' + valid[1:],
                    valid.replace(b'"redacted": true', b'"redacted": 1'),
                    valid.replace(b'"running_as_root": false', b'"running_as_root": 0'),
                    valid.replace(b'"smt_enabled": true', b'"smt_enabled": "private-name"'),
                    valid.replace(b'"arrays": 1', b'"arrays": 1, "mismatch_reports": 2'),
                    valid.replace(b'"cgroup_cpu_limit": null', b'"cgroup_cpu_limit": false'),
                    valid.replace(b'"cgroup_cpu_limit": null', b'"cgroup_cpu_limit": 0')):
            with self.subTest(length=len(raw)):
                response = subprocess.run(command, input=raw, capture_output=True, timeout=10)
                self.assertEqual((response.returncode, response.stdout), (2, b""))
                self.assertNotIn(marker, response.stderr)
                self.assertNotIn(b"Traceback", response.stderr)

    def test_inventory_cli_uses_fixed_labels_and_no_machine_values(self):
        command = [sys.executable, "-IB", tool.reference["__file__"]]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "private-name"
            item = inspection()
            path.write_text(json.dumps(item))
            success = subprocess.run([*command, path], capture_output=True, check=True, timeout=10)
            self.assertIn(b"Independent review required", success.stdout)
            self.assertNotIn(b"private-name", success.stdout)
            item["inventory"]["platform"].update(scope="virtual_machine", kernel_release="6.10-private-name")
            item["inventory"]["storage"]["md_raid"].update(mismatch_reports=1)
            item["inventory"]["cpu"]["physical_cores"] = None
            response = subprocess.run(command, input=json.dumps(item).encode(), capture_output=True, timeout=10)
            self.assertEqual(response.returncode, 1)
            self.assertIn(b"Linux 6.1", response.stdout)
            self.assertIn(b"8 physical cores", response.stdout)
            self.assertIn(b"Bare-metal", response.stdout)
            self.assertIn(b"mismatch counters", response.stdout)
            self.assertNotIn(b"private-name", response.stdout + response.stderr)


class Calibration(unittest.TestCase):
    def test_reference_criteria_are_checked_again_on_each_verified_run(self):
        for section, changes in (
            ("platform", dict(scope="unknown", os="x", architecture="aarch64",
                              distribution="ubuntu", distribution_version="13", kernel_release="6.10",
                              running_as_root=True, cgroup_cpu_limit=15.999)),
            ("software", dict(production_likelihood="possible")),
            ("cpu", dict(governor="powersave", smt_enabled=False, physical_cores=16, logical_cpus=15,
                         affinity_cpu_count=17, proc_stat_cpu_count=64)),
        ):
            for key, value in changes.items():
                with self.subTest(key=key), self.assertRaisesRegex(ValueError, "h0, run 2"):
                    campaign([100] * 3, lambda b, r: b["environment"][section].update({key: value}))
        for key in ("checking", "rebuilding", "degraded"):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "md_status"):
                campaign([100] * 3, lambda b, r: b["environment"]["storage"]["md_raid"].update({key: 1}))
        for name in ("cpu.mixed", "memory.bandwidth"):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "workers"):
                campaign([100] * 3, lambda b, r: context(b, name).update(threads=15))

    def test_reference_requires_observed_scratch_and_matching_members(self):
        for change in (
            lambda mount, slots: mount.update(filesystem="xfs"),
            lambda mount, slots: mount.update(mount_options=["noatime", "rw"]),
            lambda mount, slots: mount.update(device={"name": "nvme0n1"}),
            lambda mount, slots: mount["device"].update(metadata_version="1.1"),
            lambda mount, slots: mount["device"]["raid1"].pop(),
            lambda mount, slots: mount["device"]["raid1"][1]["extent"].update(name="nvme0n1"),
            lambda mount, slots: slots[0].update(name="unrelated"),
            lambda mount, slots: slots[0].update(name="nvme1n1"),
            lambda mount, slots: slots[1].update(transport="sata"),
            lambda mount, slots: slots[1].update(rotational=True),
        ):
            def alter(bundle, result):
                change(context(bundle, "storage.mixed")["scratch_mount"], bundle["environment"]["storage"]["devices"])

            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "h0, run 2: reference mismatch"):
                campaign([100] * 3, alter)

    def test_signals_are_counted_without_echoing_guard_messages(self):
        def alter(bundle, result):
            bundle["run"]["guards_not_enforced"] = ["private-signal", "private-guard"]
            bundle["environment"]["storage"]["md_raid"]["mismatch_reports"] = 1
            bundle["environment"]["cpu"]["governor"] = None
        report = campaign([100] * 3, alter)
        self.assertNotIn("private-", json.dumps(report))
        review = report["reference_review_by_host"]
        self.assertEqual(review["h0"], dict(runs_with_guard_gaps=1, runs_reporting_md_mismatches=1,
                                             unconfirmed={"governor": 1}, shortest_recorded_rest_seconds=1800))
        self.assertEqual(review["h1"]["runs_with_guard_gaps"], 0)

    def test_signed_gap_keeps_nanoseconds(self):
        # Microsecond truncation of both signed timestamps would accept this gap.
        def change(bundle, result):
            bundle["run"]["finished_at"] = "2026-01-01T01:30:00.000000001Z"
        with self.assertRaisesRegex(ValueError, "h0, run 3: invalid timestamps"):
            campaign([100] * 3, change)
        for stamp in ("2026-01-01T01:00:00.000000000Z", "2026-01-01T01:00:00.000000001Z"):
            report = campaign([100] * 3, lambda b, r: b["run"].update(started_at=stamp))
            self.assertEqual(report["runs"], 30)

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

    def test_sensitivity_bounds_match_exhaustive_deletions_and_preserve_order(self):
        for count in (3, 4):
            series = {i: [(13 * n + 9 * i) % 17 + 1 for n in range(10)] for i in range(count)}
            result = tool.sensitivity(series)
            medians = [median(row) for row in series.values()]
            removed = [median(medians[:i] + medians[i + 1:]) for i in range(count)]
            self.assertEqual(result["omit_one_host"], [min(removed), max(removed)])
            candidates = [[median(row[:i] + row[i + 1:]) for i in range(10)] for row in series.values()]
            all_results = list(map(median, product(*candidates)))
            self.assertEqual(result["omit_one_run_per_host"], [min(all_results), max(all_results)])
            for host, row in series.items():
                self.assertEqual(result["late_over_early"][host], median(row[5:]) / median(row[:5]))
        self.assertEqual(campaign([95, 100, 105])["anchors"][KEY]["sensitivity"]["omit_one_host"],
                         [97.5, 102.5])

    def test_single_run_cv_uses_original_positions_and_preserves_full_screen(self):
        for edge, passes, changes in (([94, 96], True, [2, 4, 6, 8, 10]),
                                      ([93, 95], False, [1, 3, 5, 7, 9])):
            hosts = {"a": edge * 5, "b": [100] * 10, "c": [105] * 10}
            data = {h: [(h, i, v) for i, v in enumerate(row)] for h, row in hosts.items()}
            report = tool.analyse(data, {"a": "v1", "b": "v1", "c": "v2"}, SHA,
                                  lambda row: observation(*row))
            anchor = report["anchors"][KEY]
            self.assertEqual(anchor["passes_cv"], passes)
            self.assertEqual(anchor["host_medians"]["a"], median(edge))
            self.assertEqual(KEY in report["rejected_by_cv"], not passes)
            self.assertEqual(report["sensitive_to_one_run"], sorted(POINTS))
            diagnostic = anchor["sensitivity"]["omit_one_run_cv"]
            self.assertEqual((diagnostic["checks"], diagnostic["changed"]), (30, 5))
            self.assertEqual(diagnostic["changed_runs"], {"a": changes})
            self.assertLessEqual(diagnostic["range"][0], .05)
            self.assertGreater(diagnostic["range"][1], .05)
        self.assertEqual(campaign([95, 100, 105])["sensitive_to_one_run"], [])

    def test_vendor_mix_does_not_change_the_primary_decision(self):
        for minority, expected in ((115, True), (120, False)):
            report = campaign([minority] + [100] * 9)
            self.assertEqual(report["hosts_per_vendor"], {"v1": 1, "v2": 9})
            self.assertEqual(report["sensitive_to_one_run"], [])
            self.assertEqual(report["rejected_by_cv"], [] if expected else sorted(POINTS))
            for row in report["anchors"].values():
                self.assertEqual(row["passes_cv"], expected)
                self.assertEqual(row["median_of_medians"], 100)
                self.assertEqual(row["sensitivity"]["vendor"], {
                    "median_by_vendor": {"v1": minority, "v2": 100},
                    "median_of_vendor_medians": (minority + 100) / 2,
                    "median_without_vendor": {"v1": 100, "v2": minority},
                })

    def test_vendor_omission_retains_equal_host_weights_and_ties(self):
        # Remaining hosts after dropping a are 2, 3, 3, 7. The median of
        # those four is 3. Equal weight for b and c would instead give 5.
        centers = dict(enumerate([12, 18, 2, 3, 3, 7]))
        vendors = dict(enumerate("aabbbc"))
        expected = {
            "median_by_vendor": {"a": 15, "b": 3, "c": 7},
            "median_of_vendor_medians": 7,
            "median_without_vendor": {"a": 3, "b": 12, "c": 3},
        }
        self.assertEqual(tool.vendor_sensitivity(centers, vendors), expected)
        self.assertEqual(tool.vendor_sensitivity(dict(reversed(centers.items())), vendors), expected)
        one_each = tool.vendor_sensitivity(centers, {i: str(i) for i in centers})
        self.assertEqual(one_each["median_of_vendor_medians"], median(centers.values()))

    def test_single_run_cv_matches_direct_deletion_with_ties_and_more_hosts(self):
        for n in (3, 4, 7):
            rows = {h: [90 + ((11 * k + h * 37) % 19) for k in range(10)] for h in range(n)}
            rows[0] = [95, 95, 95, 103, 95, 103, 95, 95, 103, 103]
            primary = [median(v) for v in rows.values()]
            passed = stdev(primary) / mean(primary) <= .05
            values, changed = [], {}
            for host, row in rows.items():
                for i in range(10):
                    left = {**rows, host: row[:i] + row[i + 1:]}
                    centers = [median(v) for v in left.values()]
                    values.append(stdev(centers) / mean(centers))
                    if (values[-1] <= .05) != passed:
                        changed.setdefault(host, []).append(i + 1)
            self.assertEqual(tool.omit_one_run_cv(rows), {
                "checks": 10 * n, "range": [min(values), max(values)],
                "changed": sum(len(v) for v in changed.values()), "changed_runs": changed,
            })

    def test_too_few_hosts_rejected_even_without_manifest(self):
        with self.assertRaisesRegex(ValueError, "3\\+ hosts"):
            campaign([99, 101])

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
            lambda b, r: r.update(agent_build_hash="other"),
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
                    (directory / "events.ndjson").write_text(f"h{h}-{i}\n")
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
                work = options["cwd"]
                self.assertEqual(command, [agent, "--home", work / "state", "--json", "verify",
                                           "bundle.json", "--events", "events.ndjson"])
                self.assertTrue(options["check"])
                self.assertEqual(options["stdin"], subprocess.DEVNULL)
                self.assertEqual(options["stderr"], subprocess.DEVNULL)
                self.assertEqual(options["env"]["HOME"], str(work))
                self.assertFalse((work / "events.ndjson").is_symlink())
                host, index = (work / "events.ndjson").read_text().strip().split("-")
                self.assertNotEqual(work, root / f"{host}-{index}")
                bundle, result = observation(host, int(index), 100)
                self.assertEqual(json.loads((work / "bundle.json").read_bytes()), bundle)
                return subprocess.CompletedProcess(command, 0, stdout=json.dumps(result).encode())

            argv = ["calibration.py", str(path), "--agent", str(agent), "--sha256", SHA]
            with patch.object(sys, "argv", argv), patch.object(subprocess, "run", side_effect=replay) as run:
                output = io.StringIO()
                with redirect_stdout(output):
                    self.assertEqual(tool.main(), 0)
                self.assertEqual(json.loads(output.getvalue())["runs"], 30)
                self.assertNotIn("input_receipts", json.loads(output.getvalue()))
                self.assertEqual(run.call_count, 30)
                argv[-1] = "0" * 64
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as failure:
                    tool.main()
                self.assertEqual(failure.exception.code, 2)
                self.assertEqual(run.call_count, 30)
                # Recheck the pinned verifier after every pair of files
                # has been copied. A changed executable cannot run twice.
                argv[-1] = SHA
                def swap_binary(*args, **kwargs):
                    result = replay(*args, **kwargs)
                    agent.write_bytes(b"changed")
                    return result
                run.side_effect = swap_binary
                with redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
                    tool.main()
                self.assertEqual(run.call_count, 31)
                self.assertIn("h0, run 2", err.getvalue())
                self.assertNotIn(str(root), err.getvalue())

    def test_optional_receipts_use_the_verified_bytes_and_keep_manifest_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            agent = root / "agent"
            agent.write_bytes(b"test agent")
            manifest = root / "manifest.csv"
            expected, lines = {}, ["host,vendor,directory"]
            for i in range(10):
                for h in ("h2", "h0", "h1"):
                    vendor = "v1" if h == "h0" else "v2"
                    folder = root / f"private-path-{h}-{i}"
                    folder.mkdir()
                    lines.append(f"{h},{vendor},{folder.name}")
                    bundle, _ = observation(h, i, 100)
                    inputs = {"bundle.json": json.dumps(bundle).encode(), "events.ndjson": f"{h} {i}".encode()}
                    expected.setdefault(h, []).append({
                        name: {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
                        for name, raw in inputs.items()
                    })
                    for name, raw in inputs.items():
                        (folder / name).write_bytes(raw)
            manifest.write_text("\n".join(lines) + "\n")

            def check(exe, digest, files):
                self.assertEqual((exe, digest), (agent.resolve(), SHA))
                h, step = files["events.ndjson"].decode().split()
                bundle, result = observation(h, int(step), 100)
                self.assertEqual(json.loads(files["bundle.json"]), bundle)
                for name in files:
                    (root / f"private-path-{h}-{step}" / name).write_bytes(b"replaced")
                return result

            argv = ["calibration.py", str(manifest), "--agent", str(agent), "--sha256", SHA, "--input-receipts"]
            output = io.StringIO()
            with patch.object(sys, "argv", argv), patch.dict(tool.replay, verify=check), redirect_stdout(output):
                self.assertEqual(tool.main(), 0)
            self.assertEqual(json.loads(output.getvalue())["input_receipts"], expected)
            self.assertNotIn("private-path-", output.getvalue())
            self.assertNotIn(str(root), output.getvalue())

    def test_rejected_inputs_do_not_echo_path_or_private_contents(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "private-name"
            agent = Path(tmp) / "agent"
            agent.write_bytes(b"test agent")
            cmd = [sys.executable, "-IB", tool.__file__, path, "--agent", agent, "--sha256", SHA]
            for text in (None, "host,vendor,directory\nh1,v1,private-dir\n", "private-name"):
                if text:
                    path.write_text(text)
                result = subprocess.run(cmd, timeout=10, capture_output=True)
                self.assertEqual((result.returncode, result.stdout), (2, b""))
                self.assertNotIn(b"private-", result.stderr)
                self.assertNotIn(b"Traceback", result.stderr)

    def test_evidence_limits_apply_before_invoking_the_agent(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "run") as run:
            root = Path(tmp)
            agent = root / "agent"
            agent.write_bytes(b"test agent")
            (root / "bundle.json").write_bytes(b"{}")
            events = root / "events.ndjson"
            for blob in (b"", b"x" * ((1 << 20) + 1), None):
                if blob is None:
                    events.unlink()
                    events.symlink_to(root / "bundle.json")
                else:
                    events.write_bytes(blob)
                with self.assertRaises(tool.replay["kit"]["Stop"]):
                    tool.verify(agent, root, SHA, events_mib=1)
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
