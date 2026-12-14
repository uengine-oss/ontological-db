-- Matching a variable again after it crossed WITH (or arrived by UNWIND) —
-- D39 / E38, 2026-12-14.
--
-- A node variable that crosses WITH is jsonb on the other side. Matching it
-- again — `MATCH (p) WITH p MATCH (p) WHERE p.x = 1` — looked the node up in
-- the shared `og_node` with a plain join. The planner was free to scan all of
-- `og_node`, every graph's nodes, and to evaluate the property predicate
-- (`og__node_prop`) on each of them: an ordinary role granted only this
-- graph got "permission denied for table n_…" of another graph, and the owner
-- paid a scan of every graph. The same join took an `_id` of another graph
-- (`UNWIND [{_id: …}] AS p MATCH (p)`) and returned that graph's node.
-- Under OPTIONAL MATCH the lookup was part of the optional join, so a bound
-- node that did not match the clause came back null.
--
-- Graphs: h (P and Q under RLS, names starting with h hidden), full (the same
-- data, no RLS), vis (h without the hidden nodes) and other (a second graph
-- the reader holds no right on at all). The reader's answer on h must equal
-- its answer on vis, and the owner's on h the owner's on full.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph(g) FROM unnest(ARRAY['h', 'full', 'vis', 'other']) g;
-- P: a{x:1}, b{x:1}, c{x:2}, h1{x:1} (hidden), h2 (hidden), z   Q: q1{x:1}, hq1{x:1} (hidden)   R: r1{x:1}
CREATE TEMP TABLE src (q text);
INSERT INTO src VALUES ($$CREATE (a:P {name:'a', x:1}), (b:P {name:'b', x:1}), (c:P {name:'c', x:2}),
    (h1:P {name:'h1', x:1}), (h2:P {name:'h2'}), (z:P {name:'z'}),
    (q1:Q {name:'q1', x:1}), (hq1:Q {name:'hq1', x:1}), (r1:R {name:'r1', x:1}),
    (a)-[:K]->(b), (a)-[:K]->(h1), (a)-[:K]->(q1), (a)-[:K]->(hq1), (b)-[:K]->(h2), (b)-[:K]->(r1),
    (c)-[:K]->(a), (h1)-[:K]->(c), (z)-[:K]->(h1), (q1)-[:K]->(r1)
  RETURN 1$$);
SELECT og_cypher(g, q) FROM src, unnest(ARRAY['h', 'full']) g;
SELECT og_cypher('vis', $$CREATE (a:P {name:'a', x:1}), (b:P {name:'b', x:1}), (c:P {name:'c', x:2}),
    (z:P {name:'z'}), (q1:Q {name:'q1', x:1}), (r1:R {name:'r1', x:1}),
    (a)-[:K]->(b), (a)-[:K]->(q1), (b)-[:K]->(r1), (c)-[:K]->(a), (q1)-[:K]->(r1)
  RETURN 1$$);
-- other: its own P and T (same property names, x = 1 everywhere).
SELECT og_cypher('other', $$UNWIND range(1, 200) AS i CREATE (:P {name: 'o' + toString(i), x: 1}), (:T {name: 't' + toString(i), x: 1}) RETURN count(*)$$);
SELECT og_enable_rls('h', t, $$p_name NOT LIKE 'h%'$$) FROM unnest(ARRAY['P', 'Q']) t;
ANALYZE;

DROP ROLE IF EXISTS og_t44_reader;
CREATE ROLE og_t44_reader;
-- Rights on h and vis only — not on full, not on other (D32's test 36 had to
-- grant read on every graph to get past E38).
SELECT og_grant('og_t44_reader', 'write', g) FROM unnest(ARRAY['h', 'vis']) g;

CREATE FUNCTION pg_temp.rows(g text, q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '')
    FROM og_cypher(g, q, p) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.rows(text, text, jsonb), pg_temp.expect(text, text, text) TO og_t44_reader;

