-- Dropping a graph or a type leaves nothing behind, and og_check_integrity()
-- finds the drift it exists to find (docs/06_data/11_storage_v2_improvements.md,
-- SV-01, SV-02, SV-24).
--
-- og_drop_graph used to drop the storage tables and the graph row and nothing
-- else: registry rows, history tables, action functions, name-keyed grants and
-- settings all stayed, and a graph recreated under the same name picked the
-- grants and the history switch back up. og_drop_type removed a type's own
-- edges but not the edges of other types that ended on its nodes.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t_dc_reader') THEN CREATE ROLE og_t_dc_reader; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- 'dc' — the graph that will be dropped. It holds a bit of everything a graph
-- can leave behind: edges and role players, a temporal type (h_<tid>), a type
-- with spec 008 history (og_history + a name-keyed setting), a grant, an
-- action, provenance, an IRI, an embedding state, an RDF overflow triple, and
-- a virtual type whose storage is a view.
-- ---------------------------------------------------------------------------
SELECT og_create_graph('dc') \g /dev/null
SELECT og_create_type('dc', 'Person', 'entity') \g /dev/null
SELECT og_create_type('dc', 'Org', 'entity') \g /dev/null
SELECT og_create_type('dc', 'Shelf', 'entity') \g /dev/null
SELECT og_create_type('dc', 'WORKS_AT', 'relation') \g /dev/null
SELECT og_create_type('dc', 'KNOWS', 'relation') \g /dev/null
SELECT og_create_type('dc', 'STORES', 'relation') \g /dev/null
SELECT og_add_property('dc', 'Person', 'name', 'string') \g /dev/null
SELECT og_add_property('dc', 'Org', 'name', 'string') \g /dev/null
SELECT og_add_property('dc', 'Shelf', 'label', 'string') \g /dev/null
SELECT og_add_role('dc', 'KNOWS', 'witness', 'Person', 2) \g /dev/null

SELECT og_enable_temporal('dc', 'Person') \g /dev/null
SELECT og_enable_history('dc', 'Org') \g /dev/null
SELECT og_grant('og_t_dc_reader', 'read', 'dc') \g /dev/null
SELECT og_define_action('dc', 'count_people', 'MATCH (p:Person) RETURN count(p) AS c', current_user::text) \g /dev/null

-- The virtual type: a view over a local table, read in place.
CREATE TABLE public.shelf_src (sid int PRIMARY KEY, label text);
INSERT INTO public.shelf_src VALUES (1, 'top'), (2, 'bottom');
SELECT og_map_table('dc', 'public.shelf_src', 'Shelf', 'sid', '{"label": "label"}') \g /dev/null

SELECT og_create_node('dc', 'Person', '{"name": "Ann"}') AS ann \gset
SELECT og_create_node('dc', 'Person', '{"name": "Bob"}') AS bob \gset
SELECT og_create_node('dc', 'Org', '{"name": "Acme"}') AS acme \gset
SELECT og_create_edge('dc', 'WORKS_AT', :ann, :acme) \g /dev/null
SELECT og_create_edge('dc', 'KNOWS', :ann, :bob) AS knows \gset
SELECT og_add_role_player('dc', 'KNOWS', :knows, 'witness', :bob) \g /dev/null
-- A stored edge onto a virtual row.
SELECT og_create_edge('dc', 'STORES', :acme, og_make_id(0, og_type_id('dc', 'Shelf'), 1)) \g /dev/null
-- One change, so the temporal history table holds a row.
SELECT og_set_node_props(:ann, '{"name": "Anne"}') \g /dev/null

SELECT og_set_source(:ann, 'test-feed') \g /dev/null
INSERT INTO og_data.og_iri (entity_id, iri) VALUES (:ann, 'urn:dc:ann');
INSERT INTO og_data.og_embedding_state (entity_id, prop, source_hash) VALUES (:ann, 'vec', 'h');
INSERT INTO og_data.og_triple_overflow (graph_id, subject, predicate, object, reason)
     SELECT graph_id, 'urn:s', 'urn:p', 'urn:o', 'test' FROM og_catalog.graph WHERE name = 'dc';

