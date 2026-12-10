#!/usr/bin/env bash
# Concurrent first-time schema growth on one graph (D27 / E21).
#
# A SQL suite file runs in one session and cannot see these defects, so they
# live here. Every shape starts N sessions at the same instant (an advisory-lock
# barrier) on a fresh graph, each of them growing the graph's schema for the
# first time: a new property, a new label, a new relationship type, an int8
# column promoted to float8, through Cypher, the bulk UNWIND path and the SQL
# API, with readers running alongside. After every round: zero errors in every
# session, the expected node / edge / type / property counts, and
# og_check_integrity() clean.
#
# Before the fix this failed with "deadlock detected" (og_add_property's
# ALTER TABLE against another writer's table lock, the view drop against a
# reader) and "duplicate key value violates unique constraint
# pg_type_typname_nsp_index" / "type ... already exists".
#
#   PGHOST=127.0.0.1 PGPORT=28913 OG_DB=og ./tests/concurrency-schema.sh
#   OG_CONTAINER=ontological-dev ./tests/concurrency-schema.sh   # docker mode, as tests/concurrency.sh
#
# Knobs: OG_RACE_N (sessions per shape, default 12), OG_ROUNDS (rounds per
# shape, default 3), OG_SHAPES (space-separated subset of shape names),
# OG_VERBOSE=1 (print every error line, not only the first few).
# The database must exist and have the extension; the script creates and drops
# graphs named og_cs_* in it and nothing else.
set -uo pipefail

N="${OG_RACE_N:-12}"
ROUNDS="${OG_ROUNDS:-3}"
DB="${OG_DB:-og}"
SHAPES="${OG_SHAPES:-same_prop diff_props new_labels same_reltype new_reltypes bulk_props promotion sql_api readers}"
BARRIER_KEY=7270027          # session-level advisory key, only this script uses it
TMP="$(mktemp -d "${TMPDIR:-/tmp}/og-cs.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

export PGOPTIONS="${PGOPTIONS:-} -c client_min_messages=warning"
if [ -n "${OG_CONTAINER:-}" ]; then
  PSQL=(docker exec -i -e PGOPTIONS "$OG_CONTAINER" psql -h 127.0.0.1 -U "${PGUSER:-dev}" -p "${OG_PGPORT:-28816}" -d "$DB")
else
  PSQL=(psql -h "${PGHOST:-127.0.0.1}" -p "${PGPORT:-5432}" -U "${PGUSER:-$USER}" -d "$DB")
fi
q() { "${PSQL[@]}" -X -qtA -v ON_ERROR_STOP=1 "$@"; }

fail=0
total_rounds=0

# --- barrier -----------------------------------------------------------------
# The controller holds an exclusive advisory lock; every worker queues on a
# shared lock of the same key, and the controller lets go only when all N
# workers are queued. They then run their statements within a few ms of each
# other — the window the races need.
barrier_sql="SELECT pg_advisory_lock_shared($BARRIER_KEY); SELECT pg_advisory_unlock_shared($BARRIER_KEY);"
start_controller() {
  local n="$1"
  q -c "DO \$\$ DECLARE t0 timestamptz := clock_timestamp(); BEGIN
          PERFORM pg_advisory_lock($BARRIER_KEY);
          LOOP
            EXIT WHEN (SELECT count(*) FROM pg_locks
                        WHERE locktype = 'advisory' AND objid = $BARRIER_KEY AND objsubid = 1
                          AND NOT granted) >= $n
                   OR clock_timestamp() - t0 > interval '60 s';
            PERFORM pg_sleep(0.005);
          END LOOP;
          PERFORM pg_advisory_unlock($BARRIER_KEY);
        END \$\$;" >"$TMP/controller" 2>&1 &
  CONTROLLER=$!
  # wait until the controller holds the lock before any worker queues
  for _ in $(seq 1 400); do
    [ "$(q -c "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND objid=$BARRIER_KEY AND objsubid=1 AND granted")" -ge 1 ] && return
    sleep 0.01
  done
}

