-- The per-row cost of property SET and of row-by-row creation (D45, 2026-12-15).
--
-- Each row a write statement wrote asked the catalog for the type's table,
-- kind, virtual source and property columns and for the role's column
-- privileges, and ran every statement — those lookups, the UPDATE or INSERT,
-- the adjacency append — through a fresh parse and plan. Row-by-row creation
-- also updated the type's `og_id_alloc` row once per id, a chain of row
-- versions every later allocation of the statement walked.
--
-- Now the catalog answers are kept for the statement (forgotten at its end and
-- at every schema change it makes, like the role and label answers of D44),
-- the statements run through kept plans, and the ids after a type's first
-- allocation in a statement come from memory (the first one locks the
-- counter row until the transaction ends) and are written back once.
--
-- Checked here: the answers are what they were, on both paths; catalog
-- lookups and counter writes per statement do not grow with the rows; a
-- property added or promoted (int -> float), a type added under a hierarchy
-- and a role declared — between statements and, where Cypher can, inside one —
-- are seen; ids stay consecutive and unique across bulk and per-row creation
-- and failed statements; row-level security still decides what a writer
-- reaches, also when a kept plan was made under another role.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher('ps', q, p) AS r
$f$;

-- The error a statement raises ('' if none).
CREATE FUNCTION pg_temp.err(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    PERFORM count(*) FROM og_cypher('ps', q, p);
    RETURN '';
EXCEPTION WHEN others THEN
    RETURN SQLERRM;
END $$;

-- Scans (sequential + index) of a table made by one statement.
CREATE FUNCTION pg_temp.scans(tbl regclass, q text, p jsonb DEFAULT '{}') RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE s0 int8; s1 int8;
BEGIN
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s0 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    PERFORM count(*) FROM og_cypher('ps', q, p);
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s1 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    RETURN s1 - s0;
END $$;

-- Row writes (inserts + updates) to a table made by one statement.
CREATE FUNCTION pg_temp.writes(tbl regclass, q text, p jsonb DEFAULT '{}') RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE s0 int8; s1 int8;
BEGIN
    SELECT n_tup_ins + n_tup_upd INTO s0 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    PERFORM count(*) FROM og_cypher('ps', q, p);
    SELECT n_tup_ins + n_tup_upd INTO s1 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    RETURN s1 - s0;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.rows(text, jsonb), pg_temp.err(text, jsonb) TO PUBLIC;

SELECT og_create_graph('ps');
-- H0 > H1 > HL; Other beside. W: from an H1, to an H0. V: no roles.
SELECT og_create_type('ps', 'H0', 'entity');
SELECT og_create_type('ps', 'H1', 'entity', ARRAY['H0']);
SELECT og_create_type('ps', 'HL', 'entity', ARRAY['H1']);
SELECT og_add_property('ps', 'HL', 'h', 'int');
SELECT og_create_type('ps', 'Other', 'entity');
SELECT og_create_type('ps', 'W', 'relation');
SELECT og_add_role('ps', 'W', 'from', 'H1', 0);
SELECT og_add_role('ps', 'W', 'to', 'H0', 1);
SELECT og_create_type('ps', 'V', 'relation');
SELECT og_create_type('ps', 'T', 'entity');
SELECT og_add_property('ps', 'T', 'i', 'int');
SELECT og_add_property('ps', 'T', 'a', 'int');
SELECT count(*) FROM og_cypher('ps', 'UNWIND range(1, 60) AS i CREATE (:HL {h: i})');
SELECT count(*) FROM og_cypher('ps', 'UNWIND range(1, 60) AS i CREATE (:T {i: i, a: i})');
SELECT count(*) FROM og_cypher('ps', 'UNWIND range(1, 3) AS i CREATE (:Other {h: 200 + i})');
CREATE TEMP TABLE pairs AS
  SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('a', i, 'b', (i * 7) % 60 + 1) ORDER BY i)) AS p
    FROM generate_series(1, 60) i;

\echo '=== SET: the same answers, on the write path and the read path ==='
SELECT pg_temp.expect('SET RETURN (write path)',
       pg_temp.rows('MATCH (n:T) WHERE n.i <= 3 SET n.a = n.i * 10, n.s = "s" + toString(n.i) RETURN n.i AS i, n.a AS a, n.s AS s'),
       '{"a": 10, "i": 1, "s": "s1"} | {"a": 20, "i": 2, "s": "s2"} | {"a": 30, "i": 3, "s": "s3"}');
