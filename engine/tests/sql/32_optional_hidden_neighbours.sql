-- OPTIONAL MATCH yields no row for a neighbour the pattern rejects (D29 / E25,
-- 2026-12-10).
--
-- An optional hop compiled to `A LEFT JOIN LATERAL adj ON true LEFT JOIN M ON
-- (M.id = adj.nbr AND …)`: every adjacency entry made a row, and one that M
-- rejected — a neighbour hidden by row-level security, of another label, or
-- failing a property or WHERE — came out as a row with m null. count(*) told
-- an ordinary role how many hidden neighbours a node has, and even the owner
-- got one null row per neighbour of the wrong label. Now the whole optional
-- pattern is one left join: it matches, or yields exactly one null row.
--
-- Every query runs on three graphs: h (some nodes hidden by RLS), full (the
-- same data, no RLS) and vis (h without the hidden nodes and their edges).
-- The reader's answer on h must equal the answer on vis; the owner's answer
-- on h must equal the answer on full. A few answers are also pinned outright,
-- since vis and full share the compiler with h.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('h');
SELECT og_create_graph('full');
SELECT og_create_graph('vis');
-- P: a, b{x:1}, c{x:2}, h1{x:1} (hidden), h2 (hidden), z, y   Q: q1, hq1{x:1} (hidden)   R: r1, r2 (no RLS)
CREATE TEMP TABLE src (q text);
INSERT INTO src VALUES ($$CREATE (a:P {name:'a'}), (b:P {name:'b', x:1}), (c:P {name:'c', x:2}),
    (h1:P {name:'h1', x:1}), (h2:P {name:'h2'}), (z:P {name:'z'}), (y:P {name:'y'}),
    (q1:Q {name:'q1'}), (hq1:Q {name:'hq1', x:1}), (r1:R {name:'r1'}), (r2:R {name:'r2'}),
    (a)-[:K]->(b), (a)-[:K]->(c), (a)-[:K]->(h1), (a)-[:K]->(h2), (a)-[:K]->(q1), (a)-[:K]->(hq1), (a)-[:K]->(r1),
    (z)-[:K]->(h1), (z)-[:K]->(h2), (z)-[:K]->(hq1),
    (b)-[:K]->(h1), (h1)-[:K]->(r2), (c)-[:K]->(q1), (q1)-[:K]->(r2), (c)-[:K]->(hq1), (q1)-[:K]->(h2),
    (h2)-[:K]->(a), (r1)-[:K]->(a),
    (a)-[:L]->(h1), (a)-[:L]->(b), (z)-[:L]->(h2)
  RETURN 1$$);
SELECT og_cypher('h', q) FROM src;
SELECT og_cypher('full', q) FROM src;
SELECT og_cypher('vis', $$CREATE (a:P {name:'a'}), (b:P {name:'b', x:1}), (c:P {name:'c', x:2}),
    (z:P {name:'z'}), (y:P {name:'y'}), (q1:Q {name:'q1'}), (r1:R {name:'r1'}), (r2:R {name:'r2'}),
    (a)-[:K]->(b), (a)-[:K]->(c), (a)-[:K]->(q1), (a)-[:K]->(r1),
    (c)-[:K]->(q1), (q1)-[:K]->(r2), (r1)-[:K]->(a), (a)-[:L]->(b)
  RETURN 1$$);
SELECT og_enable_rls('h', 'P', $$p_name NOT LIKE 'h%'$$);
SELECT og_enable_rls('h', 'Q', $$p_name NOT LIKE 'h%'$$);
DROP ROLE IF EXISTS og_t32_reader;
CREATE ROLE og_t32_reader;
SELECT og_grant('og_t32_reader', 'read', g) FROM unnest(ARRAY['h', 'full', 'vis']) g;

-- the rows of a query, sorted, as one string
CREATE FUNCTION pg_temp.rows(g text, q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '')
    FROM og_cypher(g, q) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.rows(text, text), pg_temp.expect(text, text, text) TO og_t32_reader;

