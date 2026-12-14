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
# D37 adds the other DDL paths and the writes D27's up-front check missed:
# og_create_index while sessions read and write, og_enable_rls/og_disable_rls
# toggled while sessions read, promotions while sessions read and write, a mix
# of other DDL (schema evolution, stamping, temporal, rules, relabel, label
# adoption) while sessions read, and the missed write forms side by side
# (SET += an UNWINDed row or a field of one, a float parameter into an int8
# column, an unlabelled variable writing a key declared on another type, and a
# multi-statement transaction that reads a type and then grows it). The last
# one cannot avoid a conflict — every such transaction holds what the others
# need — so it fails with SQLSTATE 40001 (OG_SCHEMA_BUSY) and is retried by the
# client; the retries are counted and reported, not counted as errors. Before
# D37 these shapes failed with "relation ... does not exist" and "deadlock
# detected".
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
SHAPES="${OG_SHAPES:-same_prop diff_props new_labels same_reltype new_reltypes bulk_props promotion sql_api readers ddl_index ddl_rls ddl_promotion ddl_mix missed_forms}"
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

# worker_retry <index> <sql> — one transaction (the SQL may hold several
# statements), run again while it fails with SQLSTATE 40001 (up to 50 times).
# Only the last attempt's output counts; the retries are added to $TMP/retries.
worker_retry() {
  local i="$1" sql="$2"
  (
    "${PSQL[@]}" -X -qtA -v ON_ERROR_STOP=1 -c "$barrier_sql" >/dev/null 2>&1
    for a in $(seq 1 50); do
      out="$("${PSQL[@]}" -X -qtA -v ON_ERROR_STOP=1 -v VERBOSITY=verbose -c "$sql" 2>&1)" && break
      printf '%s' "$out" | grep -q 'ERROR:  40001' || break
      echo 1 >>"$TMP/retries"
      sleep "0.0$(( RANDOM % 9 + 1 ))"
    done
    printf '%s\n' "$out" | sed 's/ERROR:  [0-9A-Z]\{5\}: /ERROR:  /' >"$TMP/w.$i"
  ) &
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
  local retries=0
  [ -f "$TMP/retries" ] && retries="$(wc -l <"$TMP/retries")" && rm -f "$TMP/retries"
  [ "$retries" -gt 0 ] && detail+="40001-retries $retries "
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

# --- D37 shapes ---------------------------------------------------------------

# A read whose answer is checked in the session: prints a line starting with
# ERROR (counted like any error) when count c is below <min>. A reader that
# waited on a schema change must not see a type emptier than it is.
checked() {  # checked <graph> <cypher returning c> <min>
  printf "SELECT CASE WHEN coalesce(c, -1) >= %s THEN 'ok' ELSE 'ERROR:  wrong answer: ' || coalesce(c::text, 'no row') || ' < %s' END FROM (SELECT (SELECT (r->>'c')::int8 FROM og_cypher('%s', \$cq\$%s\$cq\$) r LIMIT 1) AS c) x;" \
    "$3" "$3" "$1" "$2"
}

reads_of() {  # reads_of <graph> <label> [rounds] — read statements that compile view names
  local g="$1" l="$2" n="${3:-4}" out=()
  for _ in $(seq 1 "$n"); do
    out+=("$(checked $g "MATCH (n:$l) RETURN count(n) AS c" "${MIN_COUNT:-1}")" "$(cy $g "MATCH (n:$l) WHERE n.id < 50 RETURN count(n.name)")"
          "$(cy $g "MATCH (a:$l)-[:K]->(b) RETURN count(b)")" "$(cy $g 'MATCH (n) RETURN count(n)')")
  done
  printf '%s\0' "${out[@]}"
}

shape_ddl_index() {  # og_create_index on several properties while others read and write the type
  local g=og_cs_ddl_index
  fresh_graph $g
  local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(x)) FROM generate_series(1, 200) x")"
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:P {id: i, name: "n", a1: i, a2: i, a3: i, a4: i, a5: i, a6: i})' "$rows")" >/dev/null
  q -c "$(cy $g 'MATCH (a:P), (b:P) WHERE b.id = a.id % 200 + 1 CREATE (a)-[:K]->(b)')" >/dev/null
  q -c "$(cy $g 'MATCH (n:P) RETURN count(n.name)')" >/dev/null   # views built
  local ni=$(( N / 4 )) nw=$(( N / 4 )) nr=$(( N - N / 2 ))
  start_controller "$N"
  for i in $(seq 1 "$ni"); do
    worker "i$i" "SELECT og_create_index('$g', 'P', 'a$(( (i - 1) % 6 + 1 ))')" "$(cy $g 'MATCH (n:P) RETURN count(n)')"
  done
  for i in $(seq 1 "$nw"); do
    worker "w$i" "$(cy $g "CREATE (:P {id: $((1000+i)), name: \"w\", a1: $i})")" \
                 "$(cy $g "MATCH (n:P {id: $i}) SET n.a2 = $((i * 10))")" \
                 "$(cy $g "MATCH (a:P {id: $i}), (b:P {id: $((1000+i))}) CREATE (a)-[:K]->(b)")"
  done
  for i in $(seq 1 "$nr"); do
    local reads=(); while IFS= read -r -d '' x; do reads+=("$x"); done < <(MIN_COUNT=200 reads_of $g P 4)
    worker "r$i" "${reads[@]}"
  done
  finish_round
  expect nodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" $((200 + nw))
  expect edges "$(cyval $g 'MATCH (:P)-[r:K]->(:P) RETURN count(r)')" $((200 + nw))
  expect indexes "$(q -c "SELECT count(*) FROM pg_indexes WHERE schemaname = 'og_data'
                          AND tablename = 'n_' || og_type_id('$g', 'P') AND indexname LIKE 'ix\_%'")" $(( ni < 6 ? ni : 6 ))
}

