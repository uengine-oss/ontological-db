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
-- Writing a set no type is under creates nothing (D48: a set with one type
-- under it creates that type, see 60_labels_access_untyped.sql).
SELECT pg_temp.expect('CREATE (:X:Y)', (pg_temp.q('ml', 'CREATE (:X:Y {k: 9})') LIKE 'ERR XX000 no node can carry the labels (:X:Y) at once%')::text, 'true');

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

-- ===========================================================================
-- 3. Numeric functions, toFloat, toInteger, column names.
--    Before: `abs('-3')` was 3.0 after a write clause and null (unwound) or 3
--    (a literal) on the read path; `toFloat('1e400')` was null after a write
--    clause and a float overflow error on the read path; ceil, floor, round,
--    sqrt, toFloat and toInteger of a boolean, list or map were null on the
--    write path and assorted SQL errors on the read path; `sign` did not
--    exist; `[z.l]` of a list kept in `__ext` held its JSON text on the read
--    path; `RETURN 1, count(*)` failed (GROUP BY position). A column without
--    AS was named from the parsed expression: `toString(1.0e17)` as
--    `toString(100000000000000000)`, `'a'` as `"a"`, an operator as `expr`.
--    Now: abs, ceil, floor, round, sqrt, sign take a number or null, anything
--    else is a Cypher type error (22000); toInteger takes a number, a string
--    (parsed, null when it is none) or a boolean (1/0); toFloat a number or a
--    string; a float with no real value is null. A column without AS is named
--    by the expression as written. The same on both paths.
SELECT og_create_graph('vf');
SELECT og_cypher('vf', $$CREATE (:Z {k: 1, s: '-3', b: true, f: 2.5, i: -3}) RETURN 1$$);
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'abs of a string', 'RETURN abs(''-3'') AS v',
    'ERR 22000 Cypher type error: cannot apply abs() to string');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'abs of a string property', 'RETURN abs(z.s) AS v',
    'ERR 22000 Cypher type error: cannot apply abs() to string');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'abs of an unwound string', 'UNWIND [''-3''] AS x RETURN abs(x) AS v',
    'ERR 22000 Cypher type error: cannot apply abs() to string');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'toFloat past the float range', 'RETURN toFloat(''1e400'') AS v, toFloat(''x'') AS w',
    '{"v": null, "w": null}');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'toFloat of an unwound string', 'UNWIND [''1e400'', ''-2.5'', null] AS x RETURN toFloat(x) AS v',
    '{"v": null} {"v": -2.5} {"v": null}');

-- The matrix: each function of each kind of value, as a literal, a property
-- and an unwound value, all three ways.
CREATE TEMP TABLE m (f text, v text, want text);
INSERT INTO m VALUES
  ('abs', '-3', '-> 3'), ('abs', '-2.5', '-> 2.5'), ('abs', 'null', '-> null'),
  ('abs', '''x''', 'string'), ('abs', 'true', 'boolean'), ('abs', '[1]', 'array'), ('abs', '{a: 1}', 'object'),
  ('ceil', '2.5', '-> 3.0'), ('ceil', '-3', '-> -3.0'), ('ceil', 'null', '-> null'),
  ('ceil', '''2.5''', 'string'), ('ceil', 'false', 'boolean'), ('ceil', '[1]', 'array'), ('ceil', '{a: 1}', 'object'),
  ('floor', '2.5', '-> 2.0'), ('floor', '''2.5''', 'string'), ('floor', 'true', 'boolean'), ('floor', '[1]', 'array'),
  ('round', '2.5', '-> 3.0'), ('round', '''2.5''', 'string'), ('round', 'true', 'boolean'), ('round', '{a: 1}', 'object'),
  ('sqrt', '4', '-> 2.0'), ('sqrt', '-4', '-> null'), ('sqrt', '''4''', 'string'), ('sqrt', 'true', 'boolean'), ('sqrt', '[4]', 'array'),
  ('sign', '-3', '-> -1'), ('sign', '0', '-> 0'), ('sign', '2.5', '-> 1'), ('sign', 'null', '-> null'),
  ('sign', '''1''', 'string'), ('sign', 'true', 'boolean'), ('sign', '[1]', 'array'),
  ('toFloat', '3', '-> 3.0'), ('toFloat', '''2.5''', '-> 2.5'), ('toFloat', '''x''', '-> null'), ('toFloat', '''1e400''', '-> null'),
  ('toFloat', 'null', '-> null'), ('toFloat', 'true', 'boolean'), ('toFloat', '[1]', 'array'), ('toFloat', '{a: 1}', 'object'),
  ('toInteger', '2.7', '-> 2'), ('toInteger', '''-3''', '-> -3'), ('toInteger', '''x''', '-> null'), ('toInteger', 'true', '-> 1'),
  ('toInteger', 'false', '-> 0'), ('toInteger', 'null', '-> null'), ('toInteger', '[1]', 'array'), ('toInteger', '{a: 1}', 'object');
