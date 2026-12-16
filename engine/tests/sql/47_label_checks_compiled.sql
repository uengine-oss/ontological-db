-- Label checks decided when the query is compiled, not per row (D43 / E44, 2026-12-14).
--
-- `n:Label` in WHERE, RETURN, CASE or after WITH compiled to
-- `og_is_subtype(type_id, label)` — a catalog query per row (about 50 µs:
-- 1 s for 20,000 rows). It is now `type_id = ANY('{type, subtypes…}')`, the
-- list read when the query is compiled. Likewise a node's `_type` name and a
-- labelled node's `labels(n)` are constants of a CASE on the type id (for a
-- hierarchy of up to 16 types) rather than `og_type_name` / `og_supertypes`
-- per row. And a node carried through WITH from a pattern of the same
-- statement is matched again without looking it up in `og_node` (D39's
-- lookup, 25–50% of an OPTIONAL re-match): its row was already decided by the
-- same policies, in the same statement.
--
-- The answers are those the engine gave before this change (md5 of the
-- ordered rows, owner and an RLS-limited reader); the compiled SQL is pinned;
-- a new subtype and a renamed type after the query was compiled and cached
-- are seen.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher('lb', q, p) AS r
$f$;

-- Whether the compiled SQL of q contains (must = true) or lacks s.
CREATE FUNCTION pg_temp.sql_has(q text, s text, must bool DEFAULT true) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE c text := og_cypher_sql('lb', q);
BEGIN
    IF (position(s IN c) > 0) IS DISTINCT FROM must THEN
        RAISE EXCEPTION 'compiled SQL of % % [%]:%', q,
            CASE WHEN must THEN 'lacks' ELSE 'has' END, s, c;
    END IF;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.rows(text, jsonb) TO PUBLIC;

SELECT og_create_graph('lb');
-- Animal > Dog > Puppy, Animal > Cat; Pet > Puppy (two parents); Car outside.
SELECT og_create_type('lb', 'Animal', 'entity');
SELECT og_create_type('lb', 'Pet', 'entity');
SELECT og_create_type('lb', 'Dog', 'entity', ARRAY['Animal']);
SELECT og_create_type('lb', 'Cat', 'entity', ARRAY['Animal']);
SELECT og_create_type('lb', 'Puppy', 'entity', ARRAY['Dog', 'Pet']);
SELECT og_create_type('lb', 'Car', 'entity');
SELECT og_cypher('lb', $$CREATE (a:Animal {name: 'a1', x: 1}), (d1:Dog {name: 'd1', x: 2}), (d2:Dog {name: 'hd2', x: 3}),
    (c1:Cat {name: 'c1', x: 4}), (p1:Puppy {name: 'p1', x: 5}), (p2:Puppy {name: 'hp2', x: 6}), (r:Car {name: 'r1', x: 7}),
    (a)-[:K]->(d1), (a)-[:K]->(d2), (a)-[:K]->(c1), (a)-[:K]->(r), (d1)-[:K]->(p1), (d1)-[:K]->(p2), (c1)-[:K]->(a),
    (r)-[:K]->(p1), (p1)-[:K]->(c1) RETURN 1$$);
-- A chain of 20 types (more than the 16 a compile lists): Z0 > Z1 > … > Z19, one node each.
DO $$ BEGIN
  PERFORM og_create_type('lb', 'Z0', 'entity');
  FOR i IN 1..19 LOOP PERFORM og_create_type('lb', 'Z' || i, 'entity', ARRAY['Z' || (i - 1)]); END LOOP;
  FOR i IN 0..19 LOOP PERFORM og_cypher('lb', format('CREATE (:Z%s {name: ''z%s'', x: %s}) RETURN 1', i, i, 100 + i)); END LOOP;
END $$;
-- Names starting with h are hidden from the reader (on Dog, so on Puppy too).
SELECT og_enable_rls('lb', 'Dog', $$p_name NOT LIKE 'h%'$$);
ANALYZE;
DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t47_reader') THEN CREATE ROLE og_t47_reader; END IF;
END $$;
SELECT og_grant('og_t47_reader', 'read', 'lb');

