-- Variable-length hops under row-level security, through every way they
-- compile (D20, 2026-12-09).
--
-- With an RLS node type in the graph a variable-length hop used to compile to
-- a recursive CTE with one EXISTS per node it stepped onto. It now compiles
-- to og__trails (trails: a path or relationship variable, or a projection
-- that sees multiplicity) or og__reach (reachability), which check each
-- level's new nodes in one query per RLS type, as the calling role. The cases
-- of test 19 are repeated here through each of them: reachability, trails, a
-- path variable, a relationship variable, undirected `-[*]-`, `*0..`, two RLS
-- types, OPTIONAL MATCH; as a reader and as the owner; RLS switched off and
-- on again mid-session; a role without SELECT on a type; the walkers called
-- directly with a hidden start node.
\set ON_ERROR_STOP on
\pset pager off

-- P: a, b (hidden), c, d        Q: q1, q2 (hidden)        R: r1 (no RLS)
--   a -> b -> c -> d,  a -> q1 -> q2 -> r1,  c -> q1
SELECT og_create_graph('w');
SELECT og_cypher('w', $$CREATE (a:P {name:'a'}), (b:P {name:'b'}), (c:P {name:'c'}), (d:P {name:'d'}),
                              (q1:Q {name:'q1'}), (q2:Q {name:'q2'}), (r1:R {name:'r1'}),
                              (a)-[:K]->(b), (b)-[:K]->(c), (c)-[:K]->(d),
                              (a)-[:K]->(q1), (q1)-[:K]->(q2), (q2)-[:K]->(r1), (c)-[:K]->(q1)
                       RETURN 1$$);
-- A separate dense graph, so that the planner statistics prefer_reachability
-- reads (whole og_node / og_edge) give a high average degree whether or not
-- they have been analysed: reachability-only queries then compile to og__reach.
SELECT og_create_graph('filler');
SELECT og_cypher('filler', $$CREATE (:F {i:0}), (:F {i:1}) RETURN 1$$);
SELECT count(*) FROM og_cypher('filler', 'MATCH (x:F {i:0}), (y:F {i:1}) UNWIND $ks AS k CREATE (x)-[:E]->(y) RETURN 1',
                                jsonb_build_object('ks', (SELECT jsonb_agg(g) FROM generate_series(1, 300) g)));

SELECT og_enable_rls('w', 'P', $$p_name <> 'b'$$);
SELECT og_enable_rls('w', 'Q', $$p_name <> 'q2'$$);
DROP ROLE IF EXISTS og_t24_reader;
DROP ROLE IF EXISTS og_t24_noq;
CREATE ROLE og_t24_reader;
CREATE ROLE og_t24_noq;
SELECT og_grant('og_t24_reader', 'read', 'w');
SELECT og_grant('og_t24_noq', 'read', 'w');
DO $$ BEGIN
  EXECUTE format('REVOKE SELECT ON %s FROM og_t24_noq',
                 (SELECT storage_table FROM og_catalog.type WHERE name = 'Q'
                     AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'w')));
END $$;

CREATE FUNCTION pg_temp.names(q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(coalesce(r->>'x', 'null'), ',' ORDER BY r->>'x'), '')
    FROM og_cypher('w', q) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
CREATE FUNCTION pg_temp.uses(q text, f text) RETURNS text LANGUAGE sql AS $f$
  SELECT (og_cypher_sql('w', q) LIKE '%' || f || '(%')::text
$f$;
-- node ids by name, for calling the walkers directly
CREATE TEMP TABLE ids AS
  SELECT r->>'x' AS name, (r->>'id')::int8 AS id
    FROM og_cypher('w', 'MATCH (n) RETURN n.name AS x, id(n) AS id') r;
