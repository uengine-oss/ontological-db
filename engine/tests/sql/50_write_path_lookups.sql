-- Catalog answers kept for one write statement; the read after a write (D44, 2026-12-14).
--
-- `SET n:Label` / `REMOVE n:Label` asked the catalog three times per row (the
-- node type's graph, the label's type, the subtype test) and a relationship
-- created row by row asked for its type's role players and tested each one
-- (`og_supertypes`, a role query, `og_is_subtype` per role). Both answers
-- depend only on type ids, so they are now kept for the statement — the
-- `n:Label` answers of the write path's evaluator (951b21c) and a set of
-- (relation type, source type, target type) that passed the role check — and
-- forgotten when the statement ends and when a schema change happens inside
-- it (a label set that places a declared type under a new parent).
--
-- `CREATE … WITH n, r MATCH (m {k: r.u}) …` (D42) now sends to SQL only the
-- variables the reading clauses name, gets back only those a later clause
-- names, numbers the rows in SQL rather than in every element, and keeps its
-- compiled SQL like a read query's.
--
-- Checked here: the answers (labels, roles, the read after a write) are what
-- they were; catalog scans per statement do not grow with the rows; a role
-- added and a type placed under a new parent between statements — and the
-- latter inside one — are seen; RLS still decides what a writer reaches.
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
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher('wl', q, p) AS r
$f$;

-- Rows in the order the statement returned them.
CREATE FUNCTION pg_temp.ordered(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY o), '') FROM og_cypher('wl', q, p) WITH ORDINALITY AS t(r, o)
$f$;

-- The error a statement raises ('' if none).
CREATE FUNCTION pg_temp.err(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    PERFORM count(*) FROM og_cypher('wl', q, p);
    RETURN '';
EXCEPTION WHEN others THEN
    RETURN SQLERRM;
END $$;

-- Scans (sequential + index) of a catalog table made by one statement.
CREATE FUNCTION pg_temp.scans(tbl regclass, q text, p jsonb DEFAULT '{}') RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE s0 int8; s1 int8;
BEGIN
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s0 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    PERFORM count(*) FROM og_cypher('wl', q, p);
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s1 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    RETURN s1 - s0;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.rows(text, jsonb), pg_temp.err(text, jsonb) TO PUBLIC;

SELECT og_create_graph('wl');
-- H0 > H1 > H2 > HL; Other beside; XR > XS (XR declared, no rows of its own).
SELECT og_create_type('wl', 'H0', 'entity');
SELECT og_create_type('wl', 'H1', 'entity', ARRAY['H0']);
SELECT og_create_type('wl', 'H2', 'entity', ARRAY['H1']);
SELECT og_create_type('wl', 'HL', 'entity', ARRAY['H2']);
SELECT og_add_property('wl', 'HL', 'h', 'int');
SELECT og_create_type('wl', 'Other', 'entity');
SELECT og_create_type('wl', 'XR', 'entity');
SELECT og_create_type('wl', 'XS', 'entity', ARRAY['XR']);
-- W: from an H1, to an H0. V: no roles.
SELECT og_create_type('wl', 'W', 'relation');
SELECT og_add_role('wl', 'W', 'from', 'H1', 0);
SELECT og_add_role('wl', 'W', 'to', 'H0', 1);
SELECT og_create_type('wl', 'V', 'relation');
SELECT count(*) FROM og_cypher('wl', 'UNWIND range(1, 50) AS i CREATE (:HL {h: i})');
SELECT count(*) FROM og_cypher('wl', 'UNWIND range(1, 3) AS i CREATE (:H1 {h: 100 + i})');
SELECT count(*) FROM og_cypher('wl', 'UNWIND range(1, 3) AS i CREATE (:Other {h: 200 + i})');
SELECT count(*) FROM og_cypher('wl', 'UNWIND range(1, 2) AS i CREATE (:XS {h: 300 + i})');
CREATE TEMP TABLE pairs AS
  SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('a', i, 'b', (i * 7) % 50 + 1) ORDER BY i)) AS p
    FROM generate_series(1, 50) i;

