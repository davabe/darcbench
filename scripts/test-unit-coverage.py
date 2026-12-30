#!/usr/bin/env python3
"""Check workspace coverage accounting with small local fixtures."""
import json
from pathlib import Path
import runpy
import tempfile
import unittest

coverage = runpy.run_path(str(Path(__file__).with_name("unit-coverage.py")))


def row(name, hit, total):
    return {"filename": str(name), "summary": {"lines": {"count": total, "covered": hit}}}


def export(*rows):
    return {"type": "llvm.coverage.json.export", "data": [{"files": rows}]}


class CoverageTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory(prefix="unit coverage ")
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()

    def test_count_lines_once_and_keep_only_relative_workspace_paths(self):
        data = export(
            row(self.root / "crates/one/src/lib.rs", 1, 2),
            row("apps/control-plane/src/private.rs", 8, 8),
            row("crates/one/src/unit/tests.rs", 2, 3),
            row("apps/web/src/generated.rs", 99, 99),
            row("crates/one/build.rs", 99, 99),
            row("target/generated/src/lib.rs", 99, 99),
            row("../crates/other/src/main.rs", 99, 99),
        )
        report = coverage["summarize"](data, self.root)
        self.assertEqual(report["totals"]["workspace"], {"covered": 11, "lines": 13})
        self.assertEqual(report["totals"]["one"], {"covered": 3, "lines": 5})
        self.assertEqual(len(report["files"]), 3)
        self.assertNotIn(str(self.root), json.dumps(report))

    def test_missing_or_inconsistent_data_fails(self):
        path = "crates/example/src/lib.rs"
        ok = row(path, 2, 4)
        for data in [export(), export(row(path, 0, 0)), export(ok, ok),
                     export(row(path, -1, 4)), export(row(path, 5, 4)),
                     export(row(path, 2, 2.5)), export(row(path, True, 2))]:
            with self.subTest(data=data), self.assertRaises(ValueError):
                coverage["summarize"](data, self.root)

    def test_only_test_binaries_inside_the_fresh_build_count(self):
        target = self.root / "test target"
        target.mkdir()
        executable = target / "test binary"
        executable.touch()
        outside = self.root / "old binary"
        outside.touch()

        def message(test, path):
            return json.dumps({"reason": "compiler-artifact", "profile": {"test": test},
                               "executable": str(path) if path else None})

        lines = [message(False, outside), message(True, None), message(True, executable)]
        self.assertEqual(coverage["harnesses"](lines * 2, target), [executable])
        with self.assertRaises(ValueError):
            coverage["harnesses"](lines[:-1], target)
        with self.assertRaises(ValueError):
            coverage["harnesses"]([message(True, outside)], target)


if __name__ == "__main__":
    unittest.main()
