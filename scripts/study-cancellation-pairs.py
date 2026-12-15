#!/usr/bin/env python3
"""Paired cancellation experiment, Python 3.10+ stdlib.

Input is the private guest export with one folder per run. Verify original
bundles and event logs independently before using this descriptive analysis.
No records are removed and no files or services are modified.
"""

import argparse
from collections import Counter
import json
from pathlib import Path
from statistics import median

ORDER = "abbabaabbaababba"
TASKS = {
    "kernels": {"cpu.mixed": ("1.2.0", 10), "memory.bandwidth": ("3.1.1", 13)},
    "web": {"web.static": ("2.0.0", 7)},
}


def check(condition, message):
    if not condition:
        raise ValueError(message)


def collect(path, task, arm, builds, seen):
    b = json.loads((path / "bundle.json").read_bytes())
    usage = json.loads((path / "resources.json").read_bytes())
    run = b["run"]
    check(run["profile"] == "custom" and run["workload_profile"] == "quick", path)
    check(run["state"] == usage["status"] == "completed" and usage["code"] == 0, path)
    check(run["run_id"] not in seen, path)
    seen.add(run["run_id"])
    digest = b["meta"]["agent_build_hash"]
    check(b["meta"]["build_profile"] == "release" and builds.setdefault(arm, digest) == digest, path)
    check([m["module"]["id"] for m in b["modules"]] == list(TASKS[task]), path)
    values = {}
    mad = {}
    flags = Counter()
    result = dict(wall=usage["wall"], cpu=usage["user"] + usage["sys"],
                  rss=usage["maxrss_kib"], events=sum(1 for _ in (path / "events.ndjson").read_bytes().splitlines()),
                  values=values, mad=mad, flags=flags)
    for m in b["modules"]:
        name, context = m["module"]["id"], m["context"]
        check((m["module"]["version"], len(m["metrics"])) == TASKS[task][name], path)
        check(m["status"] in {"completed", "degraded"}, path)
        flags[(name, m["status"])] += 1
        flags.update((name, w["code"]) for w in m["warnings"])
        if task == "web":
            result.update(offered=context["latency_offered_rate_per_s"],
                          share=context["latency_load_share"],
                          windows=[w for w in context["latency_attempts"] if not w["warmup"]])
            check(len(result["windows"]) == 5, path)
        else:
            check(context["sampling"]["extended"] == {}, path)
        for metric in m["metrics"]:
            key = (name, metric["key"])
            check(key not in values and sum(not s["warmup"] for s in metric["samples"]) == 5, path)
            values[key] = metric["value"]
            mad[key] = 100 * metric["summary"]["mad"] / values[key]
    return result


def describe(task, runs):
    pairs = [dict(runs[i:i+2]) for i in range(0, len(runs), 2)]
    check(all(set(p) == set("ab") for p in pairs), "unpaired observations")
    for field in ("wall", "cpu", "rss", "events"):
        print(task, field, *(f"{arm}={median(p[arm][field] for p in pairs):.4f}" for arm in "ab"))
        if field == "wall":
            changes = [100 * (p["b"][field] / p["a"][field] - 1) for p in pairs]
            print("paired wall changes (%)", [round(x, 4) for x in changes],
                  "median", round(median(changes), 4))
    for arm in "ab":
        group = [p[arm] for p in pairs]
        print(task, arm, sum((r["flags"] for r in group), Counter()))
        print("absolute CPU seconds", [round(r["cpu"], 3) for r in group])
        if task == "web":
            rows = [w for r in group for w in r["windows"]]
            n = [w["completed"] for w in rows]
            print("shares", [r["share"] for r in group], "offers", [round(r["offered"], 2) for r in group])
            print("success range", min(n), max(n), "positions above", Counter(v//100 for v in n),
                  "saturated", sum(w["saturated"] for w in rows), "errors", sum(w["errors"] for w in rows))
        for kind in TASKS[task]:
            within = [v for r in group for (m, _), v in r["mad"].items() if m == kind]
            print(kind, "median within-run MAD (%)", round(median(within), 5))
    for key in sorted(pairs[0]["a"]["values"]):
        if key[1].startswith("latency."):
            # A capacity fraction does not fix the absolute offered load.
            print(key[1], "ms by pair (A,B), distinct loads, no ratio",
                  [tuple(round(p[arm]["values"][key], 4) for arm in "ab") for p in pairs])
            continue
        changes = [100 * (p["b"]["values"][key]/p["a"]["values"][key]-1) for p in pairs]
        print("/".join(key), "paired raw change (%) median min max",
              *(round(f(changes), 4) for f in (median, min, max)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    root = parser.parse_args().root
    seen, builds = set(), {}
    check(len(list(root.glob("*/bundle.json"))) == 32, "expected exactly 32 results")
    for t, task in enumerate(TASKS):
        runs = [(arm, collect(root / f"poll-{16*t+i:02}-{task}-{arm}", task, arm, builds, seen))
                for i, arm in enumerate(ORDER)]
        check(builds["a"] != builds["b"], "identical binaries")
        describe(task, runs)
    print("distinct runs", len(seen), "builds", builds)


if __name__ == "__main__":
    main()