\echo '=== SET / REMOVE n:Label: the same answers ==='
SELECT pg_temp.expect('SET n:H0 on HL', pg_temp.rows('MATCH (n:HL) SET n:H0 RETURN count(*) AS c'), '{"c": 50}');
SELECT pg_temp.expect('SET n:H1:H0 on HL', pg_temp.rows('MATCH (n:HL) SET n:H1:H0 RETURN count(*) AS c'), '{"c": 50}');
SELECT pg_temp.expect('SET n:HL on HL', pg_temp.rows('MATCH (n:HL) SET n:HL RETURN count(*) AS c'), '{"c": 50}');
SELECT pg_temp.expect('REMOVE n:H2 on HL', pg_temp.rows('MATCH (n:HL) REMOVE n:H2 RETURN count(*) AS c'), '{"c": 50}');
SELECT pg_temp.expect('SET n:H0 on HL and H1', pg_temp.rows('MATCH (n:H1) SET n:H0 RETURN count(*) AS c'), '{"c": 53}');
SELECT pg_temp.expect('SET then read',
       pg_temp.rows('MATCH (n:HL) WHERE n.h <= 2 SET n:H0, n.k = n.h * 10 RETURN n.h AS h, n.k AS k, n:H0 AS l'),
       '{"h": 1, "k": 10, "l": true} | {"h": 2, "k": 20, "l": true}');
-- Two types in one statement: HL carries H2, H1 does not — whichever comes first.
SELECT pg_temp.expect('SET n:H2 on HL and H1', (pg_temp.err('MATCH (n:H1) SET n:H2') LIKE 'cannot add label ''H2'' to this node%')::text, 'true');
SELECT pg_temp.expect('SET n:H2 on H1 then HL',
       (pg_temp.err('MATCH (n:H1) WITH n ORDER BY n.h DESC SET n:H2') LIKE 'cannot add label ''H2'' to this node%')::text, 'true');
SELECT pg_temp.expect('SET n:Other on HL', (pg_temp.err('MATCH (n:HL) SET n:Other') LIKE 'cannot add label ''Other''%')::text, 'true');
SELECT pg_temp.expect('SET n:H0:Other on HL', (pg_temp.err('MATCH (n:HL) SET n:H0:Other') LIKE 'cannot add label ''Other''%')::text, 'true');
SELECT pg_temp.expect('SET n:Nope on HL', (pg_temp.err('MATCH (n:HL) SET n:Nope') <> '')::text, 'true');
SELECT pg_temp.expect('SET n:H0 on HL and Other',
       (pg_temp.err('MATCH (n) WHERE n:HL OR n:Other SET n:H0') LIKE 'cannot add label ''H0''%')::text, 'true');

\echo '=== role player types: the same answers ==='
SELECT pg_temp.expect('roles W per row',
       pg_temp.rows('UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = r.a RETURN count(*) AS c, sum(w.k) AS s', p),
       '{"c": 50, "s": 1275}') FROM pairs;
SELECT pg_temp.expect('roles W bulk',
       pg_temp.rows('UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[:W {k: r.b}]->(b) RETURN count(*) AS c', p),
       '{"c": 50}') FROM pairs;
SELECT pg_temp.expect('roles W from H1, per row',
       pg_temp.rows('MATCH (a:H1), (b:HL {h: 1}) CREATE (a)-[w:W]->(b) SET w.k = 1 RETURN count(*) AS c'), '{"c": 53}');
-- After rows that passed, a row with other endpoint types is checked.
SELECT pg_temp.expect('roles W to Other after passing rows',
       pg_temp.err('MATCH (a:HL), (b) WHERE b:HL AND b.h = 1 OR b:Other AND b.h = 201 WITH a, b ORDER BY b.h CREATE (a)-[w:W]->(b) SET w.k = 1'),
       'role ''to'' of relation ''W'' requires a ''H0'', got ''Other''');
SELECT pg_temp.expect('roles W from Other after passing rows',
       pg_temp.err('MATCH (a), (b:HL {h: 1}) WHERE a:HL OR a:Other WITH a, b ORDER BY a.h CREATE (a)-[w:W]->(b) SET w.k = 1'),
       'role ''from'' of relation ''W'' requires a ''H1'', got ''Other''');
SELECT pg_temp.expect('roles W bulk to Other',
       pg_temp.err('MATCH (a:HL), (b:Other {h: 201}) CREATE (a)-[:W]->(b)'),
       'role ''to'' of relation ''W'' requires a ''H0'', got ''Other''');
SELECT pg_temp.expect('no roles V', pg_temp.rows('MATCH (a:Other), (b:HL {h: 1}) CREATE (a)-[v:V]->(b) SET v.k = 1 RETURN count(*) AS c'), '{"c": 3}');

\echo '=== catalog scans per statement do not grow with the rows ==='
SELECT pg_temp.expect('og_catalog.type scans, SET n:H0 on 50 rows (fin3: 100)',
       (pg_temp.scans('og_catalog.type', 'MATCH (n:HL) SET n:H0') <= 10)::text, 'true');
