-- Unlabelled node patterns read the graph's type tables as one UNION ALL (D19).
--
-- `MATCH (n) RETURN n` used to scan og_node and call og_node_json(id) per row:
-- a PL/pgSQL function running a dynamic statement each time, about 75µs a row
-- (20,000 nodes: 1.5 s). Each branch of the union now projects what the query
-- reads — a property, or the whole node built in the branch.
--
-- og_node_json is still here and still answers the old way, so it is the
-- reference: every query below must return exactly what the old plan built
-- from it, on a graph with types of different shapes, __ext properties, a
-- subtype, a json property holding nulls of its own, a temporal type, an RLS
-- type (as owner and as an ordinary role) and a mapped type.
\set ON_ERROR_STOP on
\pset pager off

CREATE FUNCTION pg_temp.rows(q text, params jsonb DEFAULT '{}') RETURNS text[] LANGUAGE sql AS $$
    SELECT COALESCE(array_agg(r::text ORDER BY r::text), '{}') FROM og_cypher('u', q, params) r
$$;
CREATE FUNCTION pg_temp.ref(q text) RETURNS text[] LANGUAGE plpgsql AS $$
DECLARE out text[];
BEGIN
    EXECUTE format('SELECT COALESCE(array_agg(r::text ORDER BY r::text), ''{}'') FROM (%s) x(r)', q) INTO out;
    RETURN out;
