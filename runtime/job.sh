#!/bin/sh
set -eu

case "$1" in
    review) printf 'archive %s\n' "$2" ;;
    preview)
        if [ "$2" -gt "$3" ]; then
            printf 'point %s\n' "$2"
        else
            printf 'hold\n'
        fi
        ;;
    *) exit 64 ;;
esac
