-- Unlabelled nodes reached by a hop, named by id, or found at the end of a
-- traversal read their properties through og__node_json / og__node_prop (D31).
--
-- They used to read og_node_json(id) per row: PL/pgSQL formatting and planning
-- a statement for the node's table on every call (25–75µs a row; 3,000 rows
-- reached by one hop ≈ 100–300 ms). The new functions run a statement written
-- once per backend and type from the catalog — the same expressions the
-- unlabelled scan (27) uses — and prepared once. The FROM side is unchanged:
-- og_node joined by id, plus the visibility check where a type has RLS.
--
-- The old read is still there: a database whose SQL predates the new
-- functions compiles to og_node_json. So the reference here is the engine
-- itself — every query of a battery runs with the functions, then again with
-- them dropped (the old per-id plan), as the owner and as an ordinary role
-- under RLS, and the answers must be identical. Shapes covered: subtypes,
-- __ext overflow (shadowing a column), a json property holding nulls of its
-- own, a temporal type (current read, as_of refused), an RLS type, a mapped
-- type in the graph, deleted nodes, fixed hops, 2 hops, variable length (`*`
-- under RLS goes through og__trails), OPTIONAL MATCH ends, WHERE / ORDER BY on
-- the reached node, count / labels / properties / map projection, id-named
-- nodes.
\set ON_ERROR_STOP on
\pset pager off

DROP TABLE IF EXISTS t30_q, t30_out;
-- Roles are cluster-wide; a run that stopped half-way leaves them behind.
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t30_reader') THEN CREATE ROLE og_t30_reader; END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t30_cols') THEN CREATE ROLE og_t30_cols; END IF;
END $$;

