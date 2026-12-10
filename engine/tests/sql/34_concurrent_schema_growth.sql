-- Concurrent first-time schema growth (D27, defect E21) — the part one session
-- can check. The race itself is driven by tests/concurrency-schema.sh (N
-- sessions at once: same / different new properties, new labels, new
-- relationship types, the bulk UNWIND path, int8 -> float8 promotion, the SQL
-- API, readers during growth). This file pins the mechanism that script relies on:
--
--   * a write that does not grow the schema takes no catalog lock, so ordinary
--     writes to a graph do not wait for one another; one that does grow it takes
--     the per-graph catalog lock (and takes it before its read part);
--   * schema growth rebuilds the affected union views in place instead of
--     dropping every view of the graph: same OID, existing columns where they
--     were, new ones appended, and objects that depend on the view survive;
--   * a change touches only the views of the changed type and its ancestors;
--   * a promotion (int8 -> float8) leaves the views built, with the new type;
--   * declaring a property that is already declared identically is a no-op,
--     so a second session doing the same is not an error; a different
--     declaration of the same name is still refused;
--   * the SQL compiled inside a transaction that is changing the graph's schema
--     is not cached (it would outlive a rollback).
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

-- Does this transaction hold graph g's catalog lock (pg_advisory_xact_lock(
-- 0x6F670001, graph_id))?
CREATE FUNCTION pg_temp.catalog_locked(g text) RETURNS text
LANGUAGE sql AS $$
    SELECT (count(*) > 0)::text FROM pg_locks l
     WHERE l.pid = pg_backend_pid() AND l.locktype = 'advisory' AND l.granted
       AND l.classid = 1869021185::oid AND l.objsubid = 2
       AND l.objid = (SELECT graph_id FROM og_catalog.graph WHERE name = g)::oid
$$;

CREATE FUNCTION pg_temp.view_of(g text, label text) RETURNS regclass
LANGUAGE sql AS $$ SELECT to_regclass('og_data.v_' || og_type_id(g, label)) $$;

CREATE FUNCTION pg_temp.view_cols(g text, label text) RETURNS text
LANGUAGE sql AS $$
    SELECT string_agg(attname || ':' || format_type(atttypid, NULL), ',' ORDER BY attnum)
      FROM pg_attribute WHERE attrelid = pg_temp.view_of(g, label) AND attnum > 0 AND NOT attisdropped
$$;

SELECT og_create_graph('cg') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'CREATE (:P {id: 1, name: "a"}), (:P {id: 2, name: "b"}), (:Q {id: 1})') \g /dev/null
-- Reading a property builds the union view.
SELECT count(*) FROM og_cypher('cg', 'MATCH (p:P) RETURN p.name') \g /dev/null

CREATE TEMP TABLE v0 AS SELECT pg_temp.view_of('cg', 'P')::oid AS oid, pg_temp.view_cols('cg', 'P') AS cols;
SELECT pg_temp.expect('setup: view built', (SELECT (oid IS NOT NULL)::text FROM v0), 'true');
SELECT pg_temp.expect('setup: columns', (SELECT cols FROM v0), 'id:bigint,type_id:integer,p_id:bigint,p_name:text,__ext:jsonb');
-- Something of the user's that depends on the view.
DO $$ BEGIN
    EXECUTE format('CREATE VIEW public.p_names AS SELECT id, p_name FROM %s', pg_temp.view_of('cg', 'P'));
END $$;

-- 1. A write that does not grow the schema takes no catalog lock.
BEGIN;
SELECT count(*) FROM og_cypher('cg', 'CREATE (:P {id: 3, name: "c"})') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'MATCH (a:P {id: 1}), (b:Q {id: 1}) CREATE (a)-[:K]->(b)') \g /dev/null
SELECT pg_temp.expect('first relationship type takes the catalog lock', pg_temp.catalog_locked('cg'), 'true');
COMMIT;
BEGIN;
SELECT count(*) FROM og_cypher('cg', 'CREATE (:P {id: 4, name: "d"})') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'MATCH (a:P {id: 2}), (b:Q {id: 1}) CREATE (a)-[:K]->(b)') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'MATCH (a:P {id: 2}) SET a.name = "bb"') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'UNWIND [5, 6] AS i CREATE (:P {id: i, name: "e"})') \g /dev/null
SELECT og_create_node('cg', 'P', '{"id": 7, "name": "f"}') \g /dev/null
SELECT pg_temp.expect('writes into existing types and properties take no catalog lock',
       pg_temp.catalog_locked('cg'), 'false');
COMMIT;

