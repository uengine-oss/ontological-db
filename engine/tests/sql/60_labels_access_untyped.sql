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

\echo OG_TEST_END
