-- OPTIONAL MATCH shapes D29 did not reach (D32 / E28, E29, 2026-12-14).
--
-- (a) Inside a write statement OPTIONAL MATCH behaved as MATCH. The write
-- path compiled its read part pattern by pattern with no optional scope, so
-- the clause's WHERE went to the statement's WHERE and a row with no match
-- was dropped: `MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) SET p.has = (m IS
-- NOT NULL)` touched only the nodes that had a neighbour.
-- (b) An OPTIONAL MATCH that joins nothing — it names only variables bound
-- before it: `OPTIONAL MATCH (a) WHERE a.x = 1`, `OPTIONAL MATCH (a:Q)`,
-- `OPTIONAL MATCH (a {x: 1})` — put its condition in WHERE and dropped the
-- rows that failed it. Such a clause binds nothing new, so Cypher keeps every
-- row as it is.
--
-- Same three graphs as 32: h (some nodes hidden by RLS), full (the same data,
-- no RLS) and vis (h without the hidden nodes). The reader's answer on h must
-- equal its answer on vis; the owner's on h must equal the owner's on full.
-- Writes run on h and vis as a reader that may write, and on ho (a second
-- copy of h) and full as the owner; their results and the state they leave
-- are compared the same way, and the hidden nodes of h must be untouched.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph(g) FROM unnest(ARRAY['h', 'ho', 'full', 'vis']) g;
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
SELECT og_cypher(g, q) FROM src, unnest(ARRAY['h', 'ho', 'full']) g;
SELECT og_cypher('vis', $$CREATE (a:P {name:'a'}), (b:P {name:'b', x:1}), (c:P {name:'c', x:2}),
    (z:P {name:'z'}), (y:P {name:'y'}), (q1:Q {name:'q1'}), (r1:R {name:'r1'}), (r2:R {name:'r2'}),
    (a)-[:K]->(b), (a)-[:K]->(c), (a)-[:K]->(q1), (a)-[:K]->(r1),
    (c)-[:K]->(q1), (q1)-[:K]->(r2), (r1)-[:K]->(a), (a)-[:L]->(b)
  RETURN 1$$);
SELECT og_enable_rls(g, t, $$p_name NOT LIKE 'h%'$$) FROM unnest(ARRAY['h', 'ho']) g, unnest(ARRAY['P', 'Q']) t;
DROP ROLE IF EXISTS og_t36_writer;
CREATE ROLE og_t36_writer;
SELECT og_grant('og_t36_writer', 'write', g) FROM unnest(ARRAY['h', 'vis']) g;
-- Read on the other two as well: a variable re-matched after WITH is read
-- through og_node, and the planner may evaluate its property predicate on
-- other graphs' nodes too (a reader without access to them gets "permission
-- denied" — not this item; also so on the engine before it).
SELECT og_grant('og_t36_writer', 'read', g) FROM unnest(ARRAY['ho', 'full']) g;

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
GRANT EXECUTE ON FUNCTION pg_temp.rows(text, text), pg_temp.expect(text, text, text) TO og_t36_writer;

