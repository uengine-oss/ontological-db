-- Labels on different chains in writes, property access on values that are
-- not maps, untyped relationship reads (D48, 2026-12-16).
-- Each section says what 24ce8ad did and what is pinned now.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The rows in their order, or 'ERR <sqlstate> <message>'.
CREATE FUNCTION pg_temp.q(g text, q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text; st text; msg text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher(g, q, params) x;
    EXCEPTION WHEN others THEN
        GET STACKED DIAGNOSTICS st = RETURNED_SQLSTATE, msg = MESSAGE_TEXT;
        r := 'ERR ' || st || ' ' || msg;
    END;
    RETURN r;
END $$;

-- `<m> <rd>` three ways: read; after a write clause (the write path's
-- evaluator); after a write and a read clause (compiled SQL again).
-- `m` is a MATCH binding one variable `v`.
CREATE FUNCTION pg_temp.both(g text, m text, v text, what text, rd text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q(g, m || ' ' || rd, params), want);
    PERFORM pg_temp.expect(what || ' (write)',
        pg_temp.q(g, format('%s SET %s.seen = 1 WITH %s %s', m, v, v, rd), params), want);
    PERFORM pg_temp.expect(what || ' (write, read)',
        pg_temp.q(g, format('%s SET %s.seen = 2 WITH %s MATCH (y) WHERE id(y) = id(%s) WITH %s %s', m, v, v, v, v, rd), params), want);
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.q(text, text, jsonb) TO PUBLIC;

-- ===========================================================================
-- 1. CREATE / MERGE with labels on different chains.
--    Before: `CREATE (:A:D)` and `MERGE (:A:D {k: 1})` were refused ("no node
--    can carry the labels (:A:D) at once") although MATCH (n:A:D) finds the
--    nodes of C, the one type under both.
--    Now: the type MATCH compiles the set to — the one widest type under all
--    the labels — is created, on the per-row and the bulk path and in MERGE.
--    Several such types: an error naming them. None: the old error, which
--    now says no type is under all of them. `SET n:D` on a node of type A
--    stays refused (a node's type is in its id); the message names C.
--    A > B > C, D > C (C has two parents), A > X, D > Y.
SELECT og_create_graph('ml');
SELECT og_create_type('ml', 'A', 'entity');
SELECT og_create_type('ml', 'D', 'entity');
SELECT og_create_type('ml', 'B', 'entity', ARRAY['A']);
SELECT og_create_type('ml', 'C', 'entity', ARRAY['B', 'D']);
SELECT og_create_type('ml', 'X', 'entity', ARRAY['A']);
SELECT og_create_type('ml', 'Y', 'entity', ARRAY['D']);
SELECT og_cypher('ml', $$CREATE (:A {k: 1}), (:D {k: 2}), (:X {k: 3}), (:Y {k: 4}) RETURN 1$$);

SELECT pg_temp.expect('CREATE (:A:D)', pg_temp.q('ml', 'CREATE (n:A:D {k: 10}) RETURN labels(n) AS l, n.k AS k'),
    '{"k": 10, "l": ["A", "D", "B", "C"]}');
SELECT pg_temp.expect('CREATE (:D:A), bulk', pg_temp.q('ml', 'UNWIND [11, 12] AS i CREATE (n:D:A {k: i}) RETURN labels(n) AS l, n.k AS k'),
    '{"k": 11, "l": ["A", "D", "B", "C"]} {"k": 12, "l": ["A", "D", "B", "C"]}');
SET og.bulk_write = off;
SELECT pg_temp.expect('CREATE (:A:D), per row', pg_temp.q('ml', 'UNWIND [13] AS i CREATE (n:A:D {k: i}) RETURN labels(n) AS l'),
    '{"l": ["A", "D", "B", "C"]}');
RESET og.bulk_write;
SELECT pg_temp.expect('CREATE (:A:D), then a relationship',
    pg_temp.q('ml', 'MATCH (a:A {k: 1}) CREATE (a)-[:R]->(n:A:D {k: 14}) RETURN labels(n) AS l'),
    '{"l": ["A", "D", "B", "C"]}');
SELECT pg_temp.expect('MERGE finds', pg_temp.q('ml', 'MERGE (n:A:D {k: 10}) RETURN n.k AS k'), '{"k": 10}');
SELECT pg_temp.expect('MERGE creates', pg_temp.q('ml', 'MERGE (n:A:D {k: 15}) RETURN labels(n) AS l'),
    '{"l": ["A", "D", "B", "C"]}');
SELECT pg_temp.expect('MERGE per row', pg_temp.q('ml', 'UNWIND [15, 16, 16] AS i MERGE (n:D:A {k: i}) RETURN n.k AS k'),
    '{"k": 15} {"k": 16} {"k": 16}');
SELECT pg_temp.expect('they are C', pg_temp.q('ml', 'MATCH (n:C) RETURN count(*) AS c, min(n.k) AS lo, max(n.k) AS hi'),
    '{"c": 7, "hi": 16, "lo": 10}');
SELECT pg_temp.expect('MATCH (n:A:D) sees them', pg_temp.q('ml', 'MATCH (n:A:D) RETURN count(*) AS c'), '{"c": 7}');
-- The hierarchy is unchanged (no label was moved under another).
SELECT pg_temp.expect('A and D still roots',
    (SELECT string_agg(name, ',' ORDER BY name) FROM og_catalog.type t
      WHERE graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'ml')
        AND NOT EXISTS (SELECT 1 FROM og_catalog.type_parent p WHERE p.type_id = t.type_id)
        AND t.kind = 'entity'), 'A,D');
-- SET n:D on an A: refused, saying why.
SELECT pg_temp.expect('SET n:D', pg_temp.q('ml', 'MATCH (n:A {k: 1}) SET n:D RETURN n.k'),
    'ERR XX000 cannot add label ''D'' to this node of type ''A'': a node with both labels is a ''C'', the one type under ''A'' and ''D'', and a node''s type is part of its identifier here, so it cannot change after creation. To give a node both labels, create it with them, e.g. (:A:D). To rename a class, write `REMOVE n:Old SET n:New` — that is applied to the type.');
SELECT pg_temp.expect('SET n:D on a C', pg_temp.q('ml', 'MATCH (n:C {k: 10}) SET n:D RETURN n.k AS k'), '{"k": 10}');
SELECT pg_temp.expect('SET n:Y on an X, no type', (pg_temp.q('ml', 'MATCH (n:X {k: 3}) SET n:Y RETURN n.k')
    LIKE 'ERR XX000 cannot add label ''Y'' to this node: %')::text, 'true');

-- No type under X and Y: refused, on both writes.
SELECT pg_temp.expect('CREATE (:X:Y)', (pg_temp.q('ml', 'CREATE (:X:Y {k: 9})')
    LIKE 'ERR XX000 no node can carry the labels (:X:Y) at once — they are not on one inheritance chain and no type is under all of them%')::text, 'true');
SELECT pg_temp.expect('MERGE (:X:Y)', (pg_temp.q('ml', 'MERGE (:X:Y {k: 9})')
    LIKE 'ERR XX000 no node can carry the labels (:X:Y) at once%')::text, 'true');
-- A type declared under both between statements is seen.
SELECT og_create_type('ml', 'XY', 'entity', ARRAY['X', 'Y']);
SELECT pg_temp.expect('CREATE (:X:Y) after XY', pg_temp.q('ml', 'CREATE (n:X:Y {k: 20}) RETURN labels(n)[-1] AS l'), '{"l": "XY"}');
SELECT pg_temp.expect('MERGE (:X:Y) after XY', pg_temp.q('ml', 'MERGE (n:Y:X {k: 20}) RETURN labels(n)[-1] AS l'), '{"l": "XY"}');
-- Two types under X and Y side by side: which one is not written.
SELECT og_create_type('ml', 'XY2', 'entity', ARRAY['X', 'Y']);
SELECT pg_temp.expect('CREATE, two candidates', pg_temp.q('ml', 'CREATE (n:X:Y {k: 21})'),
    'ERR XX000 the labels (:X:Y) are carried by nodes of several types (XY, XY2) — name the one to create, e.g. (:XY)');
SELECT pg_temp.expect('MERGE, two candidates', pg_temp.q('ml', 'MERGE (n:X:Y {k: 21})'),
    'ERR XX000 the labels (:X:Y) are carried by nodes of several types (XY, XY2) — name the one to create, e.g. (:XY)');
SELECT pg_temp.expect('MERGE, two candidates, found', pg_temp.q('ml', 'MERGE (n:X:Y {k: 20}) RETURN n.k AS k'), '{"k": 20}');
SELECT pg_temp.expect('SET n:D, several', pg_temp.q('ml', 'MATCH (n:A {k: 1}) SET n:D RETURN n.k'),
    'ERR XX000 cannot add label ''D'' to this node of type ''A'': nodes with both labels are of the types C, XY, XY2, and a node''s type is part of its identifier here, so it cannot change after creation. To give a node both labels, create it with them, e.g. (:C). To rename a class, write `REMOVE n:Old SET n:New` — that is applied to the type.');
-- A chain is unchanged: the most specific label.
SELECT pg_temp.expect('chain', pg_temp.q('ml', 'CREATE (n:A:B {k: 30}) RETURN labels(n)[-1] AS l'), '{"l": "B"}');
-- ===========================================================================
-- 2. Property access on a value that is not a map.
--    Before: `x.p` of a string, number, boolean or list was null on both
--    paths (`RETURN n.name AS n ORDER BY n.x` sorted by nothing).
--    Now: a type error (22000), as in Neo4j; of null null, of a map its key,
--    of a node or relationship its property — RETURN, WHERE, ORDER BY, WITH.
SELECT og_create_graph('pa');
SELECT og_cypher('pa', $$CREATE (:T {name: 'a', x: 1, l: [1, 2], b: true, m: 'x'}), (:T {name: 'b', x: 2}) RETURN 1$$);
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'ORDER BY a projected string', 'RETURN n.name AS n ORDER BY n.x',
    'ERR 22000 Cypher type error: cannot read property ''x'' of a value of type string (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'WITH a string', 'WITH n.name AS s RETURN s.x AS v',
    'ERR 22000 Cypher type error: cannot read property ''x'' of a value of type string (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'WHERE on a number', 'WITH n.x AS s WHERE s.y = 1 RETURN s',
    'ERR 22000 Cypher type error: cannot read property ''y'' of a value of type number (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T {name: ''a''})', 'n', 'a list', 'WITH n.l AS s RETURN s.y AS v',
    'ERR 22000 Cypher type error: cannot read property ''y'' of a value of type array (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T {name: ''a''})', 'n', 'a boolean', 'WITH n.b AS s RETURN s.y AS v',
    'ERR 22000 Cypher type error: cannot read property ''y'' of a value of type boolean (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T {name: ''a''})', 'n', 'a property of a property', 'RETURN n.m.y AS v',
    'ERR 22000 Cypher type error: cannot read property ''y'' of a value of type string (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'UNWIND a number', 'UNWIND [1] AS s RETURN s.k AS v',
    'ERR 22000 Cypher type error: cannot read property ''k'' of a value of type number (expected a map, node or relationship)');
SELECT pg_temp.both('pa', 'MATCH (n:T {name: ''b''})', 'n', 'null, a map, a missing key',
    'UNWIND [null, {k: 1}, {j: 2}] AS s RETURN s.k AS v', '{"v": null} {"v": 1} {"v": null}');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'a missing property is null', 'WITH n.zz AS s RETURN s.y AS v', '{"v": null} {"v": null}');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'a node through WITH', 'WITH n AS s RETURN s.name AS v ORDER BY v',
    '{"v": "a"} {"v": "b"}');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'a node in a list', 'WITH collect(n) AS s RETURN s[0].x + s[1].x AS v',
    '{"v": 3}');
