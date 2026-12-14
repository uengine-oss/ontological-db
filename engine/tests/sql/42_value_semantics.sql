-- Cypher value semantics: the read path and the write path agree (D38,
-- defects E36, E37, E39, E40, E41).
--
-- A read query is compiled to SQL; a write statement evaluates its
-- expressions in Rust (cypher/eval.rs) and forms its RETURN there
-- (cypher/project.rs). The same expression must give the same answer on
-- both, and that answer is Cypher's:
--   * E36: `^` is a float, also of two integers (`2 ^ 3` is 8.0);
--   * E37: `1 + true` is a type error (the write path gave "1true"); the
--     whole operator x operand-type matrix below must agree, type errors
--     included (same message);
--   * E39: keys() and properties() list a node's or relationship's
--     properties, not `_id`, `_type`, `_src`, `_dst`;
--   * E40: after a write, WITH ... LIMIT / DISTINCT / ORDER BY / SKIP / WHERE
--     limit what continues (every row before the WITH is still written);
--     RETURN's DISTINCT, ORDER BY, SKIP and LIMIT likewise;
--   * E41: after a write, sum of integers is an integer, avg a float,
--     min/max keep the type, grouping keys group, sum of nothing is 0.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- Every row of a query as text, in the order returned; a failure as
-- "ERR <the Cypher type error>" (or the first part of the message).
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