DO $$
DECLARE r record; want text; fn text;
BEGIN
    FOR r IN SELECT * FROM m LOOP
        fn := CASE r.f WHEN 'toFloat' THEN 'toFloat()' WHEN 'toInteger' THEN 'toInteger()' ELSE r.f || '()' END;
        want := CASE WHEN r.want LIKE '-> %' THEN format('{"v": %s}', substr(r.want, 4))
                ELSE format('ERR 22000 Cypher type error: cannot apply %s to %s', fn, r.want) END;
        PERFORM pg_temp.both('vf', 'MATCH (z:Z)', 'z', format('%s(%s)', r.f, r.v), format('RETURN %s(%s) AS v', r.f, r.v), want);
        PERFORM pg_temp.both('vf', 'MATCH (z:Z)', 'z', format('%s(%s) unwound', r.f, r.v),
            format('UNWIND [%s] AS x RETURN %s(x) AS v', r.v, r.f), want);
        PERFORM pg_temp.both('vf', 'MATCH (z:Z)', 'z', format('%s(%s) carried', r.f, r.v),
            format('WITH z, %s AS x RETURN %s(x) AS v', r.v, r.f), want);
    END LOOP;
END $$;
-- Declared columns: a string, a boolean, a float, an integer.
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'columns',
    'RETURN toFloat(z.s) AS a, toInteger(z.s) AS b, toInteger(z.b) AS c, sign(z.f) AS d, sign(z.i) AS e, ceil(z.i) AS g, abs(z.i) AS h',
    '{"a": -3.0, "b": -3, "c": 1, "d": 1, "e": -1, "g": -3.0, "h": 3}');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'ceil of a boolean column', 'RETURN ceil(z.b) AS v',
    'ERR 22000 Cypher type error: cannot apply ceil() to boolean');
-- A list literal with a property kept as JSON keeps its type.
SELECT og_cypher('vf', 'MATCH (z:Z) SET z.l = [1, -2], z.n = 3');
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'list of __ext properties', 'RETURN [z.l, z.n] AS v, {a: z.l} AS m',
    '{"m": {"a": [1, -2]}, "v": [[1, -2], 3]}');

-- A constant beside an aggregate (GROUP BY (- 1) was read as a position).
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'constants and count', 'RETURN -1 AS a, 2 AS b, count(*) AS c',
    '{"a": -1, "b": 2, "c": 1}');

-- Column names: the expression as written.
SELECT pg_temp.both('vf', 'MATCH (z:Z)', 'z', 'column names',
    $q$RETURN toString(1.0e17), 1.0e17, 1e3, 0.5, -1, 'sq', "dq", $p, {a: 1}, [1, 2], 1+2, 1 + 2, TRUE, z.k, count(*)$q$,
    $w${"$p": 7, "-1": -1, "0.5": 0.5, "1+2": 3, "1e3": 1000.0, "z.k": 1, "\"dq\"": "dq", "'sq'": "sq", "TRUE": true, "1 + 2": 3, "1.0e17": 100000000000000000.0, "[1, 2]": [1, 2], "{a: 1}": {"a": 1}, "count(*)": 1, "toString(1.0e17)": "100000000000000000.0"}$w$,
    '{"p": 7}');
SELECT pg_temp.expect('og_cypher_columns',
    array_to_string(og_cypher_columns($q$MATCH (z:Z) RETURN toString(1.0e17), 'sq', 1 + 2, z . k, z.k AS k$q$), '|'),
    $w$toString(1.0e17)|'sq'|1 + 2|z . k|k$w$);
-- Without og__arith (a database not migrated to D44) the old SQL forms.
BEGIN;
ALTER FUNCTION og__arith(jsonb, jsonb, int4) RENAME TO og__arith_gone;
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('vf', 'MATCH (z:Z) UNWIND $xs AS v RETURN ceil(v) AS a, toFloat(z.s) AS b, sign(z.i) AS c, round(''2'') AS d');
    IF s ~ 'og__' THEN RAISE EXCEPTION 'helpers used without og__arith: %', s; END IF;
END $$;
ROLLBACK;

\echo OG_TEST_END