\echo '=== (b) a clause that joins nothing keeps every row ==='
CREATE TEMP TABLE cases (label text, q text);
GRANT SELECT ON cases TO og_t36_writer;
INSERT INTO cases VALUES
  ('bound, WHERE',          $$MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('bound, WHERE false',    $$MATCH (p:P) OPTIONAL MATCH (p) WHERE false RETURN p.name AS p$$),
  ('bound, other label',    $$MATCH (p:P) OPTIONAL MATCH (p:Q) RETURN p.name AS p$$),
  ('bound, own label',      $$MATCH (p:P) OPTIONAL MATCH (p:P) WHERE p.x = 2 RETURN p.name AS p$$),
  ('bound, inline',         $$MATCH (p:P) OPTIONAL MATCH (p {x: 1}) RETURN p.name AS p$$),
  ('bound, pattern predicate', $$MATCH (p:P) OPTIONAL MATCH (p) WHERE (p)-[:K]->(:P) RETURN p.name AS p$$),
  ('bound, count(*)',       $$MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN count(*) AS n$$),
  ('bound, two variables',  $$MATCH (p:P), (q:Q) OPTIONAL MATCH (p), (q) WHERE p.x = q.x RETURN p.name AS p, q.name AS q$$),
  ('bound, after WITH',     $$MATCH (p:P) WITH p OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('bound, then a hop',     $$MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 OPTIONAL MATCH (p)-[:K]->(m:P) RETURN p.name AS p, m.name AS m$$),
  ('bound, null anchor',    $$MATCH (p:P) OPTIONAL MATCH (p)-[:L]->(m) OPTIONAL MATCH (m) WHERE m.x = 1 RETURN p.name AS p, m.name AS m$$),
  ('leading, then bound',   $$OPTIONAL MATCH (p:P {name: 'nobody'}) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$),
  ('both ends, rel var',    $$MATCH (p:P), (m:P) OPTIONAL MATCH (p)-[r:K]->(m) RETURN p.name AS p, m.name AS m, r IS NULL AS rn$$),
  ('both ends, rel var, WHERE', $$MATCH (p:P), (m:P) OPTIONAL MATCH (p)-[r:K]->(m) WHERE p.x = 1 RETURN p.name AS p, m.name AS m, r IS NULL AS rn$$),
  ('both ends, no rel var', $$MATCH (p:P), (m:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE m.x = 1 RETURN p.name AS p, m.name AS m$$),
  ('both ends, end label',  $$MATCH (p:P), (m:P) OPTIONAL MATCH (p)-[r:K]->(m:Q) RETURN p.name AS p, m.name AS m, r IS NULL AS rn$$);

SELECT pg_temp.expect('owner ' || label, pg_temp.rows('h', q), pg_temp.rows('full', q)) FROM cases;
SET ROLE og_t36_writer;
SELECT pg_temp.expect('reader ' || label, pg_temp.rows('h', q), pg_temp.rows('vis', q)) FROM cases;
RESET ROLE;

-- Pinned (both sides of the comparisons share the compiler).
SELECT pg_temp.expect('bound, WHERE keeps every row',
       pg_temp.rows('full', 'MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN count(*) AS n'), '{"n": 7}');
SELECT pg_temp.expect('bound, other label keeps every row',
       pg_temp.rows('full', 'MATCH (p:P) OPTIONAL MATCH (p:Q) RETURN count(*) AS n'), '{"n": 7}');
SELECT pg_temp.expect('bound, inline keeps every row',
       pg_temp.rows('full', 'MATCH (p:P) OPTIONAL MATCH (p {x: 1}) RETURN count(*) AS n'), '{"n": 7}');
SELECT pg_temp.expect('bound, two variables',
       pg_temp.rows('full', 'MATCH (p:P), (q:Q) OPTIONAL MATCH (p), (q) WHERE p.x = q.x RETURN count(*) AS n'), '{"n": 14}');
SELECT pg_temp.expect('leading, then bound: one null row',
       pg_temp.rows('full', $$OPTIONAL MATCH (p:P {name: 'nobody'}) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p$$), '{"p": null}');
SET ROLE og_t36_writer;
SELECT pg_temp.expect('reader bound, WHERE',
       pg_temp.rows('h', 'MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 RETURN p.name AS p'),
       '{"p": "a"} | {"p": "b"} | {"p": "c"} | {"p": "y"} | {"p": "z"}');
RESET ROLE;

\echo '=== (a) OPTIONAL MATCH inside a write statement ==='
-- Each write sets its own property, so the cases do not disturb one another.
-- The reader writes into __ext (it holds no schema rights).
CREATE TEMP TABLE writes (label text, q text, state text);
GRANT SELECT ON writes TO og_t36_writer;
INSERT INTO writes VALUES
  ('SET from a hop',        $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) SET p.w1 = (m IS NOT NULL) RETURN count(*) AS n$$, 'w1'),
  ('SET, labelled end',     $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P) SET p.w2 = coalesce(m.name, 'none') RETURN p.name AS p, m.name AS m$$, NULL),
  ('SET on the optional side', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE m.x = 1 SET m.w3 = true RETURN p.name AS p, m.name AS m$$, 'w3'),
  ('SET, WHERE on the outer', $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m) WHERE p.x = 1 SET p.w4 = (m IS NULL) RETURN p.name AS p, m.name AS m$$, 'w4'),
  ('SET, bound only',       $$MATCH (p:P) OPTIONAL MATCH (p) WHERE p.x = 1 SET p.w5 = 5 RETURN count(*) AS n$$, 'w5'),
  ('SET, two hops',         $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m)-[:K]->(q:R) SET p.w6 = (q IS NOT NULL) RETURN p.name AS p, q.name AS q$$, 'w6'),
  ('SET, var length',       $$MATCH (p:P) OPTIONAL MATCH (p)-[:K*1..3]->(m:R) SET p.w7 = (m IS NULL) RETURN DISTINCT p.name AS p, m.name AS m$$, 'w7'),
  ('SET after WITH',        $$MATCH (p:P) OPTIONAL MATCH (p)-[:K]->(m:P) WITH p, m ORDER BY p.name SET p.w8 = (m IS NULL) RETURN p.name AS p, m.name AS m$$, 'w8'),
  ('after UNWIND',          $$UNWIND ['a', 'z', 'y'] AS nm MATCH (p:P {name: nm}) OPTIONAL MATCH (p)-[:K]->(m:P) SET p.w9 = (m IS NULL) RETURN p.name AS p, m.name AS m$$, 'w9'),
  ('DELETE of a null',      $$MATCH (p:P {name: 'y'}) OPTIONAL MATCH (p)-[r:K]->(m) DELETE r RETURN p.name AS p, r IS NULL AS rn$$, NULL),
  ('leading OPTIONAL',      $$OPTIONAL MATCH (p:P {name: 'z'})-[:K]->(m) SET p.w10 = 10 RETURN p.name AS p, m.name AS m$$, 'w10');

