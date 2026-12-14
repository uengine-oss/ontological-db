-- Schema changes other than growth keep the graph's union views (D37).
--
-- D27 made schema *growth* (a first label, relationship type or property, the
-- int8 -> float8 promotion) rebuild only the views it affects, in place. Every
-- other DDL path still dropped every union view of the graph after its DDL:
-- og_create_index, og_enable_rls / og_disable_rls, schema evolution
-- (og_schema_* phases), label adoption, og_map_table / og_materialize_mapping,
-- virtual types, og_enable_temporal / og_enable_stamping, og_add_role /
-- og_add_rule, og_drop_type, og_relabel, TypeQL define, the Cypher label rename.
-- A reader that had compiled a view name just before then failed with
-- "relation does not exist", and the drop after the DDL deadlocked with readers
-- holding a view and waiting for the table. This file pins, in one session:
--
--   * after each of those paths every union view that existed still exists with
--     the same OID (a column that changed type is the one exception), and a
--     user's view built on one survives;
--   * a dropped property or subtype stays in the view as a typed NULL column;
--   * a change that has to rebuild a view with a column of a different type
--     (the promotion, alter_property_type) refuses while a user's view depends
--     on it, instead of dropping that view with CASCADE;
--   * with postgres_fdw available, a second connection (a loopback foreign
--     table whose remote query takes an advisory lock) holds a lock while this
--     session works:
--       - the view-build lock: a read reads the view body inline, builds and
--         caches nothing, and the next read builds the view;
--       - the catalog lock: a transaction that already read the graph and then
--         grows its schema fails at once with SQLSTATE 40001 (before: it waited
--         and the deadlock detector had to break the cycle); single-statement
--         writes whose growth the up-front check used to miss wait for the lock
--         before reading (SQLSTATE 55P03 under lock_timeout, never 40001), and a
--         write that grows nothing does not wait at all.
-- The multi-session races themselves are in tests/concurrency-schema.sh.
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

