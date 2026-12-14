-- Reading clauses after a write (D42 / E43, 2026-12-14).
--
-- The write path read its bindings once, before the first write clause, and
-- then ran the clauses that followed row by row. A MATCH, OPTIONAL MATCH,
-- UNWIND or CALL among them fell through to a catch-all and was skipped
-- without an error: `CREATE (n:Y {v: 9}) WITH n MATCH (m:Z) RETURN n.v, m.v`
-- returned one row with m.v null instead of one row per Z, and the common
-- import shape `UNWIND $rows AS r CREATE (n:T …) WITH n, r MATCH (m:U {id:
-- r.u}) CREATE (n)-[:R]->(m)` created a fresh, unlabelled node per row in
-- place of the matched one. A CALL before the first write was skipped too.
--
-- Now such a clause runs, as the read path's SQL, over every row the clauses
-- before it produced, after their writes (it sees them); its rows go on to
-- the clauses after it. A read clause directly after a write without WITH,
-- a query that ends with a read clause, a clause after RETURN and a schema
-- command after a write are refused.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('w');
SELECT og_cypher('w', 'UNWIND [1, 2, 3] AS i CREATE (:Z {v: i})');
SELECT og_cypher('w', 'UNWIND range(1, 5) AS i CREATE (:U {id: i})');

-- the rows of a query, in order, as one string
CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}', g text DEFAULT 'w') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' | ' ORDER BY o), '')
    FROM og_cypher(g, q, p) WITH ORDINALITY AS t(r, o)
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
-- q must fail with a message like `pattern`, and leave nothing behind
CREATE FUNCTION pg_temp.refused(q text, pattern text) RETURNS void LANGUAGE plpgsql AS $f$
DECLARE before text; msg text;
BEGIN
  before := pg_temp.rows('MATCH (n) RETURN count(n) AS n');
  BEGIN
    PERFORM og_cypher('w', q);
  EXCEPTION WHEN others THEN
    msg := SQLERRM;
  END;
  IF msg IS NULL THEN
    RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
  END IF;
  IF msg NOT LIKE pattern THEN
    RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
  END IF;
  PERFORM pg_temp.expect('nothing written by ' || q, pg_temp.rows('MATCH (n) RETURN count(n) AS n'), before);
END
$f$;

\echo '=== the defect as reported ==='
SELECT pg_temp.expect('CREATE … WITH n MATCH',
       pg_temp.rows('CREATE (n:Y {v: 9}) WITH n MATCH (m:Z) RETURN n.v AS n, m.v AS m ORDER BY m'),
       '{"m": 1, "n": 9} | {"m": 2, "n": 9} | {"m": 3, "n": 9}');
SELECT pg_temp.expect('CREATE … WITH n UNWIND',
       pg_temp.rows('CREATE (n:Y {v: 9}) WITH n UNWIND [1, 2, 3] AS i RETURN n.v AS n, i ORDER BY i'),
       '{"i": 1, "n": 9} | {"i": 2, "n": 9} | {"i": 3, "n": 9}');
SELECT pg_temp.expect('CREATE … WITH n OPTIONAL MATCH, no match',
       pg_temp.rows('CREATE (n:Y {v: 8}) WITH n OPTIONAL MATCH (m:Z {v: 99}) RETURN n.v AS n, m'),
       '{"m": null, "n": 8}');
SELECT pg_temp.expect('CREATE … WITH n OPTIONAL MATCH … WHERE',
       pg_temp.rows('CREATE (n:Y {v: 8}) WITH n OPTIONAL MATCH (m:Z) WHERE m.v > 1 RETURN n.v AS n, m.v AS m ORDER BY m'),
       '{"m": 2, "n": 8} | {"m": 3, "n": 8}');
SELECT pg_temp.expect('CREATE … WITH n CALL',
       pg_temp.rows('CREATE (n:Y {v: 7}) WITH n CALL db.labels() YIELD label RETURN n.v AS n, label ORDER BY label'),
       (SELECT string_agg(jsonb_build_object('n', 7, 'label', l)::text, ' | ' ORDER BY l)
          FROM (SELECT r->>'label' AS l FROM og_cypher('w', 'CALL db.labels() YIELD label RETURN label') r) s));
-- CALL before the first write was skipped as well: one node, named null.
SELECT pg_temp.expect('CALL … CREATE',
       pg_temp.rows('CALL db.labels() YIELD label CREATE (x:Lab {name: label}) RETURN count(x) AS c, count(x.name) AS named'),
       '{"c": 3, "named": 3}');
