-- UNWIND … CREATE writes set-based (D18, defect E17).
--
-- `UNWIND $rows AS r CREATE (n:L {…})` and
-- `UNWIND $rows AS r MATCH (a…), (b…) CREATE (a)-[:T {…}]->(b)` used to write
-- one row at a time: id allocation, og_node/og_edge, the type table and two
-- og_adj appends per row, each through SPI (20k nodes 20.1 s, 60k edges 99.1 s).
-- They now write one statement per table per batch. Every check below builds
-- the same graph twice — once in bulk, once with og.bulk_write = off (the
-- per-row path) — and requires the two to agree: nodes, properties,
-- edges, adjacency in both directions down to the segment layout, counters,
-- constraint failures, privileges, temporal columns, integrity.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t_clerk') THEN
        CREATE ROLE og_t_clerk;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t_writer') THEN
        CREATE ROLE og_t_writer;
    END IF;
END $$;

CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
    END IF;
END $$;
CREATE FUNCTION pg_temp.expect_fail(q text, pattern text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE failed bool := false; msg text;
BEGIN
    BEGIN
        EXECUTE q;
    EXCEPTION WHEN others THEN
        failed := true; msg := SQLERRM;
    END;
    IF NOT failed THEN
        RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
    END IF;
    IF pattern IS NOT NULL AND msg NOT LIKE pattern THEN
        RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
    END IF;
END $$;
-- The same statement through the per-row path (og.bulk_write = off), as the
-- reference: same bindings, same order.
CREATE FUNCTION pg_temp.per_row(g text, q text, rows jsonb) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('og.bulk_write', 'off', true);
    PERFORM og_cypher(g, q, jsonb_build_object('rows', rows));
    PERFORM set_config('og.bulk_write', 'on', true);
END $$;
-- Nodes of P as "id:name:extra", sorted.
CREATE FUNCTION pg_temp.nodes(g text) RETURNS text LANGUAGE sql AS $$
    SELECT string_agg(format('%s:%s:%s', r->>'i', r->>'n', r->>'x'), ',' ORDER BY (r->>'i')::int, r->>'n')
      FROM og_cypher(g, 'MATCH (p:P) RETURN p.id AS i, p.name AS n, p.extra AS x') r
$$;
-- Edges of every type, read from both ends, sorted.
CREATE FUNCTION pg_temp.edges(g text) RETURNS text LANGUAGE sql AS $$
    SELECT (SELECT string_agg(format('%s>%s:%s:%s', r->>'a', r->>'b', r->>'t', r->>'w'), ',' ORDER BY r::text)
              FROM og_cypher(g, 'MATCH (a:P)-[k]->(b:P) RETURN a.id AS a, b.id AS b, type(k) AS t, k.w AS w') r)
        || ' | ' ||
           (SELECT string_agg(format('%s<%s:%s:%s', r->>'b', r->>'a', r->>'t', r->>'w'), ',' ORDER BY r::text)
              FROM og_cypher(g, 'MATCH (b:P)<-[k]-(a:P) RETURN a.id AS a, b.id AS b, type(k) AS t, k.w AS w') r)
$$;
-- The adjacency segments of graph g, with node ids replaced by P.id and edge
-- ids by their w: "<node>/<type>/<dir>/<seq>/<n>/[neighbours]/[w of edges]".
CREATE FUNCTION pg_temp.adj(g text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE ptab text := (SELECT storage_table FROM og_catalog.type WHERE name = 'P'
                        AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = g));
        out text;
BEGIN
    EXECUTE format($q$
      SELECT string_agg(format('%%s/%%s/%%s/%%s/%%s/%%s/%%s', p.p_id, t.name, a.dir, a.seq, a.n,
                               (SELECT array_agg(q.p_id ORDER BY x.o) FROM unnest(a.nbr) WITH ORDINALITY x(v, o) JOIN %1$s q ON q.id = x.v),
                               (SELECT array_agg(e.w ORDER BY x.o) FROM unnest(a.eid) WITH ORDINALITY x(v, o)
                                  CROSS JOIN LATERAL (SELECT (og_edge_json(x.v)->>'w') AS w) e)),
                        ',' ORDER BY p.p_id, t.name, a.dir, a.seq)
        FROM og_data.og_adj a JOIN %1$s p ON p.id = a.src JOIN og_catalog.type t ON t.type_id = a.etype$q$, ptab)
      INTO out;
    RETURN out;
END $$;
CREATE FUNCTION pg_temp.clean() RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT count(*) FROM og_check_integrity()) <> 0 THEN
        RAISE EXCEPTION 'integrity: %', (SELECT string_agg(x::text, '; ') FROM og_check_integrity() x);
    END IF;
