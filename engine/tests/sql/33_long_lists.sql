-- List and map literals longer than a function call takes (D28 / E24,
-- 2026-12-10).
--
-- A list literal compiled to one jsonb_build_array(…) call and a map to one
-- jsonb_build_object(…), and PostgreSQL passes a function at most 100
-- arguments: a list of 101 elements, a map of 51 keys, a RETURN of 51
-- columns, the whole of a node or relationship with more than 48 declared
-- properties (RETURN n, properties(n), n {.*}, and SET, which reads the node
-- back) all failed with "cannot pass more than 100 arguments to a function".
-- A literal made only of constants is now one jsonb constant; anything else
-- is built in pieces of 100 elements / 50 pairs joined with `||`.
--
-- Each shape runs at 101, 300 and 5,000 elements and is compared with the
-- answer PostgreSQL computes directly, and with the same list built from
-- pieces of at most 100 elements (`[…] + […] + …`).
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('l');
SELECT count(*) FROM og_cypher('l', 'UNWIND $ks AS i CREATE (:P {k: i})',
                                jsonb_build_object('ks', (SELECT jsonb_agg(i) FROM generate_series(0, 399) i)));

CREATE FUNCTION pg_temp.one(q text, p jsonb DEFAULT '{}') RETURNS jsonb LANGUAGE sql AS $f$
  SELECT r FROM og_cypher('l', q, p) r LIMIT 1
$f$;
CREATE FUNCTION pg_temp.expect(label text, got jsonb, want jsonb) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, left(got::text, 300), left(want::text, 300);
  END IF;
END
$f$;
-- "lo, lo+1, …, hi"
CREATE FUNCTION pg_temp.ints(lo int, hi int) RETURNS text LANGUAGE sql AS $f$
  SELECT string_agg(i::text, ', ' ORDER BY i) FROM generate_series(lo, hi) i
$f$;
-- "[0, …, 99] + [100, …, 199] + …" — the same list from pieces of 100
CREATE FUNCTION pg_temp.pieces(n int) RETURNS text LANGUAGE sql AS $f$
  SELECT string_agg('[' || pg_temp.ints(s, least(s + 99, n - 1)) || ']', ' + ' ORDER BY s)
    FROM generate_series(0, n - 1, 100) s
$f$;
CREATE FUNCTION pg_temp.arr(n int) RETURNS jsonb LANGUAGE sql AS $f$
  SELECT jsonb_agg(i ORDER BY i) FROM generate_series(0, n - 1) i
$f$;

