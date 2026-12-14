-- Run-time typed values: cost, and what is left of the read/write differences (D44).
--
-- Values whose type is known only at run time (UNWIND, WITH, parameters, an
-- undeclared property) were computed by a CASE over jsonb_typeof that read
-- every operand several times; a sum ran two aggregates. Now og__arith,
-- og__sum and og__float_json read each value once. Before:
--   * the compiled SQL had no such helpers (this file's first check fails);
--   * a mixed sum was the floats' sum plus the integers' sum, where the
--     write path adds every value as a double in order;
--   * a float whose magnitude is far beyond its divisor's was `%`-ed as a
--     15-digit numeric (the remainder of the decimal, not of the double: 4.19666131788271e29 % 37.0 is 10.0);
--   * `sqrt(-1)` was an error on the read path and null on the write path;
--     `toFloat('NaN')` was the string "NaN" and null;
--   * a float through CASE or coalesce lost its fraction (7.0 came back as
--     7), and an integer beside a float in one became a float; a map key's
--     float in a list or collect was a string, in coalesce an error;
--   * a type error on the read path read `invalid input syntax for type
--     integer: "Cypher type error: …"` with the compiled SQL as its context.
-- Every value check runs on the read path and after a write clause and wants
-- the same answer from both; the last part removes the helpers (a database
-- whose SQL predates them) and wants the same answers from the old forms.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The rows, or 'ERR <sqlstate> <message>' and whether the context names the SQL.
CREATE FUNCTION pg_temp.q(q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text; st text; msg text; ctx text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher('v', q, params) x;
    EXCEPTION WHEN others THEN
        GET STACKED DIAGNOSTICS st = RETURNED_SQLSTATE, msg = MESSAGE_TEXT, ctx = PG_EXCEPTION_CONTEXT;
        r := 'ERR ' || st || ' ' || msg || CASE WHEN ctx LIKE '%jsonb_build_object%' THEN ' +SQL' ELSE '' END;
    END;
    RETURN r;
END $$;

CREATE FUNCTION pg_temp.both(what text, rd text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q('MATCH (z:Z) ' || rd, params), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.q('MATCH (z:Z) SET z.t = 1 WITH z ' || rd, params), want);
END $$;

SELECT og_create_graph('v');
-- f is a float8 column, i an int8 column.
SELECT og_cypher('v', 'CREATE (:Z {k: 1, t: 0, i: 3, f: 7.0})');

-- ---------------------------------------------------------------------------
-- The helpers are used, and nothing else changes for typed values.
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('v', 'UNWIND $xs AS v RETURN v * 2 AS a, v + 1 AS b');
    IF s !~ 'og__arith\(' OR s ~ 'jsonb_typeof\(uw' THEN RAISE EXCEPTION 'v * 2 not through og__arith: %', s; END IF;
    s := og_cypher_sql('v', 'UNWIND $xs AS v RETURN sum(v) AS a, sum(v + 1) AS b');
    IF s !~ 'og__sum\(uw\d+\.v\)' OR s !~ 'og__sum\(uw\d+\.v, ' THEN RAISE EXCEPTION 'sum not through og__sum: %', s; END IF;
    s := og_cypher_sql('v', 'MATCH (z:Z) RETURN z.f * 2 AS a, collect(z.f) AS b');
    IF s !~ 'og__float_json\(' OR s ~ '::text::numeric' THEN RAISE EXCEPTION 'float output not through og__float_json: %', s; END IF;
    -- DISTINCT sums the distinct results, which the per-row SQL keeps.
    s := og_cypher_sql('v', 'UNWIND $xs AS v RETURN sum(DISTINCT v % 2) AS a');
    IF s ~ 'og__sum' THEN RAISE EXCEPTION 'DISTINCT sum went to og__sum: %', s; END IF;
    -- Declared columns compile as before.
    s := og_cypher_sql('v', 'MATCH (z:Z) RETURN z.i + 1 AS a, sum(z.i) AS b, z.i * 2 AS c');
    IF s ~ 'og__|jsonb_typeof|scale\(' THEN RAISE EXCEPTION 'typed integers changed: %', s; END IF;
    s := og_cypher_sql('v', 'MATCH (z:Z) WITH z.i AS x RETURN sum(x * 2) AS s');
    IF s ~ 'og__sum|jsonb_typeof' THEN RAISE EXCEPTION 'a typed WITH column changed: %', s; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- Arithmetic and sums over values typed at run time: both paths agree.
SELECT pg_temp.both('integers, floats, nulls',
    'UNWIND [1, 2.5, null] AS v RETURN v * 2 AS a, v + 1 AS b, v / 2 AS c, v % 2 AS d, v - 0.5 AS e',
    '{"a": 2, "b": 2, "c": 0, "d": 1, "e": 0.5} {"a": 5.0, "b": 3.5, "c": 1.25, "d": 0.5, "e": 2.0} {"a": null, "b": null, "c": null, "d": null, "e": null}');
-- Integers past int64 stay exact on the read path, as numeric did (the write
-- path computes in i64 and goes over to f64 — a difference left as it was).
SELECT pg_temp.expect('past int64 (read)', pg_temp.q('UNWIND [9223372036854775807] AS v RETURN v * 2 AS a, v + 1 AS b, v / 2 AS c, sum(v + 1) AS s'),
    '{"a": 18446744073709551614, "b": 9223372036854775808, "c": 4611686018427387903, "s": 9223372036854775808}');
SELECT pg_temp.both('by zero, powers', 'UNWIND [0, 2, -8] AS v RETURN v / 0 AS a, v % 0 AS b, v ^ 2 AS c, v ^ 0.5 AS d, 0 ^ -1 AS e',
    '{"a": null, "b": null, "c": 0.0, "d": 0.0, "e": null} {"a": null, "b": null, "c": 4.0, "d": 1.4142135623730951, "e": null} {"a": null, "b": null, "c": 64.0, "d": null, "e": null}');
SELECT pg_temp.both('+ on strings and lists', 'UNWIND [''a'', [1], 2.0, true] AS v RETURN v + ''x'' AS a',
    '{"a": "ax"} {"a": [1, "x"]} {"a": "2.0x"} {"a": "truex"}');
SELECT pg_temp.both('sums', 'UNWIND [1, 2, null, 3] AS v RETURN sum(v) AS a, sum(v * 2) AS b, sum(v / 2) AS c, sum(v * 0.5) AS d',
    '{"a": 6, "b": 12, "c": 2, "d": 3.0}');
SELECT pg_temp.both('float sums', 'UNWIND [0.1, 0.2, 0.3] AS v RETURN sum(v) AS a, sum(v + 1) AS b',
    '{"a": 0.6000000000000001, "b": 3.5999999999999996}');
-- A mix: every value added as a double, in order (the write path's f64).
SELECT pg_temp.both('mixed sum in order', 'UNWIND [9007199254740992, 1, 1, 0.5] AS v RETURN sum(v) AS a',
    '{"a": 9007199254740992.0}');
SELECT pg_temp.both('sum of nothing', 'UNWIND [] AS v RETURN sum(v) AS a, sum(v * 2.5) AS b', '{"a": 0, "b": 0}');
SELECT pg_temp.expect('big integer sum (read)', pg_temp.q('UNWIND [9223372036854775807, 9223372036854775807] AS v RETURN sum(v) AS a, sum(v - 1) AS b'),
    '{"a": 18446744073709551614, "b": 18446744073709551612}');
SELECT pg_temp.both('remainder of a large float', 'UNWIND [4.196661317882710e29] AS v RETURN v % 37.0 AS a', '{"a": 10.0}');
SELECT pg_temp.both('parameters', 'RETURN $a * $b AS a, $a + $s AS b', '{"a": 0.30000000000000004, "b": "3x"}',
    '{"a": 3, "b": 0.1, "s": "x"}');

-- ---------------------------------------------------------------------------
-- What has no real value is null on both paths: sqrt of a negative number,
-- like 0 ^ -1 and x / 0; NaN and the infinities have no JSON form.
SELECT pg_temp.both('sqrt', 'RETURN sqrt(-1) AS a, sqrt(z.i - 4) AS b, sqrt(4) AS c, sqrt(z.f - 7) AS d',
    '{"a": null, "b": null, "c": 2.0, "d": 0.0}');
SELECT pg_temp.both('NaN and infinity', 'RETURN toFloat(''NaN'') AS a, toFloat(''Infinity'') AS b, toFloat(''-Infinity'') AS c, toFloat(''1.5'') AS d',
    '{"a": null, "b": null, "c": null, "d": 1.5}');

-- ---------------------------------------------------------------------------
-- A float stays a float, an integer an integer, through CASE and coalesce.
SELECT pg_temp.both('CASE', 'RETURN CASE WHEN z.k = 1 THEN z.f ELSE 0.5 END AS a, CASE z.k WHEN 1 THEN 7.0 END AS b, CASE WHEN z.k = 2 THEN 7.0 ELSE z.i END AS c, CASE WHEN z.k = 1 THEN 7.0 ELSE z.i END AS d',
    '{"a": 7.0, "b": 7.0, "c": 3, "d": 7.0}');
SELECT pg_temp.both('coalesce', 'RETURN coalesce(z.f, 0) AS a, coalesce(null, 7.0) AS b, coalesce(z.x, z.f) AS c, coalesce(z.x, z.i, 1.5) AS d',
    '{"a": 7.0, "b": 7.0, "c": 7.0, "d": 3}');
SELECT pg_temp.both('used further', 'RETURN coalesce(z.f, 0) * 2 AS a, CASE WHEN z.k = 1 THEN 7.0 ELSE z.i END + 1 AS b, [coalesce(z.f, 0)] AS c, {m: CASE WHEN true THEN z.f ELSE 1 END} AS d',
    '{"a": 14.0, "b": 8.0, "c": [7.0], "d": {"m": 7.0}}');
SELECT pg_temp.both('carried by WITH', 'WITH z, coalesce(z.f, 0) AS c, CASE WHEN z.k = 1 THEN 2.0 ELSE 1 END AS d RETURN c AS a, d AS b, collect(c) AS e',
    '{"a": 7.0, "b": 2.0, "e": [7.0]}');
-- A key of a map carried as jsonb was read as text: ["7.0"], and coalesce
-- cast it to the other branch's bigint (an error).
SELECT pg_temp.both('map keys', 'WITH z AS m RETURN m.f AS a, [m.f] AS b, collect(m.f) AS c, coalesce(m.f, 0) AS d, coalesce(m.x, 0) + 1 AS e',
    '{"a": 7.0, "b": [7.0], "c": [7.0], "d": 7.0, "e": 1}');
SELECT pg_temp.both('lists and heads', 'RETURN [z.f, 1][0] AS a, head([z.f]) AS b, last([1, 2.0]) AS c', '{"a": 7.0, "b": 7.0, "c": 2.0}');
SELECT pg_temp.both('min and max', 'UNWIND [1, 2.0] AS v RETURN max(v) AS d, min(v) AS e', '{"d": 2.0, "e": 1}');

-- ---------------------------------------------------------------------------
-- A type error: the evaluator's words, SQLSTATE 22000, no compiled SQL.
SELECT pg_temp.both('type error', 'RETURN 1 + true AS a', 'ERR 22000 Cypher type error: cannot apply + to number and boolean');
SELECT pg_temp.both('type error of an unwound value', 'UNWIND [1, true] AS v RETURN v * 2 AS a',
    'ERR 22000 Cypher type error: cannot apply * to boolean and number');
SELECT pg_temp.both('type error of a sum', 'UNWIND [1, ''a''] AS v RETURN sum(v) AS a', 'ERR 22000 Cypher type error: cannot apply sum to string');
SELECT pg_temp.both('unary minus', 'UNWIND [''a''] AS v RETURN -v AS a', 'ERR 22000 Cypher type error: cannot apply unary - to string');

-- ---------------------------------------------------------------------------
-- A database without the helpers (SQL older than the library) compiles to
-- the CASE forms and gets the same answers; its type error is the old cast's.
BEGIN;
ALTER FUNCTION og__arith(jsonb, jsonb, int4) RENAME TO og__arith_gone;
DO $$
DECLARE s text;
BEGIN
    s := og_cypher_sql('v', 'UNWIND $xs AS v RETURN v * 2 AS a, sum(v) AS old_form');
    IF s ~ 'og__' OR s !~ 'jsonb_typeof' THEN RAISE EXCEPTION 'helpers used without og__arith: %', s; END IF;
END $$;
SELECT pg_temp.expect('old form: arithmetic and sums',
    pg_temp.q('UNWIND [1, 2.5, null, 3] AS v WITH v AS old RETURN sum(old) AS a, sum(old * 2) AS b, collect(old * 2) AS c'),
    '{"a": 6.5, "b": 13.0, "c": [2, 5.0, 6]}');
SELECT pg_temp.expect('old form: floats', pg_temp.q('MATCH (z:Z) WITH z AS old RETURN old.f * 2 AS a, coalesce(old.f, 0) AS b, collect(old.f) AS c'),
    '{"a": 14.0, "b": 7.0, "c": [7.0]}');
SELECT pg_temp.expect('old form: type error', pg_temp.q('UNWIND [1, true] AS old RETURN old * 2 AS a'),
    'ERR 22P02 invalid input syntax for type integer: "Cypher type error: cannot apply * to boolean and number" +SQL');
ROLLBACK;

\echo OG_TEST_END
