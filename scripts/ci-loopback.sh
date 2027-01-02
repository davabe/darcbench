#!/usr/bin/env bash
# Offline integration harness for fresh GitHub-hosted Linux VMs only.
# No shared host service is stopped and no agent check is disabled.
set -euo pipefail

uid="$(id -u)"
gid="$(id -g)"
if [[ ${1:-} != --isolated ]]; then
  if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_ENVIRONMENT:-} != github-hosted ||
        ${RUNNER_OS:-} != Linux || $uid == 0 || $gid == 0 ]]; then
    echo "This harness requires a non-root GitHub-hosted Linux runner" >&2
    exit 2
  fi
  [[ $# -ge 3 && ( $1 == rust || $1 == preview || $1 == e2e ) ]] || exit 2
  # Only systemd configures the namespace. Run all project code as the
  # original user with no capabilities and without passing credentials.
  exec /usr/bin/sudo -n -- /usr/bin/systemd-run \
    --quiet --pipe --wait --collect --service-type=exec --expand-environment=no \
    --uid="$uid" --gid="$gid" --working-directory="$PWD" \
    --property=PrivateNetwork=yes --property=NoNewPrivileges=yes \
    --property=CapabilityBoundingSet= --property=RuntimeMaxSec=1800 \
    --setenv="HOME=$HOME" --setenv="PATH=$PATH" --setenv=LC_ALL=C.UTF-8 \
    -- /usr/bin/bash "$(realpath -- "$0")" --isolated "$uid" "$gid" \
    "$(readlink /proc/self/ns/net)" "$@"
fi

# Fail closed if a runner image stops supporting the isolation contract.
[[ $uid != 0 && $gid != 0 && $uid == "$2" && $gid == "$3" ]]
[[ $(readlink /proc/self/ns/net) != "$4" ]]
grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
grep -Eq '^CapBnd:[[:space:]]+0+$' /proc/self/status
shift 4
kind="$1"
agent="$2"
shift 2
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
python3 -I "$scripts/check-ci-load.py" --agent "$agent" --test-loopback
case "$kind" in
  rust)
    # Cargo runs the linked test binary from the crate directory.
    exec "$@"
    ;;
  preview)
    exec python3 -I "$scripts/check-field-preview.py" "$agent" "$1"
    ;;
  e2e)
    export DARCBENCH_BIN="$agent" DARCBENCH_EXPECTED_TARGET="$1"
    shift
    exec "$scripts/e2e.sh" --require-dashboard "$@"
    ;;
  *) exit 2 ;;
esac