-- ---------------------------------------------------------------------------
-- 'keep' — survives. LINK edges join its Hub nodes to its Spoke type, so
-- dropping Spoke has to reach edges of another type (SV-02). It also carries
-- the shapes the integrity checks must not mistake for drift: a column widened
-- to text at write time and a type that only uses __ext.
--
-- (Edges between graphs are not built here: og_create_edge refuses them, so
-- dropping a graph has no other graph's edges to reach in this suite.)
-- ---------------------------------------------------------------------------
SELECT og_create_graph('keep') \g /dev/null
SELECT og_create_type('keep', 'Hub', 'entity') \g /dev/null
SELECT og_create_type('keep', 'Spoke', 'entity') \g /dev/null
SELECT og_create_type('keep', 'LINK', 'relation') \g /dev/null
SELECT og_create_type('keep', 'Blob', 'entity') \g /dev/null
SELECT og_enable_temporal('keep', 'Spoke') \g /dev/null
SELECT og_create_node('keep', 'Hub', '{}') AS hub \gset
SELECT og_create_node('keep', 'Hub', '{}') AS hub2 \gset
SELECT og_create_node('keep', 'Spoke', '{}') AS spoke \gset
SELECT og_create_edge('keep', 'LINK', :hub, :spoke) \g /dev/null
SELECT og_create_edge('keep', 'LINK', :hub, :hub2) AS link_hubs \gset
SELECT og_create_edge('keep', 'LINK', :spoke, :hub) \g /dev/null
SELECT og_create_node('keep', 'Blob', '{"meta": {"a": 1}}') \g /dev/null
-- Widening is no longer the default (D12: a mismatch is refused); the
-- transitional setting keeps it reachable, and this shape must stay clean.
SET og.type_mismatch = 'text';
SELECT og_cypher('keep', 'CREATE (:Gauge {v: 1})') \g /dev/null
SELECT og_cypher('keep', 'CREATE (:Gauge {v: "high"})') \g /dev/null
RESET og.type_mismatch;

-- ---------------------------------------------------------------------------
-- 'tq' — TypeQL: attribute tables (a_<tid>, column `val`), the internal $has
-- relation, and relations reified as nodes with their players in og_role_player.
-- ---------------------------------------------------------------------------
--
-- `city sub place` is here for a reason of its own: `define` computes type
-- labels only when the batch links a subtype, so a schema with no `sub` leaves
-- its roles unresolvable ("relation 'locating' declares no role 'located'").
SELECT og_create_graph('tq') \g /dev/null
SELECT og_typeql_script('tq', $t$
define
attribute name, value string;
entity place, owns name, plays locating:located, plays locating:location;
entity city sub place;
relation locating, relates located, relates location;
$t$) \g /dev/null
SELECT og_typeql_script('tq', $t$
insert
  $a isa city, has name "Seoul";
  $b isa place, has name "Korea";
  (located: $a, location: $b) isa locating;
$t$) \g /dev/null

CREATE TEMP TABLE ids AS
    SELECT :ann::int8 AS ann, :bob::int8 AS bob, :acme::int8 AS acme, :knows::int8 AS knows,
           :hub::int8 AS hub, :hub2::int8 AS hub2, :link_hubs::int8 AS link_hubs;

-- Everything above is consistent, so nothing may be reported.
DO $$
DECLARE f text;
BEGIN
    SELECT string_agg(kind || ' ' || COALESCE(entity_id::text, '-') || ': ' || detail, '; ') INTO f
      FROM og_check_integrity();
    IF f IS NOT NULL THEN RAISE EXCEPTION 'a consistent database reported findings: %', f; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- SV-02: a virtual type with stored edges hanging off it is refused without
-- cascade. It has no instances here, so the instance count alone let it go.
-- ---------------------------------------------------------------------------
DO $$ BEGIN
    PERFORM og_drop_type('dc', 'Shelf');
    RAISE EXCEPTION 'unreachable';
EXCEPTION WHEN others THEN
    IF SQLERRM NOT LIKE '%relationship(s) of other types ending on it%' THEN RAISE; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- SV-01: drop 'dc'.
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE dc_types AS
    SELECT t.type_id FROM og_catalog.type t JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'dc';
CREATE TEMP TABLE dc_fns AS
    SELECT a.fn_name FROM og_catalog.action a JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'dc';
CREATE TEMP TABLE dc_meta AS
    SELECT graph_id AS dc_gid, (SELECT storage_table FROM og_catalog.type WHERE type_id = og_type_id('dc', 'Shelf')) AS shelf_storage
      FROM og_catalog.graph WHERE name = 'dc';

-- The setup has to have produced what the drop is then checked against, or
-- the checks below would pass on nothing.
DO $$
DECLARE gid int4 := (SELECT dc_gid FROM dc_meta);
BEGIN
    ASSERT (SELECT count(*) FROM og_data.og_edge WHERE type_id IN (SELECT type_id FROM dc_types)) = 3,
        'setup: three edges in dc';
    ASSERT EXISTS (SELECT 1 FROM dc_types d WHERE to_regclass('og_data.h_' || d.type_id) IS NOT NULL),
        'setup: a temporal history table';
    ASSERT EXISTS (SELECT 1 FROM og_data.og_role_player WHERE edge_id = (SELECT knows FROM ids)),
        'setup: a role player';
    ASSERT EXISTS (SELECT 1 FROM og_data.og_history WHERE entity_id = (SELECT acme FROM ids)),
        'setup: spec 008 history';
    ASSERT EXISTS (SELECT 1 FROM og_catalog.grantee WHERE graph = 'dc'), 'setup: a grant';
    ASSERT EXISTS (SELECT 1 FROM og_catalog.setting WHERE key = 'history.dc.Org'), 'setup: the history switch';
    ASSERT EXISTS (SELECT 1 FROM og_catalog.schema_version WHERE graph_id = gid), 'setup: schema versions';
    ASSERT (SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = 'og_action' AND p.proname IN (SELECT fn_name FROM dc_fns)) = 1,
        'setup: the action function';
    ASSERT (SELECT c.relkind FROM pg_class c WHERE c.oid = to_regclass((SELECT shelf_storage FROM dc_meta))) = 'v',
        'setup: the virtual type is stored as a view';
END $$;

SELECT og_drop_graph('dc') \g /dev/null

DO $$
DECLARE
    gid int4 := (SELECT dc_gid FROM dc_meta);
    leftover text;
BEGIN
    SELECT string_agg(rel || '=' || n, ', ') INTO leftover FROM (
        SELECT 'og_node' AS rel, count(*) AS n FROM og_data.og_node
         WHERE type_id IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_edge', count(*) FROM og_data.og_edge
         WHERE type_id IN (SELECT type_id FROM dc_types)
            OR og_id_type(src) IN (SELECT type_id FROM dc_types)
            OR og_id_type(dst) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_adj', count(*) FROM og_data.og_adj
         WHERE etype IN (SELECT type_id FROM dc_types)
            OR og_id_type(src) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_id_alloc', count(*) FROM og_data.og_id_alloc
         WHERE type_id IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_role_player', count(*) FROM og_data.og_role_player
         WHERE og_id_type(edge_id) IN (SELECT type_id FROM dc_types)
            OR og_id_type(player_id) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_embedding_state', count(*) FROM og_data.og_embedding_state
         WHERE og_id_type(entity_id) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_source', count(*) FROM og_data.og_source
         WHERE og_id_type(entity_id) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_iri', count(*) FROM og_data.og_iri
         WHERE og_id_type(entity_id) IN (SELECT type_id FROM dc_types)
        UNION ALL
        SELECT 'og_triple_overflow', count(*) FROM og_data.og_triple_overflow WHERE graph_id = gid
        UNION ALL
        SELECT 'storage/history relations', count(*)
          FROM dc_types d, unnest(ARRAY['n_', 'e_', 'h_']) AS p(prefix)
         WHERE to_regclass('og_data.' || p.prefix || d.type_id) IS NOT NULL
        UNION ALL
        SELECT 'alias views', count(*)
          FROM unnest(ARRAY['Person', 'Org', 'Shelf', 'WORKS_AT', 'KNOWS', 'STORES']) AS v(nm)
         WHERE to_regclass(format('og_data.%I', v.nm)) IS NOT NULL
        UNION ALL
        SELECT 'action functions', count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = 'og_action' AND p.proname IN (SELECT fn_name FROM dc_fns)
        UNION ALL
        SELECT 'grantee', count(*) FROM og_catalog.grantee WHERE graph = 'dc'
        UNION ALL
        SELECT 'history setting', count(*) FROM og_catalog.setting WHERE key LIKE 'history.dc.%'
        UNION ALL
        SELECT 'schema_version', count(*) FROM og_catalog.schema_version WHERE graph_id = gid
    ) x WHERE n > 0;
    IF leftover IS NOT NULL THEN RAISE EXCEPTION 'og_drop_graph left behind: %', leftover; END IF;

    -- Kept by design, as og_drop_type keeps it: the spec 008 change record
    -- outlives the entity it describes.
    ASSERT EXISTS (SELECT 1 FROM og_data.og_history WHERE entity_id = (SELECT acme FROM ids)),
        'og_history rows are kept when a graph is dropped';
END $$;

-- A graph recreated under the same name starts clean: the old grant and the
-- old history switch were recorded by name and must not come back.
SELECT og_create_graph('dc') \g /dev/null
SELECT og_create_type('dc', 'Org', 'entity') \g /dev/null
DO $$ BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM og_catalog.grantee WHERE graph = 'dc'),
        'a recreated graph inherited a grant';
    ASSERT NOT EXISTS (
        SELECT 1 FROM pg_trigger
         WHERE tgrelid = to_regclass((SELECT storage_table FROM og_catalog.type
                                       WHERE type_id = og_type_id('dc', 'Org')))
           AND tgname LIKE 'og_hist_%'),
        'a recreated type inherited history capture from its namesake';
