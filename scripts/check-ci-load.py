#!/usr/bin/env python3
"""Allow a bounded quiet interval after compilation on Linux CI workers."""

import math
import os
import time


# Use the agent's system.load warning threshold as a starting condition.
# Affinity bounds the visible processors here. The agent still performs
# its own complete inventory, quota checks and live monitoring.
MAX_LOAD_PER_CPU = 0.70
TIMEOUT = 180
INTERVAL = 5


def read_load():
    return os.getloadavg()[0], len(os.sched_getaffinity(0))


def wait_for_idle(read=read_load, clock=time.monotonic, sleep=time.sleep):
    started = clock()
    deadline = started + TIMEOUT
    while True:
        load, cpus = read()
        if not math.isfinite(load) or load < 0 or cpus < 1:
            raise ValueError("Missing CPU capacity or invalid one-minute load")
        now = clock()
        per_cpu = load / cpus
        if per_cpu <= MAX_LOAD_PER_CPU and now <= deadline:
            return now - started, per_cpu
        if now >= deadline:
            raise TimeoutError(f"CI load stayed above the start limit or timed out "
                               f"after {TIMEOUT}s (last load per CPU {per_cpu:.3f})")
        sleep(min(INTERVAL, deadline - now))


if __name__ == "__main__":
    try:
        elapsed, ratio = wait_for_idle()
    except (OSError, ValueError) as error:
        raise SystemExit(f"CI readiness failed. {error}") from error
    print(f"CI load per CPU {ratio:.3f} after {elapsed:.1f}s")
