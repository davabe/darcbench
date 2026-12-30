#!/bin/sh
# Test double. Run by container::tests with a per-session HOME.
set -eu
test "$HOME" = "$DOCKER_CONFIG"
test "$HOME" = "$XDG_CONFIG_HOME"
printf '%s\n' "$*" >> "$HOME/commands"
shift
if test -e "$HOME/echo-env"; then
    if test "$1" = run; then
        printf '%s/%s/%s/%s/%s\n' "${PGPASSWORD-}" "${POSTGRES_PASSWORD-}" "${MARIADB_PASSWORD-}" "${MARIADB_ROOT_PASSWORD-}" "${WORDPRESS_DB_PASSWORD-}"
        printf '%s%s%s\n' "${PGPASSWORD-}" "${MARIADB_ROOT_PASSWORD-}" "${WORDPRESS_DB_PASSWORD-}" >&2
        exit 0
    fi
    test -z "${PGPASSWORD-}${POSTGRES_PASSWORD-}${MARIADB_PASSWORD-}${MARIADB_ROOT_PASSWORD-}${WORDPRESS_DB_PASSWORD-}"
fi
id=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
owner=${HOME##*-}
if test -e "$HOME/foreign"; then owner=other; fi
if test "$2" = inspect; then
    if test -e "$HOME/malformed"; then echo "bad-id $owner"; exit 0; fi
    if test -e "$HOME/wrong-id"; then id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; fi
    if test -e "$HOME/inspect-error"; then
        if test "$1" = image; then echo "$owner"; else echo "$id $owner"; fi
        exit 1
    fi
fi
case "$1" in
    info)
        if test -e "$HOME/bad-info"; then echo "/home/private-marker"; exit 0; fi
        case "$*" in
            *Driver*) echo "overlay2" ;;
            *) echo "29.1.3" ;;
        esac ;;
    inspect)
        if test "${3:-}" = '{{.State.OOMKilled}}'; then
            if test -e "$HOME/oom-bad"; then
                printf 'true\nprivate-marker\n'
            elif test -e "$HOME/oom-failed"; then
                echo true
                exit 1
            elif test -e "$HOME/oom-stderr"; then
                echo private-marker >&2
                echo true
            elif test -e "$HOME/oom"; then
                echo true
            else
                echo false
            fi
            exit 0
        fi
        if test -e "$HOME/slow-inspect"; then exec /bin/sleep 10; fi
        if test -e "$HOME/exit-137"; then
            echo "exited 137"
        elif test -e "$HOME/early-exit"; then
            echo "exited 17"
        else
            echo "running 0"
        fi ;;
    logs) echo "/home/private-marker" ;;
    image)
        test "$2" = inspect
        case "$*" in
            *Labels*) echo "$owner" ;;
            *) test ! -e "$HOME/missing"; echo "sha256:$id" ;;
        esac ;;
    run)
        case "$*" in *--pull=never*) ;; *) exit 3 ;; esac
        if test -e "$HOME/failed"; then echo "simulated launch failure" >&2; exit 125; fi
        if test -e "$HOME/exit-one"; then echo "command failed" >&2; exit 1; fi
        echo "$id" ;;
    ps)
        test "$2" = --all && test "$3" = --quiet && test "$4" = --filter
        test "$5" = "name=darcbench-${HOME##*-}-testsvc"
        test ! -e "$HOME/list-error"
        if test -e "$HOME/list-warning"; then echo "incomplete" >&2; fi
        if test ! -e "$HOME/gone"; then echo "$id"; fi ;;
    container) test "$2" = inspect; test ! -e "$HOME/gone"; echo "$id $owner" ;;
    network)
        case "$2" in
            inspect) echo "$id $owner" ;;
            create)
                if test -e "$HOME/bad-network"; then echo "/home/private-marker" >&2; exit 23; fi
                echo "$id" ;;
            rm) echo "$id" ;;
            *) exit 3 ;;
        esac ;;
    port) echo "127.0.0.1:40123"; echo "0.0.0.0:40123" ;;
    rm|rmi) test ! -e "$HOME/remove-error" ;;
    build|exec)
        if test -e "$HOME/slow-probe"; then exec /bin/sleep 10; fi
        test ! -e "$HOME/failed" && test ! -e "$HOME/early-exit" ;;
    *) exit 3 ;;
esac
