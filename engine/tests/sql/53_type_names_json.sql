-- Whole nodes and relationships, and their identity fields (D45, 2026-12-15).
--
-- 1. A relationship matched without a type was built per row by the PL/pgSQL
--    og_edge_json (a type lookup, a formatted statement, a property loop):
--    `MATCH ()-[r]->() RETURN r` took 1.95 s for 60,000 relationships where
--    `MATCH ()-[r:K]->() RETURN r` took 0.31 s. It is now og__edge_json /
--    og__edge_prop, a kept statement per relationship type (as og__node_json
--    is for nodes); the write path's created nodes and relationships are read
--    the same way. Same answers, checked here against og_edge_json /
--    og_node_json themselves, for the owner and an RLS-limited reader, and on
--    a database whose functions predate the new ones.
-- 2. `n._type` was null for a labelled match while `RETURN n` showed it, and
--    `r._src` / `r._dst` / `r._type` were null for a typed relationship. The
--    identity fields now read as what `RETURN n` / `RETURN r` show, in RETURN,
--    WHERE, ORDER BY, pattern maps, after WITH and on the write path; keys()
--    and properties() still leave them out.
-- 4. The graph's types are kept between compiles under the schema version:
--    a type added, renamed (also in a transaction rolled back) between
--    statements is seen.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;
-- The rows of q, ordered, ' | '-joined.
CREATE FUNCTION pg_temp.rows(q text, g text DEFAULT 'tj') RETURNS text LANGUAGE sql AS $f$
    SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher(g, q) r
$f$;
-- Whether the compiled SQL of q contains (must = true) or lacks s.
CREATE FUNCTION pg_temp.sql_has(q text, s text, must bool DEFAULT true) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE c text := og_cypher_sql('tj', q);
BEGIN
    IF (position(s IN c) > 0) IS DISTINCT FROM must THEN
        RAISE EXCEPTION 'compiled SQL of % % [%]:%', q,
            CASE WHEN must THEN 'lacks' ELSE 'has' END, s, c;
    END IF;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.rows(text, text) TO PUBLIC;

SELECT og_create_graph('tj');
-- A > B, C under A and D (two parents); relationship types R (int, float and
-- json properties), S (none), T > T2 (a subtype).
SELECT og_create_type('tj', 'A', 'entity');
SELECT og_add_property('tj', 'A', 'name', 'string');
SELECT og_add_property('tj', 'A', 'x', 'int');
SELECT og_create_type('tj', 'B', 'entity', ARRAY['A']);
SELECT og_create_type('tj', 'D', 'entity');
SELECT og_add_property('tj', 'D', 'name', 'string');
SELECT og_create_type('tj', 'C', 'entity', ARRAY['A', 'D']);
SELECT og_create_type('tj', 'R', 'relation');
SELECT og_add_property('tj', 'R', 'w', 'int');
SELECT og_add_property('tj', 'R', 'f', 'float');
SELECT og_add_property('tj', 'R', 'j', 'json');
SELECT og_create_type('tj', 'S', 'relation');
SELECT og_create_type('tj', 'T', 'relation');
SELECT og_create_type('tj', 'T2', 'relation', ARRAY['T']);
-- Names starting with h are hidden from the reader.
SELECT og_cypher('tj', $$CREATE (a:A {name: 'a1', x: 1}), (b:B {name: 'b1', x: 2}), (h:B {name: 'h1', x: 3}),
                                (c:C {name: 'c1', x: 4}), (d:D {name: 'd1'}),
                                (a)-[:R {w: 1, f: 2.0, j: {k: [1, null]}, extra: 'e'}]->(b),
                                (b)-[:R {w: 2, f: 0.5}]->(c), (c)-[:R]->(a), (a)-[:S]->(h),
                                (h)-[:T {extra: 1}]->(d), (d)-[:T2 {z: 1.5}]->(a), (c)-[:S]->(d)
                         RETURN 1$$);
