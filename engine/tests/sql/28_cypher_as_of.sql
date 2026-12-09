-- og_cypher(…, as_of => …): a point-in-time read without session settings (D13).
--
-- A point-in-time read needed `SET og.valid_at` / `og.system_at` around the
-- call. The overload og_cypher(graph, query, params, as_of, system_as_of)
-- sets them for the call only — as_of is valid time, system_as_of system
-- time, NULL on either axis meaning "now" there — and takes them back after,
-- also when the query fails, also inside an exception block, also when the
-- session had its own instant set.
\set ON_ERROR_STOP on
\pset pager off

CREATE FUNCTION pg_temp.check(what text, got anyelement, want anyelement) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: expected %, got %', what, want, got;
    END IF;
END $$;
-- The session's settings as a caller sees them ('' and unset both mean "now").
CREATE FUNCTION pg_temp.settings() RETURNS text LANGUAGE sql AS $$
    SELECT COALESCE(current_setting('og.valid_at', true), '') || '|' || COALESCE(current_setting('og.system_at', true), '')
$$;

SELECT og_create_graph('asof');
SELECT og_create_type('asof', 'Person', 'entity');
SELECT og_add_property('asof', 'Person', 'name', 'string');
SELECT og_add_property('asof', 'Person', 'salary', 'int');
SELECT og_enable_temporal('asof', 'Person');

SET og.valid_from = '2020-01-01';
SELECT og_cypher('asof', 'CREATE (:Person {name: "ann", salary: 100})');
RESET og.valid_from;
SELECT pg_sleep(0.01);
SELECT now() AS s1 \gset
SELECT pg_sleep(0.01);
SET og.valid_from = '2023-01-01';
SELECT og_cypher('asof', 'MATCH (p:Person {name: "ann"}) SET p.salary = 200');
RESET og.valid_from;

\set q 'MATCH (p:Person {name: "ann"}) RETURN p.salary AS s'

