#!/usr/bin/env python3
"""Exercise the Linux CI admission check without launching a workload."""

from pathlib import Path
import json
import runpy
import subprocess
import unittest
from unittest.mock import patch


check = runpy.run_path(str(Path(__file__).with_name("check-ci-load.py")))
wait = check["wait_for_idle"]
service_present = check["service_present"]


def preview(listening=False):
    finding = {"check": "system.production", "blocking": False, "severity": "warning"}
    return {
        "modules": ["cpu.mixed"],
        "production_indicators": {"hosting_panel": False, "service_listener": listening},
        "preflight": {
            "passed": not listening,
            "risk": "production_risk" if listening else "heavy_load",
            "findings": [finding] if listening else [],
        },
    }


class Readiness(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.delays = []

    def sleep(self, seconds):
        self.delays.append(seconds)
        self.now += seconds

    def run_check(self, read):
        return wait(read, lambda: self.now, self.sleep)

    def test_boundary_starts_immediately(self):
        self.assertEqual(self.run_check(lambda: (1.4, 2)), (0, 0.7))
        self.assertFalse(self.delays)

    def test_recheck_capacity_before_the_first_workload(self):
        values = iter([(2, 1), (2, 2), (2, 4)])
        self.assertEqual(self.run_check(lambda: next(values)), (10, 0.5))
        self.assertEqual(self.delays, [5, 5])

    def test_sustained_load_stops_at_the_deadline(self):
        with self.assertRaises(TimeoutError):
            self.run_check(lambda: (1.401, 2))
        self.assertEqual(self.now, 180)

    def test_a_late_read_cannot_start_the_workload(self):
        def slow_read():
            self.now += 181
            return 0, 1

        with self.assertRaises(TimeoutError):
            self.run_check(slow_read)

    def test_invalid_observations_never_start(self):
        for reading in [(float("nan"), 2), (float("inf"), 1), (-1, 1), (0, 0)]:
            with self.subTest(reading=reading), self.assertRaises(ValueError):
                self.run_check(lambda: reading)
        self.assertFalse(self.delays)

    def test_recheck_load_and_listeners_together(self):
        loads = iter([1.0, 0.4, 1.1, 0.4])
        services = iter([True, False])
        self.assertEqual(wait(lambda: (next(loads), 1), lambda: self.now, self.sleep,
                              lambda: next(services)), (15, 0.4))
        self.assertEqual(self.delays, [5, 5, 5])

    def test_persistent_listener_or_slow_preview_cannot_start(self):
        with self.assertRaisesRegex(TimeoutError, "service listener"):
            wait(lambda: (0, 1), lambda: self.now, self.sleep, lambda: True)
        self.assertEqual(self.now, 180)

        def late():
            self.now += 181
            return False

        with self.assertRaises(TimeoutError):
            wait(lambda: (0, 1), lambda: self.now, self.sleep, late)

    def test_a_late_final_poll_preserves_the_last_observed_reason(self):
        def sleep(seconds):
            self.now += seconds + 0.01

        with self.assertRaisesRegex(TimeoutError, "service listener on last preview"):
            wait(lambda: (0, 1), lambda: self.now, sleep, lambda: True)

    @patch("socket.socket")
    @patch("socket.if_nameindex")
    def test_listener_probe_requires_loopback_alone(self, interfaces, create):
        interfaces.return_value = [(1, "lo"), (2, "extra")]
        with self.assertRaisesRegex(ValueError, "loopback-only"):
            check["test_loopback"](Path("/agent"))
        create.assert_not_called()

    @patch("subprocess.run")
    @patch("socket.socket")
    @patch("socket.if_nameindex", return_value=[(1, "lo")])
    def test_listener_probe_rejects_a_false_negative_and_closes_the_socket(self, _, create, run):
        run.return_value = subprocess.CompletedProcess([], 0, json.dumps(preview()), "")
        with self.assertRaisesRegex(ValueError, "accepted a service listener"):
            check["test_loopback"](Path("/agent"))
        listener = create.return_value.__enter__.return_value
        listener.bind.assert_called_once_with(("127.0.0.1", 11211))
        listener.listen.assert_called_once()
        create.return_value.__exit__.assert_called_once()

    def test_listener_alone_can_clear_before_a_run(self):
        self.assertTrue(service_present(2, preview(True)))
        self.assertFalse(service_present(0, preview()))
        for code, value in [(2, preview()), (0, preview(True)), (1, preview()), (0, None), (0, {})]:
            with self.assertRaises(ValueError):
                service_present(code, value)

    def test_other_refusals_and_gaps_fail_immediately(self):
        for listening in (False, True):
            for reason in ["storage.md_raid", "system.listener_coverage", "system.load",
                           "cpu.thermal", "memory.swap", "blocked"]:
                data = preview(listening)
                data["preflight"]["findings"].append(
                    {"check": reason, "severity": "warning", "blocking": reason == "blocked"})
                with self.subTest(reason=reason), self.assertRaises(ValueError):
                    service_present(2 if listening else 0, data)
            for field, val in [("hosting_panel", True), ("service_listener", not listening),
                               ("hosting_panel", None), ("service_listener", 0)]:
                data = preview(listening)
                data["production_indicators"][field] = val
                with self.assertRaises(ValueError):
                    service_present(2 if listening else 0, data)

    @patch("subprocess.run")
    def test_readiness_only_previews_and_keeps_output_private(self, run):
        run.return_value = subprocess.CompletedProcess([], 0, json.dumps(preview()), "PRIVATE")
        self.assertFalse(check["check_agent"](Path("/some path/agent")))
        argv, = run.call_args.args
        self.assertEqual(argv[3:], ["--json", "doctor", "--modules", "cpu.mixed"])
        self.assertTrue(run.call_args.kwargs["capture_output"])
        self.assertEqual(run.call_args.kwargs["stdin"], subprocess.DEVNULL)
        self.assertFalse(Path(run.call_args.kwargs["cwd"]).exists())
        run.return_value = subprocess.CompletedProcess([], 0, b"PRIVATE", b"PRIVATE")
        with self.assertRaisesRegex(ValueError, "^Invalid readiness preview$"):
            check["check_agent"](Path("/some path/agent"))


if __name__ == "__main__":
    unittest.main()
