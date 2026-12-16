-- Row-by-row MERGE: its lookup compiled once per statement (D47, 2026-12-16).
--
-- A MERGE run for many rows (`UNWIND $rows … MERGE …`) compiled its lookup
-- for every row, with the key values and the ids of the bound variables
-- written into the SQL as literals, so PostgreSQL also parsed and planned a
-- new statement every row: 2.35 ms a row for 2,000 `MERGE (a)-[:W]->(b)`.
-- Now each key value and bound id is a parameter, read at the SQL type the
-- literal had (where it compares exactly as the literal did; elsewhere the
-- literal is kept and the SQL serves that row only); the lookup is compiled
-- once per statement and schema version and runs through a kept plan.
--
-- Checked here: MERGE answers what it answered — duplicates inside one
-- statement (the second row finds what the first created), every kind of key
-- against every kind of column, null and list keys, ON CREATE / ON MATCH,
-- relationships between bound nodes and whole paths; a label or property
-- column created by an earlier row of the same statement (write-time
-- promotion) or between statements is seen; write path and read path agree;
-- the catalog is read once per statement, not once per row; row-level
-- security still decides what a MERGE can find, also when the kept plan was
-- made under another role.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY r::text), '') FROM og_cypher('mg', q, p) AS r
$f$;

-- The rows in the order the statement returned them.
CREATE FUNCTION pg_temp.seq(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | '), '') FROM og_cypher('mg', q, p) AS r
$f$;

-- Created counts of the last statement.
CREATE FUNCTION pg_temp.made() RETURNS text LANGUAGE sql AS $f$
  SELECT format('nodes %s, rels %s', og_cypher_stats() ->> 'nodes-created', og_cypher_stats() ->> 'relationships-created')
$f$;

CREATE FUNCTION pg_temp.err(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    PERFORM count(*) FROM og_cypher('mg', q, p);
    RETURN '';
EXCEPTION WHEN others THEN
    RETURN SQLERRM;
END $$;

-- Scans (sequential + index) of a table made by one statement.
CREATE FUNCTION pg_temp.scans(tbl regclass, q text, p jsonb DEFAULT '{}') RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE s0 int8; s1 int8;
BEGIN
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s0 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    PERFORM count(*) FROM og_cypher('mg', q, p);
    SELECT coalesce(sum(seq_scan + coalesce(idx_scan, 0)), 0) INTO s1 FROM pg_stat_xact_user_tables WHERE relid = tbl;
    RETURN s1 - s0;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.rows(text, jsonb), pg_temp.seq(text, jsonb),
      pg_temp.made(), pg_temp.err(text, jsonb) TO PUBLIC;

SELECT og_create_graph('mg');
SELECT og_create_type('mg', 'N', 'entity');
SELECT og_add_property('mg', 'N', 'k', 'int');
SELECT og_add_property('mg', 'N', 'g', 'long');
SELECT og_add_property('mg', 'N', 's', 'string');
SELECT og_add_property('mg', 'N', 'f', 'float');
SELECT og_add_property('mg', 'N', 'b', 'bool');
SELECT og_add_property('mg', 'N', 'd', 'date');
SELECT og_create_type('mg', 'Q', 'entity');
SELECT og_create_type('mg', 'H1', 'entity');
SELECT og_create_type('mg', 'HL', 'entity', ARRAY['H1']);
SELECT og_add_property('mg', 'HL', 'h', 'int');
SELECT og_create_type('mg', 'W', 'relation');
SELECT og_add_property('mg', 'W', 'k', 'int');
SELECT og_add_role('mg', 'W', 'from', 'H1', 0);
SELECT og_add_role('mg', 'W', 'to', 'H1', 1);
SELECT og_create_type('mg', 'V', 'relation');
SELECT count(*) FROM og_cypher('mg', 'UNWIND range(1, 60) AS i CREATE (:HL {h: i})');

\echo '=== duplicates inside one statement: a later row finds what an earlier one created ==='
DO $$
DECLARE ids int8[];
BEGIN
    SELECT array_agg((r->>'i')::int8) INTO ids FROM og_cypher('mg', 'UNWIND [1, 1, 2] AS x MERGE (n:N {k: x}) RETURN id(n) AS i') r;
    PERFORM pg_temp.expect('[1, 1, 2]: created', pg_temp.made(), 'nodes 2, rels 0');
    PERFORM pg_temp.expect('[1, 1, 2]: rows 1 and 2 are one node, row 3 another',
            (ids[1] = ids[2] AND ids[3] <> ids[1])::text, 'true');
END $$;
SELECT pg_temp.expect('[1, 1, 2] again: all found', pg_temp.seq('UNWIND [1, 1, 2] AS x MERGE (n:N {k: x}) RETURN n.k AS k'),
       '{"k": 1} | {"k": 1} | {"k": 2}');
SELECT pg_temp.expect('again: none created', pg_temp.made(), 'nodes 0, rels 0');
-- every kind of value against every kind of column, in one statement: the
-- lookup compiled for one kind serves only rows of that kind
SELECT pg_temp.expect('int column: 5, 5.0, 7, -7',
       pg_temp.seq('UNWIND [5, 5.0, 7, 7, 5, -7, -7.0] AS x MERGE (n:N {k: x}) RETURN n.k AS k'),
       '{"k": 5} | {"k": 5} | {"k": 7} | {"k": 7} | {"k": 5} | {"k": -7} | {"k": -7}');
SELECT pg_temp.expect('int column: created', pg_temp.made(), 'nodes 3, rels 0');
SELECT pg_temp.expect('int column, read path', pg_temp.rows('MATCH (n:N) WHERE n.k >= 5 OR n.k < 0 RETURN n.k AS k, count(*) AS c'),
       '{"c": 1, "k": -7} | {"c": 1, "k": 5} | {"c": 1, "k": 7}');
SELECT pg_temp.expect('a fraction on the int column is refused as before', (
       pg_temp.err('UNWIND [9, 9.5] AS x MERGE (n:N {k: x})') LIKE 'OG_TYPE_MISMATCH%')::text, 'true');
SELECT pg_temp.expect('a string on the int column is refused as before', (
       pg_temp.err('UNWIND [8, "8"] AS x MERGE (n:N {k: x})') LIKE 'OG_TYPE_MISMATCH%')::text, 'true');
SELECT pg_temp.expect('long column: beyond 32 bits',
       pg_temp.seq('UNWIND [5000000000, 5000000000, -5000000000, 5000000000.0] AS x MERGE (n:N {g: x}) RETURN n.g AS g'),
       '{"g": 5000000000} | {"g": 5000000000} | {"g": -5000000000} | {"g": 5000000000}');
SELECT pg_temp.expect('long column: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('string column',
       pg_temp.seq('UNWIND ["a", "a", "b''c", "b''c", "", ""] AS x MERGE (n:N {s: x}) RETURN n.s AS s'),
       '{"s": "a"} | {"s": "a"} | {"s": "b''c"} | {"s": "b''c"} | {"s": ""} | {"s": ""}');
SELECT pg_temp.expect('string column: created', pg_temp.made(), 'nodes 3, rels 0');
SELECT pg_temp.expect('float column: 1.5, 2 and 2.0 are one value',
       pg_temp.seq('UNWIND [1.5, 1.5, 2, 2.0, 0.1, 0.1] AS x MERGE (n:N {f: x}) RETURN n.f AS f'),
       '{"f": 1.5} | {"f": 1.5} | {"f": 2.0} | {"f": 2.0} | {"f": 0.1} | {"f": 0.1}');
SELECT pg_temp.expect('float column: created', pg_temp.made(), 'nodes 3, rels 0');
SELECT pg_temp.expect('bool column', pg_temp.seq('UNWIND [true, false, true] AS x MERGE (n:N {b: x}) RETURN n.b AS b'),
       '{"b": true} | {"b": false} | {"b": true}');
SELECT pg_temp.expect('bool column: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('date column, strings',
       pg_temp.seq('UNWIND ["2026-12-16", "2026-12-16", "2026-12-17"] AS x MERGE (n:N {d: x}) RETURN n.d AS d'),
       '{"d": "2026-12-16"} | {"d": "2026-12-16"} | {"d": "2026-12-17"}');
SELECT pg_temp.expect('date column: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('two keys', pg_temp.seq('UNWIND $rows AS r MERGE (n:N {k: r.k, s: r.s}) RETURN n.k AS k, n.s AS s',
       '{"rows": [{"k": 30, "s": "x"}, {"k": 30, "s": "y"}, {"k": 30, "s": "x"}, {"k": 30}]}'),
       '{"k": 30, "s": "x"} | {"k": 30, "s": "y"} | {"k": 30, "s": "x"} | {"k": 30, "s": null}');
SELECT pg_temp.expect('two keys: created (a null key never matches)', pg_temp.made(), 'nodes 3, rels 0');
SELECT pg_temp.expect('null keys never match', pg_temp.seq('UNWIND [null, null] AS x MERGE (n:N {k: x}) RETURN n.k AS k'),
       '{"k": null} | {"k": null}');
SELECT pg_temp.expect('null keys: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('a query parameter', pg_temp.seq('MERGE (n:N {k: $k}) RETURN n.k AS k', '{"k": 1}'), '{"k": 1}');
SELECT pg_temp.expect('a query parameter: found', pg_temp.made(), 'nodes 0, rels 0');
SELECT pg_temp.expect('list keys never match (as before)', pg_temp.seq('UNWIND [[1, 2], [1, 2]] AS x MERGE (n:Q {l: x}) RETURN n.l AS l'),
       '{"l": [1, 2]} | {"l": [1, 2]}');
SELECT pg_temp.expect('list keys: created', pg_temp.made(), 'nodes 2, rels 0');

\echo '=== ON CREATE SET / ON MATCH SET ==='
SELECT pg_temp.expect('ON CREATE / ON MATCH per row',
       pg_temp.seq('UNWIND [1, 2, 1, 3, 2, 1] AS x MERGE (n:N {k: x + 100}) ON CREATE SET n.c = 1 ON MATCH SET n.c = n.c + 1 RETURN x, n.c AS c'),
       '{"c": 1, "x": 1} | {"c": 1, "x": 2} | {"c": 2, "x": 1} | {"c": 1, "x": 3} | {"c": 2, "x": 2} | {"c": 3, "x": 1}');
SELECT pg_temp.expect('ON CREATE / ON MATCH: created', pg_temp.made(), 'nodes 3, rels 0');
SELECT pg_temp.expect('ON CREATE / ON MATCH, read path', pg_temp.rows('MATCH (n:N) WHERE n.k > 100 RETURN n.k AS k, n.c AS c'),
       '{"c": 1, "k": 103} | {"c": 2, "k": 102} | {"c": 3, "k": 101}');
SELECT pg_temp.expect('ON CREATE reads the created node',
       pg_temp.seq('UNWIND [7, 7] AS x MERGE (n:N {k: x + 200}) ON CREATE SET n.c = n.k * 2 ON MATCH SET n.c = n.c + 1 RETURN n.c AS c'),
       '{"c": 414} | {"c": 415}');
SELECT pg_temp.expect('created node returned whole', pg_temp.seq('UNWIND [8, 8] AS x MERGE (n:N {k: x + 200}) RETURN n.k AS k, n'),
       (SELECT format('{"k": 208, "n": {"k": 208, "_id": %s, "_type": "N"}} | {"k": 208, "n": {"k": 208, "_id": %s, "_type": "N"}}', i, i)
          FROM (SELECT (r->>'i')::int8 AS i FROM og_cypher('mg', 'MATCH (n:N {k: 208}) RETURN id(n) AS i') r) t));

\echo '=== relationships ==='
SELECT pg_temp.expect('between bound nodes, a pair twice',
       pg_temp.rows('UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[w:W]->(b) RETURN r.a AS a, r.b AS b',
                   '{"rows": [{"a": 1, "b": 2}, {"a": 1, "b": 2}, {"a": 2, "b": 1}, {"a": 1, "b": 3}]}'),
       '{"a": 1, "b": 2} | {"a": 1, "b": 2} | {"a": 1, "b": 3} | {"a": 2, "b": 1}');
SELECT pg_temp.expect('between bound nodes: created', pg_temp.made(), 'nodes 0, rels 3');
SELECT pg_temp.expect('between bound nodes, again', pg_temp.seq('UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[w:W]->(b) RETURN count(w) AS c',
                   '{"rows": [{"a": 1, "b": 2}, {"a": 2, "b": 1}, {"a": 1, "b": 3}, {"a": 3, "b": 1}]}'), '{"c": 4}');
SELECT pg_temp.expect('again: only the new one', pg_temp.made(), 'nodes 0, rels 1');
SELECT pg_temp.expect('with a key on the relationship',
       pg_temp.seq('UNWIND [1, 1, 2, 1] AS x MATCH (a:HL {h: 10}), (b:HL {h: 11}) MERGE (a)-[w:W {k: x}]->(b) ON CREATE SET w.c = 0 ON MATCH SET w.c = w.c + 1 RETURN w.k AS k, w.c AS c'),
       '{"c": 0, "k": 1} | {"c": 1, "k": 1} | {"c": 0, "k": 2} | {"c": 2, "k": 1}');
SELECT pg_temp.expect('with a key: created', pg_temp.made(), 'nodes 0, rels 2');
SELECT pg_temp.expect('a whole path from a bound node',
       pg_temp.seq('UNWIND [1, 1, 2] AS x MATCH (a:HL {h: 20}) MERGE (a)-[:V]->(m:N {k: x + 300}) RETURN m.k AS k'),
       '{"k": 301} | {"k": 301} | {"k": 302}');
SELECT pg_temp.expect('a whole path: created', pg_temp.made(), 'nodes 2, rels 2');
SELECT pg_temp.expect('relationships, read path',
       pg_temp.rows('MATCH (a:HL)-[w:W]->(b:HL) RETURN a.h AS a, b.h AS b, w.k AS k, w.c AS c'),
       '{"a": 1, "b": 2, "c": null, "k": null} | {"a": 1, "b": 3, "c": null, "k": null} | {"a": 10, "b": 11, "c": 0, "k": 2} | {"a": 10, "b": 11, "c": 2, "k": 1} | {"a": 2, "b": 1, "c": null, "k": null} | {"a": 3, "b": 1, "c": null, "k": null}');
SELECT pg_temp.expect('the role is still checked', pg_temp.err('MATCH (a:HL {h: 1}), (b:N {k: 1}) MERGE (a)-[:W]->(b)'),
       'role ''to'' of relation ''W'' requires a ''H1'', got ''N''');

\echo '=== write path and read path agree ==='
SELECT pg_temp.expect('MERGE RETURN (write path)',
       pg_temp.rows('UNWIND range(1, 6) AS x MERGE (n:N {k: x}) RETURN n.k AS k, n.c AS c, labels(n) AS l'),
       pg_temp.rows('UNWIND range(1, 6) AS x MATCH (n:N {k: x}) RETURN n.k AS k, n.c AS c, labels(n) AS l'));
SELECT pg_temp.expect('after a harmless write',
       pg_temp.rows('MATCH (z:HL {h: 60}) SET z.seen = 1 WITH z UNWIND range(1, 6) AS x MERGE (n:N {k: x}) RETURN n.k AS k, n.c AS c'),
       pg_temp.rows('UNWIND range(1, 6) AS x MATCH (n:N {k: x}) RETURN n.k AS k, n.c AS c'));
SELECT count(*) FROM og_cypher('mg', 'MATCH (z:HL {h: 60}) REMOVE z.seen');

\echo '=== a label or a column created by an earlier row, or between statements, is seen ==='
SELECT pg_temp.expect('a new label, created by row 1', pg_temp.seq('UNWIND [1, 1, 2, 2] AS x MERGE (n:Fresh {k: x}) RETURN n.k AS k'),
       '{"k": 1} | {"k": 1} | {"k": 2} | {"k": 2}');
SELECT pg_temp.expect('a new label: created', pg_temp.made(), 'nodes 2, rels 0');
-- z is undeclared: row 1 declares it an integer, row 3 promotes it to float
SELECT pg_temp.expect('an undeclared key declared, then promoted, inside the statement',
       pg_temp.seq('UNWIND [1, 1, 2.5, 2.5, 1] AS x MERGE (n:Q {z: x}) RETURN n.z AS z'),
       '{"z": 1} | {"z": 1} | {"z": 2.5} | {"z": 2.5} | {"z": 1.0}');
SELECT pg_temp.expect('declared, then promoted: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT pg_temp.expect('z is float8 now', (SELECT data_type FROM og_catalog.property p JOIN og_catalog.type t USING (type_id)
                                         WHERE t.name = 'Q' AND p.name = 'z'), 'float8');
SELECT pg_temp.expect('and is found as float', pg_temp.seq('UNWIND [1, 2.5] AS x MERGE (n:Q {z: x}) RETURN n.z AS z'),
       '{"z": 1.0} | {"z": 2.5}');
SELECT pg_temp.expect('found as float: none created', pg_temp.made(), 'nodes 0, rels 0');
-- a column whose type changes between two statements
SELECT pg_temp.expect('y declared by the first row', pg_temp.seq('UNWIND [1, 2, 2] AS x MERGE (n:Q {y: x}) RETURN n.y AS y'),
       '{"y": 1} | {"y": 2} | {"y": 2}');
SELECT pg_temp.expect('y declared: created', pg_temp.made(), 'nodes 2, rels 0');
SELECT og_schema_apply('mg', '{"kind": "alter_property_type", "type": "Q", "property": "y", "to": "string"}');
SELECT pg_temp.expect('y is a string column now', pg_temp.seq('UNWIND ["1", "2", "3", "3"] AS x MERGE (n:Q {y: x}) RETURN n.y AS y'),
       '{"y": "1"} | {"y": "2"} | {"y": "3"} | {"y": "3"}');
SELECT pg_temp.expect('y a string: created', pg_temp.made(), 'nodes 1, rels 0');

\echo '=== the lookup is compiled once per statement, not once per row ==='
CREATE TEMP TABLE r10 AS SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('a', i, 'b', i % 60 + 1))) AS p FROM generate_series(30, 39) i;
CREATE TEMP TABLE r60 AS SELECT jsonb_build_object('rows', jsonb_agg(jsonb_build_object('a', i, 'b', (i * 7) % 60 + 1))) AS p FROM generate_series(1, 60) i;
-- run once each first: what they create, and the session's first compiles
SELECT (SELECT count(*) FROM og_cypher('mg', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p)) FROM r10;
SELECT (SELECT count(*) FROM og_cypher('mg', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p)) FROM r60;
SELECT (SELECT count(*) FROM og_cypher('mg', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p)) FROM r10;
SELECT (SELECT count(*) FROM og_cypher('mg', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p)) FROM r60;
-- the same statement over 10 rows and over 60 reads og_catalog.type as often
-- (fin5: 22 vs 122 for the relationships, 21 vs 121 for the nodes)
SELECT pg_temp.expect('og_catalog.type scans, MERGE of 10 relationships vs 60',
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p) FROM r10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p) FROM r60),
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p) FROM r10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MATCH (a:HL {h: r.a}), (b:HL {h: r.b}) MERGE (a)-[:V]->(b)', p) FROM r10));
SELECT pg_temp.expect('og_catalog.type scans, MERGE of 10 nodes vs 60',
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p) FROM r10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p) FROM r60),
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p) FROM r10)
       || ' vs ' ||
       (SELECT pg_temp.scans('og_catalog.type', 'UNWIND $rows AS r MERGE (n:N {k: r.a + 1000})', p) FROM r10));