-- Every Animal, the hidden ones too, as a parameter (a map with an `_id` that
-- did not come from a pattern of the statement).
CREATE TEMP TABLE ps AS
  SELECT jsonb_build_object('ps', jsonb_agg(r->'n' ORDER BY r->'n'->>'name')) AS p
    FROM og_cypher('lb', 'MATCH (n:Animal) RETURN n') r;
GRANT SELECT ON ps TO og_t47_reader;

\echo '=== the same answers as before (owner, reader) ==='
CREATE TEMP TABLE cases (q text, owner text, reader text);
GRANT SELECT ON cases TO og_t47_reader;
INSERT INTO cases VALUES
  ($q$MATCH (n) WHERE n:Animal RETURN n.name AS n$q$, '0dae069494f1', '09c96a3d912a'),
  ($q$MATCH (n) WHERE n:Dog RETURN n.name AS n$q$, 'a455973b976d', 'c1d34f8654ff'),
  ($q$MATCH (n) WHERE n:Pet RETURN n.name AS n$q$, 'bb63beac8487', 'f018bab704d3'),
  ($q$MATCH (n) WHERE n:Dog OR n:Cat RETURN n.name AS n$q$, 'f8aef70becf9', '6e193931dd00'),
  ($q$MATCH (n) WHERE NOT n:Dog RETURN n.name AS n$q$, '5d283da5f712', '5d283da5f712'),
  -- D47: Dog and Pet are on different chains; Puppy is under both, so the
  -- puppies have both labels (this was empty) — the rows of n:Pet.
  ($q$MATCH (n) WHERE n:Dog:Pet RETURN n.name AS n$q$, 'bb63beac8487', 'f018bab704d3'),
  ($q$MATCH (n) WHERE n:Nope RETURN count(*) AS c$q$, 'ce90b8a9cfd9', 'ce90b8a9cfd9'),
  ($q$MATCH (n) WHERE n:Z5 RETURN n.name AS n$q$, '8116b06add3a', '8116b06add3a'),
  ($q$MATCH (n:Animal) WHERE n:Dog RETURN n.name AS n$q$, 'a455973b976d', 'c1d34f8654ff'),
  ($q$MATCH (n) RETURN n.name AS n, n:Dog AS d, n:Animal AS a$q$, 'a893cf22de90', 'e43369596a4a'),
  ($q$MATCH (n:Animal) RETURN n.name AS n, n:Dog AS d, n:Pet AS p$q$, '2457714c1791', '1d3ebbd53506'),
  ($q$MATCH (n) RETURN n.name AS n, CASE WHEN n:Dog THEN 'dog' WHEN n:Cat THEN 'cat' ELSE 'other' END AS k$q$, '68d786fd89db', '09ded1662542'),
  ($q$MATCH (a)-[:K]->(m) WHERE m:Dog RETURN a.name AS a, m.name AS m$q$, '956f913da3f4', '864f7d6a9a1f'),
  ($q$MATCH (a:Animal)-[:K]->(m) WHERE m:Animal AND NOT m:Cat RETURN a.name AS a, m.name AS m$q$, 'ac0d93653eb5', 'a51f24bc991c'),
  ($q$MATCH (a)-[:K]->(m) RETURN a.name AS a, m.name AS m, m:Puppy AS p$q$, 'b448b5e95246', '86e4bce86b42'),
  ($q$MATCH (a {name: 'a1'}) OPTIONAL MATCH (a)-[:K]->(m:Car)-[:K]->(x) RETURN a.name AS a, x.name AS x, x:Dog AS d$q$, '58cff2d0897e', '58cff2d0897e'),
  ($q$MATCH (a:Car) OPTIONAL MATCH (a)-[:K]->(m:Cat) RETURN m:Animal AS a, m IS NULL AS n$q$, 'c667d1cbb93b', 'c667d1cbb93b'),
  ($q$MATCH (n) WHERE (n)-[:K]->(:Dog) RETURN n.name AS n$q$, 'da2efe2f40e5', 'da2efe2f40e5'),
  ($q$MATCH (n) WHERE exists((n)-[:K]->()) AND n:Animal RETURN n.name AS n$q$, '0dae069494f1', '09c96a3d912a'),
  ($q$MATCH (n) WITH n WHERE n:Dog RETURN n.name AS n$q$, 'a455973b976d', 'c1d34f8654ff'),
  ($q$MATCH (n) WITH n RETURN n.name AS n, n:Puppy AS p, n:Z3 AS z$q$, 'af288f294b51', '79a0f6e1d81f'),
  ($q$MATCH (n:Animal) WITH n, n.x AS x WHERE n:Pet RETURN n.name AS n, x$q$, '05faa947ab15', 'd90db0249fe6'),
  ($q$UNWIND $ps AS p WITH p WHERE p:Dog RETURN p.name AS n$q$, 'a455973b976d', 'c1d34f8654ff'),
  ($q$MATCH (n) WHERE n:Z0 RETURN n.name AS n, n:Z10 AS t$q$, 'bf6afdd49885', 'bf6afdd49885'),
  ($q$MATCH (n:Animal) RETURN n.name AS n, labels(n) AS l$q$, '5d55a90b3338', 'aebd47ae3d08'),
  ($q$MATCH (n:Dog) RETURN labels(n) AS l, n.name AS n$q$, '8ca2a9331a09', 'fdf35b1164ca'),
  ($q$MATCH (n:Z0) RETURN labels(n) AS l, n.name AS n$q$, '50211e93e525', '50211e93e525'),
  ($q$MATCH (n:Animal) RETURN n AS n$q$, '198b46a757b7', '9b831e4d1de4'),
  -- D45: `n._type` of a labelled match is the type's name (it was null).
  ($q$MATCH (n:Animal) RETURN n {.*, t: n._type} AS n$q$, '0a6b526dbf97', '4a1f2df6bf42'),
  ($q$MATCH (n:Z0) RETURN n AS n$q$, '485bb78c9399', '485bb78c9399'),
  ($q$MATCH (n:Dog) WITH n RETURN n AS n$q$, '1f80a45cab5c', '7d225a18eb84'),
  ($q$MATCH (a:Animal)-[r:K]->(b) RETURN a.name AS a, type(r) AS t, r AS r$q$, '89e9bdcf0df3', 'f11a95a75171'),
  ($q$MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m:Dog) WHERE m.x >= 2 RETURN p.name AS p, m.name AS m$q$, 'd92a0ef8455a', '1e99e21348e7'),
  ($q$MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m) WHERE m:Dog RETURN p.name AS p, m.name AS m, p:Pet AS pp$q$, '992c2dfb27b9', '8d3d02d4f5fd'),
  ($q$MATCH (p) WITH p MATCH (p:Dog) RETURN p.name AS p$q$, '3eef788553c5', '91de24fa833f'),
  ($q$MATCH (p:Animal) WITH p WITH p MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m$q$, '9b909c338d34', '69b332750a66'),
  ($q$MATCH (p:Animal) OPTIONAL MATCH (p)-[:K]->(m:Car) WITH p, m MATCH (m)-[:K]->(x) RETURN p.name AS p, x.name AS x$q$, '25da06a2af63', '25da06a2af63'),
  ($q$MATCH (p:Animal) OPTIONAL MATCH (p)-[:K]->(m:Car) WITH p, m OPTIONAL MATCH (m)-[:K]->(x) RETURN p.name AS p, m.name AS m, x.name AS x$q$, 'bcb68ebb5bb1', '193d556d6ef9'),
  ($q$MATCH (p:Animal) WITH p, count(*) AS c MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m, c$q$, 'a8a58530ab8c', 'cd35bbc57b81'),
  ($q$MATCH (p:Animal) WITH collect(p) AS ps UNWIND ps AS p MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m$q$, '9b909c338d34', '69b332750a66'),
  ($q$MATCH (p:Dog) WITH p AS q MATCH (q)-[:K]->(m) RETURN q.name AS q, m.name AS m$q$, '3ad7cbd52713', 'a15e57a6fe09'),
  ($q$MATCH (p:Animal) WITH p WHERE p:Dog MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m$q$, '7f3006b32ced', '6d65462d3c31'),
  ($q$MATCH (n) WITH n RETURN n.name AS n, labels(n) AS l$q$, 'd218f7708008', '35c733757e26'),
  ($q$MATCH (n:Animal) WITH n WHERE 'Dog' IN labels(n) RETURN n.name AS n$q$, 'a455973b976d', 'c1d34f8654ff'),
  ($q$MATCH ()-[r]->(b:Dog) RETURN type(r) AS t, b.name AS b$q$, '7e1307274869', '713884ab829b'),
  ($q$UNWIND $ps AS p RETURN p.name AS n, labels(p) AS l$q$, '5d55a90b3338', '5d55a90b3338');