END $$;
SELECT og_drop_graph('dc') \g /dev/null

-- ---------------------------------------------------------------------------
-- SV-02: drop a type whose nodes are endpoints of another type's edges.
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE spoke_meta AS SELECT og_type_id('keep', 'Spoke') AS spoke_tid;

DO $$ BEGIN
    PERFORM og_drop_type('keep', 'Spoke');
    RAISE EXCEPTION 'unreachable';
EXCEPTION WHEN others THEN
    IF SQLERRM NOT LIKE '%instance(s)%' THEN RAISE; END IF;
END $$;

SELECT og_drop_type('keep', 'Spoke', cascade => true) \g /dev/null

DO $$
DECLARE
    v_link int4 := og_type_id('keep', 'LINK');
    v_spoke int4 := (SELECT spoke_tid FROM spoke_meta);
    v_hub int8 := (SELECT i.hub FROM ids i);
    v_hub2 int8 := (SELECT i.hub2 FROM ids i);
    v_kept int8 := (SELECT i.link_hubs FROM ids i);
    typed int8;
BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM og_data.og_edge
                        WHERE og_id_type(src) = v_spoke OR og_id_type(dst) = v_spoke),
        'edges ending on the dropped type remain in og_edge';
    ASSERT (SELECT array_agg(id) FROM og_data.og_edge WHERE type_id = v_link) = ARRAY[v_kept],
        'only the LINK edge between two hubs should remain';
    EXECUTE format('SELECT count(*) FROM %s',
                   (SELECT storage_table FROM og_catalog.type WHERE type_id = v_link)) INTO typed;
    ASSERT typed = 1, format('LINK storage should hold 1 row, holds %s', typed);
    -- The surviving ends were spliced, not dropped: the hub's outgoing segment
    -- keeps the edge to hub2 and loses the one to the spoke.
    ASSERT (SELECT eid FROM og_data.og_adj WHERE src = v_hub AND etype = v_link AND dir = 'o')
           = ARRAY[v_kept],
        'the hub''s outgoing segment should hold only the surviving edge';
    ASSERT (SELECT n FROM og_data.og_adj WHERE src = v_hub AND etype = v_link AND dir = 'o') = 1,
        'the spliced segment''s count should follow its arrays';
    ASSERT NOT EXISTS (SELECT 1 FROM og_data.og_adj WHERE src = v_hub AND etype = v_link AND dir = 'i'),
        'the hub''s incoming segment held only the spoke''s edge and should be gone';
    ASSERT (SELECT eid FROM og_data.og_adj WHERE src = v_hub2 AND etype = v_link AND dir = 'i')
           = ARRAY[v_kept],
        'an untouched segment should be left as it was';
    ASSERT NOT EXISTS (SELECT 1 FROM og_data.og_adj WHERE og_id_type(src) = v_spoke),
        'segments of the dropped nodes remain';
    ASSERT to_regclass('og_data.h_' || v_spoke) IS NULL, 'the dropped type''s history table remains';
    ASSERT NOT EXISTS (SELECT 1 FROM og_data.og_id_alloc WHERE type_id = v_spoke),
        'the dropped type''s id allocator remains';
