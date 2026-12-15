-- Values at the edges: integer overflow, float overflow, big floats, map keys, REMOVE n:L (D45, 2026-12-15).
--
-- Before (5ae8881), on a graph with a float and an integer column:
--   * `9223372036854775807 + 1` failed on the read path with PostgreSQL's
--     `bigint out of range` and the whole compiled SQL as context, and was
--     9223372036854776000 (a float, silently rounded) after a write clause;
--     a sum, `x + 1` or `-x` of an unwound value went on past i64 in numeric
--     on the read path; `2147483647 + 1` failed as int4 arithmetic;
--     `toInteger(1e19)` was clamped to i64::MAX on the write path;
--   * `1e308 * 10` failed with `value out of range: overflow` on the read
--     path and was null on the write path; an underflow failed on the read
--     path and was 0.0 on the write path;
--   * a float of 1e16 or more came out as an integer on both paths
--     (`1.0e17` was 100000000000000000): serde writes `1e17`, which jsonb
--     keeps as a numeric of scale 0;
--   * `{v: 3}.v`, `m.a.b` and `$m.v` failed on the read path ("property
--     access is only supported on pattern variables");
--   * `REMOVE n:B` of a node without label B failed with "cannot add label".
-- Now integer overflow is SQLSTATE 22003 `Cypher integer overflow in <op>`
-- on both paths, without the compiled SQL; a float with no float value is
-- null; floats keep a fraction at every magnitude; map keys read on both
-- paths; REMOVE of a label the node does not carry changes nothing.
-- Each value check runs on the read path, after a write clause (the
-- evaluator) and after a write and a read clause (compiled SQL again), and
-- wants one answer from all three.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The rows, or 'ERR <sqlstate> <message>', and ' +SQL' if the context
-- names the compiled SQL.
CREATE FUNCTION pg_temp.q(q text, params jsonb DEFAULT '{}', g text DEFAULT 've') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text; st text; msg text; ctx text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher(g, q, params) x;
    EXCEPTION WHEN others THEN
        GET STACKED DIAGNOSTICS st = RETURNED_SQLSTATE, msg = MESSAGE_TEXT, ctx = PG_EXCEPTION_CONTEXT;
        r := 'ERR ' || st || ' ' || msg || CASE WHEN ctx ~ 'AS row FROM|og_data\.' THEN ' +SQL' ELSE '' END;
    END;
    RETURN r;
END $$;

-- `MATCH (z:Z) <rd>` three ways: read; after a write clause (the write
-- path's evaluator); after a write and a read clause (compiled SQL).
CREATE FUNCTION pg_temp.both(what text, rd text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q('MATCH (z:Z) ' || rd, params), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.q('MATCH (z:Z) SET z.t = 1 WITH z ' || rd, params), want);
    PERFORM pg_temp.expect(what || ' (write, read)',
        pg_temp.q('MATCH (z:Z) SET z.t = 2 WITH z MATCH (y:Z) WHERE id(y) = id(z) WITH z ' || rd, params), want);
END $$;

SELECT og_create_graph('ve');
-- f is a float8 column, i an int8 column; B holds integers to sum.
SELECT og_cypher('ve', 'CREATE (:Z {k: 1, t: 0, i: 3, f: 7.0}), (:A {x: 1}), (:A {x: 2})');
SELECT og_cypher('ve', 'CREATE (:B {v: 9223372036854775807}), (:B {v: 1}), (:B {v: -2})');

-- ---------------------------------------------------------------------------
-- The observed table.
SELECT pg_temp.both('i64 max + 1', 'RETURN 9223372036854775807 + 1 AS v', 'ERR 22003 Cypher integer overflow in +');
SELECT pg_temp.both('1e308 * 10', 'RETURN 1e308 * 10 AS v', '{"v": null}');
SELECT pg_temp.both('big floats', 'RETURN 1.0e17 AS a, 12345678901234567.5 AS b',
    '{"a": 100000000000000000.0, "b": 12345678901234568.0}');
SELECT pg_temp.both('map literal key', 'RETURN {v: 3}.v AS v', '{"v": 3}');

-- ---------------------------------------------------------------------------
-- 1. Integer overflow: an error wherever integers are computed.
SELECT pg_temp.both('-', 'RETURN -9223372036854775807 - 2 AS v', 'ERR 22003 Cypher integer overflow in -');
SELECT pg_temp.both('*', 'RETURN 9223372036854775807 * 2 AS v', 'ERR 22003 Cypher integer overflow in *');
SELECT pg_temp.both('/', 'RETURN (-9223372036854775807 - 1) / -1 AS v', 'ERR 22003 Cypher integer overflow in /');
SELECT pg_temp.both('% is 0', 'RETURN (-9223372036854775807 - 1) % -1 AS v', '{"v": 0}');
SELECT pg_temp.both('unary -', 'RETURN -(-9223372036854775807 - 1) AS v', 'ERR 22003 Cypher integer overflow in unary -');
SELECT pg_temp.both('abs', 'RETURN abs(-9223372036854775807 - 1) AS v', 'ERR 22003 Cypher integer overflow in abs()');
SELECT pg_temp.both('toInteger of a float', 'RETURN toInteger(1e19) AS v', 'ERR 22003 Cypher integer overflow in toInteger()');
SELECT pg_temp.both('toInteger of a string', 'RETURN toInteger(''99999999999999999999'') AS v',
    'ERR 22003 Cypher integer overflow in toInteger()');
SELECT pg_temp.both('a column', 'RETURN z.i * 9223372036854775807 AS v', 'ERR 22003 Cypher integer overflow in *');
SELECT pg_temp.both('in WHERE', 'WITH z WHERE z.i * 9223372036854775807 > 0 RETURN z.k AS k',
    'ERR 22003 Cypher integer overflow in *');
SELECT pg_temp.both('unwound', 'UNWIND [9223372036854775807] AS x RETURN x + 1 AS v', 'ERR 22003 Cypher integer overflow in +');
SELECT pg_temp.both('parameter', 'UNWIND $xs AS x RETURN x * x AS v', 'ERR 22003 Cypher integer overflow in *',
    '{"xs": [4294967296]}');
SELECT pg_temp.both('unwound with a column', 'UNWIND $xs AS x RETURN x * z.i AS v', 'ERR 22003 Cypher integer overflow in *',
    '{"xs": [3074457345618258603]}');
SELECT pg_temp.both('unary - of a parameter', 'UNWIND $xs AS x RETURN -x AS v, abs(x + 1) AS w',
    'ERR 22003 Cypher integer overflow in unary -', '{"xs": [-9223372036854775808]}');
SELECT pg_temp.both('abs of a parameter', 'UNWIND $xs AS x RETURN abs(x) AS v',
    'ERR 22003 Cypher integer overflow in abs()', '{"xs": [-9223372036854775808]}');
SELECT pg_temp.both('sum', 'UNWIND [9223372036854775807, 1] AS x RETURN sum(x) AS v', 'ERR 22003 Cypher integer overflow in sum()');
SELECT pg_temp.both('sum of x + 1', 'UNWIND $xs AS x RETURN sum(x + 1) AS v', 'ERR 22003 Cypher integer overflow in sum()',
    '{"xs": [9223372036854775806, 1]}');
-- Only the total counts: no order of the rows can make a sum fail whose
-- total fits (exact in i128; numeric for a declared column).
SELECT pg_temp.both('partial sum past i64', 'UNWIND [9223372036854775807, 1, -2] AS x RETURN sum(x) AS v',
    '{"v": 9223372036854775806}');
SELECT pg_temp.expect('column sum', pg_temp.q('MATCH (b:B) RETURN sum(b.v) AS v'), '{"v": 9223372036854775806}');
SELECT pg_temp.expect('column sum past i64', pg_temp.q('MATCH (b:B) WHERE b.v > 0 RETURN sum(b.v) AS v'),
    'ERR 22003 Cypher integer overflow');
SELECT pg_temp.expect('column sum past i64 (write)',
    pg_temp.q('MATCH (b:B) WHERE b.v > 0 SET b.t = 1 RETURN sum(b.v) AS v'), 'ERR 22003 Cypher integer overflow in sum()');
-- Integer literals are int8: this was int4 arithmetic.
SELECT pg_temp.both('int4 range', 'RETURN 2147483647 + 1 AS a, 65536 * 65536 AS b, -2147483647 - 1 - 1 AS c',
    '{"a": 2147483648, "b": 4294967296, "c": -2147483649}');
SELECT pg_temp.both('the edges themselves', 'RETURN 9223372036854775807 + 0 AS a, -9223372036854775807 - 1 AS b',
    '{"a": 9223372036854775807, "b": -9223372036854775808}');
-- toInteger truncates on both paths (the read path rounded a float).
SELECT pg_temp.both('toInteger', 'RETURN toInteger(2.7) AS a, toInteger(-2.7) AS b, toInteger(''2.7'') AS c, toInteger(z.f) AS d, toInteger(''x'') AS e',
    '{"a": 2, "b": -2, "c": 2, "d": 7, "e": null}');
SELECT pg_temp.both('toInteger of unwound values', 'UNWIND [2.7, -2.7, ''3'', 4, ''x'', null] AS v RETURN toInteger(v) AS i',
    '{"i": 2} {"i": -2} {"i": 3} {"i": 4} {"i": null} {"i": null}');
-- A JSON number past i64 is no Cypher integer: a float on both paths.
SELECT pg_temp.both('past i64 in JSON', 'RETURN $x + 1 AS v', '{"v": 18446744073709552000.0}', '{"x": 18446744073709551615}');
-- The error names no SQL, on either path.
DO $$
DECLARE ctx text;
BEGIN
    BEGIN
        PERFORM og_cypher('ve', 'MATCH (z:Z) RETURN z.i * 9223372036854775807 AS v');
    EXCEPTION WHEN numeric_value_out_of_range THEN
        GET STACKED DIAGNOSTICS ctx = PG_EXCEPTION_CONTEXT;
    END;
    IF ctx ~ 'AS row FROM|og_data\.|jsonb_build_object' THEN RAISE EXCEPTION 'compiled SQL in the context: %', ctx; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- 2. Float overflow is null (a result with no float value, as x / 0);
-- underflow is the 0 it is.
SELECT pg_temp.both('float overflow', 'RETURN -1e308 * 10 AS a, 1e308 + 1e308 AS b, 10.0 ^ 400 AS c, 1e-308 * 1e-308 AS d',
    '{"a": null, "b": null, "c": null, "d": 0.0}');
SELECT pg_temp.both('float column overflow', 'RETURN z.f * 1e308 AS a, z.f / 1e-308 AS b, z.f ^ 1000 AS c, z.f - 1e308 * 10 AS d',
    '{"a": null, "b": null, "c": null, "d": null}');
SELECT pg_temp.both('in WHERE', 'WITH z WHERE z.f * 1e308 > 0 RETURN z.k AS k', '');
SELECT pg_temp.both('compared, coalesced', 'RETURN 1e308 * 10 > 1 AS a, coalesce(1e308 * 10, 1) AS b', '{"a": null, "b": 1}');
SELECT pg_temp.both('unwound', 'UNWIND $xs AS x RETURN x * 10 AS a, x + z.f * 1e308 AS b', '{"a": null, "b": null}',
    '{"xs": [1.0e308]}');
SELECT pg_temp.both('a float sum past f64', 'UNWIND $xs AS x RETURN sum(x) AS v', '{"v": null}', '{"xs": [1.0e308, 1.0e308]}');
-- Ordinary floats as before.
SELECT pg_temp.both('ordinary', 'RETURN z.i + 1 AS a, z.i * 2.5 AS b, z.i / 2 AS c, z.i % 2 AS d, z.i ^ 2 AS e, z.f + 1 AS f, z.f / 0 AS g',
    '{"a": 4, "b": 7.5, "c": 1, "d": 1, "e": 9.0, "f": 8.0, "g": null}');

-- ---------------------------------------------------------------------------
-- 3. A float prints as a float at every magnitude, an integer never with a fraction.
SELECT og_cypher('ve', 'CREATE (:F {f: 1.0e17, g: 3.0e17, s: 1.0e16, m: {a: 1.0e17}, l: [1.0e17, 2]})');
SELECT pg_temp.both('magnitudes', 'RETURN 1.0e15 AS a, 1.0e16 AS b, -1.0e16 AS c, 0.1 + 0.2 AS d, -0.0 AS e, 2 ^ 63 AS f',
    '{"a": 1000000000000000.0, "b": 10000000000000000.0, "c": -10000000000000000.0, "d": 0.30000000000000004, "e": 0.0, "f": 9223372036854776000.0}');
SELECT pg_temp.both('a column', 'RETURN z.f * 1e16 AS a, [1.0e17, 2] AS b',
    '{"a": 70000000000000000.0, "b": [100000000000000000.0, 2]}');
-- toString and `+` with a string write a float as it prints (the read path
-- wrote float8's text: "2", "1e+15", "1e+17"; the write path serde's).
SELECT pg_temp.both('toString', 'RETURN toString(2.0) AS a, toString(1.0e15) AS b, toString(1.0e17) AS c, toString(z.f) AS d, toString(0.1 + 0.2) AS e, toString(-0.0) AS f, toString(1.5e-7) AS g, ''a'' + 1.0e17 AS h, ''a'' + z.f AS i, ''a'' + 1.5 AS j',
    '{"a": "2.0", "b": "1000000000000000.0", "c": "100000000000000000.0", "d": "7.0", "e": "0.30000000000000004", "f": "0.0", "g": "0.00000015", "h": "a100000000000000000.0", "i": "a7.0", "j": "a1.5"}');
SELECT pg_temp.both('toString of unwound floats', 'UNWIND [2.0, 1.0e17, -0.0, 1.5e-7, 3] AS v RETURN toString(v) AS s, ''a'' + v AS t',
    '{"s": "2.0", "t": "a2.0"} {"s": "100000000000000000.0", "t": "a100000000000000000.0"} {"s": "0.0", "t": "a0.0"} {"s": "0.00000015", "t": "a0.00000015"} {"s": "3", "t": "a3"}');
SELECT pg_temp.both('aggregates', 'UNWIND [1.0e17, 3.0e17] AS x RETURN collect(x) AS c, min(x) AS mn, max(x) AS mx, sum(x) AS s',
    '{"c": [100000000000000000.0, 300000000000000000.0], "s": 400000000000000000.0, "mn": 100000000000000000.0, "mx": 300000000000000000.0}');
SELECT pg_temp.both('stored', 'MATCH (n:F) RETURN n.f AS f, n.s AS s, n.m AS m, n.l AS l, n.f + 1 AS p',
    '{"f": 100000000000000000.0, "l": [100000000000000000.0, 2], "m": {"a": 100000000000000000.0}, "p": 100000000000000000.0, "s": 10000000000000000.0}');
SELECT pg_temp.both('stored, aggregated', 'MATCH (n:F) RETURN collect(n.f) AS c, min(n.g) AS mn, max(n.f) AS mx, sum(n.f) AS s',
    '{"c": [100000000000000000.0], "s": 100000000000000000.0, "mn": 300000000000000000.0, "mx": 100000000000000000.0}');
SELECT pg_temp.both('parameter', 'RETURN $x AS x, $x + 1 AS y', '{"x": 100000000000000000.0, "y": 100000000000000000.0}',
    '{"x": 100000000000000000.0}');
-- The stored column is a float (it was an int8 when set from an unwound map).
SELECT og_cypher('ve', 'UNWIND [{f: 3.0e17}] AS r CREATE (q:F2) SET q.f = r.f');
SELECT pg_temp.expect('column type', (SELECT data_type FROM information_schema.columns
    WHERE table_schema = 'og_data' AND column_name = 'p_f'
      AND table_name = (SELECT split_part(storage_table, '.', 2) FROM og_catalog.type WHERE name = 'F2')), 'double precision');
-- og_cypher_json and og_cypher_run hand the rows on as written.
SELECT pg_temp.expect('og_cypher_json', og_cypher_json('ve', 'MATCH (n:F) RETURN n.f AS f')::text, '[{"f": 100000000000000000.0}]');
SELECT pg_temp.expect('og_cypher_run', (SELECT string_agg(r::text, ' ') FROM og_cypher_run('ve', 'MATCH (n:F) RETURN n.f AS f') r),
    '{"ok": true, "stats": null, "write": false, "columns": ["f"]} {"f": 100000000000000000.0}');

-- ---------------------------------------------------------------------------
-- 4. Keys of maps that are no variable.
SELECT pg_temp.both('map keys', 'RETURN {a: {b: 1}}.a.b AS a, {v: 3}.w AS b, {v: z.i}.v AS c, [{v: 1}][0].v AS d',
    '{"a": 1, "b": null, "c": 3, "d": 1}');
SELECT pg_temp.both('WITH and UNWIND maps', 'WITH z, {v: 1, a: {b: 2}} AS m UNWIND [{v: 5}] AS u RETURN m.v AS a, m.w AS b, m.a.b AS c, u.v AS d',
    '{"a": 1, "b": null, "c": 2, "d": 5}');
SELECT pg_temp.both('parameter keys', 'RETURN $m.v AS a, $m.a.b AS b, $m.x AS c', '{"a": 5, "b": 6, "c": null}',
    '{"m": {"v": 5, "a": {"b": 6}}}');
SELECT pg_temp.both('in arithmetic and WHERE', 'WITH z WHERE {v: z.i}.v = 3 RETURN {v: z.i}.v + 1 AS a, $m.v * 2 AS b',
    '{"a": 4, "b": 10}', '{"m": {"v": 5}}');

-- ---------------------------------------------------------------------------
-- 5. REMOVE n:L. Of a label the node does not carry: a no-op, the node
-- unchanged (it was "cannot add label 'B'"). Of its own type or a supertype:
-- a no-op as before (a node's type is part of its id; `REMOVE n:Old SET
-- n:New` renames the type). SET of a label it does not carry is still
-- refused, as adding.
SELECT og_create_type('ve', 'Sup', 'node');
SELECT og_create_type('ve', 'Sub', 'node', ARRAY['Sup']);
SELECT og_cypher('ve', 'CREATE (:Sub {k: 3})');
SELECT pg_temp.expect('REMOVE absent', pg_temp.q('MATCH (n:A {x: 1}) REMOVE n:Z RETURN n.x AS x, labels(n) AS l'), '{"l": ["A"], "x": 1}');
SELECT pg_temp.expect('REMOVE unknown', pg_temp.q('MATCH (n:A {x: 1}) REMOVE n:Nope RETURN n.x AS x'), '{"x": 1}');
SELECT pg_temp.expect('REMOVE own type', pg_temp.q('MATCH (n:A {x: 1}) REMOVE n:A RETURN n.x AS x, labels(n) AS l'), '{"l": ["A"], "x": 1}');
SELECT pg_temp.expect('REMOVE supertype', pg_temp.q('MATCH (n:Sub) REMOVE n:Sup RETURN n.k AS k, labels(n) AS l'), '{"k": 3, "l": ["Sup", "Sub"]}');
SELECT pg_temp.expect('REMOVE subtype', pg_temp.q('MATCH (n:Sup) REMOVE n:Sub RETURN n.k AS k, labels(n) AS l'), '{"k": 3, "l": ["Sup", "Sub"]}');
SELECT pg_temp.expect('REMOVE with properties', pg_temp.q('MATCH (n:A {x: 1}) SET n.y = 1 REMOVE n:Z, n.x RETURN n.x AS x, n.y AS y'),
    '{"x": null, "y": 1}');
SELECT pg_temp.expect('REMOVE then SET', pg_temp.q('MATCH (n:A {y: 1}) REMOVE n:Z SET n.x = 1 RETURN n.x AS x'), '{"x": 1}');
SELECT pg_temp.expect('CREATE then REMOVE', pg_temp.q('CREATE (n:A {x: 9}) REMOVE n:Z:Sub RETURN n.x AS x, labels(n) AS l'), '{"l": ["A"], "x": 9}');
SELECT pg_temp.expect('REMOVE, then read', pg_temp.q('MATCH (n:A {x: 9}) REMOVE n:Z WITH n MATCH (m:A {x: 2}) RETURN n.x AS a, m.x AS b'),
    '{"a": 9, "b": 2}');
SELECT pg_temp.expect('nothing changed', pg_temp.q('MATCH (n) RETURN labels(n) AS l, count(*) AS c ORDER BY c, l'),
    '{"c": 1, "l": ["F"]} {"c": 1, "l": ["F2"]} {"c": 1, "l": ["Z"]} {"c": 1, "l": ["Sup", "Sub"]} {"c": 3, "l": ["A"]} {"c": 3, "l": ["B"]}');
SELECT pg_temp.expect('SET of another label', pg_temp.q('MATCH (n:A {x: 9}) SET n:Z RETURN n.x AS x'),
    'ERR XX000 cannot add label ''Z'' to this node: a node''s type is part of its identifier here, so it cannot gain one after creation. To rename a class, write `REMOVE n:Old SET n:New` — that is applied to the type. To move a node between types, create it under the target type.');
SELECT pg_temp.expect('REMOVE n:Old SET n:New still renames', pg_temp.q('MATCH (n:Sub) REMOVE n:Sub SET n:Sub2 RETURN labels(n) AS l'),
    '{"l": ["Sup", "Sub2"]}');
SELECT og_cypher('ve', 'MATCH (n:A {x: 9}) DELETE n');

-- ---------------------------------------------------------------------------
-- 6. Read and write over boundary values: the same answers three ways, and
-- some pinned.
DO $$
DECLARE
    v jsonb;
    rd text;
    wr text;
    rw text;
    q text := 'UNWIND [$v] AS v RETURN v AS a, v * 1 AS b, v + 0.0 AS c, -v AS d, v > 0 AS e, toString(v) AS f';
BEGIN
    -- In JSON a number is a float when it has a fraction: 1.0e17 (scale 0 in
    -- jsonb) is an integer, 100000000000000000.0 a float; 1.0e308 is no
    -- integer of 64 bits, so a float.
    FOR v IN SELECT jsonb_array_elements('[9223372036854775807, -9223372036854775808, 1.0e308, -1.0e308,
                                           1.0e15, 1.0e16, 1.0e17, 1000000000000000.0, 10000000000000000.0,
                                           100000000000000000.0, 0.1, 0.2, -0.0, 4.9e-324, 1.7976931348623157e308]'::jsonb) LOOP
        rd := pg_temp.q('MATCH (z:Z) ' || q, jsonb_build_object('v', v));
        wr := pg_temp.q('MATCH (z:Z) SET z.t = 1 WITH z ' || q, jsonb_build_object('v', v));
        rw := pg_temp.q('MATCH (z:Z) SET z.t = 2 WITH z MATCH (y:Z) WHERE id(y) = id(z) WITH z ' || q, jsonb_build_object('v', v));
        IF rd IS DISTINCT FROM wr OR rd IS DISTINCT FROM rw THEN
            RAISE EXCEPTION 'boundary %: read [%], write [%], write+read [%]', v, rd, wr, rw;
        END IF;
    END LOOP;
END $$;
SELECT pg_temp.both('i64 boundaries', 'UNWIND $vs AS v RETURN v AS a, v * 1 AS b, v + 0.0 AS c',
    '{"a": 9223372036854775807, "b": 9223372036854775807, "c": 9223372036854776000.0} {"a": -9223372036854775808, "b": -9223372036854775808, "c": -9223372036854776000.0}',
    '{"vs": [9223372036854775807, -9223372036854775808]}');
SELECT pg_temp.both('float boundaries', 'UNWIND $vs AS v RETURN v AS a, v * 10 AS b, -v AS c',
    '{"a": 1000000000000000.0, "b": 10000000000000000.0, "c": -1000000000000000.0} {"a": 10000000000000000.0, "b": 100000000000000000.0, "c": -10000000000000000.0} {"a": 0.0, "b": 0.0, "c": 0.0}',
    '{"vs": [1000000000000000.0, 10000000000000000.0, -0.0]}');

-- ---------------------------------------------------------------------------
-- 7. Where the float helper is not used: a graph with a mapped type (a source
-- receives `+ - *` of floats as written) keeps float8's operators, and their
-- overflow is a clean error; the compiled SQL follows the mapping (schema
-- version). A database without the D44 helpers keeps the old SQL.
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('ve', 'MATCH (z:Z) RETURN z.f * 2 AS a');
    IF s !~ 'og__float_op' THEN RAISE EXCEPTION 'float helper not used: %', s; END IF;
    PERFORM og_create_view_node('ve', 'VN', 'id', 'SELECT 1::int8 AS id, 2.5::float8 AS w');
    s := og_cypher_sql('ve', 'MATCH (z:Z) RETURN z.f * 2 AS a');
    IF s ~ 'og__float_op' THEN RAISE EXCEPTION 'float helper used in a graph with a mapped type: %', s; END IF;
END $$;
SELECT pg_temp.expect('mapped graph: overflow', pg_temp.q('MATCH (z:Z) RETURN z.f * 1e308 AS a'),
    'ERR 22003 Cypher float overflow: the result is outside the float range');
SELECT pg_temp.expect('mapped graph: ordinary', pg_temp.q('MATCH (v:VN) RETURN v.w * 2 AS a'), '{"a": 5.0}');
SELECT og_drop_virtual('ve', 'VN', false);
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('ve', 'MATCH (z:Z) RETURN z.f * 2 AS a');
    IF s !~ 'og__float_op' THEN RAISE EXCEPTION 'float helper not back: %', s; END IF;
END $$;
BEGIN;
ALTER FUNCTION og__arith(jsonb, jsonb, int4) RENAME TO og__arith_gone;
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('ve', 'MATCH (z:Z) UNWIND $xs AS v RETURN z.f * 2 AS a, -v AS b, abs(v) AS c, v * z.i AS d');
    IF s ~ 'og__' THEN RAISE EXCEPTION 'helpers used without og__arith: %', s; END IF;
END $$;
ROLLBACK;

\echo OG_TEST_END
