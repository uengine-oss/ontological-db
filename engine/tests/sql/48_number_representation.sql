-- How numbers come back (D43, defect E45).
--
-- Cypher has two number types: an integer comes back as an integer, a float
-- always as a float — 5.0, not 5, even when its value is whole — and a float
-- is an IEEE double, so `0.1 + 0.2` is 0.30000000000000004 wherever it is
-- computed. Before:
--   * on the read path a float8 (a float literal, a float column, a float
--     result, toFloat, avg, round, ceil, sqrt...) became jsonb through
--     `to_jsonb`, which writes a whole float as an integer: `RETURN 2.5 * 2`
--     was 5, `RETURN n.f` of 2.0 was 2, `RETURN n` showed {"f": 2};
--   * values typed only at run time (parameters, UNWIND, WITH) were computed
--     as numeric on the read path and as f64 on the write path: `$a + $b` of
--     0.1 and 0.2 was 0.3 on one and 0.30000000000000004 on the other;
--   * a bare parameter came back as a string (`RETURN $p` of 3 was "3");
--   * round, ceil, floor and sqrt were null after a write clause, and abs of
--     an integer was a float there.
-- Every check runs the same RETURN on the read path and after a write clause
-- (the probe of test 42) and wants the same, Cypher's, answer from both.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.q(q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher('v', q, params) x;
    EXCEPTION WHEN others THEN
        r := 'ERR ' || coalesce(substring(SQLERRM from 'Cypher type error: [^"]*'), left(SQLERRM, 60));
    END;
    RETURN r;
END $$;