CREATE FUNCTION pg_temp.walk(f text, start text) RETURNS text LANGUAGE plpgsql AS $f$
DECLARE out text;
BEGIN
  EXECUTE format('SELECT coalesce(string_agg(DISTINCT i.name, '','' ORDER BY i.name), '''')
                    FROM %s((SELECT id FROM ids WHERE name = %L), NULL, ''o'', 1, 8, false) w
                    LEFT JOIN ids i ON i.id = w.node', f, start) INTO out;
  RETURN out;
END
$f$;
GRANT SELECT ON ids TO og_t24_reader, og_t24_noq;
GRANT EXECUTE ON FUNCTION pg_temp.names(text), pg_temp.expect(text, text, text),
      pg_temp.uses(text, text), pg_temp.walk(text, text) TO og_t24_reader, og_t24_noq;

-- The queries, with the owner's and the reader's answers.
CREATE TEMP TABLE cases (label text, q text, path text, owner text, reader text);
GRANT SELECT ON cases TO og_t24_reader, og_t24_noq;
INSERT INTO cases VALUES
  ('trails',           $$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'b,c,d,q1,q1,q2,q2,r1,r1', 'q1'),
  ('trails from c',    $$MATCH (s:P {name:'c'})-[:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'd,q1,q2,r1', 'd,q1'),
  ('reachability',     $$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$,
     'og__reach', 'b,c,d,q1,q2,r1', 'q1'),
  ('count distinct',   $$MATCH (s:P {name:'a'})-[:K*1..5]->(n) RETURN count(DISTINCT n) AS x$$,
     'og__reach', '6', '1'),
  ('path variable',    $$MATCH p = (s:P {name:'c'})-[:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'd,q1,q2,r1', 'd,q1'),
  -- a -> q1 -> q2 -> r1 and a -> b -> c -> q1 -> q2 -> r1; before D47 (E22)
  -- a variable-length path had one element, and this was '1,1'
  ('path nodes',       $$MATCH p = (s:P {name:'a'})-[:K*]->(n:R) RETURN size(relationships(p)) AS x$$,
     'og__trails', '3,5', ''),
  ('relationship var', $$MATCH (s:P {name:'c'})-[r:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'd,q1,q2,r1', 'd,q1'),
  ('undirected',       $$MATCH (s:Q {name:'q1'})-[:K*]-(n) RETURN DISTINCT n.name AS x$$,
     'og__reach', 'a,b,c,d,q1,q2,r1', 'a,c,d'),
  ('undirected trails', $$MATCH (s:Q {name:'q1'})-[:K*1..4]-(n) RETURN n.name AS x$$,
     'og__trails', 'a,a,b,b,c,c,d,d,q1,q1,q2,r1', 'a,c,d'),
  ('*0..',             $$MATCH (s:P {name:'a'})-[:K*0..]->(n) RETURN n.name AS x$$,
     'og__trails', 'a,b,c,d,q1,q1,q2,q2,r1,r1', 'a,q1'),
  ('*0.. distinct',    $$MATCH (s:P {name:'a'})-[:K*0..]->(n) RETURN DISTINCT n.name AS x$$,
     'og__reach', 'a,b,c,d,q1,q2,r1', 'a,q1'),
  ('*2..3',            $$MATCH (s:P {name:'a'})-[:K*2..3]->(n) RETURN n.name AS x$$,
     'og__trails', 'c,d,q1,q2,r1', ''),
  ('optional',         $$MATCH (s:P {name:'a'}) OPTIONAL MATCH (s)-[:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'b,c,d,q1,q1,q2,q2,r1,r1', 'q1'),
  ('optional, none',   $$MATCH (s:P {name:'d'}) OPTIONAL MATCH (s)-[:K*]->(n) RETURN n.name AS x$$,
     'og__trails', 'null', 'null'),
  ('optional reach',   $$MATCH (s:P {name:'a'}) OPTIONAL MATCH (s)-[:K*]->(n) RETURN DISTINCT n.name AS x$$,
     'og__reach', 'b,c,d,q1,q2,r1', 'q1'),
  ('end label',        $$MATCH (s:P {name:'a'})-[:K*]->(n:Q) RETURN n.name AS x$$,
     'og__trails', 'q1,q1,q2,q2', 'q1');

\echo '=== compile paths ==='
SELECT pg_temp.expect(label || ' compiles to ' || path, pg_temp.uses(q, path), 'true') FROM cases;

\echo '=== owner ==='
SELECT pg_temp.expect('owner ' || label, pg_temp.names(q), owner) FROM cases;
SELECT pg_temp.expect('owner og__reach',  pg_temp.walk('og__reach', 'a'),  'b,c,d,q1,q2,r1');
SELECT pg_temp.expect('owner og__trails', pg_temp.walk('og__trails', 'a'), 'b,c,d,q1,q2,r1');
SELECT pg_temp.expect('owner og__trails from b', pg_temp.walk('og__trails', 'b'), 'c,d,q1,q2,r1');

\echo '=== reader ==='
SET ROLE og_t24_reader;
SELECT pg_temp.expect('reader ' || label, pg_temp.names(q), reader) FROM cases;
-- called directly: a hidden start node yields nothing, hidden nodes are not walked
SELECT pg_temp.expect('reader og__reach',  pg_temp.walk('og__reach', 'a'),  'q1');
SELECT pg_temp.expect('reader og__trails', pg_temp.walk('og__trails', 'a'), 'q1');
SELECT pg_temp.expect('reader og__trails from hidden b', pg_temp.walk('og__trails', 'b'), '');
SELECT pg_temp.expect('reader og__reach from hidden b',  pg_temp.walk('og__reach', 'b'), '');
SELECT pg_temp.expect('reader og__reach from hidden q2', pg_temp.walk('og__reach', 'q2'), '');
-- the walkers read og_adj as its owner once they have checked the nodes
-- themselves; the role is the reader's again afterwards, and og_adj still
-- hides the hidden nodes' segments from the reader
SELECT pg_temp.expect('role after the walks', current_user::text, 'og_t24_reader');
SELECT pg_temp.expect('og_adj still filtered',
       (SELECT count(*) FROM og_data.og_adj a JOIN ids i ON i.id = a.src WHERE i.name IN ('b', 'q2'))::text, '0');
RESET ROLE;

\echo '=== a role without SELECT on Q sees no Q node, and gets no error ==='
SET ROLE og_t24_noq;
SELECT pg_temp.expect('noq og__reach',  pg_temp.walk('og__reach', 'a'), '');
SELECT pg_temp.expect('noq og__trails', pg_temp.walk('og__trails', 'a'), '');
SELECT pg_temp.expect('noq og__trails from c', pg_temp.walk('og__trails', 'c'), 'd');
RESET ROLE;

\echo '=== RLS off and on again, mid-session ==='
SET ROLE og_t24_reader;
SELECT pg_temp.expect('before', pg_temp.names($$MATCH (s:P {name:'c'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$), 'd,q1');
RESET ROLE;
SELECT og_disable_rls('w', 'Q');
SET ROLE og_t24_reader;
SELECT pg_temp.expect('Q off', pg_temp.names($$MATCH (s:P {name:'c'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$), 'd,q1,q2,r1');
SELECT pg_temp.expect('Q off, trails', pg_temp.names($$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'q1,q2,r1');
RESET ROLE;
SELECT og_enable_rls('w', 'Q', $$p_name <> 'q2'$$);
SET ROLE og_t24_reader;
SELECT pg_temp.expect('Q on again', pg_temp.names($$MATCH (s:P {name:'c'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$), 'd,q1');
SELECT pg_temp.expect('Q on again, trails', pg_temp.names($$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'q1');
RESET ROLE;
-- plain ALTER TABLE (the event trigger), on P this time
DO $$ BEGIN
  EXECUTE format('ALTER TABLE %s DISABLE ROW LEVEL SECURITY',
                 (SELECT storage_table FROM og_catalog.type WHERE name = 'P'
                     AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'w')));
END $$;
SET ROLE og_t24_reader;
SELECT pg_temp.expect('P off by ALTER TABLE', pg_temp.names($$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$), 'b,c,d,q1');
RESET ROLE;
DO $$ BEGIN
  EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY',
                 (SELECT storage_table FROM og_catalog.type WHERE name = 'P'
                     AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'w')));
END $$;
SET ROLE og_t24_reader;
SELECT pg_temp.expect('P on by ALTER TABLE', pg_temp.names($$MATCH (s:P {name:'a'})-[:K*]->(n) RETURN DISTINCT n.name AS x$$), 'q1');
RESET ROLE;

\echo '=== RLS switched on between two walks of one statement ==='
-- The walkers cache which types need a check for the statement. A catalog
-- change inside the same statement (here: a SECURITY DEFINER helper the
-- reader calls from one DO block) must be seen by the next walk, which must
-- then neither return b nor pass through it.
CREATE FUNCTION pg_temp.p_rls(on_ bool) RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $f$
BEGIN
  EXECUTE format('ALTER TABLE %s %s ROW LEVEL SECURITY',
                 (SELECT storage_table FROM og_catalog.type WHERE name = 'P'
                     AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'w')),
                 CASE WHEN on_ THEN 'ENABLE' ELSE 'DISABLE' END);
END $f$;
GRANT EXECUTE ON FUNCTION pg_temp.p_rls(bool) TO og_t24_reader;
SELECT pg_temp.p_rls(false);
SET ROLE og_t24_reader;
DO $$ BEGIN
  PERFORM pg_temp.expect('same statement, P off, og__trails', pg_temp.walk('og__trails', 'a'), 'b,c,d,q1');
  PERFORM pg_temp.expect('same statement, P off, og__reach',  pg_temp.walk('og__reach', 'a'),  'b,c,d,q1');
  PERFORM pg_temp.p_rls(true);
  PERFORM pg_temp.expect('same statement, P on, og__trails', pg_temp.walk('og__trails', 'a'), 'q1');
  PERFORM pg_temp.expect('same statement, P on, og__reach',  pg_temp.walk('og__reach', 'a'),  'q1');
END $$;
RESET ROLE;

\echo '=== undirected reachability and the start node (no RLS) ==='
-- og_reach listed the start node of an undirected walk whenever it had a
-- neighbour (it saw it again over the edge it had just used); the trails
-- never do, unless a closed trail through it exists.
SELECT og_create_graph('u');
SELECT og_cypher('u', $$CREATE (a:N {name:'a'})-[:K]->(b:N {name:'b'}),
                              (c:N {name:'c'})-[:K]->(d:N {name:'d'}), (d)-[:K]->(c),
                              (t1:N {name:'t1'})-[:K]->(t2:N {name:'t2'})-[:K]->(t3:N {name:'t3'})-[:K]->(t1),
                              (s1:N {name:'s1'})-[:K]->(s2:N {name:'s2'})-[:K]->(s3:N {name:'s3'})-[:K]->(s4:N {name:'s4'})-[:K]->(s1)
                       RETURN 1$$);
CREATE FUNCTION pg_temp.u(q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r->>'x', ',' ORDER BY r->>'x'), '') FROM og_cypher('u', q) AS r
$f$;
SELECT pg_temp.expect('undirected single edge, reach',
       pg_temp.u($$MATCH (s:N {name:'a'})-[:K*]-(n) RETURN DISTINCT n.name AS x$$), 'b');
SELECT pg_temp.expect('undirected single edge, trails',
       pg_temp.u($$MATCH (s:N {name:'a'})-[r:K*]-(n) RETURN DISTINCT n.name AS x$$), 'b');
SELECT pg_temp.expect('undirected two edges, reach',
       pg_temp.u($$MATCH (s:N {name:'c'})-[:K*]-(n) RETURN DISTINCT n.name AS x$$), 'c,d');
SELECT pg_temp.expect('undirected triangle, reach',
       pg_temp.u($$MATCH (s:N {name:'t1'})-[:K*]-(n) RETURN DISTINCT n.name AS x$$), 't1,t2,t3');
SELECT pg_temp.expect('undirected triangle, *..2',
       pg_temp.u($$MATCH (s:N {name:'t1'})-[:K*..2]-(n) RETURN DISTINCT n.name AS x$$), 't2,t3');
SELECT pg_temp.expect('undirected square, *..3',
       pg_temp.u($$MATCH (s:N {name:'s1'})-[:K*..3]-(n) RETURN DISTINCT n.name AS x$$), 's2,s3,s4');
SELECT pg_temp.expect('undirected square, *..4',
       pg_temp.u($$MATCH (s:N {name:'s1'})-[:K*..4]-(n) RETURN DISTINCT n.name AS x$$), 's1,s2,s3,s4');
SELECT pg_temp.expect('undirected square, *..4 trails',
       pg_temp.u($$MATCH (s:N {name:'s1'})-[r:K*..4]-(n) RETURN DISTINCT n.name AS x$$), 's1,s2,s3,s4');
SELECT pg_temp.expect('undirected compiles to reachability',
       (og_cypher_sql('u', $$MATCH (s:N {name:'s1'})-[:K*..4]-(n) RETURN DISTINCT n.name AS x$$) LIKE '%og_reach(%')::text, 'true');

\echo '=== SQL older than the library: the recursive CTE, same answers ==='
ALTER EXTENSION ontological DROP FUNCTION og__trails(int8, int4[], "char", int4, int4, bool);
DROP FUNCTION og__trails(int8, int4[], "char", int4, int4, bool);
SELECT pg_temp.expect('fallback compiles to the CTE',
       (og_cypher_sql('w', $$MATCH (s:P {name:'c'})-[:K*1..7]->(n) RETURN n.name AS x$$) LIKE '%WITH RECURSIVE walk%')::text, 'true');
SET ROLE og_t24_reader;
SELECT pg_temp.expect('fallback reader', pg_temp.names($$MATCH (s:P {name:'c'})-[:K*1..7]->(n) RETURN n.name AS x$$), 'd,q1');
SELECT pg_temp.expect('fallback reader, reachability',
       pg_temp.names($$MATCH (s:P {name:'a'})-[:K*1..7]->(n) RETURN DISTINCT n.name AS x$$), 'q1');
RESET ROLE;

DROP OWNED BY og_t24_reader;
DROP OWNED BY og_t24_noq;
DROP ROLE og_t24_reader;
DROP ROLE og_t24_noq;
\echo OG_TEST_END
