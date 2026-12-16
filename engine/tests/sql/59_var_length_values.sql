-- Variable-length values (D48, 2026-12-16).
--
-- Before (24ce8ad), on L {i:1} -N-> L {i:2} -N-> L {i:3} -M-> L {i:4} -N-> Q {i:5}:
--   1. `MATCH (a)-[r:N*1..3]->(b) RETURN r` gave the relationships' ids:
--      `[x IN r | x.k]` was all nulls, `type(r[0])` "type() expects a pattern
--      variable", `UNWIND r AS e RETURN e.k` null;
--   2. `MATCH p=… WITH collect(p) AS ps UNWIND ps AS q RETURN nodes(q)` gave the
--      relationship ids of q as its "nodes" (after a write clause, null);
--   3. `nodes(p)` read each node through og__node_json (an SPI execution a
--      node; same answer, slower);
--   4. `UNWIND [[1,2]] AS e MATCH (n:L {i: e[0]})` failed with `operator does
--      not exist: bigint = jsonb`; `WHERE n.i = m.a` with m.a = 'x' failed with
--      `invalid input syntax for type bigint`; `$l[1]` with `text -> integer`.
--      (A bare unwound variable, `{i: v}`, keeps its cast: a value of another
--      kind still fails it, as before.)
-- Now r is the list of the relationships as `RETURN r` of one shows them, on
-- both paths, through WITH and UNWIND, under row-level security; a path
-- unwound from collect(p) has its nodes, and nodes() of anything else is an
-- error; nodes(p) is read in the statement with the same values; a declared
-- column compared with a value typed at run time keeps its index and a value
-- of another kind matches nothing (= false, <> true, ordering null).
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.q(q text, g text DEFAULT 'vv', prm jsonb DEFAULT '{}') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text; st text; msg text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher(g, q, prm) x;
    EXCEPTION WHEN others THEN
        GET STACKED DIAGNOSTICS st = RETURNED_SQLSTATE, msg = MESSAGE_TEXT;
        r := 'ERR ' || st || ' ' || msg;
    END;
    RETURN r;
END $$;