CREATE FUNCTION pg_temp.rd(ret text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$ SELECT pg_temp.q('MATCH (z:Z) ' || ret, params) $$;
CREATE FUNCTION pg_temp.wr(ret text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$ SELECT pg_temp.q('MATCH (z:Z) SET z.t = 1 ' || ret, params) $$;

CREATE FUNCTION pg_temp.both(what text, ret text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.rd(ret, params), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.wr(ret, params), want);
END $$;

SELECT og_create_graph('v');
-- f and h are float8 columns, i an int8 column (inferred from the values).
SELECT og_cypher('v', 'CREATE (:Z {t: 0, i: 3, f: 2.0, h: 0.1})');
-- A float kept in __ext (a value of an undeclared property).
DO $$
BEGIN
    EXECUTE format('UPDATE %s SET __ext = jsonb_build_object(''e'', 4.0)',
        (SELECT storage_table FROM og_catalog.type WHERE name = 'Z'
            AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'v')));
END $$;
SELECT pg_temp.expect('f is a float8 column',
    (SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id('v', 'Z') AND name = 'f'), 'float8');

-- ---------------------------------------------------------------------------
-- Floats keep their fraction; integers stay integers.
SELECT pg_temp.both('float literals', 'RETURN 1.0 AS a, 2.5 * 2 AS b, -2.0 AS c, 4.0 / 2 AS d, 4.0 % 2 AS e',
    '{"a": 1.0, "b": 5.0, "c": -2.0, "d": 2.0, "e": 0.0}');
SELECT pg_temp.both('integer literals', 'RETURN 1 AS a, 2 * 3 AS b, 7 / 2 AS c, 7 % 2 AS d, -4 AS e',
    '{"a": 1, "b": 6, "c": 3, "d": 1, "e": -4}');
SELECT pg_temp.both('float column', 'RETURN z.f AS a, z.f * 2 AS b, z.f + z.i AS c, -z.f AS d, z.i AS e, z.i * 2 AS f',
    '{"a": 2.0, "b": 4.0, "c": 5.0, "d": -2.0, "e": 3, "f": 6}');
SELECT pg_temp.both('__ext float', 'RETURN z.e AS a, z.e * 2 AS b', '{"a": 4.0, "b": 8.0}');
SELECT pg_temp.both('parameters', 'RETURN $p AS a, $i AS b, $p * 2 AS c, $i * 2 AS d, $p / 2 AS e, -$p AS f, $s AS g',
    '{"a": 2.0, "b": 3, "c": 4.0, "d": 6, "e": 1.0, "f": -2.0, "g": "x"}', '{"p": 2.0, "i": 3, "s": "x"}');
SELECT pg_temp.both('parameter beside an integer column', 'RETURN $p + z.i AS a, z.i * $q AS b',
    '{"a": 5.0, "b": 0.30000000000000004}', '{"p": 2.0, "q": 0.1}');
SELECT pg_temp.both('functions', 'RETURN toFloat(3) AS a, toFloat(z.i) AS b, round(2.5) AS c, ceil(1.2) AS d, floor(1.8) AS e, sqrt(4) AS f, abs(-2) AS g, abs(-2.0) AS h, round(-2.5) AS i',
    '{"a": 3.0, "b": 3.0, "c": 3.0, "d": 2.0, "e": 1.0, "f": 2.0, "g": 2, "h": 2.0, "i": -3.0}');
SELECT pg_temp.both('^', 'RETURN 2 ^ 3 AS a, z.i ^ 2 AS b, $i ^ 2 AS c, z.f ^ 0.5 AS d', '{"a": 8.0, "b": 9.0, "c": 9.0, "d": 1.4142135623730951}', '{"i": 3}');
SELECT pg_temp.both('aggregates of a float column', 'RETURN sum(z.f) AS a, avg(z.f) AS b, min(z.f) AS c, max(z.f) AS d, collect(z.f) AS e, avg(z.i) AS f, sum(z.i) AS g',
    '{"a": 2.0, "b": 2.0, "c": 2.0, "d": 2.0, "e": [2.0], "f": 3.0, "g": 3}');
SELECT pg_temp.both('lists and maps', 'RETURN [z.f, 1.0, z.i, $p] AS a, {f: z.f, l: 2.0, i: z.i} AS b',
    '{"a": [2.0, 1.0, 3, 2.0], "b": {"f": 2.0, "i": 3, "l": 2.0}}', '{"p": 2.0}');
SELECT pg_temp.both('the node', 'RETURN properties(z) AS p', '{"p": {"e": 4.0, "f": 2.0, "h": 0.1, "i": 3, "t": 1}}');
SELECT pg_temp.both('through WITH', 'WITH z, 2.5 * 2 AS x, z.f AS y, $p AS w RETURN x AS a, y AS b, y * 2 AS c, w + 1 AS d',
    '{"a": 5.0, "b": 2.0, "c": 4.0, "d": 3.0}', '{"p": 2.0}');

-- One float rule: the double's arithmetic and its shortest digits, on both
-- paths, from literals, columns, parameters and unwound values alike.
SELECT pg_temp.both('0.1 + 0.2', 'RETURN 0.1 + 0.2 AS a, z.h + 0.2 AS b, $a + $b AS c, $a + 0.2 AS d, $a * 3 AS e',
    '{"a": 0.30000000000000004, "b": 0.30000000000000004, "c": 0.30000000000000004, "d": 0.30000000000000004, "e": 0.30000000000000004}',
    '{"a": 0.1, "b": 0.2}');
SELECT pg_temp.both('float %', 'RETURN 5.1 % 2 AS a, $a % 2 AS b', '{"a": 1.0999999999999996, "b": 1.0999999999999996}', '{"a": 5.1}');
SELECT pg_temp.both('big integers stay exact', 'RETURN 9007199254740993 * 1 AS a, $b * 2 AS b', '{"a": 9007199254740993, "b": 18014398509481986}',
    '{"b": 9007199254740993}');
SELECT pg_temp.expect('unwound (read)', pg_temp.q('UNWIND [1, 2.0, 0.1] AS v RETURN v AS v, v * 2 AS d, v + 0.2 AS s, v / 2 AS h'),
    '{"d": 2, "h": 0, "s": 1.2, "v": 1} {"d": 4.0, "h": 1.0, "s": 2.2, "v": 2.0} {"d": 0.2, "h": 0.05, "s": 0.30000000000000004, "v": 0.1}');
SELECT pg_temp.expect('unwound (write)', pg_temp.q('UNWIND [1, 2.0, 0.1] AS v CREATE (:W) RETURN v AS v, v * 2 AS d, v + 0.2 AS s, v / 2 AS h'),
    '{"d": 2, "h": 0, "s": 1.2, "v": 1} {"d": 4.0, "h": 1.0, "s": 2.2, "v": 2.0} {"d": 0.2, "h": 0.05, "s": 0.30000000000000004, "v": 0.1}');
SELECT pg_temp.expect('sums (read)', pg_temp.q('UNWIND [0.1, 0.2] AS v RETURN sum(v) AS s, avg(v) AS a, sum(v * 2) AS d, sum(v + 0) AS z'),
    '{"a": 0.15000000000000002, "d": 0.6000000000000001, "s": 0.30000000000000004, "z": 0.30000000000000004}');
SELECT pg_temp.expect('sums (write)', pg_temp.q('UNWIND [0.1, 0.2] AS v CREATE (:W) RETURN sum(v) AS s, avg(v) AS a, sum(v * 2) AS d, sum(v + 0) AS z'),
    '{"a": 0.15000000000000002, "d": 0.6000000000000001, "s": 0.30000000000000004, "z": 0.30000000000000004}');
SELECT pg_temp.expect('integer sums (read)', pg_temp.q('UNWIND [1, 2] AS v RETURN sum(v) AS s, avg(v) AS a, sum(v + 1) AS p, sum(v * 1.5) AS f'),
    '{"a": 1.5, "f": 4.5, "p": 5, "s": 3}');
SELECT pg_temp.expect('integer sums (write)', pg_temp.q('UNWIND [1, 2] AS v CREATE (:W) RETURN sum(v) AS s, avg(v) AS a, sum(v + 1) AS p, sum(v * 1.5) AS f'),
    '{"a": 1.5, "f": 4.5, "p": 5, "s": 3}');
SELECT pg_temp.expect('mixed sum (read)', pg_temp.q('UNWIND [1, 0.5, 2] AS v RETURN sum(v) AS s, sum(v * 2) AS d, sum(v / 0) AS z'), '{"d": 7.0, "s": 3.5, "z": 0}');
SELECT pg_temp.expect('mixed sum (write)', pg_temp.q('UNWIND [1, 0.5, 2] AS v CREATE (:W) RETURN sum(v) AS s, sum(v * 2) AS d, sum(v / 0) AS z'), '{"d": 7.0, "s": 3.5, "z": 0}');
SELECT pg_temp.expect('empty sums', pg_temp.q('MATCH (z:Z) WHERE z.t = -1 RETURN sum(z.f) AS a, sum(z.i) AS b'), '{"a": 0, "b": 0}');

-- The operator matrix over integers and floats, from parameters and from
-- literals: both paths must answer alike in every cell (the float literal
-- was left out of test 42's matrix for E45).
CREATE TEMP TABLE nums(j jsonb, lit text);
INSERT INTO nums VALUES ('1', '1'), ('-3', '-3'), ('0', '0'), ('2.0', '2.0'), ('2.5', '2.5'), ('0.1', '0.1'), ('-0.7', '-0.7');
DO $$
DECLARE c record; n int := 0; bad text := ''; p jsonb; r text; w text;
BEGIN
    FOR c IN SELECT o.op, a.j aj, b.j bj, a.lit al, b.lit bl
               FROM unnest(ARRAY['+', '-', '*', '/', '%', '^']) o(op), nums a, nums b LOOP
        p := jsonb_build_object('a', c.aj, 'b', c.bj);
        r := pg_temp.rd('RETURN $a ' || c.op || ' $b AS r', p);
        w := pg_temp.wr('RETURN $a ' || c.op || ' $b AS r', p);
        IF r IS DISTINCT FROM w THEN
            n := n + 1;
            bad := bad || format(E'\n  $a %s $b with %s, %s: read %s, write %s', c.op, c.aj, c.bj, r, w);
        END IF;
        r := pg_temp.rd('RETURN ' || c.al || ' ' || c.op || ' ' || c.bl || ' AS r');
        w := pg_temp.wr('RETURN ' || c.al || ' ' || c.op || ' ' || c.bl || ' AS r');
        IF r IS DISTINCT FROM w THEN
            n := n + 1;
            bad := bad || format(E'\n  %s %s %s: read %s, write %s', c.al, c.op, c.bl, r, w);
        END IF;
    END LOOP;
    IF n > 0 THEN
        RAISE EXCEPTION 'read and write paths disagree in % cells:%', n, bad;
    END IF;
END $$;

-- Unlabelled and hop reads, relationships, and what a write returns.
SELECT og_cypher('v', 'MATCH (z:Z) CREATE (z)-[:R {w: 3.0}]->(:Y {g: 5.0})');
SELECT pg_temp.expect('unlabelled', pg_temp.q('MATCH (m) WHERE m.g > 1 RETURN m.g AS g, m'),
    '{"g": 5.0, "m": {"g": 5.0, "_id": ' || (SELECT q::jsonb #>> '{m,_id}' FROM pg_temp.q('MATCH (m:Y) RETURN m') q) || ', "_type": "Y"}}');
SELECT pg_temp.expect('hop', pg_temp.q('MATCH (z:Z)-[r]->(y) RETURN r.w AS w, y.g AS g, properties(r) AS pr, properties(y) AS py'),
    '{"g": 5.0, "w": 3.0, "pr": {"w": 3.0}, "py": {"g": 5.0}}');
SELECT pg_temp.expect('created', pg_temp.q('CREATE (n:Y {g: 7.0}) RETURN n.g AS g, properties(n) AS p'), '{"g": 7.0, "p": {"g": 7.0}}');

-- A typed integer query compiles as before: nothing added per value.
DO $$
BEGIN
    IF og_cypher_sql('v', 'MATCH (z:Z) RETURN z.i + 1 AS a, z.i AS b, sum(z.i) AS c') ~ 'trunc|::text::numeric|scale\(' THEN
        RAISE EXCEPTION 'integer query got float formatting: %', og_cypher_sql('v', 'MATCH (z:Z) RETURN z.i + 1 AS a, z.i AS b');
    END IF;
END $$;

\echo OG_TEST_END
