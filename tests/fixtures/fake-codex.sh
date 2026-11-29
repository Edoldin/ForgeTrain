#!/bin/sh
# Fake `codex app-server`: JSON-RPC over stdio. account/rateLimits/read answers with the line in
# $CODEX_HOME/fake-limits.json (default ~/.codex); without that file it fails.
[ "$1" = app-server ] || exit 2
limits="${CODEX_HOME:-$HOME/.codex}/fake-limits.json"
while read -r line; do
    case "$line" in
    *'"initialize"'*)
        echo '{"method":"configWarning","params":{}}'
        echo '{"id":1,"result":{"userAgent":"fake"}}'
        ;;
    *'account/rateLimits/read'*)
        [ -f "$limits" ] || exit 1
        cat "$limits"
        ;;
    esac
done