-- `MATCH (z:Z) <mt> RETURN <ret>` four ways: read; after a write clause (the
-- write path's evaluator); through WITH after a write; after a write and a
-- read clause (compiled SQL over the carried rows).
CREATE FUNCTION pg_temp.both(what text, mt text, ret text, want text, g text DEFAULT 'vv') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q('MATCH (z:Z) ' || mt || ' RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 1 RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write, with)',
        pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 2 WITH * RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write, read)',
        pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 3 WITH * MATCH (y:Z) WHERE id(y) = id(z) RETURN ' || ret, g), want);
END $$;

CREATE FUNCTION pg_temp.plan(g text, q text, prm jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $$
DECLARE line text; out text := '';
BEGIN
    FOR line IN EXECUTE 'EXPLAIN ' || replace(og_cypher_sql(g, q), '$1', quote_literal(prm) || '::jsonb') LOOP
        out := out || line || E'\n';
    END LOOP;
    RETURN out;
END $$;

SELECT og_create_graph('vv');
SELECT og_cypher('vv', 'CREATE (:Z {t: 0}),
    (:L {i:1, s:''a'', f:1.5, b:true})-[:N {k:1}]->(:L {i:2, s:''b'', f:2.5, b:false})-[:N {k:2}]->(:L {i:3})
        -[:M {k:3}]->(:L {i:4})-[:N {k:4}]->(:Q {i:5})');

-- ---------------------------------------------------------------------------
-- 1. `[r:N*1..3]`: r is the list of the relationships.
SELECT pg_temp.both('typed', 'MATCH (a:L {i:1})-[r:N*1..3]->(b)',
    'b.i, size(r) AS s, [x IN r | x.k] AS ks, r[0].k AS f, last(r).k AS l, type(r[0]) AS t ORDER BY b.i',
    '{"f": 1, "l": 1, "s": 1, "t": "N", "ks": [1], "b.i": 2} {"f": 1, "l": 2, "s": 2, "t": "N", "ks": [1, 2], "b.i": 3}');
SELECT pg_temp.both('untyped', 'MATCH (a:L {i:1})-[r*1..4]->(b)',
    'b.i, [x IN r | x.k] AS ks, [x IN r | type(x)] AS ts ORDER BY b.i',
    '{"ks": [1], "ts": ["N"], "b.i": 2} {"ks": [1, 2], "ts": ["N", "N"], "b.i": 3} '
    '{"ks": [1, 2, 3], "ts": ["N", "N", "M"], "b.i": 4} {"ks": [1, 2, 3, 4], "ts": ["N", "N", "M", "N"], "b.i": 5}');
SELECT pg_temp.both('reversed', 'MATCH (a:L {i:3})<-[r*1..2]-(b)', 'b.i, [x IN r | x.k] AS ks ORDER BY b.i',
    '{"ks": [2, 1], "b.i": 1} {"ks": [2], "b.i": 2}');
SELECT pg_temp.both('undirected', 'MATCH (a:L {i:3})-[r*1..2]-(b)', 'b.i, [x IN r | x.k] AS ks ORDER BY b.i',
    '{"ks": [2, 1], "b.i": 1} {"ks": [2], "b.i": 2} {"ks": [3], "b.i": 4} {"ks": [3, 4], "b.i": 5}');
SELECT pg_temp.both('ends', 'MATCH (a:L {i:1})-[r:N*2]->(b)',
    '[x IN r | x._src] + [last(r)._dst] = [id(a), r[1]._src, id(b)] AS chained',
    '{"chained": true}');
SELECT pg_temp.both('UNWIND r', 'MATCH (a:L {i:1})-[r*1..4]->(b:Q) UNWIND r AS e', 'e.k AS k, type(e) AS t ORDER BY k',
    '{"k": 1, "t": "N"} {"k": 2, "t": "N"} {"k": 3, "t": "M"} {"k": 4, "t": "N"}');
SELECT pg_temp.both('WITH r', 'MATCH (a:L {i:1})-[r:N*1..2]->(b) WITH z, b, r WHERE size(r) > 1',
    'b.i, [x IN r | x.k] AS ks', '{"ks": [1, 2], "b.i": 3}');
SELECT pg_temp.both('*0..1', 'MATCH (a:L {i:3})-[r:M*0..1]->(b)', 'b.i, r, size(r) AS s ORDER BY b.i',
    '{"r": [], "s": 0, "b.i": 3} ' || (SELECT replace(pg_temp.q('MATCH (a:L {i:3})-[s:M]->(b) RETURN [s] AS r, 1 AS s, b.i'), '}', '}')));
SELECT pg_temp.both('optional', 'MATCH (a:Q) OPTIONAL MATCH (a)-[r:N*1..3]->(b)', 'r, size(r) AS s',
    '{"r": null, "s": null}');
-- Each element is the relationship as `RETURN r` of one shows it.
SELECT pg_temp.expect('element value',
    pg_temp.q('MATCH (a:L {i:2})-[r:N*1]->(b) RETURN r[0] AS x'),
    pg_temp.q('MATCH (a:L {i:2})-[s:N]->(b) RETURN s AS x'));
SELECT pg_temp.expect('path and r agree',
    pg_temp.q('MATCH p=(a:L {i:1})-[r*1..4]->(b) RETURN relationships(p) = r AS a, [x IN r | id(x)] = p AS b'),
    '{"a": true, "b": true} {"a": true, "b": true} {"a": true, "b": true} {"a": true, "b": true}');

-- ---------------------------------------------------------------------------
-- 2. nodes() of a path unwound from collect(p): as nodes(p) before collect.
SELECT pg_temp.expect('collect, read',
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps UNWIND ps AS q
               RETURN q, [n IN nodes(q) | n.i] AS ns, [r IN relationships(q) | r.k] AS rs ORDER BY length(q)'),
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b)
               RETURN p AS q, [n IN nodes(p) | n.i] AS ns, [r IN relationships(p) | r.k] AS rs ORDER BY length(p)'));
SELECT pg_temp.expect('collect, read, values',
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps UNWIND ps AS q RETURN q, [n IN nodes(q) | n.i] AS ns ORDER BY length(q)'),
    '{"q": [], "ns": [1]} {"q": [' || (SELECT og_cypher('vv', 'MATCH (:L {i:1})-[r:N]->() RETURN id(r) AS x')->>'x') || '], "ns": [1, 2]} '
    || pg_temp.q('MATCH (:L {i:1})-[r1:N]->()-[r2:N]->() RETURN [id(r1), id(r2)] AS q, [1, 2, 3] AS ns'));
SELECT pg_temp.expect('collect, undirected start kept',
    pg_temp.q('MATCH p=(a:L {i:2})-[:N*1]-(b) WITH a, collect(p) AS ps WITH ps UNWIND ps AS q RETURN [n IN nodes(q) | n.i] AS ns ORDER BY ns'),
    '{"ns": [2, 1]} {"ns": [2, 3]}');
SELECT pg_temp.expect('collect DISTINCT', pg_temp.q('MATCH p=(a:L {i:1})-[:N*1..2]->(b) MATCH (c:L) WITH collect(DISTINCT p) AS ps
    UNWIND ps AS q RETURN count(*) AS c, max(size(nodes(q))) AS m'), '{"c": 2, "m": 3}');
SELECT pg_temp.expect('the list is the paths', pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps RETURN size(ps) AS n, ps[2] = ps[2] AS x'),
    '{"n": 3, "x": true}');
SELECT pg_temp.expect('collect, write then unwind',
    pg_temp.q('MATCH (z:Z) MATCH p=(a:L {i:1})-[:N*0..2]->(b) SET z.t = 4 WITH collect(p) AS ps UNWIND ps AS q
               RETURN q, [n IN nodes(q) | n.i] AS ns ORDER BY length(q)'),
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps UNWIND ps AS q RETURN q, [n IN nodes(q) | n.i] AS ns ORDER BY length(q)'));
SELECT pg_temp.expect('collect, carried through a write',
    pg_temp.q('MATCH (z:Z) MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH z, collect(p) AS ps SET z.t = 5 WITH ps UNWIND ps AS q
               RETURN q, [n IN nodes(q) | n.i] AS ns ORDER BY length(q)'),
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps UNWIND ps AS q RETURN q, [n IN nodes(q) | n.i] AS ns ORDER BY length(q)'));
SELECT pg_temp.expect('collect, write, list returned',
    pg_temp.q('MATCH (z:Z) MATCH p=(a:L {i:1})-[:N*0..2]->(b) SET z.t = 6 WITH collect(p) AS ps RETURN ps, size(ps) AS n'),
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH collect(p) AS ps RETURN ps, size(ps) AS n'));
-- Any other way out of the list: an error, not the relationship ids.
SELECT pg_temp.expect('nodes of an element, read',
    left(pg_temp.q('MATCH p=(a:L {i:1})-[:N*1..2]->(b) WITH collect(p) AS ps RETURN [x IN ps | nodes(x)] AS n'), 40),
    'ERR XX000 cypher error: nodes() takes a ');
SELECT pg_temp.expect('nodes of an element, write',
    left(pg_temp.q('MATCH (z:Z) MATCH p=(a:L {i:1})-[:N*1..2]->(b) SET z.t = 7 WITH collect(p) AS ps RETURN [x IN ps | nodes(x)] AS n'), 49),
    'ERR 22000 Cypher type error: nodes() takes a path');
SELECT pg_temp.both('nodes(null)', 'MATCH (a:Q) OPTIONAL MATCH p=(a)-[:N]->(b)', 'nodes(p) AS n', '{"n": null}');

-- ---------------------------------------------------------------------------
-- 3. nodes(p): each node as `RETURN n` gives it, of any type, any direction.
SELECT pg_temp.both('nodes out', 'MATCH p=(a:L {i:3})-[*1..2]->(b)', 'nodes(p) AS ns ORDER BY length(p)',
    replace(replace(pg_temp.q('MATCH (a:L {i:3}), (m:L {i:4}), (q:Q) RETURN [a, m] AS ns, [a, m, q] AS ns2'),
        ', "ns2": ', '} {"ns": '), '{"ns": [{', '{"ns": [{'));
SELECT pg_temp.both('nodes in', 'MATCH p=(a:Q)<-[*1..2]-(b)', 'nodes(p) AS ns ORDER BY length(p)',
    replace(pg_temp.q('MATCH (a:L {i:3}), (m:L {i:4}), (q:Q) RETURN [q, m] AS ns, [q, m, a] AS ns2'), ', "ns2": ', '} {"ns": '));
SELECT pg_temp.both('nodes undirected', 'MATCH p=(a:L {i:4})-[*2]-(b)', 'nodes(p) AS ns ORDER BY b.i',
    replace(pg_temp.q('MATCH (a:L {i:3}), (m:L {i:4}), (l:L {i:2}) RETURN [m, a, l] AS ns'), '}}', '}}'));
SELECT pg_temp.both('nodes mixed', 'MATCH p=(a:L {i:2})-[:N]->(c)-[*1..2]->(b:L)', '[n IN nodes(p) | n.i] AS ns, [n IN nodes(p) | labels(n)] AS ls',
    '{"ls": [["L"], ["L"], ["L"]], "ns": [2, 3, 4]}');
SELECT pg_temp.both('nodes optional', 'MATCH (a:Q) OPTIONAL MATCH p=(a)-[*1..2]->(b)', 'nodes(p) AS ns', '{"ns": null}');

-- ---------------------------------------------------------------------------
-- 4. A declared column against a value typed at run time.
SELECT pg_temp.both('inline e[0]', 'UNWIND [[1, 2]] AS e MATCH (n:L {i: e[0]})', 'n.i', '{"n.i": 1}');
SELECT pg_temp.both('inline m.a, head, last', 'UNWIND [{a: 2, l: [3, 4]}] AS m MATCH (n:L) WHERE n.i = m.a OR n.i = head(m.l) OR n.i = last(m.l)',
    'n.i ORDER BY n.i', '{"n.i": 2} {"n.i": 3} {"n.i": 4}');
SELECT pg_temp.both('inline coalesce', 'UNWIND [[1, 2]] AS e MATCH (n:L {i: coalesce(e[5], e[1])})', 'n.i', '{"n.i": 2}');
SELECT pg_temp.both('relationship inline', 'UNWIND [[1, 2]] AS e MATCH (a:L)-[r:N {k: e[1]}]->(b)', 'b.i', '{"b.i": 3}');
SELECT pg_temp.expect('parameter element', pg_temp.q('MATCH (n:L {i: $l[1]}) RETURN n.i', 'vv', '{"l": [3, 4]}'), '{"n.i": 4}');
SELECT pg_temp.expect('parameter key', pg_temp.q('MATCH (n:L) WHERE n.i = $m.a RETURN n.i', 'vv', '{"m": {"a": 2}}'), '{"n.i": 2}');
SELECT pg_temp.expect('parameter key, other kind', pg_temp.q('MATCH (n:L) WHERE n.i = $m.a RETURN n.i', 'vv', '{"m": {"a": "x"}}'), '');
-- Another kind: = false, <> true, ordering null; 2.0 is 2; 2.5 lies between.
SELECT pg_temp.both('kinds', 'UNWIND [[''x''], [2], [2.0], [2.5], [null], [[2]], [true]] AS e MATCH (n:L {i: 2})',
    'e[0] AS v, n.i = e[0] AS eq, n.i <> e[0] AS ne, n.i < e[0] AS lt, n.i <= e[0] AS le, n.i > e[0] AS gt, n.i >= e[0] AS ge',
    '{"v": "x", "eq": false, "ge": null, "gt": null, "le": null, "lt": null, "ne": true} '
    '{"v": 2, "eq": true, "ge": true, "gt": false, "le": true, "lt": false, "ne": false} '
    '{"v": 2.0, "eq": true, "ge": true, "gt": false, "le": true, "lt": false, "ne": false} '
    '{"v": 2.5, "eq": false, "ge": false, "gt": false, "le": true, "lt": true, "ne": true} '
    '{"v": null, "eq": null, "ge": null, "gt": null, "le": null, "lt": null, "ne": null} '
    '{"v": [2], "eq": false, "ge": null, "gt": null, "le": null, "lt": null, "ne": true} '
    '{"v": true, "eq": false, "ge": null, "gt": null, "le": null, "lt": null, "ne": true}');
SELECT pg_temp.both('filters', 'UNWIND [[''x'', 2.5, 1e30, -1e30]] AS e MATCH (n:L)',
    'count(CASE WHEN n.i = e[0] THEN 1 END) AS eq, count(CASE WHEN NOT (n.i = e[0]) THEN 1 END) AS neq, '
    'count(CASE WHEN n.i < e[1] THEN 1 END) AS lt, count(CASE WHEN n.i > e[1] THEN 1 END) AS gt, '
    'count(CASE WHEN n.i < e[2] THEN 1 END) AS big, count(CASE WHEN n.i > e[3] THEN 1 END) AS small, '
    'count(CASE WHEN n.i < e[3] THEN 1 END) AS none',
    '{"eq": 0, "gt": 2, "lt": 2, "big": 4, "neq": 4, "none": 0, "small": 4}');
SELECT pg_temp.both('where filters', 'UNWIND [[''x'', 2.5, 1e30, -1e30]] AS e MATCH (n:L) WHERE n.i < e[1] AND NOT n.i = e[0] AND n.i > e[3] AND n.i <= e[2]',
    'n.i ORDER BY n.i', '{"n.i": 1} {"n.i": 2}');
SELECT pg_temp.both('other columns', 'UNWIND [[''a'', 1, 1.5, true]] AS e MATCH (n:L)',
    'n.i, n.s = e[0] AS s, n.s = e[1] AS sn, n.f = e[2] AS f, n.f < e[1] AS fl, n.b = e[3] AS b, n.b = e[0] AS bs ORDER BY n.i LIMIT 2',
    '{"b": true, "f": true, "s": true, "bs": false, "fl": false, "sn": false, "n.i": 1} '
    '{"b": false, "f": false, "s": false, "bs": false, "fl": false, "sn": false, "n.i": 2}');
SELECT pg_temp.both('no match, no error', 'UNWIND [[''x'', 2]] AS e MATCH (n:L {i: e[0]})', 'n.i', '');

-- An index on the column serves these comparisons.
SELECT og_create_graph('vi');
SELECT og_cypher('vi', 'UNWIND range(1, 3000) AS i CREATE (:B {k: i, s: ''s'' + i})');
SELECT og_cypher('vi', 'CREATE INDEX vi_k FOR (n:B) ON (n.k)');
SELECT og_cypher('vi', 'CREATE INDEX vi_s FOR (n:B) ON (n.s)');
ANALYZE;
-- (Few rows: the planner may well prefer a scan; with scans and hash joins
-- priced out, a comparison the index cannot serve still shows a Seq Scan.)
BEGIN;
SET LOCAL enable_seqscan = off;
SET LOCAL enable_hashjoin = off;
SET LOCAL enable_mergejoin = off;
DO $$
DECLARE q text; p text;
BEGIN
    FOREACH q IN ARRAY ARRAY[
        'UNWIND [[7, 2]] AS e MATCH (n:B {k: e[0]}) RETURN n.k',
        'UNWIND [{a: 7}] AS m MATCH (n:B) WHERE n.k = m.a RETURN n.k',
        'UNWIND [{a: 7}] AS m MATCH (n:B) WHERE n.k < m.a RETURN n.k',
        'UNWIND [[''s7'']] AS e MATCH (n:B) WHERE n.s = head(e) RETURN n.k',
        'MATCH (n:B) WHERE n.k = $l[1] RETURN n.k'] LOOP
        p := pg_temp.plan('vi', q, '{"l": [1, 7]}');
        IF p NOT LIKE '%Index%on n_%' OR p LIKE '%Seq Scan on n_%' THEN
            RAISE EXCEPTION 'no index for %: %', q, p;
        END IF;
    END LOOP;
END $$;
COMMIT;
SELECT pg_temp.expect('indexed answers', pg_temp.q('UNWIND [[7, ''x'', 7.5]] AS e MATCH (n:B) WHERE n.k = e[0] OR n.k = e[1] OR n.k < e[2] AND n.k > 5 RETURN n.k ORDER BY n.k', 'vi'),
    '{"n.k": 6} {"n.k": 7}');

-- ---------------------------------------------------------------------------
-- 5. Row-level security: nothing of a hidden node in r, nodes(p), collected paths.
-- P 1 -> 10 -> 3, 1 -> 2 -> 3, 3 -> 4, 1 -> 20; p_id % 10 = 0 is hidden.
SELECT og_create_graph('vr');
SELECT og_cypher('vr', 'CREATE (:Z {t: 0})');
SELECT og_cypher('vr', 'UNWIND [1, 2, 3, 4, 10, 20] AS i CREATE (:P {p_id: i})');
SELECT og_cypher('vr', 'UNWIND [{s:1,d:10},{s:10,d:3},{s:1,d:2},{s:2,d:3},{s:3,d:4},{s:1,d:20}] AS e
                         MATCH (a:P {p_id: e.s}), (b:P {p_id: e.d}) CREATE (a)-[:K {w: e.s * 100 + e.d}]->(b)');
SELECT og_enable_rls('vr', 'P', 'p_p_id % 10 <> 0');
DROP ROLE IF EXISTS og_t59_reader;
CREATE ROLE og_t59_reader;
SELECT og_grant('og_t59_reader', 'read', 'vr');
SELECT og_grant('og_t59_reader', 'write', 'vr');
GRANT EXECUTE ON FUNCTION pg_temp.q(text, text, jsonb), pg_temp.expect(text, text, text),
      pg_temp.both(text, text, text, text, text) TO og_t59_reader;
SELECT pg_temp.both('owner r', 'MATCH (a:P {p_id: 1})-[r:K*1..3]->(b:P {p_id: 3})', '[x IN r | x.w] AS ws ORDER BY ws',
    '{"ws": [102, 203]} {"ws": [110, 1003]}', 'vr');
CREATE TEMP TABLE hidden AS
  SELECT (og_cypher('vr', 'MATCH (h:P) WHERE h.p_id % 10 = 0 RETURN collect(id(h)) AS ids')->'ids') AS ids;
GRANT SELECT ON hidden TO og_t59_reader;

SET ROLE og_t59_reader;
SELECT pg_temp.both('reader r', 'MATCH (a:P {p_id: 1})-[r:K*1..3]->(b)', 'b.p_id, [x IN r | x.w] AS ws ORDER BY b.p_id',
    '{"ws": [102], "b.p_id": 2} {"ws": [102, 203], "b.p_id": 3} {"ws": [102, 203, 304], "b.p_id": 4}', 'vr');
SELECT pg_temp.both('reader undirected r', 'MATCH (a:P {p_id: 3})-[r:K*1..2]-(b)', 'b.p_id, [x IN r | x.w] AS ws ORDER BY b.p_id',
    '{"ws": [203, 102], "b.p_id": 1} {"ws": [203], "b.p_id": 2} {"ws": [304], "b.p_id": 4}', 'vr');
SELECT pg_temp.both('reader collected', 'MATCH p=(a:P {p_id: 1})-[:K*1..3]->(b) WITH z, collect(p) AS ps', 'size(ps) AS n', '{"n": 3}', 'vr');
SELECT pg_temp.expect('reader unwound', pg_temp.q('MATCH p=(a:P {p_id: 1})-[:K*1..3]->(b) WITH collect(p) AS ps UNWIND ps AS q
    RETURN [n IN nodes(q) | n.p_id] AS ns ORDER BY size(ns)', 'vr'), '{"ns": [1, 2]} {"ns": [1, 2, 3]} {"ns": [1, 2, 3, 4]}');
SELECT pg_temp.expect('reader: no hidden id',
    (SELECT count(*)::text FROM og_cypher('vr', 'MATCH p=(a)-[r:K*0..3]-(b)
                    RETURN r, nodes(p) AS ns, [x IN r | [x._src, x._dst]] AS rs') x,
            hidden h, jsonb_array_elements(h.ids) i
      WHERE x::text LIKE '%' || i::text || '%'), '0');
SELECT pg_temp.expect('reader: nothing null', pg_temp.q('MATCH p=(a)-[r:K*0..3]-(b)
    RETURN sum(size([n IN nodes(p) WHERE n IS NULL])) + sum(size([x IN r WHERE x IS NULL])) AS x, count(*) AS c', 'vr'),
    '{"c": 17, "x": 0}');
RESET ROLE;

\echo OG_TEST_END
