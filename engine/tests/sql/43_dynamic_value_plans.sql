-- The plans behind values typed only at run time, made cheaper with the same answers (D41).
--
-- D33 and D34 made unlabelled properties, WITH columns and UNWIND values
-- compare, sort and compute by their JSON value. That cost:
--   * `ORDER BY m.x` on an unlabelled node sorted on a type rank and a jsonb,
--     each re-reading the value (a flattened `to_jsonb(column)`) per key per
--     row — now the value is read once under an `OFFSET 0` fence and sorted on
--     a numeric key first, then the rank, a text key and the jsonb; with a
--     LIMIT the result rows are built only for the rows kept;
--   * a WITH column lost its SQL type, so `WITH n.p_id AS x RETURN sum(x * 2)`
--     went through the per-row jsonb_typeof CASE — now an integer, text or
--     bool WITH column remembers its type: the arithmetic is the number arm
--     alone and an ORDER BY on it a single typed key; a property crosses WITH
--     without a second to_jsonb;
--   * run-time arithmetic that can only be a number is returned as the
--     numeric, without a jsonb per row;
--   * `m.x < 5000` and `{x: 'p7'}` on an unlabelled node read the property in
--     each union branch as a number / a string (an integer or text column
--     as it is), instead of building its jsonb.
-- This file pins those SQL shapes and checks the answers against what the
-- engine gave before (mixed types, __ext over a declared column, JSON null,
-- missing values, lists, ties, SKIP/LIMIT, DISTINCT, grouping).
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The rows of q on graph u, in the order returned, space-separated.
CREATE FUNCTION pg_temp.rows(q text, want text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE got text;
BEGIN
    SELECT string_agg(r::text, ' ' ORDER BY o) INTO got
      FROM og_cypher('u', q) WITH ORDINALITY AS x(r, o);
    PERFORM pg_temp.expect(q, got, want);
END $$;

-- Whether the compiled SQL of q contains (or, with must = false, lacks) s.
CREATE FUNCTION pg_temp.sql_has(q text, s text, must bool DEFAULT true) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE c text := og_cypher_sql('u', q);
BEGIN
    IF (position(s IN c) > 0) IS DISTINCT FROM must THEN
        RAISE EXCEPTION 'compiled SQL of % % [%]:%', q,
            CASE WHEN must THEN 'lacks' ELSE 'has' END, s, c;
    END IF;
END $$;

-- x is bigint on A, text on B, float on C, boolean on D, a list (kept in
-- __ext) on E; G has no x; A has one node without x.
SELECT og_create_graph('u');
SELECT og_cypher('u', 'CREATE (:A {x: 1, k: 1}), (:A {x: 2, k: 2}), (:A {x: 10, k: 3}), (:A {x: -3, k: 14}), (:A {k: 15})');
SELECT og_cypher('u', 'CREATE (:B {x: ''1'', k: 4}), (:B {x: ''abc'', k: 5}), (:B {x: ''10'', k: 6}), (:B {x: '''', k: 16})');
SELECT og_cypher('u', 'CREATE (:C {x: 1.0, k: 7}), (:C {x: 2.5, k: 8})');
SELECT og_cypher('u', 'CREATE (:D {x: true, k: 9}), (:D {x: false, k: 10})');
SELECT og_cypher('u', 'CREATE (:E {x: [1, 2], k: 11}), (:E {x: [], k: 17})');
SELECT og_cypher('u', 'CREATE (:G {k: 13})');
-- __ext over the declared column: one A holds a string, one A a JSON null,
-- one B a number.
DO $$
DECLARE a text := (SELECT storage_table FROM og_catalog.type t JOIN og_catalog.graph g USING (graph_id)
                    WHERE g.name = 'u' AND t.name = 'A');
        b text := (SELECT storage_table FROM og_catalog.type t JOIN og_catalog.graph g USING (graph_id)
                    WHERE g.name = 'u' AND t.name = 'B');
BEGIN
    EXECUTE format('UPDATE %s SET __ext = jsonb_build_object(''x'', ''zz'') WHERE p_k = 2', a);
    EXECUTE format('UPDATE %s SET __ext = jsonb_build_object(''x'', null) WHERE p_k = 3', a);
    EXECUTE format('UPDATE %s SET __ext = jsonb_build_object(''x'', 7.5) WHERE p_k = 6', b);
END $$;

-- The SQL shapes.
DO $$
BEGIN
    -- Unlabelled ORDER BY: the value once, fenced, numeric key first.
    PERFORM pg_temp.sql_has('MATCH (m) RETURN m.x ORDER BY m.x', 'OFFSET 0');
    PERFORM pg_temp.sql_has('MATCH (m) RETURN m.x ORDER BY m.x', 'THEN (t.c0)::numeric WHEN ''string'' THEN ''-Infinity''');
    PERFORM pg_temp.sql_has('MATCH (m) RETURN m.x ORDER BY m.x', 'THEN t.c0 #>> ''{}'' END)');
    -- ... and with a LIMIT the rows are built above the cut.
    PERFORM pg_temp.sql_has('MATCH (m) RETURN m.x ORDER BY m.x DESC LIMIT 3', E'SELECT * FROM (\nSELECT');
    -- A typed WITH column: no CASE on jsonb_typeof, a typed sort key.
    PERFORM pg_temp.sql_has('MATCH (n:A) WITH n.x AS x RETURN sum(x * 2)', 'jsonb_typeof', false);
    PERFORM pg_temp.sql_has('MATCH (n:A) WITH n.x AS x RETURN x ORDER BY x', '(w2."x")::int8 AS o0');
    PERFORM pg_temp.sql_has('MATCH (n:B) WITH n.x AS s RETURN s ORDER BY s', '(w2."s" #>> ''{}'') AS o0');
    PERFORM pg_temp.sql_has('MATCH (n:A) WITH n.x AS x RETURN x', 'to_jsonb(t.c0)', false);
    -- Run-time arithmetic that can only be a number is returned as one.
    PERFORM pg_temp.sql_has('UNWIND [1] AS v RETURN v * 2 AS r', 'to_jsonb(((uw1.v)::numeric', false);
    -- Unlabelled comparisons against constants read the branch's column.
    PERFORM pg_temp.sql_has('MATCH (m) WHERE m.x < 5 RETURN m.k', 'og_v0 < ''5''::numeric');
    PERFORM pg_temp.sql_has('MATCH (m {x: ''abc''}) RETURN m.k', 'og_v0 = ''abc''');
    PERFORM pg_temp.sql_has('MATCH (m) WHERE m.x < 5 RETURN m.k', 'jsonb_path_match', false);
END $$;

-- The answers, as the engine gave them before.
DO $$
BEGIN
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.k AS k ORDER BY m.x, m.k$q$,
                         $a${"k": 17} {"k": 11} {"k": 16} {"k": 4} {"k": 5} {"k": 2} {"k": 10} {"k": 9} {"k": 14} {"k": 1} {"k": 7} {"k": 8} {"k": 6} {"k": 3} {"k": 13} {"k": 15}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.k AS k ORDER BY m.x DESC, m.k$q$,
                         $a${"k": 13} {"k": 15} {"k": 3} {"k": 6} {"k": 8} {"k": 1} {"k": 7} {"k": 14} {"k": 9} {"k": 10} {"k": 2} {"k": 5} {"k": 4} {"k": 16} {"k": 11} {"k": 17}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.k AS k ORDER BY m.x DESC, m.k LIMIT 5$q$,
                         $a${"k": 13} {"k": 15} {"k": 3} {"k": 6} {"k": 8}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.k AS k ORDER BY m.x, m.k SKIP 3 LIMIT 4$q$,
                         $a${"k": 4} {"k": 5} {"k": 2} {"k": 10}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.x AS x ORDER BY m.x$q$,
                         $a${"x": []} {"x": [1, 2]} {"x": ""} {"x": "1"} {"x": "abc"} {"x": "zz"} {"x": false} {"x": true} {"x": -3} {"x": 1} {"x": 1.0} {"x": 2.5} {"x": 7.5} {"x": null} {"x": null} {"x": null}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WITH m.x AS x, m.k AS k ORDER BY m.x DESC, m.k RETURN collect(k) AS ks$q$,
                         $a${"ks": [13, 15, 3, 6, 8, 1, 7, 14, 9, 10, 2, 5, 4, 16, 11, 17]}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WITH m.x AS x RETURN x ORDER BY x$q$,
                         $a${"x": []} {"x": [1, 2]} {"x": ""} {"x": "1"} {"x": "abc"} {"x": "zz"} {"x": false} {"x": true} {"x": -3} {"x": 1} {"x": 1.0} {"x": 2.5} {"x": 7.5} {"x": null} {"x": null} {"x": null}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN DISTINCT m.x AS x ORDER BY m.x$q$,
                         $a${"x": []} {"x": [1, 2]} {"x": ""} {"x": "1"} {"x": "abc"} {"x": "zz"} {"x": false} {"x": true} {"x": -3} {"x": 1} {"x": 2.5} {"x": 7.5} {"x": null} {"x": null}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) RETURN m.x AS x, count(*) AS c ORDER BY m.x$q$,
                         $a${"c": 1, "x": []} {"c": 1, "x": [1, 2]} {"c": 1, "x": ""} {"c": 1, "x": "1"} {"c": 1, "x": "abc"} {"c": 1, "x": "zz"} {"c": 1, "x": false} {"c": 1, "x": true} {"c": 1, "x": -3} {"c": 2, "x": 1} {"c": 1, "x": 2.5} {"c": 1, "x": 7.5} {"c": 1, "x": null} {"c": 2, "x": null}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE m.x < 5 RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 1} {"k": 7} {"k": 8} {"k": 14}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE m.x > 1.5 RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 6} {"k": 8}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE -3 >= m.x RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 14}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE m.x <= 'b' RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 4} {"k": 5} {"k": 16}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE m.x > '' RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 2} {"k": 4} {"k": 5}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE NOT (m.x < 5) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 3} {"k": 6}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE (m.x < 5) IS NULL RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 2} {"k": 4} {"k": 5} {"k": 9} {"k": 10} {"k": 11} {"k": 13} {"k": 15} {"k": 16} {"k": 17}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: 1}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 1} {"k": 7}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: 'abc'}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 5}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: 7.5}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 6}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: -3}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 14}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: 'zz'}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 2}$a$);
    PERFORM pg_temp.rows($q$MATCH (m {x: ''}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 16}$a$);
    PERFORM pg_temp.rows($q$MATCH (a:G) OPTIONAL MATCH (m {x: 1}) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 1} {"k": 7}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:A) WITH n.x AS x, n.k AS k RETURN sum(x * 2) AS s, sum(x / 3) AS d, collect(x % 4) AS m, collect(x - 1) AS n$q$,
                         $a${"d": 2, "m": [1, -3, 2, 2], "n": [0, -4, 1, 9], "s": 20}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:A) WITH n.x AS x RETURN x ORDER BY x DESC$q$,
                         $a${"x": null} {"x": 10} {"x": 2} {"x": 1} {"x": -3}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:A) WITH n.x AS x RETURN x * 2 AS y ORDER BY y$q$,
                         $a${"y": -6} {"y": 2} {"y": 4} {"y": 20} {"y": null}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:B) WITH n.x AS s RETURN s ORDER BY s$q$,
                         $a${"s": ""} {"s": "1"} {"s": "10"} {"s": "abc"}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:B) WITH n.x AS s RETURN s ORDER BY s DESC LIMIT 2$q$,
                         $a${"s": "abc"} {"s": "10"}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:D) WITH n.x AS b RETURN b ORDER BY b$q$,
                         $a${"b": false} {"b": true}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WITH count(*) AS c RETURN c * 2 AS d, c / 4 AS q$q$,
                         $a${"d": 32, "q": 4}$a$);
    PERFORM pg_temp.rows($q$MATCH (n:A) WITH n.x AS x WITH x AS y RETURN sum(y * 3) AS s$q$,
                         $a${"s": 30}$a$);
    PERFORM pg_temp.rows($q$UNWIND [1, 2.5, null, -4] AS v RETURN v * 2 AS r, v / 2 AS d, v - 1 AS s, v % 3 AS m$q$,
                         $a${"d": 0, "m": 1, "r": 2, "s": 0} {"d": 1.25, "m": 2.5, "r": 5.0, "s": 1.5} {"d": null, "m": null, "r": null, "s": null} {"d": -2, "m": -1, "r": -8, "s": -5}$a$);
    PERFORM pg_temp.rows($q$UNWIND [1, 2.5, null, -4] AS v WITH v * 2 AS w RETURN collect(w) AS ws$q$,
                         $a${"ws": [2, 5.0, -8]}$a$);
    PERFORM pg_temp.rows($q$UNWIND [3, 1, 'b', 'a', true, null, [1]] AS v RETURN v ORDER BY v$q$,
                         $a${"v": [1]} {"v": "a"} {"v": "b"} {"v": true} {"v": 1} {"v": 3} {"v": null}$a$);
    PERFORM pg_temp.rows($q$UNWIND [3, 1, 'b', 'a', true, null, [1]] AS v RETURN v ORDER BY v DESC LIMIT 4$q$,
                         $a${"v": null} {"v": 3} {"v": 1} {"v": true}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE NOT (m.x > -10) RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 3}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE (m.x >= 1) IS NULL RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 2} {"k": 4} {"k": 5} {"k": 9} {"k": 10} {"k": 11} {"k": 13} {"k": 15} {"k": 16} {"k": 17}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE NOT (m.x > 'a') RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 4} {"k": 16}$a$);
    PERFORM pg_temp.rows($q$MATCH (m) WHERE (5 < m.x) = false RETURN m.k AS k ORDER BY k$q$,
                         $a${"k": 1} {"k": 3} {"k": 7} {"k": 8} {"k": 14}$a$);
END $$;

-- Errors stay the same errors.
DO $$
BEGIN
    BEGIN
        PERFORM og_cypher('u', 'UNWIND [1, ''a''] AS v RETURN v * 2 AS r');
        RAISE EXCEPTION 'string * number did not fail';
    -- 22000 since D44 (og__type_error); the class catches the old cast's 22P02 too.
    EXCEPTION WHEN data_exception THEN
        IF SQLERRM NOT LIKE '%Cypher type error: cannot apply * to string and number%' THEN RAISE; END IF;
    END;
END $$;

\echo OG_TEST_END