shape_ddl_rls() {  # RLS switched on and off on two types by several sessions while others read
  local g=og_cs_ddl_rls
  fresh_graph $g; setup_nodes $g P 200; setup_nodes $g Q 50
  q -c "$(cy $g 'MATCH (a:P), (b:Q) WHERE b.id = a.id % 50 + 1 CREATE (a)-[:K]->(b)')" >/dev/null
  q -c "$(cy $g 'MATCH (n:P) RETURN count(n.id)')" "-c" "$(cy $g 'MATCH (n:Q) RETURN count(n.id)')" >/dev/null
  local nt=$(( N / 4 )) nr=$(( N - N / 4 ))
  start_controller "$N"
  for i in $(seq 1 "$nt"); do
    local t; t=$([ $((i % 2)) = 0 ] && echo P || echo Q)
    worker "t$i" "SELECT og_enable_rls('$g', '$t', 'p_id > 0')" "$(cy $g "MATCH (n:$t) RETURN count(n)")" \
                 "SELECT og_disable_rls('$g', '$t')"
  done
  for i in $(seq 1 "$nr"); do
    local reads=(); while IFS= read -r -d '' x; do reads+=("$x"); done < <(MIN_COUNT=200 reads_of $g P 3)
    reads+=("$(checked $g 'MATCH (q:Q)<-[:K]-(p:P) RETURN count(p) AS c' 200)" "$(checked $g 'MATCH (q:Q) RETURN count(q) AS c' 50)")
    worker "r$i" "${reads[@]}"
  done
  finish_round
  expect pnodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" 200
  expect edges "$(cyval $g 'MATCH (:P)-[r:K]->(:Q) RETURN count(r)')" 200
  expect policies "$(q -c "SELECT count(*) FROM pg_policies WHERE schemaname = 'og_data' AND tablename IN
                           ('n_' || og_type_id('$g', 'P'), 'n_' || og_type_id('$g', 'Q'))")" 0
}

