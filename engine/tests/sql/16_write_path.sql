-- Write paths (docs/06_data/11_storage_v2_improvements.md, step 1).
--
--   SV-05  a write that widens a column to text must survive a type view that
--          someone has already read, on plain and temporal types, and on a
--          property inherited from a parent;
--   SV-09  adjacency append across segment boundaries, with deletes in between,
--          keeps every segment aligned and `og_check_integrity()` clean;
--   SV-02  og_create_edge refuses endpoints that do not exist or belong to
--          another graph.
--
-- Asserts rather than prints; ON_ERROR_STOP makes any failed check fail the
-- suite. Expected errors are caught in-file, so none reach the output.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect_fail(q text, state text, pattern text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    failed bool := false;
    st text;
    msg text;
BEGIN
    BEGIN
        EXECUTE q;
    EXCEPTION WHEN others THEN
        failed := true; st := SQLSTATE; msg := SQLERRM;
    END;
    IF NOT failed THEN
        RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
    END IF;
    IF state IS NOT NULL AND st <> state THEN
        RAISE EXCEPTION 'expected SQLSTATE % from [%], got % (%)', state, q, st, msg;
    END IF;
    IF pattern IS NOT NULL AND msg NOT LIKE pattern THEN
        RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
    END IF;
END $$;

-- The physical type of a property's column on one type.
CREATE FUNCTION pg_temp.coltype(rel text, col text) RETURNS text LANGUAGE sql AS $$
    SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a
     WHERE a.attrelid = to_regclass(rel) AND a.attname = col AND NOT a.attisdropped
$$;

-- ---------------------------------------------------------------------------
-- (a) SV-05 — "case B": read the type, then write a value its column cannot hold
-- ---------------------------------------------------------------------------
\echo '--- widening after the type view exists ---'
-- Since D12 a mismatch is refused by default (25_property_types.sql); the
-- widening these checks exercise is reachable only under the transitional
-- og.type_mismatch = 'text', and must still be correct there.
SET og.type_mismatch = 'text';
SELECT og_create_graph('wp') \g /dev/null
SELECT og_cypher('wp', 'CREATE (:Item {code: 1})') \g /dev/null

DO $$
DECLARE tid int := og_type_id('wp', 'Item');
BEGIN
    ASSERT (SELECT data_type FROM og_catalog.property WHERE type_id = tid AND name = 'code') = 'int8',
        'precondition: code should have been inferred as int8';
    -- This query is also the one re-run below: same text, same session, so it
    -- is served from the plan cache unless the schema version moved.
    ASSERT (SELECT og_cypher('wp', 'MATCH (n:Item) RETURN n.code AS c')->>'c') = '1';
    ASSERT to_regclass('og_data.v_' || tid) IS NOT NULL,
        'precondition: reading the type should have built its union view';
END $$;

-- Again, now that the view outlives the transaction that built it: this run is
-- the one that lands in the plan cache (a view created in the same transaction
-- keeps its SQL out of the cache — see 12_view_rollback.sql).
SELECT og_cypher('wp', 'MATCH (n:Item) RETURN n.code AS c') \g /dev/null

-- psql variables do not reach inside a DO block's dollar quotes; a temp table does.
CREATE TEMP TABLE ver_before AS SELECT last_value AS v FROM og_catalog.schema_version_seq;

-- Used to fail: ALTER COLUMN … TYPE text was refused because v_<tid> read it.
SELECT og_cypher('wp', 'CREATE (:Item {code: "A-7"})') \g /dev/null

DO $$
DECLARE tid int := og_type_id('wp', 'Item');
        got text;
BEGIN
    ASSERT (SELECT data_type FROM og_catalog.property WHERE type_id = tid AND name = 'code') = 'text',
        'catalog should record the widened type';
    ASSERT pg_temp.coltype('og_data.n_' || tid, 'p_code') = 'text',
        'the column itself should be text';
    SELECT string_agg(r->>'c', ',' ORDER BY r->>'c') INTO got
      FROM og_cypher('wp', 'MATCH (n:Item) RETURN n.code AS c') r;
    IF got IS DISTINCT FROM '1,A-7' THEN
        RAISE EXCEPTION 'after widening: expected 1,A-7, got %', got;
    END IF;
    -- The alias view is rebuilt on the new column type.
    ASSERT (SELECT count(*) FROM og_data."Item") = 2, 'alias view lost after widening';
    ASSERT EXISTS (SELECT 1 FROM og_catalog.schema_version
                    WHERE graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'wp')
                      AND description LIKE 'widen Item.code%'),
        'widening should record a schema version';
END $$;

DO $$
BEGIN
    ASSERT (SELECT last_value FROM og_catalog.schema_version_seq) > (SELECT v FROM ver_before),
        'widening should bump the schema version (plan cache key)';
END $$;

