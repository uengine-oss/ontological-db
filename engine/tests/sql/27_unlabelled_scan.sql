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

\echo '=== a graph with no types ==='
SELECT og_create_graph('u0');
SELECT pg_temp.same('empty graph', ARRAY[(SELECT count(*) FROM og_cypher('u0', 'MATCH (n) RETURN n'))::text], ARRAY['0']);
SELECT pg_temp.same('empty graph count', ARRAY[(SELECT r::text FROM og_cypher('u0', 'MATCH (n) RETURN count(n) AS c') r)], ARRAY['{"c": 0}']);

DROP OWNED BY og_t27_reader;
DROP ROLE og_t27_reader;
\echo OG_TEST_END