\echo '=== lists of 101, 300 and 5,000 elements in every position ==='
DO $$
DECLARE n int; l text; m text; want jsonb;
BEGIN
  FOREACH n IN ARRAY ARRAY[101, 300, 5000] LOOP
    l := '[' || pg_temp.ints(0, n - 1) || ']';
    want := pg_temp.arr(n);
    PERFORM pg_temp.expect(n || ' RETURN', pg_temp.one('RETURN ' || l || ' AS x') -> 'x', want);
    PERFORM pg_temp.expect(n || ' pieces', pg_temp.one('RETURN ' || pg_temp.pieces(n) || ' AS x') -> 'x', want);
    PERFORM pg_temp.expect(n || ' WITH', pg_temp.one('WITH ' || l || ' AS xs RETURN size(xs) AS s, xs[' || (n - 1) || '] AS e'),
                           jsonb_build_object('s', n, 'e', n - 1));
    PERFORM pg_temp.expect(n || ' UNWIND', pg_temp.one('UNWIND ' || l || ' AS v RETURN count(v) AS c, sum(toInteger(v)) AS s'),
                           jsonb_build_object('c', n, 's', n::bigint * (n - 1) / 2));
    PERFORM pg_temp.expect(n || ' UNWIND = UNWIND $param',
                           pg_temp.one('UNWIND ' || l || ' AS v RETURN collect(v) AS c'),
                           pg_temp.one('UNWIND $xs AS v RETURN collect(v) AS c', jsonb_build_object('xs', want)));
    PERFORM pg_temp.expect(n || ' IN, hit', pg_temp.one('RETURN ' || (n - 1) || ' IN ' || l || ' AS x') -> 'x', 'true');
    PERFORM pg_temp.expect(n || ' IN, miss', pg_temp.one('RETURN ' || n || ' IN ' || l || ' AS x') -> 'x', 'false');
    -- a typed column (SQL IN), a value carried through WITH (jsonb containment), and a list
    -- with an expression in it
    PERFORM pg_temp.expect(n || ' WHERE typed IN', pg_temp.one('MATCH (p:P) WHERE p.k IN ' || l || ' RETURN count(*) AS c') -> 'c',
                           to_jsonb(least(n, 400)));
    PERFORM pg_temp.expect(n || ' WHERE untyped IN', pg_temp.one('MATCH (p:P) WITH p.k AS k WHERE k IN ' || l || ' RETURN count(*) AS c') -> 'c',
                           to_jsonb(least(n, 400)));
    PERFORM pg_temp.expect(n || ' WHERE IN, mixed', pg_temp.one('MATCH (p:P) WHERE p.k IN [p.k + 1000, ' || pg_temp.ints(0, n - 1) || '] RETURN count(*) AS c') -> 'c',
                           to_jsonb(least(n, 400)));
    PERFORM pg_temp.expect(n || ' mixed constant/expression',
                           pg_temp.one('WITH 7 AS s RETURN [s, ' || pg_temp.ints(0, n - 1) || ', s] AS x') -> 'x',
                           '[7]'::jsonb || want || '[7]'::jsonb);
    PERFORM pg_temp.expect(n || ' nested', pg_temp.one('RETURN [' || l || ', [1], ' || l || '] AS x') -> 'x',
                           jsonb_build_array(want, '[1]'::jsonb, want));
    PERFORM pg_temp.expect(n || ' nested, mixed', pg_temp.one('WITH 1 AS one RETURN [' || l || ', [one], ' || l || '] AS x') -> 'x',
                           jsonb_build_array(want, '[1]'::jsonb, want));
    m := (SELECT string_agg(format('{a: %s, b: [%s]}', i, i), ', ' ORDER BY i) FROM generate_series(0, n - 1) i);
    PERFORM pg_temp.expect(n || ' list of maps', pg_temp.one('RETURN [' || m || '] AS x') -> 'x',
                           (SELECT jsonb_agg(jsonb_build_object('a', i, 'b', jsonb_build_array(i)) ORDER BY i) FROM generate_series(0, n - 1) i));
    PERFORM pg_temp.expect(n || ' list of maps, mixed', pg_temp.one('WITH 0 AS z RETURN [{a: z, b: [z]}, ' || substr(m, length('{a: 0, b: [0]}, ') + 1) || '] AS x') -> 'x',
                           (SELECT jsonb_agg(jsonb_build_object('a', i, 'b', jsonb_build_array(i)) ORDER BY i) FROM generate_series(0, n - 1) i));
  END LOOP;
END $$;

\echo '=== a typed IN keeps its shape past 100 elements ==='
SELECT pg_temp.expect('IN of 100 is SQL IN', to_jsonb(og_cypher_sql('l', 'MATCH (p:P) WHERE p.k IN [' || pg_temp.ints(0, 99) || '] RETURN p') LIKE '%p_k IN (0, 1, %'), 'true');
SELECT pg_temp.expect('IN of 300 is SQL IN', to_jsonb(og_cypher_sql('l', 'MATCH (p:P) WHERE p.k IN [' || pg_temp.ints(0, 299) || '] RETURN p') LIKE '%p_k IN (0, 1, %'), 'true');