shape_ddl_promotion() {  # int8 -> float8 promotions of several columns while others read and write
  local g=og_cs_ddl_promotion
  fresh_graph $g
  local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(x)) FROM generate_series(1, 100) x")"
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:M {id: i, name: "m", v1: i, v2: i, v3: i, v4: i})' "$rows")" >/dev/null
  q -c "$(cy $g 'MATCH (a:M), (b:M) WHERE b.id = a.id % 100 + 1 CREATE (a)-[:K]->(b)')" >/dev/null
  q -c "$(cy $g 'MATCH (n:M) RETURN count(n.name)')" >/dev/null
  local np=$(( N / 4 )) nw=$(( N / 4 )) nr=$(( N - N / 2 ))
  start_controller "$N"
  for i in $(seq 1 "$np"); do
    worker "p$i" "$(checked $g "MATCH (m:M {id: $i}) SET m.v$(( (i - 1) % 4 + 1 )) = $i.5 RETURN count(m) AS c" 1)" "$(cy $g 'MATCH (m:M) RETURN sum(m.v1)')"
  done
  for i in $(seq 1 "$nw"); do
    worker "w$i" "$(cy $g "CREATE (:M {id: $((1000+i)), name: \"w\", v1: $i, v2: $i, v3: $i, v4: $i})")" \
                 "$(cy $g "MATCH (m:M {id: $((50+i))}) SET m.v1 = $i, m.v3 = $i")"
  done
  for i in $(seq 1 "$nr"); do
    local reads=(); while IFS= read -r -d '' x; do reads+=("$x"); done < <(MIN_COUNT=100 reads_of $g M 3)
    reads+=("$(cy $g 'MATCH (m:M) RETURN sum(m.v1) + sum(m.v2) + sum(m.v3) + sum(m.v4)')"
            "$(checked $g 'MATCH (m:M) WHERE m.v1 > 0 RETURN count(m) AS c' 100)")
    worker "r$i" "${reads[@]}"
  done
  finish_round
  expect nodes "$(cyval $g 'MATCH (m:M) RETURN count(m)')" $((100 + nw))
  expect float8 "$(q -c "SELECT count(*) FROM og_catalog.property WHERE type_id = og_type_id('$g', 'M')
                          AND name LIKE 'v_' AND data_type = 'float8'")" $(( np < 4 ? np : 4 ))
  expect v1 "$(cyval $g 'MATCH (m:M) RETURN count(m.v1)')" $((100 + nw))
}