SELECT pg_temp.expect('og_catalog.type scans, SET n:H0:H1 on 53 rows of two types',
       (pg_temp.scans('og_catalog.type', 'MATCH (n:H1) SET n:H0:H1') <= 15)::text, 'true');
SELECT pg_temp.expect('og_catalog.role scans, 50 edges row by row (fin3: 50)',
       pg_temp.scans('og_catalog.role', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) CREATE (a)-[w:W]->(b) SET w.k = 1', p)::text, '1')
  FROM pairs;
SELECT pg_temp.expect('og_catalog.role scans, 53 edges of two source types',
       pg_temp.scans('og_catalog.role', 'MATCH (a:H1), (b:HL {h: 1}) CREATE (a)-[w:W]->(b) SET w.k = 1')::text, '2');
-- Outside a Cypher write statement nothing is kept: og_create_edge checks
-- on every call.
DO $$
DECLARE s0 int8; s1 int8; ids int8[]; b int8;
BEGIN
    SELECT array_agg((r->>'a')::int8) INTO ids FROM og_cypher('wl', 'MATCH (a:HL) WHERE a.h <= 5 RETURN id(a) AS a') r;
    SELECT (r->>'b')::int8 INTO b FROM og_cypher('wl', 'MATCH (b:HL {h: 1}) RETURN id(b) AS b') r;
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s0 FROM pg_stat_xact_user_tables WHERE relid = 'og_catalog.role'::regclass;
    PERFORM og_create_edge('wl', 'W', x, b) FROM unnest(ids) x;
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s1 FROM pg_stat_xact_user_tables WHERE relid = 'og_catalog.role'::regclass;
    PERFORM pg_temp.expect('og_catalog.role scans, og_create_edge per call', (s1 - s0)::text, '5');
END $$;

\echo '=== a role added between statements is seen ==='
DO $$
DECLARE a int8; h1 int8; e text;
BEGIN
    PERFORM pg_temp.expect('before the new role', pg_temp.rows('MATCH (a:H1 {h: 101}), (b:HL {h: 2}) CREATE (a)-[w:W]->(b) SET w.k = 2 RETURN count(*) AS c'), '{"c": 1}');
    -- The source must now also be an H2: an H1 no longer qualifies, an HL does.
    PERFORM og_add_role('wl', 'W', 'from2', 'H2', 0);
    e := pg_temp.err('MATCH (a:H1 {h: 101}), (b:HL {h: 2}) CREATE (a)-[w:W]->(b) SET w.k = 3');
    PERFORM pg_temp.expect('after the new role, per row', e, 'role ''from2'' of relation ''W'' requires a ''H2'', got ''H1''');
    e := pg_temp.err('MATCH (a:H1), (b:HL {h: 2}) CREATE (a)-[:W]->(b)');
    PERFORM pg_temp.expect('after the new role, bulk', e, 'role ''from2'' of relation ''W'' requires a ''H2'', got ''H1''');
    SELECT (r->>'i')::int8 INTO h1 FROM og_cypher('wl', 'MATCH (a:H1 {h: 101}) RETURN id(a) AS i') r;
    SELECT (r->>'i')::int8 INTO a FROM og_cypher('wl', 'MATCH (a:HL {h: 2}) RETURN id(a) AS i') r;
    BEGIN
        PERFORM og_create_edge('wl', 'W', h1, a);
        RAISE EXCEPTION 'og_create_edge from an H1 passed after the new role';
    EXCEPTION WHEN others THEN
        IF SQLERRM NOT LIKE 'role ''from2''%' THEN RAISE; END IF;
    END;
    PERFORM pg_temp.expect('HL still qualifies', pg_temp.rows('MATCH (a:HL {h: 3}), (b:HL {h: 2}) CREATE (a)-[w:W]->(b) SET w.k = 4 RETURN count(*) AS c'), '{"c": 1}');
END $$;

\echo '=== a type placed under a new parent: seen in the statement that places it, and after ==='
-- XR has no rows of its own and no parent: `CREATE (:XP:XR)` places it under
-- a new XP, inside the statement. XS (under XR) is then an XP. The first row
-- asked before, the second after; fin3 kept the first answer for the statement.
SELECT pg_temp.expect('placed inside the statement',
       pg_temp.ordered('MATCH (n:XS) WITH n ORDER BY n.h SET n.v = 1 WITH n, n:XP AS before CREATE (:XP:XR) WITH n, before RETURN n.h AS h, before, n:XP AS after'),
       '{"h": 301, "after": true, "before": false} | {"h": 302, "after": true, "before": true}');
SELECT pg_temp.expect('SET n:XP after placing', pg_temp.rows('MATCH (n:XS) SET n:XP RETURN count(*) AS c'), '{"c": 2}');
DO $$
BEGIN
    PERFORM pg_temp.expect('SET n:XR before the rename', pg_temp.rows('MATCH (n:XS) SET n:XR RETURN count(*) AS c'), '{"c": 2}');
    PERFORM count(*) FROM og_cypher('wl', 'MATCH (n:XR) REMOVE n:XR SET n:XR2');
    PERFORM pg_temp.expect('SET n:XR after the rename', (pg_temp.err('MATCH (n:XS) SET n:XR') LIKE 'cannot add label ''XR''%')::text, 'true');
    PERFORM pg_temp.expect('SET n:XR2 after the rename', pg_temp.rows('MATCH (n:XS) SET n:XR2 RETURN count(*) AS c'), '{"c": 2}');
END $$;

\echo '=== the read after a write: the same answers ==='
SELECT og_create_type('wl', 'P', 'entity');
SELECT og_add_property('wl', 'P', 'p', 'int');
SELECT count(*) FROM og_cypher('wl', 'UNWIND range(1, 20) AS i CREATE (:P {p: i, name: "p" + toString(i)})');
CREATE TEMP TABLE imp AS
  SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('id', i, 'u', (i * 7) % 23 + 1) ORDER BY i)) AS p
    FROM generate_series(1, 30) i;