-- The same RETURN on the read path and after a write clause.
CREATE FUNCTION pg_temp.rd(ret text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$ SELECT pg_temp.q('MATCH (z:Z) ' || ret, params) $$;
CREATE FUNCTION pg_temp.wr(ret text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$ SELECT pg_temp.q('MATCH (z:Z) SET z.t = 1 ' || ret, params) $$;

-- Both paths give `want`.
CREATE FUNCTION pg_temp.both(what text, ret text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.rd(ret, params), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.wr(ret, params), want);
END $$;

SELECT og_create_graph('v');
SELECT og_cypher('v', 'CREATE (:Z {t: 0, u: 3})');

-- ---------------------------------------------------------------------------
-- The operator x operand-type matrix, on run-time typed values (parameters)
-- and on literals: both paths must answer alike in every cell.
CREATE TEMP TABLE vals(j jsonb, lit text);
INSERT INTO vals VALUES
    ('1', '1'), ('2', '2'), ('0', '0'), ('-3', '-3'), ('2.5', '2.5'), ('"s"', '''s'''), ('""', ''''''),
    ('true', 'true'), ('false', 'false'), ('null', 'null'), ('[1]', '[1]'), ('[]', '[]'), ('{"k": 1}', '{k: 1}');
CREATE TEMP TABLE ops(op text);
INSERT INTO ops VALUES ('+'), ('-'), ('*'), ('/'), ('%'), ('^'), ('='), ('<>'), ('<'), ('<='), ('>'), ('>=');

DO $$
DECLARE c record; n int := 0; bad text := ''; p jsonb; r text; w text;
BEGIN
    FOR c IN SELECT o.op, a.j aj, b.j bj, a.lit al, b.lit bl FROM ops o, vals a, vals b LOOP
        p := jsonb_build_object('a', c.aj, 'b', c.bj);
        r := pg_temp.rd('RETURN $a ' || c.op || ' $b AS r', p);
        w := pg_temp.wr('RETURN $a ' || c.op || ' $b AS r', p);
        IF r IS DISTINCT FROM w THEN
            n := n + 1;
            bad := bad || format(E'\n  $a %s $b with %s, %s: read %s, write %s', c.op, c.aj, c.bj, r, w);
        END IF;
        -- Literals: the float literal is left out of the full matrix — a float
        -- whose value is whole is still read back as an integer from a float8
        -- (see the notes at the end); it is checked by value below.
        CONTINUE WHEN c.aj = '2.5' OR c.bj = '2.5';
        r := pg_temp.rd('RETURN ' || c.al || ' ' || c.op || ' ' || c.bl || ' AS r');
        w := pg_temp.wr('RETURN ' || c.al || ' ' || c.op || ' ' || c.bl || ' AS r');
        IF r IS DISTINCT FROM w THEN
            n := n + 1;
            bad := bad || format(E'\n  %s %s %s: read %s, write %s', c.al, c.op, c.bl, r, w);
        END IF;
    END LOOP;
    FOR c IN SELECT j, lit FROM vals LOOP
        p := jsonb_build_object('a', c.j);
        r := pg_temp.rd('RETURN -$a AS r', p);
        w := pg_temp.wr('RETURN -$a AS r', p);
        IF r IS DISTINCT FROM w THEN
            n := n + 1;
            bad := bad || format(E'\n  -$a with %s: read %s, write %s', c.j, r, w);
        END IF;
    END LOOP;
    IF n > 0 THEN
        RAISE EXCEPTION 'read and write paths disagree in % cells:%', n, bad;
    END IF;
END $$;

-- The answers themselves, one or more per operator and type class.
SELECT pg_temp.both('int arithmetic', 'RETURN $a + $b AS a, $a - $b AS b, $a * $b AS c, $a / $b AS d, $a % $b AS e',
    '{"a": 9, "b": 5, "c": 14, "d": 3, "e": 1}', '{"a": 7, "b": 2}');
SELECT pg_temp.both('float arithmetic', 'RETURN $a + $b AS a, $a * $b AS c, $a / $b AS d, $b / $a AS e',
    '{"a": 4.5, "c": 5.0, "d": 1.25, "e": 0.8}', '{"a": 2.5, "b": 2}');
SELECT pg_temp.both('E36: ^ is a float', 'RETURN $a ^ $b AS a, 2 ^ 3 AS b, z.u ^ 2 AS c, 2 ^ -1 AS d, 4 ^ 0.5 AS e',
    '{"a": 8.0, "b": 8.0, "c": 9.0, "d": 0.5, "e": 2.0}', '{"a": 2, "b": 3}');
SELECT pg_temp.both('float division keeps its fraction', 'RETURN $a / $b AS a', '{"a": 1.0}', '{"a": 2.5, "b": 2.5}');
SELECT pg_temp.both('division by zero', 'RETURN $a / $b AS a, $a % $b AS b', '{"a": null, "b": null}', '{"a": 1, "b": 0}');
SELECT pg_temp.both('E37: number + boolean', 'RETURN $a + $b AS r', 'ERR Cypher type error: cannot apply + to number and boolean', '{"a": 1, "b": true}');
SELECT pg_temp.both('E37: literal 1 + true', 'RETURN 1 + true AS r', 'ERR Cypher type error: cannot apply + to number and boolean');
SELECT pg_temp.both('string - number', 'RETURN $a - $b AS r', 'ERR Cypher type error: cannot apply - to string and number', '{"a": "s", "b": 1}');
SELECT pg_temp.both('list - number', 'RETURN [1, 2] - 1 AS r', 'ERR Cypher type error: cannot apply - to array and number');
SELECT pg_temp.both('map + number', 'RETURN {k: 1} + 1 AS r', 'ERR Cypher type error: cannot apply + to object and number');
SELECT pg_temp.both('string concatenation', 'RETURN $a + $b AS a, $a + 1 AS b, 2.5 + $a AS c, $a + true AS d, false + $a AS e',
    '{"a": "st", "b": "s1", "c": "2.5s", "d": "strue", "e": "falses"}', '{"a": "s", "b": "t"}');
SELECT pg_temp.both('list concatenation', 'RETURN $a + $b AS a, $a + 3 AS b, 0 + $a AS c, $a + ''x'' AS d',
    '{"a": [1, 2, 9], "b": [1, 2, 3], "c": [0, 1, 2], "d": [1, 2, "x"]}', '{"a": [1, 2], "b": [9]}');
SELECT pg_temp.both('null in arithmetic', 'RETURN $a + 1 AS a, $b + $a AS b, $a + ''x'' AS c, -$a AS d',
    '{"a": null, "b": null, "c": null, "d": null}', '{"a": null, "b": [1]}');
SELECT pg_temp.both('unary minus', 'RETURN -$a AS a, -$b AS b', '{"a": -7, "b": -2.5}', '{"a": 7, "b": 2.5}');
SELECT pg_temp.both('unary minus of a string', 'RETURN -$a AS r', 'ERR Cypher type error: cannot apply unary - to string', '{"a": "s"}');
SELECT pg_temp.both('equality', 'RETURN $a = $b AS a, $a = 1.0 AS b, $a = ''1'' AS c, $a <> $c AS d, $a = $n AS e, $n = $n AS f',
    '{"a": true, "b": true, "c": false, "d": true, "e": null, "f": null}', '{"a": 1, "b": 1, "c": "1", "n": null}');
SELECT pg_temp.both('ordering', 'RETURN $a < $b AS a, $c < $d AS b, $a < $c AS c, $e < $f AS d, $a < $n AS e, $a >= 9 AS f',
    '{"a": false, "b": true, "c": null, "d": true, "e": null, "f": true}',
    '{"a": 10, "b": 9, "c": "10", "d": "9", "e": false, "f": true, "n": null}');

-- Declared columns.
SELECT og_cypher('v', 'CREATE (:T {i: 2, f: 2.5, s: ''s'', b: true})');
SELECT pg_temp.expect('typed ^ (read)', pg_temp.q('MATCH (n:T) RETURN n.i ^ 2 AS a, n.f ^ 2 AS b, n.i / n.f AS c, n.f + n.i AS d, n.s + n.b AS e, n.s + n.i AS f'),
    '{"a": 4.0, "b": 6.25, "c": 0.8, "d": 4.5, "e": "strue", "f": "s2"}');
SELECT pg_temp.expect('typed ^ (write)', pg_temp.q('MATCH (n:T) SET n.i = n.i RETURN n.i ^ 2 AS a, n.f ^ 2 AS b, n.i / n.f AS c, n.f + n.i AS d, n.s + n.b AS e, n.s + n.i AS f'),
    '{"a": 4.0, "b": 6.25, "c": 0.8, "d": 4.5, "e": "strue", "f": "s2"}');
SELECT pg_temp.expect('typed number + boolean (read)', pg_temp.q('MATCH (n:T) RETURN n.i + n.b AS r'), 'ERR Cypher type error: cannot apply + to number and boolean');
SELECT pg_temp.expect('typed number + boolean (write)', pg_temp.q('MATCH (n:T) SET n.i = n.i RETURN n.i + n.b AS r'), 'ERR Cypher type error: cannot apply + to number and boolean');
SELECT pg_temp.expect('typed string - number (read)', pg_temp.q('MATCH (n:T) RETURN n.s - n.i AS r'), 'ERR Cypher type error: cannot apply - to string and number');
SELECT pg_temp.expect('typed string - number (write)', pg_temp.q('MATCH (n:T) SET n.i = n.i RETURN n.s - n.i AS r'), 'ERR Cypher type error: cannot apply - to string and number');
-- A type error in a SET is raised, not stored (it stored "2true").
SELECT pg_temp.expect('SET of a type error', pg_temp.q('MATCH (n:T) SET n.x = n.i + true RETURN n.x AS r'), 'ERR Cypher type error: cannot apply + to number and boolean');
SELECT pg_temp.expect('nothing was stored', pg_temp.q('MATCH (n:T) RETURN n.x AS r'), '{"r": null}');

-- ---------------------------------------------------------------------------
-- E41: aggregates, over the same values on both paths.
CREATE FUNCTION pg_temp.agg(what text, xs jsonb, ret text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q('UNWIND $xs AS x ' || ret, jsonb_build_object('xs', xs)), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.q('UNWIND $xs AS x CREATE (:W) ' || ret, jsonb_build_object('xs', xs)), want);
END $$;
SELECT pg_temp.agg('integers', '[1, 2, 3, 4]', 'RETURN sum(x) AS s, avg(x) AS a, min(x) AS mi, max(x) AS ma, count(x) AS c, count(*) AS n',
    '{"a": 2.5, "c": 4, "n": 4, "s": 10, "ma": 4, "mi": 1}');
SELECT pg_temp.agg('E41: integer sum', '[1, 2, 3]', 'RETURN sum(x) AS s, avg(x) AS a', '{"a": 2.0, "s": 6}');
SELECT pg_temp.agg('mixed numbers', '[1, 2.5, 0.5]', 'RETURN sum(x) AS s, avg(x) AS a, min(x) AS mi, max(x) AS ma', '{"a": 1.3333333333333333, "s": 4.0, "ma": 2.5, "mi": 0.5}');
SELECT pg_temp.agg('nulls are skipped', '[1, null, 3]', 'RETURN sum(x) AS s, avg(x) AS a, count(x) AS c, count(*) AS n, collect(x) AS l',
    '{"a": 2.0, "c": 2, "l": [1, 3], "n": 3, "s": 4}');
SELECT pg_temp.agg('min/max mixed', '[1, "a", true, 0.5, "b", null]', 'RETURN min(x) AS mi, max(x) AS ma', '{"ma": 1, "mi": "a"}');
SELECT pg_temp.agg('distinct', '[1, 2, 2, 3, 3]', 'RETURN count(DISTINCT x) AS c, sum(DISTINCT x) AS s, collect(DISTINCT x) AS l',
    '{"c": 3, "l": [1, 2, 3], "s": 6}');
SELECT pg_temp.agg('of an expression', '[1, 2, 3]', 'RETURN sum(x * 2) AS s, sum(x ^ 2) AS p, count(*) + 1 AS c', '{"c": 4, "p": 14.0, "s": 12}');
SELECT pg_temp.agg('grouped', '[[1, "a"], [2, "a"], [5, "b"]]', 'RETURN x[1] AS k, sum(x[0]) AS s, count(*) AS c ORDER BY k',
    '{"c": 2, "k": "a", "s": 3} {"c": 1, "k": "b", "s": 5}');
SELECT pg_temp.expect('sum of nothing (read)', pg_temp.q('MATCH (n:T) WHERE n.i > 100 RETURN sum(n.i) AS s, avg(n.i) AS a, count(*) AS c, collect(n.i) AS l, min(n.i) AS m'),
    '{"a": null, "c": 0, "l": [], "m": null, "s": 0}');
SELECT pg_temp.expect('sum of nothing (write)', pg_temp.q('MATCH (n:T) WHERE n.i > 100 SET n.y = 1 RETURN sum(n.i) AS s, avg(n.i) AS a, count(*) AS c, collect(n.i) AS l, min(n.i) AS m'),
    '{"a": null, "c": 0, "l": [], "m": null, "s": 0}');
SELECT og_cypher('v', 'UNWIND range(1, 1000) AS i CREATE (:S {i: i, g: i % 3})');
SELECT pg_temp.expect('E41: 1..1000 (read)', pg_temp.q('MATCH (n:S) RETURN sum(n.i) AS s, avg(n.i) AS a, max(n.i) AS m'), '{"a": 500.5, "m": 1000, "s": 500500}');
SELECT pg_temp.expect('E41: 1..1000 (write)', pg_temp.q('MATCH (n:S) SET n.t = 1 RETURN sum(n.i) AS s, avg(n.i) AS a, max(n.i) AS m'), '{"a": 500.5, "m": 1000, "s": 500500}');
SELECT pg_temp.expect('typed avg (read)', pg_temp.q('MATCH (n:S) WHERE n.i < 4 RETURN avg(n.i) AS a, sum(n.i) AS s'), '{"a": 2.0, "s": 6}');
SELECT pg_temp.expect('typed avg (write)', pg_temp.q('MATCH (n:S) WHERE n.i < 4 SET n.t = 1 RETURN avg(n.i) AS a, sum(n.i) AS s'), '{"a": 2.0, "s": 6}');
SELECT pg_temp.expect('grouping keys (read)', pg_temp.q('MATCH (n:S) RETURN n.g AS g, count(*) AS c, sum(n.i) AS s ORDER BY g'),
    '{"c": 333, "g": 0, "s": 166833} {"c": 334, "g": 1, "s": 167167} {"c": 333, "g": 2, "s": 166500}');
SELECT pg_temp.expect('grouping keys (write)', pg_temp.q('MATCH (n:S) SET n.t = 2 RETURN n.g AS g, count(*) AS c, sum(n.i) AS s ORDER BY g'),
    '{"c": 333, "g": 0, "s": 166833} {"c": 334, "g": 1, "s": 167167} {"c": 333, "g": 2, "s": 166500}');
SELECT pg_temp.expect('sum of a string (write)', pg_temp.q('UNWIND [1, ''a''] AS x CREATE (:W) RETURN sum(x) AS s'), 'ERR Cypher type error: cannot apply sum to string');

-- ---------------------------------------------------------------------------
-- E39: keys() and properties() are the properties.
SELECT og_cypher('v', 'CREATE (:K {a: 1, bb: ''x''})-[:R {w: 2}]->(:K {a: 2})');
SELECT pg_temp.expect('keys/properties (read)',
    pg_temp.q('MATCH (n:K {a: 1})-[r:R]->() RETURN keys(n) AS kn, keys(r) AS kr, properties(n) AS pn, properties(r) AS pr, n{.*} AS mn, r{.*} AS mr'),
    '{"kn": ["a", "bb"], "kr": ["w"], "mn": {"a": 1, "bb": "x"}, "mr": {"w": 2}, "pn": {"a": 1, "bb": "x"}, "pr": {"w": 2}}');
SELECT pg_temp.expect('keys/properties (write)',
    pg_temp.q('MATCH (n:K {a: 1})-[r:R]->() SET n.a = 1 RETURN keys(n) AS kn, keys(r) AS kr, properties(n) AS pn, properties(r) AS pr, n{.*} AS mn, r{.*} AS mr'),
    '{"kn": ["a", "bb"], "kr": ["w"], "mn": {"a": 1, "bb": "x"}, "mr": {"w": 2}, "pn": {"a": 1, "bb": "x"}, "pr": {"w": 2}}');
SELECT pg_temp.expect('through WITH (read)', pg_temp.q('MATCH (n:K {a: 1})-[r:R]->() WITH n, r RETURN keys(n) AS kn, properties(r) AS pr'),
    '{"kn": ["a", "bb"], "pr": {"w": 2}}');
SELECT pg_temp.both('of a map', 'RETURN keys({a: 1, b: 2}) AS k, keys($m) AS p, properties({b: 2}) AS q',
    '{"k": ["a", "b"], "p": ["x", "yy"], "q": {"b": 2}}', '{"m": {"yy": 1, "x": 2}}');
-- collect() skips nulls: an OPTIONAL MATCH miss, a missing property.
SELECT pg_temp.expect('collect skips nulls (read)', pg_temp.q('MATCH (n:K) OPTIONAL MATCH (n)-[:R]->(m) RETURN collect(m.a) AS l, collect(n.bb) AS b, count(m) AS c'),
    '{"b": ["x"], "c": 1, "l": [2]}');
SELECT pg_temp.expect('collect skips nulls (write)', pg_temp.q('MATCH (n:K) OPTIONAL MATCH (n)-[:R]->(m) SET n.a = n.a RETURN collect(m.a) AS l, collect(n.bb) AS b, count(m) AS c'),
    '{"b": ["x"], "c": 1, "l": [2]}');
-- A returned node keeps its identity fields: that is the wire format.
DO $$ BEGIN
    IF NOT (SELECT bool_and(r->'n' ? '_id' AND r->'n' ? '_type') FROM og_cypher('v', 'MATCH (n:K {a: 1}) RETURN n') r) THEN
        RAISE EXCEPTION 'RETURN n lost its identity fields';
    END IF;
END $$;

-- ---------------------------------------------------------------------------
-- E40: WITH after a write limits what continues; RETURN's modifiers apply.
SELECT og_cypher('v', 'UNWIND range(1, 5) AS i CREATE (:L {i: i, g: i % 2})');
SELECT pg_temp.expect('WITH LIMIT', pg_temp.q('MATCH (n:L) SET n.x = 1 WITH n ORDER BY n.i LIMIT 1 SET n.y = 2 RETURN n.i AS i, n.y AS y'), '{"i": 1, "y": 2}');
SELECT pg_temp.expect('x on all, y on one', pg_temp.q('MATCH (n:L) RETURN count(n.x) AS x, count(n.y) AS y'), '{"x": 5, "y": 1}');
SELECT pg_temp.expect('WITH SKIP', pg_temp.q('MATCH (n:L) SET n.x = 2 WITH n ORDER BY n.i DESC SKIP 3 RETURN n.i AS i, n.x AS x'), '{"i": 2, "x": 2} {"i": 1, "x": 2}');
SELECT pg_temp.expect('WITH DISTINCT', pg_temp.q('MATCH (n:L) SET n.x = 3 WITH DISTINCT n.g AS g RETURN g ORDER BY g'), '{"g": 0} {"g": 1}');
SELECT pg_temp.expect('WITH WHERE', pg_temp.q('MATCH (n:L) SET n.x = 4 WITH n WHERE n.i > 3 SET n.z = 1 RETURN n.i AS i ORDER BY i'), '{"i": 4} {"i": 5}');
SELECT pg_temp.expect('z on two', pg_temp.q('MATCH (n:L) RETURN count(n.z) AS z, sum(n.x) AS x'), '{"x": 20, "z": 2}');
SELECT pg_temp.expect('WITH aggregate', pg_temp.q('MATCH (n:L) SET n.x = 5 WITH n.g AS g, count(*) AS c RETURN g, c ORDER BY g'), '{"c": 2, "g": 0} {"c": 3, "g": 1}');
SELECT pg_temp.expect('WITH ORDER BY LIMIT WHERE', pg_temp.q('MATCH (n:L) SET n.x = 6 WITH n ORDER BY n.i LIMIT 3 WHERE n.i > 1 RETURN n.i AS i'), '{"i": 2} {"i": 3}');
SELECT pg_temp.expect('RETURN ORDER BY LIMIT', pg_temp.q('MATCH (n:L) SET n.x = 7 RETURN n.i AS i ORDER BY i DESC LIMIT 2'), '{"i": 5} {"i": 4}');
SELECT pg_temp.expect('RETURN DISTINCT', pg_temp.q('MATCH (n:L) SET n.x = 8 RETURN DISTINCT n.g AS g ORDER BY g'), '{"g": 0} {"g": 1}');
SELECT pg_temp.expect('RETURN SKIP', pg_temp.q('MATCH (n:L) SET n.x = 9 RETURN n.i AS i ORDER BY n.i SKIP 4'), '{"i": 5}');
SELECT pg_temp.expect('LIMIT parameter', pg_temp.q('MATCH (n:L) SET n.x = 10 WITH n ORDER BY n.i LIMIT $k RETURN collect(n.i) AS l', '{"k": 2}'), '{"l": [1, 2]}');
SELECT pg_temp.expect('every row written', pg_temp.q('MATCH (n:L) RETURN collect(DISTINCT n.x) AS x'), '{"x": [10]}');
-- A row-by-row WITH sees each row's write as it happens.
SELECT pg_temp.expect('pipelined WITH', pg_temp.q('UNWIND [1, 2, 3] AS i MATCH (n:L {i: 1}) SET n.c = coalesce(n.c, 0) + i WITH n, i RETURN n.c AS c'),
    '{"c": 1} {"c": 3} {"c": 6}');

\echo OG_TEST_END
