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

\echo '=== a predicate naming only variables bound before the OPTIONAL MATCH ==='
-- (D29 follow-up) `OPTIONAL MATCH (a)-[:K]->(c) WHERE a.p_id = 7` with a
-- bound before: for a row that fails the predicate the clause matches
-- nothing, so it gets one null row. The predicate used to land in the
-- statement's WHERE when the clause compiled to a single join (one hop or a
-- variable-length hop to an unlabelled node) and the row was dropped. Both
-- sides of the comparisons above had the same fault, so these answers are
-- pinned. Graph o: P 1..9; K: 7->1, 7->2, 7->3, 9->4, 9->5, 9->6, 1->2,
-- 2->3; L: 7->1; T (temporal): 7->1, 9->4. Graph orls: the same K edges, P 3
-- hidden from the reader.
SELECT og_create_graph('o');
SELECT og_create_graph('orls');
CREATE TEMP TABLE osrc (q text);
INSERT INTO osrc VALUES ($$CREATE (p1:P {p_id: 1}), (p2:P {p_id: 2}), (p3:P {p_id: 3}), (p4:P {p_id: 4}),
    (p5:P {p_id: 5}), (p6:P {p_id: 6}), (p7:P {p_id: 7}), (p8:P {p_id: 8}), (p9:P {p_id: 9}),
    (p7)-[:K]->(p1), (p7)-[:K]->(p2), (p7)-[:K]->(p3), (p9)-[:K]->(p4), (p9)-[:K]->(p5), (p9)-[:K]->(p6),
    (p1)-[:K]->(p2), (p2)-[:K]->(p3), (p7)-[:L]->(p1), (p7)-[:T]->(p1), (p9)-[:T]->(p4)
  RETURN 1$$);
SELECT og_cypher('o', q) FROM osrc;
SELECT og_cypher('orls', q) FROM osrc;
SELECT og_enable_temporal('o', 'T');
SELECT og_enable_rls('orls', 'P', 'p_p_id <> 3');
SELECT og_grant('og_t32_reader', 'read', 'orls');
CREATE FUNCTION pg_temp.n(g text, q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT count(*)::text FROM og_cypher(g, q, p)
$f$;
CREATE FUNCTION pg_temp.uses(g text, q text, f text) RETURNS text LANGUAGE sql AS $f$
  SELECT (og_cypher_sql(g, q) LIKE '%' || f || '(%')::text
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.n(text, text, jsonb), pg_temp.uses(text, text, text) TO og_t32_reader;
CREATE TEMP TABLE outer_only (label text, g text, reader bool, q text, p jsonb, want text, fn text);
GRANT SELECT ON outer_only TO og_t32_reader;
INSERT INTO outer_only VALUES
  ('one hop, WHERE',        'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', NULL),
  ('one hop, inline',       'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a {p_id: 7})-[:K]->(c) RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', NULL),
  ('one hop, labelled end', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c:P) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', NULL),
  ('one hop, relationship variable', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[r:K]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, r IS NULL AS r$$, '{}', '4', NULL),
  ('one hop, path variable', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH w = (a)-[:K]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', NULL),
  ('*1..2 (og_vlp)',        'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '6', 'og_vlp'),
  ('*2..2 (og_vlp)',        'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 8] OPTIONAL MATCH (a)-[:K*2..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '3', 'og_vlp'),
  ('*1..5 DISTINCT (og_reach)', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..5]->(c) WHERE a.p_id = 7 RETURN DISTINCT a.p_id AS a, c.p_id AS c$$, '{}', '4', 'og_reach'),
  ('* inline (og__reach)', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a {p_id: 7})-[:K*]->(c) RETURN DISTINCT a.p_id AS a, c.p_id AS c$$, '{}', '4', 'og__reach'),
  ('WHERE false',           'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE false RETURN a.p_id AS a, c.p_id AS c$$, '{}', '2', NULL),
  ('parameter only, false', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE $on RETURN a.p_id AS a, c.p_id AS c$$, '{"on": false}', '2', NULL),
  ('parameter only, true',  'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE $on RETURN a.p_id AS a, c.p_id AS c$$, '{"on": true}', '6', NULL),
  ('outer OR inner',        'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE a.p_id = 7 OR c.p_id = 1 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', NULL),
  ('two clauses',           'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE a.p_id = 7 OPTIONAL MATCH (a)-[:K]->(d) WHERE a.p_id = 9 RETURN a.p_id AS a, c.p_id AS c, d.p_id AS d$$, '{}', '6', NULL),
  ('null anchor',           'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:L]->(m) OPTIONAL MATCH (m)-[:K]->(q) WHERE m.p_id = 99 RETURN a.p_id AS a, m.p_id AS m, q.p_id AS q$$, '{}', '2', NULL),
  ('temporal relationship', 'o', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:T]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '2', NULL),
  ('RLS, one hop',          'orls', true, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '3', NULL),
  ('RLS, labelled end',     'orls', true, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K]->(c:P) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '3', NULL),
  ('RLS, *1..2 (og__trails)', 'orls', true, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '4', 'og__trails'),
  ('RLS, * DISTINCT (og__reach)', 'orls', true, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a {p_id: 7})-[:K*]->(c) RETURN DISTINCT a.p_id AS a, c.p_id AS c$$, '{}', '3', 'og__reach'),
  ('RLS owner, *1..2',      'orls', false, $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c$$, '{}', '6', 'og__trails');

SELECT pg_temp.expect(label || ' compiles to ' || fn, pg_temp.uses(g, q, fn), 'true') FROM outer_only WHERE fn IS NOT NULL;
SELECT pg_temp.expect('owner ' || label, pg_temp.n(g, q, p), want) FROM outer_only WHERE NOT reader;
SET ROLE og_t32_reader;
SELECT pg_temp.expect('reader ' || label, pg_temp.n(g, q, p), want) FROM outer_only WHERE reader;
RESET ROLE;

-- Without og__trails / og__reach (SQL older than the library) the RLS walk is
-- the recursive CTE; the same answers.
ALTER EXTENSION ontological DROP FUNCTION og__trails(int8, int4[], "char", int4, int4, bool);
ALTER EXTENSION ontological DROP FUNCTION og__reach(int8, int4[], "char", int4, int4, bool);
DROP FUNCTION og__trails(int8, int4[], "char", int4, int4, bool);
DROP FUNCTION og__reach(int8, int4[], "char", int4, int4, bool);
SET ROLE og_t32_reader;
SELECT pg_temp.expect('recursive CTE compiles',
       (og_cypher_sql('orls', $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS cte, c.p_id AS c$$) LIKE '%WITH RECURSIVE walk(%')::text, 'true');
SELECT pg_temp.expect('reader, recursive CTE',
       pg_temp.n('orls', $$MATCH (a:P) WHERE a.p_id IN [7, 9] OPTIONAL MATCH (a)-[:K*1..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS cte, c.p_id AS c$$), '4');
RESET ROLE;

\echo OG_TEST_END
