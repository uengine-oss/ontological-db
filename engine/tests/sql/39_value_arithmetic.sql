-- Arithmetic and string operators on values typed only at run time (D34, defect E32).
--
-- A value that crossed UNWIND or WITH, a key of such a map (`row.a`), a list
-- element (`xs[0]`) or a parameter is jsonb: the compiler does not know its
-- type. `UNWIND [1,2,3] AS v RETURN v + 1` compiled to list concatenation
-- ([1, 1]); `sum(v)`, `avg(v)`, `min(v)`, `max(v)` failed (no sum(jsonb));
-- `-v` had no operator; `UNWIND [1.5] AS v … v * 2` cast 1.5 to bigint and
-- failed; `RETURN 'a' + 'b'` was "operator is not unique".
-- Now such operations are dispatched on the JSON type at run time:
--   * number op number is a number, kept exact (`1.5 * 2` is 3.0, `1 + 2`
--     is 3); `/` of two integers divides as integers, toward zero; `^` is a
--     float (8.0, not 8, since D38);
--   * `+` concatenates strings (also a string with a number) and lists;
--   * null propagates; any other pairing is a Cypher type error;
--   * sum of integers is an integer, avg a float, min/max over mixed kinds;
--   * comparisons between such values compare like with like.
-- Declared columns and literals keep their plain SQL (checked on the SQL).
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- Every row of a query, as text, in the order returned.
CREATE FUNCTION pg_temp.q(q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$
    SELECT coalesce(string_agg(r::text, ' '), '') FROM og_cypher('v', q, params) r
$$;

CREATE FUNCTION pg_temp.expect_fail(q text, pattern text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
DECLARE failed bool := false; msg text;
BEGIN
    BEGIN
        PERFORM count(*) FROM og_cypher('v', q, params);
    EXCEPTION WHEN others THEN
        failed := true; msg := SQLERRM;
    END;
    IF NOT failed THEN
        RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
    END IF;
    IF msg NOT LIKE pattern THEN
        RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
    END IF;
END $$;

SELECT og_create_graph('v');
SELECT og_cypher('v', 'UNWIND [1, 2, 3] AS i CREATE (:P {p_id: i, name: ''p'' + toString(i), w: i * 1.5})');

-- Numbers.
SELECT pg_temp.expect('v + 1', pg_temp.q('UNWIND [1, 2, 3] AS v RETURN v + 1 AS r'), '{"r": 2} {"r": 3} {"r": 4}');
SELECT pg_temp.expect('1 + v', pg_temp.q('UNWIND [1] AS v RETURN 1 + v AS r'), '{"r": 2}');
SELECT pg_temp.expect('int ops', pg_temp.q('UNWIND [7] AS v RETURN v - 10 AS a, v * 2 AS b, v / 2 AS c, v % 4 AS d, v ^ 2 AS e, -v AS f'),
    '{"a": -3, "b": 14, "c": 3, "d": 3, "e": 49.0, "f": -7}');
SELECT pg_temp.expect('negative int division', pg_temp.q('UNWIND [-7] AS v RETURN v / 2 AS a, v % 3 AS b'), '{"a": -3, "b": -1}');
SELECT pg_temp.expect('float ops', pg_temp.q('UNWIND [1.5] AS v RETURN v + 1 AS a, v * 2 AS b, v / 2 AS c, -v AS d, v - 0.5 AS e'),
    '{"a": 2.5, "b": 3.0, "c": 0.75, "d": -1.5, "e": 1.0}');
SELECT pg_temp.expect('int / float literal', pg_temp.q('UNWIND [7] AS v RETURN v / 2.0 AS a, 7.0 / v AS b'), '{"a": 3.5, "b": 1.0}');
SELECT pg_temp.expect('int and float', pg_temp.q('UNWIND [[1, 2.5]] AS p RETURN p[0] + p[1] AS a, p[0] / p[1] AS b'), '{"a": 3.5, "b": 0.4}');
SELECT pg_temp.expect('division by zero', pg_temp.q('UNWIND [0] AS z RETURN 1 / z AS a, 1.5 / z AS b, 3 % z AS c'), '{"a": null, "b": null, "c": null}');
SELECT pg_temp.expect('nested', pg_temp.q('UNWIND [1, 2] AS v RETURN (v + 1) * 2 AS r, -(v - 3) AS s'), '{"r": 4, "s": 2} {"r": 6, "s": 1}');

-- Strings and lists with +.
SELECT pg_temp.expect('literal strings', pg_temp.q('RETURN ''a'' + ''b'' AS r, ''a'' + 1 AS s, 2 + ''b'' AS t'), '{"r": "ab", "s": "a1", "t": "2b"}');
SELECT pg_temp.expect('string values', pg_temp.q('UNWIND [''a''] AS v RETURN v + ''b'' AS r, v + 1 AS s, 1.5 + v AS t'), '{"r": "ab", "s": "a1", "t": "1.5a"}');
SELECT pg_temp.expect('string chain', pg_temp.q('WITH ''a'' AS s RETURN s + ''b'' + ''c'' AS r'), '{"r": "abc"}');
SELECT pg_temp.expect('list values', pg_temp.q('UNWIND [[1, 2]] AS v RETURN v + 3 AS a, 0 + v AS b, v + [9] AS c, [9] + v AS d, v + v AS e'),
    '{"a": [1, 2, 3], "b": [0, 1, 2], "c": [1, 2, 9], "d": [9, 1, 2], "e": [1, 2, 1, 2]}');
SELECT pg_temp.expect('collect + collect stays', pg_temp.q('MATCH (n:P) RETURN collect(n.p_id) + collect(n.p_id) AS r'), '{"r": [1, 2, 3, 1, 2, 3]}');
SELECT pg_temp.expect('declared text column', pg_temp.q('MATCH (n:P {p_id: 1}) RETURN n.name + ''!'' AS a, n.name + n.p_id AS b'), '{"a": "p1!", "b": "p11"}');

SELECT pg_temp.expect('string functions', pg_temp.q('UNWIND [''ab ''] AS v RETURN toUpper(v) AS u, trim(v) AS t, replace(v, ''a'', ''x'') AS r, split(v, ''b'') AS s, substring(v, 1) AS b'),
    '{"b": "b ", "r": "xb ", "s": ["a", " "], "t": "ab", "u": "AB "}');

-- null propagates.
SELECT pg_temp.expect('null', pg_temp.q('UNWIND [null] AS v RETURN v + 1 AS a, v * 2 AS b, -v AS c, v + ''x'' AS d, v + 1 IS NULL AS e'),
    '{"a": null, "b": null, "c": null, "d": null, "e": true}');
SELECT pg_temp.expect('missing key', pg_temp.q('UNWIND [{b: 1}] AS row RETURN row.a + 1 AS r'), '{"r": null}');

-- Anything else is a Cypher type error.
SELECT pg_temp.expect_fail('UNWIND [true] AS v RETURN v + 1 AS r', '%Cypher type error: cannot apply + to boolean and number%');
SELECT pg_temp.expect_fail('UNWIND [{a: 1}] AS v RETURN v * 2 AS r', '%Cypher type error: cannot apply * to object and number%');
SELECT pg_temp.expect_fail('UNWIND [''a''] AS v RETURN v - 1 AS r', '%Cypher type error: cannot apply - to string and number%');
SELECT pg_temp.expect_fail('UNWIND [''a''] AS v RETURN -v AS r', '%Cypher type error: cannot apply unary - to string%');

-- Aggregates. (D38: an average is a float, `^` is a float, and min/max over
-- mixed values follow Cypher's order — strings before numbers.)
SELECT pg_temp.expect('aggregates of ints', pg_temp.q('UNWIND [1, 2, 3] AS v RETURN sum(v) AS s, avg(v) AS a, min(v) AS mi, max(v) AS ma'),
    '{"a": 2.0, "s": 6, "ma": 3, "mi": 1}');
SELECT pg_temp.expect('sum of mixed numbers', pg_temp.q('UNWIND [1, 2.5] AS v RETURN sum(v) AS s, avg(v) AS a'), '{"a": 1.75, "s": 3.5}');
SELECT pg_temp.expect('sum of an expression', pg_temp.q('UNWIND [1, 2, 3] AS v RETURN sum(v * 2) AS s, sum(DISTINCT v % 2) AS d'), '{"d": 1, "s": 12}');
SELECT pg_temp.expect('min/max strings', pg_temp.q('UNWIND [''b'', ''a'', ''c''] AS v RETURN min(v) AS mi, max(v) AS ma'), '{"ma": "c", "mi": "a"}');
SELECT pg_temp.expect('min/max mixed', pg_temp.q('UNWIND [1, 2.5, ''a'', null] AS v RETURN min(v) AS mi, max(v) AS ma'), '{"ma": 2.5, "mi": "a"}');
SELECT pg_temp.expect('nulls skipped', pg_temp.q('UNWIND [1, null, 3] AS v RETURN sum(v) AS s, avg(v) AS a, count(v) AS c'), '{"a": 2.0, "c": 2, "s": 4}');
SELECT pg_temp.expect('grouped', pg_temp.q('UNWIND [[''x'', 1], [''x'', 2], [''y'', 5]] AS p RETURN p[0] AS k, sum(p[1]) AS s ORDER BY k'),
    '{"k": "x", "s": 3} {"k": "y", "s": 5}');
SELECT pg_temp.expect('declared column aggregates', pg_temp.q('MATCH (n:P) RETURN sum(n.p_id) AS s, max(n.w) AS m'), '{"m": 4.5, "s": 6}');

-- Comparisons between such values.
SELECT pg_temp.expect('v > 1', pg_temp.q('UNWIND [1.5, 1, ''2''] AS v WITH v WHERE v > 1 RETURN v'), '{"v": 1.5}');
SELECT pg_temp.expect('v = 1', pg_temp.q('UNWIND [1, ''1'', 1.0] AS v WITH v WHERE v = 1 RETURN v'), '{"v": 1} {"v": 1.0}');
SELECT pg_temp.expect('v < string', pg_temp.q('UNWIND [''a'', ''c'', 1] AS v WITH v WHERE v < ''b'' RETURN v'), '{"v": "a"}');
SELECT pg_temp.expect('v + 1 > 2', pg_temp.q('UNWIND [1, 2, 3] AS v WITH v WHERE v + 1 > 2 RETURN v'), '{"v": 2} {"v": 3}');
SELECT pg_temp.expect('ORDER BY v + 1', pg_temp.q('UNWIND [3, 1, 2] AS v RETURN v ORDER BY v + 1 DESC'), '{"v": 3} {"v": 2} {"v": 1}');

-- WITH-projected property values, parameters, map keys and list elements.
SELECT pg_temp.expect('with property', pg_temp.q('MATCH (n:P) WITH n.p_id AS x, n.w AS w RETURN x + 1 AS a, w * 2 AS b ORDER BY a'),
    '{"a": 2, "b": 3.0} {"a": 3, "b": 6.0} {"a": 4, "b": 9.0}');
SELECT pg_temp.expect('with aggregate', pg_temp.q('MATCH (n:P) WITH count(n) AS c RETURN c * 10 AS r'), '{"r": 30}');
SELECT pg_temp.expect('params', pg_temp.q('RETURN $x + 1 AS a, $x * 2 AS b, -$x AS c, $x / 2 AS d', '{"x": 7}'), '{"a": 8, "b": 14, "c": -7, "d": 3}');
SELECT pg_temp.expect('float param', pg_temp.q('RETURN $x + 1 AS a, $x / 2 AS b', '{"x": 1.5}'), '{"a": 2.5, "b": 0.75}');
SELECT pg_temp.expect('string param', pg_temp.q('RETURN $x + 1 AS a', '{"x": "a"}'), '{"a": "a1"}');
SELECT pg_temp.expect('missing param', pg_temp.q('RETURN $x + 1 AS a'), '{"a": null}');
SELECT pg_temp.expect('param against a column', pg_temp.q('MATCH (n:P) WHERE n.p_id = $x + 1 RETURN n.p_id AS r', '{"x": 1}'), '{"r": 2}');
SELECT pg_temp.expect('map keys', pg_temp.q('UNWIND $rows AS row RETURN row.a + 1 AS r', '{"rows": [{"a": 1}, {"a": 2.5}]}'), '{"r": 2} {"r": 3.5}');
SELECT pg_temp.expect('map literal key', pg_temp.q('WITH {a: 1} AS m RETURN m.a * 3 AS r'), '{"r": 3}');
SELECT pg_temp.expect('list elements', pg_temp.q('WITH [1, 2, 3] AS xs RETURN xs[0] + 1 AS a, head(xs) * 2 AS b, last(xs) - xs[1] AS c'), '{"a": 2, "b": 2, "c": 1}');
SELECT pg_temp.expect('matched by an unwound sum', pg_temp.q('UNWIND [1, 2] AS v MATCH (n:P) WHERE n.p_id = v + 1 RETURN n.p_id AS r ORDER BY r'), '{"r": 2} {"r": 3}');
SELECT pg_temp.expect('range', pg_temp.q('UNWIND range(1, 5) AS v RETURN sum(v + 1) AS s, count(*) AS c'), '{"c": 5, "s": 20}');
SELECT pg_temp.expect('range step', pg_temp.q('RETURN range(0, 10, 5) AS a, range(3, 1) AS b'), '{"a": [0, 5, 10], "b": []}');

-- Declared columns and literals keep plain SQL.
DO $$ BEGIN
    IF og_cypher_sql('v', 'MATCH (n:P) RETURN n.p_id + 1 AS a, n.w * 2 AS b, sum(n.p_id) AS s') LIKE '%jsonb_typeof%' THEN
        RAISE EXCEPTION 'declared columns compile to run-time dispatch: %',
            og_cypher_sql('v', 'MATCH (n:P) RETURN n.p_id + 1 AS a, n.w * 2 AS b, sum(n.p_id) AS s');
    END IF;
    IF og_cypher_sql('v', 'RETURN 1 + 2 AS a, 7 / 2 AS b') LIKE '%jsonb_typeof%' THEN
        RAISE EXCEPTION 'literals compile to run-time dispatch';
    END IF;
END $$;
SELECT pg_temp.expect('declared column arithmetic', pg_temp.q('MATCH (n:P) WHERE n.p_id < 3 RETURN n.p_id + 1 AS a, n.w * 2 AS b, n.p_id / 2 AS c ORDER BY a'),
    '{"a": 2, "b": 3.0, "c": 0} {"a": 3, "b": 6.0, "c": 1}');
SELECT pg_temp.expect('literal arithmetic', pg_temp.q('RETURN 1 + 2 AS r, 7 / 2 AS d, 2 ^ 3 AS p'), '{"d": 3, "p": 8.0, "r": 3}');

\echo OG_TEST_END
