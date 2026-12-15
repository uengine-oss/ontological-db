-- `UNWIND … CREATE … RETURN` on the set-based path (E46, 2026-12-14).
--
-- D18 writes `UNWIND $rows AS r CREATE (n:L {…})` set-based, also when a
-- RETURN follows. But with a RETURN it read every created node back with
-- `og_node_json(id)`, once per row — even for `RETURN count(*)`, which reads
-- nothing of them: 20,000 rows took about 640 ms instead of about 100. Now a
-- node is read back only when a later clause may read it, and then in one
-- statement over its type's table, built as the read path builds a node.
--
-- Pinned here: the answers and their order (the order of the input rows, as
-- row by row) are those of the per-row path (og.bulk_write off); the ids are
-- allocated in row order; the write is set-based; and og_node_json is not
-- called per row.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('b46');
SELECT og_create_type('b46', 'Q', 'entity'), og_add_property('b46', 'Q', 'q', 'int'), og_add_property('b46', 'Q', 'name', 'string');
SET track_functions = 'all';

-- the rows of a write, in order, ids taken out: they differ between runs, and
-- two node patterns of one type in one CREATE are allocated pattern by pattern
-- on the set-based path, row by row on the other (D18)
CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(regexp_replace(r::text, '"_(id|src|dst)": [0-9]+, ', '', 'g'), ' | ' ORDER BY o), '')
    FROM og_cypher('b46', q, p) WITH ORDINALITY AS t(r, o)
$f$;
-- the same with og.bulk_write off: the per-row path
CREATE FUNCTION pg_temp.rows_per_row(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $f$
DECLARE r text;
BEGIN
  PERFORM set_config('og.bulk_write', 'off', true);
  r := pg_temp.rows(q, p);
  PERFORM set_config('og.bulk_write', 'on', true);
  RETURN r;
END
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
-- og_node_json calls and og_id_alloc row writes made by one statement
CREATE FUNCTION pg_temp.cost(q text, p jsonb) RETURNS text LANGUAGE plpgsql AS $f$
DECLARE j0 int8; j1 int8; a0 int8; a1 int8;
BEGIN
  SELECT coalesce(sum(calls), 0) INTO j0 FROM pg_stat_xact_user_functions WHERE funcname = 'og_node_json';
  SELECT coalesce(sum(n_tup_ins + n_tup_upd), 0) INTO a0 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_id_alloc'::regclass;
  PERFORM count(*) FROM og_cypher('b46', q, p);
  SELECT coalesce(sum(calls), 0) INTO j1 FROM pg_stat_xact_user_functions WHERE funcname = 'og_node_json';
  SELECT coalesce(sum(n_tup_ins + n_tup_upd), 0) INTO a1 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_id_alloc'::regclass;
  RETURN format('og_node_json %s, og_id_alloc %s', j1 - j0, a1 - a0);
END
$f$;

CREATE TEMP TABLE params AS
  SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('q', (i * 37) % 101, 'name', 'q' || i, 'extra', i % 3) ORDER BY i)) AS p
    FROM generate_series(1, 50) i;

\echo '=== the answers are the per-row path''s, in input order ==='
CREATE TEMP TABLE shapes (label text, q text);
INSERT INTO shapes VALUES
  ('count(*)',          $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN count(*) AS c$$),
  ('count(n)',          $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN count(n) AS c$$),
  ('n.q',               $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN n.q AS q$$),
  ('n',                 $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN n$$),
  ('n, undeclared',     $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name, extra: r.extra, l: [r.q, 1], m: {k: r.name}}) RETURN n$$),
  ('n with a null',     $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: null}) RETURN n, n.name AS nm$$),
  ('map projection',    $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN n {.q, .name} AS m$$),
  ('properties, keys',  $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN properties(n) AS p, keys(n) AS k$$),
  ('labels',            $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN labels(n) AS l$$),
  ('sum, collect',      $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN sum(n.q) AS s, collect(n.q) AS c$$),
  ('ORDER BY, LIMIT',   $$UNWIND $rows AS r CREATE (n:Q {q: r.q, name: r.name}) RETURN n.name AS nm ORDER BY n.q DESC, nm LIMIT 5$$),
  ('DISTINCT',          $$UNWIND $rows AS r CREATE (n:Q {q: r.q % 7}) RETURN DISTINCT n.q AS q ORDER BY q$$),
  ('RETURN *',          $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN *$$),
  ('r only',            $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN r.name AS nm$$),
  ('two nodes, one returned', $$UNWIND $rows AS r CREATE (n:Q {q: r.q}), (m:Q {q: r.q + 1000}) RETURN m.q AS q$$),
  ('WITH then RETURN',  $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) WITH n WHERE n.q > 50 RETURN n.q AS q$$),
  ('WITH count',        $$UNWIND $rows AS r CREATE (n:Q {q: r.q}) WITH count(n) AS c RETURN c$$),
  ('edge returned',     $$UNWIND $rows AS r CREATE (n:Q {q: r.q}), (m:Q {q: r.q}), (n)-[e:E {w: r.q}]->(m) RETURN e.w AS w, e$$);