-- An inherited property: widening it from the child must widen the parent too,
-- or the parent's union view stacks int8 on text and can no longer be built.
\echo '--- widening an inherited property ---'
SELECT og_create_type('wp', 'Base', 'entity') \g /dev/null
SELECT og_create_type('wp', 'Kid', 'entity', ARRAY['Base']) \g /dev/null
SELECT og_add_property('wp', 'Base', 'rank', 'long') \g /dev/null
SELECT og_create_node('wp', 'Base', '{"rank": 1}') \g /dev/null
SELECT og_create_node('wp', 'Kid', '{"rank": 2}') \g /dev/null

DO $$
DECLARE got text;
BEGIN
    SELECT string_agg(r->>'r', ',' ORDER BY r->>'r') INTO got
      FROM og_cypher('wp', 'MATCH (n:Base) RETURN n.rank AS r') r;
    ASSERT got = '1,2', format('precondition: Base ranks %s', got);
END $$;

SELECT og_create_node('wp', 'Kid', '{"rank": "high"}') \g /dev/null

DO $$
DECLARE got text;
BEGIN
    ASSERT pg_temp.coltype('og_data.n_' || og_type_id('wp', 'Base'), 'p_rank') = 'text',
        'the parent declaring the property should have been widened with the child';
    ASSERT pg_temp.coltype('og_data.n_' || og_type_id('wp', 'Kid'), 'p_rank') = 'text';
    SELECT string_agg(r->>'r', ',' ORDER BY r->>'r') INTO got
      FROM og_cypher('wp', 'MATCH (n:Base) RETURN n.rank AS r') r;
    IF got IS DISTINCT FROM '1,2,high' THEN
        RAISE EXCEPTION 'parent read after widening the child: expected 1,2,high, got %', got;
    END IF;
    SELECT string_agg(r->>'r', ',' ORDER BY r->>'r') INTO got
      FROM og_cypher('wp', 'MATCH (n:Kid) RETURN n.rank AS r') r;
    IF got IS DISTINCT FROM '2,high' THEN
        RAISE EXCEPTION 'child read after widening: expected 2,high, got %', got;
    END IF;
END $$;

-- A temporal type: the history table and the union view over it must follow.
\echo '--- widening a temporal type ---'
SELECT og_create_type('wp', 'Gauge', 'entity') \g /dev/null
SELECT og_add_property('wp', 'Gauge', 'level', 'long') \g /dev/null
SELECT og_enable_temporal('wp', 'Gauge') \g /dev/null
SELECT og_cypher('wp', 'CREATE (:Gauge {level: 3})') \g /dev/null

DO $$
BEGIN
    ASSERT (SELECT og_cypher('wp', 'MATCH (g:Gauge) RETURN g.level AS l')->>'l') = '3';
    ASSERT to_regclass('og_data.v_' || og_type_id('wp', 'Gauge')) IS NOT NULL,
        'precondition: reading the temporal type should have built its union view';
END $$;

SELECT og_cypher('wp', 'MATCH (g:Gauge) SET g.level = "high"') \g /dev/null

DO $$
DECLARE tid int := og_type_id('wp', 'Gauge');
        bad int;
BEGIN
    ASSERT (SELECT og_cypher('wp', 'MATCH (g:Gauge) RETURN g.level AS l')->>'l') = 'high',
        'temporal read after widening';
    ASSERT pg_temp.coltype('og_data.n_' || tid, 'p_level') = 'text';
    ASSERT pg_temp.coltype('og_data.h_' || tid, 'p_level') = 'text',
        'the history table should have been widened with the storage table';
    -- Whatever history captured is the old value, now as text.
    EXECUTE format('SELECT count(*) FROM og_data.h_%s WHERE p_level NOT IN (''3'', ''high'')', tid)
       INTO bad;
    ASSERT bad = 0, 'history holds a value that is neither the old nor the new one';
END $$;

RESET og.type_mismatch;

-- 'wp' is not dropped: dropping a graph leaves its h_<tid> behind (SV-01), and
-- neither the integrity checks below nor this file's verdict should depend on
-- whether og_check_integrity() reports that yet. Each file gets a fresh database.

-- ---------------------------------------------------------------------------
-- (b) SV-09 — adjacency segments across the 256 boundary, with deletes between
-- ---------------------------------------------------------------------------
\echo '--- adjacency append / remove ---'
SELECT og_create_graph('wpa') \g /dev/null
SELECT og_create_type('wpa', 'Hub', 'entity') \g /dev/null
SELECT og_create_type('wpa', 'Leaf', 'entity') \g /dev/null
SELECT og_create_type('wpa', 'LINK', 'relation') \g /dev/null

-- Every neighbour in every segment of `src` must be the far end of the edge at
-- the same array index.
CREATE FUNCTION pg_temp.misaligned(src int8, etype int4) RETURNS int8 LANGUAGE sql AS $$
    SELECT count(*) FROM og_data.og_adj a,
           LATERAL unnest(a.nbr, a.eid) AS u(nbr, eid)
     WHERE a.src = misaligned.src AND a.etype = misaligned.etype
       AND NOT EXISTS (SELECT 1 FROM og_data.og_edge e
                        WHERE e.id = u.eid
                          AND ((a.dir = 'o' AND e.src = a.src AND e.dst = u.nbr)
                            OR (a.dir = 'i' AND e.dst = a.src AND e.src = u.nbr)))