SELECT pg_temp.expect('those relationships, read path',
       pg_temp.rows('MATCH (a:HL)-[v:V]->(b:HL) RETURN count(*) = count(DISTINCT [a.h, b.h]) AS ok, count(*) AS c'),
       (SELECT format('{"c": %s, "ok": true}', count(DISTINCT (a, b))) FROM (
          SELECT i AS a, i % 60 + 1 AS b FROM generate_series(30, 39) i UNION ALL
          SELECT i, (i * 7) % 60 + 1 FROM generate_series(1, 60) i) t));
SELECT pg_temp.expect('those nodes, read path',
       pg_temp.rows('MATCH (n:N) WHERE n.k > 1000 RETURN count(*) AS c, count(DISTINCT n.k) AS d'), '{"c": 60, "d": 60}');

\echo '=== row-level security: a MERGE finds only what the role sees ==='
SELECT og_enable_rls('mg', 'N', $$p_k IS NULL OR p_k % 10 <> 0$$);
DROP ROLE IF EXISTS og_t57_writer;
CREATE ROLE og_t57_writer;
SELECT og_grant('og_t57_writer', 'write');
-- the owner first: the kept plan is made under the owner's role
SELECT pg_temp.expect('owner finds 10', pg_temp.seq('UNWIND [10, 11] AS x MERGE (n:N {k: x + 1000}) RETURN n.k AS k'),
       '{"k": 1010} | {"k": 1011}');