shape_ddl_mix() {  # other DDL paths, one per session, while others read
  local g=og_cs_ddl_mix
  fresh_graph $g
  local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(x)) FROM generate_series(1, 100) x")"
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:P {id: i, name: "p", d1: i, d2: i, r1: i, u1: i})' "$rows")" >/dev/null
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:P:S {id: 1000 + i, name: "s"})' "$rows")" >/dev/null
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:Q {id: i, name: "q"})' "$rows")" >/dev/null
  q -c "$(cy $g 'MATCH (a:P), (b:Q) WHERE b.id = a.id CREATE (a)-[:K]->(b)')" >/dev/null
  q -c "$(cy $g 'CREATE CONSTRAINT doc_id IF NOT EXISTS FOR (d:Doc) REQUIRE d.id IS UNIQUE')" >/dev/null
  q -c "$(cy $g 'MATCH (n:P) RETURN count(n.name)')" "-c" "$(cy $g 'MATCH (n:S) RETURN count(n.name)')" \
    "-c" "$(cy $g 'MATCH (n:Q) RETURN count(n.name)')" >/dev/null
  local ops=(
    "SELECT og_schema_apply('$g', '{\"kind\":\"drop_property\",\"type\":\"P\",\"property\":\"d1\"}')"
    "SELECT og_schema_apply('$g', '{\"kind\":\"rename_property\",\"type\":\"P\",\"property\":\"r1\",\"new_name\":\"r9\"}')"
    "SELECT og_schema_apply('$g', '{\"kind\":\"add_unique\",\"type\":\"P\",\"property\":\"u1\"}')"
    "SELECT og_enable_stamping('$g', 'Q')"
    "SELECT og_enable_temporal('$g', 'Q')"
    "SELECT og_add_rule('$g', 'K', 'transitive')"
    "SELECT og_relabel((SELECT graph_id FROM og_catalog.graph WHERE name = '$g'))"
    "$(cy $g 'CREATE (:P:Doc {id: 5000, name: "doc"})')"
  )
  local nd=$(( N / 2 < ${#ops[@]} ? N / 2 : ${#ops[@]} )) nr=$(( N - (N / 2 < ${#ops[@]} ? N / 2 : ${#ops[@]}) ))
  start_controller "$N"
  for i in $(seq 1 "$nd"); do worker "d$i" "${ops[$((i - 1))]}" "$(cy $g 'MATCH (n:P) RETURN count(n)')"; done
  for i in $(seq 1 "$nr"); do
    local reads=(); while IFS= read -r -d '' x; do reads+=("$x"); done < <(MIN_COUNT=200 reads_of $g P 3)
    reads+=("$(checked $g 'MATCH (n:S) RETURN count(n.name) AS c' 100)" "$(checked $g 'MATCH (p:P)-[:K]->(q:Q) RETURN count(q.name) AS c' 100)")
    worker "r$i" "${reads[@]}"
  done
  finish_round
  expect pnodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" $(( nd >= 8 ? 201 : 200 ))
  expect qnodes "$(cyval $g 'MATCH (n:Q) RETURN count(n.name)')" 100
  expect edges "$(cyval $g 'MATCH (:P)-[r:K]->(:Q) RETURN count(r)')" 100
}

shape_missed_forms() {  # the write forms D27's up-front check missed, side by side
  local g=og_cs_missed_forms
  fresh_graph $g
  local rows; rows="$(q -c "SELECT jsonb_build_object('rows', jsonb_agg(x)) FROM generate_series(1, $N) x")"
  q -c "$(cy $g 'UNWIND $rows AS i CREATE (:P {id: i, name: "p", cnt: i})' "$rows")" >/dev/null
  q -c "$(cy $g 'CREATE (:Q {id: 0, only_on_q: 0})')" >/dev/null
  q -c "$(cy $g 'MATCH (n:P) RETURN count(n.name)')" >/dev/null
  start_controller "$N"
  for i in $(seq 1 "$N"); do
    case $((i % 5)) in
      0) worker "m$i" "$(cy $g 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row' "{\"rows\": [{\"id\": $i, \"u$i\": $i}]}")" ;;
      1) worker "m$i" "$(cy $g 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row.props' "{\"rows\": [{\"id\": $i, \"props\": {\"f$i\": $i}}]}")" ;;
      2) worker "m$i" "$(cy $g 'MATCH (p:P {id: $id}) SET p.cnt = $f' "{\"id\": $i, \"f\": $i.5}")" ;;
      3) worker "m$i" "$(cy $g "MATCH (n) WHERE n.id = $i SET n.only_on_q = $i")" ;;
      4) worker_retry "m$i" "BEGIN; $(cy $g 'MATCH (p:P) RETURN count(p)') $(cy $g "MATCH (p:P {id: $i}) SET p.ms$i = $i") COMMIT;" ;;
    esac
  done
  finish_round
  local n0=0 n1=0 n3=0 n4=0
  for i in $(seq 1 "$N"); do case $((i % 5)) in 0) n0=$((n0+1));; 1) n1=$((n1+1));; 3) n3=$((n3+1));; 4) n4=$((n4+1));; esac; done
  expect nodes "$(cyval $g 'MATCH (n:P) RETURN count(n)')" "$N"
  expect props "$(props_of $g P)" $(( 3 + n0 + n1 + n4 + (n3 > 0 ? 1 : 0) ))
  expect cnt "$(q -c "SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id('$g', 'P') AND name = 'cnt'")" \
         "$( [ "$N" -ge 2 ] && echo float8 || echo int8 )"
  expect onq "$(cyval $g 'MATCH (n:P) RETURN count(n.only_on_q)')" "$n3"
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