CREATE TEMP TABLE cases (label text, q text);
GRANT SELECT ON cases TO og_t32_reader;
INSERT INTO cases VALUES
  ('labelled end',      $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m$$),
  ('label of another type', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:Q) RETURN p.name AS p, m.name AS m$$),
  ('unlabelled end',    $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
  ('incoming',          $$MATCH (p:P) OPTIONAL MATCH (p)<-[:K]-(m) RETURN p.name AS p, m.name AS m$$),
  ('undirected',        $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]-(m) RETURN p.name AS p, m.name AS m$$),
  ('untyped',           $$MATCH (p:P) OPTIONAL MATCH (p)-->(m) RETURN p.name AS p, m.name AS m$$),
  ('untyped labelled',  $$MATCH (p:P) OPTIONAL MATCH (p)--(m:P) RETURN p.name AS p, m.name AS m$$),
  ('rel variable',      $$MATCH (p:P) OPTIONAL MATCH (p)-[r:K]->(m) RETURN p.name AS p, m.name AS m, r IS NULL AS rn$$),
  ('untyped rel var',   $$MATCH (p:P) OPTIONAL MATCH (p)-[r]->(m:P) RETURN p.name AS p, m.name AS m, type(r) AS t$$),
  ('end properties',    $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m {name: 'h1'}) RETURN p.name AS p, m.name AS m$$),
  ('labelled end props', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P {x: 1}) RETURN p.name AS p, m.name AS m$$),
  ('WHERE on the end',  $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE m.x = 1 RETURN p.name AS p, m.name AS m$$),
  ('WHERE on both',     $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE m.name > p.name RETURN p.name AS p, m.name AS m$$),
  ('two hops',          $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m)-[:K]->(q) RETURN p.name AS p, m.name AS m, q.name AS q$$),
  ('two hops labelled', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m)-[:K]->(q:R) RETURN p.name AS p, m.name AS m, q.name AS q$$),
  ('two patterns',      $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m), (m)-[:K]->(q) RETURN p.name AS p, m.name AS m, q.name AS q$$),
  ('var length',        $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..3]->(m) RETURN p.name AS p, m.name AS m$$),
  ('var length, end label', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..3]->(m:R) RETURN p.name AS p, m.name AS m$$),
  ('var length, distinct', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..3]->(m:R) RETURN DISTINCT p.name AS p, m.name AS m$$),
  ('var length, path',  $$MATCH (p:P) OPTIONAL MATCH w = (p)-[:K*1..2]->(m:P) RETURN p.name AS p, m.name AS m$$),
  ('var length, props', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..2]->(m {name: 'r2'}) RETURN p.name AS p, m.name AS m$$),
  ('var length, label props', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..2]->(m:P {x: 1}) RETURN p.name AS p, m.name AS m$$),
  ('null anchor',       $$MATCH (p:P) OPTIONAL MATCH (p)-[:L]->(m) OPTIONAL MATCH (m)-[:K]->(q) RETURN p.name AS p, m.name AS m, q.name AS q$$),
  ('null anchor, label', $$MATCH (p:P) OPTIONAL MATCH (p)-[:L]->(m) OPTIONAL MATCH (m)-[:K]->(q:R) RETURN p.name AS p, m.name AS m, q.name AS q$$),
  ('count(*)',          $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, count(*) AS s, count(m) AS c$$),
  ('count, labelled',   $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:Q) RETURN p.name AS p, count(*) AS s, count(m) AS c$$),
  ('collect',           $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WITH p, m ORDER BY m.name RETURN p.name AS p, collect(m.name) AS ms$$),
  ('total count',       $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) RETURN count(*) AS s$$),
  ('pattern predicate', $$MATCH (p:P) WHERE (p)-[:K]->(:P) RETURN p.name AS p$$),
  ('negated predicate', $$MATCH (p:P) WHERE NOT (p)-[:K]->(:P) RETURN p.name AS p$$),
  ('pattern collect',   $$MATCH (p:P) RETURN p.name AS p, size([(p)-[:K]->(m) | m.name]) AS n$$),
  ('after WITH',        $$MATCH (p:P) WITH p OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m$$),
  ('after UNWIND',      $$UNWIND ['a', 'z', 'y'] AS nm MATCH (p:P {name: nm}) OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m$$),
  ('WHERE on UNWIND',   $$UNWIND ['b', 'c'] AS nm MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE m.name = nm RETURN p.name AS p, nm AS nm, m.name AS m$$),
  ('leading optional',  $$OPTIONAL MATCH (p:P {name: 'z'})-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
  ('leading, nothing',  $$OPTIONAL MATCH (p:P {name: 'nobody'})-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
  ('leading, all',      $$OPTIONAL MATCH (p:P)-[:K]->(m:P) RETURN p.name AS p, m.name AS m$$);

\echo '=== owner: h answers as the same graph without RLS ==='
SELECT pg_temp.expect('owner ' || label, pg_temp.rows('h', q), pg_temp.rows('full', q)) FROM cases;

\echo '=== reader: h answers as the graph without the hidden nodes ==='
SET ROLE og_t32_reader;
SELECT pg_temp.expect('reader ' || label, pg_temp.rows('h', q), pg_temp.rows('vis', q)) FROM cases;

\echo '=== pinned answers ==='
-- count(*) per node does not depend on how many hidden neighbours it has:
-- a has 4 visible (and 3 hidden), z 0 (3 hidden), y 0 (none).
SELECT pg_temp.expect('reader count(*)',
       pg_temp.rows('h', 'MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, count(*) AS s'),
       '{"p": "a", "s": 4} | {"p": "b", "s": 1} | {"p": "c", "s": 1} | {"p": "y", "s": 1} | {"p": "z", "s": 1}');
SELECT pg_temp.expect('reader labelled',
       pg_temp.rows('h', 'MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m'),
       '{"m": "b", "p": "a"} | {"m": "c", "p": "a"} | {"m": null, "p": "b"} | {"m": null, "p": "c"} | {"m": null, "p": "y"} | {"m": null, "p": "z"}');
SELECT pg_temp.expect('reader two hops, hidden in the middle',
       pg_temp.rows('h', $$MATCH (p:P {name: 'b'}) OPTIONAL MATCH (p)-[:K]->(m)-[:K]->(q) RETURN m.name AS m, q.name AS q$$),
       '{"m": null, "q": null}');
SELECT pg_temp.expect('reader var length through a hidden middle',
       pg_temp.rows('h', $$MATCH (p:P {name: 'b'}) OPTIONAL MATCH (p)-[:K*1..3]->(m:R) RETURN m.name AS m$$),
       '{"m": null}');
SELECT pg_temp.expect('reader leading optional',
       pg_temp.rows('h', $$OPTIONAL MATCH (p:P {name: 'z'})-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
       '{"m": null, "p": null}');
RESET ROLE;
-- The owner sees everything, and a neighbour of another label is no row.
SELECT pg_temp.expect('owner labelled',
       pg_temp.rows('h', 'MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m'),
       '{"m": "a", "p": "h2"} | {"m": "b", "p": "a"} | {"m": "c", "p": "a"} | {"m": "h1", "p": "a"} | {"m": "h1", "p": "b"} | '
       '{"m": "h1", "p": "z"} | {"m": "h2", "p": "a"} | {"m": "h2", "p": "z"} | {"m": null, "p": "c"} | {"m": null, "p": "h1"} | {"m": null, "p": "y"}');
SELECT pg_temp.expect('owner end properties',
       pg_temp.rows('h', $$MATCH (p:P {name: 'a'}) OPTIONAL MATCH (p)-[:K]->(m:P {x: 1}) RETURN m.name AS m$$),
       '{"m": "b"} | {"m": "h1"}');
SELECT pg_temp.expect('owner var length, end label',
       pg_temp.rows('h', $$MATCH (p:P {name: 'b'}) OPTIONAL MATCH (p)-[:K*1..3]->(m:R) RETURN m.name AS m$$),
       '{"m": "r2"}');
SELECT pg_temp.expect('owner leading optional',
       pg_temp.rows('h', $$OPTIONAL MATCH (p:P {name: 'z'})-[:K]->(m) RETURN p.name AS p, m.name AS m$$),
       '{"m": "h1", "p": "z"} | {"m": "h2", "p": "z"} | {"m": "hq1", "p": "z"}');
SELECT pg_temp.expect('owner leading, nothing',
       pg_temp.rows('h', $$OPTIONAL MATCH (p:P {name: 'nobody'}) RETURN p.name AS p$$),
       '{"p": null}');

\echo OG_TEST_END
