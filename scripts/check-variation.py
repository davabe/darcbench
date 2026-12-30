#!/usr/bin/env python3
"""Rebuild the variation view for the Quick and Endurance integration runs."""

from collections import defaultdict
import json
from pathlib import Path
import statistics
import sys


def check(bundle, actual):
    groups = {"cpu.mixed": "compute", "memory.bandwidth": "memory", "storage.mixed": "storage"}
    modules = [m for m in bundle["modules"] if m["status"] in ("completed", "degraded")]
    present = defaultdict(set)
    for module in modules:
        present[module.get("cycle", 0)].add(module["module"]["id"])
    expected = set.union(*present.values())
    assert expected <= groups.keys()
    cycle = max((i for i, names in present.items() if names == expected), default=0)
    assert actual["scored_cycle"] == cycle
    rows = []
    all_cvs = []
    for name, category in groups.items():
        series, cvs, peaks = set(), [], []
        count = 0
        for module in modules:
            if module["module"]["id"] != name:
                continue
            number = module.get("cycle", 0)
            for metric in module["metrics"]:
                key = name + "/" + metric["key"]
                series.add(key)
                count += number == cycle
                cv = metric["summary"].get("cv")
                if cv is not None:
                    if number == cycle:
                        cvs.append(cv)
                    peaks.append(dict(key=key, cycle=number, cv=cv,
                                      degraded=module["status"] == "degraded",
                                      summary_only=not metric.get("samples")))
        if series:
            all_cvs.extend(cvs)
            peak = min(peaks, key=lambda p: (-p["cv"], p["cycle"], p["key"]), default=None)
            rows.append(dict(category=category, included_in_stability=True, keys=sorted(series),
                             present=count, with_cv=len(cvs),
                             median_cv=statistics.median(cvs) if cvs else None, peak=peak))
    assert rows == actual["categories"]
    overall = statistics.median(all_cvs) if all_cvs else None
    assert overall == actual["median_cv"] == bundle["scores"].get("median_cv")


if __name__ == "__main__":
    bundle = json.loads((Path(sys.argv[1]) / "bundle.json").read_bytes())
    diagnostic = json.loads(Path(sys.argv[2]).read_bytes())["diagnostics"]
    check(bundle, diagnostic["variation"])