SELECT pg_temp.both('pa', 'MATCH (n:T {name: ''a''})', 'n', 'a map through WITH', 'WITH {a: {b: n.x}} AS s RETURN s.a.b AS v',
    '{"v": 1}');
SELECT pg_temp.both('pa', 'MATCH (n:T)', 'n', 'ORDER BY a node', 'WITH n AS m RETURN m.name AS v ORDER BY m.x DESC',
    '{"v": "b"} {"v": "a"}');
SELECT pg_temp.expect('a parameter', pg_temp.q('pa', 'RETURN $p.k AS v', '{"p": 3}'),
    'ERR 22000 Cypher type error: cannot read property ''k'' of a value of type number (expected a map, node or relationship)');
SELECT pg_temp.expect('a map parameter', pg_temp.q('pa', 'RETURN $p.k AS v', '{"p": {"k": 3}}'), '{"v": 3}');
SELECT pg_temp.expect('a constant', pg_temp.q('pa', 'RETURN ''abc''.x AS v'),
    'ERR 22000 Cypher type error: cannot read property ''x'' of a value of type string (expected a map, node or relationship)');
-- Compiled SQL for a node's property and a map literal's key is unchanged.
DO $$ BEGIN
    IF og_cypher_sql('pa', 'MATCH (n:T) RETURN n.name AS v, {a: 1}.a AS w') ~ 'og__type_error|jsonb_typeof' THEN
        RAISE EXCEPTION 'a node property is checked: %', og_cypher_sql('pa', 'MATCH (n:T) RETURN n.name AS v, {a: 1}.a AS w');
    END IF;
    IF og_cypher_sql('pa', 'MATCH (n:T) WITH n RETURN n.name AS v') ~ 'og__type_error|jsonb_typeof' THEN
        RAISE EXCEPTION 'a carried node property is checked: %', og_cypher_sql('pa', 'MATCH (n:T) WITH n RETURN n.name AS v');
    END IF;