SELECT pg_temp.expect('owner ' || q, left(md5(pg_temp.rows(q, ps.p)), 12), owner) FROM cases, ps;
SET ROLE og_t47_reader;
SELECT pg_temp.expect('reader ' || q, left(md5(pg_temp.rows(q, ps.p)), 12), reader) FROM cases, ps;
RESET ROLE;

-- A few in the clear.
SELECT pg_temp.expect('owner WHERE n:Dog', pg_temp.rows('MATCH (n) WHERE n:Dog RETURN n.name AS n'),
       '{"n": "d1"} | {"n": "hd2"} | {"n": "hp2"} | {"n": "p1"}');
SELECT pg_temp.expect('null node, label', pg_temp.rows('MATCH (a:Car) OPTIONAL MATCH (a)-[:K]->(m:Cat) RETURN m:Animal AS a'),
       '{"a": null}');
SELECT pg_temp.expect('labels, two parents', pg_temp.rows('MATCH (n:Pet) RETURN labels(n) AS l, n.name AS n'),
       '{"l": ["Animal", "Pet", "Dog", "Puppy"], "n": "hp2"} | {"l": ["Animal", "Pet", "Dog", "Puppy"], "n": "p1"}');
SET ROLE og_t47_reader;
SELECT pg_temp.expect('reader WHERE n:Dog', pg_temp.rows('MATCH (n) WHERE n:Dog RETURN n.name AS n'),
       '{"n": "d1"} | {"n": "p1"}');
