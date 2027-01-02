"""Independent reconstruction of one checked repetition view in end-to-end tests."""
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import sys


def check_samples(bundle, data):
    assert __debug__
    assert data["schema"] == "darcbench.samples/1"
    assert data["run_id"] == bundle["run"]["run_id"]
    assert data["state"] == bundle["run"]["state"]
    assert data["events"] == bundle["run"]["event_count"] + 2
    assert set(data) == {
        "schema", "run_id", "state", "bundle_digest", "events", "module",
        "module_status", "cycle", "metric", "unit", "direction", "local_verdict",
        "median", "n", "summary_only", "samples",
    }
    module, = (m for m in bundle["modules"] if m["module"]["id"] == data["module"]
               and m.get("cycle", 0) == data["cycle"])
    assert module["status"] == data["module_status"] in ("completed", "degraded")
    metric, = (m for m in module["metrics"] if m["key"] == data["metric"])
    assert metric["value"] == data["median"]
    assert metric["summary"]["n"] == data["n"]
    assert all(metric[k] == data[k] for k in ("unit", "direction"))
    assert data["summary_only"] is (not metric["samples"])
    positive = data["module"] in ("network.transfer", "web.static", "php.runtime", "node.runtime")
    rows = data["samples"]
    for sample, row in zip(metric["samples"], rows, strict=True):
        assert set(row) == {"rep", "value", "duration_ms", "role", "mad_flag", "median_without"}
        assert all(sample[k] == row[k] for k in ("rep", "value", "duration_ms"))
        expected = "measured"
        if sample.get("warmup"):
            expected = "warmup"
        elif positive and sample["value"] == 0:
            expected = "unsuccessful"
        assert row["role"] == expected
    if not rows:
        return
    included = [r for r in rows if r["role"] == "measured"]
    assert len(included) == data["n"]
    center = median(r["value"] for r in included)
    assert center == data["median"]
    spread = median(abs(r["value"] - center) for r in included)
    for row in rows:
        qualified = row["role"] == "measured"
        flag = (qualified and len(included) >= 4 and spread > sys.float_info.epsilon
                and abs(0.6745 * (row["value"] - center) / spread) > 3.5)
        assert row["mad_flag"] is flag
        if qualified and len(included) > 1:
            without = median(r["value"] for r in included if r is not row)
            assert math.isclose(row["median_without"], without, rel_tol=1e-15)
        else:
            assert row["median_without"] is None


def test(directory, output, last):
    if not __debug__:
        raise RuntimeError("assertions required")
    bundle = json.loads((directory / "bundle.json").read_bytes())
    modules = [m for m in bundle["modules"] if m["status"] in ("completed", "degraded")
               and any(metric["samples"] for metric in m["metrics"])]
    result = modules[-1 if last else 0]
    key = next(m["key"] for m in result["metrics"] if m["samples"])
    cycle = result.get("cycle", 0)
    assert (cycle > 0) == last
    selector = result["module"]["id"] + "/" + key
    command = [os.environ["DARCBENCH_BIN"], "report", directory.name, "--samples", selector]
    if last:
        command.extend(["--cycle", str(cycle)])
    raw = subprocess.run(command + ["--json"], capture_output=True, timeout=60, check=True).stdout
    data = json.loads(raw)
    assert data["cycle"] == cycle and data["module"] + "/" + data["metric"] == selector
    check_samples(bundle, data)
    text = subprocess.run(command, capture_output=True, timeout=60, check=True).stdout.decode()
    assert selector in text and "Cycle " + str(cycle) in text
    assert "Median if omitted" in text and chr(27) not in text
    output.write_bytes(raw)


if __name__ == "__main__":
    test(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3:] == ["last"])