END $$;

-- ===========================================================================
-- 3. Untyped relationship reads.
--    Before: `MATCH ()-[r]->() RETURN r` read each relationship through
--    og__edge_json, whose kept statement also checked og_edge's row-level
--    security per row (the relationship is hidden when either end is).
--    Now: a single, non-optional hop binds both ends to nodes the role can
--    see, so the relationship is read by id from its type's table in the
--    compiled SQL (`CASE og_id_type(id) WHEN …`), as `[r:K]` reads its view;
--    an OPTIONAL hop keeps og__edge_json. The answers are og_edge_json's.
SELECT og_create_graph('ut');
SELECT og_create_type('ut', 'A', 'entity');
SELECT og_add_property('ut', 'A', 'name', 'string');
SELECT og_create_type('ut', 'B', 'entity', ARRAY['A']);
SELECT og_create_type('ut', 'R', 'relation');
SELECT og_add_property('ut', 'R', 'w', 'int');
SELECT og_add_property('ut', 'R', 'f', 'float');
SELECT og_create_type('ut', 'S', 'relation');
SELECT og_create_type('ut', 'T', 'relation');
SELECT og_create_type('ut', 'T2', 'relation', ARRAY['T']);
SELECT og_cypher('ut', $$CREATE (a:A {name: 'a1'}), (b:B {name: 'b1'}), (h:B {name: 'h1'}), (c:A {name: 'c1'}),
                                (a)-[:R {w: 1, f: 2.0, extra: 'e'}]->(b), (b)-[:R {w: 2, f: 0.5}]->(c), (c)-[:R]->(a),
                                (a)-[:S]->(h), (h)-[:T {extra: 1}]->(c), (c)-[:T2 {z: 1.5}]->(a), (b)-[:S]->(b)
                         RETURN 1$$);