SELECT pg_temp.expect(label, pg_temp.rows(q, p), pg_temp.rows_per_row(q, p)) FROM shapes, params;

-- pinned
SELECT pg_temp.expect('n.q in input order',
       pg_temp.rows('UNWIND $rows AS r CREATE (n:Q {q: r}) RETURN n.q AS q', '{"rows": [5, 3, 9, 1, 7]}'),
       '{"q": 5} | {"q": 3} | {"q": 9} | {"q": 1} | {"q": 7}');
SELECT pg_temp.expect('n in input order',
       pg_temp.rows('UNWIND $rows AS r CREATE (n:Q {q: r, name: "x"}) RETURN n', '{"rows": [2, 1]}'),
       '{"n": {"q": 2, "name": "x", "_type": "Q"}} | {"n": {"q": 1, "name": "x", "_type": "Q"}}');
SELECT pg_temp.expect('count(*)',
       pg_temp.rows('UNWIND $rows AS r CREATE (n:Q {q: r}) RETURN count(*) AS c', '{"rows": [1, 2, 3]}'), '{"c": 3}');
-- ids in row order
SELECT pg_temp.expect('ids in row order',
       (SELECT bool_and(i > coalesce(prev, 0))::text FROM (
          SELECT (r->>'i')::int8 AS i, lag((r->>'i')::int8) OVER (ORDER BY o) AS prev
            FROM og_cypher('b46', 'UNWIND $rows AS r CREATE (n:Q {q: r}) RETURN id(n) AS i', '{"rows": [9, 8, 7, 6, 5, 4]}')
                 WITH ORDINALITY AS t(r, o)) s),
       'true');
-- what was written is what was returned
SELECT pg_temp.expect('stored = returned',
       (SELECT string_agg(x, ' | ' ORDER BY x) FROM (SELECT regexp_replace(r::text, '"_id": [0-9]+, ', '', 'g') AS x
          FROM og_cypher('b46', 'UNWIND $rows AS r CREATE (n:R46 {q: r, t: "s" + toString(r)}) RETURN n', '{"rows": [1, 2, 3]}') r) s),
       (SELECT string_agg(x, ' | ' ORDER BY x) FROM (SELECT regexp_replace(r::text, '"_id": [0-9]+, ', '', 'g') AS x
          FROM og_cypher('b46', 'MATCH (n:R46) RETURN n') r) s));

\echo '=== set-based, and no og_node_json per row ==='
SELECT pg_temp.expect('RETURN count(*)',
       pg_temp.cost('UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN count(*) AS c', p), 'og_node_json 0, og_id_alloc 1') FROM params;
SELECT pg_temp.expect('RETURN n.q',
       pg_temp.cost('UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN n.q AS q', p), 'og_node_json 0, og_id_alloc 1') FROM params;
SELECT pg_temp.expect('RETURN n',
       pg_temp.cost('UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN n', p), 'og_node_json 0, og_id_alloc 1') FROM params;
SELECT pg_temp.expect('RETURN count(n)',
       pg_temp.cost('UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN count(n) AS c', p), 'og_node_json 0, og_id_alloc 1') FROM params;
-- the per-row path, for contrast: the ids come from og_id_alloc once and are
-- written back once at the end; the node is read by the kept statement for its
-- type, not og_node_json per row (D45)
SELECT pg_temp.expect('per row RETURN n',
       (SELECT pg_temp.cost('UNWIND $rows AS r CREATE (n:Q {q: r.q}) RETURN n', p) FROM set_config('og.bulk_write', 'off', false)),
       'og_node_json 0, og_id_alloc 2') FROM params;
RESET og.bulk_write;

\echo OG_TEST_END
