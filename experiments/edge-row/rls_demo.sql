-- RLS on the edge-row layout: a node-type policy and an edge-level policy,
-- the walk done as the calling role. A correctness demonstration, not a
-- benchmark. Run on a THROWAWAY copy of a mirrored database (it adds policies
-- and marks edges):
--
--   createdb -T std rlsdemo && psql -d rlsdemo -v key=7 -f rls_demo.sql
--
-- Policies (the 12-08 one for nodes, plus one on relationships):
--   node  P : p_id % 10 <> 0                       (10 % of nodes hidden)
--   edge  K : NOT __ext.secret                     (every 20th edge hidden)
-- Expected answers are computed first, as the superuser, from explicitly
-- filtered copies; then the same questions are asked as `er_reader` through
-- the prototype's own functions, where only the policies do the filtering.
-- v1 is asked too, through og_cypher with the same two policies on its own
-- tables, to show what the 256-neighbour og_adj rows do with an edge policy.
\set ON_ERROR_STOP on
\set QUIET on
\pset tuples_only on
\pset format unaligned

SELECT og_type_id('g','P') AS tid, og_type_id('g','K') AS rid \gset
SELECT id AS start FROM er.n_:tid WHERE p_p_id = :key \gset

DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'er_reader') THEN CREATE ROLE er_reader; END IF;
END $$;
GRANT USAGE ON SCHEMA er TO er_reader;
GRANT SELECT ON ALL TABLES IN SCHEMA er TO er_reader;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA er TO er_reader;
SELECT og_grant('er_reader', 'read', 'g') \g /dev/null

-- the same edges are secret on both layouts
UPDATE er.edge SET __ext = '{"secret": true}' WHERE id % 20 = 0;
UPDATE og_data.e_:rid SET __ext = '{"secret": true}' WHERE id % 20 = 0;

-- ---- expected, computed without any policy in play
CREATE TEMP TABLE vis_n AS SELECT id FROM er.n_:tid WHERE p_p_id % 10 <> 0;
CREATE TEMP TABLE vis_e AS
  SELECT e.* FROM er.edge e
   WHERE NOT coalesce((e.__ext->>'secret')::bool, false)
     AND e.src IN (SELECT id FROM vis_n) AND e.dst IN (SELECT id FROM vis_n);
SELECT coalesce(string_agg(n::text, ',' ORDER BY n), '') AS exp_hop1 FROM (
  SELECT x.p_p_id AS n FROM vis_e e JOIN er.n_:tid x ON x.id = e.dst WHERE e.src = :start) s \gset
WITH RECURSIVE w(node, depth) AS (
  SELECT :start::int8, 0 UNION SELECT e.dst, w.depth + 1 FROM w JOIN vis_e e ON e.src = w.node WHERE w.depth < 6)
SELECT count(DISTINCT node) AS exp_reach6 FROM w WHERE depth >= 1 \gset
WITH RECURSIVE w(node, depth) AS (
  SELECT :start::int8, 0 UNION SELECT e.dst, w.depth + 1 FROM w JOIN er.edge e ON e.src = w.node WHERE w.depth < 6)
SELECT count(DISTINCT node) AS all_reach6 FROM w WHERE depth >= 1 \gset

-- ---- policies
ALTER TABLE er.n_:tid ENABLE ROW LEVEL SECURITY;
CREATE POLICY p_vis ON er.n_:tid FOR SELECT USING (p_p_id % 10 <> 0);
ALTER TABLE er.edge ENABLE ROW LEVEL SECURITY;
CREATE POLICY e_vis ON er.edge FOR SELECT USING (NOT coalesce((__ext->>'secret')::bool, false));

SELECT og_enable_rls('g', 'P', 'p_p_id % 10 <> 0') \g /dev/null
ALTER TABLE og_data.e_:rid ENABLE ROW LEVEL SECURITY;
ALTER TABLE og_data.e_:rid FORCE ROW LEVEL SECURITY;
CREATE POLICY e_vis ON og_data.e_:rid FOR SELECT USING (NOT coalesce((__ext->>'secret')::bool, false));

SET ROLE er_reader;

-- prototype, 1 hop: the compiler's join; both policies apply because every
-- table it names is read as er_reader
SELECT coalesce(string_agg(n::text, ',' ORDER BY n), '') AS got_hop1 FROM (
  SELECT n1.p_p_id AS n FROM er.n_:tid n0
    JOIN er.edge e ON e.src = n0.id AND e.type = :rid
    JOIN er.n_:tid n1 ON n1.id = e.dst
   WHERE n0.p_p_id = :key) s \gset
-- prototype, reachability to 6 hops: BFS with the visibility filter on
SELECT count(DISTINCT node) AS got_reach6 FROM er.reach(:start, ARRAY[:rid], 'o', 1, 6, true) \gset
-- prototype, the same walk with the node filter off: edge policy still holds,
-- hidden nodes are walked through (what visible_only exists to prevent)
SELECT count(DISTINCT node) AS got_reach6_nofilter FROM er.reach(:start, ARRAY[:rid], 'o', 1, 6, false) \gset
SELECT count(*) AS got_hidden_in_reach FROM er.reach(:start, ARRAY[:rid], 'o', 1, 6, true) r
 WHERE NOT EXISTS (SELECT 1 FROM er.n_:tid n WHERE n.id = r.node) \gset

-- v1, same role, same policies on its tables
SELECT coalesce(string_agg((r->>'b.p_id'), ',' ORDER BY (r->>'b.p_id')::int), '') AS v1_hop1
  FROM og_cypher('g', 'MATCH (a:P {p_id: ' || :key || '})-[:K]->(b:P) RETURN b.p_id') r \gset
SELECT (r->>'n')::int AS v1_reach6
  FROM og_cypher('g', 'MATCH (a:P {p_id: ' || :key || '})-[:K*1..6]->(b:P) RETURN count(DISTINCT b) AS n') r \gset
RESET ROLE;

\echo 'start node p_id' :key
\echo '1 hop   expected  ' :exp_hop1
\echo '1 hop   prototype ' :got_hop1
\echo '1 hop   v1        ' :v1_hop1
\echo 'reach<=6 without any policy          ' :all_reach6
\echo 'reach<=6 expected                    ' :exp_reach6
\echo 'reach<=6 prototype (visible_only)    ' :got_reach6 '  hidden nodes in it:' :got_hidden_in_reach
\echo 'reach<=6 prototype (edge policy only)' :got_reach6_nofilter
\echo 'reach<=6 v1 og_cypher                ' :v1_reach6

SELECT (:'exp_hop1' = :'got_hop1' AND :exp_reach6 = :got_reach6 AND :got_hidden_in_reach = 0) AS ok \gset
\if :ok
\echo 'PASS prototype: node and edge policies hold for 1 hop and for the walk'
\else
\echo 'FAIL prototype answers differ from expected'
SELECT 1/0;
\endif