END $$;
CREATE FUNCTION pg_temp.same(label text, got text[], want text[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    -- Both sides as sorted sets of rows: the order of an unordered result is
    -- not part of the answer.
    want := ARRAY(SELECT x FROM unnest(want) x ORDER BY x);
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got %, want %', label, got, want;
    END IF;
END $$;
-- The old plan's node set: og_node rows of this graph, through og_node_json.
CREATE FUNCTION pg_temp.old_nodes() RETURNS TABLE (id int8, j jsonb) LANGUAGE sql AS $$
    SELECT n.id, og_node_json(n.id) FROM og_data.og_node n
      JOIN og_catalog.type t ON t.type_id = n.type_id
     WHERE t.graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'u')
$$;

SELECT og_create_graph('u');
SELECT og_create_type('u', 'Vehicle', 'entity', '{}', true);
SELECT og_add_property('u', 'Vehicle', 'model', 'string');
SELECT og_create_type('u', 'Car', 'entity', ARRAY['Vehicle']);
SELECT og_add_property('u', 'Car', 'seats', 'int');
SELECT og_create_type('u', 'Person', 'entity');
SELECT og_add_property('u', 'Person', 'name', 'string');
SELECT og_add_property('u', 'Person', 'age', 'int');
SELECT og_add_property('u', 'Person', 'doc', 'json');
SELECT og_create_type('u', 'Hist', 'entity');
SELECT og_add_property('u', 'Hist', 'name', 'string');
SELECT og_enable_temporal('u', 'Hist');
SELECT og_create_type('u', 'Secret', 'entity');
SELECT og_add_property('u', 'Secret', 'name', 'string');
SELECT og_add_property('u', 'Secret', 'lvl', 'int');
SELECT og_create_type('u', 'K', 'relation');
SELECT og_cypher('u', $$CREATE (:Car {model:'m1', seats:4}), (:Car {model:'m2'}),
    (:Person {name:'ann', age:30, doc:{a:null, b:[1,null]}}), (:Person {name:'bob'}), (:Person {age:7}),
    (:Hist {name:'h1'}), (:Secret {name:'s1', lvl:1}), (:Secret {name:'s2', lvl:2}) RETURN 1$$);
-- Overflow properties: keys outside the declared columns, and one that
-- shadows a declared column (__ext wins in og_node_json).
UPDATE og_data.n_3 SET __ext = '{"nick":"b", "tags":[1,2], "name":"ann-ext"}' WHERE p_name = 'ann';
UPDATE og_data.n_3 SET __ext = '{"nick":null}' WHERE p_name = 'bob';
SELECT og_cypher('u', $$MATCH (a:Person {name:'ann'}), (b:Person {name:'bob'}), (c:Car {model:'m1'}), (s:Secret {name:'s2'})
    CREATE (a)-[:K]->(b), (a)-[:K]->(c), (b)-[:K]->(s), (s)-[:K]->(c) RETURN 1$$);
-- A mapped type: a view over a plain table. It registers no node ids, so an
-- unlabelled pattern never matched it, and still does not.
CREATE TABLE src27 (k int, label text);
INSERT INTO src27 VALUES (1, 'x');
SELECT og_create_type('u', 'Mapped', 'entity');
SELECT og_add_property('u', 'Mapped', 'label', 'string');
SELECT og_map_table('u', 'src27', 'Mapped', 'k', '{"label":"label"}');

\echo '=== the compiled SQL no longer calls og_node_json per row ==='
DO $$ BEGIN
    IF og_cypher_sql('u', 'MATCH (n) RETURN n, n.name') LIKE '%og_node_json%' THEN
        RAISE EXCEPTION 'MATCH (n) still compiles to og_node_json: %', og_cypher_sql('u', 'MATCH (n) RETURN n, n.name');
    END IF;
    IF og_cypher_sql('u', 'MATCH (n) RETURN count(n)') LIKE '%og_j%' THEN
        RAISE EXCEPTION 'count(n) builds node json: %', og_cypher_sql('u', 'MATCH (n) RETURN count(n)');
    END IF;
END $$;

\echo '=== same answers as og_node_json, as the owner ==='
SELECT pg_temp.same('RETURN n', pg_temp.rows('MATCH (n) RETURN n'),
       pg_temp.ref($q$SELECT jsonb_build_object('n', j) FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('properties', pg_temp.rows('MATCH (n) RETURN n.name, n.age, n.doc, n.nick, n.tags, n.model, n.nothing, n._type'),
       pg_temp.ref($q$SELECT jsonb_build_object('n.name', j->'name', 'n.age', j->'age', 'n.doc', j->'doc', 'n.nick', j->'nick',
                    'n.tags', j->'tags', 'n.model', j->'model', 'n.nothing', j->'nothing', 'n._type', j->'_type') FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('id/labels', pg_temp.rows('MATCH (n) RETURN id(n) AS i, labels(n) AS l'),
       pg_temp.ref($q$SELECT jsonb_build_object('i', id, 'l', to_jsonb(ARRAY(SELECT og_type_name(t) FROM unnest(og_supertypes(og_id_type(id))) t))) FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('count', pg_temp.rows('MATCH (n) RETURN count(n) AS c, count(*) AS s, count(DISTINCT n) AS d'),
       pg_temp.ref($q$SELECT jsonb_build_object('c', count(*), 's', count(*), 'd', count(*)) FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('map projection', pg_temp.rows('MATCH (n) WHERE n:Vehicle RETURN n {.*} AS m'),
       pg_temp.ref($q$SELECT jsonb_build_object('m', j - '_id' - '_type') FROM pg_temp.old_nodes() WHERE j->>'_type' = 'Car'$q$));
SELECT pg_temp.same('properties()', pg_temp.rows('MATCH (n) RETURN properties(n) AS p'),
       pg_temp.ref($q$SELECT jsonb_build_object('p', j - '_id' - '_type') FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('WHERE + parameter', pg_temp.rows('MATCH (n) WHERE n.name = $x RETURN n.age AS a', '{"x":"bob"}'),
       ARRAY['{"a": null}']);
SELECT pg_temp.same('ext shadows the column', pg_temp.rows($q$MATCH (n {name:'ann-ext'}) RETURN n.age AS a$q$),
       ARRAY['{"a": 30}']);
SELECT pg_temp.same('ORDER BY / LIMIT', pg_temp.rows('MATCH (n) WHERE n.name IS NOT NULL RETURN n.name AS x ORDER BY x DESC LIMIT 2'),
       ARRAY['{"x": "s1"}', '{"x": "s2"}']);
SELECT pg_temp.same('hop from an unlabelled node', pg_temp.rows('MATCH (n)-[:K]->(m) RETURN n, m'),
       pg_temp.ref($q$SELECT jsonb_build_object('n', og_node_json(e.src), 'm', og_node_json(e.dst)) FROM og_data.og_edge e
                      JOIN og_catalog.type t ON t.type_id = e.type_id AND t.name = 'K'$q$));
SELECT pg_temp.same('OPTIONAL MATCH keeps null rows', pg_temp.rows('MATCH (p:Person) OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, m.name AS m, m IS NULL AS miss'),
       ARRAY['{"m": "bob", "p": "ann", "miss": false}', '{"m": "s2", "p": "bob", "miss": false}',
             '{"m": null, "p": "ann", "miss": false}', '{"m": null, "p": null, "miss": true}']);
SELECT pg_temp.same('n:Label in WHERE', pg_temp.rows('MATCH (n) WHERE n:Person OR n:Hist RETURN count(n) AS c'), ARRAY['{"c": 4}']);
SELECT pg_temp.same('UNION', pg_temp.rows('MATCH (n:Car) RETURN n.model AS x UNION MATCH (n) WHERE n:Hist RETURN n.name AS x'),
       ARRAY['{"x": "h1"}', '{"x": "m1"}', '{"x": "m2"}']);
SELECT pg_temp.same('WITH', pg_temp.rows('MATCH (n) WITH n.name AS x WHERE x IS NOT NULL RETURN count(x) AS c'), ARRAY['{"c": 5}']);
SELECT pg_temp.same('EXISTS pattern', pg_temp.rows('MATCH (p:Person) WHERE (p)-[:K]->({name: "s2"}) RETURN p.name AS p'),
       ARRAY['{"p": "bob"}']);

\echo '=== og.max_rows ==='
SET og.max_rows = 3;
SELECT pg_temp.same('max_rows', ARRAY[(SELECT count(*) FROM og_cypher('u', 'MATCH (n) RETURN n'))::text], ARRAY['3']);
RESET og.max_rows;

\echo '=== RLS: hidden rows are not returned, not counted, not null rows ==='
DROP ROLE IF EXISTS og_t27_reader;
CREATE ROLE og_t27_reader;
SELECT og_grant('og_t27_reader', 'read', 'u');
SELECT og_enable_rls('u', 'Secret', $$p_lvl <> 2$$);
GRANT SELECT ON src27 TO og_t27_reader;
SELECT pg_temp.same('owner bypasses RLS', pg_temp.rows('MATCH (n) RETURN count(n) AS c'), ARRAY['{"c": 8}']);
SET ROLE og_t27_reader;
SELECT pg_temp.same('reader RETURN n', pg_temp.rows('MATCH (n) RETURN n'),
       pg_temp.ref($q$SELECT jsonb_build_object('n', j) FROM pg_temp.old_nodes()$q$));
SELECT pg_temp.same('reader count', pg_temp.rows('MATCH (n) RETURN count(n) AS c, count(*) AS s'), ARRAY['{"c": 7, "s": 7}']);
SELECT pg_temp.same('reader property', pg_temp.rows('MATCH (n) WHERE n.lvl IS NOT NULL RETURN n.name AS x'), ARRAY['{"x": "s1"}']);
SELECT pg_temp.same('reader hop', pg_temp.rows('MATCH (n)-[:K]->(m) RETURN n.name AS a, m.name AS b'),
       ARRAY['{"a": "ann-ext", "b": null}', '{"a": "ann-ext", "b": "bob"}']);
RESET ROLE;

\echo '=== temporal: a point-in-time read still refuses an unlabelled pattern ==='
DO $$ BEGIN
    SET LOCAL og.valid_at = '2020-01-01';
    BEGIN
        PERFORM og_cypher('u', 'MATCH (n) RETURN n');
        RAISE EXCEPTION 'expected OG_TEMPORAL_UNSUPPORTED';
    EXCEPTION WHEN feature_not_supported THEN NULL;
    END;
END $$;

\echo '=== schema changes reach the compiled union ==='
SELECT pg_temp.same('before promotion', pg_temp.rows($q$MATCH (n) WHERE n.color IS NOT NULL RETURN n.color AS c$q$), '{}');
SELECT og_cypher('u', $$CREATE (:Car {model:'m3', color:'red'}) RETURN 1$$);
SELECT pg_temp.same('after promotion', pg_temp.rows($q$MATCH (n) WHERE n.color IS NOT NULL RETURN n.color AS c$q$), ARRAY['{"c": "red"}']);
SELECT og_create_type('u', 'Late', 'entity');
SELECT og_cypher('u', $$CREATE (:Late {name:'late'}) RETURN 1$$);
SELECT pg_temp.same('new type', pg_temp.rows($q$MATCH (n {name:'late'}) RETURN labels(n) AS l$q$), ARRAY['{"l": ["Late"]}']);
-- A type created and queried in a transaction that rolls back must not leave
-- a cached plan naming its dropped table.
BEGIN;
SELECT og_create_type('u', 'Gone', 'entity');
SELECT og_cypher('u', $$CREATE (:Gone {name:'g'}) RETURN 1$$);
SELECT pg_temp.same('inside', pg_temp.rows('MATCH (n) RETURN count(n) AS c'), ARRAY['{"c": 11}']);
ROLLBACK;
SELECT pg_temp.same('after rollback', pg_temp.rows('MATCH (n) RETURN count(n) AS c'), ARRAY['{"c": 10}']);
SELECT og_drop_type('u', 'Late', cascade => true);
SELECT pg_temp.same('dropped type', pg_temp.rows('MATCH (n) RETURN count(n) AS c'), ARRAY['{"c": 9}']);

\echo '=== two paths: per id when pinned or anchored, the union when scanned ==='
-- An unlabelled node named by id, or reached from a labelled / bound / filtered
-- node, is read per id (og_node + og_node_json, the plan before the union):
-- for a few rows the union only costs planning and a hash join that builds
-- every node's json. A bare scan reads the union. Each pair below asks the
-- same question both ways — `id(n) + 0 = X` and an unlabelled start are not
-- recognised as anchors — on a graph of 6 types and one of 41.
CREATE FUNCTION pg_temp.rowsg(g text, q text) RETURNS text[] LANGUAGE sql AS $$
    SELECT COALESCE(array_agg(r::text ORDER BY r::text), '{}') FROM og_cypher(g, q) r
$$;
CREATE FUNCTION pg_temp.path(g text, q text, want text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE sql text := og_cypher_sql(g, q); got text;
BEGIN
    got := CASE WHEN sql LIKE '%FROM og_data.og_node \_n %' THEN 'per-id' ELSE 'union' END;
    IF got <> want THEN RAISE EXCEPTION 'path of [%]: got %, want %', q, got, want; END IF;
END $$;
-- Both ways, same answer; and each way took the path it should.
CREATE FUNCTION pg_temp.both(g text, label text, per_id text, via_union text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.path(g, per_id, 'per-id');
    PERFORM pg_temp.path(g, via_union, 'union');
    PERFORM pg_temp.same(g || ': ' || label, pg_temp.rowsg(g, per_id), pg_temp.rowsg(g, via_union));
END $$;

SELECT og_create_graph('u41');
DO $$
DECLARE hub int8; ids int8[] := '{}';
BEGIN
  FOR t IN 1..40 LOOP
    PERFORM og_create_type('u41', 'W' || t, 'entity');
    PERFORM og_add_property('u41', 'W' || t, 'name', 'string');
    ids := ids || og_create_node('u41', 'W' || t, jsonb_build_object('name', 'w' || t, 'x' || t, t));
  END LOOP;
  PERFORM og_create_type('u41', 'Secret', 'entity');
  PERFORM og_add_property('u41', 'Secret', 'lvl', 'int');
  ids := ids || og_create_node('u41', 'Secret', '{"lvl": 2}') || og_create_node('u41', 'Secret', '{"lvl": 1}');
  PERFORM og_create_type('u41', 'K', 'relation');
  hub := ids[1];
  -- the hub reaches 6 nodes, both Secrets among them; w3 reaches on to w4
  FOR i IN 2..5 LOOP PERFORM og_create_edge('u41', 'K', hub, ids[i]); END LOOP;
  PERFORM og_create_edge('u41', 'K', hub, ids[41]);
  PERFORM og_create_edge('u41', 'K', hub, ids[42]);
  PERFORM og_create_edge('u41', 'K', ids[3], ids[30]);
END $$;

CREATE FUNCTION pg_temp.battery(g text, hub text, some_id int8) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.both(g, 'id(n) =',
        format('MATCH (n) WHERE id(n) = %s RETURN n, labels(n) AS l', some_id),
        format('MATCH (n) WHERE id(n) + 0 = %s RETURN n, labels(n) AS l', some_id));
    PERFORM pg_temp.both(g, 'elementId(n) =',
        format($q$MATCH (n) WHERE elementId(n) = '%s' RETURN n.name AS x$q$, some_id),
        format($q$MATCH (n) WHERE (elementId(n) = '%s') = true RETURN n.name AS x$q$, some_id));
    PERFORM pg_temp.both(g, 'id(n) IN',
        format('MATCH (n) WHERE id(n) IN [%s, 1] RETURN n', some_id),
        format('MATCH (n) WHERE id(n) + 0 IN [%s, 1] RETURN n', some_id));
    PERFORM pg_temp.both(g, 'one hop',
        format('MATCH (a %s)-[:K]->(m) RETURN m, m.name AS x, id(m) AS i', hub),
        format('MATCH (a)-[:K]->(m) WHERE a.name = %s RETURN m, m.name AS x, id(m) AS i', split_part(split_part(hub, ': ', 2), '}', 1)));
    PERFORM pg_temp.both(g, 'count over one hop',
        format('MATCH (a %s)-[:K]->(m) RETURN count(m) AS c', hub),
        format('MATCH (a)-[:K]->(m) WHERE a.name = %s RETURN count(m) AS c', split_part(split_part(hub, ': ', 2), '}', 1)));
    PERFORM pg_temp.both(g, 'variable length',
        format('MATCH (a %s)-[:K*1..2]->(m) RETURN m.name AS x', hub),
        format('MATCH (a)-[:K*1..2]->(m) WHERE a.name = %s RETURN m.name AS x', split_part(split_part(hub, ': ', 2), '}', 1)));
END $$;
SELECT pg_temp.battery('u', $${name: 'ann-ext'}$$, (SELECT id FROM og_data.n_3 WHERE p_name = 'bob'));
SELECT pg_temp.battery('u41', $${name: 'w1'}$$, (SELECT (r->>'i')::int8 FROM og_cypher('u41', $q$MATCH (n:W3) RETURN id(n) AS i$q$) r));
SELECT pg_temp.path('u41', 'MATCH (n) RETURN n', 'union');
SELECT pg_temp.path('u41', 'MATCH (n)-[:K]->(m) RETURN n, m', 'union');
SELECT pg_temp.path('u41', 'MATCH (p:W1) OPTIONAL MATCH (p)-[:K]->(m) RETURN m', 'per-id');
SELECT pg_temp.path('u41', 'MATCH (p:W1) WHERE (p)-[:K]->({name: "w3"}) RETURN p', 'per-id');
SELECT pg_temp.path('u41', $q$MATCH (n {name: 'w1'}) RETURN n$q$, 'union');
SELECT pg_temp.same('u41 hop', pg_temp.rowsg('u41', $q$MATCH (a {name: 'w1'})-[:K]->(m) RETURN m.name AS x, m.lvl AS l$q$),
       ARRAY['{"l": 1, "x": null}', '{"l": 2, "x": null}', '{"l": null, "x": "w2"}', '{"l": null, "x": "w3"}',
             '{"l": null, "x": "w4"}', '{"l": null, "x": "w5"}']);

\echo '=== RLS on the per-id path: a hidden node is no row, not a null row ==='
DROP ROLE IF EXISTS og_t27_r2;
CREATE ROLE og_t27_r2;
SELECT og_grant('og_t27_r2', 'read', 'u41');
SELECT og_enable_rls('u41', 'Secret', $$p_lvl <> 2$$);
SELECT (r->>'i')::int8 AS hidden FROM og_cypher('u41', 'MATCH (s:Secret {lvl: 2}) RETURN id(s) AS i') r \gset
SET ROLE og_t27_r2;
SELECT pg_temp.path('u41', format('MATCH (n) WHERE id(n) = %s RETURN n', :hidden), 'per-id');
SELECT pg_temp.same('hidden by id', pg_temp.rowsg('u41', format('MATCH (n) WHERE id(n) = %s RETURN n', :hidden)), '{}');
SELECT pg_temp.same('hidden by id, union', pg_temp.rowsg('u41', format('MATCH (n) WHERE id(n) + 0 = %s RETURN n', :hidden)), '{}');
SELECT pg_temp.same('hidden by id IN', pg_temp.rowsg('u41', format('MATCH (n) WHERE id(n) IN [%s] RETURN count(n) AS c', :hidden)), ARRAY['{"c": 0}']);
SELECT pg_temp.same('hop skips hidden', pg_temp.rowsg('u41', $q$MATCH (a {name: 'w1'})-[:K]->(m) RETURN m.name AS x, m.lvl AS l$q$),
       ARRAY['{"l": 1, "x": null}', '{"l": null, "x": "w2"}', '{"l": null, "x": "w3"}', '{"l": null, "x": "w4"}', '{"l": null, "x": "w5"}']);
SELECT pg_temp.battery('u41', $${name: 'w1'}$$, :hidden);
SELECT pg_temp.path('u41', 'MATCH (p:W1) OPTIONAL MATCH (p)-[:K]->(m) RETURN m.lvl AS l', 'per-id');
-- The hidden neighbour is never bound and never counted (count(m) = 5). Its
-- adjacency entry still yields a row with m null under OPTIONAL MATCH
-- (count(*) = 6) — the base engine answers the same; pinned, not endorsed.
SELECT pg_temp.same('optional: the hidden neighbour is not bound or counted',
       pg_temp.rowsg('u41', 'MATCH (p:W1) OPTIONAL MATCH (p)-[:K]->(m) RETURN count(m) AS c, count(*) AS s'),
       ARRAY['{"c": 5, "s": 6}']);
SELECT pg_temp.same('optional: no hidden properties',
       pg_temp.rowsg('u41', 'MATCH (p:W1) OPTIONAL MATCH (p)-[:K]->(m) RETURN m.lvl AS l'),
       ARRAY['{"l": 1}', '{"l": null}', '{"l": null}', '{"l": null}', '{"l": null}', '{"l": null}']);
SELECT pg_temp.same('optional with nothing visible keeps one null row',
       pg_temp.rowsg('u41', 'MATCH (p:W2) OPTIONAL MATCH (p)-[:K]->(m) RETURN p.name AS p, m AS m'),
       ARRAY['{"m": null, "p": "w2"}']);
RESET ROLE;
DROP OWNED BY og_t27_r2;
DROP ROLE og_t27_r2;

\echo '=== a graph with no types ==='
SELECT og_create_graph('u0');
SELECT pg_temp.same('empty graph', ARRAY[(SELECT count(*) FROM og_cypher('u0', 'MATCH (n) RETURN n'))::text], ARRAY['0']);
SELECT pg_temp.same('empty graph count', ARRAY[(SELECT r::text FROM og_cypher('u0', 'MATCH (n) RETURN count(n) AS c') r)], ARRAY['{"c": 0}']);

DROP OWNED BY og_t27_reader;
DROP ROLE og_t27_reader;
\echo OG_TEST_END