SELECT og_enable_rls('ut', 'A', $$p_name NOT LIKE 'h%'$$);
ANALYZE;
DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t60_reader') THEN CREATE ROLE og_t60_reader; END IF;
END $$;
SELECT og_grant('og_t60_reader', 'read', 'ut');
CREATE FUNCTION pg_temp.rows(q text, g text DEFAULT 'ut') RETURNS text LANGUAGE sql AS $f$
    SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher(g, q) r
$f$;
-- What og_edge_json shows the role, every relationship of the graph.
CREATE FUNCTION pg_temp.truth(k text) RETURNS text LANGUAGE sql AS $f$
    SELECT coalesce(string_agg(jsonb_build_object(k, j)::text, ' | ' ORDER BY jsonb_build_object(k, j)::text), '')
      FROM (SELECT og_edge_json(e.id) AS j FROM og_data.og_edge e
             WHERE og_id_type(e.id) IN (SELECT type_id FROM og_catalog.type
                                         WHERE graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'ut'))
            OFFSET 0) x
     WHERE j IS NOT NULL
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.rows(text, text), pg_temp.truth(text) TO PUBLIC;
DO $$ BEGIN
    IF position('FROM og_data.e_' IN og_cypher_sql('ut', 'MATCH ()-[r]->() RETURN r')) = 0
       OR position('FROM og_data.e_' IN og_cypher_sql('ut', 'MATCH (a)-[r]->(b) RETURN r.w')) = 0 THEN
        RAISE EXCEPTION 'an untyped hop is not read by id: %', og_cypher_sql('ut', 'MATCH ()-[r]->() RETURN r');
    END IF;
    IF position('FROM og_data.e_' IN og_cypher_sql('ut', 'MATCH (a:A) OPTIONAL MATCH (a)-[r]->() RETURN r')) > 0 THEN
        RAISE EXCEPTION 'an optional hop is read without og_edge''s check: %',
            og_cypher_sql('ut', 'MATCH (a:A) OPTIONAL MATCH (a)-[r]->() RETURN r');
    END IF;