CREATE FUNCTION pg_temp.cy(q text, p jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$ SELECT og_cypher('dk', q, p)->>'c' $$;

CREATE FUNCTION pg_temp.v(label text) RETURNS oid
LANGUAGE sql AS $$ SELECT to_regclass('og_data.v_' || og_type_id('dk', label))::oid $$;
CREATE FUNCTION pg_temp.ve(label text) RETURNS oid
LANGUAGE sql AS $$ SELECT to_regclass('og_data.ve_' || og_type_id('dk', label))::oid $$;

CREATE FUNCTION pg_temp.cols(label text) RETURNS text
LANGUAGE sql AS $$
    SELECT string_agg(attname || ':' || format_type(atttypid, NULL), ',' ORDER BY attnum)
      FROM pg_attribute WHERE attrelid = pg_temp.v(label) AND attnum > 0 AND NOT attisdropped
$$;

-- Every view recorded in `oids` still there, same OID.
CREATE FUNCTION pg_temp.views_kept(what text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE r record; now oid;
BEGIN
    FOR r IN SELECT * FROM oids LOOP
        now := CASE WHEN r.edge THEN pg_temp.ve(r.label) ELSE pg_temp.v(r.label) END;
        IF now IS DISTINCT FROM r.oid THEN
            RAISE EXCEPTION '%: the view of % was % and is now %', what, r.label, r.oid, now;
        END IF;
    END LOOP;
    IF to_regclass('public.p_user') IS NULL THEN
        RAISE EXCEPTION '%: the user view on v_P was dropped', what;
    END IF;
END $$;

SELECT og_create_graph('dk') \g /dev/null
SELECT count(*) FROM og_cypher('dk', 'CREATE (:P {id: 1, name: "a", num: 1, cnt: 1, gone: "x"}),
                                             (:P {id: 2, name: "b", num: 2, cnt: 2, gone: "y"}),
                                             (:P:Sub {id: 3, name: "s", only_sub: 7}),
                                             (:Q {id: 1, only_on_q: 1}), (:R {id: 9})') \g /dev/null
SELECT count(*) FROM og_cypher('dk', 'MATCH (a:P {id: 1}), (b:Q {id: 1}) CREATE (a)-[:K {w: 1}]->(b)') \g /dev/null
-- Reading builds the union views.
SELECT pg_temp.expect('setup P', pg_temp.cy('MATCH (p:P) RETURN count(p.name) AS c'), '3');
SELECT pg_temp.expect('setup Sub', pg_temp.cy('MATCH (p:Sub) RETURN count(p) AS c'), '1');
SELECT pg_temp.expect('setup Q', pg_temp.cy('MATCH (q:Q) RETURN count(q) AS c'), '1');
SELECT pg_temp.expect('setup R', pg_temp.cy('MATCH (r:R) RETURN count(r) AS c'), '1');
SELECT pg_temp.expect('setup K', pg_temp.cy('MATCH (:P)-[k:K]->(:Q) RETURN count(k.w) AS c'), '1');
CREATE TEMP TABLE oids AS
    SELECT l AS label, false AS edge, pg_temp.v(l) AS oid FROM unnest(ARRAY['P', 'Sub', 'Q', 'R']) l
    UNION ALL SELECT 'K', true, pg_temp.ve('K');
SELECT pg_temp.expect('setup: five views', (SELECT count(oid)::text FROM oids), '5');
DO $$ BEGIN
    EXECUTE format('CREATE VIEW public.p_user AS SELECT id, p_name FROM og_data.v_%s', og_type_id('dk', 'P'));
END $$;

-- 1. og_create_index
SELECT og_create_index('dk', 'P', 'name') \g /dev/null
SELECT pg_temp.views_kept('og_create_index');
SELECT pg_temp.expect('index built on both tables', (SELECT count(*)::text FROM pg_indexes
        WHERE schemaname = 'og_data' AND indexname LIKE 'ix\_%\_p\_name'), '2');

-- 2. RLS on and off
SELECT og_enable_rls('dk', 'P', 'p_id <> 2') \g /dev/null
SELECT pg_temp.views_kept('og_enable_rls');
SELECT pg_temp.expect('policies on both tables', (SELECT count(*)::text FROM pg_policies
        WHERE schemaname = 'og_data' AND policyname = 'og_policy'), '2');
SELECT pg_temp.expect('reads', pg_temp.cy('MATCH (p:P) RETURN count(p) AS c'), '3');
SELECT og_disable_rls('dk', 'P') \g /dev/null
SELECT pg_temp.views_kept('og_disable_rls');
SELECT pg_temp.expect('RLS off', (SELECT count(*)::text FROM pg_policies
        WHERE schemaname = 'og_data' AND policyname = 'og_policy'), '0');

-- 3. Catalog-only changes, stamps, the hand-run relabel
SELECT og_add_rule('dk', 'K', 'transitive') \g /dev/null
SELECT og_add_role('dk', 'K', 'from', 'P', 1) \g /dev/null
SELECT og_enable_stamping('dk', 'R') \g /dev/null
SELECT og_relabel((SELECT graph_id FROM og_catalog.graph WHERE name = 'dk')) \g /dev/null
SELECT pg_temp.views_kept('rule, role, stamping, relabel');

-- 4. Temporal: the view gains its history branches in place
SELECT og_enable_temporal('dk', 'Q') \g /dev/null
SELECT pg_temp.views_kept('og_enable_temporal');
SELECT pg_temp.expect('temporal Q reads', pg_temp.cy('MATCH (q:Q) RETURN count(q) AS c'), '1');

-- 5. Schema evolution
SELECT og_schema_apply('dk', '{"kind":"rename_property","type":"P","property":"num","new_name":"amount"}') \g /dev/null
SELECT pg_temp.views_kept('rename_property');
SELECT pg_temp.expect('renamed property reads', pg_temp.cy('MATCH (p:P) RETURN sum(p.amount) AS c'), '3');
SELECT og_schema_apply('dk', '{"kind":"drop_property","type":"P","property":"gone"}') \g /dev/null
SELECT pg_temp.views_kept('drop_property');
SELECT pg_temp.expect('dropped property: column gone from the table', (SELECT count(*)::text
        FROM pg_attribute WHERE attname = 'p_gone' AND NOT attisdropped
         AND attrelid = to_regclass('og_data.n_' || og_type_id('dk', 'P'))), '0');
SELECT pg_temp.expect('dropped property: a typed NULL column in the view',
       (SELECT (pg_temp.cols('P') LIKE '%p_gone:text%')::text), 'true');
SELECT pg_temp.expect('dropped property: reads as null', pg_temp.cy('MATCH (p:P) RETURN count(p.gone) AS c'), '0');
SELECT og_schema_apply('dk', '{"kind":"set_required","type":"P","property":"name"}') \g /dev/null
SELECT og_schema_apply('dk', '{"kind":"add_unique","type":"P","property":"id"}') \g /dev/null
SELECT pg_temp.views_kept('set_required, add_unique');
SELECT og_schema_apply('dk', '{"kind":"add_parent","type":"Q","parent":"R"}') \g /dev/null
SELECT pg_temp.views_kept('add_parent');
SELECT pg_temp.expect('add_parent: R stacks Q', pg_temp.cy('MATCH (r:R) RETURN count(r) AS c'), '2');
SELECT og_schema_apply('dk', '{"kind":"remove_parent","type":"Q","parent":"R"}') \g /dev/null
SELECT pg_temp.views_kept('remove_parent');
SELECT pg_temp.expect('remove_parent: R alone again', pg_temp.cy('MATCH (r:R) RETURN count(r) AS c'), '1');
SELECT og_schema_apply('dk', '{"kind":"rename_type","type":"R","new_name":"R2"}') \g /dev/null
UPDATE oids SET label = 'R2' WHERE label = 'R';
SELECT pg_temp.views_kept('rename_type');
-- A column changing type cannot be followed in place; with a user's view on
-- the union view that is refused, not cascaded.
SELECT pg_temp.expect_fail($q$SELECT og_schema_apply('dk', '{"kind":"alter_property_type","type":"P","property":"amount","to":"float"}')$q$,
       '%view(s) public.p_user depend on it%');
SELECT pg_temp.views_kept('alter_property_type refused');

-- 6. Label adoption: a constraint declares Doc as an empty root; the first
--    (:P:Doc) write places it under P.
SELECT count(*) FROM og_cypher('dk', 'CREATE CONSTRAINT doc_id IF NOT EXISTS FOR (d:Doc) REQUIRE d.id IS UNIQUE') \g /dev/null
SELECT count(*) FROM og_cypher('dk', 'CREATE (:P:Doc {id: 50, name: "d"})') \g /dev/null
SELECT pg_temp.expect('adopted', (SELECT og_is_subtype(og_type_id('dk', 'Doc'), og_type_id('dk', 'P'))::text), 'true');
SELECT pg_temp.views_kept('label adoption');
SELECT pg_temp.expect('adopted rows read through P', pg_temp.cy('MATCH (p:P) RETURN count(p) AS c'), '4');

-- 7. og_drop_type of a subtype: the parent's view keeps its OID and loses the rows
SELECT og_drop_type('dk', 'Sub', true) \g /dev/null
DELETE FROM oids WHERE label = 'Sub';
SELECT pg_temp.views_kept('og_drop_type');
SELECT pg_temp.expect('dropped subtype rows gone', pg_temp.cy('MATCH (p:P) RETURN count(p) AS c'), '3');
SELECT pg_temp.expect('the subtype''s column stays as a typed NULL',
       (SELECT (pg_temp.cols('P') LIKE '%p_only_sub:bigint%')::text), 'true');

-- 8. og_map_table and og_materialize_mapping: the type's storage is replaced
CREATE TABLE public.dk_src (k int, label text);
INSERT INTO public.dk_src VALUES (1, 'one'), (2, 'two');
SELECT count(*) FROM og_cypher('dk', 'CREATE (:M {label: "seed"})') \g /dev/null
SELECT count(*) FROM og_cypher('dk', 'MATCH (m:M) DELETE m') \g /dev/null
SELECT pg_temp.expect('M view', pg_temp.cy('MATCH (m:M) RETURN count(m) AS c'), '0');
INSERT INTO oids VALUES ('M', false, pg_temp.v('M'));
SELECT og_map_table('dk', 'public.dk_src', 'M', 'k', '{"label": "label"}') \g /dev/null
SELECT pg_temp.views_kept('og_map_table');
SELECT pg_temp.expect('mapped rows read', pg_temp.cy('MATCH (m:M) RETURN count(m.label) AS c'), '2');
SELECT og_materialize_mapping('dk', 'M') \g /dev/null
SELECT pg_temp.views_kept('og_materialize_mapping');
SELECT pg_temp.expect('materialised rows read', pg_temp.cy('MATCH (m:M) RETURN count(m.label) AS c'), '2');

-- 9. The Cypher rename (REMOVE n:Old SET n:New)
SELECT count(*) FROM og_cypher('dk', 'MATCH (n:R2) REMOVE n:R2 SET n:R3') \g /dev/null
UPDATE oids SET label = 'R3' WHERE label = 'R2';
SELECT pg_temp.views_kept('label rename');
SELECT pg_temp.expect('renamed alias view', (to_regclass('og_data."R3"') IS NOT NULL AND to_regclass('og_data."R2"') IS NULL)::text, 'true');

-- 10. The promotion with a user's view on the union view: refused, nothing
--     dropped; without it the view is rebuilt with the new type.
SELECT pg_temp.expect_fail($q$SELECT og_cypher('dk', 'MATCH (p:P {id: 1}) SET p.cnt = 1.5')$q$,
       '%view(s) public.p_user depend on it%');
SELECT pg_temp.views_kept('promotion refused');
SELECT pg_temp.expect('still int8', (SELECT data_type FROM og_catalog.property
        WHERE type_id = og_type_id('dk', 'P') AND name = 'cnt'), 'int8');
DROP VIEW public.p_user;
SELECT count(*) FROM og_cypher('dk', 'MATCH (p:P {id: 1}) SET p.cnt = 1.5') \g /dev/null
SELECT pg_temp.expect('promoted', (SELECT (pg_temp.cols('P') LIKE '%p_cnt:double precision%')::text), 'true');
SELECT og_schema_apply('dk', '{"kind":"alter_property_type","type":"P","property":"amount","to":"float"}') \g /dev/null
SELECT pg_temp.expect('altered', (SELECT (pg_temp.cols('P') LIKE '%p_num:double precision%')::text), 'true');
SELECT pg_temp.expect('altered reads', pg_temp.cy('MATCH (p:P) RETURN sum(p.amount) AS c'), '3.0');

-- 11. A second connection, through a loopback postgres_fdw foreign table whose
--     remote query takes an advisory lock and keeps it until this transaction
--     ends. Skipped where postgres_fdw is not installed.
CREATE TABLE public.dk_key (k1 int4, k2 int4);
CREATE VIEW public.dk_hold AS SELECT pg_try_advisory_xact_lock(k1, k2) AS got FROM public.dk_key;
CREATE FUNCTION pg_temp.loopback() RETURNS bool
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'postgres_fdw') THEN
        RAISE WARNING '41_ddl_keeps_views: postgres_fdw not available, second-connection checks skipped';
        RETURN false;
    END IF;
    CREATE EXTENSION IF NOT EXISTS postgres_fdw;
    EXECUTE format('CREATE SERVER dk_loop FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host %L, port %L, dbname %L)',
                   '127.0.0.1', current_setting('port'), current_database());
    EXECUTE format('CREATE USER MAPPING FOR CURRENT_USER SERVER dk_loop OPTIONS (user %L)', current_user);
    CREATE FOREIGN TABLE public.dk_hold_ft (got bool) SERVER dk_loop OPTIONS (schema_name 'public', table_name 'dk_hold');
    RETURN true;
END $$;
SELECT pg_temp.loopback() AS loopback \gset
-- (key, sub-key) of the lock the remote side will take; set and committed
-- before the transaction that uses it, so the remote session sees it.
CREATE FUNCTION pg_temp.set_key(k1 int4, k2 int4) RETURNS void
LANGUAGE sql AS $$ DELETE FROM public.dk_key; INSERT INTO public.dk_key VALUES (k1, k2) $$;
-- Take it remotely: true when the remote side got it.
CREATE FUNCTION pg_temp.hold() RETURNS bool
LANGUAGE plpgsql AS $$
DECLARE g bool;
BEGIN
    EXECUTE 'SELECT got FROM public.dk_hold_ft' INTO g;
    RETURN g;
END $$;
-- SQLSTATE of a statement, or 'ok'.
CREATE FUNCTION pg_temp.state_of(q text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE q;
    RETURN 'ok';
EXCEPTION WHEN others THEN
    RETURN SQLSTATE;
END $$;

\if :loopback
-- 11a. The view-build lock (0x6F670002, type_id * 2) of a view not built yet.
SELECT count(*) FROM og_cypher('dk', 'CREATE (:W {id: 1}), (:W {id: 2})') \g /dev/null
SELECT pg_temp.expect('W has no view yet', (pg_temp.v('W') IS NULL)::text, 'true');
SELECT pg_temp.set_key(1869021186, og_type_id('dk', 'W') * 2);
BEGIN;
SELECT pg_temp.expect('remote holds the build lock', pg_temp.hold()::text, 'true');
SELECT pg_temp.expect('read through the inline body', pg_temp.cy('MATCH (w:W) RETURN count(w) AS c'), '2');
SELECT pg_temp.expect('nothing built while another session holds the lock', (pg_temp.v('W') IS NULL)::text, 'true');
COMMIT;
SELECT pg_temp.expect('same query after: reads', pg_temp.cy('MATCH (w:W) RETURN count(w) AS c'), '2');
SELECT pg_temp.expect('and was not cached inline: it built the view', (pg_temp.v('W') IS NOT NULL)::text, 'true');

-- 11b. The catalog lock (0x6F670001, graph_id) held by another session.
SELECT pg_temp.set_key(1869021185, (SELECT graph_id FROM og_catalog.graph WHERE name = 'dk'));
-- A transaction that read P and then grows it: 40001 at once, not a wait.
BEGIN;
SET LOCAL lock_timeout = '3s';
SELECT pg_temp.expect('remote holds the catalog lock', pg_temp.hold()::text, 'true');
SELECT pg_temp.expect('read first', pg_temp.cy('MATCH (p:P) RETURN count(p) AS c'), '3');
SELECT pg_temp.expect('then grow: retryable error',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'MATCH (p:P {id: 1}) SET p.brand_new = 1')$q$), '40001');
SELECT pg_temp.expect('the SQL API too',
       pg_temp.state_of($q$SELECT og_add_property('dk', 'P', 'brand_new2', 'int8')$q$), '40001');
COMMIT;
-- Single-statement writes the up-front check used to miss now wait for the
-- lock before their read part (55P03 under lock_timeout), not fail with 40001
-- after it; a write that grows nothing does not wait.
BEGIN;
SET LOCAL lock_timeout = '300ms';
SELECT pg_temp.expect('remote holds the catalog lock', pg_temp.hold()::text, 'true');
SELECT pg_temp.expect('SET += unwound row with a new key',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row',
                                            '{"rows": [{"id": 1, "fresh_a": 1}]}')$q$), '55P03');