-- run_write(g, label) runs a case and returns its rows
CREATE FUNCTION pg_temp.state(g text, prop text) RETURNS text LANGUAGE sql AS $f$
  SELECT pg_temp.rows(g, format('MATCH (n) WHERE n.%s IS NOT NULL RETURN n.name AS n, n.%s AS v', prop, prop))
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.state(text, text) TO og_t36_writer;
CREATE TEMP TABLE got (who text, label text, g text, res text, st text);
GRANT ALL ON got TO og_t36_writer;
INSERT INTO got SELECT 'owner', label, g, pg_temp.rows(g, q), NULL FROM writes, unnest(ARRAY['ho', 'full']) g;
UPDATE got SET st = pg_temp.state(got.g, w.state) FROM writes w WHERE w.label = got.label AND w.state IS NOT NULL;
SET ROLE og_t36_writer;
INSERT INTO got SELECT 'reader', label, g, pg_temp.rows(g, q), NULL FROM writes, unnest(ARRAY['h', 'vis']) g;
UPDATE got SET st = pg_temp.state(got.g, w.state) FROM writes w
 WHERE w.label = got.label AND w.state IS NOT NULL AND got.who = 'reader';
RESET ROLE;
SELECT pg_temp.expect('owner ' || a.label, a.res, b.res), pg_temp.expect('owner state ' || a.label, a.st, b.st)
  FROM got a JOIN got b USING (label) WHERE a.g = 'ho' AND b.g = 'full';
SELECT pg_temp.expect('reader ' || a.label, a.res, b.res), pg_temp.expect('reader state ' || a.label, a.st, b.st)
  FROM got a JOIN got b USING (label) WHERE a.g = 'h' AND b.g = 'vis';

-- Pinned: every P is written, also those without a match.
SELECT pg_temp.expect('owner SET from a hop: rows', res, '{"n": 16}') FROM got WHERE g = 'full' AND label = 'SET from a hop';
SELECT pg_temp.expect('owner SET from a hop: state', st,
       '{"n": "a", "v": true} | {"n": "b", "v": true} | {"n": "c", "v": true} | {"n": "h1", "v": true} | '
       '{"n": "h2", "v": true} | {"n": "y", "v": false} | {"n": "z", "v": true}')
  FROM got WHERE g = 'full' AND label = 'SET from a hop';
SELECT pg_temp.expect('reader SET from a hop: rows', res, '{"n": 8}') FROM got WHERE g = 'h' AND label = 'SET from a hop';
SELECT pg_temp.expect('reader SET from a hop: state', st,
       '{"n": "a", "v": true} | {"n": "b", "v": false} | {"n": "c", "v": true} | {"n": "y", "v": false} | {"n": "z", "v": false}')
  FROM got WHERE g = 'h' AND label = 'SET from a hop';
SELECT pg_temp.expect('reader SET, bound only', res, '{"n": 5}') FROM got WHERE g = 'h' AND label = 'SET, bound only';
SELECT pg_temp.expect('reader leading OPTIONAL: one null row', res, '{"m": null, "p": null}') FROM got WHERE g = 'h' AND label = 'leading OPTIONAL';
-- The hidden nodes of h kept nothing the reader wrote.
SELECT pg_temp.expect('hidden nodes untouched: ' || w.state,
       pg_temp.rows('h', format($$MATCH (n) WHERE n.name STARTS WITH 'h' AND n.%s IS NOT NULL RETURN n.name AS n$$, w.state)), '')
  FROM writes w WHERE w.state IS NOT NULL;

\echo '=== a null from OPTIONAL MATCH is no endpoint to create or merge ==='
CREATE FUNCTION pg_temp.fails(g text, q text, pattern text) RETURNS void LANGUAGE plpgsql AS $f$
DECLARE msg text;
BEGIN
  BEGIN
    PERFORM og_cypher(g, q);
  EXCEPTION WHEN others THEN
    msg := SQLERRM;
  END;
  IF msg IS NULL OR msg NOT LIKE pattern THEN
    RAISE EXCEPTION '[%]: expected an error like "%", got %', q, pattern, coalesce('"' || msg || '"', 'none');
  END IF;
END
$f$;
SELECT pg_temp.fails('full', $$MATCH (p:P {name: 'y'}) OPTIONAL MATCH (p)-[:K]->(m) CREATE (p)-[:N]->(m) RETURN 1$$, '%null%');
SELECT pg_temp.fails('full', $$MATCH (p:P {name: 'y'}) OPTIONAL MATCH (p)-[:K]->(m) MERGE (p)-[:N]->(m) RETURN 1$$, '%null%');
SELECT pg_temp.expect('nothing created',
       pg_temp.rows('full', 'MATCH (n) RETURN count(n) AS n'), '{"n": 11}');
-- With a match, both still write.
SELECT pg_temp.expect('CREATE with a match',
       pg_temp.rows('full', $$MATCH (p:P {name: 'b'}) OPTIONAL MATCH (p)-[:K]->(m) CREATE (p)-[:N]->(m) RETURN m.name AS m$$), '{"m": "h1"}');

\echo OG_TEST_END