CREATE FUNCTION pg_temp.same(label text, got text[], want text[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    want := ARRAY(SELECT x FROM unnest(want) x ORDER BY x);
    got := ARRAY(SELECT x FROM unnest(got) x ORDER BY x);
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got %, want %', label, got, want;
    END IF;
END $$;
-- One query's answer as a sorted array of rows, or its SQLSTATE.
CREATE FUNCTION t30_run(q text, as_of timestamptz DEFAULT NULL) RETURNS text[] LANGUAGE plpgsql AS $$
DECLARE out text[];
BEGIN
    IF as_of IS NULL THEN
        SELECT COALESCE(array_agg(r::text ORDER BY r::text), '{}') INTO out FROM og_cypher('h', q) r;
    ELSE
        SELECT COALESCE(array_agg(r::text ORDER BY r::text), '{}') INTO out
          FROM og_cypher('h', q, '{}', as_of => as_of) r;
    END IF;
    RETURN out;
EXCEPTION WHEN OTHERS THEN
    RETURN ARRAY['ERROR ' || SQLSTATE];
END $$;

SELECT og_create_graph('h');
SELECT og_create_type('h', 'Vehicle', 'entity', '{}', true);
SELECT og_add_property('h', 'Vehicle', 'model', 'string');
SELECT og_create_type('h', 'Car', 'entity', ARRAY['Vehicle']);
SELECT og_add_property('h', 'Car', 'seats', 'int');
SELECT og_create_type('h', 'Person', 'entity');
SELECT og_add_property('h', 'Person', 'name', 'string');
SELECT og_add_property('h', 'Person', 'age', 'int');
SELECT og_add_property('h', 'Person', 'doc', 'json');
SELECT og_create_type('h', 'Hist', 'entity');
SELECT og_add_property('h', 'Hist', 'name', 'string');
SELECT og_enable_temporal('h', 'Hist');
SELECT og_create_type('h', 'Secret', 'entity');
SELECT og_add_property('h', 'Secret', 'name', 'string');
SELECT og_add_property('h', 'Secret', 'lvl', 'int');
SELECT og_create_type('h', 'Hub', 'entity');
SELECT og_add_property('h', 'Hub', 'key', 'int');
SELECT og_create_type('h', 'K', 'relation');
SELECT og_cypher('h', $$CREATE (:Hub {key: 1}), (:Hub {key: 2}),
    (:Car {model:'m1', seats:4}), (:Car {model:'m2'}),
    (:Person {name:'ann', age:30, doc:{a:null, b:[1,null]}}), (:Person {name:'bob'}), (:Person {age:7}),
    (:Person {name:'gone'}),
    (:Hist {name:'h1'}), (:Secret {name:'s1', lvl:1}), (:Secret {name:'s2', lvl:2}) RETURN 1$$);
UPDATE og_data.n_3 SET __ext = '{"nick":"b", "tags":[1,2], "name":"ann-ext"}' WHERE p_name = 'ann';
UPDATE og_data.n_3 SET __ext = '{"nick":null}' WHERE p_name = 'bob';
SELECT og_cypher('h', $$MATCH (h:Hub {key: 1}), (x) WHERE NOT x:Hub CREATE (h)-[:K]->(x) RETURN count(*)$$);
SELECT og_cypher('h', $$MATCH (a:Person {name:'ann'}), (b:Person {name:'bob'}), (c:Car {model:'m1'}), (s:Secret {name:'s2'})
    CREATE (a)-[:K]->(b), (b)-[:K]->(s), (s)-[:K]->(c) RETURN 1$$);
-- A mapped type: a view over a plain table, no node ids, never reached.
CREATE TABLE src30 (k int, label text);
INSERT INTO src30 VALUES (1, 'x');
SELECT og_create_type('h', 'Mapped', 'entity');
SELECT og_add_property('h', 'Mapped', 'label', 'string');
SELECT og_map_table('h', 'src30', 'Mapped', 'k', '{"label":"label"}');
-- A deleted node: its edge goes with it.
SELECT og_cypher('h', $$MATCH (g:Person {name:'gone'}) DETACH DELETE g$$);

SELECT og_grant('og_t30_reader', 'read', 'h');
SELECT og_enable_rls('h', 'Secret', $$p_lvl <> 2$$);
GRANT SELECT ON src30 TO og_t30_reader;

SELECT (r->>'i')::int8 AS ann FROM og_cypher('h', $$MATCH (n:Person {name:'ann'}) RETURN id(n) AS i$$) r \gset
SELECT (r->>'i')::int8 AS s2 FROM og_cypher('h', $$MATCH (n:Secret {name:'s2'}) RETURN id(n) AS i$$) r \gset
SELECT (r->>'i')::int8 AS car1 FROM og_cypher('h', $$MATCH (n:Car {model:'m1'}) RETURN id(n) AS i$$) r \gset
SELECT (r->>'i')::int8 AS s1 FROM og_cypher('h', $$MATCH (n:Secret {name:'s1'}) RETURN id(n) AS i$$) r \gset
SELECT type_id AS ptid FROM og_catalog.type WHERE name = 'Person' \gset
SELECT type_id AS stid FROM og_catalog.type WHERE name = 'Secret' \gset

CREATE TABLE t30_q (label text PRIMARY KEY, q text, as_of timestamptz);
INSERT INTO t30_q VALUES
  ('hop m',            'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m', NULL),
  ('hop props',        'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m.name AS a, m.age AS b, m.doc AS c, m.nick AS d, m.tags AS e, m.model AS f, m.nothing AS g, m._type AS t, m.seats AS s, m.lvl AS l', NULL),
  ('hop id/labels',    'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN id(m) AS i, labels(m) AS l', NULL),
  ('hop count',        'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN count(m) AS c, count(DISTINCT m) AS d, count(*) AS s', NULL),
  ('hop properties()', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN properties(m) AS p', NULL),
  ('hop map proj',     'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m {.*} AS p', NULL),
  ('hop where',        $$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'bob' RETURN m$$, NULL),
  ('hop where null',   'MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.nick IS NULL RETURN id(m) AS i', NULL),
  ('hop where label',  'MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Vehicle RETURN m.model AS x, m.seats AS s', NULL),
  ('hop order',        'MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name IS NOT NULL RETURN m.name AS n ORDER BY m.name DESC LIMIT 3', NULL),
  ('hop with',         'MATCH (h:Hub {key: 1})-[:K]->(m) WITH m RETURN m.name AS n, m', NULL),
  ('hop exists',       'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN exists(m.nick) AS x, m.name AS n', NULL),
  ('incoming',         'MATCH (m)-[:K]->(c:Car) RETURN m, m.name AS n', NULL),
  ('two hops',         'MATCH (h:Hub {key: 1})-[:K]->()-[:K]->(m) RETURN m, m.name AS n', NULL),
  ('optional',         'MATCH (h:Hub) OPTIONAL MATCH (h)-[:K]->(m) RETURN h.key AS k, m.name AS n, m AS m', NULL),
  ('optional count',   'MATCH (h:Hub) OPTIONAL MATCH (h)-[:K]->(m) RETURN h.key AS k, count(m) AS c', NULL),
  ('var 1..2',         'MATCH (h:Hub {key: 1})-[:K*1..2]->(m) RETURN m, m.name AS n', NULL),
  ('var *',            'MATCH (h:Hub {key: 1})-[:K*]->(m) RETURN m.name AS n, m', NULL),
  ('var * distinct',   'MATCH (h:Hub {key: 1})-[:K*]->(m) RETURN DISTINCT m.name AS n, labels(m) AS l', NULL),
  ('var * count',      'MATCH (h:Hub {key: 1})-[:K*]->(m) RETURN count(m) AS c', NULL),
  ('optional var',     'MATCH (h:Hub) OPTIONAL MATCH (h)-[:K*1..3]->(m) RETURN h.key AS k, m.name AS n', NULL),
  ('by id',            format('MATCH (n) WHERE id(n) = %s RETURN n, n.name AS x, labels(n) AS l', :ann), NULL),
  ('by id hidden',     format('MATCH (n) WHERE id(n) = %s RETURN n, n.name AS x', :s2), NULL),
  ('by id IN',         format('MATCH (n) WHERE id(n) IN [%s, %s, %s, 1] RETURN n, n.model AS m', :ann, :s2, :car1), NULL),
  ('by id count',      format('MATCH (n) WHERE id(n) IN [%s, %s] RETURN count(n) AS c', :ann, :s2), NULL),
  ('as_of hop',        'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m', '2020-01-01'),
  ('as_of by id',      format('MATCH (n) WHERE id(n) = %s RETURN n.name AS x', :ann), '2020-01-01');
CREATE TABLE t30_out (mode text, who text, label text, rows text[]);
GRANT SELECT ON t30_q TO og_t30_reader;
GRANT INSERT ON t30_out TO og_t30_reader;

\echo '=== the compiled SQL of hop / id / traversal reads no longer calls og_node_json ==='
DO $$
DECLARE r record; s text;
BEGIN
    FOR r IN SELECT * FROM t30_q WHERE as_of IS NULL LOOP
        s := og_cypher_sql('h', r.q);
        IF s LIKE '%og_node_json%' THEN
            RAISE EXCEPTION '[%] still calls og_node_json: %', r.label, s;
        END IF;
    END LOOP;
    s := og_cypher_sql('h', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m.name AS a');
    IF s NOT LIKE '%og__node_prop(%' OR s LIKE '%og__node_json(%' THEN
        RAISE EXCEPTION 'one property should read one property: %', s;
    END IF;
    s := og_cypher_sql('h', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN count(m) AS c');
    IF s LIKE '%og\_\_node%' THEN
        RAISE EXCEPTION 'count(m) reads properties: %', s;
    END IF;
END $$;

\echo '=== answers pinned against og_node_json, as the owner ==='
SELECT pg_temp.same('hop m = og_node_json', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m'),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(e.dst))::text FROM og_data.og_edge e
           WHERE e.src = (SELECT id FROM og_data."Hub" WHERE p_key = 1)));
SELECT pg_temp.same('hop props = og_node_json', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m.name AS a, m.doc AS c, m.nick AS d, m._type AS t'),
    ARRAY(SELECT jsonb_build_object('a', j->'name', 'c', j->'doc', 'd', j->'nick', 't', j->'_type')::text
            FROM (SELECT og_node_json(e.dst) j FROM og_data.og_edge e
                   WHERE e.src = (SELECT id FROM og_data."Hub" WHERE p_key = 1)) x));
SELECT pg_temp.same('by id', t30_run(format('MATCH (n) WHERE id(n) = %s RETURN n', :ann)),
    ARRAY[jsonb_build_object('n', og_node_json(:ann))::text]);
SELECT pg_temp.same('ext shadows the column', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.age = 30 RETURN m.name AS n$q$),
    ARRAY['{"n": "ann-ext"}']);
SELECT pg_temp.same('optional end is null', t30_run('MATCH (h:Hub {key: 2}) OPTIONAL MATCH (h)-[:K]->(m) RETURN m, m.name AS n'),
    ARRAY['{"m": null, "n": null}']);
SELECT pg_temp.same('deleted node is not reached', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'gone' RETURN m$q$), '{}');
SELECT pg_temp.same('point in time refuses as before', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m', '2020-01-01'),
    ARRAY['ERROR 0A000']);

\echo '=== RLS: a hidden node is no row, not a null row, not counted ==='
SET ROLE og_t30_reader;
SELECT pg_temp.same('reader hop', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Secret RETURN m.name AS n, m'),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(id), 'n', 's1')::text FROM og_data."Secret" WHERE p_name = 's1'));
SELECT pg_temp.same('reader count', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) RETURN count(m) AS c, count(*) AS s'),
    ARRAY['{"c": 7, "s": 7}']);
SELECT pg_temp.same('reader by id', t30_run(format('MATCH (n) WHERE id(n) = %s RETURN n', :s2)), '{}');
SELECT pg_temp.same('reader traversal', t30_run('MATCH (h:Hub {key: 1})-[:K*]->(m) WHERE m:Secret RETURN DISTINCT m.name AS n'),
    ARRAY['{"n": "s1"}']);
-- The functions are callable by hand, with any id and type: they answer
-- what og_node_json(id) answers the same role, or NULL — never a hidden row.
SELECT last_value AS ep FROM og_catalog.schema_version_seq \gset
SELECT pg_temp.same('direct: hidden node', ARRAY[
        coalesce(og__node_json(:s2, :stid, :ep)::text, 'NULL'),
        coalesce(og__node_prop(:s2, :stid, 'name', :ep)::text, 'NULL'),
        coalesce(og_node_json(:s2)::text, 'NULL')],
    ARRAY['NULL', 'NULL', 'NULL']);
SELECT pg_temp.same('direct: hidden node, another type', ARRAY[
        coalesce(og__node_json(:s2, :ptid, :ep)::text, 'NULL'),
        coalesce(og__node_prop(:s2, :ptid, 'name', :ep)::text, 'NULL'),
        coalesce(og__node_json(:s2, 999999, :ep)::text, 'NULL'),
        coalesce(og__node_prop(:s2, 999999, 'name', :ep)::text, 'NULL')],
    ARRAY['NULL', 'NULL', 'NULL', 'NULL']);
SELECT pg_temp.same('direct: visible node', ARRAY[og__node_json(:s1, :stid, :ep)::text, og__node_prop(:s1, :stid, 'name', :ep)::text],
    ARRAY[og_node_json(:s1)::text, (og_node_json(:s1) -> 'name')::text]);
SELECT pg_temp.same('direct: visible node, wrong type', ARRAY[
        coalesce(og__node_json(:s1, :ptid, :ep)::text, 'NULL'),
        coalesce(og__node_prop(:s1, :ptid, 'name', :ep)::text, 'NULL'),
        coalesce(og__node_json(:ann, :stid, :ep)::text, 'NULL'),
        coalesce(og__node_json(:s1, 999999, :ep)::text, 'NULL')],
    ARRAY['NULL', 'NULL', 'NULL', og_node_json(:s1)::text]);
RESET ROLE;

\echo '=== schema changes reach the kept statements ==='
-- Warm the per-type statements, then promote a property with a write: the
-- next read must show it (the statement is written again under the new
-- schema version).
SELECT count(*) FROM og_cypher('h', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m, m.color AS c');
SELECT og_cypher('h', $$MATCH (h:Hub {key: 1}) CREATE (h)-[:K]->(:Person {name:'zed', color:'red'}) RETURN 1$$);
SELECT pg_temp.same('promoted property, whole node', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'zed' RETURN m.color AS c, m {.color} AS p$q$),
    ARRAY['{"c": "red", "p": {"color": "red"}}']);
SELECT pg_temp.same('promoted property = og_node_json', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'zed' RETURN m$q$),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(id))::text FROM og_data."Person" WHERE p_name = 'zed'));
-- A statement written in a transaction that changed the schema and rolled
-- back must not outlive it: the schema version does not roll back, the
-- column does.
BEGIN;
SELECT og_cypher('h', $$MATCH (h:Hub {key: 1}) CREATE (h)-[:K]->(:Person {name:'tmp', shoe:42}) RETURN 1$$);
SELECT pg_temp.same('inside', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'tmp' RETURN m.shoe AS s, m$q$),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(id), 's', 42)::text FROM og_data."Person" WHERE p_name = 'tmp'));
ROLLBACK;
SELECT pg_temp.same('after rollback', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Person RETURN m$q$),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(id))::text FROM og_data."Person" WHERE p_name IS DISTINCT FROM 'gone'
           AND id IN (SELECT dst FROM og_data.og_edge WHERE src = (SELECT id FROM og_data."Hub" WHERE p_key = 1))));
