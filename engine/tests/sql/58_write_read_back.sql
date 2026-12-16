-- Created elements read back, `id(w)` on the write path, MERGE on an undeclared key (D48, 2026-12-16).
--
-- 1. A variable a CREATE (or MERGE) makes and a later clause reads was read
--    back from its table after every row's write: an SPI execution that sees
--    the statement's own write, about 20 µs a row. Now the value is built
--    from what was written where that is exactly what the read gives (no
--    trigger, default or row-level security on the table, every value one
--    its column gives back unchanged); otherwise, when only the final RETURN
--    reads it and every write clause is a CREATE, SET or REMOVE, every row's
--    element is read back in one statement at the end. `og.read_back_created
--    = on` reads each one back as before, which is what the answers are
--    compared with here, for every kind of property.
-- 2. `id(w)`, `elementId(w)`, `labels(n)` and, for a relationship, `type(w)`
--    no longer count as reading the element.
-- 3. `MERGE (n:T {k: …})` on a key not declared on T (kept in `__ext`, as for
--    a role that may not declare properties) compiled its lookup for every
--    row; now once per statement, as a declared key does (D47).
--
-- Each `pg_temp.two` runs the statement twice, rolled back each time, built
-- from the write and read back, and requires the same rows (ids included).
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.seq(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | '), '') FROM og_cypher('cr', q, p) AS r
$f$;

CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher('cr', q, p) AS r
$f$;

CREATE FUNCTION pg_temp.made() RETURNS text LANGUAGE sql AS $f$
  SELECT format('nodes %s, rels %s', og_cypher_stats() ->> 'nodes-created', og_cypher_stats() ->> 'relationships-created')
$f$;

-- The rows of `q`, run once with the created elements built from the write
-- and once read back, each rolled back; they must be the same.
CREATE FUNCTION pg_temp.two(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $$
DECLARE a text; b text;
BEGIN
    BEGIN
        PERFORM set_config('og.read_back_created', 'off', true);
        SELECT coalesce(string_agg(r::text, ' | '), '') INTO a FROM og_cypher('cr', q, p) r;
        RAISE EXCEPTION 'og_undo';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'og_undo' THEN RAISE; END IF;
    END;
    BEGIN
        PERFORM set_config('og.read_back_created', 'on', true);
        SELECT coalesce(string_agg(r::text, ' | '), '') INTO b FROM og_cypher('cr', q, p) r;
        RAISE EXCEPTION 'og_undo';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'og_undo' THEN RAISE; END IF;
    END;
    IF a IS DISTINCT FROM b THEN
        RAISE EXCEPTION 'built from the write and read back differ for %: [%] vs [%]', q, a, b;
    END IF;
    RETURN a;
END $$;

-- Reads (sequential + index scans) of `tbl` made by one statement.
CREATE FUNCTION pg_temp.scans(tbl regclass, q text, p jsonb DEFAULT '{}') RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE s0 int8; s1 int8;
BEGIN
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s0 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    PERFORM count(*) FROM og_cypher('cr', q, p);
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s1 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    RETURN s1 - s0;
END $$;

CREATE FUNCTION pg_temp.tbl(t text) RETURNS regclass LANGUAGE sql AS $f$
  SELECT storage_table::regclass FROM og_catalog.type WHERE name = t AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'cr')
$f$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.seq(text, jsonb), pg_temp.rows(text, jsonb),
      pg_temp.made(), pg_temp.two(text, jsonb), pg_temp.scans(regclass, text, jsonb), pg_temp.tbl(text) TO PUBLIC;

SELECT og_create_graph('cr');
SELECT og_create_type('cr', 'N', 'entity');
SELECT og_add_property('cr', 'N', 'i', 'int');
SELECT og_add_property('cr', 'N', 'l', 'long');
SELECT og_add_property('cr', 'N', 'f', 'float');
SELECT og_add_property('cr', 'N', 's', 'string');
SELECT og_add_property('cr', 'N', 'b', 'bool');
SELECT og_add_property('cr', 'N', 'd', 'date');
SELECT og_add_property('cr', 'N', 't', 'datetime');
SELECT og_create_type('cr', 'E', 'relation');
SELECT og_add_property('cr', 'E', 'f', 'float');
SELECT og_add_property('cr', 'E', 'k', 'int');
SELECT og_create_type('cr', 'ED', 'relation');
SELECT og_add_property('cr', 'ED', 'd', 'date');
SELECT og_create_type('cr', 'U', 'entity');
SELECT og_create_type('cr', 'U2', 'entity');
SELECT og_create_type('cr', 'R', 'entity');
SELECT og_add_property('cr', 'R', 'v', 'int');
SELECT og_add_property('cr', 'R', 'q', 'int');
SELECT count(*) FROM og_cypher('cr', 'UNWIND range(1, 6) AS i CREATE (:N {i: i})');
-- U and U2 rows are written by a role that may not declare properties: their keys stay in __ext.
DROP ROLE IF EXISTS og_t58_w;
CREATE ROLE og_t58_w;
SELECT og_grant('og_t58_w', 'write');
SET ROLE og_t58_w;
SELECT count(*) FROM og_cypher('cr', 'UNWIND range(1, 20) AS i CREATE (:U {z: i})');
SELECT count(*) FROM og_cypher('cr', 'UNWIND range(1, 4) AS i CREATE (:U2 {z: i})');
RESET ROLE;
SELECT pg_temp.expect('U keys are not declared', (SELECT count(*) FROM og_catalog.property WHERE type_id IN
       (SELECT type_id FROM og_catalog.type WHERE name IN ('U', 'U2')))::text, '0');

\echo '=== 1. created elements: built from the write = read back, every kind of property ==='
-- One CREATE row by row (a SET follows it), properties of every kind: an
-- integer, a long, floats (whole, fraction, tiny, from 1e15, from 1e16, an
-- integer into the float column), strings, booleans, a date and a datetime
-- (read back: their text is the column's), a list, a map, nulls (a declared
-- one is no property; an undeclared one is kept as null), and keys declared
-- by this write.
SELECT pg_temp.two(
       'UNWIND $rows AS r CREATE (n:N {i: r.i, l: r.l, f: r.f, s: r.s, b: r.b, d: r.d, t: r.t, e: r.e, m: r.m, z: r.z, nw: r.nw})
        SET n.q = 1 RETURN n, n.f * 2 AS f2, toString(n.f) AS fs, keys(n) AS ks, properties(n) AS ps, n.nw + 1 AS nw1',
       '{"rows": [{"i": 1, "l": 9007199254740993, "f": 1.5, "s": "x", "b": true, "e": [1, 2.5, null], "m": {"a": {"b": 1.0}}, "z": null, "nw": 3},
                  {"f": 2}, {"f": 1e16}, {"f": 0.1}, {"f": 1e-7}, {"f": 123456789.123456789}, {"f": 1e15}, {"f": 9007199254740993},
                  {"f": 2.5e300}, {"f": -0.0}, {"d": "2024-01-02"}, {"t": "2024-01-02T03:04:05Z"}, {"i": null, "s": "", "nw": 1e20},
                  {"nw": 2.5}, {"s": "it''s \"q\" \\ é"}, {"b": false}]}');
