#!/usr/bin/env python3
"""Audit score arithmetic against the frozen public model fixtures.

Run locally on the original JSON. This second implementation checks the
calculation independently of Rust and the CLI. Verify authenticity, evidence
and eligibility separately.
"""
import argparse
from collections import Counter, defaultdict
from functools import lru_cache
import json
import math
from pathlib import Path
import statistics
import sys


FIXTURES = Path(__file__).resolve().parents[1] / "crates/darcbench-scoring/tests/fixtures"
CURRENT = "dbs/0.3.0-dev"
PREVIOUS = "dbs/0.2.0-dev"
MODELS = ("dbs/0.1.0-dev", PREVIOUS, CURRENT)
STANDARD = {"cpu.mixed", "memory.bandwidth", "storage.mixed", "network.transfer", "web.static"}
DEEP = STANDARD | {"database.cache", "database.oltp", "deployment.container",
                   "wordpress.site", "node.runtime", "php.runtime"}
FLAGS = {"high_variance", "steal_time_observed", "thermal_throttle", "frequency_drop", "external_load"}
USABLE = {"completed", "degraded"}


class Mismatch(ValueError):
    """Only static field names or a fixed reason belong in diagnostics."""


def require(condition, reason):
    if not condition:
        raise Mismatch(reason)


def unique(pairs):
    result = dict(pairs)
    require(len(pairs) == len(result), "duplicate JSON field")
    return result


def number(value):
    require(type(value) in (float, int) and math.isfinite(value), "expected a finite number")
    return value


def read(path):
    require(path.is_file(), "expected a regular JSON file")
    with path.open("rb") as stream:
        return json.load(stream, object_pairs_hook=unique,
                         parse_constant=lambda s: number(float(s)),
                         parse_float=lambda s: number(float(s)))


@lru_cache(maxsize=3)
def contract(version):
    require(version in MODELS, "unsupported scoring model")
    spec = read(FIXTURES / (version.replace("/", "-") + ".json"))
    if version == CURRENT:
        require(spec["version"] == version and spec["parameters_from"] == PREVIOUS,
                "unexpected model inheritance")
        parameters = contract(PREVIOUS)[1]
    else:
        parameters = spec["model"]
        require(parameters["version"] == version, "model fixture mismatch")
    return spec, parameters


def close(expected, supplied):
    if type(expected) is float:
        return (type(supplied) in (float, int) and math.isfinite(supplied)
                and math.isclose(expected, supplied, rel_tol=1e-11, abs_tol=1e-13))
    if type(expected) is not type(supplied):
        return False
    if type(expected) is list:
        return len(expected) == len(supplied) and all(map(close, expected, supplied))
    if type(expected) is dict:
        return (expected.keys() == supplied.keys()
                and all(close(v, supplied[k]) for k, v in expected.items()))
    return expected == supplied


def gm(pairs):
    pairs = list(pairs)
    if not pairs:
        return None
    require(all(x > 0 and w > 0 for x, w in pairs), "geometric mean needs positive inputs")
    return math.exp(math.fsum(math.log(x) * w for x, w in pairs)
                    / math.fsum(w for _, w in pairs))


def normal(value, target, direction):
    require(direction in ("higher_is_better", "lower_is_better"), "unknown metric direction")
    if value <= 0 or target <= 0:
        return None
    ratio = value / target if direction == "higher_is_better" else target / value
    return ratio if math.isfinite(ratio) and ratio > 0 else None


def selected(modules):
    """The final complete cycle can precede the final attempted cycle."""
    present = defaultdict(set)
    for m in modules:
        i = m.get("cycle", 0)
        require(type(i) is int and 0 <= i < 2**32, "invalid cycle")
        require(m["status"] in USABLE | {"failed", "cancelled", "skipped"}, "unknown module status")
        if m["status"] in USABLE:
            present[i].add(m["module"]["id"])
    expected = set().union(*present.values())
    return sorted(i for i, names in present.items() if names == expected)


