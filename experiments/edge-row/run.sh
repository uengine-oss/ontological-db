#!/usr/bin/env bash
# D14 Part A: build both datasets (if missing) and run the edge-row bench.
#
#   run_edge_row.sh [setup] [reads] [writes]     (default: reads writes)
#
# Workspace g1 (port from ../port). The planner can point it at another
# workspace by setting W=/path/to/.cache/d-work/<name>.
set -euo pipefail
W="${W:?set W to the og-dev workspace, e.g. W=.cache/d-work/g1}"
X="$W/src/experiments/edge-row"
PSQL="$W/pg/bin/psql"
PORT="$(cat "$W/port")"
q() { "$PSQL" -X -q -h 127.0.0.1 -p "$PORT" "$@"; }
steps="${*:-reads writes}"

if [[ " $steps " == *" setup "* ]]; then
  for db in dense std wr; do q -d postgres -c "DROP DATABASE IF EXISTS $db"; done
  # dense: the review's shape (50,000 nodes, degree 20 ≈ 1,000,000 edges), bulk SQL into v1 tables
  q -d postgres -c "CREATE DATABASE dense"
  q -d dense -c "CREATE EXTENSION ontological CASCADE"
  q -d dense -v nodes=50000 -v degree=20 -f "$X/gen_v1_bulk.sql"
  # std: the 12-08 standard dataset, created through og_cypher (≈ 2 min)
  q -d postgres -c "CREATE DATABASE std"
  q -d std -c "CREATE EXTENSION ontological CASCADE"
  python3 "$X/load_std_cypher.py" --port "$PORT" --db std --psql "$PSQL"
  for db in dense std; do
    q -d $db -At -c "SELECT 'integrity findings: ' || count(*) FROM og_check_integrity()"
    q -d $db -v graph=g -f "$X/schema.sql" -f "$X/mirror.sql"
  done
fi

if [[ " $steps " == *" reads "* ]]; then
  uptime
  python3 "$X/bench.py" reads --port "$PORT" --db dense --label dense --psql "$PSQL" --trails 3,4
  python3 "$X/bench.py" reads --port "$PORT" --db std   --label std   --psql "$PSQL" --trails 3,4,5
  uptime
fi

if [[ " $steps " == *" writes "* ]]; then
  # writes go to a throwaway copy of std so the read datasets stay as built
  q -d postgres -c "DROP DATABASE IF EXISTS wr" -c "CREATE DATABASE wr TEMPLATE std"
  uptime
  python3 "$X/bench.py" writes --port "$PORT" --db wr --label std --psql "$PSQL" --cypher-writes
  uptime
fi

if [[ " $steps " == *" sizes "* ]]; then
  # Size growth of each write experiment on a FRESH copy of std, once each:
  # in the 5-rep runs later reps reuse space autovacuum freed from earlier ones.
  for e in "hub, row by row" "hub, one statement" "spread, row by row" "spread, one statement" \
           "nodes, row by row" "nodes, one statement"; do
    q -d postgres -c "DROP DATABASE IF EXISTS wrsize" -c "CREATE DATABASE wrsize TEMPLATE std"
    python3 "$X/bench.py" writes --port "$PORT" --db wrsize --label size --psql "$PSQL" --reps 1 --only "$e"
  done
  q -d postgres -c "DROP DATABASE IF EXISTS wrsize"
fi