\echo '=== constants keep their JSON types ==='
-- the same elements through the constant path and, with a variable in front,
-- through jsonb_build_array
SELECT pg_temp.expect('typing',
  pg_temp.one($q$RETURN [0, -3, 0.1, 1.0, 1e20, 1.5e-7, -2.5, 123456.789, 0.30000000000000004, 'it\'s', 'back\\slash', 'q"uote', '한글 é', 'tab\tnl\n', true, false, null, [1, [2, [3]]], {a: [1, {b: null}], `x y`: 'z'}] AS x$q$),
  pg_temp.one($q$WITH 0 AS z RETURN [z, -3, 0.1, 1.0, 1e20, 1.5e-7, -2.5, 123456.789, 0.30000000000000004, 'it\'s', 'back\\slash', 'q"uote', '한글 é', 'tab\tnl\n', true, false, null, [1, [2, [3]]], {a: [1, {b: null}], `x y`: 'z'}] AS x$q$));
SELECT pg_temp.expect('typing, pinned',
  pg_temp.one($q$RETURN [0, -3, 0.1, 1.0, 1e20, 1.5e-7, 'it\'s', 'back\\slash', '한글', true, null, {a: [1, {b: null}]}] AS x$q$) -> 'x',
  $j$[0, -3, 0.1, 1, 100000000000000000000, 0.00000015, "it's", "back\\slash", "한글", true, null, {"a": [1, {"b": null}]}]$j$);
SELECT pg_temp.expect('typing, 150 floats and strings',
  pg_temp.one('RETURN [' || (SELECT string_agg(format('%s.25, ''s%s''', i, i), ', ' ORDER BY i) FROM generate_series(1, 150) i) || '] AS x') -> 'x',
  (SELECT jsonb_agg(v ORDER BY i, k) FROM generate_series(1, 150) i,
          LATERAL (VALUES (1, to_jsonb((i || '.25')::numeric)), (2, to_jsonb('s' || i))) AS t(k, v)));
SELECT pg_temp.expect('empty list', pg_temp.one('RETURN [] AS x') -> 'x', '[]');
SELECT pg_temp.expect('empty map', pg_temp.one('RETURN {} AS x') -> 'x', '{}');

\echo '=== maps of 120 keys, 120 columns ==='
SELECT pg_temp.expect('map 120',
  pg_temp.one('RETURN {' || (SELECT string_agg(format('k%s: %s', i, i), ', ') FROM generate_series(0, 119) i) || '} AS x') -> 'x',
  (SELECT jsonb_object_agg('k' || i, i) FROM generate_series(0, 119) i));
SELECT pg_temp.expect('map 120, mixed',
  pg_temp.one('WITH 0 AS z RETURN {k0: z, ' || (SELECT string_agg(format('k%s: %s', i, i), ', ') FROM generate_series(1, 119) i) || '} AS x') -> 'x',
  (SELECT jsonb_object_agg('k' || i, i) FROM generate_series(0, 119) i));
SELECT pg_temp.expect('map 120, a later key wins',
  pg_temp.one('WITH 0 AS z RETURN {k0: z, ' || (SELECT string_agg(format('k%s: %s', i, i), ', ') FROM generate_series(1, 119) i) || ', k0: 99} AS x') -> 'x' -> 'k0',
  '99');
SELECT pg_temp.expect('map projection 120',
  pg_temp.one('MATCH (p:P {k: 5}) RETURN p {.k, ' || (SELECT string_agg(format('k%s: p.k + %s', i, i), ', ') FROM generate_series(0, 119) i) || '} AS x') -> 'x',
  (SELECT jsonb_object_agg('k' || i, 5 + i) FROM generate_series(0, 119) i) || '{"k": 5}');
SELECT pg_temp.expect('RETURN 120 columns',
  pg_temp.one('MATCH (p:P {k: 5}) RETURN ' || (SELECT string_agg(format('p.k + %s AS c%s', i, i), ', ') FROM generate_series(0, 119) i)),
  (SELECT jsonb_object_agg('c' || i, 5 + i) FROM generate_series(0, 119) i));