SELECT og_enable_rls('tj', 'A', $$p_name NOT LIKE 'h%'$$);
ANALYZE;
DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t53_reader') THEN CREATE ROLE og_t53_reader; END IF;
END $$;
SELECT og_grant('og_t53_reader', 'read', 'tj');

\echo '=== 2. identity fields read as RETURN n / RETURN r shows them ==='
-- Every form: the fields must equal the value's own.
CREATE TEMP TABLE idq (q text);
GRANT SELECT ON idq TO og_t53_reader;
INSERT INTO idq VALUES
  ('MATCH (n:A) RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (n:D) RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (n:A:B) RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (n) RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (n:A) WITH n RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (a:A)-[:R]->(n) RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH (n:A) WITH collect(n) AS ns UNWIND ns AS n RETURN n AS v, n._id AS i, n._type AS t'),
  ('MATCH ()-[r:R]->() RETURN r AS v, r._id AS i, r._type AS t, r._src AS s, r._dst AS d'),
  ('MATCH ()-[r:T]->() RETURN r AS v, r._id AS i, r._type AS t, r._src AS s, r._dst AS d'),
  ('MATCH ()-[r]->() RETURN r AS v, r._id AS i, r._type AS t, r._src AS s, r._dst AS d'),
  ('MATCH (a:A)<-[r:R]-() RETURN r AS v, r._id AS i, r._type AS t, r._src AS s, r._dst AS d'),
  ('MATCH ()-[r:R]->() WITH r RETURN r AS v, r._id AS i, r._type AS t, r._src AS s, r._dst AS d');
CREATE FUNCTION pg_temp.idcheck(q text) RETURNS text LANGUAGE sql AS $f$
    SELECT count(*) FILTER (WHERE r->'i' IS DISTINCT FROM r->'v'->'_id'
                               OR r->'t' IS DISTINCT FROM r->'v'->'_type'
                               OR r->'t' IS NULL
                               OR (r ? 's' AND (r->'s' IS DISTINCT FROM r->'v'->'_src' OR r->'s' IS NULL))
                               OR (r ? 'd' AND (r->'d' IS DISTINCT FROM r->'v'->'_dst' OR r->'d' IS NULL)))
           || ' bad of ' || count(*)
      FROM og_cypher('tj', q) r
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.idcheck(text) TO PUBLIC;
SELECT pg_temp.expect('owner ' || q, pg_temp.idcheck(q), regexp_replace(pg_temp.idcheck(q), '^[0-9]+', '0')) FROM idq;
SELECT pg_temp.expect('rows seen', string_agg(split_part(pg_temp.idcheck(q), ' of ', 2), ','),
       '4,2,2,5,4,3,4,3,2,7,3,3') FROM idq;
SET ROLE og_t53_reader;
SELECT pg_temp.expect('reader ' || q, pg_temp.idcheck(q), regexp_replace(pg_temp.idcheck(q), '^[0-9]+', '0')) FROM idq;
RESET ROLE;
-- The write path gives the same fields (a harmless SET before the RETURN).
SELECT pg_temp.expect('write path = read path ' || q,
       pg_temp.rows(replace(q, ' RETURN ', ' SET x.seen = 1 RETURN ')), pg_temp.rows(q))
  FROM (VALUES
    ('MATCH (x:A) RETURN x._id AS i, x._type AS t'),
    ('MATCH (x:A:B) RETURN x._type AS t'),
    ('MATCH (x) RETURN x._id AS i, x._type AS t'),
    ('MATCH (x:A) WITH x RETURN x._id AS i, x._type AS t'),
    ('MATCH ()-[x:R]->() RETURN x._id AS i, x._type AS t, x._src AS s, x._dst AS d'),
    ('MATCH ()-[x:T]->() RETURN x._type AS t, x._src AS s, x._dst AS d'),
    ('MATCH ()-[x]->() RETURN x._id AS i, x._type AS t, x._src AS s, x._dst AS d')) v(q);
