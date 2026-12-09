-- Load a random graph into the REAL v1 storage tables by direct SQL.
--
--   psql -v nodes=50000 -v degree=20 -f gen_v1_bulk.sql
--
-- The engine has no bulk loader (E17: Cypher UNWIND loads 60,000 edges in
-- ~99 s), so this follows bench/csr/gen.sql: the graph, its types and its
-- properties are created through the engine's own catalog functions, and the
-- rows go straight into og_node / n_<tid> / og_edge / e_<tid> / og_adj, with
-- adjacency packed into 256-neighbour segments exactly as og_reorganize()
-- would leave them. og_id_alloc is advanced so later og_create_* calls do not
-- reuse ids. The caller checks og_check_integrity() afterwards (bench.py does).
--
-- Property `p_id` = 1..nodes is the key, as in the 12-08 standard dataset.
-- Fixed seed: two runs build the same graph.
\set ON_ERROR_STOP on

SELECT og_create_graph('g');
SELECT og_create_type('g','P','entity');
SELECT og_add_property('g','P','p_id','int');
SELECT og_add_property('g','P','name','string');
SELECT og_create_type('g','K','relation');

SELECT og_type_id('g','P') AS tid, og_type_id('g','K') AS rid \gset

INSERT INTO og_data.og_node (id, type_id)
SELECT og_make_id(0,:tid,i), :tid FROM generate_series(1,:nodes) i;

SELECT format($f$INSERT INTO og_data.n_%s (id, p_p_id, p_name)
                 SELECT og_make_id(0,%s,i), i, 'n'||i FROM generate_series(1,%s) i$f$,
              :tid, :tid, :nodes) \gexec

SELECT setseed(0.42);
CREATE TEMP TABLE e_raw AS
SELECT DISTINCT s, d FROM (
  SELECT i AS s, 1 + (floor(random() * :nodes))::int AS d
    FROM generate_series(1, :nodes) i, generate_series(1, :degree) k
) x WHERE s <> d;

INSERT INTO og_data.og_edge (id, type_id, src, dst)
SELECT og_make_id(0,:rid, row_number() OVER (ORDER BY s, d)), :rid,
       og_make_id(0,:tid, s), og_make_id(0,:tid, d) FROM e_raw;

SELECT format($f$INSERT INTO og_data.e_%s (id, src, dst)
                 SELECT id, src, dst FROM og_data.og_edge WHERE type_id = %s$f$,
              :rid, :rid) \gexec

INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
SELECT src, :rid, 'o', chunk, count(*)::int4, array_agg(dst ORDER BY id), array_agg(id ORDER BY id)
  FROM (SELECT src, dst, id,
               ((row_number() OVER (PARTITION BY src ORDER BY id)) - 1)::int4 / 256 AS chunk
          FROM og_data.og_edge WHERE type_id = :rid) x
 GROUP BY src, chunk;

INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
SELECT dst, :rid, 'i', chunk, count(*)::int4, array_agg(src ORDER BY id), array_agg(id ORDER BY id)
  FROM (SELECT src, dst, id,
               ((row_number() OVER (PARTITION BY dst ORDER BY id)) - 1)::int4 / 256 AS chunk
          FROM og_data.og_edge WHERE type_id = :rid) x
 GROUP BY dst, chunk;

INSERT INTO og_data.og_id_alloc (type_id, next_id)
SELECT :tid, :nodes + 1
ON CONFLICT (type_id) DO UPDATE SET next_id = EXCLUDED.next_id;
INSERT INTO og_data.og_id_alloc (type_id, next_id)
SELECT :rid, (SELECT count(*) FROM og_data.og_edge WHERE type_id = :rid) + 1
ON CONFLICT (type_id) DO UPDATE SET next_id = EXCLUDED.next_id;

SELECT og_create_index('g','P','p_id');
VACUUM ANALYZE;

SELECT (SELECT count(*) FROM og_data.og_node) AS nodes,
       (SELECT count(*) FROM og_data.og_edge) AS edges,
       (SELECT count(*) FROM og_data.og_adj)  AS adj_segments;
