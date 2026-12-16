-- og_cypher_run: the Bolt gateway's single call per RUN (2026-12-09, D14 / G1).
--
-- The gateway used to make four calls per RUN (og_cypher_check,
-- og_cypher_columns, og_cypher, og_cypher_stats). og_cypher_run returns their
-- answers from one statement: a header row {ok, write, columns, stats}, then
-- og_cypher's rows unchanged. A parse error is a header with ok = false and no
-- rows; any other error is raised exactly as og_cypher raises it.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('sc');
SELECT og_cypher('sc', $$CREATE (:N {i:1, s:'a'}), (:N {i:2, s:'b'}), (:N {i:3, s:'c'})$$);

CREATE FUNCTION pg_temp.expect(label text, got jsonb, want jsonb) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
-- all rows of og_cypher_run after the header, in order, as one array
CREATE FUNCTION pg_temp.body(q text, p jsonb DEFAULT '{}') RETURNS jsonb LANGUAGE sql AS $f$
  SELECT coalesce(jsonb_agg(r ORDER BY n), '[]') FROM og_cypher_run('sc', q, p) WITH ORDINALITY AS t(r, n) WHERE n > 1
$f$;
CREATE FUNCTION pg_temp.head(q text, p jsonb DEFAULT '{}') RETURNS jsonb LANGUAGE sql AS $f$
  SELECT r FROM og_cypher_run('sc', q, p) WITH ORDINALITY AS t(r, n) WHERE n = 1
$f$;
CREATE FUNCTION pg_temp.plain(q text, p jsonb DEFAULT '{}') RETURNS jsonb LANGUAGE sql AS $f$
  SELECT coalesce(jsonb_agg(r ORDER BY n), '[]') FROM og_cypher('sc', q, p) WITH ORDINALITY AS t(r, n)
$f$;

\echo '=== read: header, then exactly og_cypher rows ==='
SELECT pg_temp.expect('read header',
       pg_temp.head('MATCH (n:N) RETURN n.s AS s, n.i ORDER BY n.i'),
       '{"ok": true, "write": false, "columns": ["s", "n.i"], "stats": null}');
SELECT pg_temp.expect('read rows',
       pg_temp.body('MATCH (n:N) RETURN n.s AS s, n.i ORDER BY n.i'),
       pg_temp.plain('MATCH (n:N) RETURN n.s AS s, n.i ORDER BY n.i'));
SELECT pg_temp.expect('params', pg_temp.body('MATCH (n:N {i: $i}) RETURN n.s', '{"i": 2}'), '[{"n.s": "b"}]');
SELECT pg_temp.expect('RETURN * leaves columns to the row',
       pg_temp.head('MATCH (n:N {i: 1}) RETURN *') -> 'columns', '[]');
SELECT pg_temp.expect('no rows', pg_temp.body('MATCH (n:N {i: 99}) RETURN n'), '[]');

\echo '=== write: counters ride in the header ==='
SELECT pg_temp.expect('write header',
       pg_temp.head($$CREATE (:N {i: 4, s: 'd'})$$) - 'stats',
       '{"ok": true, "write": true, "columns": []}');
SELECT pg_temp.expect('write stats',
       to_jsonb((pg_temp.head($$CREATE (:N {i: 5, s: 'e'})$$) -> 'stats') @> '{"nodes-created": 1, "properties-set": 2}'),
       'true');
SELECT pg_temp.expect('the write happened',
       pg_temp.plain('MATCH (n:N) RETURN count(n) AS c'), '[{"c": 5}]');

\echo '=== parse error: reported, not raised ==='
SELECT pg_temp.expect('parse error ok', pg_temp.head('MATCH (n:N RETURN n') -> 'ok', 'false');
SELECT pg_temp.expect('parse error text',
       pg_temp.head('MATCH (n:N RETURN n') -> 'error', og_cypher_check('MATCH (n:N RETURN n') -> 'error');
SELECT pg_temp.expect('parse error has no rows',
       (SELECT count(*) FROM og_cypher_run('sc', 'MATCH (n:N RETURN n'))::text::jsonb, '1');

\echo '=== og.max_rows applies as in og_cypher ==='
SET og.max_rows = 2;
SELECT pg_temp.expect('capped', jsonb_array_length(pg_temp.body('MATCH (n:N) RETURN n.i'))::text::jsonb, '2');
RESET og.max_rows;

\echo '=== a read role may call it, as it may call og_cypher (the Bolt gateway does) ==='
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_sc_reader') THEN CREATE ROLE og_sc_reader; END IF;
END $$;
SELECT og_grant('og_sc_reader', 'read', 'sc');
SET ROLE og_sc_reader;
SELECT pg_temp.expect('reader', (SELECT count(*) FROM og_cypher_run('sc', 'MATCH (n:N) RETURN n.i'))::text::jsonb,
       (SELECT count(*) + 1 FROM og_cypher('sc', 'MATCH (n:N) RETURN n.i'))::text::jsonb);
RESET ROLE;

\echo OG_TEST_END

-- EXPECT_ERROR: anything but a parse error is raised, as og_cypher raises it.
SELECT * FROM og_cypher_run('sc', 'MATCH (n:N) RETURN nosuchfn(n)');