SELECT og_cypher('tj', 'MATCH (n) REMOVE n.seen');
SELECT og_cypher('tj', 'MATCH ()-[r]->() REMOVE r.seen');
-- In WHERE, ORDER BY and a pattern map; read and write path alike.
SELECT pg_temp.expect('WHERE n._type', pg_temp.rows($$MATCH (n:A) WHERE n._type = 'C' RETURN n.name AS n$$), '{"n": "c1"}');
SELECT pg_temp.expect('WHERE n._type, write path',
       pg_temp.rows($$MATCH (n:A) WHERE n._type = 'C' SET n.seen = 1 RETURN n.name AS n$$), '{"n": "c1"}');
SELECT pg_temp.expect('pattern map _type', pg_temp.rows($$MATCH (n:A {_type: 'B'}) RETURN n.name AS n$$),
       '{"n": "b1"} | {"n": "h1"}');
SELECT pg_temp.expect('ORDER BY n._type',
       (SELECT string_agg(r->>'nm', ',' ORDER BY o) FROM og_cypher('tj', 'MATCH (n:A) RETURN n.name AS nm ORDER BY n._type DESC, n.name')
          WITH ORDINALITY AS t(r, o)),
       'c1,b1,h1,a1');
SELECT pg_temp.expect('ORDER BY n._type, write path',
       (SELECT string_agg(r->>'nm', ',' ORDER BY o) FROM og_cypher('tj', 'MATCH (n:A) SET n.seen = 2 RETURN n.name AS nm ORDER BY n._type DESC, n.name')
          WITH ORDINALITY AS t(r, o)),
       'c1,b1,h1,a1');
SELECT pg_temp.expect('WHERE r._src / r._dst',
       pg_temp.rows($$MATCH (a {name: 'a1'})-[r:R]->(b) WHERE r._src = id(a) AND r._dst = id(b) AND r._type = 'R' RETURN b.name AS b$$),
       '{"b": "b1"}');
SELECT pg_temp.expect('WHERE r._type on a supertype',
       pg_temp.rows($$MATCH ()-[r:T]->(m) WHERE r._type = 'T2' RETURN m.name AS m$$), '{"m": "a1"}');
SELECT pg_temp.expect('rel pattern map _type', pg_temp.rows($$MATCH ()-[r:T {_type: 'T'}]->(m) RETURN m.name AS m$$), '{"m": "d1"}');
SELECT pg_temp.expect('unlabelled rel WHERE', pg_temp.rows($$MATCH (a)-[r]->(b) WHERE r._type = 'S' AND r._src = id(a) RETURN b.name AS b$$),
       '{"b": "d1"} | {"b": "h1"}');
-- A node has no ends.
SELECT pg_temp.expect('node _src', pg_temp.rows($$MATCH (n:A {name: 'a1'}) RETURN n._src AS s$$), '{"s": null}');
-- keys() and properties() still leave the identity fields out (E39).
SELECT pg_temp.expect('keys/properties',
       pg_temp.rows($$MATCH (n:A {name: 'c1'})-[r:R]->() RETURN keys(n) AS k, properties(r) AS p$$),
       '{"k": ["x", "name", "seen"], "p": {}}');
SELECT og_cypher('tj', 'MATCH (n) REMOVE n.seen');

\echo '=== 1. whole relationships: og__edge_json = og_edge_json ==='
-- Every relationship, both ways, the owner and the reader.
SELECT pg_temp.expect('og__edge_json = og_edge_json',
       (SELECT count(*) FILTER (WHERE og__edge_json(id, 0) IS DISTINCT FROM og_edge_json(id)) || ' of ' || count(*)
          FROM og_data.og_edge),
       '0 of 7');
SELECT pg_temp.expect('og__edge_prop = og_edge_json ->',
       (SELECT count(*) FILTER (WHERE og__edge_prop(id, k, 0) IS DISTINCT FROM og_edge_json(id) -> k) || ' of ' || count(*)
          FROM og_data.og_edge, unnest(ARRAY['_id', '_type', '_src', '_dst', 'w', 'f', 'j', 'extra', 'z', 'nope']) k),
       '0 of 70');
