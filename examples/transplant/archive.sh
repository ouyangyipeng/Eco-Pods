#!/bin/sh
set -eu

exec python3 -I - "$ECOPODS_INPUT_DIR" "$ECOPODS_OUTPUT_DIR/observation.json" <<'PY'
from __future__ import annotations

import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

inputs = Path(sys.argv[1])
settings: dict[str, str | int] = json.loads((inputs / "artifact.json").read_bytes())
request: dict[str, str | int] = json.loads((inputs / "case.json").read_bytes())

with closing(sqlite3.connect("archive.db")) as archive:
    archive.execute("PRAGMA foreign_keys = ON")
    archive.executescript("""
        CREATE TABLE rooms (room_id TEXT PRIMARY KEY, seat_limit INTEGER NOT NULL CHECK (seat_limit > 0));
        CREATE TABLE requests (room_id TEXT NOT NULL REFERENCES rooms, seats INTEGER NOT NULL CHECK (seats > 0));
    """)
    with archive:
        archive.execute("INSERT INTO rooms VALUES (:room_id, :seat_limit)", settings)
        archive.execute("INSERT INTO requests VALUES (:room_id, :seats)", request)

with closing(sqlite3.connect("archive.db")) as reader:
    reader.row_factory = sqlite3.Row
    recorded = reader.execute("SELECT room_id, seats FROM requests ORDER BY rowid")
    observation = {"requests": [dict(row) for row in recorded]}

Path(sys.argv[2]).write_text(json.dumps(observation), encoding="utf-8")
PY