\echo '=== nodes and relationships with 120 properties ==='
SELECT pg_temp.expect('CREATE 120 properties',
  pg_temp.one('CREATE (w:Wide {' || (SELECT string_agg(format('q%s: %s', i, i), ', ') FROM generate_series(0, 119) i) || '}) RETURN w.q119 AS x') -> 'x',
  '119');
SELECT pg_temp.expect('RETURN the node',
  (pg_temp.one('MATCH (w:Wide) RETURN w AS x') -> 'x') - '_id',
  (SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i) || '{"_type": "Wide"}');
SELECT pg_temp.expect('properties(n)',
  pg_temp.one('MATCH (w:Wide) RETURN properties(w) AS x') -> 'x',
  (SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i));
SELECT pg_temp.expect('n {.*}',
  pg_temp.one('MATCH (w:Wide) RETURN w {.*} AS x') -> 'x',
  (SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i));
SELECT pg_temp.expect('OPTIONAL MATCH of a wide node that is not there',
  pg_temp.one('MATCH (p:P {k: 5}) OPTIONAL MATCH (p)-[:NONE]->(w:Wide) RETURN w AS x') -> 'x', 'null');
SELECT pg_temp.expect('SET += 120 keys',
  (SELECT count(*) FROM og_cypher('l', 'MATCH (w:Wide) SET w += {' || (SELECT string_agg(format('q%s: %s', i, i + 1000), ', ') FROM generate_series(0, 119) i) || '} RETURN 1'))::text::jsonb,
  '1');
SELECT pg_temp.expect('SET read back',
  pg_temp.one('MATCH (w:Wide) RETURN properties(w) AS x') -> 'x',
  (SELECT jsonb_object_agg('q' || i, i + 1000) FROM generate_series(0, 119) i));
SELECT pg_temp.expect('CREATE relationship with 120 properties',
  pg_temp.one('MATCH (a:P {k: 1}), (b:P {k: 2}) CREATE (a)-[r:WR {' || (SELECT string_agg(format('q%s: %s', i, i), ', ') FROM generate_series(0, 119) i) || '}]->(b) RETURN r.q7 AS x') -> 'x',
  '7');
SELECT pg_temp.expect('RETURN the relationship',
  (pg_temp.one('MATCH ()-[r:WR]->() RETURN r AS x') -> 'x') - '_id' - '_src' - '_dst',
  (SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i) || '{"_type": "WR"}');
SELECT pg_temp.expect('UNWIND $rows CREATE with 120 properties',
  pg_temp.one('UNWIND $rows AS r CREATE (n:Wide2 {' || (SELECT string_agg(format('q%s: r.q%s', i, i), ', ') FROM generate_series(0, 119) i) || '}) RETURN count(n) AS c',
              jsonb_build_object('rows', jsonb_build_array((SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i)))) -> 'c',
  '1');
SELECT pg_temp.expect('read back',
  pg_temp.one('MATCH (n:Wide2) RETURN properties(n) AS x') -> 'x',
  (SELECT jsonb_object_agg('q' || i, i) FROM generate_series(0, 119) i));

\echo '=== a path of more than 100 hops ==='
-- Compiled only: a 120-hop fixed pattern is 240 joins, which takes the planner
-- (GEQO) longer than this test should. Its path is built in two pieces.
SELECT pg_temp.expect('fixed 120-hop path compiles in pieces',
  to_jsonb(og_cypher_sql('l', 'MATCH w = (s:P {k: 0})' || repeat('-[:NEXT]->()', 119) || '-[:NEXT]->(e:P) RETURN w')
           ~ 'jsonb_build_array\(to_jsonb\([^)]*\)(, to_jsonb\([^)]*\)){99}\) \|\| jsonb_build_array\('),
  'true');

\echo OG_TEST_END
