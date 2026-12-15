"""Exercise release-note checks without changing the real checkout."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class ReleaseNotes(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.script = self.root / "scripts/release-notes.sh"
        self.script.parent.mkdir()
        shutil.copyfile(Path(__file__).with_name(self.script.name), self.script)
        self.write("Cargo.toml", '[workspace.package]\nversion="1.0.0-rc.1"\n[workspace.dependencies]\n')
        self.write("Cargo.lock", '[[package]]\nname="agent"\nversion="1.0.0-rc.1"\n')
        self.write("apps/web/package.json", '{"version":"1.0.0-rc.1"}')
        for module in ("cpu.mixed", "memory.bandwidth"):
            self.write(f"benchmarks/local/{module}.json", json.dumps(dict(id=module, version="1.2.3")))

    def write(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data, encoding="utf-8")

    def check_notes(self, body, *args):
        self.write("CHANGELOG.md", f"""## [Unreleased]
`cpu.mixed@9.0.0`
## [1.0.0-rc.1] — 2026-01-02
{body}
## [0.1.0] — 2026-01-01
Historical `memory.bandwidth@1.2.3`
""")
        return subprocess.run(["bash", self.script, *args], capture_output=True, text=True, check=False)

    def test_only_the_requested_section_is_bound_to_the_checkout(self):
        args = ("1.0.0-rc.1", "--check-workspace")
        both = "`cpu.mixed@1.2.3` and `memory.bandwidth@1.2.3`"
        current = self.check_notes(both, *args)
        self.assertEqual(current.returncode, 0, current.stderr)
        self.assertTrue(current.stdout.startswith(both))
        self.assertNotIn("Historical", current.stdout)
        historical = self.check_notes(both, "0.1.0")
        self.assertEqual(historical.returncode, 0, historical.stderr)
        self.assertTrue(historical.stdout.startswith("Historical"))
        for bad, reason in (
            ("`cpu.mixed@1.2.3`", "missing `memory.bandwidth"),
            (both.replace("1.2.3", "1.2.2"), "expected 1.2.3"),
            (both + " `cpu.mixed@1.2.3`", "repeats cpu.mixed"),
            (both + " `other.module@1.0.0`", "unknown workload other.module"),
        ):
            with self.subTest(reason=reason):
                failure = self.check_notes(bad, *args)
                self.assertEqual(failure.returncode, 2)
                self.assertIn(reason, failure.stderr)

    def test_tag_suffixes_are_positional_even_when_they_look_like_options(self):
        body = "`cpu.mixed@1.2.3` and `memory.bandwidth@1.2.3`"
        for version in ("--help", "-h", "--", "-", "", "1.0.0-rc.1+metadata", "1.0.0-01"):
            with self.subTest(version=version):
                failure = self.check_notes(body, "--check-workspace", "--", version)
                self.assertEqual(failure.returncode, 2)
        valid = self.check_notes(body, "--check-workspace", "--", "1.0.0-rc.1")
        self.assertEqual(valid.returncode, 0, valid.stderr)


if __name__ == "__main__":
    unittest.main()