END $$;
-- The owner sees all seven, the reader the five whose ends it sees.
SELECT pg_temp.expect('owner: RETURN r', pg_temp.rows('MATCH ()-[r]->() RETURN r'), pg_temp.truth('r'));
SELECT pg_temp.expect('owner: count', pg_temp.rows('MATCH ()-[r]->() RETURN count(r) AS c'), '{"c": 7}');
SET ROLE og_t60_reader;
SELECT pg_temp.expect('reader: RETURN r', pg_temp.rows('MATCH ()-[r]->() RETURN r'), pg_temp.truth('r'));
SELECT pg_temp.expect('reader: count', pg_temp.rows('MATCH ()-[r]->() RETURN count(r) AS c'), '{"c": 5}');
SELECT pg_temp.expect('reader: hidden ends never read',
    pg_temp.rows('MATCH ()-[r]->() WITH r WHERE r._src IS NULL OR r._dst IS NULL OR r._type IS NULL RETURN count(*) AS c'), '{"c": 0}');
SELECT pg_temp.expect('reader: = several types', pg_temp.rows('MATCH ()-[r]->() RETURN r'),
    pg_temp.rows('MATCH ()-[r:R|S|T]->() RETURN r'));
SELECT pg_temp.expect('reader: from a start', pg_temp.rows('MATCH (a:A)-[r]->() RETURN a.name AS a, r'),
    pg_temp.rows('MATCH (a:A)-[r:R|S|T]->() RETURN a.name AS a, r'));
SELECT pg_temp.expect('reader: into an end', pg_temp.rows('MATCH (a)<-[r]-(:B) RETURN a.name AS a, r.w AS w, r.extra AS x'),
    '{"a": "b1", "w": null, "x": null} | {"a": "c1", "w": 2, "x": null}');
SELECT pg_temp.expect('reader: properties, WHERE', pg_temp.rows('MATCH ()-[r]->() WHERE r.w > 0 RETURN r.w AS w, r.f AS f, r.z AS z ORDER BY w'),
    '{"f": 0.5, "w": 2, "z": null} | {"f": 2.0, "w": 1, "z": null}');
SELECT pg_temp.expect('reader: collect, keys', pg_temp.rows('MATCH (a)-[r]->() RETURN a.name AS a, size(collect(r)) AS n, collect(keys(r)) AS k'),
    pg_temp.rows('MATCH (a)-[r:R|S|T]->() RETURN a.name AS a, size(collect(r)) AS n, collect(keys(r)) AS k'));