END $$;

SELECT og_drop_graph('tq') \g /dev/null

DO $$
DECLARE f text;
BEGIN
    SELECT string_agg(kind || ' ' || COALESCE(entity_id::text, '-') || ': ' || detail, '; ') INTO f
      FROM og_check_integrity();
    IF f IS NOT NULL THEN RAISE EXCEPTION 'findings after the drops: %', f; END IF;
END $$;

-- ---------------------------------------------------------------------------
-- SV-02 / SV-24: each new check catches the drift it is for. The faults are
-- made by hand, in the ways a half-finished write or a swallowed ALTER would.
-- ---------------------------------------------------------------------------
SELECT og_create_graph('flt') \g /dev/null
SELECT og_create_type('flt', 'Thing', 'entity') \g /dev/null
SELECT og_create_type('flt', 'Rel', 'relation') \g /dev/null
SELECT og_add_property('flt', 'Thing', 'size', 'int') \g /dev/null
SELECT og_add_property('flt', 'Thing', 'color', 'string') \g /dev/null
SELECT og_create_node('flt', 'Thing', '{"size": 1}') AS a \gset
SELECT og_create_node('flt', 'Thing', '{"size": 2}') AS b \gset
SELECT og_create_node('flt', 'Thing', '{"size": 3}') AS c \gset
SELECT og_create_edge('flt', 'Rel', :a, :b) AS e1 \gset
SELECT og_create_edge('flt', 'Rel', :a, :c) AS e2 \gset
SELECT storage_table AS thing_table FROM og_catalog.type WHERE type_id = og_type_id('flt', 'Thing') \gset
SELECT storage_table AS rel_table FROM og_catalog.type WHERE type_id = og_type_id('flt', 'Rel') \gset

