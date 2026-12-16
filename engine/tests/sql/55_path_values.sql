-- Path values: variable-length paths and unmatched OPTIONAL paths (D47, 2026-12-16).
--
-- Before (e2efc98), on L {i:1} -> L {i:2} -> L {i:3}:
--   * `MATCH p=(a:L {i:1})-[:N*1..3]->(b) RETURN length(p)` was 1 for both
--     paths (E22): the variable-length hop's relationships were nested as one
--     element, `p` was `[[e1, e2]]`;
--   * `MATCH (a:L {i:3}) OPTIONAL MATCH p=(a)-[:N]->(b) RETURN p, length(p)`
--     gave `[null]` and 1 (E30);
--   * `nodes(p)` returned the relationship ids (and null after a write
--     clause), `relationships(p)` the ids.
-- Now `p` is the flat array of the path's relationship ids (the format a
-- fixed-length path always had), `length(p)` the number of relationships,
-- `nodes(p)` / `relationships(p)` the path's nodes and relationships in
-- order, as `RETURN n` / `RETURN r` give them; an unmatched OPTIONAL path is
-- null, and so are its length, nodes and relationships. A path keeps its
-- nodes through WITH, after a write clause (the evaluator) and after a write
-- and a read clause (compiled SQL again). Under row-level security a path
-- through a hidden node is not there, and nothing of it shows.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.q(q text, g text DEFAULT 'pv') RETURNS text
LANGUAGE plpgsql AS $$
DECLARE r text; st text; msg text;
BEGIN
    BEGIN
        SELECT coalesce(string_agg(x::text, ' '), '') INTO r FROM og_cypher(g, q) x;
    EXCEPTION WHEN others THEN
        GET STACKED DIAGNOSTICS st = RETURNED_SQLSTATE, msg = MESSAGE_TEXT;
        r := 'ERR ' || st || ' ' || msg;
    END;
    RETURN r;
END $$;

