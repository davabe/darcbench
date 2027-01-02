"""Read a private snapshot and verify exactly the bytes supplied for analysis."""

import hashlib
from pathlib import Path
import runpy

replay = runpy.run_path(str(Path(__file__).with_name("verify-field-study.py")))
VERSION = replay["kit"]["VERSION"]
MODEL = replay["kit"]["MODEL"]
VALIDATOR = "dbv/0.5.0"
GAPS = """
unknown_contract_modules missing_comparability_records changed_comparability_modules
cpu_allocation_gaps system_inventory_gaps unresolved_storage_targets
undersampled_storage_tails unresolved_storage_tails unresolved_cache_latencies
unresolved_network_paths empty_web_capacity_windows unresolved_web_latencies
incomplete_modules unattempted_modules
""".split()


class Refusal(ValueError):
    """Fixed diagnostics that can be shown without exposing private paths or data."""


def require(condition, reason):
    if not condition:
        raise Refusal(reason)


def snapshot(agent, folder, sha256, bundle_mib, events_mib):
    files = {
        "bundle.json": replay["read"](folder / "bundle.json", bundle_mib * replay["MIB"]),
        "events.ndjson": replay["read"](folder / "events.ndjson", events_mib * replay["MIB"]),
    }
    result = replay["verify"](agent, sha256, files)
    return files, result


def verify(agent, folder, sha256, bundle_mib=64, events_mib=64):
    files, result = snapshot(agent, folder, sha256, bundle_mib, events_mib)
    return replay["decode"](files["bundle.json"]), result


def identify(agent, folder, sha256, bundle_mib, events_mib):
    """Include the identities of the two inputs without reopening either file."""
    files, result = snapshot(agent, folder, sha256, bundle_mib, events_mib)
    inputs = {name: {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
              for name, raw in files.items()}
    return replay["decode"](files["bundle.json"]), result, inputs