# worker <index> <sql>... — each SQL argument is its own transaction
worker() {
  local i="$1"; shift
  local args=(-c "$barrier_sql")
  for s in "$@"; do args+=(-c "$s"); done
  q "${args[@]}" >"$TMP/w.$i" 2>&1 &
  PIDS+=($!)
}

finish_round() {
  for p in "${PIDS[@]}"; do wait "$p"; done
  wait "$CONTROLLER"
  PIDS=()
}

errors_of_round() {
  cat "$TMP"/w.* 2>/dev/null | grep -E '^(psql:.*)?ERROR|FATAL' || true
}

cy() {  # og_cypher call as SQL text: cy <graph> <cypher> [params-json]
  local g="$1" c="$2" p="${3:-}"
  if [ -n "$p" ]; then
    printf "SELECT count(*) FROM og_cypher('%s', \$cq\$%s\$cq\$, \$pj\$%s\$pj\$::jsonb);" "$g" "$c" "$p"
  else
    printf "SELECT count(*) FROM og_cypher('%s', \$cq\$%s\$cq\$);" "$g" "$c"
  fi
}

fresh_graph() {
  q -c "SELECT og_drop_graph('$1')" >/dev/null 2>&1
  q -c "SELECT og_create_graph('$1')" >/dev/null
}

# scalar of a Cypher query (first column of the single row)
cyval() {
  q -c "SELECT r->>(SELECT k FROM jsonb_object_keys(r) k LIMIT 1) FROM og_cypher('$1', \$cq\$$2\$cq\$) r"
}

props_of() {  # number of properties a type has in the catalog
  q -c "SELECT count(*) FROM og_catalog.property p JOIN og_catalog.type t USING (type_id)
         JOIN og_catalog.graph g USING (graph_id) WHERE g.name = '$1' AND t.name = '$2'"
}
types_of() {
  q -c "SELECT count(*) FROM og_catalog.type t JOIN og_catalog.graph g USING (graph_id)
         WHERE g.name = '$1' AND t.kind = '$2'"
}
integrity() { q -c "SELECT count(*) FROM og_check_integrity()"; }

report() {  # report <shape> <round> <ok 0/1> <detail>
  local shape="$1" r="$2" ok="$3" detail="$4"
  local errs; errs="$(errors_of_round)"
  local nerr; nerr="$(printf '%s' "$errs" | grep -c . || true)"
  total_rounds=$((total_rounds+1))
  if [ "$ok" = 1 ] && [ "$nerr" -eq 0 ]; then
    printf 'ok    %-13s round %d  %s\n' "$shape" "$r" "$detail"
  else
    printf 'FAIL  %-13s round %d  errors %d  %s\n' "$shape" "$r" "$nerr" "$detail"
    if [ "${OG_VERBOSE:-0}" = 1 ]; then printf '%s\n' "$errs" | sed 's/^/      /'
    else printf '%s\n' "$errs" | sort | uniq -c | sort -rn | head -6 | sed 's/^/      /'; fi
    fail=$((fail+1))
  fi
  rm -f "$TMP"/w.*
}

expect() {  # expect <name> <got> <want> — appends to $DETAIL / clears $OK
  DETAIL+="$1 $2/$3 "
  [ "$2" = "$3" ] || OK=0
}

# --- shapes --------------------------------------------------------------------

shape_same_prop() {  # same new property on the same existing type
  local g=og_cs_same_prop
  fresh_graph $g; q -c "$(cy $g 'CREATE (:P {id: 0})')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do worker "$i" "$(cy $g "CREATE (:P {id: $i, fresh: $i})")"; done
  finish_round
  expect nodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" $((N+1))
  expect fresh "$(cyval $g 'MATCH (n:P) RETURN count(n.fresh)')" "$N"
  expect props "$(props_of $g P)" 2
}

shape_diff_props() {  # a different new property per session on the same type
  local g=og_cs_diff_props
  fresh_graph $g; q -c "$(cy $g 'CREATE (:P {id: 0})')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do worker "$i" "$(cy $g "CREATE (:P {id: $i, p$i: $i, s$i: 'v$i'})")"; done
  finish_round
  expect nodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" $((N+1))
  expect props "$(props_of $g P)" $((1 + 2*N))
  expect p1 "$(cyval $g 'MATCH (n:P) WHERE n.p1 = 1 RETURN count(n)')" 1
}