SELECT pg_temp.expect('reader OPTIONAL re-match', pg_temp.rows(
       'MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m) WHERE m:Dog RETURN p.name AS p, m.name AS m'),
       '{"m": "d1", "p": "a1"} | {"m": "p1", "p": "d1"} | {"m": null, "p": "c1"} | {"m": null, "p": "p1"}');
-- A parameter carrying a hidden node's `_id` is still looked up, and the
-- hidden node is neither labelled nor matched.
SELECT pg_temp.expect('reader parameter, label', pg_temp.rows('UNWIND $ps AS p WITH p WHERE p:Dog RETURN p.name AS n', ps.p),
       '{"n": "d1"} | {"n": "p1"}') FROM ps;
SELECT pg_temp.expect('reader parameter, re-match', pg_temp.rows('UNWIND $ps AS p MATCH (p) RETURN count(*) AS c', ps.p),
       '{"c": 4}') FROM ps;
RESET ROLE;

\echo '=== the compiled SQL: no catalog lookup per row ==='
SELECT pg_temp.sql_has(q, 'og_is_subtype', false) FROM unnest(ARRAY[
  'MATCH (n) WHERE n:Animal RETURN count(*)',
  'MATCH (n) WHERE n:Dog OR n:Cat RETURN count(*)',
  'MATCH (a)-[:K]->(m) WHERE m:Dog RETURN count(*)',
  'MATCH (n) RETURN n:Dog',
  'MATCH (n:Animal) RETURN CASE WHEN n:Dog THEN 1 ELSE 0 END',
  'MATCH (n) WITH n WHERE n:Dog RETURN count(*)',
  'UNWIND $ps AS p WITH p WHERE p:Dog RETURN count(*)',
  'MATCH (n) WHERE n:Z0 RETURN count(*)']) q;
SELECT pg_temp.sql_has('MATCH (a)-[:K]->(m) WHERE m:Dog RETURN count(*)', '= ANY(''{3,5}''::int4[])');
-- `_type` and labels() of a labelled node: constants, up to 16 types.
-- (`og_type_name` / `og_supertypes` stay as the CASE's ELSE, for a type id
-- not listed.)
SELECT pg_temp.sql_has(q, s) FROM (VALUES
  ('MATCH (n:Animal) RETURN n', 'WHEN 3 THEN ''Dog'' WHEN 4 THEN ''Cat'''),
  ('MATCH (n:Dog) WITH n RETURN count(n)', 'WHEN 5 THEN ''Puppy'''),
  ('MATCH (a:Animal)-[r:K]->(b) RETURN r', 'THEN ''K'''),
  ('MATCH (n:Animal) RETURN labels(n)', 'WHEN 5 THEN ''["Animal","Pet","Dog","Puppy"]''::jsonb'),
  -- (27 stored types: an array subscripted by the type id since D44, test 51)
  ('MATCH (n) WITH n RETURN labels(n)', '"[\"Animal\",\"Pet\",\"Dog\",\"Puppy\"]"'),
  ('MATCH ()-[r:K]->() RETURN type(r)', 'THEN ''K''')) v(q, s);