-- 2. A new property: the catalog lock, taken before the read part.
BEGIN;
SELECT count(*) FROM og_cypher('cg', 'MATCH (a:P {id: 1}) SET a.fresh = 1') \g /dev/null
SELECT pg_temp.expect('a new property takes the catalog lock', pg_temp.catalog_locked('cg'), 'true');
COMMIT;
SELECT pg_temp.expect('the view kept its OID', (SELECT (pg_temp.view_of('cg', 'P')::oid = oid)::text FROM v0), 'true');
SELECT pg_temp.expect('existing columns stay in place, the new one is appended',
       pg_temp.view_cols('cg', 'P'), 'id:bigint,type_id:integer,p_id:bigint,p_name:text,__ext:jsonb,p_fresh:bigint');
SELECT pg_temp.expect('a dependent view survived', (to_regclass('public.p_names') IS NOT NULL)::text, 'true');
SELECT pg_temp.expect('and the new column reads through the view',
       (SELECT og_cypher('cg', 'MATCH (p:P) WHERE p.fresh = 1 RETURN count(p) AS c')->>'c'), '1');

-- 3. Unrelated growth in the same graph leaves the view alone; a new subtype
--    rebuilds it in place, with the subtype's rows.
SELECT count(*) FROM og_cypher('cg', 'CREATE (:Other {z: 1})') \g /dev/null
SELECT count(*) FROM og_cypher('cg', 'MATCH (q:Q) SET q.newq = 2') \g /dev/null
SELECT pg_temp.expect('unrelated growth: same view', (SELECT (pg_temp.view_of('cg', 'P')::oid = oid)::text FROM v0), 'true');
SELECT count(*) FROM og_cypher('cg', 'CREATE (:P:Sub {id: 100, name: "s", only_sub: true})') \g /dev/null
SELECT pg_temp.expect('new subtype: same view', (SELECT (pg_temp.view_of('cg', 'P')::oid = oid)::text FROM v0), 'true');
SELECT pg_temp.expect('new subtype: its rows and columns in the parent view',
       (SELECT og_cypher('cg', 'MATCH (p:P) WHERE p.only_sub RETURN count(p) AS c')->>'c'), '1');
SELECT pg_temp.expect('parent count', (SELECT og_cypher('cg', 'MATCH (p:P) RETURN count(p) AS c')->>'c'), '8');

-- 4. The same through the SQL API, and re-declaration.
SELECT og_add_property('cg', 'P', 'declared', 'int8');
SELECT og_add_property('cg', 'P', 'declared', 'int8');   -- identical: nothing to do
SELECT pg_temp.expect('declared once', (SELECT count(*)::text FROM og_catalog.property
        WHERE type_id = og_type_id('cg', 'P') AND name = 'declared'), '1');
SELECT pg_temp.expect_fail($q$SELECT og_add_property('cg', 'P', 'declared', 'text')$q$,
       '%already exists on ''P'' as int8%');
SELECT pg_temp.expect('add_property: same view', (SELECT (pg_temp.view_of('cg', 'P')::oid = oid)::text FROM v0), 'true');
SELECT pg_temp.expect('add_property: still depended on', (to_regclass('public.p_names') IS NOT NULL)::text, 'true');

-- 5. A promotion changes a column's type: the view cannot keep its OID (and,
--    as before D27, a view of the user's on top of it goes with it), but it is
--    rebuilt before the write commits — never left missing.
DROP VIEW public.p_names;
SELECT count(*) FROM og_cypher('cg', 'MATCH (p:P {id: 1}) SET p.fresh = 1.5') \g /dev/null
SELECT pg_temp.expect('promoted', (SELECT data_type FROM og_catalog.property
        WHERE type_id = og_type_id('cg', 'P') AND name = 'fresh'), 'float8');
SELECT pg_temp.expect('view rebuilt with the new type',
       (SELECT (pg_temp.view_cols('cg', 'P') LIKE '%p_fresh:double precision%')::text), 'true');
SELECT pg_temp.expect('promoted value reads', (SELECT og_cypher('cg', 'MATCH (p:P {id: 1}) RETURN p.fresh AS f')->>'f'), '1.5');

-- 6. A query compiled in a transaction that changes the schema and then rolls
--    back must not leave a cached plan naming what the rollback removed.
BEGIN;
SELECT count(*) FROM og_cypher('cg', 'CREATE (:Ghost {g: 1})') \g /dev/null
SELECT pg_temp.expect('inside: ghost visible', (SELECT og_cypher('cg', 'MATCH (n:Ghost) RETURN count(n) AS c')->>'c'), '1');
ROLLBACK;
SELECT pg_temp.expect('after rollback: no ghost, no stale plan',
       (SELECT og_cypher('cg', 'MATCH (n:Ghost) RETURN count(n) AS c')->>'c'), '0');

DO $$ BEGIN
    IF (SELECT count(*) FROM og_check_integrity()) <> 0 THEN
        RAISE EXCEPTION 'integrity: %', (SELECT string_agg(x::text, '; ') FROM og_check_integrity() x);
    END IF;
END $$;
\echo OG_TEST_END
