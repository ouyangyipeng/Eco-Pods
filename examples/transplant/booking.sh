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

with closing(sqlite3.connect("booking.db")) as booking:
    booking.execute("PRAGMA foreign_keys = ON")
    booking.executescript("""
        CREATE TABLE rooms (room_id TEXT PRIMARY KEY, available INTEGER NOT NULL CHECK (available >= 0));
        CREATE TABLE reservations (room_id TEXT NOT NULL REFERENCES rooms, seats INTEGER NOT NULL CHECK (seats > 0));
    """)
    with booking:
        booking.execute("INSERT INTO rooms VALUES (:room_id, :seat_limit)", settings)

    with booking:
        claimed = booking.execute(
            """
            UPDATE rooms SET available = available - :seats
            WHERE room_id = :room_id AND :seats > 0 AND available >= :seats
        """,
            request,
        )
        if claimed.rowcount:
            booking.execute("INSERT INTO reservations VALUES (:room_id, :seats)", request)

    booked_seats = booking.execute("SELECT COALESCE(SUM(seats), 0) FROM reservations WHERE room_id = :room_id", request).fetchone()[0]
    observation = {"status": 201 if claimed.rowcount else 409, "booked_seats": booked_seats}

Path(sys.argv[2]).write_text(json.dumps(observation), encoding="utf-8")
PY