DO $$ BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM og_check_integrity()), 'flt should start clean';
END $$;

-- dangling_endpoint: the node's registry row is gone, its edge is not.
DELETE FROM og_data.og_node WHERE id = :b;
-- edge_table_mismatch: one half of an edge.
DELETE FROM :rel_table WHERE id = :e2;
-- orphan_role_player: a role that does not exist.
INSERT INTO og_data.og_role_player (edge_id, role_id, player_id) VALUES (:e1, 999999, :a);
-- orphan_history_table and orphan_registry_row: type ids nobody holds.
CREATE TABLE og_data.h_262000 (id int8);
INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES (262001, 1);
-- property_column_drift: a column whose type changed under the catalog, and
-- one that is gone. The alias view would block the first.
DROP VIEW IF EXISTS og_data."Thing";
ALTER TABLE :thing_table ALTER COLUMN p_size TYPE text;
ALTER TABLE :thing_table DROP COLUMN p_color;

DO $$
DECLARE k text;
BEGIN
    FOREACH k IN ARRAY ARRAY['dangling_endpoint', 'edge_table_mismatch', 'orphan_role_player',
                             'orphan_history_table', 'orphan_registry_row', 'property_column_drift'] LOOP
        IF NOT EXISTS (SELECT 1 FROM og_check_integrity() WHERE kind = k) THEN
            RAISE EXCEPTION 'og_check_integrity() missed %', k;
        END IF;
    END LOOP;
    ASSERT EXISTS (SELECT 1 FROM og_check_integrity()
                    WHERE kind = 'property_column_drift' AND detail LIKE 'Thing.size:%is text'),
        'a retyped column should be reported with its actual type';
    ASSERT EXISTS (SELECT 1 FROM og_check_integrity()
                    WHERE kind = 'property_column_drift' AND detail LIKE 'Thing.color:%is missing'),
        'a dropped column should be reported as missing';
    ASSERT EXISTS (SELECT 1 FROM og_check_integrity()
                    WHERE kind = 'orphan_history_table' AND detail LIKE '%h\_262000%'),
        'the orphan history table should be named';
END $$;

\echo 15_drop_cleanup: reached the end

-- The suite counts a file as run only if this prints: a file that dies on its
-- first statement produces one error and stops, which by count alone looks the
-- same as a file that reached its one expected error (tests/run.sh).
\echo 'OG_TEST_END'