\echo '=== valid time: the past, then the present, in one transaction ==='
BEGIN;
SELECT pg_temp.check('as_of 2021', (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', as_of => '2021-06-01') r), 100);
SELECT pg_temp.check('right after, no setting left', (SELECT (r->>'s')::int FROM og_cypher('asof', :'q') r), 200);
SELECT pg_temp.check('settings untouched', pg_temp.settings(), '|');
SELECT pg_temp.check('before it existed', (SELECT count(*) FROM og_cypher('asof', :'q', '{}', as_of => '2019-01-01')), 0::bigint);
SELECT pg_temp.check('positional', (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', '2021-06-01'::timestamptz) r), 100);
SELECT pg_temp.check('named params', (SELECT (r->>'s')::int FROM og_cypher(graph => 'asof', query => :'q', params => '{}', as_of => '2021-06-01') r), 100);
SELECT pg_temp.check('parameters', (SELECT (r->>'s')::int FROM og_cypher('asof', 'MATCH (p:Person {name: $n}) RETURN p.salary AS s', '{"n":"ann"}', as_of => '2021-06-01') r), 100);
COMMIT;

\echo '=== system time, and both axes ==='
SELECT pg_temp.check('system_as_of before the raise was recorded',
       (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', as_of => '2023-06-01', system_as_of => :'s1') r), 100);
SELECT pg_temp.check('system_as_of alone (valid time now)',
       (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', as_of => NULL, system_as_of => :'s1') r), 100);
SELECT pg_temp.check('as_of alone (system time now)',
       (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', as_of => '2023-06-01') r), 200);
SELECT pg_temp.check('settings untouched', pg_temp.settings(), '|');

\echo '=== the call overrides the session and gives it back ==='
SET og.valid_at = '2021-06-01';
SELECT pg_temp.check('session instant', (SELECT (r->>'s')::int FROM og_cypher('asof', :'q') r), 100);
SELECT pg_temp.check('as_of NULL is now, whatever the session says',
       (SELECT (r->>'s')::int FROM og_cypher('asof', :'q', '{}', as_of => NULL) r), 200);
SELECT pg_temp.check('session instant is back', pg_temp.settings(), '2021-06-01|');
SELECT pg_temp.check('and still read', (SELECT (r->>'s')::int FROM og_cypher('asof', :'q') r), 100);
RESET og.valid_at;

\echo '=== an error inside the call leaves no setting behind ==='
DO $$
DECLARE before text := pg_temp.settings(); seen text;
BEGIN
    BEGIN
        -- An unlabelled pattern refuses a point-in-time read in a graph with
        -- temporal types: an error raised while the instant is set.
        PERFORM og_cypher('asof', 'MATCH (n) RETURN n', '{}', as_of => '2021-06-01');
        RAISE EXCEPTION 'expected OG_TEMPORAL_UNSUPPORTED';
    EXCEPTION WHEN feature_not_supported THEN
        seen := pg_temp.settings();
    END;
    PERFORM pg_temp.check('in the handler', seen, before);
    PERFORM pg_temp.check('after the block', pg_temp.settings(), before);
END $$;
SET og.system_at = '2030-01-01';
DO $$
BEGIN
    BEGIN
        PERFORM og_cypher('asof', 'MATCH (p:Person) RETURN p.salary / 0', '{}', as_of => '2021-06-01', system_as_of => '2022-01-01');
    EXCEPTION WHEN others THEN NULL;
    END;
    PERFORM pg_temp.check('caller''s own setting survives an error', pg_temp.settings(), '|2030-01-01');
END $$;
RESET og.system_at;
-- At top level the failed statement's transaction is gone, and with it the setting.
\set ON_ERROR_STOP off
SELECT og_cypher('asof', 'MATCH (n) RETURN n', '{}', as_of => '2021-06-01'); -- EXPECT_ERROR
\set ON_ERROR_STOP on
SELECT pg_temp.check('after a failed statement', pg_temp.settings(), '|');

\echo '=== og_cypher_json ==='
SELECT pg_temp.check('og_cypher_json as_of', og_cypher_json('asof', :'q', '{}', as_of => '2021-06-01') -> 0 ->> 's', '100');
SELECT pg_temp.check('og_cypher_json old form', og_cypher_json('asof', :'q') -> 0 ->> 's', '200');
SELECT pg_temp.check('settings untouched', pg_temp.settings(), '|');

\echo '=== og.max_rows applies as in the 3-argument call ==='
SELECT og_cypher('asof', 'CREATE (:Person {name: "bob", salary: 1}), (:Person {name: "cy", salary: 2})');
SET og.max_rows = 2;
SELECT pg_temp.check('max_rows', (SELECT count(*) FROM og_cypher('asof', 'MATCH (p:Person) RETURN p.name', '{}', as_of => NULL)), 2::bigint);
RESET og.max_rows;

\echo '=== a write with as_of does what the same write under SET does ==='
BEGIN;
SET LOCAL og.valid_at = '2021-06-01';
SELECT og_cypher('asof', 'MATCH (p:Person {name: "ann"}) RETURN p.salary AS s') AS via_set \gset
ROLLBACK;
SELECT og_cypher('asof', 'MATCH (p:Person {name: "ann"}) RETURN p.salary AS s', '{}', as_of => '2021-06-01') AS via_arg \gset
SELECT pg_temp.check('read: SET vs argument', :'via_arg'::text, :'via_set'::text);
BEGIN;
SET LOCAL og.valid_at = '2021-06-01';
SELECT og_cypher('asof', 'MATCH (p:Person {name: "ann"}) SET p.note = "x" RETURN p.salary AS s') AS w_set \gset
ROLLBACK;
BEGIN;
SELECT og_cypher('asof', 'MATCH (p:Person {name: "ann"}) SET p.note = "x" RETURN p.salary AS s', '{}', as_of => '2021-06-01') AS w_arg \gset
ROLLBACK;
SELECT pg_temp.check('write: SET vs argument', :'w_arg'::text, :'w_set'::text);

\echo '=== the old call forms still resolve to the old function ==='
DO $$
DECLARE n int;
BEGIN
    -- Two and three arguments, typed and untyped, positional and named.
    PERFORM og_cypher('asof', 'MATCH (p:Person) RETURN count(p)');
    PERFORM og_cypher('asof', 'MATCH (p:Person) RETURN count(p)', '{}');
    PERFORM og_cypher('asof', 'MATCH (p:Person) RETURN count(p)', '{}'::jsonb);
    PERFORM og_cypher(graph => 'asof', query => 'MATCH (p:Person) RETURN count(p)');
    PERFORM og_cypher(graph => 'asof', query => 'MATCH (p:Person) RETURN count(p)', params => '{}');
    PERFORM og_cypher_json('asof', 'MATCH (p:Person) RETURN count(p)', '{}');
    SELECT count(*) INTO n FROM pg_proc WHERE proname = 'og_cypher';
    PERFORM pg_temp.check('og_cypher overloads', n, 2);
END $$;
-- Bolt sends ($1::text, $2::text, $3::text::jsonb); the portal and node-postgres
-- send untyped parameters.
PREPARE p3 AS SELECT og_cypher($1, $2, $3);
EXECUTE p3('asof', 'MATCH (p:Person) RETURN count(p) AS c', '{}');
PREPARE p2 AS SELECT og_cypher($1, $2);
EXECUTE p2('asof', 'MATCH (p:Person) RETURN count(p) AS c');
PREPARE pb AS SELECT og_cypher($1::text, $2::text, $3::text::jsonb)::text;
EXECUTE pb('asof', 'MATCH (p:Person) RETURN count(p) AS c', '{}');
DO $$ BEGIN
    PERFORM pg_temp.check('old signature', to_regprocedure('og_cypher(text,text,jsonb)') IS NOT NULL, true);
END $$;
\echo OG_TEST_END