SELECT pg_temp.expect('SET, read back (read path)',
       pg_temp.rows('MATCH (n:T) WHERE n.i <= 3 RETURN n.i AS i, n.a AS a, n.s AS s'),
       '{"a": 10, "i": 1, "s": "s1"} | {"a": 20, "i": 2, "s": "s2"} | {"a": 30, "i": 3, "s": "s3"}');
SELECT pg_temp.expect('SET += map over every row',
       pg_temp.rows('MATCH (n:T) SET n += {a: n.i + 1, e: n.i} RETURN count(*) AS c, sum(n.a) AS a, sum(n.e) AS e'),
       '{"a": 1890, "c": 60, "e": 1830}');
SELECT pg_temp.expect('SET += map, read path',
       pg_temp.rows('MATCH (n:T) RETURN count(*) AS c, sum(n.a) AS a, sum(n.e) AS e'), '{"a": 1890, "c": 60, "e": 1830}');
SELECT pg_temp.expect('SET = map replaces',
       pg_temp.rows('MATCH (n:T {i: 4}) SET n = {i: 4, a: 44} RETURN n.a AS a, n.e AS e, n.s AS s'), '{"a": 44, "e": null, "s": null}');
SELECT pg_temp.expect('SET = map, read path',
       pg_temp.rows('MATCH (n:T {i: 4}) RETURN n.a AS a, n.e AS e, n.s AS s'), '{"a": 44, "e": null, "s": null}');
-- properties-set counts every assignment, as before
SELECT count(*) FROM og_cypher('ps', 'MATCH (n:T) SET n.a = n.i, n.e = 0');
SELECT pg_temp.expect('properties-set', (og_cypher_stats() ->> 'properties-set'), '120');

