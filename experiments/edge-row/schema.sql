-- Edge-row prototype layout (D14, storage review "관계 1행 + 커버링 인덱스").
--
-- Lives in schema `er` next to the real v1 storage in the same database, so
-- both layouts are measured on one server, one cache, one graph (mirror.sql
-- copies what the engine wrote). Plain SQL + PL/pgSQL only: nothing here
-- needs the extension, which is the point of the layout.
--
--   nodes  : one typed table per node type, as v1 has today (er.n_<tid>,
--            created by mirror.sql with the v1 table's own columns incl. __ext)
--   edges  : ONE table for every relationship type, one row per relationship.
--            Edge properties: a jsonb `__ext` column only. A real G2 would add
--            typed columns (one partition per relation type, LIST on `type`,
--            each with its declared columns); the prototype graph has no edge
--            properties on the read path, so this does not affect a timing.
--   reads  : (src, type) INCLUDE (dst, id) and (dst, type) INCLUDE (src, id) —
--            a hop is an index-only scan, no heap visit while the VM is set.
\set ON_ERROR_STOP on

DROP SCHEMA IF EXISTS er CASCADE;
CREATE SCHEMA er;

CREATE TABLE er.edge (
    id    int8 PRIMARY KEY,
    type  int4 NOT NULL,
    src   int8 NOT NULL,
    dst   int8 NOT NULL,
    __ext jsonb
);
CREATE INDEX edge_out ON er.edge (src, type) INCLUDE (dst, id);
CREATE INDEX edge_in  ON er.edge (dst, type) INCLUDE (src, id);

-- New ids for prototype writes. v1 allocates per type through one locked row
-- in og_id_alloc; a sequence is the layout's answer (no row lock, no 36-bit
-- type prefix needed because the type is a column).
CREATE SEQUENCE er.id_seq START 1000000000000;

-- Node registry for the prototype: which tables hold nodes. Filled by
-- mirror.sql; er.node (a view over all of them) is what an unlabelled pattern
-- and the visibility check of a walk read.
CREATE TABLE er.node_table (type_id int4 PRIMARY KEY, tbl regclass NOT NULL);

-- ---------------------------------------------------------------------------
-- Reachability: level-synchronous BFS in PL/pgSQL with a visited set.
-- Same contract as v1 og_reach(src, etypes, dir, minhop, maxhop): each node
-- once, at the depth it was first reached; the start node is reported once if
-- a cycle returns to it within [minhop, maxhop].
--
-- `visible_only`: the compiler sets it when a node type of the graph has RLS
-- (as v1's Compiler::visible does). Each new frontier is then filtered through
-- er.node, a security_invoker view, so a hidden node is neither returned nor
-- walked through. Edge-level policies on er.edge apply without any flag: the
-- function is SECURITY INVOKER and reads er.edge as the calling role.
-- ---------------------------------------------------------------------------
CREATE FUNCTION er.reach(start int8, etypes int4[], dir "char", minhop int, maxhop int,
                         visible_only bool DEFAULT false)
RETURNS TABLE (node int8, depth int)
LANGUAGE plpgsql STABLE AS $$
DECLARE
    frontier int8[] := ARRAY[start];
    visited  int8[] := ARRAY[start];
    cand     int8[];
    fresh    int8[];
    d        int := 0;
    start_done bool := minhop <= 0;
BEGIN
    IF minhop <= 0 THEN
        node := start; depth := 0; RETURN NEXT;
    END IF;
    WHILE d < maxhop AND cardinality(frontier) > 0 LOOP
        d := d + 1;
        SELECT array_agg(DISTINCT x) INTO cand FROM (
            SELECT e.dst AS x FROM unnest(frontier) f(n)
              JOIN er.edge e ON e.src = f.n AND (etypes IS NULL OR e.type = ANY (etypes))
             WHERE dir IN ('o', 'b')
            UNION ALL
            SELECT e.src FROM unnest(frontier) f(n)
              JOIN er.edge e ON e.dst = f.n AND (etypes IS NULL OR e.type = ANY (etypes))
             WHERE dir IN ('i', 'b')) s
         WHERE NOT visible_only OR EXISTS (SELECT 1 FROM er.node v WHERE v.id = s.x);
        EXIT WHEN cand IS NULL;
        IF NOT start_done AND d >= minhop AND start = ANY (cand) THEN
            node := start; depth := d; RETURN NEXT;
            start_done := true;
        END IF;
        SELECT array_agg(x) INTO fresh FROM (
            SELECT unnest(cand) EXCEPT SELECT unnest(visited)) s(x);
        EXIT WHEN fresh IS NULL;
        visited := visited || fresh;
        IF d >= minhop THEN
            RETURN QUERY SELECT x, d FROM unnest(fresh) x;
        END IF;
        frontier := fresh;
    END LOOP;
END
$$;

-- The same question as a recursive CTE (v1's og_reach_sql shape: UNION, no
-- path), kept to compare with the review's "재귀 CTE" column.
CREATE FUNCTION er.reach_sql(start int8, etypes int4[], minhop int, maxhop int)
RETURNS TABLE (node int8, depth int)
LANGUAGE sql STABLE AS $$
    WITH RECURSIVE walk(node, depth) AS (
        SELECT start, 0
      UNION
        SELECT e.dst, w.depth + 1
          FROM walk w
          JOIN er.edge e ON e.src = w.node AND (etypes IS NULL OR e.type = ANY (etypes))
         WHERE w.depth < maxhop
    )
    SELECT node, min(depth)::int FROM walk WHERE depth >= minhop GROUP BY node
$$;

-- Trails (edge-unique walks, the path returned): v1's og_vlp shape over the
-- edge table. An inlinable SQL function, like og_vlp, so the compiler can
-- LATERAL-join it per start row.
CREATE FUNCTION er.trails(start int8, etypes int4[], minhop int, maxhop int)
RETURNS TABLE (node int8, depth int, path int8[])
LANGUAGE sql STABLE AS $$
    WITH RECURSIVE walk(node, depth, path) AS (
        SELECT start, 0, ARRAY[]::int8[]
      UNION ALL
        SELECT e.dst, w.depth + 1, w.path || e.id
          FROM walk w
          JOIN er.edge e ON e.src = w.node AND (etypes IS NULL OR e.type = ANY (etypes))
         WHERE w.depth < maxhop
           AND NOT (e.id = ANY (w.path))
    )
    SELECT node, depth, path FROM walk WHERE depth >= minhop AND depth <= maxhop
$$;