END $$;

-- The data. 400 nodes; edges: 3 per node, self-loops (every 50th), duplicate
-- rows, and a hub (node 1) with 600 more edges — past two 256-entry segments.
CREATE TEMP TABLE d AS SELECT
  (SELECT jsonb_agg(jsonb_build_object('id', i, 'name', 'n' || i) ||
                    CASE WHEN i % 7 = 0 THEN jsonb_build_object('extra', i * 10) ELSE '{}' END ORDER BY i)
     FROM generate_series(1, 400) i) AS nodes,
  (SELECT jsonb_agg(jsonb_build_object('a', a, 'b', b, 'w', w) ORDER BY w) FROM (
      SELECT i AS a, CASE WHEN i % 50 = 0 THEN i ELSE (i * 7 + j * 13) % 400 + 1 END AS b, i * 10 + j AS w
        FROM generate_series(1, 400) i, generate_series(1, 3) j
      UNION ALL SELECT 5, 6, 99999            -- duplicate row, twice
      UNION ALL SELECT 5, 6, 99999) e) AS edges,
  (SELECT jsonb_agg(jsonb_build_object('a', 1, 'b', i % 400 + 1, 'w', 100000 + i) ORDER BY i)
     FROM generate_series(1, 600) i) AS hub;

\echo '=== 1. the two shapes, bulk against per-row ==='
SELECT og_create_graph('bulk') \g /dev/null
SELECT og_create_graph('rows') \g /dev/null
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (n:P {id: r.id, name: r.name, extra: r.extra})',
                 jsonb_build_object('rows', nodes)) FROM d \g /dev/null
-- 400 one-row statements would report 1/1/3 each.
SELECT pg_temp.expect('bulk node counters',
       (SELECT format('%s/%s/%s/%s', s->>'nodes-created', s->>'labels-added', s->>'properties-set', s->>'contains-updates')
          FROM og_cypher_stats() s), '400/400/1200/true');
SELECT pg_temp.per_row('rows', 'UNWIND $rows AS r CREATE (n:P {id: r.id, name: r.name, extra: r.extra})', nodes) FROM d;
SELECT pg_temp.expect('nodes agree', pg_temp.nodes('bulk'), pg_temp.nodes('rows'));
SELECT pg_temp.expect('400 nodes', (SELECT count(*)::text FROM og_cypher('bulk', 'MATCH (p:P) RETURN p')), '400');

SELECT og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:K {w: r.w}]->(b)',
                 jsonb_build_object('rows', edges)) FROM d \g /dev/null
SELECT pg_temp.expect('bulk edge counters',
       (SELECT format('%s/%s/%s', s->>'relationships-created', s->>'properties-set', s->>'nodes-created')
          FROM og_cypher_stats() s), '1202/1202/0');
SELECT pg_temp.per_row('rows', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:K {w: r.w}]->(b)', edges) FROM d;
SELECT pg_temp.expect('edges agree (both directions)', pg_temp.edges('bulk'), pg_temp.edges('rows'));
SELECT pg_temp.expect('duplicate rows made two edges',
       (SELECT count(*)::text FROM og_cypher('bulk', 'MATCH (:P {id: 5})-[k:K {w: 99999}]->(:P {id: 6}) RETURN k')), '2');
SELECT pg_temp.expect('self-loops',
       (SELECT count(*)::text FROM og_cypher('bulk', 'MATCH (a:P)-[k:K]->(a) RETURN k')),
       (SELECT count(*)::text FROM d, jsonb_array_elements(edges) x WHERE x->>'a' = x->>'b'));

\echo '=== 2. a hub past the 256-entry segment, appended to a part-filled tail ==='
-- 100 edges row by row first, so the bulk append starts in a tail with room.
SELECT pg_temp.per_row(g, 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:H {w: r.w}]->(b)',
                       (SELECT jsonb_agg(x) FROM (SELECT jsonb_array_elements(hub) x FROM d LIMIT 100) s))
  FROM (VALUES ('bulk'), ('rows')) v(g);
