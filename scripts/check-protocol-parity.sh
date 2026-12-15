#!/usr/bin/env bash
# Fails if the Rust event enum and the TypeScript EVENT_KINDS list disagree.
#
# The TypeScript protocol types are hand-maintained (see ADR-0004). This is what
# stops that from silently rotting: an event kind added in Rust and forgotten in
# the UI would otherwise just never render.
set -euo pipefail

exec python3 -I "$(dirname "${BASH_SOURCE[0]}")/check-protocol-parity.py"
