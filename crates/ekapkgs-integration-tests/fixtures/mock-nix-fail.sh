#!/bin/sh
# Failing variant of mock-nix.sh: logs the invocation like the mock does,
# then fails every command with exit $MOCK_NIX_FAIL_EXIT (default 1).

log=${MOCK_NIX_LOG:?MOCK_NIX_LOG must be set}
{
    printf 'MOCK'
    for a in "$@"; do printf '\t%s' "$a"; done
    printf '\n'
} >>"$log"

printf 'error: mock nix failure\n' >&2
exit "${MOCK_NIX_FAIL_EXIT:-1}"
