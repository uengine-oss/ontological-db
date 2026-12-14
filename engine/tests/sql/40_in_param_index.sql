-- `x IN $param` against a declared column is a semi-join on the list (D35, defect E33).
--
-- It compiled to `(($1 ->> 'ids')::jsonb) @> to_jsonb(n.p_id)`: a filter
-- evaluated per row, which no index serves (300 ids on 20,000 nodes: 62–65
-- ms, against 1.1 ms for the same list written literally), and in a generic
-- plan the parameter was printed and parsed again for every row (730 ms).
-- Now it is `n.p_id IN (SELECT <element at the column's type> FROM
-- jsonb_array_elements(<the parameter>) WHERE <element of that kind>)`, read
-- once per execution: a hash semi-join, or the index per element.
-- The answer is the one containment gave, which this file checks against the
-- literal list and against fixed answers: only elements of the column's kind
-- match (no "2" for a number column, no 4.5 for an integer one, a whole 3.0
-- does), nulls and nested lists match nothing, a scalar parameter is a list
-- of one, a string holding JSON is parsed, null/missing/a map match nothing.
-- Also `id(n) IN $ids`, text, float and boolean columns, unlabelled nodes,
-- NOT, OR, and a forced generic plan run with different lists.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The k of every row, sorted, comma-separated.
CREATE FUNCTION pg_temp.ks(q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$
    SELECT coalesce(string_agg(r ->> 'k', ',' ORDER BY (r ->> 'k')::numeric), '')
      FROM og_cypher('ip', q, params) r
$$;

CREATE FUNCTION pg_temp.plan(q text, params jsonb) RETURNS text LANGUAGE plpgsql AS $$
DECLARE line text; out text := '';
BEGIN
    FOR line IN EXECUTE 'EXPLAIN ' || replace(og_cypher_sql('ip', q), '$1', quote_literal(params) || '::jsonb') LOOP
        out := out || line || E'\n';
    END LOOP;
    RETURN out;
END $$;

SELECT og_create_graph('ip');
SELECT og_cypher('ip', 'UNWIND $rows AS r CREATE (:P {k: r.k, name: r.name, f: r.f, b: r.b})',
    (SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('k', i, 'name', 'p' || i, 'f', i * 0.5, 'b', i % 2 = 0)))
       FROM generate_series(1, 3000) i));
SELECT og_cypher('ip', 'CREATE INDEX ip_k FOR (n:P) ON (n.k)');
SELECT og_cypher('ip', 'CREATE INDEX ip_name FOR (n:P) ON (n.name)');
SELECT og_cypher('ip', 'CREATE (:Q {k: 1}), (:R {k: ''2''})');
ANALYZE;