SELECT pg_temp.expect('reader: OPTIONAL', pg_temp.rows('MATCH (a:A) OPTIONAL MATCH (a)-[r]->() RETURN a.name AS a, r._type AS t'),
    '{"a": "a1", "t": "R"} | {"a": "b1", "t": "R"} | {"a": "b1", "t": "S"} | {"a": "c1", "t": "R"} | {"a": "c1", "t": "T2"}');
RESET ROLE;
-- The write path agrees (the reader may not write).
SELECT pg_temp.expect('owner: write path', pg_temp.rows('MATCH ()-[x]->() SET x.seen = 2 RETURN x._id AS i, x._type AS t, x.seen AS s'),
    pg_temp.rows('MATCH ()-[x]->() RETURN x._id AS i, x._type AS t, 2 AS s'));
SELECT pg_temp.expect('owner: after the write', pg_temp.rows('MATCH ()-[r]->() RETURN r'), pg_temp.truth('r'));
-- A relationship type added between statements is read.
SELECT pg_temp.expect('new type', pg_temp.rows($$MATCH (a {name: 'a1'}), (c {name: 'c1'}) CREATE (a)-[:U {q: 7}]->(c) RETURN 1 AS one$$), '{"one": 1}');
SELECT pg_temp.expect('new type read', pg_temp.rows('MATCH ()-[r]->() WHERE r.q = 7 RETURN r._type AS t, r.q AS q'), '{"q": 7, "t": "U"}');
SELECT pg_temp.expect('owner: all', pg_temp.rows('MATCH ()-[r]->() RETURN r'), pg_temp.truth('r'));
DROP OWNED BY og_t60_reader;
DROP ROLE og_t60_reader;
SELECT pg_temp.expect('integrity', (SELECT count(*) FROM og_check_integrity())::text, '0');

-- ===========================================================================
-- 4. Float overflow in a graph with a mapped type.
--    Before: a graph with any mapped type kept PostgreSQL's float operators
--    (a foreign source receives them as written), so `n.f * 1e10` past the
--    float range raised 22003 where every other graph gives null (D45).
--    Now: only a mapping onto a foreign table or a view keeps the
--    operators; one onto a plain table of this database gives null.
CREATE TABLE public.t60_src (id int8 PRIMARY KEY, f float8);
INSERT INTO public.t60_src VALUES (1, 1e300), (2, 2.5);
CREATE VIEW public.t60_view AS SELECT * FROM public.t60_src;
SELECT og_create_graph('mt');
SELECT og_map_relation('mt', 'T', 'public.t60_src', 'id') IS NOT NULL;
SELECT og_create_graph('mv');
SELECT og_map_relation('mv', 'T', 'public.t60_view', 'id') IS NOT NULL;
SELECT pg_temp.expect('mapped table: overflow is null', pg_temp.q('mt', 'MATCH (n:T) RETURN n.f * 1e10 AS x ORDER BY x'),
    '{"x": 25000000000.0} {"x": null}');
SELECT pg_temp.expect('mapped table: as a plain graph', pg_temp.q('mt', 'MATCH (n:T) RETURN max(n.f * 1e10) AS x'),
    '{"x": 25000000000.0}');
SELECT pg_temp.expect('mapped view: the operators stay', pg_temp.q('mv', 'MATCH (n:T) RETURN n.f * 1e10 AS x ORDER BY x'),
    'ERR 22003 Cypher float overflow: the result is outside the float range');
DO $$ BEGIN
    IF position('og__float_op' IN og_cypher_sql('mv', 'MATCH (n:T) RETURN n.f * 2.0 AS x')) > 0 THEN
        RAISE EXCEPTION 'a view mapping got og__float_op: %', og_cypher_sql('mv', 'MATCH (n:T) RETURN n.f * 2.0 AS x');
    END IF;
END $$;

\echo OG_TEST_END
