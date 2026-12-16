-- Match and value semantics the two paths disagreed on (D47, 2026-12-16).
-- Each section says what e2efc98 did and what is pinned now. A check runs on
-- the read path, after a write clause (the write path's evaluator) and after
-- a write and a read clause (compiled SQL again), and wants one answer.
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
-- 1. Labels on different inheritance chains.
--    Before: `MATCH (n:A:D)` and `WHERE n:A:D`, with A and D on different
--    chains, matched nothing, also a node whose type C is under both (C under
--    B under A, and under D); `WHERE n:A AND n:D` and the write path's `WITH n
--    WHERE n:A:D` found it. A node bound before and matched again with a
--    label below its own (`MATCH (n:B) MATCH (n:C)`) matched nothing; bound
--    unlabelled, the label was not checked.
--    Now: a node has the labels when its type is under each. The set compiles
--    as the one type under all of them when there is one (the same SQL as
--    `MATCH (n:C)`), else as the first label's view kept to the list of types
--    under all of them; the list is part of the schema version the SQL is
--    cached under.
--    A > B > C, D > C (C has two parents), A > X, D > Y.
SELECT og_create_graph('ml');
SELECT og_create_type('ml', 'A', 'entity');
SELECT og_create_type('ml', 'D', 'entity');
SELECT og_create_type('ml', 'B', 'entity', ARRAY['A']);
SELECT og_create_type('ml', 'C', 'entity', ARRAY['B', 'D']);
SELECT og_create_type('ml', 'X', 'entity', ARRAY['A']);
SELECT og_create_type('ml', 'Y', 'entity', ARRAY['D']);
SELECT og_cypher('ml', $$CREATE (:A {k: 1, name: 'a1'}), (:B {k: 2, name: 'b1'}), (:C {k: 3, name: 'c1'}),
    (:C {k: 4, name: 'hc2'}), (:X {k: 5, name: 'x1'}), (:Y {k: 6, name: 'y1'}), (:D {k: 7, name: 'd1'}) RETURN 1$$);

SELECT pg_temp.both('ml', 'MATCH (n:A:D)', 'n', 'pattern', 'RETURN n.k AS k ORDER BY k', '{"k": 3} {"k": 4}');
SELECT pg_temp.both('ml', 'MATCH (n:D:A)', 'n', 'pattern, other order', 'RETURN n.k AS k, labels(n) AS l ORDER BY k',
    '{"k": 3, "l": ["A", "D", "B", "C"]} {"k": 4, "l": ["A", "D", "B", "C"]}');
SELECT pg_temp.both('ml', 'MATCH (n)', 'n', 'WHERE n:A:D', 'WITH n WHERE n:A:D RETURN n.k AS k ORDER BY k', '{"k": 3} {"k": 4}');
SELECT pg_temp.both('ml', 'MATCH (n)', 'n', 'WHERE n:A AND n:D', 'WITH n WHERE n:A AND n:D RETURN n.k AS k ORDER BY k',
    '{"k": 3} {"k": 4}');
SELECT pg_temp.both('ml', 'MATCH (n)', 'n', 'RETURN n:A:D', 'RETURN n.k AS k, n:A:D AS ad ORDER BY k',
    '{"k": 1, "ad": false} {"k": 2, "ad": false} {"k": 3, "ad": true} {"k": 4, "ad": true} {"k": 5, "ad": false} {"k": 6, "ad": false} {"k": 7, "ad": false}');
SELECT pg_temp.both('ml', 'MATCH (n:B)', 'n', 'bound node', 'MATCH (n:A:D) RETURN n.k AS k ORDER BY k', '{"k": 3} {"k": 4}');
SELECT pg_temp.both('ml', 'MATCH (m:D)', 'm', 'OPTIONAL MATCH',
    'OPTIONAL MATCH (n:A:D) WHERE n.k = m.k RETURN m.k AS mk, n.k AS k ORDER BY mk',
    '{"k": 3, "mk": 3} {"k": 4, "mk": 4} {"k": null, "mk": 6} {"k": null, "mk": 7}');
-- Nothing under both X and Y.
SELECT pg_temp.both('ml', 'MATCH (n)', 'n', 'no common type', 'MATCH (n:X:Y) RETURN count(*) AS c', '{"c": 0}');
SELECT pg_temp.expect('no common type, predicate',
    pg_temp.q('ml', 'MATCH (n) WHERE n:X:Y RETURN count(*) AS c'), '{"c": 0}');
-- Writing such a set still creates nothing.
SELECT pg_temp.expect('CREATE (:A:D)', (pg_temp.q('ml', 'CREATE (:A:D {k: 9})') LIKE 'ERR XX000 no node can carry the labels (:A:D) at once%')::text, 'true');

-- One type under both: the same SQL as for that type. A single label is unchanged.
DO $$
BEGIN
    IF og_cypher_sql('ml', 'MATCH (n:A:D) RETURN n.k AS k') <> og_cypher_sql('ml', 'MATCH (n:C) RETURN n.k AS k') THEN
        RAISE EXCEPTION 'A:D is not compiled as C: %', og_cypher_sql('ml', 'MATCH (n:A:D) RETURN n.k AS k');
    END IF;
    IF og_cypher_sql('ml', 'MATCH (n:A) RETURN n.k AS k') ~ 'ANY' THEN
        RAISE EXCEPTION 'a single label lists types: %', og_cypher_sql('ml', 'MATCH (n:A) RETURN n.k AS k');
    END IF;
END $$;

-- RLS: names starting with h are hidden from the reader (on C).
SELECT og_enable_rls('ml', 'C', $$p_name NOT LIKE 'h%'$$);
DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t56_reader') THEN CREATE ROLE og_t56_reader; END IF;
END $$;
SELECT og_grant('og_t56_reader', 'read', 'ml');
SET ROLE og_t56_reader;
SELECT pg_temp.expect('reader, pattern', pg_temp.q('ml', 'MATCH (n:A:D) RETURN n.k AS k ORDER BY k'), '{"k": 3}');
SELECT pg_temp.expect('reader, predicate', pg_temp.q('ml', 'MATCH (n) WHERE n:A:D RETURN count(*) AS c'), '{"c": 1}');
SELECT pg_temp.expect('reader, RETURN n:A:D', pg_temp.q('ml', 'MATCH (n) RETURN count(*) AS c, sum(CASE WHEN n:A:D THEN 1 ELSE 0 END) AS ad'),
    '{"c": 6, "ad": 1}');
RESET ROLE;

-- A second type under both, created after the query was compiled and cached:
-- now a list of types, and seen.
SELECT og_create_type('ml', 'E', 'entity', ARRAY['A', 'D']);
SELECT og_cypher('ml', $$CREATE (:E {k: 8, name: 'e1'}) RETURN 1$$);
SELECT pg_temp.both('ml', 'MATCH (n:A:D)', 'n', 'two types under both', 'RETURN n.k AS k ORDER BY k', '{"k": 3} {"k": 4} {"k": 8}');
SELECT pg_temp.both('ml', 'MATCH (n)', 'n', 'two types, predicate', 'WITH n WHERE n:A:D RETURN n.k AS k ORDER BY k',
    '{"k": 3} {"k": 4} {"k": 8}');
SET ROLE og_t56_reader;
SELECT pg_temp.expect('reader, two types', pg_temp.q('ml', 'MATCH (n:A:D) RETURN n.k AS k ORDER BY k'), '{"k": 3} {"k": 8}');
RESET ROLE;
DO $$
BEGIN
    IF og_cypher_sql('ml', 'MATCH (n:A:D) RETURN n.k AS k') !~ 'type_id = ANY' THEN
        RAISE EXCEPTION 'two types under both are not listed: %', og_cypher_sql('ml', 'MATCH (n:A:D) RETURN n.k AS k');
    END IF;
END $$;
-- A new parent for an existing type (schema evolution): X under D too.
SELECT og_schema_apply('ml', '{"kind":"add_parent","type":"X","parent":"D"}') IS NOT NULL AS applied;
SELECT pg_temp.both('ml', 'MATCH (n:A:D)', 'n', 'after add_parent', 'RETURN n.k AS k ORDER BY k',
    '{"k": 3} {"k": 4} {"k": 5} {"k": 8}');

-- ===========================================================================
-- 2. ORDER BY after a projection.
--    Before: a name the projection gave that a variable bound before also
--    had (`RETURN n.name AS n ORDER BY n`) was the node on the read path and
--    the projected value on the write path; `ORDER BY y + 0` of an alias y
--    failed on the read path; `RETURN count(*) ORDER BY n.x` gave a row per
--    n.x on the read path, one row on the write path; DISTINCT or an
--    aggregation with an ORDER BY of a variable it did not keep was taken.
--    Now: ORDER BY reads a projected name as the projected value (the alias
--    wins), other variables bound before as before; after DISTINCT or an
--    aggregation only what was projected (an item's own expression too),
--    else Neo4j's error.
SELECT og_create_graph('ob');
SELECT og_cypher('ob', $$CREATE (:P {name: 'c', x: 1}), (:P {name: 'a', x: 3}), (:P {name: 'b', x: 2}) RETURN 1$$);
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'alias shadows the node',
    'RETURN n.name AS n ORDER BY n', '{"n": "a"} {"n": "b"} {"n": "c"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'alias shadows the node, DESC',
    'RETURN n.name AS n ORDER BY n DESC', '{"n": "c"} {"n": "b"} {"n": "a"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'alias shadows the node, a key of it',
    'RETURN {v: n.x} AS n ORDER BY n.v DESC', '{"n": {"v": 3}} {"n": {"v": 2}} {"n": {"v": 1}}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'WITH alias shadows the node',
    'WITH n.name AS n ORDER BY n DESC RETURN n', '{"n": "c"} {"n": "b"} {"n": "a"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'alias in an expression',
    'RETURN n.x * 2 AS y ORDER BY y + 0 DESC', '{"y": 6} {"y": 4} {"y": 2}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'alias of the same name',
    'RETURN n.x AS x ORDER BY x DESC', '{"x": 3} {"x": 2} {"x": 1}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'a variable not projected',
    'RETURN n.name AS name ORDER BY n.x', '{"name": "c"} {"name": "b"} {"name": "a"}');
-- DISTINCT and aggregation: only what was projected.
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'DISTINCT, not projected',
    'RETURN DISTINCT n.name AS name ORDER BY n.x',
    'ERR XX000 cypher parse error: In a WITH/RETURN with DISTINCT or an aggregation, it is not possible to access variables declared before the WITH/RETURN: n');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'DISTINCT, the item itself',
    'RETURN DISTINCT n.name ORDER BY n.name DESC', '{"n.name": "c"} {"n.name": "b"} {"n.name": "a"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'DISTINCT, an alias',
    'RETURN DISTINCT n.x % 2 AS r ORDER BY r', '{"r": 0} {"r": 1}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'aggregation, not projected',
    'RETURN count(*) AS c ORDER BY n.x',
    'ERR XX000 cypher parse error: In a WITH/RETURN with DISTINCT or an aggregation, it is not possible to access variables declared before the WITH/RETURN: n');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'WITH aggregation, not projected',
    'WITH n.name AS name, count(*) AS c ORDER BY n.x RETURN name',
    'ERR XX000 cypher parse error: In a WITH/RETURN with DISTINCT or an aggregation, it is not possible to access variables declared before the WITH/RETURN: n');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'aggregation, projected',
    'RETURN n.name AS name, count(*) AS c ORDER BY c DESC, name', '{"c": 1, "name": "a"} {"c": 1, "name": "b"} {"c": 1, "name": "c"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'aggregation, an item''s expression',
    'RETURN n.name, count(*) AS c ORDER BY n.name DESC', '{"c": 1, "n.name": "c"} {"c": 1, "n.name": "b"} {"c": 1, "n.name": "a"}');
SELECT pg_temp.both('ob', 'MATCH (n:P)', 'n', 'aggregation of an alias',
    'RETURN n.x % 2 AS r, sum(n.x) AS s ORDER BY s', '{"r": 0, "s": 2} {"r": 1, "s": 4}');

\echo OG_TEST_END