SELECT pg_temp.sql_has('MATCH (n:Z0) RETURN n', 'THEN ''Z0''', false);
-- A node carried through WITH from this statement's pattern: no og_node lookup.
SELECT pg_temp.sql_has(q, 'og_data.og_node _n ON _n.id = _k.id', false) FROM unnest(ARRAY[
  'MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m:Dog) WHERE m.x >= 2 RETURN count(*)',
  'MATCH (p) WITH p MATCH (p) WHERE p.x = 1 RETURN p.name',
  'MATCH (p:Animal) WITH p WITH p MATCH (p)-[:K]->(m) RETURN count(*)',
  'MATCH (p:Animal) WITH p MATCH (p:Dog) RETURN count(*)']) q;
SELECT pg_temp.sql_has('MATCH (n) WITH n WHERE n:Dog RETURN count(*)', 'og_data.og_node', false);
-- …but a parameter or an unwound list still is.
SELECT pg_temp.sql_has('UNWIND $ps AS p WITH p WHERE p:Dog RETURN count(*)', 'og_data.og_node _lp');
SELECT pg_temp.sql_has(q, 'og_data.og_node _n ON _n.id = _k.id') FROM unnest(ARRAY[
  'UNWIND $ps AS p MATCH (p) RETURN count(*)',
  'MATCH (p:Animal) WITH collect(p) AS ps UNWIND ps AS p MATCH (p)-[:K]->(m) RETURN count(*)']) q;

\echo '=== compiled and cached, then a new subtype and a renamed type ==='
CREATE TEMP TABLE before AS SELECT
  pg_temp.rows('MATCH (n) WHERE n:Dog RETURN count(*) AS c') AS a,
  pg_temp.rows('MATCH (n) RETURN n.name AS n, n:Dog AS d ORDER BY n LIMIT 0') AS b,
  pg_temp.rows('MATCH (n:Dog) RETURN n._type AS t, labels(n) AS l, n.name AS n') AS c,
  pg_temp.rows('MATCH (n:Dog) WITH n RETURN n AS n') AS d,
  pg_temp.rows('MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m) WHERE m:Dog RETURN count(m) AS c') AS e;
SELECT pg_temp.expect('cached count', a, '{"c": 4}') FROM before;
SELECT og_create_type('lb', 'Husky', 'entity', ARRAY['Dog']);
SELECT og_cypher('lb', $$MATCH (a:Animal {name: 'a1'}) CREATE (a)-[:K]->(:Husky {name: 'k1', x: 9}) RETURN 1$$);
SELECT pg_temp.expect('new subtype, WHERE', pg_temp.rows('MATCH (n) WHERE n:Dog RETURN count(*) AS c'), '{"c": 5}');
SELECT pg_temp.expect('new subtype, labels and _type',
       regexp_replace(pg_temp.rows($$MATCH (n:Dog) WHERE n.name = 'k1' RETURN n.name AS n, labels(n) AS l, n AS m$$), '"_id": [0-9]+', '"_id": N'),
       '{"l": ["Animal", "Dog", "Husky"], "m": {"x": 9, "_id": N, "name": "k1", "_type": "Husky"}, "n": "k1"}');
SELECT pg_temp.expect('new subtype, OPTIONAL re-match',
       pg_temp.rows('MATCH (p:Animal) WITH p OPTIONAL MATCH (p)-[:K]->(m) WHERE m:Dog RETURN count(m) AS c'), '{"c": 5}');
-- The write path answers `n:Label` too, by the hierarchy (two parents, and a
-- subtype made after earlier statements of this session asked).
SELECT pg_temp.expect('write path, subtype labels',
       pg_temp.rows($$MATCH (n) WHERE n.name IN ['a1', 'd1', 'p1', 'k1', 'r1'] SET n.seen = 1
                      RETURN n.name AS n, n:Animal AS a, n:Dog AS d, n:Pet AS p, n:Dog:Pet AS dp ORDER BY n$$),
       '{"a": false, "d": false, "n": "r1", "p": false, "dp": false} | '
       '{"a": true, "d": false, "n": "a1", "p": false, "dp": false} | {"a": true, "d": true, "n": "d1", "p": false, "dp": false} | '
       '{"a": true, "d": true, "n": "k1", "p": false, "dp": false} | {"a": true, "d": true, "n": "p1", "p": true, "dp": true}');