SELECT og_cypher('h', $$MATCH (z:Person {name:'zed'}) DETACH DELETE z$$);

\echo '=== the version passed in is not trusted ==='
-- og__node_* are callable by anyone with any version. Called by hand with the
-- version the next schema change will have (or with 0), they must not leave
-- a statement written from today's catalog filed under that version: after
-- the change, compiled SQL passes it and would read 'shade' from __ext only
-- (the column it moved to unseen) — in this backend, for every role.
-- How far one declaration advances the version, measured on a throwaway:
SELECT last_value AS v0 FROM og_catalog.schema_version_seq \gset
SELECT og_add_property('h', 'Person', 'probe', 'string');
SELECT last_value - :v0 AS step, last_value AS v1 FROM og_catalog.schema_version_seq \gset
SELECT og__node_prop(:ann, :ptid, 'shade', :v1 + :step) AS spoof1, og__node_json(:ann, :ptid, :v1 + :step) AS spoof2;
SELECT og__node_prop(:ann, :ptid, 'nick', 0) AS spoof3, og__node_json(:ann, :ptid, 0) AS spoof4;
SELECT og_add_property('h', 'Person', 'shade', 'string');
-- (Otherwise the checks below would prove nothing.)
SELECT pg_temp.same('the declaration lands on the spoofed version',
    ARRAY[(SELECT last_value FROM og_catalog.schema_version_seq)::text], ARRAY[(:v1 + :step)::text]);