-- The same written values, and what the read path reads of them afterwards.
DO $$
DECLARE w text; r text;
BEGIN
    SELECT string_agg(x::text, ' | ' ORDER BY (x -> 'n' ->> '_id')::int8) INTO w FROM og_cypher('cr',
        'UNWIND $rows AS r CREATE (n:N {i: r.i, f: r.f, s: r.s, b: r.b, e: r.e, m: r.m}) SET n.q = 7 RETURN n',
        '{"rows": [{"i": 1001, "f": 1.5, "s": "x", "b": true, "e": [1, null], "m": {"a": 1.0}},
                   {"i": 1002, "f": 2}, {"i": 1003, "f": 0.1}, {"i": 1004, "f": 1e16}, {"i": 1005, "s": "zz"}]}') x;
    SELECT string_agg(x::text, ' | ' ORDER BY (x -> 'n' ->> '_id')::int8) INTO r FROM og_cypher('cr',
        'MATCH (n:N) WHERE n.i > 1000 RETURN n') x;
    PERFORM pg_temp.expect('write path = read path', w, r);
END $$;
-- (Each row's SET reads its node by id once: 20 reads of N.)
SELECT pg_temp.expect('nothing read back for them', pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 20) AS x CREATE (n:N {i: x + 2000, f: x / 2.0, s: "s"}) SET n.q = 1 RETURN n')::text, '20');
SELECT pg_temp.expect('read back, as before, with og.read_back_created', (SELECT pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 20) AS x CREATE (n:N {i: x + 3000}) SET n.q = 1 RETURN n') FROM set_config('og.read_back_created', 'on', false))::text, '40');
RESET og.read_back_created;

\echo '=== relationships, MERGE, bulk off ==='
SELECT pg_temp.two('MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND [1.5, 2, 3] AS x CREATE (a)-[w:E {f: x, k: 7, x: [x]}]->(b) SET w.c = 1 RETURN w, type(w) AS t, w.f + 1 AS f1');
SELECT pg_temp.two('UNWIND [1, 2, 2, 3] AS x MATCH (a:N {i: x}), (b:N {i: x + 1}) MERGE (a)-[w:E {k: x + 100}]->(b) ON CREATE SET w.c = 1 ON MATCH SET w.c = 2 RETURN w');
SELECT pg_temp.two('UNWIND [1, 1, 2.5, 2.5, 3, 3.0] AS x MERGE (n:N {f2: x}) ON CREATE SET n.c = 1 ON MATCH SET n.c = 2 RETURN n');
SELECT pg_temp.expect('duplicates in one statement: the second row finds the first',
       pg_temp.two('UNWIND [1, 1, 2] AS x MERGE (n:N {i: x + 500}) ON CREATE SET n.c = 1 ON MATCH SET n.c = n.c + 10 RETURN n.i AS i, n.c AS c'),
       '{"c": 1, "i": 501} | {"c": 11, "i": 501} | {"c": 1, "i": 502}');
SET og.bulk_write = off;
SELECT pg_temp.two('UNWIND range(1, 5) AS x CREATE (n:N {i: x + 600, f: x * 1.5}) RETURN n');
SELECT pg_temp.two('MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND [1, 2] AS x CREATE (a)-[w:E {f: x}]->(b) RETURN w');
RESET og.bulk_write;

\echo '=== read at the end: a date column, SET and REMOVE after the CREATE, a promotion in the statement ==='
SELECT pg_temp.expect('date column (read at the end) with SET and REMOVE', pg_temp.two(
       'UNWIND $rows AS r CREATE (n:N {i: r.i, d: r.d, f: r.f, e: [1]}) SET n.f = 2, n.e = null, n.s = "x" REMOVE n.d SET n.d2 = r.d RETURN n.i AS i, n.d AS d, n.f AS f, n.s AS s, n.e AS e, n.d2 AS d2',
       '{"rows": [{"i": 701, "d": "2024-01-02", "f": 1.5}, {"i": 702, "d": "2024-02-03", "f": 2.5}]}'),
       '{"d": null, "e": null, "f": 2, "i": 701, "s": "x", "d2": "2024-01-02"} | {"d": null, "e": null, "f": 2, "i": 702, "s": "x", "d2": "2024-02-03"}');
SELECT pg_temp.two('UNWIND $rows AS r CREATE (n:N {i: r.i, d: r.d}) SET n.q = 1 RETURN n, labels(n) AS l',
       '{"rows": [{"i": 711, "d": "2024-01-02"}, {"i": 712, "d": "2024-02-03"}]}');
-- An earlier row's element is read before a later row's write declares a
-- column (promotes `p` from integer to float): `p` reads 1, as it did when
-- read back at once, not 1.0.
SELECT og_create_type('cr', 'P', 'entity');
SELECT og_add_property('cr', 'P', 'd', 'date');
SELECT pg_temp.expect('promoted inside the statement', pg_temp.two(
       'UNWIND $rows AS r CREATE (n:P {d: r.d, p: r.p}) SET n.y = 1 RETURN n.p AS p, n.y AS y',
       '{"rows": [{"d": "2024-01-02", "p": 1}, {"d": "2024-02-03", "p": 2.5}, {"d": "2024-02-03", "p": 3}]}'),
       '{"p": 1, "y": 1} | {"p": 2.5, "y": 1} | {"p": 3.0, "y": 1}');
SELECT og_create_type('cr', 'P2', 'entity');
SELECT pg_temp.expect('promoted inside the statement, no date', pg_temp.two(
       'UNWIND $rows AS r CREATE (n:P2 {p: r.p}) SET n.y = 1 RETURN n.p AS p',
       '{"rows": [{"p": 1}, {"p": 2.5}, {"p": 3}]}'),
       '{"p": 1} | {"p": 2.5} | {"p": 3.0}');
SELECT pg_temp.two('MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND ["2024-01-02", "2024-01-03"] AS x CREATE (a)-[w:ED {d: x}]->(b) SET w.k = 1 RETURN w');

\echo '=== row-level security: a plain role gets exactly what it could read ==='
-- R's rows with v % 10 = 0 are hidden from og_t58_w, who may still create them.
DO $$
DECLARE t text := pg_temp.tbl('R')::text;
BEGIN
    EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', t);
    EXECUTE format('CREATE POLICY t58_sel ON %s FOR SELECT USING (p_v IS NULL OR p_v %% 10 <> 0)', t);
    EXECUTE format('CREATE POLICY t58_ins ON %s FOR INSERT WITH CHECK (true)', t);
    EXECUTE format('CREATE POLICY t58_upd ON %s FOR UPDATE USING (true) WITH CHECK (true)', t);
END $$;
SET ROLE og_t58_w;
SELECT pg_temp.expect('a hidden created row is its id and what the row wrote',
       pg_temp.two('UNWIND [9, 10, 11] AS x CREATE (n:R {v: x, w: [x]}) SET n.q = x RETURN n.v AS v, n.q AS q, n.w AS w, keys(n) AS ks'),
       '{"q": 9, "v": 9, "w": [9], "ks": ["q", "v", "w"]} | {"q": 10, "v": null, "w": null, "ks": ["q"]} | {"q": 11, "v": 11, "w": [11], "ks": ["q", "v", "w"]}');
SELECT pg_temp.expect('the same without the SET',
       pg_temp.two('UNWIND [9, 10] AS x CREATE (n:R {v: x}) WITH n RETURN n.v AS v, keys(n) AS ks'),
       '{"v": 9, "ks": ["v"]} | {"v": null, "ks": []}');
SELECT pg_temp.two('MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND [1, 2] AS x CREATE (a)-[w:E {f: x}]->(b) SET w.k = x RETURN w');
SELECT pg_temp.two('UNWIND [9, 10, 9] AS x MERGE (n:R {v: x}) ON CREATE SET n.q = 1 RETURN n.v AS v, n.q AS q');
RESET ROLE;

\echo '=== 2. id(w), elementId(w), type(w), labels(n) do not read the element ==='
-- Read back where read (og.read_back_created); the SET reads each row once,
-- a MERGE looks each row up once.
SET og.read_back_created = on;
SELECT pg_temp.expect('id, elementId, labels of a created node: no read', pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 20) AS x CREATE (n:N {i: x + 5000}) SET n.q = 1 RETURN id(n) AS i, elementId(n) AS e, labels(n) AS l')::text, '20');
SELECT pg_temp.expect('id, type, labels of a created relationship: no read', pg_temp.scans(pg_temp.tbl('E'),
       'MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND range(1, 20) AS x CREATE (a)-[w:E {f: x}]->(b) SET w.k = 1 RETURN id(w) AS i, type(w) AS t, labels(w) AS l')::text, '20');
SELECT pg_temp.expect('of a MERGE-created node: no read', pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 20) AS x MERGE (n:N {i: x + 6000}) RETURN id(n) AS i')::text, '20');
SELECT pg_temp.expect('type(n) of a node still reads it', pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 5) AS x CREATE (n:N {i: x + 7000}) SET n.q = 1 RETURN type(n) AS t')::text, '10');
RESET og.read_back_created;
DO $$
DECLARE w text; r text;
BEGIN
    SELECT string_agg(x::text, ' | ' ORDER BY x::text) INTO w FROM og_cypher('cr',
        'MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND range(1, 3) AS x CREATE (a)-[w:E {k: x + 50}]->(b) SET w.c = 1
         RETURN id(w) AS i, elementId(w) AS e, type(w) AS t, labels(w) AS l, id(a) AS a') x;
    SELECT string_agg(x::text, ' | ' ORDER BY x::text) INTO r FROM og_cypher('cr',
        'MATCH (a:N)-[w:E]->(b:N) WHERE w.k > 50 AND w.k < 54 RETURN id(w) AS i, elementId(w) AS e, type(w) AS t, labels(w) AS l, id(a) AS a') x;
    PERFORM pg_temp.expect('id, elementId, type, labels of relationships: write path = read path', w, r);
    SELECT string_agg(x::text, ' | ' ORDER BY x::text) INTO w FROM og_cypher('cr',
        'UNWIND range(1, 3) AS x CREATE (n:N {i: x + 8000}) SET n.q = 1 RETURN id(n) AS i, elementId(n) AS e, labels(n) AS l') x;
    SELECT string_agg(x::text, ' | ' ORDER BY x::text) INTO r FROM og_cypher('cr',
        'MATCH (n:N) WHERE n.i > 8000 AND n.i < 8004 RETURN id(n) AS i, elementId(n) AS e, labels(n) AS l') x;
    PERFORM pg_temp.expect('id, elementId, labels of nodes: write path = read path', w, r);
END $$;
-- bulk CREATE (no SET): the same
SELECT pg_temp.expect('bulk: type(w) needs no read', pg_temp.scans(pg_temp.tbl('E'),
       'MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND range(1, 20) AS x CREATE (a)-[w:E {k: x}]->(b) RETURN type(w) AS t, id(w) AS i')::text, '0');
SELECT pg_temp.expect('bulk: labels(n) needs no read', pg_temp.scans(pg_temp.tbl('N'),
       'UNWIND range(1, 20) AS x CREATE (n:N {i: x + 9000}) RETURN labels(n) AS l, id(n) AS i')::text, '0');
SELECT pg_temp.expect('bulk: type and labels', pg_temp.rows(
       'MATCH (a:N {i: 1}), (b:N {i: 2}) UNWIND [1, 2] AS x CREATE (a)-[w:E {k: x}]->(b) RETURN type(w) AS t, labels(w) AS l, id(w) > 0 AS i'),
       '{"i": true, "l": ["E"], "t": "E"} | {"i": true, "l": ["E"], "t": "E"}');

\echo '=== 3. MERGE on an undeclared key: compiled once per statement ==='
SET ROLE og_t58_w;
SELECT count(*) FROM og_cypher('cr', 'UNWIND range(1, 3) AS x MERGE (n:U {z: x})');
SELECT pg_temp.expect('the catalog is read once per statement, not per row',
       pg_temp.scans('og_catalog.property', 'UNWIND range(1, 5) AS x MERGE (n:U {z: x})')::text || ' vs ' ||
       pg_temp.scans('og_catalog.property', 'UNWIND range(1, 20) AS x MERGE (n:U {z: x})')::text, '2 vs 2');
SELECT pg_temp.expect('every kind against __ext: found, created, duplicates',
       pg_temp.seq('UNWIND [1, 1.0, "1", 21, 21, 2.5, 2.5, true, true, null, null] AS x MERGE (n:U {z: x}) ON CREATE SET n.c = 1 ON MATCH SET n.c = coalesce(n.c, 0) + 10 RETURN x, n.z AS z, n.c AS c'),
       '{"c": 10, "x": 1, "z": 1} | {"c": 20, "x": 1.0, "z": 1} | {"c": 1, "x": "1", "z": "1"} | {"c": 1, "x": 21, "z": 21} | {"c": 11, "x": 21, "z": 21} | {"c": 1, "x": 2.5, "z": 2.5} | {"c": 11, "x": 2.5, "z": 2.5} | {"c": 1, "x": true, "z": true} | {"c": 11, "x": true, "z": true} | {"c": 1, "x": null, "z": null} | {"c": 1, "x": null, "z": null}');
SELECT pg_temp.expect('those: created', pg_temp.made(), 'nodes 6, rels 0');
SELECT pg_temp.expect('two keys, one declared nowhere', pg_temp.seq(
       'UNWIND $rows AS r MERGE (n:U {z: r.z, y: r.y}) RETURN n.z AS z, n.y AS y',
       '{"rows": [{"z": 1, "y": "a"}, {"z": 1, "y": "a"}, {"z": 1, "y": "b"}]}'),
       '{"y": "a", "z": 1} | {"y": "a", "z": 1} | {"y": "b", "z": 1}');
SELECT pg_temp.expect('relationship key in __ext', pg_temp.seq(
       'UNWIND [1, 1, 2] AS x MATCH (a:U {z: 7}), (b:U {z: 8}) MERGE (a)-[w:E {uk: x}]->(b) RETURN w.uk AS k'),
       '{"k": 1} | {"k": 1} | {"k": 2}');
SELECT pg_temp.expect('those: created', pg_temp.made(), 'nodes 0, rels 2');
SELECT pg_temp.expect('read path', pg_temp.rows('MATCH (n:U) WHERE n.z IS NOT NULL RETURN count(*) AS c, count(DISTINCT n.z) AS d'),
       '{"c": 26, "d": 24}');
-- The same keys matched on the read path and on the write path (after a
-- harmless write): what MERGE found is what MATCH finds.
DO $$
DECLARE k text; r text; w text;
BEGIN
    FOREACH k IN ARRAY ARRAY['1', '1.0', '"1"', '2.5', 'true', '21'] LOOP
        r := pg_temp.rows(format('MATCH (n:U {z: %s}) RETURN n.z AS z, count(*) AS c', k));
        w := pg_temp.rows(format('MATCH (x:U {z: 20}) WITH x LIMIT 1 SET x.seen = 1 WITH x MATCH (n:U {z: %s}) RETURN n.z AS z, count(*) AS c', k));
        PERFORM pg_temp.expect('read path = write path for ' || k, w, r);
        PERFORM pg_temp.expect('found once for ' || k, (r <> '' AND r NOT LIKE '%|%')::text, 'true');
    END LOOP;
END $$;
RESET ROLE;
-- The superuser declares the key with the first new row: rows before it
-- find nodes through __ext, rows after it through the new column.
SELECT pg_temp.expect('the first new row declares the key', pg_temp.seq(
       'UNWIND [1, 3, 5, 2, 6, 4, 5] AS x MERGE (n:U2 {z: x}) ON MATCH SET n.m = true RETURN x, n.z AS z, n.m AS m'),
       '{"m": true, "x": 1, "z": 1} | {"m": true, "x": 3, "z": 3} | {"m": null, "x": 5, "z": 5} | {"m": true, "x": 2, "z": 2} | {"m": null, "x": 6, "z": 6} | {"m": true, "x": 4, "z": 4} | {"m": true, "x": 5, "z": 5}');
SELECT pg_temp.expect('those: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('declared now', (SELECT data_type FROM og_catalog.property WHERE name = 'z' AND type_id =
       (SELECT type_id FROM og_catalog.type WHERE name = 'U2')), 'int8');
SELECT pg_temp.expect('U2 read path', pg_temp.rows('MATCH (n:U2) RETURN count(*) AS c, count(DISTINCT n.z) AS d, sum(n.z) AS s'),
       '{"c": 6, "d": 6, "s": 21}');

SELECT pg_temp.expect('integrity', (SELECT count(*) FROM og_check_integrity())::text, '0');
DROP OWNED BY og_t58_w;
DROP ROLE og_t58_w;

\echo OG_TEST_END
