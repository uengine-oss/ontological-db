-- UNWIND $param reads the parameter as jsonb (D30, defect E26).
--
-- `UNWIND $rows AS r …` compiled the list as `($1 ->> 'rows')::jsonb`: the
-- parameter printed to text and parsed back, once for the UNWIND and once for
-- each `= ANY(og__param_list(…))` filter (D25). On a 60,000-row load that was
-- 100–200 ms of planning per statement. An array parameter is now used as jsonb
-- directly. This file pins what must not change with it:
--   * the parameter form and the literal-list form give the same rows, in the
--     same order, duplicates and nulls included, nested maps and lists intact;
--   * missing keys read as null; a null, missing or empty parameter unwinds to
--     nothing; a string holding a JSON list is still parsed; a scalar or a map
--     still fails as it did;
--   * UNWIND of a property, of a previous UNWIND variable, of a list literal;
--   * UNWIND … MATCH with typed comparison against an int8 column (D16), its
--     og__param_list push-down filter (D25), and the D18 bulk CREATE path;
--   * the compiled SQL no longer round-trips the parameter through text.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.expect_fail(q text, pattern text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE failed bool := false; msg text;
BEGIN
    BEGIN
        EXECUTE q;
    EXCEPTION WHEN others THEN
        failed := true; msg := SQLERRM;
    END;
    IF NOT failed THEN
        RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
    END IF;
    IF pattern IS NOT NULL AND msg NOT LIKE pattern THEN
        RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
    END IF;
END $$;

-- Rows in the order og_cypher returns them.
CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$
    SELECT coalesce(string_agg(r::text, ' | ' ORDER BY o), '<none>')
      FROM og_cypher('u', q, p) WITH ORDINALITY AS x(r, o)
$$;
-- Rows as a sorted multiset (for joins, whose order SQL does not promise).
CREATE FUNCTION pg_temp.bag(q text, p jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$
    SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '<none>') FROM og_cypher('u', q, p) r
$$;

SELECT og_create_graph('u') \g /dev/null
SELECT count(*) FROM og_cypher('u', 'UNWIND $rows AS r CREATE (:P {id: r.id, name: r.name})',
       '{"rows": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}, {"id": 3, "name": "c"}, {"id": 4, "name": "d"}]}') \g /dev/null
SELECT count(*) FROM og_cypher('u', 'CREATE (:L {items: [10, 20, 10]})') \g /dev/null

-- 1. Parameter and literal give the same rows, in order.
SELECT pg_temp.expect('mixed list, order, duplicates, nulls, nesting',
       pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": [3, 1, 3, null, {"a": [1, {"b": 2}]}, "s", [4, 5]]}'),
       pg_temp.rows('UNWIND [3, 1, 3, null, {a: [1, {b: 2}]}, "s", [4, 5]] AS r RETURN r'));
SELECT pg_temp.expect('the parameter rows themselves',
       pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": [3, 1, 3, null, {"a": [1, {"b": 2}]}]}'),
       '{"r": 3} | {"r": 1} | {"r": 3} | {"r": null} | {"r": {"a": [1, {"b": 2}]}}');
SELECT pg_temp.expect('missing keys read as null',
       pg_temp.rows('UNWIND $rows AS r RETURN r.a AS a, r.b AS b', '{"rows": [{"a": 1}, {"b": 2}, {}]}'),
       '{"a": 1, "b": null} | {"a": null, "b": 2} | {"a": null, "b": null}');

-- 2. What is not a list behaves as it did.
SELECT pg_temp.expect('null parameter: no rows', pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": null}'), '<none>');
SELECT pg_temp.expect('missing parameter: no rows', pg_temp.rows('UNWIND $rows AS r RETURN r', '{}'), '<none>');
SELECT pg_temp.expect('empty list: no rows', pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": []}'), '<none>');
SELECT pg_temp.expect('a string holding a JSON list is parsed',
       pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": "[1, 2]"}'), '{"r": 1} | {"r": 2}');
SELECT pg_temp.expect_fail($q$SELECT pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": 5}')$q$,
       '%cannot extract elements from a scalar%');
SELECT pg_temp.expect_fail($q$SELECT pg_temp.rows('UNWIND $rows AS r RETURN r', '{"rows": {"k": 1}}')$q$,
       '%cannot extract elements from an object%');

-- 3. Other sources.
SELECT pg_temp.expect('UNWIND of a property', pg_temp.rows('MATCH (l:L) UNWIND l.items AS x RETURN x'),
       '{"x": 10} | {"x": 20} | {"x": 10}');
SELECT pg_temp.expect('UNWIND of a previous variable',
       pg_temp.rows('UNWIND $rows AS r UNWIND r.xs AS x RETURN x', '{"rows": [{"xs": [1, 2]}, {"xs": []}, {"xs": [3]}]}'),
       '{"x": 1} | {"x": 2} | {"x": 3}');
SELECT pg_temp.expect('list literal', pg_temp.rows('UNWIND [2, 1] AS x RETURN x'), '{"x": 2} | {"x": 1}');

-- 4. UNWIND … MATCH: typed comparison with the int8 column, duplicates, a
--    missing and a null key, a string id that does not equal the int.
SELECT pg_temp.expect('UNWIND … MATCH, parameter = literal',
       pg_temp.bag('UNWIND $rows AS r MATCH (a:P {id: r.a}) RETURN a.name AS n, r.a AS k',
                   '{"rows": [{"a": 3}, {"a": 1}, {"a": 3}, {"a": 99}, {"a": null}, {}, {"a": 2}]}'),
       pg_temp.bag('UNWIND [{a: 3}, {a: 1}, {a: 3}, {a: 99}, {a: null}, {}, {a: 2}] AS r MATCH (a:P {id: r.a}) RETURN a.name AS n, r.a AS k'));
SELECT pg_temp.expect('UNWIND … MATCH, rows',
       pg_temp.bag('UNWIND $rows AS r MATCH (a:P {id: r.a}) RETURN a.name AS n',
                   '{"rows": [{"a": 3}, {"a": 1}, {"a": 3}, {"a": 99}, {"a": null}, {}, {"a": 2}]}'),
       '{"n": "a"} | {"n": "b"} | {"n": "c"} | {"n": "c"}');
SELECT pg_temp.expect('two MATCHes',
       pg_temp.bag('UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) RETURN a.id AS a, b.id AS b',
                   '{"rows": [{"a": 1, "b": 2}, {"a": 4, "b": 4}, {"a": 1, "b": 2}, {"a": 5, "b": 1}]}'),
       '{"a": 1, "b": 2} | {"a": 1, "b": 2} | {"a": 4, "b": 4}');

-- 5. The D18 bulk path reads the same rows.
SELECT count(*) FROM og_cypher('u',
       'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:K {w: r.w}]->(b)',
       '{"rows": [{"a": 1, "b": 2, "w": 5}, {"a": 2, "b": 3, "w": 6}, {"a": 1, "b": 2, "w": 7}, {"a": 9, "b": 1, "w": 8}]}') \g /dev/null
SELECT pg_temp.expect('bulk CREATE from UNWIND $rows … MATCH',
       pg_temp.bag('MATCH (a:P)-[k:K]->(b:P) RETURN a.id AS a, b.id AS b, k.w AS w'),
       '{"a": 1, "b": 2, "w": 5} | {"a": 1, "b": 2, "w": 7} | {"a": 2, "b": 3, "w": 6}');

-- 6. The compiled SQL: the parameter list is used as jsonb, and the D25
--    filter that lets a foreign source see the keys is still there.
SELECT pg_temp.expect('no text round trip of the parameter list',
       (og_cypher_sql('u', 'UNWIND $rows AS r MATCH (a:P {id: r.a}) RETURN a.name') LIKE '%jsonb_array_elements((($1 ->> %')::text, 'false');
SELECT pg_temp.expect('array taken as jsonb',
       (og_cypher_sql('u', 'UNWIND $rows AS r MATCH (a:P {id: r.a}) RETURN a.name')
          LIKE $$%WHEN 'array' THEN $1 -> 'rows'%$$)::text, 'true');
SELECT pg_temp.expect('D25 push-down filter kept',
       (og_cypher_sql('u', 'UNWIND $rows AS r MATCH (a:P {id: r.a}) RETURN a.name')
          LIKE '%= ANY ((og__param_list(%''a''))::int8[])%')::text, 'true');

DO $$ BEGIN
    IF (SELECT count(*) FROM og_check_integrity()) <> 0 THEN
        RAISE EXCEPTION 'integrity: %', (SELECT string_agg(x::text, '; ') FROM og_check_integrity() x);
    END IF;
END $$;
\echo OG_TEST_END