-- What the import should give: (t, p) for every u that names a P (u <= 20).
CREATE TEMP TABLE want AS
  SELECT string_agg(format('{"p": %s, "t": %s}', (i * 7) % 23 + 1, i), ' | ' ORDER BY i) AS w
    FROM generate_series(1, 30) i WHERE (i * 7) % 23 + 1 <= 20;
SELECT pg_temp.expect('import, rows in order',
       pg_temp.ordered('UNWIND $rows AS r CREATE (n:T {t: r.id}) WITH n, r MATCH (m:P {p: r.u}) CREATE (n)-[:R]->(m) RETURN n.t AS t, m.p AS p', imp.p), want.w)
  FROM imp, want;
SELECT pg_temp.expect('import, stored',
       pg_temp.rows('MATCH (n:T)-[:R]->(m:P) RETURN count(*) AS c, sum(n.t * 100 + m.p) AS s'),
       (SELECT format('{"c": %s, "s": %s}', count(*), sum(i * 100 + (i * 7) % 23 + 1)) FROM generate_series(1, 30) i WHERE (i * 7) % 23 + 1 <= 20));
-- The same clauses with a different tail: `m` is read in full now, `r` is named.
SELECT pg_temp.expect('same read, m and r read after',
       pg_temp.ordered('UNWIND $rows AS r CREATE (n:T {t: r.id}) WITH n, r MATCH (m:P {p: r.u}) WHERE r.id <= 3 RETURN r.id AS i, m.name AS name, n.t AS t', imp.p),
       '{"i": 1, "t": 1, "name": "p8"} | {"i": 2, "t": 2, "name": "p15"}')
  FROM imp;
-- More rows out than in, and none: the passed-on `n` goes with each.
SELECT pg_temp.expect('a row per match',
       pg_temp.ordered('UNWIND [3, 1] AS x CREATE (n:T {t: 1000 + x}) WITH n, x MATCH (m:P) WHERE m.p <= x RETURN n.t AS t, m.p AS p ORDER BY t, p'),
       '{"p": 1, "t": 1001} | {"p": 1, "t": 1003} | {"p": 2, "t": 1003} | {"p": 3, "t": 1003}');
SELECT pg_temp.expect('OPTIONAL MATCH, a passed-on node',
       pg_temp.ordered('UNWIND [2, 99] AS x CREATE (n:T {t: 2000 + x, s: "s"}) WITH n, x OPTIONAL MATCH (m:P {p: x}) RETURN n.t AS t, n.s AS s, m.p AS p'),
       '{"p": 2, "s": "s", "t": 2002} | {"p": null, "s": "s", "t": 2099}');
SELECT pg_temp.expect('passed-on node returned whole',
       regexp_replace(pg_temp.rows('CREATE (n:T {t: 3000, s: "w"}) WITH n MATCH (m:P {p: 4}) RETURN n, m.p AS p'), '"_id": [0-9]+', '"_id": 0', 'g'),
       '{"n": {"s": "w", "t": 3000, "_id": 0, "_type": "T"}, "p": 4}');