-- Set-based means a handful of row writes, not one or two per edge: 500
-- edges row by row write og_adj about 1,000 times and og_id_alloc 500 times.
DO $$
DECLARE adj0 int8; alloc0 int8; adj1 int8; alloc1 int8;
BEGIN
    SELECT n_tup_ins + n_tup_upd INTO adj0 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_adj'::regclass;
    SELECT n_tup_ins + n_tup_upd INTO alloc0 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_id_alloc'::regclass;
    PERFORM og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:H {w: r.w}]->(b)',
                      jsonb_build_object('rows', (SELECT jsonb_agg(x) FROM (SELECT jsonb_array_elements(hub) x FROM d OFFSET 100) s)));
    SELECT n_tup_ins + n_tup_upd INTO adj1 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_adj'::regclass;
    SELECT n_tup_ins + n_tup_upd INTO alloc1 FROM pg_stat_xact_user_tables WHERE relid = 'og_data.og_id_alloc'::regclass;
    -- out: 1 tail update + 2 new segments; in: 400 neighbours, one write each at most.
    IF adj1 - adj0 > 403 OR alloc1 - alloc0 > 1 THEN
        RAISE EXCEPTION 'hub batch was not set-based: % og_adj and % og_id_alloc row writes', adj1 - adj0, alloc1 - alloc0;
    END IF;
END $$;
SELECT pg_temp.per_row('rows', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:H {w: r.w}]->(b)',
                       (SELECT jsonb_agg(x) FROM (SELECT jsonb_array_elements(hub) x FROM d OFFSET 100) s));
SELECT pg_temp.expect('hub segments', (SELECT string_agg(a.n::text, ',' ORDER BY a.seq) FROM og_data.og_adj a
         JOIN og_catalog.type t ON t.type_id = a.etype JOIN og_catalog.graph g USING (graph_id)
        WHERE g.name = 'bulk' AND t.name = 'H' AND a.dir = 'o'), '256,256,88');
SELECT pg_temp.expect('adjacency identical, segment by segment', pg_temp.adj('bulk'), pg_temp.adj('rows'));
SELECT pg_temp.clean();

\echo '=== 3. RETURN after the write, and the shapes that stay per-row ==='
SELECT pg_temp.expect('RETURN rows',
       (SELECT string_agg(r->>'x', ',' ORDER BY (r->>'x')::int) FROM og_cypher('bulk',
         'UNWIND $rows AS r CREATE (n:R {k: r.k}) RETURN n.k AS x', '{"rows":[{"k":1},{"k":2},{"k":3}]}') r), '1,2,3');
SELECT pg_temp.expect('RETURN count',
       (SELECT r->>'c' FROM og_cypher('bulk',
         'UNWIND $rows AS r MATCH (a:R {k: r.a}), (b:R {k: r.b}) CREATE (a)-[e:RR]->(b) RETURN count(e) AS c',
         '{"rows":[{"a":1,"b":2},{"a":2,"b":3}]}') r), '2');
SELECT pg_temp.expect('RETURN the edge',
       (SELECT string_agg(r->>'w', ',' ORDER BY r->>'w') FROM og_cypher('bulk',
         'UNWIND $rows AS r MATCH (a:R {k: r.a}), (b:R {k: r.b}) CREATE (a)-[e:RW {w: r.w}]->(b) RETURN e.w AS w',
         '{"rows":[{"a":1,"b":2,"w":5},{"a":2,"b":3,"w":6}]}') r), '5,6');
-- OPTIONAL MATCH can bind null: not covered, so it behaves exactly as with
-- og.bulk_write = off. (Since D32 a row whose OPTIONAL MATCH found nothing
-- reaches the CREATE and a null endpoint is an error, as in Cypher — it used
-- to be dropped — so the rows here all match; the null case is checked
-- below.)
SELECT og_create_graph(g), og_cypher(g, 'UNWIND [1, 2] AS k CREATE (:R {k: k})')
  FROM (VALUES ('opt1'), ('opt2')) v(g) \g /dev/null
SELECT og_cypher('opt1', 'UNWIND $rows AS r OPTIONAL MATCH (a:R {k: r.a}) CREATE (a)-[:RO]->(:R {k: 0})',
                 '{"rows":[{"a":1},{"a":2},{"a":1}]}') \g /dev/null
SELECT pg_temp.per_row('opt2', 'UNWIND $rows AS r OPTIONAL MATCH (a:R {k: r.a}) CREATE (a)-[:RO]->(:R {k: 0})',
                       '[{"a":1},{"a":2},{"a":1}]');