SELECT pg_temp.expect('owner: none created', pg_temp.made(), 'nodes 0, rels 0');
SET ROLE og_t57_writer;
-- the hidden node is not found; creating one in its place is refused by the
-- policy, whether the hidden node exists or not
SELECT pg_temp.expect('writer does not find a hidden node',
       pg_temp.err('UNWIND [11, 10] AS x MERGE (n:N {k: x + 1000}) RETURN n.k AS k'),
       'new row violates row-level security policy for table "' ||
       (SELECT replace(storage_table, 'og_data.', '') FROM og_catalog.type WHERE name = 'N') || '"');
SELECT pg_temp.expect('nor one that does not exist',
       pg_temp.err('MERGE (n:N {k: 99990}) RETURN n.k AS k'),
       'new row violates row-level security policy for table "' ||
       (SELECT replace(storage_table, 'og_data.', '') FROM og_catalog.type WHERE name = 'N') || '"');
SELECT pg_temp.expect('writer finds the visible ones', pg_temp.seq('UNWIND [11, 11, 12] AS x MERGE (n:N {k: x + 1000}) RETURN n.k AS k'),
       '{"k": 1011} | {"k": 1011} | {"k": 1012}');
SELECT pg_temp.expect('writer: none created', pg_temp.made(), 'nodes 0, rels 0');
SELECT pg_temp.expect('writer: a relationship to a hidden node is not found',
       pg_temp.err('MATCH (a:HL {h: 20}) MERGE (a)-[:V]->(m:N {k: 300 + 10})'),
       'new row violates row-level security policy for table "' ||
       (SELECT replace(storage_table, 'og_data.', '') FROM og_catalog.type WHERE name = 'N') || '"');