SELECT pg_temp.expect('CALL … CREATE wrote',
       pg_temp.rows('MATCH (x:Lab) RETURN x.name AS l ORDER BY l'),
       '{"l": "U"} | {"l": "Y"} | {"l": "Z"}');
SELECT pg_temp.expect('OPTIONAL MATCH … WITH … MATCH after a write',
       pg_temp.rows('CREATE (n:Y {v: 6}) WITH n OPTIONAL MATCH (m:Z {v: 1}) WITH n, m MATCH (k:Z) WHERE k.v > m.v RETURN n.v AS n, k.v AS k ORDER BY k'),
       '{"k": 2, "n": 6} | {"k": 3, "n": 6}');

\echo '=== the read sees what the statement wrote before it ==='
SELECT pg_temp.expect('a created node',
       pg_temp.rows('CREATE (n:Z {v: 4}) WITH n MATCH (m:Z) RETURN count(m) AS c'), '{"c": 4}');
SELECT pg_temp.expect('every row''s node, not only its own',
       pg_temp.rows('UNWIND [5, 6] AS i CREATE (n:Z {v: i}) WITH n MATCH (m:Z) RETURN n.v AS n, count(m) AS c ORDER BY n'),
       '{"c": 6, "n": 5} | {"c": 6, "n": 6}');
SELECT pg_temp.expect('the same, row by row (og.bulk_write off)',
       (SELECT pg_temp.rows('UNWIND [15, 16] AS i CREATE (n:X {v: i}) WITH n MATCH (m:X) RETURN n.v AS n, count(m) AS c ORDER BY n')
          FROM set_config('og.bulk_write', 'off', false)),
       '{"c": 2, "n": 15} | {"c": 2, "n": 16}');
RESET og.bulk_write;
SELECT pg_temp.expect('a property SET',
       pg_temp.rows('MATCH (z:Z {v: 1}) SET z.w = 100 WITH z MATCH (m:Z) WHERE m.w = 100 RETURN m.v AS v'), '{"v": 1}');
SELECT pg_temp.expect('a deleted node is gone',
       pg_temp.rows('MATCH (z:Z {v: 6}) DETACH DELETE z WITH count(*) AS d MATCH (m:Z) RETURN d, count(m) AS c'),
       '{"c": 5, "d": 1}');
SELECT pg_temp.expect('the created node, matched again',
       pg_temp.rows('CREATE (n:Y {v: 33}) WITH n MATCH (n) WHERE n.v = 33 RETURN n.v AS v, labels(n) AS l'),
       '{"l": ["Y"], "v": 33}');
SELECT pg_temp.expect('a hop from the created node',
       pg_temp.rows('CREATE (n:Y {v: 34})-[:R]->(:Z {v: 7}) WITH n MATCH (n)-[:R]->(m) RETURN m.v AS v'), '{"v": 7}');
SELECT pg_temp.expect('a SET, matched again',
       pg_temp.rows('MATCH (z:Z {v: 7}) SET z.v = 70 WITH z MATCH (z) WHERE z.v = 70 RETURN count(*) AS c'), '{"c": 1}');
SELECT pg_temp.expect('a SET, matched again under its old value',
       pg_temp.rows('MATCH (z:Z {v: 70}) SET z.v = 7 WITH z MATCH (z) WHERE z.v = 70 RETURN count(*) AS c'), '{"c": 0}');
SELECT pg_temp.expect('a variable only passed on keeps its value',
       pg_temp.rows('MATCH (z:Z {v: 1}) SET z.t = 5 WITH z MATCH (m:Z {v: 2}) RETURN z.t AS t, z.v AS v, m.v AS m'),
       '{"m": 2, "t": 5, "v": 1}');
SELECT pg_temp.expect('a MERGE',
       pg_temp.rows('MERGE (n:Y {v: 77}) WITH n MATCH (m:Y {v: 77}) RETURN count(m) AS c'), '{"c": 1}');
SELECT pg_temp.expect('a MERGE again',
       pg_temp.rows('MERGE (n:Y {v: 77}) WITH n MATCH (m:Y {v: 77}) RETURN count(m) AS c'), '{"c": 1}');

\echo '=== a write after the read ==='
SELECT pg_temp.expect('CREATE … WITH n MATCH … CREATE',
       pg_temp.rows('CREATE (n:Y {v: 40}) WITH n MATCH (m:Z) CREATE (n)-[:R]->(m) RETURN count(*) AS c'), '{"c": 6}');
SELECT pg_temp.expect('… the relationships',
       pg_temp.rows('MATCH (:Y {v: 40})-[:R]->(m) RETURN m.v AS v ORDER BY v'),
       '{"v": 1} | {"v": 2} | {"v": 3} | {"v": 4} | {"v": 5} | {"v": 7}');