-- `MATCH (z:Z) <mt> RETURN <ret>` four ways: read; after a write clause (the
-- write path's evaluator); through WITH after a write; after a write and a
-- read clause (compiled SQL over the carried rows).
CREATE FUNCTION pg_temp.both(what text, mt text, ret text, want text, g text DEFAULT 'pv') RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_temp.expect(what || ' (read)', pg_temp.q('MATCH (z:Z) ' || mt || ' RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write)', pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 1 RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write, with)',
        pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 2 WITH * RETURN ' || ret, g), want);
    PERFORM pg_temp.expect(what || ' (write, read)',
        pg_temp.q('MATCH (z:Z) ' || mt || ' SET z.t = 3 WITH * MATCH (y:Z) WHERE id(y) = id(z) RETURN ' || ret, g), want);
END $$;

-- L 1 -> 2 -> 3 -> 4, and Z, the node the write clauses touch.
SELECT og_create_graph('pv');
SELECT og_cypher('pv', 'CREATE (:Z {t: 0}), (:L {i:1})-[:N]->(:L {i:2})-[:N]->(:L {i:3})-[:N]->(:L {i:4})');

-- ---------------------------------------------------------------------------
-- The observed cases.
SELECT pg_temp.both('E22 *1..3', 'MATCH p=(a:L {i:1})-[:N*1..3]->(b)', 'b.i, length(p) ORDER BY b.i',
    '{"b.i": 2, "length(p)": 1} {"b.i": 3, "length(p)": 2} {"b.i": 4, "length(p)": 3}');
SELECT pg_temp.both('E30 fixed', 'MATCH (a:L {i:4}) OPTIONAL MATCH p=(a)-[:N]->(b)',
    'p, length(p), nodes(p), relationships(p)',
    '{"p": null, "nodes(p)": null, "length(p)": null, "relationships(p)": null}');

-- ---------------------------------------------------------------------------
-- 1. The value of a variable-length path: its relationships, spliced in.
SELECT pg_temp.expect('p is flat',
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*2]->(b) RETURN size(p) AS s, [x IN p | size([y IN p WHERE y = x])] AS each'),
    '{"s": 2, "each": [1, 1]}');
SELECT pg_temp.expect('p is the relationships',
    pg_temp.q('MATCH p=(a:L {i:1})-[:N*2]->(b) MATCH (a)-[r1:N]->(m)-[r2:N]->(b) RETURN p = [id(r1), id(r2)] AS same'),
    '{"same": true}');
SELECT pg_temp.expect('fixed p unchanged',
    pg_temp.q('MATCH p=(a:L {i:1})-[r1:N]->(m)-[r2:N]->(b) RETURN p = [id(r1), id(r2)] AS same, length(p) AS l'),
    '{"l": 2, "same": true}');

-- nodes(p) and relationships(p), in order, of every shape.
SELECT pg_temp.both('*', 'MATCH p=(a:L {i:2})-[:N*]->(b)',
    '[n IN nodes(p) | n.i] AS ns, [r IN relationships(p) | r._src] + [last([r IN relationships(p) | r._dst])] = [n IN nodes(p) | id(n)] AS chained ORDER BY length(p)',
    '{"ns": [2, 3], "chained": true} {"ns": [2, 3, 4], "chained": true}');
SELECT pg_temp.both('*1..3 nodes', 'MATCH p=(a:L {i:1})-[:N*1..3]->(b)', '[n IN nodes(p) | n.i] AS ns ORDER BY b.i',
    '{"ns": [1, 2]} {"ns": [1, 2, 3]} {"ns": [1, 2, 3, 4]}');
SELECT pg_temp.both('*0..2', 'MATCH p=(a:L {i:1})-[:N*0..2]->(b)',
    'b.i, length(p), [n IN nodes(p) | n.i] AS ns, size(relationships(p)) AS r, p = [] AS empty ORDER BY b.i',
    '{"r": 0, "ns": [1], "b.i": 1, "empty": true, "length(p)": 0} '
    '{"r": 1, "ns": [1, 2], "b.i": 2, "empty": false, "length(p)": 1} '
    '{"r": 2, "ns": [1, 2, 3], "b.i": 3, "empty": false, "length(p)": 2}');
SELECT pg_temp.both('reversed', 'MATCH p=(a:L {i:3})<-[:N*]-(b)', '[n IN nodes(p) | n.i] AS ns ORDER BY length(p)',
    '{"ns": [3, 2]} {"ns": [3, 2, 1]}');
SELECT pg_temp.both('undirected', 'MATCH p=(a:L {i:2})-[:N*1..2]-(b)',
    'length(p) AS l, [n IN nodes(p) | n.i] AS ns ORDER BY l, b.i',
    '{"l": 1, "ns": [2, 1]} {"l": 1, "ns": [2, 3]} {"l": 2, "ns": [2, 3, 4]}');
SELECT pg_temp.both('fixed then variable', 'MATCH p=(a:L {i:1})-[:N]->(x)-[:N*1..2]->(b)',
    'length(p) AS l, [n IN nodes(p) | n.i] AS ns ORDER BY l', '{"l": 2, "ns": [1, 2, 3]} {"l": 3, "ns": [1, 2, 3, 4]}');
SELECT pg_temp.both('variable then fixed', 'MATCH p=(a:L {i:1})-[:N*0..1]->(x)-[:N]->(b)',
    'length(p) AS l, [n IN nodes(p) | n.i] AS ns ORDER BY l', '{"l": 1, "ns": [1, 2]} {"l": 2, "ns": [1, 2, 3]}');
SELECT pg_temp.both('one node', 'MATCH p=(a:L {i:4})', 'p, length(p), [n IN nodes(p) | n.i] AS ns, relationships(p)',
    '{"p": [], "ns": [4], "length(p)": 0, "relationships(p)": []}');
SELECT pg_temp.both('WHERE length(p)', 'MATCH p=(a:L {i:1})-[:N*]->(b) WHERE length(p) > 1', 'b.i ORDER BY b.i',
    '{"b.i": 3} {"b.i": 4}');
SELECT pg_temp.both('ORDER BY length(p)', 'MATCH p=(a:L)-[:N*]->(b:L {i:4})', 'a.i, length(p) ORDER BY length(p) DESC',
    '{"a.i": 1, "length(p)": 3} {"a.i": 2, "length(p)": 2} {"a.i": 3, "length(p)": 1}');
SELECT pg_temp.both('collect(p)', 'MATCH p=(a:L {i:2})-[:N*]->(b)', 'collect(size(p)) AS ls, size(collect(p)) AS n',
    '{"n": 2, "ls": [1, 2]}');
SELECT pg_temp.both('WITH p', 'MATCH p=(a:L {i:1})-[:N*0..2]->(b) WITH z, p, b WHERE length(p) >= 1',
    'length(p) AS l, [n IN nodes(p) | n.i] AS ns, [r IN relationships(p) | type(r)] AS ts ORDER BY l',
    '{"l": 1, "ns": [1, 2], "ts": ["N"]} {"l": 2, "ns": [1, 2, 3], "ts": ["N", "N"]}');
SELECT pg_temp.both('WITH DISTINCT p', 'MATCH p=(a:L {i:3})-[:N*0..1]-(b) WITH DISTINCT z, p',
    '[n IN nodes(p) | n.i] AS ns ORDER BY length(p), last(p)', '{"ns": [3]} {"ns": [3, 2]} {"ns": [3, 4]}');
SELECT pg_temp.both('node values', 'MATCH p=(a:L {i:3})-[:N*1]->(b)',
    '[n IN nodes(p) | keys(n)] AS ks, [n IN nodes(p) | labels(n)] AS ls, [r IN relationships(p) | id(r)] = p AS ids',
    '{"ks": [["i"], ["i"]], "ls": [["L"], ["L"]], "ids": true}');
-- The cap of `*` applies to paths as before.
SET og.max_var_length = 2;
SELECT pg_temp.expect('capped', pg_temp.q('MATCH p=(a:L {i:1})-[:N*]->(b) RETURN max(length(p)) AS m, count(*) AS c'),
    '{"c": 2, "m": 2}');
RESET og.max_var_length;

-- ---------------------------------------------------------------------------
-- 2. An OPTIONAL path that matched nothing is null.
SELECT pg_temp.both('optional *', 'MATCH (a:L {i:4}) OPTIONAL MATCH p=(a)-[:N*]->(b)',
    'p, length(p), nodes(p), relationships(p)',
    '{"p": null, "nodes(p)": null, "length(p)": null, "relationships(p)": null}');
SELECT pg_temp.both('optional *0..1 matched', 'MATCH (a:L {i:4}) OPTIONAL MATCH p=(a)-[:N*0..1]->(b)',
    'p, [n IN nodes(p) | n.i] AS ns', '{"p": [], "ns": [4]}');
SELECT pg_temp.both('optional, labelled end', 'MATCH (a:L {i:1}) OPTIONAL MATCH p=(a)-[:N]->(b:Z)',
    'p, nodes(p), p IS NULL AS none', '{"p": null, "none": true, "nodes(p)": null}');
SELECT pg_temp.both('optional, matched', 'MATCH (a:L {i:3}) OPTIONAL MATCH p=(a)-[:N]->(b)',
    'length(p), [n IN nodes(p) | n.i] AS ns', '{"ns": [3, 4], "length(p)": 1}');
SELECT pg_temp.both('optional through WITH', 'MATCH (a:L {i:4}) OPTIONAL MATCH p=(a)-[:N*]->(b) WITH z, p',
    'p, length(p), nodes(p), count(p) AS c', '{"c": 0, "p": null, "nodes(p)": null, "length(p)": null}');
SELECT pg_temp.both('optional, no rel type', 'MATCH (a:L {i:1}) OPTIONAL MATCH p=(a)-[:NOPE*]->(b)',
    'p, length(p)', '{"p": null, "length(p)": null}');

-- ---------------------------------------------------------------------------
-- 3. Row-level security: a path through a hidden node is not there.
-- P 1 -> 10 -> 3, 1 -> 2 -> 3, 3 -> 4, 1 -> 20; p_id % 10 = 0 is hidden.
SELECT og_create_graph('pr');
SELECT og_cypher('pr', 'CREATE (:Z {t: 0})');
SELECT og_cypher('pr', 'UNWIND [1, 2, 3, 4, 10, 20] AS i CREATE (:P {p_id: i})');
SELECT og_cypher('pr', 'UNWIND [{s:1,d:10},{s:10,d:3},{s:1,d:2},{s:2,d:3},{s:3,d:4},{s:1,d:20}] AS e
                         MATCH (a:P {p_id: e.s}), (b:P {p_id: e.d}) CREATE (a)-[:K]->(b)');
SELECT og_enable_rls('pr', 'P', 'p_p_id % 10 <> 0');
DROP ROLE IF EXISTS og_t55_reader;
CREATE ROLE og_t55_reader;
SELECT og_grant('og_t55_reader', 'read', 'pr');
SELECT og_grant('og_t55_reader', 'write', 'pr');
GRANT EXECUTE ON FUNCTION pg_temp.q(text, text), pg_temp.expect(text, text, text),
      pg_temp.both(text, text, text, text, text) TO og_t55_reader;

-- The owner sees both ways from 1 to 3; ids of the paths for the reader's checks.
SELECT pg_temp.both('owner', 'MATCH p=(a:P {p_id: 1})-[:K*1..3]->(b:P {p_id: 3})',
    '[n IN nodes(p) | n.p_id] AS ns ORDER BY last(p)', '{"ns": [1, 10, 3]} {"ns": [1, 2, 3]}', 'pr');
CREATE TEMP TABLE hidden AS
  SELECT (og_cypher('pr', 'MATCH (h:P) WHERE h.p_id % 10 = 0 RETURN collect(id(h)) AS ids')->'ids') AS ids;
GRANT SELECT ON hidden TO og_t55_reader;

SET ROLE og_t55_reader;
SELECT pg_temp.both('reader var-length', 'MATCH p=(a:P {p_id: 1})-[:K*1..3]->(b:P {p_id: 3})',
    '[n IN nodes(p) | n.p_id] AS ns, length(p) AS l, [r IN relationships(p) | r._src] + [last([r IN relationships(p) | r._dst])] = [n IN nodes(p) | id(n)] AS chained',
    '{"l": 2, "ns": [1, 2, 3], "chained": true}', 'pr');
SELECT pg_temp.both('reader unlabelled end', 'MATCH p=(a:P {p_id: 1})-[:K*]->(b)',
    '[n IN nodes(p) | n.p_id] AS ns ORDER BY length(p)',
    '{"ns": [1, 2]} {"ns": [1, 2, 3]} {"ns": [1, 2, 3, 4]}', 'pr');
SELECT pg_temp.both('reader undirected', 'MATCH p=(a:P {p_id: 3})-[:K*1..2]-(b)',
    '[n IN nodes(p) | n.p_id] AS ns ORDER BY length(p), b.p_id',
    '{"ns": [3, 2]} {"ns": [3, 4]} {"ns": [3, 2, 1]}', 'pr');
SELECT pg_temp.both('reader fixed, anonymous interior', 'MATCH p=(a:P {p_id: 1})-[:K]->()-[:K]->(b)',
    '[n IN nodes(p) | n.p_id] AS ns, length(p) AS l', '{"l": 2, "ns": [1, 2, 3]}', 'pr');
SELECT pg_temp.both('reader optional to hidden', 'MATCH (a:P {p_id: 1}) OPTIONAL MATCH p=(a)-[:K]->(b:P {p_id: 20})',
    'p, nodes(p), relationships(p), length(p)',
    '{"p": null, "nodes(p)": null, "length(p)": null, "relationships(p)": null}', 'pr');
SELECT pg_temp.both('reader count', 'MATCH p=(a:P)-[:K*0..3]->(b)',
    'count(p) AS c, sum(length(p)) AS l, max(size(nodes(p))) AS m', '{"c": 10, "l": 10, "m": 4}', 'pr');
-- No hidden id anywhere in any path value, node list or relationship list.
SELECT pg_temp.expect('reader: no hidden id',
    (SELECT count(*)::text FROM og_cypher('pr', 'MATCH p=(a)-[:K*0..3]-(b)
                    RETURN p, [n IN nodes(p) | id(n)] AS ns, [r IN relationships(p) | [r._src, r._dst]] AS rs') x,
            hidden h, jsonb_array_elements(h.ids) i
      WHERE x::text LIKE '%' || i::text || '%'), '0');
SELECT pg_temp.expect('reader: nothing null', pg_temp.q('MATCH p=(a)-[:K*0..3]-(b)
    RETURN sum(size([n IN nodes(p) WHERE n IS NULL])) + sum(size([r IN relationships(p) WHERE r IS NULL])) AS x', 'pr'),
    '{"x": 0}');
RESET ROLE;

\echo OG_TEST_END
