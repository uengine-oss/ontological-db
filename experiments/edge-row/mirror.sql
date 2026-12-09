-- Copy a graph the REAL engine wrote (og_cypher / og_create_* / the bulk
-- loader into v1 tables) into the edge-row prototype (schema.sql).
--
--   psql -v graph=g -f schema.sql -f mirror.sql
--
-- Ids are kept, so a v1 answer and a prototype answer can be compared row for
-- row. Nodes: one er.n_<tid> per concrete entity type, with the v1 table's own
-- columns (typed properties + __ext) and its indexes. Edges: every relation
-- type into the one er.edge table; typed edge-property columns, if any, are
-- folded into __ext (see schema.sql).
\set ON_ERROR_STOP on
-- psql does not substitute :'graph' inside dollar quotes; pass it as a setting
SELECT set_config('er.graph', :'graph', false) \g /dev/null

DO $$
DECLARE
    g   text := current_setting('er.graph');
    gid int4;
    r   record;
    ix  record;
    arms text[] := '{}';
BEGIN
    SELECT graph_id INTO STRICT gid FROM og_catalog.graph WHERE name = g;

    FOR r IN SELECT t.type_id, t.storage_table FROM og_catalog.type t
              WHERE t.graph_id = gid AND t.kind = 'e' AND t.storage_table LIKE 'og\_data.n\_%'
              ORDER BY t.type_id LOOP
        EXECUTE format('CREATE TABLE er.n_%s (LIKE %s INCLUDING DEFAULTS)', r.type_id, r.storage_table);
        EXECUTE format('INSERT INTO er.n_%s SELECT * FROM ONLY %s', r.type_id, r.storage_table);
        EXECUTE format('ALTER TABLE er.n_%s ADD PRIMARY KEY (id)', r.type_id);
        -- the property indexes the engine made (og_create_index), same columns
        FOR ix IN SELECT a.attname FROM pg_index i
                    JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0]
                   WHERE i.indrelid = r.storage_table::regclass AND NOT i.indisprimary
                     AND i.indnatts = 1 LOOP
            EXECUTE format('CREATE INDEX ON er.n_%s (%I)', r.type_id, ix.attname);
        END LOOP;
        INSERT INTO er.node_table VALUES (r.type_id, format('er.n_%s', r.type_id)::regclass);
        arms := arms || format('SELECT id, %s AS type_id FROM er.n_%s', r.type_id, r.type_id);
    END LOOP;

    EXECUTE 'CREATE VIEW er.node WITH (security_invoker = true) AS ' || array_to_string(arms, ' UNION ALL ');

    FOR r IN SELECT t.type_id, t.storage_table FROM og_catalog.type t
              WHERE t.graph_id = gid AND t.kind = 'r' AND t.storage_table LIKE 'og\_data.e\_%'
              ORDER BY t.type_id LOOP
        EXECUTE format(
            $q$INSERT INTO er.edge (id, type, src, dst, __ext)
               SELECT x.id, %s, x.src, x.dst,
                      NULLIF(jsonb_strip_nulls(to_jsonb(x) - 'id' - 'src' - 'dst' - '__ext')
                             || COALESCE(x.__ext, '{}'::jsonb), '{}'::jsonb)
                 FROM ONLY %s x$q$, r.type_id, r.storage_table);
    END LOOP;
END
$$;

VACUUM ANALYZE er.edge;
SELECT format('VACUUM ANALYZE %s', tbl) FROM er.node_table \gexec

-- The mirror is exact or it is useless.
DO $$
DECLARE a int8; b int8;
BEGIN
    SELECT count(*) INTO a FROM og_data.og_edge e JOIN og_catalog.type t USING (type_id)
     WHERE t.graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = current_setting('er.graph'));
    SELECT count(*) INTO b FROM er.edge;
    IF a <> b THEN RAISE EXCEPTION 'mirror: % v1 edges, % prototype edges', a, b; END IF;
    -- every v1 adjacency entry is an edge row, and the other way round
    SELECT count(*) INTO a FROM (
        SELECT a.src, a.etype, u.nbr, u.eid FROM og_data.og_adj a, LATERAL unnest(a.nbr, a.eid) u(nbr, eid)
         WHERE a.dir = 'o'
        EXCEPT ALL
        SELECT src, type, dst, id FROM er.edge) d;
    IF a <> 0 THEN RAISE EXCEPTION 'mirror: % v1 adjacency entries missing from er.edge', a; END IF;
    SELECT count(*) INTO a FROM er.node;
    SELECT count(*) INTO b FROM og_data.og_node n JOIN og_catalog.type t USING (type_id)
     WHERE t.graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = current_setting('er.graph'));
    IF a <> b THEN RAISE EXCEPTION 'mirror: % v1 nodes, % prototype nodes', b, a; END IF;
    RAISE NOTICE 'mirror ok: % nodes', a;
END
$$;