SELECT pg_temp.expect('writer: a relationship to a visible node is found',
       pg_temp.seq('UNWIND [1, 2] AS x MATCH (a:HL {h: 20}) MERGE (a)-[:V]->(m:N {k: x + 300}) RETURN m.k AS k'),
       '{"k": 301} | {"k": 302}');
SELECT pg_temp.expect('writer: none created', pg_temp.made(), 'nodes 0, rels 0');
RESET ROLE;
-- the owner again, after the writer's plan
SELECT pg_temp.expect('owner finds 10 again', pg_temp.seq('UNWIND [10, 11] AS x MERGE (n:N {k: x + 1000}) RETURN n.k AS k'),
       '{"k": 1010} | {"k": 1011}');
SELECT pg_temp.expect('owner: none created', pg_temp.made(), 'nodes 0, rels 0');
SELECT pg_temp.expect('no duplicate keys above 1000', pg_temp.rows('MATCH (n:N) WHERE n.k > 1000 RETURN count(*) = count(DISTINCT n.k) AS ok'),
       '{"ok": true}');
DROP OWNED BY og_t57_writer;
DROP ROLE og_t57_writer;
SELECT pg_temp.expect('integrity', (SELECT count(*) FROM og_check_integrity())::text, '0');

\echo OG_TEST_END