-- labels() on the write path lists the supertypes too, as the read path does
-- (it was the concrete type alone: p1 was ["Puppy"]).
SELECT pg_temp.expect('write path labels() = read path labels()',
       pg_temp.rows($$MATCH (n) WHERE n.name IN ['a1', 'd1', 'p1', 'k1', 'r1'] SET n.seen = 2
                      RETURN n.name AS n, labels(n) AS l ORDER BY n$$),
       pg_temp.rows($$MATCH (n) WHERE n.name IN ['a1', 'd1', 'p1', 'k1', 'r1'] RETURN n.name AS n, labels(n) AS l ORDER BY n$$));
SELECT pg_temp.expect('write path labels() of a subtype',
       pg_temp.rows($$MATCH (n {name: 'p1'}) SET n.seen = 3 RETURN size(labels(n)) AS c$$), '{"c": 4}');
SELECT og_cypher('lb', $$MATCH (n) WHERE n.seen IS NOT NULL REMOVE n.seen$$);
SELECT og_create_type('lb', 'Malamute', 'entity', ARRAY['Husky']);
SELECT pg_temp.expect('write path, subtype made between statements',
       pg_temp.rows($$CREATE (m:Malamute {name: 'm1'}) RETURN m:Dog AS d, m:Husky AS h, m:Cat AS c$$),
       '{"c": false, "d": true, "h": true}');
SELECT og_cypher('lb', $$MATCH (m:Malamute) DETACH DELETE m$$);
SELECT og_cypher('lb', 'MATCH (n:Puppy) REMOVE n:Puppy SET n:Pup RETURN count(*)');
SELECT pg_temp.expect('renamed type, _type and labels',
       regexp_replace(pg_temp.rows($$MATCH (n:Dog) WHERE n.name = 'p1' RETURN labels(n) AS l, n AS m$$), '"_id": [0-9]+', '"_id": N'),
       '{"l": ["Animal", "Pet", "Dog", "Pup"], "m": {"x": 5, "_id": N, "name": "p1", "_type": "Pup"}}');
SELECT pg_temp.expect('renamed type, after WITH',
       regexp_replace(pg_temp.rows($$MATCH (n:Dog) WITH n WHERE n.name = 'p1' RETURN n._type AS t, n AS m$$), '"_id": [0-9]+', '"_id": N'),
       '{"m": {"x": 5, "_id": N, "name": "p1", "_type": "Pup"}, "t": "Pup"}');
SELECT pg_temp.expect('renamed type, label', pg_temp.rows('MATCH (n) WHERE n:Pup RETURN count(*) AS c'), '{"c": 2}');
-- A new parent for an existing type (schema evolution) moves the labels too.
SELECT pg_temp.expect('before add_parent', pg_temp.rows('MATCH (n) WHERE n:Animal RETURN count(*) AS c'), '{"c": 7}');
SELECT pg_temp.expect('before add_parent, WITH',
       pg_temp.rows('MATCH (n) WITH n WHERE n:Animal RETURN count(*) AS c'), '{"c": 7}');
SELECT og_schema_apply('lb', '{"kind":"add_parent","type":"Car","parent":"Animal"}') IS NOT NULL AS applied;
SELECT pg_temp.expect('after add_parent', pg_temp.rows('MATCH (n) WHERE n:Animal RETURN count(*) AS c'), '{"c": 8}');
SELECT pg_temp.expect('after add_parent, WITH',
       pg_temp.rows('MATCH (n) WITH n WHERE n:Animal RETURN count(*) AS c'), '{"c": 8}');
SELECT pg_temp.expect('after add_parent, labels',
       pg_temp.rows('MATCH (n:Animal) WHERE n.name = ''r1'' RETURN labels(n) AS l, n:Animal AS a'),
       '{"a": true, "l": ["Animal", "Car"]}');

\echo OG_TEST_END
