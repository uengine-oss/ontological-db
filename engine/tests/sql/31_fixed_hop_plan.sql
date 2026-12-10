-- A chain of fixed hops from a narrow anchor is driven hop by hop (D26, E20).
--
-- Each fixed hop compiles to a LATERAL subquery over og_adj + unnest. The
-- planner pulled those up into the join: two relations per hop, a third per
-- node, so an anchored 3-hop chain was 10 relations — past join_collapse_limit
-- (8), where the planner splits the join and plans the pieces apart. The third
-- hop then lost its link to the second: a sequential scan of all of og_adj and
-- a hash join (1M edges: 80–210 ms for 7,995 rows; og_vlp 26 ms). From an
-- anchor (inline properties, an id in WHERE, a variable an anchored pattern
-- bound) the hops of a chain whose fan-out stays small are now fenced with
-- OFFSET 0: each stays a parameterised scan of the previous hop's rows. A
-- chain that starts from a scan (label only, or a WHERE range) is not touched:
-- there the hash join is right.
\set ON_ERROR_STOP on
\pset pager off

CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
    END IF;
END $$;
CREATE FUNCTION pg_temp.expect(label text, got boolean, want text) RETURNS void LANGUAGE sql AS $$
    SELECT pg_temp.expect(label, got::text, want)
$$;
CREATE FUNCTION pg_temp.rows(q text) RETURNS text LANGUAGE sql AS $$
    SELECT md5(COALESCE(string_agg(r::text, ',' ORDER BY r::text), '')) || ' ' || count(*)
      FROM og_cypher('f', q) r