-- The import shape. Row 4 names a U that does not exist: its T is created,
-- MATCH drops the row, so it gets no relationship.
SELECT pg_temp.expect('UNWIND … CREATE … WITH n, r MATCH … CREATE',
       pg_temp.rows('UNWIND $rows AS r CREATE (n:T {id: r.id}) WITH n, r MATCH (m:U {id: r.u}) CREATE (n)-[k:R2 {w: r.id * 10}]->(m) RETURN n.id AS n, m.id AS m, k.w AS w',
                    '{"rows": [{"id": 1, "u": 2}, {"id": 2, "u": 3}, {"id": 3, "u": 2}, {"id": 4, "u": 99}, {"id": 5, "u": 5}]}'),
       '{"m": 2, "n": 1, "w": 10} | {"m": 3, "n": 2, "w": 20} | {"m": 2, "n": 3, "w": 30} | {"m": 5, "n": 5, "w": 50}');
SELECT pg_temp.expect('… what it wrote',
       pg_temp.rows('MATCH (n:T) OPTIONAL MATCH (n)-[k:R2]->(m) RETURN n.id AS n, m.id AS m, k.w AS w ORDER BY n'),
       '{"m": 2, "n": 1, "w": 10} | {"m": 3, "n": 2, "w": 20} | {"m": 2, "n": 3, "w": 30} | {"m": null, "n": 4, "w": null} | {"m": 5, "n": 5, "w": 50}');
SELECT pg_temp.expect('the same, row by row (og.bulk_write off)',
       (SELECT pg_temp.rows('UNWIND $rows AS r CREATE (n:T2 {id: r.id}) WITH n, r MATCH (m:U {id: r.u}) CREATE (n)-[k:R3 {w: r.id * 10}]->(m) RETURN n.id AS n, m.id AS m, k.w AS w',
                    '{"rows": [{"id": 1, "u": 2}, {"id": 2, "u": 3}, {"id": 3, "u": 2}, {"id": 4, "u": 99}, {"id": 5, "u": 5}]}')
          FROM set_config('og.bulk_write', 'off', false)),
       '{"m": 2, "n": 1, "w": 10} | {"m": 3, "n": 2, "w": 20} | {"m": 2, "n": 3, "w": 30} | {"m": 5, "n": 5, "w": 50}');
RESET og.bulk_write;
SELECT pg_temp.expect('MERGE … WITH … MATCH … MERGE',
       pg_temp.rows('MERGE (n:Y {v: 50}) WITH n MATCH (m:U) MERGE (n)-[:M]->(m) RETURN count(*) AS c'), '{"c": 5}');
SELECT pg_temp.expect('… twice, still one each',
       pg_temp.rows('MERGE (n:Y {v: 50}) WITH n MATCH (m:U) MERGE (n)-[:M]->(m) WITH n MATCH (n)-[:M]->(x) RETURN count(x) AS c'),
       '{"c": 25}');
SELECT pg_temp.expect('… edges',
       pg_temp.rows('MATCH (:Y {v: 50})-[e:M]->() RETURN count(e) AS c'), '{"c": 5}');
SELECT pg_temp.expect('SET … WITH count … MATCH … SET',
       pg_temp.rows('MATCH (u:U) SET u.f = 1 WITH count(u) AS c MATCH (m:U) WHERE m.f = 1 SET m.g = c RETURN m.id AS id, m.g AS g ORDER BY id'),
       '{"g": 5, "id": 1} | {"g": 5, "id": 2} | {"g": 5, "id": 3} | {"g": 5, "id": 4} | {"g": 5, "id": 5}');
SELECT pg_temp.expect('DELETE … WITH … MATCH … DELETE',
       pg_temp.rows('MATCH (x:X {v: 15}) DELETE x WITH count(*) AS d MATCH (x:X) DELETE x RETURN d, count(*) AS e'),
       '{"d": 1, "e": 1}');
SELECT pg_temp.expect('… both gone', pg_temp.rows('MATCH (x:X) RETURN count(x) AS c'), '{"c": 0}');

\echo '=== scope and shape ==='
-- A variable not carried by WITH is out of scope: the MATCH binds a new one.
SELECT pg_temp.expect('a name not carried is a new variable',
       pg_temp.rows('CREATE (n:Y {v: 60}), (k:Y {v: 61}) WITH n MATCH (k:Z {v: 2}) RETURN n.v AS n, k.v AS k'),
       '{"k": 2, "n": 60}');
