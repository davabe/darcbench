#!/usr/bin/env python3
"""Run the privacy guard on a disposable Git index and synthetic files."""

import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch


guard = runpy.run_path(str(Path(__file__).with_name("check-corpus.py")))
check = guard["check"]
SAMPLE = "run_" + "a" * 32 + ".json"


class Corpus(unittest.TestCase):
    def setUp(self):
        # Never let Git hook environment variables redirect the disposable index.
        clean_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env = patch.dict(os.environ, clean_env, clear=True)
        env.start()
        self.addCleanup(env.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.archive = self.root / guard["ARCHIVE"]
        self.archive.mkdir(parents=True)
        self.git("init", "--quiet")
        self.pins = {}
        for name, data in ((SAMPLE, b"{}"), ("README.md", b"# Synthetic\n")):
            (self.archive / name).write_bytes(data)
            self.pins[name] = hashlib.sha256(data).hexdigest()
        self.git("add", "corpus")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def test_unchanged_files_and_reviewed_retirement(self):
        check(self.root, self.pins)
        for name in [SAMPLE, "README.md"]:
            self.git("rm", "--quiet", "-f", f"{guard['ARCHIVE']}/{name}")
            with self.assertRaises(ValueError):
                check(self.root, self.pins)
            del self.pins[name]
            check(self.root, self.pins)

    def test_new_data_never_allowed_in_archive(self):
        for name in ("extra.json", "summary.md", ".hidden", "renamed.zip"):
            with self.subTest(name=name):
                path = self.archive / name
                path.write_bytes(b"{}")
                with self.assertRaises(ValueError):
                    check(self.root, self.pins)
                path.unlink()
        (self.root / "corpus" / "other").mkdir()
        with self.assertRaises(ValueError):
            check(self.root, self.pins)

    def test_edits_and_staged_edits_hidden_by_restoring_worktree(self):
        for name in self.pins:
            with self.subTest(name=name):
                path = self.archive / name
                old = path.read_bytes()
                path.write_bytes(old + b" ")
                with self.assertRaisesRegex(ValueError, "altered corpus"):
                    check(self.root, self.pins)
                self.git("add", "corpus")
                path.write_bytes(old)
                with self.assertRaisesRegex(ValueError, "altered staged"):
                    check(self.root, self.pins)
                self.git("add", "corpus")

    def test_links_are_rejected_even_with_the_right_contents(self):
        for path in [self.archive / SAMPLE, self.archive, self.root / "corpus"]:
            with self.subTest(path=path.name):
                moved = self.root / "moved"
                path.rename(moved)
                path.symlink_to(moved)
                with self.assertRaises(ValueError):
                    check(self.root, self.pins)
                path.unlink()
                moved.rename(path)

    def test_extra_staged_file_absent_in_worktree(self):
        path = self.archive / ".extra"
        path.write_bytes(b"{}")
        self.git("add", "-f", "corpus")
        path.unlink()
        with self.assertRaisesRegex(ValueError, "unexpected staged"):
            check(self.root, self.pins)

    def test_staged_copy_outside_archive(self):
        for name in ("bundle.json", "events.ndjson", "report.html", SAMPLE, "darcbench-run-1.json"):
            with self.subTest(name=name):
                (self.root / name).write_bytes(b"{}")
                self.git("add", "-f", name)
                with self.assertRaisesRegex(ValueError, "artifact outside"):
                    check(self.root, self.pins)
                self.git("rm", "--quiet", "-f", name)

    def test_renamed_exports_under_arbitrary_extensions(self):
        fields = "meta run environment modules scores verdict telemetry signature".split()
        for indent in (None, 2):
            with self.subTest(indent=indent):
                export = self.root / "data.txt"
                export.write_text(json.dumps(dict.fromkeys(fields), indent=indent))
                self.git("add", "data.txt")
                with self.assertRaisesRegex(ValueError, "bundle outside"):
                    check(self.root, self.pins)
                self.git("rm", "--quiet", "-f", "data.txt")

    def test_interrupted_json_timing_trace_is_private_even_when_renamed(self):
        trace = self.root / "renamed.log"
        for version in (1, 2):
            with self.subTest(version=version):
                row = dict(schema=f"darcbench.json-timing/{version}", index=0)
                trace.write_text(json.dumps(row) + "\n")
                self.git("add", trace.name)
                trace.unlink()
                with self.assertRaisesRegex(ValueError, "JSON timing trace"):
                    check(self.root, self.pins)


if __name__ == "__main__":
    unittest.main()
