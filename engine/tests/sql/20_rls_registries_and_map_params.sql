-- Row-level security beyond the compiled query, and map-valued parameters
-- (2026-12-08, follow-up to 19_varlen_bounds_and_rls_paths):
--
--  1. The shared registries og_node, og_edge, og_adj and og_role_player read
--     `true`, so a role that could not see a node could still list its id and
--     type, and the edges and adjacency around it, by selecting from them.
--  2. A virtual relationship landing on a hidden node must drop the path, as a
--     stored one does.
--  3. RLS switched on with plain ALTER TABLE did not bump the schema version,
--     so a plan compiled before it — without the visibility check — was reused.
--     og_disable_rls did not exist.
--  4. `UNWIND $rows AS r MATCH (a {id: r.id})` compared a bigint column with the
--     text `->>` gives: operator does not exist: bigint = text.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('w');
-- a -> b -> c (P), and a Q whose `ref` points at b by name (virtual relationship)
SELECT og_cypher('w', $$CREATE (a:P {name:'a', n:1})-[:K]->(b:P {name:'b', n:2})-[:K]->(c:P {name:'c', n:3}), (:Q {name:'q', ref:'b'}) RETURN 1$$);
SELECT og_create_virtual_rel('w', 'REFERS', 'Q', 'ref', 'P', 'name');

CREATE FUNCTION pg_temp.names(q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(coalesce(r->>'x', 'null'), ',' ORDER BY r->>'x'), '')
    FROM og_cypher('w', q) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got anyelement, want anyelement) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
CREATE FUNCTION pg_temp.ptab() RETURNS text LANGUAGE sql AS $f$
  SELECT t.storage_table FROM og_catalog.type t JOIN og_catalog.graph g USING (graph_id)
   WHERE g.name = 'w' AND t.name = 'P'
$f$;

\echo '=== 4. map-valued parameters compare at the column type ==='
SELECT pg_temp.expect('UNWIND map in a pattern',
       (SELECT string_agg(r->>'x', ',' ORDER BY r->>'x') FROM og_cypher('w',
         $$UNWIND $rows AS r MATCH (p:P {n: r.n}) RETURN p.name AS x$$,
         '{"rows": [{"n": 1}, {"n": 3}]}') r), 'a,c');
SELECT pg_temp.expect('UNWIND map in WHERE',
       (SELECT string_agg(r->>'x', ',' ORDER BY r->>'x') FROM og_cypher('w',
         $$UNWIND $rows AS r MATCH (p:P) WHERE p.n = r.n RETURN p.name AS x$$,
         '{"rows": [{"n": 2}]}') r), 'b');
SELECT pg_temp.expect('UNWIND map returned as is',
       (SELECT string_agg(r::text, ',') FROM og_cypher('w',
         $$UNWIND $rows AS r RETURN r.n AS x$$, '{"rows": [{"n": 7}]}') r), '{"x": 7}');

\echo '=== reader setup ==='
DROP ROLE IF EXISTS og_t20_reader;
CREATE ROLE og_t20_reader;
SELECT og_grant('og_t20_reader', 'read', 'w');
GRANT EXECUTE ON FUNCTION pg_temp.names(text), pg_temp.expect(text, anyelement, anyelement) TO og_t20_reader;

\echo '=== 3. RLS switched on by hand invalidates plans compiled before it ==='
SET ROLE og_t20_reader;
-- Compiled while P has no RLS. Twice: a compile that builds a type view is not
-- cached (the view exists only once its transaction commits), the second is.
SELECT pg_temp.expect('before RLS', pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'b,c');
SELECT pg_temp.expect('before RLS, cached', pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'b,c');
SELECT pg_temp.expect('unlabelled before RLS', pg_temp.names($$MATCH (n) RETURN n.name AS x$$), 'a,b,c,q');
SELECT pg_temp.expect('unlabelled before RLS, cached', pg_temp.names($$MATCH (n) RETURN n.name AS x$$), 'a,b,c,q');
RESET ROLE;
DO $$ BEGIN
  EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', pg_temp.ptab());
  EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', pg_temp.ptab());
  EXECUTE format($p$CREATE POLICY t20 ON %s USING (p_name <> 'b')$p$, pg_temp.ptab());
END $$;
SET ROLE og_t20_reader;
SELECT pg_temp.expect('same query after ALTER TABLE', pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), '');
SELECT pg_temp.expect('unlabelled after ALTER TABLE', pg_temp.names($$MATCH (n) RETURN n.name AS x$$), 'a,c,q');

\echo '=== 1. registries hide rows of hidden nodes ==='
SELECT pg_temp.expect('og_node',  (SELECT count(*) FROM og_data.og_node n JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 3::bigint);
SELECT pg_temp.expect('og_edge',  (SELECT count(*) FROM og_data.og_edge e JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 0::bigint);
SELECT pg_temp.expect('og_adj',   (SELECT count(*) FROM og_data.og_adj a JOIN og_catalog.type t ON t.type_id = a.etype JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 2::bigint);

\echo '=== 2. a virtual relationship onto a hidden node drops the path ==='
SELECT pg_temp.expect('virtual hop onto hidden node',
       pg_temp.names($$MATCH (q:Q)-[:REFERS]->(m) RETURN m.name AS x$$), '');
SELECT pg_temp.expect('path through hidden node via virtual hop',
       pg_temp.names($$MATCH (q:Q)-[:REFERS]->(m)-[:K]->(n) RETURN n.name AS x$$), '');
RESET ROLE;

\echo '=== the owner still sees everything ==='
SELECT pg_temp.expect('owner og_node', (SELECT count(*) FROM og_data.og_node n JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 4::bigint);
SELECT pg_temp.expect('owner virtual path', pg_temp.names($$MATCH (q:Q)-[:REFERS]->(m)-[:K]->(n) RETURN n.name AS x$$), 'c');

\echo '=== og_refresh_rls restores the policies after a restore ==='
-- pg_dump does not carry the policies written into the extension's tables; a
-- restore brings back `true`. Simulate that, then repair it.
ALTER POLICY og_read ON og_data.og_node USING (true);
SET ROLE og_t20_reader;
SELECT pg_temp.expect('og_node open after a simulated restore', (SELECT count(*) FROM og_data.og_node n JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 4::bigint);
RESET ROLE;
SELECT og_refresh_rls();
SET ROLE og_t20_reader;
SELECT pg_temp.expect('og_node after og_refresh_rls', (SELECT count(*) FROM og_data.og_node n JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 3::bigint);
RESET ROLE;

\echo '=== og_disable_rls puts it back ==='
DO $$ BEGIN EXECUTE format('DROP POLICY t20 ON %s', pg_temp.ptab()); END $$;
SELECT og_enable_rls('w', 'P', $$p_name <> 'b'$$);
SELECT og_disable_rls('w', 'P');
SET ROLE og_t20_reader;
SELECT pg_temp.expect('after og_disable_rls', pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'b,c');
SELECT pg_temp.expect('og_node after og_disable_rls', (SELECT count(*) FROM og_data.og_node n JOIN og_catalog.type t USING (type_id) JOIN og_catalog.graph g USING (graph_id) WHERE g.name = 'w'), 4::bigint);
RESET ROLE;

DROP OWNED BY og_t20_reader;
DROP ROLE og_t20_reader;
\echo OG_TEST_END
