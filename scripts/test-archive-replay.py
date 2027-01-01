#!/usr/bin/env python3
"""Exercise both sides of the native archive comparison without field data."""

import contextlib
import io
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

tool = runpy.run_path(str(Path(__file__).with_name("check-archive-replay.py")))


class NativeReplay(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.paths = [
            self.root / f"tested-{arch}-unknown-linux-musl/archive-replay.sha256"
            for arch in ("aarch64", "x86_64")
        ]
        for path in self.paths:
            path.parent.mkdir()
        self.digest = b"1" * 64 + b"\n"

    def test_requires_two_equal_native_digests(self):
        first, second = self.paths
        first.write_bytes(self.digest)
        with self.assertRaises(ValueError):
            tool["compare"](self.root)
        second.symlink_to(first)
        with self.assertRaises(ValueError):
            tool["compare"](self.root)
        second.unlink()
        second.write_bytes(b"2" * 64 + b"\n")
        with self.assertRaises(ValueError):
            tool["compare"](self.root)
        second.write_bytes(self.digest)
        with contextlib.redirect_stdout(io.StringIO()):
            tool["compare"](self.root)

    def test_two_identical_broken_records_do_not_count(self):
        for data in (b"", self.digest[:-1], self.digest * 2, b"x" * 64 + b"\n"):
            for path in self.paths:
                path.write_bytes(data)
            with self.assertRaises(ValueError):
                tool["compare"](self.root)

    def test_requires_both_cryptographic_and_numeric_rejection(self):
        for changed in (False, True):
            code = 3 if changed else 0
            expected = dict(
                signature_valid=not changed, scores_recomputed_match=not changed,
                score_card_matched=not changed, evidence={"consistent": True},
                event_log=None, score_mismatch_field="total" if changed else None,
                score_card_mismatch_field="total" if changed else None,
                verdict={"state": "invalid" if changed else "partial"},
            )
            for key in [None, "exit", *expected]:
                with self.subTest(changed=changed, key=key):
                    report = dict(expected)
                    if key in expected:
                        report[key] = {"state": "valid", "consistent": False}
                    data = json.dumps(report).encode()
                    result = subprocess.CompletedProcess([], 1 if key == "exit" else code, data)
                    with patch("subprocess.run", return_value=result):
                        if key is None:
                            self.assertEqual(tool["verify"]("fake", self.root, b"{}", changed), data)
                        else:
                            with self.assertRaises(ValueError):
                                tool["verify"]("fake", self.root, b"{}", changed)


if __name__ == "__main__":
    unittest.main()