\echo '=== re-matching after WITH: reader on h = reader on vis, owner on h = owner on full ==='
CREATE TEMP TABLE cases (label text, q text);
GRANT SELECT ON cases TO og_t44_reader;
INSERT INTO cases VALUES
  ('unlabelled, WHERE',       $$MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('unlabelled, inline',      $$MATCH (p) WITH p MATCH (p {x: 1}) RETURN p.name AS p$$),
  ('unlabelled, RETURN node', $$MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p {.*} AS p, labels(p) AS l$$),
  ('labelled',                $$MATCH (p:P) WITH p MATCH (p:P) WHERE p.x = 1 RETURN p.name AS p$$),
  ('label only after WITH',   $$MATCH (p) WITH p MATCH (p:Q) RETURN p.name AS p$$),
  ('label it does not have',  $$MATCH (p:P) WITH p MATCH (p:Q) RETURN p.name AS p$$),
  ('WITH p, q',               $$MATCH (p:P), (q:Q) WITH p, q MATCH (p), (q) WHERE p.x = q.x RETURN p.name AS p, q.name AS q$$),
  ('WITH p, q, unlabelled',   $$MATCH (p)-[:K]->(q) WITH p, q MATCH (p {x: 1}), (q) WHERE q.x = 1 RETURN p.name AS p, q.name AS q$$),
  ('new hop from bound',      $$MATCH (p) WITH p MATCH (p)-[:K]->(m) WHERE p.x = 1 RETURN p.name AS p, m.name AS m$$),
  ('new hop into bound',      $$MATCH (p:P) WITH p MATCH (m)-[:K]->(p) RETURN p.name AS p, m.name AS m$$),
  ('new hop, labelled end',   $$MATCH (p) WITH p MATCH (p)-[:K]->(m:R) RETURN p.name AS p, m.name AS m$$),
  ('var length from bound',   $$MATCH (p:P) WITH p MATCH (p)-[:K*1..3]->(m) RETURN DISTINCT p.name AS p, m.name AS m$$),
  ('after aggregation',       $$MATCH (p)-[:K]->(m) WITH p, count(m) AS n MATCH (p) WHERE p.x = 1 RETURN p.name AS p, n$$),
  ('WITH WHERE then re-match', $$MATCH (p) WITH p WHERE p.x = 1 MATCH (p)-[:K]->(m {x: 1}) RETURN p.name AS p, m.name AS m$$),
  ('count',                   $$MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN count(*) AS n$$),
  ('OPTIONAL, bound only',    $$MATCH (p) WITH p OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('OPTIONAL, labelled',      $$MATCH (p) WITH p OPTIONAL MATCH (p:Q) RETURN p.name AS p$$),
  ('OPTIONAL, new hop',       $$MATCH (p) WITH p OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
  ('OPTIONAL, new hop, WHERE', $$MATCH (p) WITH p OPTIONAL MATCH (p)-[:K]->(m) WHERE m.x = 1 RETURN p.name AS p, m.name AS m$$),
  ('OPTIONAL, hop into bound', $$MATCH (p:P) WITH p OPTIONAL MATCH (m:P)-[:K]->(p) RETURN p.name AS p, m.name AS m$$),
  ('OPTIONAL, count',         $$MATCH (p) WITH p OPTIONAL MATCH (p)-[:K]->(m:P) RETURN count(*) AS n, count(m) AS m$$),
  ('after OPTIONAL null',     $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:R) WITH p, m MATCH (m) RETURN p.name AS p, m.name AS m$$),
  ('after OPTIONAL null, OPTIONAL', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:R) WITH p, m OPTIONAL MATCH (m)-[:K]->(x) RETURN p.name AS p, m.name AS m, x.name AS x$$),
  ('pattern predicate',       $$MATCH (p) WITH p MATCH (p) WHERE (p)-[:K]->({x: 1}) RETURN p.name AS p$$),
  ('two WITHs',               $$MATCH (p) WITH p WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('UNWIND collected nodes',  $$MATCH (p) WITH collect(p) AS ps UNWIND ps AS p MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$);

SELECT pg_temp.expect('owner ' || label, pg_temp.rows('h', q), pg_temp.rows('full', q)) FROM cases;
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader ' || label, pg_temp.rows('h', q), pg_temp.rows('vis', q)) FROM cases;
RESET ROLE;

-- Pinned (both sides of the comparisons share the compiler).
SELECT pg_temp.expect('owner unlabelled, WHERE',
       pg_temp.rows('full', 'MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p'),
       '{"p": "a"} | {"p": "b"} | {"p": "h1"} | {"p": "hq1"} | {"p": "q1"} | {"p": "r1"}');
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader unlabelled, WHERE',
       pg_temp.rows('h', 'MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p'),
       '{"p": "a"} | {"p": "b"} | {"p": "q1"} | {"p": "r1"}');
SELECT pg_temp.expect('reader new hop from bound',
       pg_temp.rows('h', 'MATCH (p) WITH p MATCH (p)-[:K]->(m) WHERE p.x = 1 RETURN p.name AS p, m.name AS m'),
       '{"m": "b", "p": "a"} | {"m": "q1", "p": "a"} | {"m": "r1", "p": "b"} | {"m": "r1", "p": "q1"}');
-- A bound node is kept by an OPTIONAL MATCH it does not satisfy (as D32 made
-- it before WITH): every node, not a null for c and z.
SELECT pg_temp.expect('reader OPTIONAL keeps the bound node',
       pg_temp.rows('h', 'MATCH (p) WITH p OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p'),
       '{"p": "a"} | {"p": "b"} | {"p": "c"} | {"p": "q1"} | {"p": "r1"} | {"p": "z"}');
SELECT pg_temp.expect('reader OPTIONAL hop keeps the bound node',
       pg_temp.rows('h', 'MATCH (p:P) WITH p OPTIONAL MATCH (p)-[:K]->(m:R) RETURN p.name AS p, m.name AS m'),
       '{"m": "r1", "p": "b"} | {"m": null, "p": "a"} | {"m": null, "p": "c"} | {"m": null, "p": "z"}');
SELECT pg_temp.expect('reader OPTIONAL count',
       pg_temp.rows('h', 'MATCH (p) WITH p OPTIONAL MATCH (p)-[:K]->(m:P) RETURN count(*) AS n, count(m) AS m'),
       '{"m": 2, "n": 6}');
RESET ROLE;
SELECT pg_temp.expect('owner OPTIONAL keeps the bound node',
       pg_temp.rows('full', 'MATCH (p:P) WITH p OPTIONAL MATCH (p) WHERE p.x = 1 RETURN count(p) AS n'), '{"n": 6}');

\echo '=== an _id of another graph, or of a hidden node, matches nothing ==='
CREATE TEMP TABLE ids (g text, name text, id bigint);
INSERT INTO ids SELECT g, r->>'n', (r->>'i')::bigint
  FROM unnest(ARRAY['h', 'other']) g, og_cypher(g, 'MATCH (n) RETURN n.name AS n, id(n) AS i') r;
GRANT SELECT ON ids TO og_t44_reader;
-- every node of h (hidden ones included) and 20 of other
CREATE TEMP TABLE params AS
  SELECT jsonb_build_object('ps', jsonb_agg(jsonb_build_object('_id', id) ORDER BY g, id)) AS p
    FROM ids WHERE g = 'h' OR name IN (SELECT 'o' || i FROM generate_series(1, 10) i UNION ALL SELECT 't' || i FROM generate_series(1, 10) i);
GRANT SELECT ON params TO og_t44_reader;
SELECT pg_temp.expect('owner UNWIND ids',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "c"} | {"p": "h1"} | {"p": "h2"} | {"p": "hq1"} | {"p": "q1"} | {"p": "r1"} | {"p": "z"}')
  FROM params;
SELECT pg_temp.expect('owner UNWIND ids, WHERE',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) WHERE p.x = 1 RETURN count(*) AS n', p), '{"n": 6}')
  FROM params;
SELECT pg_temp.expect('owner UNWIND other id, label',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p:P) RETURN count(*) AS n', p), '{"n": 6}')
  FROM params;
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader UNWIND ids',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "c"} | {"p": "q1"} | {"p": "r1"} | {"p": "z"}')
  FROM params;