SELECT pg_temp.expect('aggregation in the read',
       pg_temp.rows('CREATE (n:Y {v: 62}) WITH n MATCH (m:Z) WITH n, count(m) AS c RETURN n.v AS n, c'),
       '{"c": 6, "n": 62}');
SELECT pg_temp.expect('ORDER BY … LIMIT in the read, then a write',
       pg_temp.rows('CREATE (n:Y {v: 63}) WITH n MATCH (m:Z) WITH n, m ORDER BY m.v DESC LIMIT 1 CREATE (n)-[:S]->(m) RETURN m.v AS v'),
       '{"v": 7}');
SELECT pg_temp.expect('… one relationship', pg_temp.rows('MATCH (:Y {v: 63})-[s:S]->() RETURN count(s) AS c'), '{"c": 1}');
SELECT pg_temp.expect('UNWIND then MATCH then SET',
       pg_temp.rows('CREATE (n:Y {v: 64}) WITH n UNWIND [1, 2] AS i MATCH (m:Z {v: i}) SET m.t = i * 10 RETURN n.v AS n, m.v AS v, m.t AS t ORDER BY v'),
       '{"n": 64, "t": 10, "v": 1} | {"n": 64, "t": 20, "v": 2}');
SELECT pg_temp.expect('two reads in a row',
       pg_temp.rows('CREATE (n:Y {v: 65}) WITH n MATCH (m:Z {v: 1}) WITH n, m MATCH (n) RETURN n.v AS n, m.v AS m'),
       '{"m": 1, "n": 65}');
SELECT pg_temp.expect('a read that matches nothing ends the rows',
       pg_temp.rows('CREATE (n:Y {v: 66}) WITH n MATCH (m:Z {v: 99}) CREATE (n)-[:R]->(m) RETURN count(*) AS c'), '{"c": 0}');
SELECT pg_temp.expect('… but the CREATE before it happened',
       pg_temp.rows('MATCH (n:Y {v: 66}) OPTIONAL MATCH (n)-[r]->() RETURN count(n) AS n, count(r) AS r'), '{"n": 1, "r": 0}');
SELECT pg_temp.expect('a write after a WITH that formed no rows',
       pg_temp.rows('MATCH (n:Y {v: 999}) SET n.q = 1 WITH n MATCH (m:Z) CREATE (n)-[:R]->(m) RETURN count(*) AS c'), '{"c": 0}');

\echo '=== refused, not ignored ==='
SELECT pg_temp.refused('CREATE (n:Y {v: 90}) MATCH (m:Z) RETURN m.v', '%WITH is required between CREATE and MATCH%');
SELECT pg_temp.refused('MATCH (n:Y {v: 9}) SET n.v = 91 UNWIND [1] AS i RETURN i', '%WITH is required between SET and UNWIND%');
SELECT pg_temp.refused('CREATE (n:Y {v: 92}) OPTIONAL MATCH (m:Z) RETURN m', '%WITH is required between CREATE and OPTIONAL MATCH%');
SELECT pg_temp.refused('MATCH (n:Y {v: 999}) DELETE n CALL db.labels() YIELD label RETURN label', '%WITH is required between DELETE and CALL%');
SELECT pg_temp.refused('CREATE (n:Y {v: 93}) WITH n MATCH (m:Z)', '%cannot end with MATCH%');
SELECT pg_temp.refused('CREATE (n:Y {v: 94}) RETURN n.v CREATE (m:Y {v: 95})', '%RETURN can only be the last clause%');
SELECT pg_temp.refused('CREATE (n:Y {v: 96}) CREATE INDEX FOR (x:Y) ON (x.v)', '%schema command cannot follow a write clause%');

\echo '=== row-level security: the read after a write sees what a read sees ==='
SELECT og_create_graph('h');
SELECT og_cypher('h', $$CREATE (a:P {name: 'a'}), (b:P {name: 'b'}), (h1:P {name: 'h1'}), (a)-[:K]->(b), (a)-[:K]->(h1) RETURN 1$$);
SELECT og_cypher('h', $$CREATE (:Q {name: 'seed'})-[:L]->(:Q {name: 'seed2'}) RETURN 1$$);
SELECT og_enable_rls('h', 'P', $$p_name NOT LIKE 'h%'$$);
DROP ROLE IF EXISTS og_t45_writer;
CREATE ROLE og_t45_writer;
SELECT og_grant('og_t45_writer', 'write', 'h');
GRANT EXECUTE ON FUNCTION pg_temp.rows(text, jsonb, text), pg_temp.expect(text, text, text) TO og_t45_writer;
CREATE TEMP TABLE ids AS SELECT jsonb_build_object('ps', jsonb_agg(jsonb_build_object('_id', (r->>'i')::bigint))) AS p
  FROM og_cypher('h', 'MATCH (p:P) RETURN id(p) AS i') r;