def retention(modules, complete, anchor):
    if len(complete) < 2:
        return None
    k = max(1, len(complete) // 3)
    first, last = set(complete[:k]), set(complete[-k:])
    endpoints = first | last
    series = defaultdict(lambda: ([], []))
    directions = {}
    for m in modules:
        i = m.get("cycle", 0)
        if m["status"] not in USABLE or i not in endpoints:
            continue
        for measurement in m["metrics"]:
            key = m["module"]["id"] + "/" + measurement["key"]
            value = number(measurement["value"])
            if value > 0:
                directions[key] = measurement["direction"]
                series[key][int(i in last)].append(value)
    ratios = {}
    for key, (early, late) in series.items():
        if early and late:
            ratio = normal(statistics.median(late), statistics.median(early), directions[key])
            if ratio is not None:
                ratios[key] = ratio
    if not ratios:
        return None
    overall = statistics.geometric_mean(ratios.values())
    return dict(by_metric=ratios, cycles=len(complete), scored_cycle=complete[-1],
                retention=overall, score=min(1.0, overall) * anchor)


def complete_modules(attempts, points):
    """Application composites need every anchor of each directly required module."""
    counts = Counter(m["module"]["id"] for m in attempts)
    results = {}
    for m in attempts:
        name = m["module"]["id"]
        if counts[name] != 1 or m["status"] != "completed" or m.get("error") is not None:
            continue
        prefix = name + "/"
        required = {k: p for k, p in points.items() if k.startswith(prefix)}
        seen = Counter(prefix + metric["key"] for metric in m["metrics"])
        if not required or any(seen[k] != 1 for k in required):
            continue
        values = []
        for metric in m["metrics"]:
            p = required.get(prefix + metric["key"])
            if not p:
                continue
            ratio = normal(number(metric["value"]), p["value"], p["direction"])
            if not metric["summary"]["n"] or not ratio:
                break
            values.append((ratio, p["weight"]))
        else:
            results[name] = gm(values)
    return results


def composites(spec, attempts, points, categories):
    local = "module_weights" in spec
    available = complete_modules(attempts, points) if local else categories
    formulas = spec["module_weights" if local else "composites"]
    scores = []
    for key, label, weights in formulas:
        pairs = [(available[k], w) for k, w in weights if k in available]
        if local:
            if len(pairs) != len(weights) or not pairs:
                continue
            covered = 1.0
        else:
            # Legacy profiles use ordered binary64 addition at exactly 60%.
            covered = 0.0
            for _, weight in pairs:
                covered += weight
            if covered < 0.6:
                continue
        scores.append(dict(key=key, label=label, score=gm(pairs) * spec["anchor"],
                           weight_coverage=covered))
    return scores, set(available)


def calculate(bundle):
    """Derive everything from measurements and the declared model identifier."""
    version = bundle["scores"]["scoring_model"]
    spec, parameters = contract(version)
    reference = parameters["reference"]
    points = reference["points"]
    anchor = spec["anchor"]
    local = version == CURRENT
    profile = bundle["run"]["profile"]
    require(profile in ("quick", "standard", "deep", "read_only", "web_only", "custom", "endurance"),
            "unknown profile")
    modules = bundle["modules"]
    require(type(modules) is list, "expected modules")
    complete = selected(modules)
    cycle = complete[-1] if complete else 0
    attempts = [m for m in modules if m.get("cycle", 0) == cycle]
    pairs, components = defaultdict(list), defaultdict(list)
    keys, members = defaultdict(set), defaultdict(set)
    counts, flags = Counter(), 0
    peaks, cvs = defaultdict(list), defaultdict(list)
    unused = []
    directions = {}
    for m in modules:
        if m["status"] not in USABLE:
            continue
        name, i = m["module"]["id"], m.get("cycle", 0)
        if i == cycle:
            flags += sum(w["code"] in FLAGS for w in m.get("warnings", []))
        for metric in m["metrics"]:
            key = name + "/" + metric["key"]
            value, direction = number(metric["value"]), metric["direction"]
            require(direction in ("higher_is_better", "lower_is_better"), "unknown metric direction")
            n = metric["summary"]["n"]
            require(type(n) is int and n >= 0, "invalid observation count")
            require(directions.setdefault(key, direction) == direction, "metric direction changed")
            point = points.get(key)
            if point is None:
                if i == cycle:
                    unused.append(key)
                continue
            require(direction == point["direction"], "metric and anchor directions disagree")
            category = point["category"]
            keys[category].add(key)
            cv = metric["summary"].get("cv")
            if cv is not None:
                require(number(cv) >= 0, "negative variation")
                peaks[category].append(dict(key=key, cycle=i, cv=float(cv),
                                            degraded=m["status"] == "degraded",
                                            summary_only=not metric.get("samples")))
            if i != cycle:
                continue
            counts[category] += 1
            if cv is not None:
                cvs[category].append(float(cv))
            ratio = normal(value, point["value"], point["direction"])
            if ratio is None:
                unused.append(key)
                continue
            pair = ratio, point["weight"]
            pairs[category].append(pair)
            members[category].add(name)
            if point.get("facet"):
                components[point["facet"]].append(pair)

    categories, groups, eligible, all_cvs = [], [], [], []
    scores = {}
    for category, label, nominal in spec["categories"]:
        if keys[category]:
            available = cvs[category]
            if nominal > 0:
                all_cvs.extend(available)
            peak = min(peaks[category], key=lambda p: (-p["cv"], p["cycle"], p["key"]), default=None)
            groups.append(dict(category=category, included_in_stability=nominal > 0,
                               keys=sorted(keys[category]), present=counts[category],
                               with_cv=len(available), peak=peak,
                               median_cv=statistics.median(available) if available else None))
        if pairs[category]:
            ratio = gm(pairs[category])
            scores[category] = ratio
            if nominal > 0:
                eligible.append((ratio, nominal))
            categories.append(dict(key=category, label=label, score=anchor * ratio, weight=nominal,
                                   metric_count=len(pairs[category]), modules=sorted(members[category])))

    facets = {k: anchor * gm(v) for k, v in components.items()}
    efficiency = None
    if not local and {"single_core", "multi_core"} <= facets.keys():
        efficiency = statistics.geometric_mean([facets["single_core"], facets["multi_core"]])
    cv = statistics.median(all_cvs) if all_cvs else None
    index = 0.5 if cv is None else max(0.0, 1 - cv / parameters["cv_ceiling"])
    multiplier = 1 - parameters["stability_penalty_span"] * (1 - index)
    uncapped, total, balance = None, None, None
    if eligible:
        ratios = [ratio for ratio, _ in eligible]
        uncapped = anchor * gm(eligible) * multiplier
        total = min(uncapped, min(ratios) * anchor * parameters["weak_link_cap_factor"])
        balance = min(ratios) / statistics.geometric_mean(ratios)
    missing = [key for key in spec["required"] if key not in scores]
    applications, direct = composites(spec, attempts, points, scores)
    standard = not missing and profile not in ("custom", "read_only")
    if local:
        plan = {"standard": STANDARD, "deep": DEEP}.get(profile)
        standard = bool(not missing and plan and len(modules) == len(plan) and plan <= direct)
    card = dict(
        scoring_model=version, reference_profile=reference["name"], uncalibrated=not reference["calibrated"],
        profile=profile, total=total, total_is_standard=standard, categories=categories, facets=facets,
        composites=applications, stability_score=index * anchor, stability_index=index,
        stability_multiplier=multiplier, uncapped_total=uncapped,
        weak_link_applied=total is not None and total < uncapped - 1e-9,
        balance_index=balance, efficiency_score=efficiency, median_cv=cv,
        instability_flags=flags, missing_required_categories=missing, unreferenced_metrics=unused,
    )
    sustained = retention(modules, complete, anchor)
    if sustained:
        card["sustained"] = sustained
    variation = dict(scored_cycle=cycle, median_cv=cv, categories=groups) if groups else None
    return card, variation


UNITS = {"IOPS", "MFLOP/s", "Mbit/s", "Melem/s", "MiB/s", "conn/s", "ms", "ns", "ops/s", "req/s", "s", "tx/s", "x"}


def application_inputs(spec, attempts, points, card):
    direct = "module_weights" in spec
    formulas = spec["module_weights" if direct else "composites"]
    scores = {item["key"]: item["score"] for item in card["composites"]}
    ratios = (complete_modules(attempts, points) if direct else
              {g["key"]: g["score"] / spec["anchor"] for g in card["categories"]})
    states = defaultdict(list)
    for m in attempts:
        states[m["module"]["id"]].append(m["status"])

    def availability(source):
        if source in ratios:
            return "ready"
        if not direct or not states[source]:
            return "missing"
        if len(states[source]) > 1 or states[source] == ["completed"]:
            return "incomplete"
        return states[source][0]

    result = []
    for key, _, weights in formulas:
        if weights:
            total = math.fsum(w for k, w in weights if k in ratios)
            inputs = [dict(source=k, weight=w, ratio=ratios.get(k), availability=availability(k),
                           mean_weight=w / total if key in scores and k in ratios else None)
                      for k, w in weights]
            result.append(dict(key=key, direct_modules=direct, score=scores.get(key), inputs=inputs))
    return result


def trace(bundle, card):
    """Reconstruct the entire read-only score projection, including omitted inputs."""
    spec, model = contract(card["scoring_model"])
    points = model["reference"]["points"]
    complete = selected(bundle["modules"])
    cycle = complete[-1] if complete else 0
    attempts = [m for m in bundle["modules"] if m.get("cycle", 0) == cycle]
    eligible = {key for key, _, w in spec["categories"] if w > 0}
    rows = defaultdict(list)
    cv_count = 0
    only_cv = []
    for m in attempts:
        if m["status"] not in USABLE:
            continue
        for x in m["metrics"]:
            key = m["module"]["id"] + "/" + x["key"]
            p = points.get(key)
            if not p:
                continue
            group = p["category"]
            ratio = normal(x["value"], p["value"], p["direction"])
            cv = x["summary"].get("cv")
            flags = dict(key=key, cv=float(cv) if cv is not None else None,
                         degraded=m["status"] == "degraded", summary_only=not x.get("samples"))
            if cv is not None and group in eligible:
                cv_count += 1
                if ratio is None:
                    only_cv.append(dict(category=group, **flags))
            if ratio is not None:
                unit = x.get("unit")
                rows[group].append(dict(value=float(x["value"]), reference=p["value"],
                                        unit=unit if unit in UNITS else None, direction=p["direction"],
                                        ratio=ratio, weight=p["weight"], **flags))

    groups = []
    total = math.fsum(g["weight"] for g in card["categories"])
    for group in card["categories"]:
        name, weight = group["key"], group["weight"]
        share = weight / total if weight else 0.0
        metrics = sorted(rows[name], key=lambda m: m["key"])
        group_weight = math.fsum(m["weight"] for m in metrics)
        for metric in metrics:
            metric["category_share"] = metric["weight"] / group_weight
            metric["mean_weight"] = metric["category_share"] * share
        groups.append(dict(category=name, score=group["score"], nominal_weight=weight,
                           mean_weight=share, metrics=metrics))
    initial, cap = None, None
    if total:
        included = [g for g in groups if g["mean_weight"]]
        initial = spec["anchor"] * gm((m["ratio"], m["mean_weight"])
                                      for g in included for m in g["metrics"])
        weakest = min(included, key=lambda g: g["score"])
        factor = model["weak_link_cap_factor"]
        cap = dict(category=weakest["category"], score=weakest["score"], factor=factor,
                   limit=factor * weakest["score"], applied=card["weak_link_applied"])
    stability = dict(cv_count=cv_count, stability_only=sorted(only_cv, key=lambda m: m["key"]),
                     median_cv=card["median_cv"], cv_ceiling=model["cv_ceiling"],
                     penalty_span=model["stability_penalty_span"], index=card["stability_index"],
                     multiplier=card["stability_multiplier"])
    shared = ("scoring_model", "reference_profile", "uncalibrated", "total_is_standard",
              "missing_required_categories", "uncapped_total", "total")
    return dict({key: card[key] for key in shared},
                reference_anchor=spec["anchor"], scored_cycle=cycle, before_stability=initial,
                unreferenced=len(card["unreferenced_metrics"]), categories=groups,
                cap=cap, stability=stability, applications=application_inputs(spec, attempts, points, card))


def trace_check(bundle, supplied, card=None):
    expected = trace(bundle, card if card is not None else calculate(bundle)[0])
    require(type(supplied) is dict and supplied.keys() == expected.keys(), "score breakdown fields")
    # Independent log sums can order nearly equal scores differently.
    # Verify every group first, including order and all exponents. The
    # reported cap must then name the first actual minimum in that view.
    groups = supplied["categories"]
    require(close(expected["categories"], groups), "score breakdown mismatch in categories")
    if expected["cap"] is not None:
        eligible = (g for g, e in zip(groups, expected["categories"]) if e["nominal_weight"] > 0)
        weakest = min(eligible, key=lambda g: g["score"])
        cap = supplied["cap"]
        require(type(cap) is dict and cap.get("score") == weakest["score"], "weakest score mismatch")
        expected["cap"]["category"] = weakest["category"]
    for key, value in expected.items():
        if key != "categories":
            require(close(value, supplied[key]), "score breakdown mismatch in " + key)


def check_cycle_dips(modules, view):
    """Recompute every supplied series. Workload eligibility is checked by the agent."""
    complete = selected(modules)
    require(len(complete) >= 9 and type(view) is dict, "unexpected cycle dips")
    k = len(complete) // 3
    rows = view.get("rows")
    require(type(rows) is list and 0 < len(rows) <= 128, "unexpected dip rows")
    series = {r["key"]: {} for r in rows}
    require(len(rows) == len(series), "duplicate dip row")
    units = {}
    for m in modules:
        if m["status"] not in USABLE:
            continue
        name = m["module"]["id"]
        for metric in m["metrics"]:
            key = name + "/" + metric["key"]
            if key not in series:
                continue
            require(name in {"cpu.mixed", "memory.bandwidth", "storage.mixed"}, "wrong dip module")
            i = m.get("cycle", 0)
            value = number(metric["value"])
            signature = metric["direction"], metric["unit"], m["module"]["version"]
            require(signature == units.setdefault(key, signature), "inconsistent dip metric")
            require(i not in series[key] and value > 0 and metric.get("samples"), "invalid dip observation")
            measured = [number(s["value"]) for s in metric["samples"] if not s["warmup"]]
            require(len(measured) == metric["summary"]["n"] and measured and min(measured) > 0
                    and close(float(statistics.median(measured)), value), "dip observation mismatch")
            series[key][i] = value, m["status"] == "degraded", min(measured), max(measured)

    expected = []
    for key, values in series.items():
        require(all(i in values for i in complete[:k]), "incomplete dip baseline")
        ordered = sorted(values[i][0] for i in complete[:k])
        lo, hi = ordered[(k - 1) // 2], ordered[k // 2]
        base = lo + (hi - lo) / 2
        ratios = {i: normal(values[i][0], base, units[key][0])
                  for i in complete[k:] if i in values}
        require(ratios and None not in ratios.values(), "unavailable dip ratio")
        worst = min(ratios, key=ratios.get)
        below = [i for i in ratios if ratios[i] < 0.95]
        # Only extrema are needed for the two cycle counts. Normalising
        # both bounds also covers inverse units such as access latency.
        any_low, all_low = 0, 0
        for i in ratios:
            bounds = [normal(x, base, units[key][0]) for x in values[i][2:]]
            require(None not in bounds, "unavailable repetition ratio")
            any_low += min(bounds) < 0.95
            all_low += max(bounds) < 0.95
        # Consecutive indices have the same difference from their ordinal.
        ranges = defaultdict(list)
        for position, i in enumerate(below):
            ranges[i - position].append(i)
        longest = max(ranges.values(), key=len, default=[])
        expected.append(dict(key=key, opening_median=base, checked=len(ratios), below=len(below),
                             longest=dict(first=longest[0], last=longest[-1]) if longest else None,
                             worst_cycle=worst, worst_ratio=ratios[worst],
                             any_rep_below=any_low, all_reps_below=all_low,
                             includes_degraded=any(values[i][1] for i in complete if i in values)))
    expected.sort(key=lambda r: (-r["below"], r["worst_ratio"], r["key"]))
    result = dict(opening_cycles=k, later_cycles=len(complete) - k, threshold=0.95, rows=expected)
    require(close(result, view) and view["threshold"] == 0.95, "cycle dip mismatch")


def check(bundle, diagnostics=None, breakdown=None):
    expected, variation = calculate(bundle)
    recorded = bundle["scores"]
    require(recorded.keys() == expected.keys(), "score card fields")
    for field, value in expected.items():
        require(close(value, recorded[field]), "score card mismatch in " + field)
    if diagnostics is not None:
        require(close(variation, diagnostics.get("variation")), "variation mismatch")
        if "cycle_dips" in diagnostics:
            check_cycle_dips(bundle["modules"], diagnostics["cycle_dips"])
    if breakdown is not None:
        trace_check(bundle, breakdown, expected)
    return len(expected["categories"]), sum(c["metric_count"] for c in expected["categories"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path, help="bundle.json or the run directory")
    parser.add_argument("--diagnostics", type=Path, help="also compare report --diagnostics")
    parser.add_argument("--breakdown", type=Path, help="also compare report --score --json")
    args = parser.parse_args()
    try:
        path = args.bundle / "bundle.json" if args.bundle.is_dir() else args.bundle
        bundle = read(path)
        diagnostics = None
        if args.diagnostics:
            result = read(args.diagnostics)
            require(result["run_id"] == bundle["run"]["run_id"], "wrong diagnostic run")
            diagnostics = result["diagnostics"]
            require(type(diagnostics) is dict, "invalid diagnostic document")
        breakdown = None
        if args.breakdown:
            result = read(args.breakdown)
            require(result["schema"] == "darcbench.score-breakdown/1"
                    and result["run_id"] == bundle["run"]["run_id"]
                    and result["profile"] == bundle["run"]["profile"]
                    and result["state"] == bundle["run"]["state"] == "completed",
                    "wrong score breakdown document")
            breakdown = result["breakdown"]
            require(type(breakdown) is dict, "invalid score breakdown")
        categories, metrics = check(bundle, diagnostics, breakdown)
        print(f"Score arithmetic matched. Categories checked {categories}. Metrics scored {metrics}.")
        print("This check does not authenticate the recording.")
        return 0
    except Mismatch as e:
        print(f"Score check failed. {e}", file=sys.stderr)
    except (AttributeError, ArithmeticError, KeyError, OSError, RecursionError, TypeError, ValueError):
        print("Score check failed. Unreadable or unsupported input.", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