SELECT pg_temp.expect('reader UNWIND ids, WHERE',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) WHERE p.x = 1 RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "q1"} | {"p": "r1"}')
  FROM params;
SELECT pg_temp.expect('reader UNWIND ids, OPTIONAL hop',
       pg_temp.rows('h', 'UNWIND $ps AS p OPTIONAL MATCH (p)-[:K]->(m) RETURN count(p) AS p, count(m) AS m', p),
       '{"m": 5, "p": 7}')
  FROM params;
RESET ROLE;

\echo '=== re-matching inside a write statement ==='
-- A write's read part re-matches a variable that arrived by UNWIND (WITH
-- before a write must be the last read clause). The ids include hidden nodes
-- and the other graph's nodes; only visible nodes of h are written.
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader write, re-match',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) WHERE p.x = 1 SET p.w1 = 1 RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "q1"} | {"p": "r1"}')
  FROM params;
SELECT pg_temp.expect('reader write, hop from re-matched',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p)-[:K]->(m) SET m.w2 = true RETURN count(*) AS n', p), '{"n": 5}')
  FROM params;
SELECT pg_temp.expect('reader write, OPTIONAL re-match',
       pg_temp.rows('h', 'UNWIND $ps AS p OPTIONAL MATCH (p)-[:K]->(m:R) SET p.w3 = (m IS NOT NULL) RETURN count(p) AS n', p),
       '{"n": 6}')
  FROM params;
SELECT pg_temp.expect('reader write, labelled re-match',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p:P) WHERE p.x = 1 SET p.w4 = 4 RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"}')
  FROM params;
RESET ROLE;
SELECT pg_temp.expect('state w1', pg_temp.rows('h', 'MATCH (n) WHERE n.w1 IS NOT NULL RETURN n.name AS n'),
       '{"n": "a"} | {"n": "b"} | {"n": "q1"} | {"n": "r1"}');