$$;

DO $$
DECLARE h int8 := og_create_node('wpa', 'Hub');
        lt int4 := og_type_id('wpa', 'LINK');
        eids int8[] := '{}';
        i int;
BEGIN
    FOR i IN 1..300 LOOP
        eids := eids || og_create_edge('wpa', 'LINK', h, og_create_node('wpa', 'Leaf'));
    END LOOP;
    ASSERT og_degree(h, lt, 'o') = 300;
    ASSERT (SELECT array_agg(n ORDER BY seq) FROM og_data.og_adj
             WHERE src = h AND etype = lt AND dir = 'o') = '{256,44}',
        'expected one full segment and a tail of 44';

    -- Holes in both segments.
    FOR i IN 1..300 BY 3 LOOP
        PERFORM og_delete_edge(eids[i]);
    END LOOP;
    ASSERT og_degree(h, lt, 'o') = 200;
    ASSERT pg_temp.misaligned(h, lt) = 0, 'segments misaligned after deletes';
    ASSERT (SELECT count(*) FROM og_check_integrity()) = 0, 'integrity after deletes';

    -- Refill: the tail fills to 256 and a third segment opens.
    FOR i IN 1..250 LOOP
        PERFORM og_create_edge('wpa', 'LINK', h, og_create_node('wpa', 'Leaf'));
    END LOOP;
    ASSERT og_degree(h, lt, 'o') = 450;
    ASSERT (SELECT max(n) FROM og_data.og_adj WHERE src = h AND etype = lt) <= 256,
        'a segment grew past CHUNK';
    ASSERT (SELECT count(*) FROM og_data.og_adj WHERE src = h AND etype = lt AND dir = 'o') = 3;
    ASSERT pg_temp.misaligned(h, lt) = 0, 'segments misaligned after refill';
    ASSERT (SELECT count(*) FROM og_check_integrity()) = 0, 'integrity after refill';

    -- Empty a whole node: every segment goes.
    PERFORM og_delete_node(h);
    ASSERT NOT EXISTS (SELECT 1 FROM og_data.og_adj WHERE src = h);
    ASSERT (SELECT count(*) FROM og_check_integrity()) = 0, 'integrity after deleting the hub';
END $$;

-- ---------------------------------------------------------------------------
-- (c) SV-02 — og_create_edge checks its endpoints
-- ---------------------------------------------------------------------------
\echo '--- og_create_edge endpoints ---'
SELECT og_create_graph('wpo') \g /dev/null
SELECT og_create_type('wpo', 'Hub', 'entity') \g /dev/null

DO $$
DECLARE h int8 := og_create_node('wpa', 'Hub');
        other int8 := og_create_node('wpo', 'Hub');
        ghost int8 := og_make_id(0, og_type_id('wpa', 'Leaf'), 999999);
        edges int8 := (SELECT count(*) FROM og_data.og_edge);
BEGIN
    -- A well-formed id of a real type, but no such node.
    PERFORM pg_temp.expect_fail(
        format('SELECT og_create_edge(''wpa'', ''LINK'', %s, %s)', h, ghost),
        NULL, '%does not exist in graph ''wpa''%');
    PERFORM pg_temp.expect_fail(
        format('SELECT og_create_edge(''wpa'', ''LINK'', %s, %s)', ghost, h),
        NULL, '%source of ''LINK''%does not exist%');
    -- An integer that names no type at all.
    PERFORM pg_temp.expect_fail(
        format('SELECT og_create_edge(''wpa'', ''LINK'', %s, 12345)', h),
        NULL, '%not a node id%');
    -- A real node, in the wrong graph.
    PERFORM pg_temp.expect_fail(
        format('SELECT og_create_edge(''wpa'', ''LINK'', %s, %s)', h, other),
        NULL, '%belongs to graph ''wpo''%');
    PERFORM pg_temp.expect_fail(
        format('SELECT og_create_edge(''wpa'', ''LINK'', %s, %s)', other, h),
        NULL, '%belongs to graph ''wpo''%');

    ASSERT (SELECT count(*) FROM og_data.og_edge) = edges, 'a refused edge left a registry row';

    -- The ordinary case still works.
    PERFORM og_create_edge('wpa', 'LINK', h, og_create_node('wpa', 'Leaf'));
    ASSERT (SELECT count(*) FROM og_data.og_edge) = edges + 1;
    ASSERT (SELECT count(*) FROM og_check_integrity()) = 0;
END $$;

SELECT og_drop_graph('wpo') \g /dev/null
SELECT og_drop_graph('wpa') \g /dev/null
\echo 16_write_path: reached the end

-- The suite counts a file as run only if this prints (tests/run.sh).
\echo 'OG_TEST_END'
