#!/bin/sh
set -eu

exec python3 -I -m json.tool --sort-keys "$ECOPODS_INPUT_DIR/settings.json" "$ECOPODS_OUTPUT_DIR/settings.json"