DO $$
BEGIN
  PERFORM og_cypher('opt1', 'UNWIND $rows AS r OPTIONAL MATCH (a:R {k: r.a}) CREATE (a)-[:RO]->(:R {k: 0})',
                    '{"rows":[{"a":1},{"a":9},{"a":2}]}');
  RAISE EXCEPTION 'a missing OPTIONAL MATCH endpoint was not refused';
EXCEPTION WHEN others THEN
  IF SQLERRM NOT LIKE '%null%' THEN RAISE; END IF;
END $$;
SELECT pg_temp.expect('OPTIONAL MATCH as per-row',
       (SELECT string_agg(r::text, ',' ORDER BY r::text) FROM og_cypher('opt1', 'MATCH (n) OPTIONAL MATCH (n)-[e]->(m) RETURN n.k AS a, type(e) AS t, m.k AS b') r),
       (SELECT string_agg(r::text, ',' ORDER BY r::text) FROM og_cypher('opt2', 'MATCH (n) OPTIONAL MATCH (n)-[e]->(m) RETURN n.k AS a, type(e) AS t, m.k AS b') r));
-- CREATE then SET: per-row path.
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (n:R {k: r.k}) SET n.tag = "t"', '{"rows":[{"k":10},{"k":11}]}') \g /dev/null
SELECT pg_temp.expect('CREATE … SET fallback',
       (SELECT string_agg(r->>'t', ',') FROM og_cypher('bulk', 'MATCH (n:R) WHERE n.k >= 10 RETURN n.tag AS t') r), 't,t');
-- A node and a relationship to it in one clause.
SELECT og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:R {k: r.a}) CREATE (m:M {v: r.v}), (a)-[:RM]->(m)',
                 '{"rows":[{"a":1,"v":1},{"a":2,"v":2}]}') \g /dev/null
SELECT pg_temp.expect('node then relationship to it',
       (SELECT string_agg((r->>'a') || '-' || (r->>'v'), ',' ORDER BY r->>'a') FROM og_cypher('bulk',
         'MATCH (a:R)-[:RM]->(m:M) RETURN a.k AS a, m.v AS v') r), '1-1,2-2');
SELECT pg_temp.clean();

\echo '=== 4. a failure in row k rolls back the whole statement ==='
SELECT og_cypher('bulk', 'CREATE CONSTRAINT u_id FOR (u:U) REQUIRE u.id IS UNIQUE') \g /dev/null
SELECT og_cypher('bulk', 'CREATE (:U {id: 0})') \g /dev/null
CREATE TEMP TABLE before AS SELECT (SELECT count(*) FROM og_data.og_node) AS n,
                                  (SELECT count(*) FROM og_data.og_edge) AS e,
                                  (SELECT count(*) FROM og_data.og_adj) AS a;
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:U {id: r.id})',
       '{"rows":[{"id":1},{"id":2},{"id":2},{"id":3}]}')$q$, '%duplicate key value%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:U {id: r.id})',
       '{"rows":[{"id":4},{"id":0}]}')$q$, '%duplicate key value%');
-- A mismatched type in row 3 of an edge batch (D12 rules, decided once per batch).
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:K {w: r.w}]->(b)',
       '{"rows":[{"a":1,"b":2,"w":1},{"a":2,"b":3,"w":2},{"a":3,"b":4,"w":"x"}]}')$q$,
       'OG_TYPE_MISMATCH: cannot store a string value ("x") in property ''w'' of ''K''%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:V {v: r.v})',
       '{"rows":[{"v":1},{"v":"a"}]}')$q$, '%string value ("a")%');
SELECT pg_temp.expect('nothing left behind',
       (SELECT format('%s/%s/%s', (SELECT count(*) FROM og_data.og_node) - n, (SELECT count(*) FROM og_data.og_edge) - e,
                      (SELECT count(*) FROM og_data.og_adj) - a) FROM before), '0/0/0');
-- Integers and floats share a column, decided over the whole batch.
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:F {v: r.v})', '{"rows":[{"v":1},{"v":2.5},{"v":3}]}') \g /dev/null
SELECT pg_temp.expect('int and float in one batch',
       (SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id('bulk', 'F') AND name = 'v'), 'float8');
SELECT pg_temp.expect('values', (SELECT string_agg(r->>'x', ',' ORDER BY (r->>'x')::float) FROM og_cypher('bulk', 'MATCH (f:F) RETURN f.v + 1 AS x') r), '2.0,3.5,4.0');

