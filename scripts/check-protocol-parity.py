#!/usr/bin/env python3
"""Compare the event discriminators maintained by hand under ADR-0004."""

from collections import Counter
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]


def rows(source, start, end, pattern):
    """Accept the explicit declarations in this repository. Fail on unparsed rows."""
    if source.count(start) != 1:
        raise ValueError(f"Expected one {start!r} declaration")
    body, found, _ = source.split(start, 1)[1].partition(end)
    body = re.sub(r"^\s*//[^\n]*", "", body, flags=re.MULTILINE)
    parsed = re.findall(pattern, body)
    if not found or not parsed or re.sub(pattern, "", body).strip():
        raise ValueError(f"Cannot account for every row of {start!r}")
    return parsed


def unique(values, label):
    counts = Counter(values)
    duplicates = sorted(k for k, n in counts.items() if n > 1)
    if duplicates:
        raise ValueError(f"Duplicate {label} entries {duplicates}")
    return set(counts)


def check(rust, typescript):
    variants = rows(rust, "pub enum Event {", "\n}",
                    r'#\[serde\(rename = "([\w.-]+)"\)\]\s+(\w+)\([^()\n]+\),')
    implementation = rust.partition("impl Event {")[2].partition("\n}")[0]
    method = implementation.partition("pub fn kind(&self)")[2].partition("\n    }")[0]
    kinds = rows(method, "match self {", "}", r'Self::(\w+)\(_\) => "([\w.-]+)",')
    client = rows(typescript, "export const EVENT_KINDS = [", "] as const", r"'([\w.-]+)',")

    unique((variant for _, variant in variants), "Event variant")
    names = unique((name for name, _ in variants), "wire name")
    unique((variant for variant, _ in kinds), "Event::kind variant")
    actual = dict(kinds)
    for name, variant in variants:
        if actual.get(variant) != name:
            raise ValueError(f"{variant} serializes as {name!r} but reports {actual.get(variant)!r}")
    if len(actual) != len(variants):
        raise ValueError("Event::kind contains an unexpected variant")
    ui = unique(client, "EVENT_KINDS")
    if names != ui:
        raise ValueError(f"Only in Rust {sorted(names - ui)}, only in TypeScript {sorted(ui - names)}")
    return len(names)


if __name__ == "__main__":
    try:
        count = check((ROOT / "crates/darcbench-protocol/src/events.rs").read_text(),
                      (ROOT / "apps/web/src/types.ts").read_text())
    except ValueError as error:
        raise SystemExit(str(error)) from error
    print(f"protocol parity ok ({count} event kinds)")
