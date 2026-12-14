-- A write is visible to the rest of its statement (D36 / E34, 2026-12-14).
--
-- Write clauses run over bindings read before the first write, one row at a
-- time, and RETURN evaluates against those bindings. `SET n.x = …` updated
-- the binding, but `SET n += {…}` and `SET n = {…}` did not, so
-- `SET n += {a: 1} RETURN n.a` was null although the write happened; a
-- second variable naming the same node, and every later row of an UNWIND,
-- saw the node as it was before the statement. `SET n = {…}` did not even
-- replace in storage (it merged), and the write-clause evaluator had no
-- properties(), computed `n.c + 1` as a float (promoting an int8 column to
-- float8) and `null + 1` as the string "1".
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('s');
SELECT og_cypher('s', $$CREATE (a:P {p_id: 1, x: 7}), (b:P {p_id: 2, x: 8}), (c:P {p_id: 3, x: 9}),
    (a)-[:K {w: 1}]->(b), (b)-[:K {w: 2}]->(c) RETURN 1$$);
SELECT og_add_property('s', 'P', 'cnt', 'int');

-- the rows of a write, in order, as one string
CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY o), '')
    FROM og_cypher('s', q, p) WITH ORDINALITY AS t(r, o)
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

\echo '=== SET n += {…} then RETURN ==='
SELECT pg_temp.expect('+= new property',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {a: 1} RETURN n.a AS a'), '{"a": 1}');
SELECT pg_temp.expect('+= existing property',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {x: 70} RETURN n.x AS x'), '{"x": 70}');
SELECT pg_temp.expect('+= then RETURN n',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {d: 4} RETURN n.d AS d, n.p_id AS p'), '{"d": 4, "p": 1}');
SELECT pg_temp.expect('+= then properties(n)',
       pg_temp.rows('MATCH (n:P {p_id: 2}) SET n += {e: 5} RETURN properties(n) AS p'), '{"p": {"e": 5, "x": 8, "p_id": 2}}');
SELECT pg_temp.expect('+= then WITH',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {f: 6} WITH n RETURN n.f AS f'), '{"f": 6}');
SELECT pg_temp.expect('WITH then +=',
       pg_temp.rows('MATCH (n:P {p_id: 1}) WITH n SET n += {g: 7} RETURN n.g AS g'), '{"g": 7}');
SELECT pg_temp.expect('+= then a later item',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {h: 1}, n.h2 = n.h + 1 RETURN n.h2 AS h2'), '{"h2": 2}');
SELECT pg_temp.expect('+= then a later SET clause',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {i: 1} SET n.i2 = n.i + 1 RETURN n.i2 AS i2'), '{"i2": 2}');
SELECT pg_temp.expect('+= $map',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += $m RETURN n.j AS j', '{"m": {"j": "jj"}}'), '{"j": "jj"}');
SELECT pg_temp.expect('+= null value removes',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n += {j: null} RETURN n.j AS j, properties(n).j AS pj'), '{"j": null, "pj": null}');

\echo '=== SET n.x, REMOVE, SET n = {…} ==='
SELECT pg_temp.expect('SET new property',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n.b = 2 RETURN n.b AS b'), '{"b": 2}');
SELECT pg_temp.expect('SET existing property',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n.x = 71 RETURN n.x AS x'), '{"x": 71}');
SELECT pg_temp.expect('REMOVE',
       pg_temp.rows('MATCH (n:P {p_id: 1}) REMOVE n.b RETURN n.b AS b, keys(properties(n)) AS k'),
       -- keys() lists them in the order the read path does, shorter first (D38).
       '{"b": null, "k": ["a", "d", "f", "g", "h", "i", "x", "h2", "i2", "p_id"]}');
SELECT pg_temp.expect('SET n = {…} replaces',
       pg_temp.rows('MATCH (n:P {p_id: 3}) SET n = {p_id: 3, c: 3} RETURN n.c AS c, n.x AS x, properties(n) AS p'),
       '{"c": 3, "p": {"c": 3, "p_id": 3}, "x": null}');
SELECT pg_temp.expect('SET n = {…} replaced in storage too',
       pg_temp.rows('MATCH (n:P {p_id: 3}) RETURN properties(n) AS p'), '{"p": {"c": 3, "p_id": 3}}');
SELECT pg_temp.expect('SET n = {…} after an item on the same node',
       pg_temp.rows('MATCH (n:P {p_id: 3}) SET n.z = 1, n = {p_id: 3} RETURN properties(n) AS p'), '{"p": {"p_id": 3}}');
SELECT pg_temp.expect('… and in storage',
       pg_temp.rows('MATCH (n:P {p_id: 3}) RETURN properties(n) AS p'), '{"p": {"p_id": 3}}');
SELECT pg_temp.expect('SET b = a copies the properties',
       pg_temp.rows('MATCH (a:P {p_id: 2}), (b:P {p_id: 3}) SET b = a SET b.p_id = 3 RETURN properties(b) AS p'),
       '{"p": {"e": 5, "x": 8, "p_id": 3}}');
SELECT pg_temp.expect('SET existing label, labels(n)',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n:P RETURN labels(n) AS l'), '{"l": ["P"]}');

\echo '=== relationships ==='
SELECT pg_temp.expect('rel +=',
       pg_temp.rows('MATCH (:P {p_id: 1})-[r:K]->() SET r += {v: 9} RETURN r.v AS v, r.w AS w'), '{"v": 9, "w": 1}');
SELECT pg_temp.expect('rel SET',
       pg_temp.rows('MATCH (:P {p_id: 1})-[r:K]->() SET r.u = 10 RETURN r.u AS u'), '{"u": 10}');
SELECT pg_temp.expect('rel =',
       pg_temp.rows('MATCH (:P {p_id: 2})-[r:K]->() SET r = {t: 11} RETURN r.t AS t, r.w AS w, properties(r) AS p'),
       '{"p": {"t": 11}, "t": 11, "w": null}');
SELECT pg_temp.expect('rel = in storage',
       pg_temp.rows('MATCH (:P {p_id: 2})-[r:K]->() RETURN r.t AS t, r.w AS w'), '{"t": 11, "w": null}');

\echo '=== CREATE, MERGE ==='
SELECT pg_temp.expect('CREATE then SET',
       pg_temp.rows('CREATE (n:P {p_id: 4}) SET n.b = 2 RETURN n.b AS b, n.p_id AS p'), '{"b": 2, "p": 4}');
SELECT pg_temp.expect('CREATE then SET +=',
       pg_temp.rows('CREATE (n:P {p_id: 5}) SET n += {g: 7} RETURN properties(n) AS p'), '{"p": {"g": 7, "p_id": 5}}');
SELECT pg_temp.expect('MERGE ON MATCH SET +=',
       pg_temp.rows('MERGE (n:P {p_id: 1}) ON MATCH SET n += {k: 8} RETURN n.k AS k'), '{"k": 8}');
SELECT pg_temp.expect('MERGE ON MATCH SET',
       pg_temp.rows('MERGE (n:P {p_id: 1}) ON MATCH SET n.k2 = 9 RETURN n.k2 AS k2'), '{"k2": 9}');
SELECT pg_temp.expect('MERGE ON CREATE SET +=',
       pg_temp.rows('MERGE (n:P {p_id: 6}) ON CREATE SET n += {l: 10} RETURN n.l AS l'), '{"l": 10}');

\echo '=== several rows, several names ==='
-- Each row sees the writes of the rows before it.
SELECT pg_temp.expect('UNWIND accumulates',
       pg_temp.rows('UNWIND [1, 2, 3] AS i MATCH (n:P {p_id: 2}) SET n.cnt = coalesce(n.cnt, 0) + i RETURN n.cnt AS c'),
       '{"c": 1} | {"c": 3} | {"c": 6}');
SELECT pg_temp.expect('… stored', pg_temp.rows('MATCH (n:P {p_id: 2}) RETURN n.cnt AS c'), '{"c": 6}');
SELECT pg_temp.expect('UNWIND +=',
       pg_temp.rows('UNWIND [1, 2, 3] AS i MATCH (n:P {p_id: 2}) SET n += {m: i} RETURN n.m AS m'),
       '{"m": 1} | {"m": 2} | {"m": 3}');
SELECT pg_temp.expect('UNWIND reads the value a row before wrote',
       pg_temp.rows($$UNWIND ['a', 'b', 'c'] AS s MATCH (n:P {p_id: 2}) SET n.trail = coalesce(n.trail, '') + s RETURN n.trail AS t$$),
       '{"t": "a"} | {"t": "ab"} | {"t": "abc"}');
SELECT pg_temp.expect('two names for one node',
       pg_temp.rows('MATCH (a:P {p_id: 1}), (b:P {p_id: 1}) SET a.o = 1 RETURN b.o AS o'), '{"o": 1}');
SELECT pg_temp.expect('two names, += on one',
       pg_temp.rows('MATCH (a:P {p_id: 1}), (b:P {p_id: 1}) SET a += {o2: 2} RETURN b.o2 AS o'), '{"o": 2}');
SELECT pg_temp.expect('a node reached from two rows',
       pg_temp.rows('MATCH (a:P), (b:P {p_id: 3}) WHERE a.p_id IN [1, 2] WITH a, b ORDER BY a.p_id SET b.seen = coalesce(b.seen, 0) + 1 RETURN a.p_id AS a, b.seen AS s'),
       '{"a": 1, "s": 1} | {"a": 2, "s": 2}');
SELECT pg_temp.expect('the end of one row is the start of the next',
       pg_temp.rows('MATCH (a:P)-[:K]->(b:P) WHERE a.p_id IN [1, 2] WITH a, b ORDER BY a.p_id SET b.q = a.p_id, a.q2 = coalesce(a.q, 0) RETURN a.p_id AS a, a.q2 AS q2'),
       '{"a": 1, "q2": 0} | {"a": 2, "q2": 1}');

\echo '=== arithmetic in write clauses ==='
SELECT pg_temp.expect('integer + integer is an integer',
       pg_temp.rows('MATCH (n:P {p_id: 2}) SET n.cnt = n.cnt + 1 RETURN n.cnt AS c, n.cnt / 4 AS d, n.cnt % 4 AS m, -n.cnt AS neg'),
       '{"c": 7, "d": 1, "m": 3, "neg": -7}');
SELECT pg_temp.expect('the declared int column keeps its type',
       (SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id('s', 'P') AND name = 'cnt'), 'int4');
SELECT pg_temp.expect('a column a write created from an integer',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n.r = 1 SET n.r = n.r * 2 RETURN n.r AS r'), '{"r": 2}');
SELECT pg_temp.expect('… stays int8',
       (SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id('s', 'P') AND name = 'r'), 'int8');
SELECT pg_temp.expect('float arithmetic stays float',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n.fl = 1.5 + 1 RETURN n.fl AS f, 7 / 2.0 AS d'), '{"d": 3.5, "f": 2.5}');
SELECT pg_temp.expect('null + 1 is null',
       pg_temp.rows('MATCH (n:P {p_id: 1}) SET n.nn = n.missing + 1 RETURN n.nn AS nn'), '{"nn": null}');

\echo '=== renaming a label ==='
SELECT og_cypher('s', 'CREATE (:Old {k: 1})');
SELECT pg_temp.expect('labels(n) after a rename',
       pg_temp.rows('MATCH (n:Old) REMOVE n:Old SET n:New RETURN labels(n) AS l, n.k AS k'), '{"k": 1, "l": ["New"]}');

SELECT 'integrity problems: ' || count(*) FROM og_check_integrity();
SELECT pg_temp.expect('integrity', (SELECT count(*)::text FROM og_check_integrity()), '0');

\echo OG_TEST_END
