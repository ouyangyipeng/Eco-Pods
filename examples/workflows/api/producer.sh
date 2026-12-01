#!/bin/sh
set -eu

awk '
  /^[[:space:]]*(#|$)/ { next }
  {
    if (NF != 3 || $1 !~ /^[a-z][a-z0-9_]*$/ || seen[$1]++ ||
        $2 !~ /^(string|integer|number|boolean)$/ || $3 !~ /^(required|optional)$/) {
      bad = 1
      exit 65
    }
    fields = fields (count++ ? "," : "") "\"" $1 "\":{\"type\":\"" $2 "\"}"
    if ($3 == "required") {
      required = required (nrequired++ ? "," : "") "\"" $1 "\""
    }
  }
  END {
    if (bad || !count) exit 65
    print "{\"openapi\":\"3.1.0\",\"info\":{\"title\":\"Room reservations\",\"version\":\"1.0.0\"},"
    print "\"paths\":{\"/reservations\":{\"post\":{\"operationId\":\"createReservation\","
    print "\"requestBody\":{\"required\":true,\"content\":{\"application/json\":{\"schema\":{"
    print "\"type\":\"object\",\"properties\":{" fields "},\"required\":[" required "],\"additionalProperties\":false}}}},"
    print "\"responses\":{\"201\":{\"description\":\"Reservation created\"}}}}}}"
  }
' "$ECOPODS_INPUT_DIR/reservation.fields" > "$ECOPODS_OUTPUT_DIR/api.json"