SELECT pg_temp.expect('state w2', pg_temp.rows('h', 'MATCH (n) WHERE n.w2 IS NOT NULL RETURN n.name AS n'),
       '{"n": "a"} | {"n": "b"} | {"n": "q1"} | {"n": "r1"}');
SELECT pg_temp.expect('state w3', pg_temp.rows('h', 'MATCH (n) WHERE n.w3 IS NOT NULL RETURN n.name AS n, n.w3 AS v'),
       '{"n": "a", "v": false} | {"n": "b", "v": true} | {"n": "c", "v": false} | {"n": "q1", "v": true} | {"n": "r1", "v": false} | {"n": "z", "v": false}');
SELECT pg_temp.expect('state w4', pg_temp.rows('h', 'MATCH (n) WHERE n.w4 IS NOT NULL RETURN n.name AS n'),
       '{"n": "a"} | {"n": "b"}');
SELECT pg_temp.expect('other graph untouched',
       pg_temp.rows('other', 'MATCH (n) WHERE n.w1 IS NOT NULL OR n.w2 IS NOT NULL OR n.w3 IS NOT NULL OR n.w4 IS NOT NULL RETURN count(*) AS n'),
       '{"n": 0}');

\echo '=== RLS turned on after the query was compiled ==='
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader before R is under RLS',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "q1"} | {"p": "r1"}')
  FROM params;
RESET ROLE;
SELECT og_enable_rls('h', 'R', $$p_name <> 'r1'$$);
SET ROLE og_t44_reader;
SELECT pg_temp.expect('reader after R is under RLS',
       pg_temp.rows('h', 'UNWIND $ps AS p MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name AS p', p),
       '{"p": "a"} | {"p": "b"} | {"p": "q1"}')
  FROM params;
RESET ROLE;
SELECT og_disable_rls('h', 'R');

\echo '=== a labelled re-match lists the subtypes when compiled; a new subtype recompiles ==='
SELECT pg_temp.expect('labelled re-match before the subtype',
       pg_temp.rows('full', 'MATCH (p) WITH p MATCH (p:P) RETURN count(*) AS n'), '{"n": 6}');
-- The label predicate lists the subtypes too (D43).
SELECT pg_temp.expect('label predicate after WITH before the subtype',
       pg_temp.rows('full', 'MATCH (p) WITH p WHERE p:P RETURN count(*) AS n'), '{"n": 6}');
SELECT pg_temp.expect('label predicate before the subtype',
       pg_temp.rows('full', 'MATCH (p) RETURN count(CASE WHEN p:P THEN 1 END) AS n'), '{"n": 6}');
SELECT og_create_type('full', 'SubP', 'entity', ARRAY['P']);
SELECT og_cypher('full', $$CREATE (:SubP {name: 's1', x: 1}) RETURN 1$$);
SELECT pg_temp.expect('labelled re-match sees the new subtype',
       pg_temp.rows('full', 'MATCH (p) WITH p MATCH (p:P) RETURN count(*) AS n'), '{"n": 7}');
SELECT pg_temp.expect('label predicate after WITH sees the new subtype',
       pg_temp.rows('full', 'MATCH (p) WITH p WHERE p:P RETURN count(*) AS n'), '{"n": 7}');
SELECT pg_temp.expect('label predicate sees the new subtype',
       pg_temp.rows('full', 'MATCH (p) RETURN count(CASE WHEN p:P THEN 1 END) AS n'), '{"n": 7}');
SELECT pg_temp.expect('labelled re-match, WHERE, subtype',
       pg_temp.rows('full', 'MATCH (p) WITH p MATCH (p:P) WHERE p.x = 1 RETURN p.name AS p'),
       '{"p": "a"} | {"p": "b"} | {"p": "h1"} | {"p": "s1"}');

\echo '=== the lookup is one index probe in this graph, not a scan of og_node ==='
CREATE FUNCTION pg_temp.plan(g text, q text) RETURNS text LANGUAGE plpgsql AS $f$
DECLARE sql text; line text; acc text := '';
BEGIN
  sql := og_cypher_sql(g, q);
  FOR line IN EXECUTE 'EXPLAIN ' || sql LOOP
    acc := acc || line || E'\n';
  END LOOP;
  RETURN acc;
END
$f$;
DO $$
DECLARE pl text;
BEGIN
  pl := pg_temp.plan('other', $q$MATCH (p:P {name: 'o7'}) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name$q$);
  IF pl ~ 'Seq Scan on og_node' THEN
    RAISE EXCEPTION 're-match scans og_node: %', pl;
  END IF;
END $$;

\echo OG_TEST_END
