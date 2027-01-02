#!/usr/bin/env python3
"""Keep the positional variation check used by earlier test drivers."""
import json
from pathlib import Path
import runpy
import sys


def check(bundle, actual):
    # This check now covers all anchored metrics and source models, including
    # the network exception and multiple modules sharing a category.
    audit = runpy.run_path(str(Path(__file__).with_name("check-score.py")))
    audit["check"](bundle, {"variation": actual})


if __name__ == "__main__":
    bundle = json.loads((Path(sys.argv[1]) / "bundle.json").read_bytes())
    diagnostic = json.loads(Path(sys.argv[2]).read_bytes())["diagnostics"]
    check(bundle, diagnostic["variation"])