GRANT SELECT ON ids TO og_t45_writer;
SELECT pg_temp.expect('owner MATCH after CREATE',
       pg_temp.rows('CREATE (q:Q {name: ''o1''}) WITH q MATCH (p:P) RETURN p.name AS p ORDER BY p', '{}', 'h'),
       '{"p": "a"} | {"p": "b"} | {"p": "h1"}');
-- The writer role may SET but not create (ids are allocated by the owner's
-- tables), so its writes here are SETs on Q.
SET ROLE og_t45_writer;
SELECT pg_temp.expect('writer MATCH after SET',
       pg_temp.rows('MATCH (q:Q {name: ''seed''}) SET q.t = 1 WITH q MATCH (p:P) RETURN p.name AS p ORDER BY p', '{}', 'h'),
       '{"p": "a"} | {"p": "b"}');
SELECT pg_temp.expect('writer count after SET',
       pg_temp.rows('MATCH (q:Q {name: ''seed''}) SET q.t = 2 WITH q MATCH (p:P) RETURN count(p) AS c', '{}', 'h'), '{"c": 2}');
SELECT pg_temp.expect('writer unlabelled count after SET',
       pg_temp.rows('MATCH (q:Q {name: ''seed''}) SET q.t = 3 WITH q MATCH (p) RETURN count(p) AS c', '{}', 'h'), '{"c": 5}');
SELECT pg_temp.expect('writer OPTIONAL hop after SET',
       pg_temp.rows('MATCH (q:Q {name: ''seed''}) SET q.t = 4 WITH q MATCH (p:P {name: ''a''}) OPTIONAL MATCH (p)-[:K]->(m) RETURN m.name AS m', '{}', 'h'),
       '{"m": "b"}');
-- Ids of every P, the hidden one included, carried through the write: the
-- re-match finds only the visible ones, and the write after it touches only
-- them.
SELECT pg_temp.expect('writer re-match of carried ids',
       pg_temp.rows('UNWIND $ps AS p MATCH (q:Q {name: ''seed''}) SET q.t = 5 WITH p, q MATCH (p) RETURN p.name AS p ORDER BY p', p, 'h'),
       '{"p": "a"} | {"p": "b"}')
  FROM ids;
SELECT pg_temp.expect('writer writes only visible nodes',
       pg_temp.rows('UNWIND $ps AS p MATCH (q:Q {name: ''seed''}) SET q.t = 6 WITH p, q MATCH (p) SET p.seen = q.t RETURN count(*) AS c', p, 'h'),
       '{"c": 2}')
  FROM ids;
RESET ROLE;
SELECT pg_temp.expect('owner unlabelled count after SET',
       pg_temp.rows('MATCH (q:Q {name: ''seed''}) SET q.t = 6 WITH q MATCH (p) RETURN count(p) AS c', '{}', 'h'), '{"c": 6}');
SELECT pg_temp.expect('owner sees what the writer wrote',
       pg_temp.rows('MATCH (p:P) RETURN p.name AS n, p.seen AS s ORDER BY n', '{}', 'h'),
       '{"n": "a", "s": 6} | {"n": "b", "s": 6} | {"n": "h1", "s": null}');

-- A label predicate on the write path (evaluated row by row, not compiled):
-- it was an error turned into null, so `RETURN n:Lb` was null and
-- `WITH n WHERE n:Lb` dropped every row.
SELECT pg_temp.expect('label predicate after CREATE',
       pg_temp.rows('CREATE (n:Lb {v: 1}) RETURN n:Lb AS a, n:Z AS b, n:Lb:Z AS c, n:NoSuch AS d'),
       '{"a": true, "b": false, "c": false, "d": false}');
SELECT pg_temp.expect('label filter after SET',
       pg_temp.rows('MATCH (n:Lb) SET n.w = 1 WITH n WHERE n:Lb RETURN count(*) AS c'), '{"c": 1}');
SELECT pg_temp.expect('label predicate after a read after a write',
       pg_temp.rows('CREATE (n:Lb {v: 2}) WITH n MATCH (m:Lb) RETURN m.v AS v, m:Lb AS l ORDER BY v'),
       '{"l": true, "v": 1} | {"l": true, "v": 2}');

DROP OWNED BY og_t45_writer;
DROP ROLE og_t45_writer;

\echo OG_TEST_END
