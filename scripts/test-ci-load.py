#!/usr/bin/env python3
"""Exercise the Linux CI admission check without launching a workload."""

from pathlib import Path
import runpy
import unittest


check = runpy.run_path(str(Path(__file__).with_name("check-ci-load.py")))
wait = check["wait_for_idle"]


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


if __name__ == "__main__":
    unittest.main()