DO $$
DECLARE q text := 'MATCH (n:P) WHERE n.k IN $ids RETURN n.k AS k';
BEGIN
    -- Same rows as the literal list.
    PERFORM pg_temp.expect('10 ids', pg_temp.ks(q, '{"ids": [5, 17, 300, 2999, 3000, 3001, 0, -4, 17, 64]}'),
        pg_temp.ks('MATCH (n:P) WHERE n.k IN [5, 17, 300, 2999, 3000, 3001, 0, -4, 17, 64] RETURN n.k AS k'));
    PERFORM pg_temp.expect('300 ids', pg_temp.ks(q, (SELECT jsonb_build_object('ids', jsonb_agg(i * 10)) FROM generate_series(1, 300) i)),
        (SELECT string_agg((i * 10)::text, ',' ORDER BY i) FROM generate_series(1, 300) i));
    -- Elements of another kind match nothing; a whole float does.
    PERFORM pg_temp.expect('mixed elements', pg_temp.ks(q, '{"ids": [1, "2", 3.0, 4.5, null, [5], 1e30, true, {"k": 6}]}'), '1,3');
    -- Non-list parameters, as containment read them.
    PERFORM pg_temp.expect('scalar', pg_temp.ks(q, '{"ids": 9}'), '9');
    PERFORM pg_temp.expect('JSON in a string', pg_temp.ks(q, '{"ids": "[10, 11]"}'), '10,11');
    PERFORM pg_temp.expect('scalar in a string', pg_temp.ks(q, '{"ids": "12"}'), '12');
    PERFORM pg_temp.expect('missing', pg_temp.ks(q, '{}'), '');
    PERFORM pg_temp.expect('null', pg_temp.ks(q, '{"ids": null}'), '');
    PERFORM pg_temp.expect('map', pg_temp.ks(q, '{"ids": {"a": 1}}'), '');
    PERFORM pg_temp.expect('empty', pg_temp.ks(q, '{"ids": []}'), '');
    -- NOT and OR.
    PERFORM pg_temp.expect('NOT IN', pg_temp.ks('MATCH (n:P) WHERE n.k < 6 AND NOT n.k IN $ids RETURN n.k AS k', '{"ids": [2, 4]}'), '1,3,5');
    PERFORM pg_temp.expect('NOT IN empty', pg_temp.ks('MATCH (n:P) WHERE n.k < 3 AND NOT n.k IN $ids RETURN n.k AS k', '{"ids": []}'), '1,2');
    PERFORM pg_temp.expect('IN OR', pg_temp.ks('MATCH (n:P) WHERE n.k IN $ids OR n.k = 7 RETURN n.k AS k', '{"ids": [2, 4]}'), '2,4,7');
    -- Other column types.
    PERFORM pg_temp.expect('text', pg_temp.ks('MATCH (n:P) WHERE n.name IN $names RETURN n.k AS k', '{"names": ["p3", "p30", 3, "nope", null]}'), '3,30');
    PERFORM pg_temp.expect('float', pg_temp.ks('MATCH (n:P) WHERE n.f IN $fs RETURN n.k AS k', '{"fs": [1.5, 2, "2.5"]}'), '3,4');
    PERFORM pg_temp.expect('bool', pg_temp.ks('MATCH (n:P) WHERE n.k < 5 AND n.b IN $bs RETURN n.k AS k', '{"bs": [true, 1]}'), '2,4');
    -- id(n), labelled and unlabelled.
    PERFORM pg_temp.expect('id(n), labelled',
        pg_temp.ks('MATCH (n:P) WHERE id(n) IN $ids RETURN n.k AS k',
                   (SELECT jsonb_build_object('ids', jsonb_agg(x -> 'i')) FROM og_cypher('ip', 'MATCH (n:P) WHERE n.k IN [7, 8] RETURN id(n) AS i') x)),
        '7,8');
    PERFORM pg_temp.expect('id(n), unlabelled',
        pg_temp.ks('MATCH (n) WHERE id(n) IN $ids RETURN n.k AS k',
                   (SELECT jsonb_build_object('ids', jsonb_agg(x -> 'i') || '["x", 1.5]'::jsonb) FROM og_cypher('ip', 'MATCH (n:P) WHERE n.k IN [7, 8] RETURN id(n) AS i') x)),
        '7,8');
END $$;

-- The compiled SQL is a sub-select of the parameter, not containment.
DO $$
DECLARE s text := og_cypher_sql('ip', 'MATCH (n:P) WHERE n.k IN $ids RETURN n.k AS k');
BEGIN
    IF s LIKE '%@>%' OR s NOT LIKE '%IN (SELECT %jsonb_array_elements%' THEN
        RAISE EXCEPTION 'IN $ids compiles to containment: %', s;
    END IF;
END $$;

-- The index can serve it (the planner may still prefer a hash of the list).
SET enable_seqscan = off;
SET enable_hashjoin = off;
SELECT pg_temp.expect('index on k',
    (pg_temp.plan('MATCH (n:P) WHERE n.k IN $ids RETURN n.k AS k', '{"ids": [1, 2, 3]}') ~ 'Index (Only )?Scan using ix_\d+_p_k')::text, 'true');
SELECT pg_temp.expect('index on name',
    (pg_temp.plan('MATCH (n:P) WHERE n.name IN $ids RETURN n.k AS k', '{"ids": ["p1"]}') ~ 'Index (Only )?Scan using ix_\d+_p_name')::text, 'true');
RESET enable_seqscan;
RESET enable_hashjoin;

-- A generic plan of the compiled SQL, executed with different lists, answers
-- each one.
SET plan_cache_mode = force_generic_plan;
DO $$
DECLARE n bigint; got text := '';
BEGIN
    EXECUTE format('PREPARE g(jsonb) AS SELECT count(*) FROM (%s) q',
                   og_cypher_sql('ip', 'MATCH (n:P) WHERE n.k IN $ids RETURN n.k AS k'));
    FOR i IN 1..8 LOOP
        EXECUTE format('EXECUTE g(%L)', (SELECT jsonb_build_object('ids', jsonb_agg(x)) FROM generate_series(1, i * 10) x)) INTO n;
        got := got || n || ' ';
    END LOOP;
    PERFORM pg_temp.expect('generic plan', got, '10 20 30 40 50 60 70 80 ');
    DEALLOCATE g;
END $$;
RESET plan_cache_mode;

-- An unlabelled node's property has no column: compared by value (D33).
SELECT pg_temp.expect('unlabelled', pg_temp.ks('MATCH (n) WHERE n.k IN $ids RETURN n.k AS k', '{"ids": [1, "2", 3]}'), '1,1,2,3');

\echo OG_TEST_END
