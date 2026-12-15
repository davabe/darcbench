#!/usr/bin/env bash
# Private-mode contract tests. PostgreSQL runs only inside a temporary
# directory. No TCP listener and no inherited database configuration.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077
for name in "${!PG@}"; do
    unset "$name"
done
pgbin="$(pg_config --bindir)"
export PATH="$pgbin:$PATH"
DARC_TEST_ROOT="$(mktemp -d /tmp/darc-private.XXXXXXXX)"
export DARC_TEST_ROOT
export DARC_PG_SOCKET="$DARC_TEST_ROOT" DARC_PG_DATABASE=darc DARC_PG_USER=darc
export DARC_AGENT="$PWD/target/release/darcbench"
mode=(--release)
if [[ "${1:-}" == --debug ]]; then
    mode=()
    export DARC_AGENT="$PWD/target/debug/darcbench"
fi
cleanup() {
    if [[ -f "$DARC_TEST_ROOT/pg/postmaster.pid" ]]; then
        if ! "$pgbin/pg_ctl" -D "$DARC_TEST_ROOT/pg" -m fast -w stop; then
            printf 'PostgreSQL shutdown failed. Preserving %s\n' "$DARC_TEST_ROOT" >&2
            exit 1
        fi
    fi
    rm -rf "$DARC_TEST_ROOT"
}
trap cleanup EXIT
cargo build --locked "${mode[@]}" -p darcbench-agent
"$pgbin/initdb" -U bootstrap -D "$DARC_TEST_ROOT/pg" --auth-local=trust --auth-host=reject --no-locale -E UTF8 >/dev/null
"$pgbin/pg_ctl" -D "$DARC_TEST_ROOT/pg" -l "$DARC_TEST_ROOT/server.log" \
    -o "-k $DARC_TEST_ROOT -c listen_addresses='' -p 5432" -w start
"$pgbin/createuser" -h "$DARC_TEST_ROOT" -p 5432 -U bootstrap darc
"$pgbin/createdb" -h "$DARC_TEST_ROOT" -p 5432 -U bootstrap -O darc darc
cargo test --locked "${mode[@]}" -p darcbench-rescore --test private -- --ignored --nocapture