SELECT pg_temp.expect('SET += a field of an unwound row',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row.props',
                                            '{"rows": [{"id": 1, "props": {"fresh_b": 1}}]}')$q$), '55P03');
SELECT pg_temp.expect('SET += a computed map',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'MATCH (p:P {id: 1}) SET p += {fresh_c: 1, name: p.name}')$q$), '55P03');
SELECT pg_temp.expect('float parameter into an int8 column',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'MATCH (q:Q {id: 1}) SET q.only_on_q = $f', '{"f": 2.5}')$q$), '55P03');
SELECT pg_temp.expect('float field of an unwound row into an int8 column',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'UNWIND $rows AS r MATCH (q:Q {id: r.id}) SET q.only_on_q = r.v',
                                            '{"rows": [{"id": 1, "v": 0.5}]}')$q$), '55P03');
SELECT pg_temp.expect('unlabelled variable, key declared on another type',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'MATCH (n) WHERE n.id = 1 SET n.only_on_q = 3')$q$), '55P03');
SELECT pg_temp.expect('no growth: no wait',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row',
                                            '{"rows": [{"id": 1, "name": "aa"}]}')$q$), 'ok');
SELECT pg_temp.expect('no growth: integer parameter, no wait',
       pg_temp.state_of($q$SELECT og_cypher('dk', 'MATCH (q:Q {id: 1}) SET q.only_on_q = $f', '{"f": 4}')$q$), 'ok');
COMMIT;
-- Without the other session, the same writes go through.
SELECT count(*) FROM og_cypher('dk', 'UNWIND $rows AS row MATCH (p:P {id: row.id}) SET p += row',
                               '{"rows": [{"id": 1, "fresh_a": 1}]}') \g /dev/null
SELECT count(*) FROM og_cypher('dk', 'MATCH (n) WHERE n.id = 9 SET n.only_on_q = 3') \g /dev/null
SELECT pg_temp.expect('grown', pg_temp.cy('MATCH (p:P) RETURN count(p.fresh_a) AS c'), '1');
SELECT pg_temp.expect('promotion by parameter', (SELECT og_cypher('dk', 'MATCH (q:Q {id: 1}) SET q.only_on_q = $f RETURN q.only_on_q AS c', '{"f": 2.5}')->>'c'), '2.5');
DROP USER MAPPING FOR CURRENT_USER SERVER dk_loop;
DROP SERVER dk_loop CASCADE;
\endif

DO $$ BEGIN
    IF (SELECT count(*) FROM og_check_integrity()) <> 0 THEN
        RAISE EXCEPTION 'integrity: %', (SELECT string_agg(x::text, '; ') FROM og_check_integrity() x);
    END IF;
END $$;
\echo OG_TEST_END