-- A node's id is not a relationship's, and the other way round.
SELECT pg_temp.expect('node id as edge',
       (SELECT count(og__edge_json(id, 0)) || ',' || count(og__edge_prop(id, '_type', 0)) FROM og_data.og_node), '0,0');
SELECT pg_temp.expect('edge id as node',
       (SELECT count(og__node_json(id, og_id_type(id), 0))::text FROM og_data.og_edge), '0');
SELECT pg_temp.expect('unlabelled RETURN r = per-row og_edge_json',
       (SELECT count(*) FILTER (WHERE r->'r' IS DISTINCT FROM og_edge_json((r->>'i')::int8)) || ' of ' || count(*)
          FROM og_cypher('tj', 'MATCH ()-[r]->() RETURN r, id(r) AS i') r),
       '0 of 7');
SELECT pg_temp.expect('labelled RETURN r = unlabelled RETURN r',
       pg_temp.rows('MATCH ()-[r:R|S|T]->() RETURN r'), pg_temp.rows('MATCH ()-[r]->() RETURN r'));
SELECT pg_temp.expect('collect, properties, keys, r.f',
       pg_temp.rows('MATCH (a)-[r]->() RETURN a.name AS a, collect(r) AS c, collect(properties(r)) AS p, collect(keys(r)) AS k, collect(r.f) AS f'),
       pg_temp.rows('MATCH (a)-[r:R|S|T]->() RETURN a.name AS a, collect(r) AS c, collect(properties(r)) AS p, collect(keys(r)) AS k, collect(r.f) AS f'));
SELECT pg_temp.expect('float and json values',
       regexp_replace(pg_temp.rows($$MATCH ({name: 'a1'})-[r]->({name: 'b1'}) RETURN r$$), '[0-9]{6,}', 'N', 'g'),
       '{"r": {"f": 2.0, "j": {"k": [1, null]}, "w": 1, "_id": N, "_dst": N, "_src": N, "_type": "R", "extra": "e"}}');