$$;
-- The plan of a query's compiled SQL, as text.
CREATE FUNCTION pg_temp.plan(q text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE line text; out text := '';
BEGIN
    FOR line IN EXECUTE 'EXPLAIN ' || replace(og_cypher_sql('f', q), '$1', '''{}''::jsonb') LOOP
        out := out || line || E'\n';
    END LOOP;
    RETURN out;
END $$;

-- 6,000 nodes, out-degree 12 (about 72,000 edges), written straight into the
-- storage tables as experiments/edge-row/gen_v1_bulk.sql does — large enough
-- that the planner's choice matters, small enough for the suite.
SELECT og_create_graph('f');
SELECT og_create_type('f', 'P', 'entity');
SELECT og_add_property('f', 'P', 'p_id', 'int');
SELECT og_create_type('f', 'K', 'relation');
SELECT og_type_id('f', 'P') AS tid, og_type_id('f', 'K') AS rid \gset
INSERT INTO og_data.og_node (id, type_id) SELECT og_make_id(0, :tid, i), :tid FROM generate_series(1, 6000) i;
SELECT format('INSERT INTO og_data.n_%s (id, p_p_id) SELECT og_make_id(0, %s, i), i FROM generate_series(1, 6000) i', :tid, :tid) \gexec
CREATE TEMP TABLE e_raw AS
SELECT DISTINCT s, d FROM (SELECT i AS s, 1 + (abs(hashint4(i * 31 + k)) % 6000) AS d
                             FROM generate_series(1, 6000) i, generate_series(1, 12) k) x WHERE s <> d;
INSERT INTO og_data.og_edge (id, type_id, src, dst)
SELECT og_make_id(0, :rid, row_number() OVER (ORDER BY s, d)), :rid, og_make_id(0, :tid, s), og_make_id(0, :tid, d) FROM e_raw;
SELECT format('INSERT INTO og_data.e_%s (id, src, dst) SELECT id, src, dst FROM og_data.og_edge WHERE type_id = %s', :rid, :rid) \gexec
INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
SELECT src, :rid, 'o', 0, count(*)::int4, array_agg(dst ORDER BY id), array_agg(id ORDER BY id)
  FROM og_data.og_edge WHERE type_id = :rid GROUP BY src;
INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
SELECT dst, :rid, 'i', 0, count(*)::int4, array_agg(src ORDER BY id), array_agg(id ORDER BY id)
  FROM og_data.og_edge WHERE type_id = :rid GROUP BY dst;
INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES (:tid, 6001), (:rid, (SELECT count(*) + 1 FROM e_raw))
  ON CONFLICT (type_id) DO UPDATE SET next_id = EXCLUDED.next_id;
SELECT og_create_index('f', 'P', 'p_id');
-- Anchors of known width: grp is shared by 600 nodes (10%), pair by two,
-- code is unique (the index a uniqueness constraint or key property makes).
SELECT og_add_property('f', 'P', 'grp', 'int');
SELECT og_add_property('f', 'P', 'pair', 'int');
SELECT og_add_property('f', 'P', 'code', 'int');
SELECT format('UPDATE og_data.n_%s SET p_grp = p_p_id %% 10, p_pair = (p_p_id + 1) / 2, p_code = p_p_id', :tid) \gexec
SELECT og_create_index('f', 'P', 'grp');
SELECT og_create_index('f', 'P', 'pair');
SELECT format('CREATE UNIQUE INDEX uq_t31_code ON og_data.n_%s (p_code)', :tid) \gexec
ANALYZE;
SELECT pg_temp.expect('integrity', (SELECT count(*) FROM og_check_integrity())::text, '0');

\echo '=== anchored 3-hop chain: no sequential scan of og_adj ==='
SELECT pg_temp.expect('labelled chain', pg_temp.plan('MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%Seq Scan on og_adj%', 'false');
SELECT pg_temp.expect('unlabelled chain', pg_temp.plan('MATCH (a:P {p_id: 7})-[:K]->()-[:K]->()-[:K]->(d) RETURN d.p_id') LIKE '%Seq Scan on og_adj%', 'false');
SELECT pg_temp.expect('anchor bound earlier', pg_temp.plan('MATCH (a:P {p_id: 7}) MATCH (a)-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%Seq Scan on og_adj%', 'false');
SELECT pg_temp.expect('anchor by id', pg_temp.plan(format('MATCH (a)-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) WHERE id(a) = %s RETURN c.p_id', og_make_id(0, :tid, 7))) LIKE '%Seq Scan on og_adj%', 'false');
SELECT pg_temp.expect('fenced hops', (SELECT count(*) FROM regexp_matches(og_cypher_sql('f', 'MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id'), 'OFFSET 0', 'g'))::text, '3');
SELECT pg_temp.expect('two-row anchor', (SELECT count(*) FROM regexp_matches(og_cypher_sql('f', 'MATCH (a:P {pair: 4})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id'), 'OFFSET 0', 'g'))::text, '3');
SELECT pg_temp.expect('parameter on a near-unique key', (SELECT count(*) FROM regexp_matches(og_cypher_sql('f', 'MATCH (a:P {p_id: $x})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id'), 'OFFSET 0', 'g'))::text, '3');
SELECT pg_temp.expect('unique key', (SELECT count(*) FROM regexp_matches(og_cypher_sql('f', 'MATCH (a:P {code: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id'), 'OFFSET 0', 'g'))::text, '3');

\echo '=== an anchor that matches many rows is a scan: left to the planner ==='
-- Fenced, a wide anchor's hops run as nested loops over every anchor row: on
-- 50,000 nodes of degree 20, 500 anchors took 3 hops from 0.6 s to 1.9 s.
SELECT pg_temp.expect('wide anchor, 3 hops', og_cypher_sql('f', 'MATCH (a:P {grp: 0})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('wide anchor, 2 hops', og_cypher_sql('f', 'MATCH (a:P {grp: 0})-[:K]->()-[:K]->(c) RETURN count(*)') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('wide anchor by parameter', og_cypher_sql('f', 'MATCH (a:P {grp: $g})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('wide anchor bound earlier', og_cypher_sql('f', 'MATCH (a:P {grp: 0}) MATCH (a)-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('a hop past a narrow anchor', og_cypher_sql('f', 'MATCH (a:P {p_id: 7})-[:K]->(b:P) MATCH (b)-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('wide anchor = *2..2', pg_temp.rows('MATCH (a:P {grp: 0})-[:K]->()-[:K]->(c) RETURN count(*) AS n'),
                                             pg_temp.rows('MATCH (a:P {grp: 0})-[:K*2..2]->(c) RETURN count(*) AS n'));

\echo '=== a chain from a scan is left to the planner ==='
SELECT pg_temp.expect('unanchored', og_cypher_sql('f', 'MATCH (a:P)-[:K]->(b:P)-[:K]->(c:P) RETURN count(*)') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('WHERE range', og_cypher_sql('f', 'MATCH (a:P)-[:K]->(b:P)-[:K]->(c:P) WHERE a.p_id <= 100 RETURN count(*)') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('one hop', og_cypher_sql('f', 'MATCH (a:P {p_id: 7})-[:K]->(c:P) RETURN c.p_id') LIKE '%OFFSET 0%', 'false');
-- degree 12: 12^4 = 20,736 rows from one anchor — past the fan-out where
-- hashing the last hop wins, so a 4-hop chain is not fenced.
SELECT pg_temp.expect('4 hops fan out', og_cypher_sql('f', 'MATCH (a:P {p_id: 7})-[:K]->()-[:K]->()-[:K]->()-[:K]->(d) RETURN count(d)') LIKE '%OFFSET 0%', 'false');

\echo '=== a pattern that cannot be fenced asks the statistics nothing ==='
-- The anchor's rows are estimated only where the answer can change the SQL:
-- a lookup, one hop, or variable-length hops compile as before, without
-- reading pg_stats (2.4 ms a compile when they did). Counted as scans of
-- pg_statistic in this transaction, after a warm-up of each shape (the
-- catalog caches of the compile's own statements).
CREATE FUNCTION pg_temp.statreads(q text) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE b bigint; a bigint; s text;
BEGIN
    SELECT coalesce(seq_scan, 0) + coalesce(idx_scan, 0) INTO b FROM pg_stat_xact_sys_tables WHERE relid = 'pg_statistic'::regclass;
    s := og_cypher_sql('f', q);
    SELECT coalesce(seq_scan, 0) + coalesce(idx_scan, 0) INTO a FROM pg_stat_xact_sys_tables WHERE relid = 'pg_statistic'::regclass;
    RETURN a - b;
END $$;
BEGIN;
SELECT pg_temp.statreads('MATCH (a:P {p_id: 1}) RETURN a.p_id AS w1'),
       pg_temp.statreads('MATCH (a:P {p_id: 1})-[:K]->(c:P) RETURN c.p_id AS w2'),
       pg_temp.statreads('MATCH (a:P {p_id: 1})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS w3'),
       pg_temp.statreads('UNWIND $rows AS r MATCH (a:P {p_id: r.a}), (b:P {p_id: r.b}) RETURN id(a) AS w4'),
       pg_temp.statreads('MATCH (a:P {p_id: 1})-[:K*1..3]->(c:P) RETURN c.p_id AS w5') \gset warm_
SELECT pg_temp.expect('lookup reads no statistics', pg_temp.statreads('MATCH (a:P {p_id: 7}) RETURN a.p_id AS s1')::text, '0');
SELECT pg_temp.expect('two lookups read no statistics', pg_temp.statreads('UNWIND $rows AS r MATCH (a:P {p_id: r.a}), (b:P {p_id: r.b}) RETURN id(a) AS s2')::text, '0');
SELECT pg_temp.expect('one hop reads no statistics', pg_temp.statreads('MATCH (a:P {p_id: 7})-[:K]->(c:P) RETURN c.p_id AS s3')::text, '0');
SELECT pg_temp.expect('variable length reads no statistics', pg_temp.statreads('MATCH (a:P {p_id: 7})-[:K*1..3]->(c:P) RETURN c.p_id AS s4')::text, '0');
SELECT pg_temp.expect('id-pinned chain reads no statistics', pg_temp.statreads(format('MATCH (a)-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) WHERE id(a) = %s RETURN c.p_id AS s5', og_make_id(0, :tid, 7)))::text, '0');
-- (and the check sees them when they are read)
SELECT pg_temp.expect('a fenceable chain reads them', pg_temp.statreads('MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS s6') > 0, 'true');
COMMIT;
SELECT pg_temp.expect('lookup SQL unfenced', og_cypher_sql('f', 'MATCH (a:P {p_id: 7}) RETURN a.p_id') LIKE '%OFFSET 0%', 'false');

\echo '=== same answers as the trail walk and as plain SQL over og_edge ==='
SELECT pg_temp.expect('3 hops = *3..3', pg_temp.rows('MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS x'),
                                        pg_temp.rows('MATCH (a:P {p_id: 7})-[:K*3..3]->(c:P) RETURN c.p_id AS x'));
SELECT pg_temp.expect('unlabelled 3 hops = *3..3', pg_temp.rows('MATCH (a:P {p_id: 7})-[:K]->()-[:K]->()-[:K]->(d) RETURN d.p_id AS x, id(d) AS i'),
                                        pg_temp.rows('MATCH (a:P {p_id: 7})-[:K*3..3]->(d) RETURN d.p_id AS x, id(d) AS i'));
SELECT pg_temp.expect('3 hops = SQL', (SELECT count(*) FROM og_cypher('f', 'MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id'))::text,
       (SELECT count(*) FROM og_data.og_edge e1 JOIN og_data.og_edge e2 ON e2.src = e1.dst JOIN og_data.og_edge e3 ON e3.src = e2.dst
         WHERE e1.src = og_make_id(0, :tid, 7) AND e1.id <> e2.id AND e3.id <> e1.id AND e3.id <> e2.id)::text);
SELECT pg_temp.expect('2 hops = *2..2', pg_temp.rows('MATCH (a:P {p_id: 7})-[:K]->()-[:K]->(c) RETURN c.p_id AS x'),
                                        pg_temp.rows('MATCH (a:P {p_id: 7})-[:K*2..2]->(c) RETURN c.p_id AS x'));
SELECT pg_temp.expect('incoming chain', pg_temp.rows('MATCH (a:P {p_id: 7})<-[:K]-()<-[:K]-()<-[:K]-(d) RETURN d.p_id AS x'),
                                        pg_temp.rows('MATCH (a:P {p_id: 7})<-[:K*3..3]-(d) RETURN d.p_id AS x'));
SELECT pg_temp.expect('relationship variables', pg_temp.rows('MATCH (a:P {p_id: 7})-[r1:K]->()-[r2:K]->()-[r3:K]->(d) RETURN id(r1) AS a, id(r2) AS b, id(r3) AS c'),
       (SELECT md5(string_agg(r::text, ',' ORDER BY r::text)) || ' ' || count(*)
          FROM (SELECT jsonb_build_object('a', e1.id, 'b', e2.id, 'c', e3.id) r
                  FROM og_data.og_edge e1 JOIN og_data.og_edge e2 ON e2.src = e1.dst JOIN og_data.og_edge e3 ON e3.src = e2.dst
                 WHERE e1.src = og_make_id(0, :tid, 7) AND e1.id <> e2.id AND e3.id <> e1.id AND e3.id <> e2.id) x));
SELECT pg_temp.expect('OPTIONAL chain', pg_temp.rows('MATCH (a:P) WHERE a.p_id IN [7, 8] OPTIONAL MATCH (a {p_id: 7})-[:K]->()-[:K]->(c) RETURN a.p_id AS a, c.p_id AS c'),
                                        pg_temp.rows('MATCH (a:P) WHERE a.p_id IN [7, 8] OPTIONAL MATCH (a)-[:K*2..2]->(c) WHERE a.p_id = 7 RETURN a.p_id AS a, c.p_id AS c'));

\echo '=== under RLS, as an ordinary role ==='
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t31_reader') THEN CREATE ROLE og_t31_reader; END IF;
END $$;
SELECT og_grant('og_t31_reader', 'read', 'f');
SELECT og_enable_rls('f', 'P', $$p_p_id % 10 <> 0$$);
-- The statistics of a table under RLS count rows some roles cannot see, and
-- compiled SQL is shared between roles: they decide nothing there. A unique
-- index is the schema's, not the rows', and still does.
SELECT pg_temp.expect('RLS: statistics unused', og_cypher_sql('f', 'MATCH (a:P {pair: 4})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS rls') LIKE '%OFFSET 0%', 'false');
SELECT pg_temp.expect('RLS: unique key', (SELECT count(*) FROM regexp_matches(og_cypher_sql('f', 'MATCH (a:P {code: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS rls'), 'OFFSET 0', 'g'))::text, '3');
SET ROLE og_t31_reader;
SELECT pg_temp.expect('reader 3 hops = *3..3', pg_temp.rows('MATCH (a:P {p_id: 7})-[:K]->(:P)-[:K]->(:P)-[:K]->(c:P) RETURN c.p_id AS x'),
                                               pg_temp.rows('MATCH (a:P {p_id: 7})-[:K*3..3]->(c:P) RETURN c.p_id AS x'));
SELECT pg_temp.expect('reader unlabelled 3 hops = *3..3', pg_temp.rows('MATCH (a:P {p_id: 7})-[:K]->()-[:K]->()-[:K]->(d) RETURN d.p_id AS x'),
                                               pg_temp.rows('MATCH (a:P {p_id: 7})-[:K*3..3]->(d) RETURN d.p_id AS x'));
SELECT pg_temp.expect('reader sees no hidden end', (SELECT count(*) FROM og_cypher('f', 'MATCH (a:P {p_id: 7})-[:K]->()-[:K]->()-[:K]->(d) WHERE d.p_id % 10 = 0 RETURN d'))::text, '0');
RESET ROLE;
DROP OWNED BY og_t31_reader;
DROP ROLE og_t31_reader;
\echo OG_TEST_END