\echo '=== catalog lookups and counter writes per statement do not grow with the rows ==='
-- the same statement over 10 rows and over 60: the same number of scans
SELECT pg_temp.expect('og_catalog.property scans, SET on 10 rows vs 60 (fin4: 12 vs 62)',
       pg_temp.scans('og_catalog.property', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1') || ' vs ' ||
       pg_temp.scans('og_catalog.property', 'MATCH (n:T) SET n.a = n.a + 1'),
       pg_temp.scans('og_catalog.property', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1') || ' vs ' ||
       pg_temp.scans('og_catalog.property', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1'));
SELECT pg_temp.expect('og_catalog.type scans, SET on 10 rows vs 60 (fin4: 13 vs 63)',
       pg_temp.scans('og_catalog.type', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1') || ' vs ' ||
       pg_temp.scans('og_catalog.type', 'MATCH (n:T) SET n.a = n.a + 1'),
       pg_temp.scans('og_catalog.type', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1') || ' vs ' ||
       pg_temp.scans('og_catalog.type', 'MATCH (n:T) WHERE n.i <= 10 SET n.a = n.a + 1'));
-- edges created and SET row by row; the first statement adds W.k
SELECT count(*) FROM og_cypher('ps', 'MATCH (a:HL {h: 1}), (b:HL {h: 2}) CREATE (a)-[w:W]->(b) SET w.k = 0');
SELECT count(*) FROM og_cypher('ps', 'MATCH (a:HL {h: 1})-[w:W]->(b:HL {h: 2}) DELETE w');
CREATE TEMP TABLE pairs10 AS
  SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('a', i, 'b', (i * 7) % 60 + 1) ORDER BY i)) AS p
    FROM generate_series(1, 10) i;
SELECT pg_temp.expect('og_catalog.type scans, 10 edges vs 60 row by row (fin4: 57 vs 307)',
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a', p) FROM pairs10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a', p) FROM pairs),
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a', p) FROM pairs10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a', p) FROM pairs10));
-- start again for the stored-answer checks below
SELECT count(*) FROM og_cypher('ps', 'MATCH (a:HL)-[w:W]->(b:HL) DELETE w');
SELECT (SELECT count(*) FROM og_cypher('ps', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a', p)) FROM pairs;
SELECT pg_temp.expect('og_id_alloc row writes, 60 edges row by row (fin4: 60)',
       pg_temp.writes('og_data.og_id_alloc', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:V]->(b) SET w.k = r.a', p)::text, '2')
  FROM pairs;
SELECT pg_temp.expect('og_id_alloc row writes, 60 nodes row by row, bulk off (fin4: 60)',
       (SELECT pg_temp.writes('og_data.og_id_alloc', 'UNWIND range(1, 60) AS i CREATE (:T {i: 1000 + i})') FROM set_config('og.bulk_write', 'off', false))::text, '2');
RESET og.bulk_write;
SELECT pg_temp.expect('edges row by row, stored',
       pg_temp.rows('MATCH (a:HL)-[w:W]->(b:HL) RETURN count(*) AS c, sum(a.h * 100 + b.h) AS s, sum(w.k) AS k'),
       (SELECT format('{"c": 60, "k": 1830, "s": %s}', sum(i * 100 + (i * 7) % 60 + 1)) FROM generate_series(1, 60) i));
SELECT pg_temp.expect('edges row by row, both directions',
       pg_temp.rows('MATCH (b:HL)<-[w:V]-(a:HL) RETURN count(*) AS c, sum(a.h * 100 + b.h) AS s, sum(w.k) AS k'),
       (SELECT format('{"c": 60, "k": 1830, "s": %s}', sum(i * 100 + (i * 7) % 60 + 1)) FROM generate_series(1, 60) i));
SELECT pg_temp.expect('nodes row by row, stored', pg_temp.rows('MATCH (n:T) WHERE n.i > 1000 RETURN count(*) AS c, sum(n.i) AS s'),
       '{"c": 60, "s": 61830}');

\echo '=== ids: consecutive, unique, continued across statements and failures ==='
DO $$
DECLARE a int8[]; b int8[]; c int8; e text;
BEGIN
    -- bulk (the first CREATE) then row by row (the second, after an ORDER BY), one type
    SELECT array_agg((r->>'a')::int8 ORDER BY (r->>'a')::int8), array_agg((r->>'b')::int8 ORDER BY (r->>'b')::int8) INTO a, b
      FROM og_cypher('ps', 'UNWIND range(1, 3) AS i CREATE (x:Other {h: 300 + i}) WITH x ORDER BY x.h
                            CREATE (y:Other {h: x.h + 10}) SET y.z = 1 RETURN id(x) AS a, id(y) AS b') r;
    PERFORM pg_temp.expect('bulk then per row, consecutive', (b[1] = a[3] + 1 AND b[3] = b[1] + 2 AND a[3] = a[1] + 2)::text, 'true');
    SELECT (r->>'c')::int8 INTO c FROM og_cypher('ps', 'CREATE (x:Other {h: 400}) RETURN id(x) AS c') r;
    PERFORM pg_temp.expect('next statement continues', (c = b[3] + 1)::text, 'true');
    -- from SQL in the same transaction: the counter was written back
    c := og_create_node('ps', 'Other', '{"h": 401}');
    PERFORM pg_temp.expect('og_create_node continues', (c = b[3] + 2)::text, 'true');
    -- a statement that fails after some rows: its ids are rolled back with it
    e := pg_temp.err('UNWIND [1, 2, "x"] AS v CREATE (o:Other {h: 500}) SET o.h = v');
    PERFORM pg_temp.expect('failing statement', (e LIKE 'OG_TYPE_MISMATCH%')::text, 'true');
    SELECT (r->>'c')::int8 INTO c FROM og_cypher('ps', 'CREATE (x:Other {h: 402}) RETURN id(x) AS c') r;
    PERFORM pg_temp.expect('after the failure', (c = b[3] + 3)::text, 'true');
END $$;
SELECT pg_temp.expect('no duplicate ids', pg_temp.rows('MATCH (n) RETURN count(*) = count(DISTINCT id(n)) AS ok'), '{"ok": true}');
SELECT pg_temp.expect('og_node agrees', (SELECT count(*) = count(DISTINCT id) FROM og_data.og_node)::text, 'true');
SELECT pg_temp.expect('integrity', (SELECT count(*) FROM og_check_integrity())::text, '0');

\echo '=== a property added or promoted is seen ==='
-- inside one statement: the first row adds x as an integer column, the
-- second promotes it to float
SELECT pg_temp.expect('add then promote, write path',
       pg_temp.rows('MATCH (n:T) WHERE n.i <= 3 WITH n ORDER BY n.i SET n.x = CASE WHEN n.i = 1 THEN 1 ELSE n.i + 0.5 END RETURN n.i AS i, n.x AS x'),
       '{"i": 1, "x": 1} | {"i": 2, "x": 2.5} | {"i": 3, "x": 3.5}');
SELECT pg_temp.expect('add then promote, read path',
       pg_temp.rows('MATCH (n:T) WHERE n.i <= 3 RETURN n.i AS i, n.x AS x'),
       '{"i": 1, "x": 1.0} | {"i": 2, "x": 2.5} | {"i": 3, "x": 3.5}');
SELECT pg_temp.expect('x is float8', (SELECT data_type FROM og_catalog.property p JOIN og_catalog.type t USING (type_id)
                                       WHERE t.name = 'T' AND p.name = 'x' AND t.graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'ps')), 'float8');
-- between statements: an integer column, written row by row (its UPDATE kept),
-- then promoted by the next statement, then written with an integer again
SELECT count(*) FROM og_cypher('ps', 'MATCH (n:T) WHERE n.i <= 3 SET n.y = n.i');
SELECT count(*) FROM og_cypher('ps', 'MATCH (n:T) WHERE n.i = 2 SET n.y = 2.25');
SELECT pg_temp.expect('promoted between statements', pg_temp.rows('MATCH (n:T) WHERE n.i <= 3 RETURN n.i AS i, n.y AS y'),
       '{"i": 1, "y": 1.0} | {"i": 2, "y": 2.25} | {"i": 3, "y": 3.0}');
SELECT pg_temp.expect('an integer after the promotion',
       pg_temp.rows('MATCH (n:T) WHERE n.i = 3 SET n.y = 7 RETURN n.y AS y'), '{"y": 7}');
SELECT pg_temp.expect('an integer after the promotion, read path',
       pg_temp.rows('MATCH (n:T) WHERE n.i = 3 RETURN n.y AS y'), '{"y": 7.0}');
-- a property declared between two statements: the next write puts it in
-- its column, not in __ext
SELECT count(*) FROM og_cypher('ps', 'MATCH (n:T) WHERE n.i <= 2 SET n.d = "before"');
SELECT og_add_property('ps', 'T', 'q', 'string');
SELECT count(*) FROM og_cypher('ps', 'MATCH (n:T) WHERE n.i <= 2 SET n.q = "col"');
DO $$
DECLARE tbl text; col text; n int8;
BEGIN
    SELECT t.storage_table, p.column_name INTO tbl, col FROM og_catalog.property p JOIN og_catalog.type t USING (type_id)
     WHERE t.name = 'T' AND p.name = 'q' AND t.graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'ps');
    EXECUTE format('SELECT count(*) FROM %s WHERE %I = %L AND NOT coalesce(__ext ? %L, false)', tbl, col, 'col', 'q') INTO n;
    PERFORM pg_temp.expect('declared property written to its column', n::text, '2');
END $$;
SELECT pg_temp.expect('declared property, read path', pg_temp.rows('MATCH (n:T) WHERE n.i <= 2 RETURN n.q AS q, n.d AS d'),
       '{"d": "before", "q": "col"} | {"d": "before", "q": "col"}');
-- a new property on a relation type, row by row
SELECT pg_temp.expect('new edge property row by row',
       pg_temp.rows('MATCH (a:HL {h: 1})-[w:W]->(b) SET w.f = 0.5, w.g = a.h RETURN w.f AS f, w.g AS g'), '{"f": 0.5, "g": 1}');

\echo '=== a type added under a hierarchy, inside the statement and after ==='
SELECT pg_temp.expect('new label under H1, row by row, with a role check',
       pg_temp.rows('UNWIND range(1, 3) AS i CREATE (a:H1:HNew {k: i}) WITH a MATCH (b:HL {h: 1}) CREATE (a)-[w:W]->(b) SET w.k = a.k RETURN count(*) AS c, sum(w.k) AS s'),
       '{"c": 3, "s": 6}');
SELECT pg_temp.expect('HNew is an H1', pg_temp.rows('MATCH (n:H1) WHERE n.k IS NOT NULL RETURN count(*) AS c, labels(n) AS l'), '{"c": 3, "l": ["H0", "H1", "HNew"]}');
SELECT pg_temp.expect('HNew edges, read path', pg_temp.rows('MATCH (a:HNew)-[w:W]->(b:HL) RETURN count(*) AS c, sum(w.k) AS s'), '{"c": 3, "s": 6}');
-- a type that is not an H1 is refused by the role, also after rows that passed
SELECT pg_temp.expect('role refuses Other after passing rows',
       pg_temp.err('MATCH (a), (b:HL {h: 1}) WHERE a:HL AND a.h <= 2 OR a:Other AND a.h = 201 WITH a, b ORDER BY a.h CREATE (a)-[w:W]->(b) SET w.k = 1'),
       'role ''from'' of relation ''W'' requires a ''H1'', got ''Other''');

\echo '=== a role declared between statements is seen ==='
SELECT pg_temp.expect('V from Other, before the role',
       pg_temp.rows('MATCH (a:Other {h: 201}), (b:HL {h: 1}) CREATE (a)-[v:V]->(b) SET v.k = 1 RETURN count(*) AS c'), '{"c": 1}');
SELECT og_add_role('ps', 'V', 'from', 'H1', 0);
SELECT pg_temp.expect('V from Other, after the role, row by row',
       pg_temp.err('MATCH (a:Other {h: 201}), (b:HL {h: 1}) CREATE (a)-[v:V]->(b) SET v.k = 1'),
       'role ''from'' of relation ''V'' requires a ''H1'', got ''Other''');
SELECT pg_temp.expect('V from Other, after the role, bulk off',
       (SELECT pg_temp.err('MATCH (a:Other), (b:HL {h: 1}) CREATE (a)-[:V]->(b)') FROM set_config('og.bulk_write', 'off', false)),
       'role ''from'' of relation ''V'' requires a ''H1'', got ''Other''');
RESET og.bulk_write;
SELECT pg_temp.expect('V from HL still passes',
       pg_temp.rows('MATCH (a:HL {h: 2}), (b:HL {h: 1}) CREATE (a)-[v:V]->(b) SET v.k = 1 RETURN count(*) AS c'), '{"c": 1}');

\echo '=== row-level security: what a writer reaches ==='
SELECT og_enable_rls('ps', 'T', $$p_i % 10 <> 0$$);
DROP ROLE IF EXISTS og_t52_writer;
CREATE ROLE og_t52_writer;
SELECT og_grant('og_t52_writer', 'write', 'ps');
CREATE TEMP TABLE t_ids AS SELECT jsonb_build_object('ids', jsonb_agg((r->>'i')::bigint)) AS p
  FROM og_cypher('ps', 'MATCH (n:T) WHERE n.i <= 60 RETURN id(n) AS i') r;
GRANT SELECT ON t_ids TO og_t52_writer;
-- the owner writes first: the UPDATE's plan is kept under the owner's role
SELECT pg_temp.expect('owner SET reaches every row', pg_temp.rows('MATCH (n:T) WHERE n.i <= 60 SET n.a = 0 RETURN count(*) AS c'), '{"c": 60}');
SET ROLE og_t52_writer;
SELECT pg_temp.expect('writer SET reaches the visible', pg_temp.rows('MATCH (n:T) WHERE n.i <= 60 SET n.a = 1 RETURN count(*) AS c'), '{"c": 54}');
SELECT pg_temp.expect('writer SET on every id, hidden ones too',
       pg_temp.rows('MATCH (n) WHERE id(n) IN $ids SET n.a = 2 RETURN count(*) AS c', p), '{"c": 54}') FROM t_ids;
SELECT pg_temp.expect('writer SET on hidden nodes only',
       pg_temp.rows('MATCH (n) WHERE id(n) IN $ids AND n.i % 10 = 0 SET n.a = 3 RETURN count(*) AS c', p), '{"c": 0}') FROM t_ids;
SELECT pg_temp.expect('writer SET n += on carried ids',
       pg_temp.rows('UNWIND $ids AS x MATCH (n:T) WHERE id(n) = x SET n += {a: 4} RETURN count(*) AS c', p), '{"c": 54}') FROM t_ids;
RESET ROLE;
SELECT pg_temp.expect('hidden rows untouched by the writer',
       pg_temp.rows('MATCH (n:T) WHERE n.i <= 60 RETURN n.i % 10 = 0 AS hidden, collect(DISTINCT n.a) AS a'),
       '{"a": [0], "hidden": true} | {"a": [4], "hidden": false}');
-- and the owner again, after the writer's plans
SELECT pg_temp.expect('owner SET after the writer', pg_temp.rows('MATCH (n:T) WHERE n.i <= 60 SET n.a = 5 RETURN count(*) AS c'), '{"c": 60}');
DROP OWNED BY og_t52_writer;
DROP ROLE og_t52_writer;

\echo OG_TEST_END