shape_new_labels() {  # new labels (some shared by several sessions) with new properties
  local g=og_cs_new_labels
  fresh_graph $g
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    worker "$i" "$(cy $g "CREATE (:L$((i % 4)) {id: $i, q$i: $i})")" "$(cy $g "CREATE (:Shared {id: $i, k: $i})")"
  done
  finish_round
  expect types "$(types_of $g e)" $(( (N < 4 ? N : 4) + 1 ))
  expect nodes "$(cyval $g 'MATCH (n) RETURN count(n)')" $((2*N))
  expect shared "$(cyval $g 'MATCH (n:Shared) RETURN count(n.k)')" "$N"
}

setup_nodes() {  # <graph> <label> <count> — ids 1..count
  local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(x)) FROM generate_series(1, $3) x")"
  q -c "$(cy "$1" "UNWIND \$rows AS i CREATE (:$2 {id: i})" "$rows")" >/dev/null
}

shape_same_reltype() {  # the same new relationship type from every session
  local g=og_cs_same_reltype
  fresh_graph $g; setup_nodes $g A "$N"
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    worker "$i" "$(cy $g "MATCH (a:A {id: $i}), (b:A {id: $(( i % N + 1 ))}) CREATE (a)-[:R]->(b)")"
  done
  finish_round
  expect reltypes "$(types_of $g r)" 1
  expect edges "$(cyval $g 'MATCH (:A)-[r:R]->(:A) RETURN count(r)')" "$N"
}

shape_new_reltypes() {  # new relationship types (shared by some) with new properties
  local g=og_cs_new_reltypes
  fresh_graph $g; setup_nodes $g A "$N"
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    worker "$i" "$(cy $g "MATCH (a:A {id: $i}), (b:A {id: $(( i % N + 1 ))}) CREATE (a)-[:S$((i % 3)) {w$i: $i, c: $i}]->(b)")"
  done
  finish_round
  expect reltypes "$(types_of $g r)" $(( N < 3 ? N : 3 ))
  expect edges "$(cyval $g 'MATCH (:A)-[r]->(:A) RETURN count(r)')" "$N"
  expect c "$(cyval $g 'MATCH (:A)-[r]->(:A) RETURN count(r.c)')" "$N"
}

shape_bulk_props() {  # D18's bulk path introducing new properties (and a new label)
  local g=og_cs_bulk_props
  fresh_graph $g; q -c "$(cy $g 'CREATE (:B {id: 0})')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('id', $i*1000+x, 'v', x))) FROM generate_series(1,50) x")"
    worker "$i" "$(cy $g "UNWIND \$rows AS r CREATE (:B {id: r.id, common: r.v, b$i: r.v})" "$rows")" \
                "$(cy $g "UNWIND \$rows AS r CREATE (:C$((i % 2)) {id: r.id, e$i: r.v})" "$rows")"
  done
  finish_round
  expect nodes "$(cyval $g 'MATCH (n:B) RETURN count(n)')" $((50*N + 1))
  expect common "$(cyval $g 'MATCH (n:B) RETURN count(n.common)')" $((50*N))
  expect props "$(props_of $g B)" $((2 + N))
  expect cnodes "$(cyval $g 'MATCH (n) WHERE n.id > 999 RETURN count(n)')" $((100*N))
}

shape_promotion() {  # D12's int8 -> float8 promotion racing plain int writes
  local g=og_cs_promotion
  fresh_graph $g; q -c "$(cy $g 'CREATE (:M {id: 0, v: 1})')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    if [ $((i % 3)) = 0 ]; then
      worker "$i" "$(cy $g "CREATE (:M {id: $i, v: $i.5})")"
    else
      worker "$i" "$(cy $g "CREATE (:M {id: $i, v: $i})")" "$(cy $g "MATCH (m:M) RETURN sum(m.v)")"
    fi
  done
  finish_round
  expect nodes "$(cyval $g 'MATCH (m:M) RETURN count(m.v)')" $((N+1))
  expect type "$(q -c "SELECT data_type FROM og_catalog.property p JOIN og_catalog.type t USING (type_id)
                        JOIN og_catalog.graph g USING (graph_id) WHERE g.name='$g' AND t.name='M' AND p.name='v'")" float8
}