-- Every relationship id, read by the reader: one with a hidden end is NULL
-- through both (og_edge's row-level security), not its value.
CREATE TEMP TABLE eids AS SELECT id FROM og_data.og_edge;
GRANT SELECT ON eids TO og_t53_reader;
SET ROLE og_t53_reader;
SELECT pg_temp.expect('reader: og__edge_json = og_edge_json',
       (SELECT count(*) FILTER (WHERE og__edge_json(id, 0) IS DISTINCT FROM og_edge_json(id)) || ' of ' || count(*)
          || ', null ' || count(*) FILTER (WHERE og__edge_json(id, 0) IS NULL) FROM eids),
       '0 of 7, null 2');
SELECT pg_temp.expect('reader: og__edge_prop = og_edge_json ->',
       (SELECT count(*) FILTER (WHERE og__edge_prop(id, k, 0) IS DISTINCT FROM og_edge_json(id) -> k) || ' of ' || count(*)
          FROM eids, unnest(ARRAY['_id', '_type', '_src', '_dst', 'extra']) k),
       '0 of 35');
SELECT pg_temp.expect('reader: unlabelled RETURN r = labelled', pg_temp.rows('MATCH ()-[r]->() RETURN r'),
       pg_temp.rows('MATCH ()-[r:R|S|T]->() RETURN r'));
SELECT pg_temp.expect('reader: hidden node not walked', pg_temp.rows('MATCH (a)-[r]->(b) RETURN count(r) AS c'), '{"c": 5}');
RESET ROLE;
SELECT pg_temp.sql_has('MATCH ()-[r]->() RETURN r', 'og__edge_json(');
SELECT pg_temp.sql_has('MATCH ()-[r]->() RETURN r.w', 'og__edge_prop(');
SELECT pg_temp.sql_has('MATCH ()-[r]->() WHERE r.w > 0 RETURN count(*)', 'og_edge_json(', false);

\echo '=== 1. the write path reads what it created as the read path does ==='
-- Kept first, compared in a later statement (which sees what the write wrote).
CREATE TEMP TABLE created AS
  SELECT 'one' AS k, r FROM og_cypher('tj', $$CREATE (a:C {name: 'c9', x: 9})-[r:R {w: 9, f: 3.0, more: [1]}]->(b:D {name: 'd9'}) RETURN a, r, b$$) r;
SET og.bulk_write = off;
INSERT INTO created
  SELECT 'per row', r FROM og_cypher('tj', $$UNWIND [1, 2] AS i MATCH (a:A {name: 'c9'}) CREATE (a)-[r:T2 {i: i}]->(b:B {name: 'b' + toString(i), x: i}) RETURN r, b$$) r;
RESET og.bulk_write;
INSERT INTO created
  SELECT 'bulk', r FROM og_cypher('tj', $$UNWIND [1, 2] AS i MATCH (a:A {name: 'c9'}), (d:D {name: 'd9'}) CREATE (a)-[r:R {w: i, f: i * 1.0}]->(d) RETURN r$$) r;
SELECT pg_temp.expect('created = read ' || k,
       string_agg(jsonb_build_object(
         'a', r->'a' IS NULL OR r->'a' = og_node_json((r->'a'->>'_id')::int8),
         'r', r->'r' = og_edge_json((r->'r'->>'_id')::int8),
         'b', r->'b' IS NULL OR r->'b' = og_node_json((r->'b'->>'_id')::int8))::text, ' | '),
       string_agg('{"a": true, "b": true, "r": true}', ' | '))
  FROM created GROUP BY k;
SELECT pg_temp.expect('created rows', string_agg(k, ',' ORDER BY k), 'bulk,bulk,one,per row,per row') FROM created;
SELECT og_cypher('tj', $$MATCH (n) WHERE n.name IN ['c9', 'd9', 'b1x', 'b2'] OR n.x = 1 AND n.name <> 'a1' DETACH DELETE n$$);
SELECT og_cypher('tj', $$MATCH (n {name: 'b1', x: 1}) DETACH DELETE n$$);

\echo '=== 4. kept type names: a type added and renamed between statements ==='
CREATE TEMP TABLE before AS SELECT
  pg_temp.rows('MATCH (n:A) RETURN n._type AS t, labels(n) AS l') AS a,
  pg_temp.rows('MATCH ()-[r]->() RETURN DISTINCT type(r) AS t, r._type AS u') AS b,
  pg_temp.rows('MATCH (n:A) RETURN n._type AS t, n.name AS n') AS c;
SELECT og_create_type('tj', 'E', 'entity', ARRAY['B']);
SELECT og_create_type('tj', 'U', 'relation');
SELECT og_cypher('tj', $$MATCH (a:A {name: 'a1'}) CREATE (a)-[:U]->(:E {name: 'e1', x: 5}) RETURN 1$$);
SELECT pg_temp.expect('new subtype',
       pg_temp.rows($$MATCH (n:A) WHERE n.name = 'e1' RETURN n._type AS t, labels(n) AS l, n.name AS n$$),
       '{"l": ["A", "B", "E"], "n": "e1", "t": "E"}');
SELECT pg_temp.expect('new relationship type',
       (pg_temp.rows($$MATCH (a)-[r]->(e {name: 'e1'}) RETURN type(r) AS t, r._type AS u, r AS v$$) LIKE '{"t": "U", "u": "U", "v": {%"_type": "U"}}')::text, 'true');
-- Renamed in a transaction that rolls back: seen inside it, gone after it.
BEGIN;
SELECT og_schema_apply('tj', '{"kind":"rename_type","type":"B","new_name":"Bx"}') IS NOT NULL AS applied;
SELECT og_schema_apply('tj', '{"kind":"rename_type","type":"S","new_name":"Sx"}') IS NOT NULL AS applied;
SELECT pg_temp.expect('renamed, in its transaction',
       pg_temp.rows($$MATCH (n:A) WHERE n.name = 'b1' MATCH ()-[r]->(m {name: 'd1'}) WHERE r._src = id(n) OR type(r) = 'Sx'
                      RETURN n._type AS t, labels(n) AS l, type(r) AS r, r._type AS u$$),
       '{"l": ["A", "Bx"], "r": "Sx", "t": "Bx", "u": "Sx"}');
ROLLBACK;
SELECT pg_temp.expect('rolled back',
       pg_temp.rows($$MATCH (n:A) WHERE n.name = 'b1' MATCH ()-[r]->(m {name: 'd1'}) WHERE type(r) = 'S'
                      RETURN n._type AS t, labels(n) AS l, type(r) AS r, r._type AS u$$),
       '{"l": ["A", "B"], "r": "S", "t": "B", "u": "S"}');
SELECT pg_temp.expect('unchanged after the rollback', pg_temp.rows('MATCH (n:A) WHERE n.name <> ''e1'' RETURN n._type AS t, n.name AS n'), c)
  FROM before;
-- Renamed for good.
SELECT og_schema_apply('tj', '{"kind":"rename_type","type":"B","new_name":"Bz"}') IS NOT NULL AS applied;
SELECT og_schema_apply('tj', '{"kind":"rename_type","type":"T2","new_name":"T2z"}') IS NOT NULL AS applied;
SELECT pg_temp.expect('renamed',
       (pg_temp.rows($$MATCH (n:A) WHERE n.name IN ['b1', 'e1'] RETURN n._type AS t, labels(n) AS l, n AS v$$) ~ '"_type": "Bz"' AND
        pg_temp.rows($$MATCH (n:A) WHERE n.name IN ['b1', 'e1'] RETURN n._type AS t, labels(n) AS l$$) =
         '{"l": ["A", "Bz", "E"], "t": "E"} | {"l": ["A", "Bz"], "t": "Bz"}')::text, 'true');
SELECT pg_temp.expect('renamed relationship type',
       pg_temp.rows($$MATCH ()-[r:T]->() RETURN type(r) AS t, r._type AS u$$) || ' / ' ||
       pg_temp.rows($$MATCH ()-[r]->() WHERE r._type STARTS WITH 'T' RETURN type(r) AS t, r._type AS u, r.z AS z$$),
       '{"t": "T", "u": "T"} | {"t": "T2z", "u": "T2z"} / {"t": "T", "u": "T", "z": null} | {"t": "T2z", "u": "T2z", "z": 1.5}');

\echo '=== 1. a database whose functions predate og__edge_json ==='
CREATE TEMP TABLE withfn AS SELECT
  pg_temp.rows('MATCH ()-[r]->() RETURN r, r.w AS w, r._type AS t') AS a,
  pg_temp.rows('MATCH (a)-[r]->() WHERE r.w >= 1 RETURN a.name AS a, collect(r) AS c') AS b;
ALTER EXTENSION ontological DROP FUNCTION og__edge_json(int8, int8);
ALTER EXTENSION ontological DROP FUNCTION og__edge_prop(int8, text, int8);
DROP FUNCTION og__edge_json(int8, int8);
DROP FUNCTION og__edge_prop(int8, text, int8);
-- The probe is cached with the compiled SQL: new query texts compile afresh.
SELECT pg_temp.sql_has('MATCH ()-[r2]->() RETURN r2', 'og_edge_json(');
SELECT pg_temp.expect('same answers without the functions', pg_temp.rows('MATCH ()-[r2]->() RETURN r2 AS r, r2.w AS w, r2._type AS t'), a)
  FROM withfn;
SELECT pg_temp.expect('same answers without the functions, collect',
       pg_temp.rows('MATCH (a)-[r2]->() WHERE r2.w >= 1 RETURN a.name AS a, collect(r2) AS c'), b)
  FROM withfn;

\echo OG_TEST_END
