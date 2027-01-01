#!/bin/sh
# Mock `nix` for ekapkgs CLI tests (see src/mock_nix.rs).
#
# Every invocation appends one line to $MOCK_NIX_LOG: the word MOCK, then
# each argument, all separated by tabs. Arguments must not contain tabs or
# newlines. The few queries ekapkgs makes before handing off to nix get
# deterministic answers built from:
#
#   MOCK_NIX_OUT_PATH  output path of the one derivation the mock knows
#   MOCK_NIX_DRV_PATH  its .drv path
#   MOCK_NIX_HAVE      space-separated store paths `path-info` reports valid
#                      (plain, or as `--json` map entries; others map to null)
#   MOCK_NIX_EXIT      exit code for every other command (default 0)
#
# Only shell builtins are used, so the mock works under an empty PATH.

log=${MOCK_NIX_LOG:?MOCK_NIX_LOG must be set}
{
    printf 'MOCK'
    for a in "$@"; do printf '\t%s' "$a"; done
    printf '\n'
} >>"$log"

out=${MOCK_NIX_OUT_PATH:-/nix/store/00000000000000000000000000000000-mock}
drv=${MOCK_NIX_DRV_PATH:-/nix/store/11111111111111111111111111111111-mock.drv}
have=" ${MOCK_NIX_HAVE:-} "

case "$1" in
--version)
    printf 'nix (Nix) 2.99.0-mock\n'
    exit 0
    ;;
build)
    dry= json= print=
    for a in "$@"; do
        case $a in
        --dry-run) dry=1 ;;
        --json) json=1 ;;
        --print-out-paths) print=1 ;;
        esac
    done
    if [ -n "$dry" ] && [ -n "$json" ]; then
        printf '[{"drvPath":"%s","outputs":{"out":"%s"}}]\n' "$drv" "$out"
    elif [ -n "$print" ]; then
        printf '%s\n' "$out"
    fi
    exit 0
    ;;
derivation)
    if [ "$2" = show ]; then
        printf '{"version":4,"derivations":{"%s":{"name":"mock","system":"x86_64-linux","builder":"/bin/sh","args":[],"env":{},"inputs":{"drvs":{},"srcs":[]},"outputs":{"out":{"path":"%s"}}}}}\n' \
            "${drv#/nix/store/}" "${out#/nix/store/}"
        exit 0
    fi
    ;;
path-info)
    shift
    json=
    for a in "$@"; do
        [ "$a" = --json ] && json=1
    done
    if [ -n "$json" ]; then
        # Map form (Nix >= 2.19): invalid paths map to null, exit 0.
        sep='{'
        for a in "$@"; do
            case $a in -*) continue ;; esac
            case $have in
            *" $a "*) printf '%s"%s":{"narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","narSize":0,"references":[]}' "$sep" "$a" ;;
            *) printf '%s"%s":null' "$sep" "$a" ;;
            esac
            sep=','
        done
        [ "$sep" = '{' ] && printf '{'
        printf '}\n'
        exit 0
    fi
    rc=0
    for a in "$@"; do
        case $a in -*) continue ;; esac
        case $have in
        *" $a "*) printf '%s\n' "$a" ;;
        *)
            printf "error: path '%s' is not valid\n" "$a" >&2
            rc=1
            ;;
        esac
    done
    exit $rc
    ;;
esac

exit "${MOCK_NIX_EXIT:-0}"