shape_sql_api() {  # og_create_node with new keys, og_add_property with new names, og_create_type
  local g=og_cs_sql_api
  fresh_graph $g; q -c "SELECT og_create_type('$g', 'T', 'entity')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    worker "$i" "SELECT og_create_node('$g', 'T', '{\"id\": $i, \"n$i\": $i, \"shared\": \"x\"}')" \
                "SELECT og_add_property('$g', 'T', 'd$i', 'int8')" \
                "SELECT og_create_node('$g', 'T', '{\"id\": $((i+1000)), \"d$i\": $i}')"
  done
  finish_round
  expect nodes "$(q -c "SELECT count(*) FROM og_data.og_node WHERE type_id = og_type_id('$g', 'T')")" $((2*N))
  expect props "$(props_of $g T)" $((2 + 2*N))
  expect d1 "$(cyval $g 'MATCH (n:T) WHERE n.d1 = 1 RETURN count(n)')" 1
}

shape_readers() {  # writers growing the schema while readers scan, read labels and hop
  local g=og_cs_readers
  fresh_graph $g
  setup_nodes $g P 200
  q -c "$(cy $g 'MATCH (a:P), (b:P) WHERE b.id = a.id % 200 + 1 CREATE (a)-[:K]->(b)')" >/dev/null
  local nw=$(( N / 2 )) nr=$(( N - N / 2 ))
  start_controller "$N"
  for i in $(seq 1 "$nw"); do
    worker "w$i" "$(cy $g "CREATE (:P {id: $((1000+i)), r$i: $i})")" \
                 "$(cy $g "CREATE (:Q$i {id: $i, z: $i})")" \
                 "$(cy $g "MATCH (a:P {id: 1}), (b:P {id: $((1000+i))}) CREATE (a)-[:H$((i % 2)) {h$i: $i}]->(b)")" \
                 "$(cy $g "MATCH (n:P {id: $((1000+i))}) SET n.late$i = $i")" \
                 "$(cy $g "CREATE (:P:Sub$i {id: $((2000+i)), sx$i: $i})")"
  done
  for i in $(seq 1 "$nr"); do
    local reads=()
    for _ in 1 2 3 4 5 6; do
      reads+=("$(cy $g 'MATCH (n) RETURN count(n)')" "$(cy $g 'MATCH (n:P) RETURN count(n)')"
              "$(cy $g 'MATCH (a:P)-[:K]->(b) RETURN count(b)')" "$(cy $g 'MATCH (n:P {id: 1})-[r]->(m) RETURN count(m)')"
              "$(cy $g 'MATCH (n)-[:K]->(m:P) WHERE n.r1 IS NULL RETURN count(m)')" "$(cy $g 'MATCH (n:P) RETURN count(n.late1) + count(n.sx1)')")
    done
    worker "r$i" "${reads[@]}"
  done
  finish_round
  expect nodes "$(cyval $g 'MATCH (n) RETURN count(n)')" $((200 + 3*nw))
  expect pnodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" $((200 + 2*nw))
  expect sx1 "$(cyval $g 'MATCH (n:P) RETURN count(n.sx1)')" 1
  expect edges "$(cyval $g 'MATCH ()-[r]->() RETURN count(r)')" $((200 + nw))
  expect late "$(cyval $g 'MATCH (n:P) RETURN count(n.late1)')" 1
}

PIDS=()
for shape in $SHAPES; do
  for r in $(seq 1 "$ROUNDS"); do
    OK=1; DETAIL=""
    "shape_$shape"
    expect integrity "$(integrity)" 0
    report "$shape" "$r" "$OK" "$DETAIL"
  done
  q -c "SELECT og_drop_graph('og_cs_$shape')" >/dev/null 2>&1
done

echo
if [ $fail -eq 0 ]; then echo "all $total_rounds rounds passed ($N sessions each)"; else echo "$fail of $total_rounds rounds FAILED"; fi
exit $(( fail > 0 ))