\echo '=== 5. a temporal type ==='
SELECT og_create_type('bulk', 'T', 'entity') \g /dev/null
SELECT og_create_type('bulk', 'TR', 'relation') \g /dev/null
SELECT og_enable_temporal('bulk', 'T') \g /dev/null
SELECT og_enable_temporal('bulk', 'TR') \g /dev/null
SET og.valid_from = '2020-01-01';
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:T {k: r.k})', '{"rows":[{"k":1},{"k":2},{"k":3}]}') \g /dev/null
SELECT og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:T {k: r.a}), (b:T {k: r.b}) CREATE (a)-[:TR]->(b)',
                 '{"rows":[{"a":1,"b":2},{"a":2,"b":3}]}') \g /dev/null
RESET og.valid_from;
DO $$
DECLARE bad int;
BEGIN
    EXECUTE format('SELECT count(*) FROM %s WHERE lower(__valid) <> ''2020-01-01''::timestamptz',
                   (SELECT storage_table FROM og_catalog.type WHERE type_id = og_type_id('bulk', 'T'))) INTO bad;
    ASSERT bad = 0, 'bulk-created temporal nodes carry og.valid_from';
    EXECUTE format('SELECT count(*) FROM %s WHERE lower(__valid) <> ''2020-01-01''::timestamptz',
                   (SELECT storage_table FROM og_catalog.type WHERE type_id = og_type_id('bulk', 'TR'))) INTO bad;
    ASSERT bad = 0, 'bulk-created temporal edges carry og.valid_from';
END $$;
SELECT pg_temp.expect('temporal edges readable',
       (SELECT count(*)::text FROM og_cypher('bulk', 'MATCH (:T)-[e:TR]->(:T) RETURN e')), '2');

\echo '=== 6. an ordinary role with limited privileges ==='
SELECT og_grant_write('og_t_clerk', 'bulk', 'P', ARRAY['create'], ARRAY['id', 'name']) \g /dev/null
SET ROLE og_t_clerk;
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:P {id: r.id, name: r.name})',
                 '{"rows":[{"id":1001,"name":"c1"},{"id":1002,"name":"c2"}]}') \g /dev/null
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:P {id: r.id, extra: r.x})',
       '{"rows":[{"id":1003},{"id":1004,"x":1}]}')$q$, 'OG_WRITE_DENIED: role ''og_t_clerk'' may not create ''P'' (property ''extra'')%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:P {id: r.id, note: r.x})',
       '{"rows":[{"id":1003},{"id":1004,"x":"n"}]}')$q$, 'OG_WRITE_DENIED%undeclared properties%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('bulk', 'UNWIND $rows AS r MATCH (a:P {id: r.a}), (b:P {id: r.b}) CREATE (a)-[:K {w: 1}]->(b)',
       '{"rows":[{"a":1,"b":2},{"a":2,"b":3}]}')$q$, 'OG_WRITE_DENIED%');
RESET ROLE;
-- A writer without schema privilege: undeclared keys stay in __ext whatever
-- their types, as one row at a time would leave them.
SELECT og_grant('og_t_writer', 'write') \g /dev/null
SET ROLE og_t_writer;
SELECT og_cypher('bulk', 'UNWIND $rows AS r CREATE (:P {id: r.id, loose: r.l})',
                 '{"rows":[{"id":2001,"l":1},{"id":2002,"l":"one"}]}') \g /dev/null
RESET ROLE;
SELECT pg_temp.expect('mixed undeclared values kept in __ext',
       (SELECT string_agg((r->>'l') || ':' || jsonb_typeof(r->'l'), ',' ORDER BY r->>'l') FROM og_cypher('bulk',
         'MATCH (p:P) WHERE p.id > 2000 RETURN p.loose AS l') r), '1:number,one:string');
SELECT pg_temp.expect('no column declared for it',
       (SELECT count(*)::text FROM og_catalog.property WHERE type_id = og_type_id('bulk', 'P') AND name = 'loose'), '0');
SELECT pg_temp.expect('clerk wrote exactly its two nodes',
       (SELECT string_agg(r->>'n', ',' ORDER BY r->>'n') FROM og_cypher('bulk', 'MATCH (p:P) WHERE p.id > 1000 RETURN p.name AS n') r), 'c1,c2');

SELECT pg_temp.clean();
\echo OG_TEST_END