SELECT pg_temp.expect('UNWIND after a write, then a passed-on variable',
       pg_temp.rows('CREATE (n:T {t: 4000}) WITH n UNWIND [2, 1] AS y MATCH (m:P {p: y}) RETURN n.t AS t, y, m.name AS name'),
       '{"t": 4000, "y": 1, "name": "p1"} | {"t": 4000, "y": 2, "name": "p2"}');
SELECT pg_temp.expect('WITH among the reading clauses',
       pg_temp.ordered('CREATE (n:T {t: 5000}) WITH n MATCH (m:P) WITH n, m ORDER BY m.p DESC LIMIT 2 RETURN n.t AS t, m.p AS p'),
       '{"p": 20, "t": 5000} | {"p": 19, "t": 5000}');
-- A schema change between two runs of one statement (a new property, promoted
-- to a column) is seen by the kept SQL.
SELECT pg_temp.expect('kept SQL, before the new property',
       pg_temp.rows('CREATE (n:T {t: 6000}) WITH n MATCH (m:P {p: 5}) RETURN m.z AS z, n.t AS t'), '{"t": 6000, "z": null}');
SELECT count(*) FROM og_cypher('wl', 'MATCH (m:P {p: 5}) SET m.z = 55');
SELECT pg_temp.expect('kept SQL, after the new property',
       pg_temp.rows('CREATE (n:T {t: 6000}) WITH n MATCH (m:P {p: 5}) RETURN m.z AS z, n.t AS t'), '{"t": 6000, "z": 55}');

\echo '=== row-level security: what a writer reaches ==='
SELECT og_enable_rls('wl', 'HL', $$p_h % 10 <> 0$$);
SELECT og_enable_rls('wl', 'P', $$p_p % 5 <> 0$$);
SELECT count(*) FROM og_cypher('wl', 'CREATE (:Seed {name: "seed"})');
DROP ROLE IF EXISTS og_t50_writer;
CREATE ROLE og_t50_writer;
SELECT og_grant('og_t50_writer', 'write', 'wl');
-- Every HL id, the hidden ones too, as a parameter.
CREATE TEMP TABLE hl_ids AS SELECT jsonb_build_object('ns', jsonb_agg(jsonb_build_object('_id', (r->>'i')::bigint))) AS p
  FROM og_cypher('wl', 'MATCH (n:HL) RETURN id(n) AS i') r;
GRANT SELECT ON hl_ids TO og_t50_writer;
SET ROLE og_t50_writer;
SELECT pg_temp.expect('writer SET n:H0 reaches the visible', pg_temp.rows('MATCH (n:HL) SET n:H0 RETURN count(*) AS c'), '{"c": 45}');
SELECT pg_temp.expect('writer SET n:H0 on carried ids',
       pg_temp.rows('UNWIND $ns AS x MATCH (n) WHERE id(n) = x._id SET n:H0 RETURN count(*) AS c', p), '{"c": 45}')
  FROM hl_ids;
SELECT pg_temp.expect('writer SET n:Other on a hidden node only', pg_temp.rows('MATCH (n:HL) WHERE n.h = 10 SET n:Other RETURN count(*) AS c'), '{"c": 0}');
-- The read after a write: the visible P only; the carried variable as it was.
SELECT pg_temp.expect('writer read after a write',
       pg_temp.rows('MATCH (q:Seed) SET q.t = 1 WITH q UNWIND [4, 5, 6] AS x MATCH (m:P {p: x}) RETURN q.name AS q, m.p AS p'),
       '{"p": 4, "q": "seed"} | {"p": 6, "q": "seed"}');
SELECT pg_temp.expect('writer read after a write, hidden ids passed on',
       pg_temp.rows('MATCH (q:Seed) SET q.t = 2 WITH q UNWIND $ns AS x MATCH (n:HL) WHERE id(n) = x._id RETURN count(*) AS c', p), '{"c": 45}')
  FROM hl_ids;
SELECT pg_temp.expect('writer re-match of a passed-on id',
       pg_temp.rows('UNWIND $ns AS x MATCH (q:Seed) SET q.t = 3 WITH x, q MATCH (n:H0) WHERE id(n) = x._id RETURN count(*) AS c', p), '{"c": 45}')
  FROM hl_ids;
RESET ROLE;
DROP OWNED BY og_t50_writer;
DROP ROLE og_t50_writer;

\echo OG_TEST_END
