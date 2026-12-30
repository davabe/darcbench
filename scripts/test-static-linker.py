"""Synthetic linker arguments and LLD map fragments. No compiler needed."""
from pathlib import Path
import runpy
import unittest

tool = runpy.run_path(str(Path(__file__).with_name("static-linker.py")))
prepare = tool["prepare"]
check_layout = tool["check_layout"]
UNITS = tool["UNITS"]
OUTPUT = "darcbench-dad1ba5edecafbad"
MARKER = "/target with spaces/boundary.o"


def unit_object(unit):
    return f"/target with spaces/{OUTPUT}.{unit}-feeb1ede.01234567-cgu.0.rcgu.o"


def command(units=UNITS):
    return ["-o", "/some directory/" + OUTPUT, "-Wl,-O1", "-O2",
            "--target=x86_64-unknown-linux-musl", unit_object("serde"),
            *map(unit_object, units), "-Wl,--gc-sections"]


def link_map():
    lines = ["   VMA LMA Size Align Out In Symbol", " 1234 1234 20 8 other.o:(.text.main)"]
    for i, unit in enumerate(UNITS, start=1):
        start = i * 0x1000
        address = f"{start:x}"
        path = unit_object(unit)
        lines.extend([
            f"  {address} {address} 0  4  {path}:(.text)",
            f"  {address} {address} 17 16  {path}:(.text.first)",
            f"  {start+32:x} {start+32:x} 3b 16  {path}:(.text.more)",
            f"  {start+4096:x} {start+4096:x} 0 4096  {MARKER}:(.text.darcbench_boundary)",
        ])
    return lines


class LinkerTests(unittest.TestCase):
    def test_exactly_one_marker_follows_each_project_unit(self):
        args, inputs = prepare(command(), MARKER)
        self.assertEqual(tuple(inputs.values()), UNITS)
        self.assertEqual(args.count(MARKER), len(UNITS))
        self.assertEqual(args[-1], "-Wl,--print-map")
        for unit in UNITS:
            self.assertEqual(args[args.index(unit_object(unit))+1], MARKER)
        self.assertNotEqual(args[args.index(unit_object("serde"))+1], MARKER)
        self.assertIn("-O2", args)
        self.assertIn("-Wl,--gc-sections", args)
        self.assertNotIn("-Wl,-O1", args)
        self.assertFalse(any(arg.startswith("--target=") for arg in args))

    def test_probes_examples_dependencies_and_compilation_are_unchanged(self):
        for output in ["obj.o", "probe", "json_timing-12345678deadbeef", "libdarcbench.a",
                       "darcbench-ce0", "darcbench_core-12345678deadbeef"]:
            args = ["-o", output, "-O1", "-Wl,-O2", "--sysroot=/opt/zig path"]
            self.assertEqual(prepare(args, MARKER), (args, {}))
        self.assertEqual(prepare(["-c", "check.c"], MARKER), (["-c", "check.c"], {}))
        self.assertEqual(prepare(["-o", OUTPUT], None), (["-o", OUTPUT], {}))

    def test_ambiguous_outputs_and_second_marker_are_refused(self):
        for args in [command() + ["-o", OUTPUT], ["-o"], command() + [MARKER]]:
            with self.assertRaises(ValueError):
                prepare(args, MARKER)

    def test_foreign_boundary_and_broken_link_map_are_refused(self):
        inputs = prepare(command(), MARKER)[1]
        with self.assertRaises(ValueError):
            check_layout(link_map(), inputs, "other.o")
        with self.assertRaises(ValueError):
            check_layout([*link_map(), "partial:(.text"], inputs, MARKER)

    def test_unit_set_and_order_are_required(self):
        for units in (UNITS[::-1], UNITS[1:], UNITS[:-1], UNITS + UNITS[:1],
                      UNITS + ("darcbench_new",), ()):
            with self.subTest(units=units), self.assertRaises(ValueError):
                prepare(command(units), MARKER)

    def test_text_addresses_zero_length_markers_and_build_paths(self):
        check_layout(link_map(), prepare(command(), MARKER)[1], MARKER)

    def test_core_digest_excludes_absolute_addresses_symbols_paths_and_other_crates(self):
        inputs = prepare(command(), MARKER)[1]
        original = check_layout(link_map(), inputs, MARKER)
        self.assertEqual(original, (2, "4319b2e4eb79324354741cc11c5d30971f7ff5d0f42793bcb0a16051f5ae5d65"))
        moved = []
        for line in link_map():
            if ":(.text" in line:
                start, load, rest = line.split(None, 2)
                line = f"{int(start, 16) + 8192:x} {int(load, 16) + 8192:x} {rest}"
            moved.append(line.replace("target with spaces", "other root").replace("first", "renamed"))
        moved[4] = moved[4].replace("3b", "1a")
        self.assertEqual(check_layout(moved, inputs, MARKER), original)

    def test_core_digest_tracks_internal_movement_size_and_alignment(self):
        inputs = prepare(command(), MARKER)[1]
        original = check_layout(link_map(), inputs, MARKER)
        for before, after in [("2020", "2030"), ("3b", "3a"), (" 16 ", " 8 ")]:
            lines = link_map()
            lines[8] = lines[8].replace(before, after)
            self.assertNotEqual(check_layout(lines, inputs, MARKER), original)

    def test_misaligned_overlapping_or_reversed_sections_fail(self):
        inputs = prepare(command(), MARKER)[1]
        for before, after in [("2020", "2021"), ("2020", "2010"), (" 16 ", " 0 "), (" 16 ", " 3 ")]:
            lines = link_map()
            lines[8] = lines[8].replace(before, after)
            with self.assertRaises(ValueError):
                check_layout(lines, inputs, MARKER)
        lines = link_map()
        lines[7], lines[8] = lines[8], lines[7]
        with self.assertRaises(ValueError):
            check_layout(lines, inputs, MARKER)

    def test_missing_and_extra_boundaries_or_units_fail(self):
        lines = link_map()
        for bad in ([], lines[:-1], lines + lines[-1:], lines[:3] + lines[5:]):
            with self.assertRaises(ValueError):
                check_layout(bad, prepare(command(), MARKER)[1], MARKER)

    def test_bad_size_alignment_and_text_on_the_wrong_side_fail(self):
        for row, before, after in [(5, "0 4096", "1 4096"), (5, "0 4096", "0 16"),
                                   (5, "2000", "2001"), (7, "2000", "2010"),
                                   (4, "3b", "1100"), (5, "2000", "3000")]:
            bad = link_map()
            bad[row] = bad[row].replace(before, after)
            self.assertNotEqual(bad[row], link_map()[row])
            with self.subTest(row=row, after=after), self.assertRaises(ValueError):
                check_layout(bad, prepare(command(), MARKER)[1], MARKER)


if __name__ == "__main__":
    unittest.main()
