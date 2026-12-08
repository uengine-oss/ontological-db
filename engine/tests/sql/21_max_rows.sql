-- og.max_rows caps what og_cypher and og_typeql return (2026-12-08).
--
-- An agent role's {"max_rows": N} was applied with `SET og.max_rows = N` and
-- never read: og_apply_role reported the cap as applied while every query
-- returned everything. Now a read query is cut in SQL (LIMIT N+1, so a cut can
-- be told from a fit), a write runs in full and only what it returns is cut,
-- and a NOTICE says when anything was cut.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('mr');
SELECT og_cypher('mr', $$CREATE (:N {i:1}), (:N {i:2}), (:N {i:3}), (:N {i:4}), (:N {i:5}) RETURN 1$$);

CREATE FUNCTION pg_temp.expect(label text, got bigint, want bigint) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

\echo '=== no cap ==='
SELECT pg_temp.expect('unset', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 5);

\echo '=== read queries are cut ==='
SET og.max_rows = 2;
SELECT pg_temp.expect('read', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 2);
SELECT pg_temp.expect('read keeps ORDER BY',
       (SELECT min((r->>'x')::int) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i AS x ORDER BY x DESC') r), 4);
SELECT pg_temp.expect('a smaller LIMIT is untouched',
       (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i LIMIT 1')), 1);
SELECT pg_temp.expect('a result that fits is untouched',
       (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) WHERE n.i > 3 RETURN n.i')), 2);
SELECT pg_temp.expect('UNION',
       (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i AS x UNION MATCH (n:N) RETURN n.i + 10 AS x')), 2);
SELECT pg_temp.expect('aggregates count everything',
       (SELECT (r->>'c')::bigint FROM og_cypher('mr', 'MATCH (n:N) RETURN count(n) AS c') r), 5);
SELECT pg_temp.expect('og_cypher_json', (SELECT jsonb_array_length(og_cypher_json('mr', 'MATCH (n:N) RETURN n.i'))), 2);

\echo '=== writes run in full, their result is cut ==='
SELECT pg_temp.expect('write returns', (SELECT count(*) FROM og_cypher('mr',
       $$UNWIND [6, 7, 8] AS i CREATE (n:N {i: i}) RETURN n.i$$)), 2);
RESET og.max_rows;
SELECT pg_temp.expect('write created all', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 8);

\echo '=== zero and empty mean no cap ==='
SET og.max_rows = 0;
SELECT pg_temp.expect('zero', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 8);
SET og.max_rows = '';
SELECT pg_temp.expect('empty', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 8);
RESET og.max_rows;

\echo '=== through an agent role ==='
SELECT og_create_role('t21_agent', '{"max_rows": 3}');
SELECT og_apply_role('t21_agent');
SELECT pg_temp.expect('agent role', (SELECT count(*) FROM og_cypher('mr', 'MATCH (n:N) RETURN n.i')), 3);
RESET og.max_rows;
\echo OG_TEST_END