SELECT og_cypher('h', $$MATCH (h:Hub {key: 1}) CREATE (h)-[:K]->(:Person {name:'sh', shade:'blue'}) RETURN 1$$);
SELECT pg_temp.same('spoofed version: property', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'sh' RETURN m.shade AS s, m.nick AS k$q$),
    ARRAY['{"k": null, "s": "blue"}']);
SELECT pg_temp.same('spoofed version: whole node', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'sh' RETURN m$q$),
    ARRAY(SELECT jsonb_build_object('m', og_node_json(id))::text FROM og_data."Person" WHERE p_name = 'sh'));
SELECT pg_temp.same('spoofed version: whole node has the column', t30_run($q$MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m.name = 'sh' RETURN m.shade AS s, m {.shade} AS p$q$),
    ARRAY['{"p": {"shade": "blue"}, "s": "blue"}']);
SELECT og_cypher('h', $$MATCH (z:Person {name:'sh'}) DETACH DELETE z$$);

\echo '=== privileges: the type table''s own grants decide ==='
-- No SELECT on the table: reading the node fails as before; counting reads
-- no property and does not.
SELECT og_grant('og_t30_cols', 'read', 'h');
REVOKE SELECT ON og_data."Person" FROM og_t30_cols;
SELECT format('REVOKE SELECT ON %s FROM og_t30_cols', storage_table) FROM og_catalog.type WHERE name = 'Person' \gexec
SET ROLE og_t30_cols;
SELECT pg_temp.same('no privilege: whole node', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Person RETURN m'), ARRAY['ERROR 42501']);
SELECT pg_temp.same('no privilege: property', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m.name AS n'), ARRAY['ERROR 42501']);
DO $$
DECLARE ep int8 := (SELECT last_value FROM og_catalog.schema_version_seq);
        ann int8 := (SELECT id FROM og_data.og_node WHERE type_id = (SELECT type_id FROM og_catalog.type WHERE name = 'Person') LIMIT 1);
        tid int4 := (SELECT type_id FROM og_catalog.type WHERE name = 'Person');
BEGIN
    BEGIN
        PERFORM og__node_json(ann, tid, ep);
        RAISE EXCEPTION 'og__node_json read a table without SELECT';
    EXCEPTION WHEN insufficient_privilege THEN NULL;
    END;
    BEGIN
        PERFORM og__node_prop(ann, tid, 'name', ep);
        RAISE EXCEPTION 'og__node_prop read a table without SELECT';
    EXCEPTION WHEN insufficient_privilege THEN NULL;
    END;
END $$;
RESET ROLE;
-- Column grants: the properties a role may read come back; the others are a
-- privilege error, never a value. (og_node_json read the whole row, so with
-- column grants it failed even for the granted columns; the new read asks
-- only for the columns the property lives in — as the unlabelled scan (27)
-- and labelled patterns already did.)
SELECT format('GRANT SELECT (id, __ext, p_name) ON %s TO og_t30_cols', storage_table) FROM og_catalog.type WHERE name = 'Person' \gexec
SET ROLE og_t30_cols;
SELECT pg_temp.same('column grant: granted property', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Person RETURN m.name AS n'),
    ARRAY['{"n": "ann-ext"}', '{"n": "bob"}', '{"n": null}']);
SELECT pg_temp.same('column grant: other property', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Person RETURN m.age AS a'), ARRAY['ERROR 42501']);
SELECT pg_temp.same('column grant: whole node', t30_run('MATCH (h:Hub {key: 1})-[:K]->(m) WHERE m:Person RETURN m'), ARRAY['ERROR 42501']);
RESET ROLE;

\echo '=== the battery with og__node_json / og__node_prop ==='
INSERT INTO t30_out SELECT 'new', current_user, label, t30_run(q, as_of) FROM t30_q;
SET ROLE og_t30_reader;
INSERT INTO t30_out SELECT 'new', current_user, label, t30_run(q, as_of) FROM t30_q;
RESET ROLE;

\echo '=== the same battery on the old per-id read (SQL older than the library) ==='
ALTER EXTENSION ontological DROP FUNCTION og__node_json(int8, int4, int8);
ALTER EXTENSION ontological DROP FUNCTION og__node_prop(int8, int4, text, int8);
DROP FUNCTION og__node_json(int8, int4, int8);
DROP FUNCTION og__node_prop(int8, int4, text, int8);
-- A new session: compiled SQL is cached per backend.
\c
\set ON_ERROR_STOP on
DO $$ BEGIN
    IF og_cypher_sql('h', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m, m.name AS n') NOT LIKE '%og_node_json(%' THEN
        RAISE EXCEPTION 'without the helpers the read is og_node_json: %',
            og_cypher_sql('h', 'MATCH (h:Hub {key: 1})-[:K]->(m) RETURN m, m.name AS n');
    END IF;
END $$;
INSERT INTO t30_out SELECT 'old', current_user, label, t30_run(q, as_of) FROM t30_q;
SET ROLE og_t30_reader;
INSERT INTO t30_out SELECT 'old', current_user, label, t30_run(q, as_of) FROM t30_q;
RESET ROLE;

DO $$
DECLARE r record; n int := 0;
BEGIN
    FOR r IN SELECT o.who, o.label, o.rows AS old_rows, w.rows AS new_rows
               FROM t30_out o JOIN t30_out w ON w.who = o.who AND w.label = o.label AND w.mode = 'new'
              WHERE o.mode = 'old' ORDER BY o.who, o.label LOOP
        n := n + 1;
        IF r.old_rows IS DISTINCT FROM r.new_rows THEN
            RAISE EXCEPTION '[% as %]: old per-id read %, new %', r.label, r.who, r.old_rows, r.new_rows;
        END IF;
    END LOOP;
    IF n <> 2 * (SELECT count(*) FROM t30_q) THEN
        RAISE EXCEPTION 'compared % answers, expected %', n, 2 * (SELECT count(*) FROM t30_q);
    END IF;
    -- The battery is not vacuous: the reader sees less than the owner.
    IF (SELECT rows FROM t30_out WHERE mode = 'new' AND label = 'hop m' AND who = 'og_t30_reader')
       = (SELECT rows FROM t30_out WHERE mode = 'new' AND label = 'hop m' AND who <> 'og_t30_reader') THEN
        RAISE EXCEPTION 'the reader saw what the owner saw';
    END IF;
END $$;

DROP TABLE t30_q, t30_out;
DROP FUNCTION t30_run(text, timestamptz);
DROP OWNED BY og_t30_reader;
DROP OWNED BY og_t30_cols;
DROP ROLE og_t30_reader;
DROP ROLE og_t30_cols;
\echo OG_TEST_END
