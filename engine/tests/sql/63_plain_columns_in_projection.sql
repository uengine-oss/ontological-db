-- A declared property is projected as its own column (2026-12-09).
--
-- `RETURN o.kind AS g, count(DISTINCT o.no) AS n` compiled its grouping key as
-- `to_jsonb(o.kind)`. The answer was right, but a foreign source cannot group or
-- sort by that expression: the join was sent, every joined row came back, and the
-- counting happened here (a 10-hop count on a 1B-row Databricks project fetched
-- 4,971,200 rows to return 2 — 44 s against 9 s grouped at the source). The JSON
-- conversion now happens one level up, where the row is packed, so results are
-- the same and GROUP BY / DISTINCT / ORDER BY <alias> see the plain column.
\set ON_ERROR_STOP on
\pset pager off
SET TimeZone = 'UTC';

SELECT og_create_graph('pc');
SELECT og_create_type('pc', 'Trail', 'entity');
SELECT og_add_property('pc', 'Trail', 'no', 'int');
SELECT og_add_property('pc', 'Trail', 'kind', 'string');
SELECT og_add_property('pc', 'Trail', 'len', 'float');
SELECT og_add_property('pc', 'Trail', 'up', 'bool');
SELECT og_add_property('pc', 'Trail', 'at', 'datetime');
SELECT og_add_property('pc', 'Trail', 'day', 'date');
SELECT og_add_property('pc', 'Trail', 'tags', 'jsonb');
SELECT og_cypher('pc', $$CREATE
  (:Trail {no: 1, kind: 'NONE', len: 1.5, up: true,  at: datetime('2026-11-09T01:00:00+09:00'), day: date('2026-11-09'), tags: ['a'], loose: 'x'}),
  (:Trail {no: 2, kind: 'NONE', len: 2.5, up: false, at: datetime('2026-11-10T01:00:00+09:00'), day: date('2026-11-10'), tags: ['a'], loose: 'x'}),
  (:Trail {no: 3, kind: '1+1',  len: 0.5, up: true,  at: datetime('2026-11-08T01:00:00+09:00'), day: date('2026-11-08'), tags: ['b'], loose: 'y'}),
  (:Trail {no: 4})
  RETURN 1$$);

CREATE FUNCTION pg_temp.rows(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r::text, ' ' ORDER BY ord), '') FROM og_cypher('pc', q, p) WITH ORDINALITY AS t(r, ord)
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;
CREATE FUNCTION pg_temp.sql_of(q text) RETURNS text LANGUAGE sql AS $f$ SELECT og_cypher_sql('pc', q) $f$;

\echo '=== 1. the compiled SQL groups, de-duplicates and sorts by the column ==='
SELECT pg_temp.expect('GROUP BY the column',
       (SELECT (s ~ 'GROUP BY n\d+\.p_kind' AND s !~ 'GROUP BY to_jsonb')::text
          FROM pg_temp.sql_of($$MATCH (o:Trail) RETURN o.kind AS g, count(DISTINCT o.no) AS n ORDER BY n DESC$$) s), 'true');
SELECT pg_temp.expect('ORDER BY <alias> sorts the column',
       (SELECT (s ~ 'n\d+\.p_no AS o0' AND s !~ 'to_jsonb\(n\d+\.p_no\)')::text
          FROM pg_temp.sql_of($$MATCH (o:Trail) RETURN o.no AS x ORDER BY x DESC LIMIT 2$$) s), 'true');
SELECT pg_temp.expect('a jsonb property keeps its jsonb form',
       (SELECT (s ~ 'to_jsonb\(n\d+\.p_tags\)')::text
          FROM pg_temp.sql_of($$MATCH (o:Trail) RETURN o.tags AS g, count(*) AS n$$) s), 'true');
-- (`loose` became a column when it was first written; `nothing` never was)
SELECT pg_temp.expect('an undeclared property is still read from the document',
       (SELECT (s ~ '__ext -> ''nothing''')::text
          FROM pg_temp.sql_of($$MATCH (o:Trail) RETURN o.nothing AS g, count(*) AS n$$) s), 'true');

\echo '=== 2. results are what they were ==='
SELECT pg_temp.expect('group by a string',
       pg_temp.rows($$MATCH (o:Trail) RETURN o.kind AS g, count(DISTINCT o.no) AS n ORDER BY n DESC, g$$),
       '{"g": "NONE", "n": 2} {"g": "1+1", "n": 1} {"g": null, "n": 1}');
SELECT pg_temp.expect('every declared type renders as before',
       pg_temp.rows($$MATCH (o:Trail {no: 1}) RETURN o.no AS no, o.kind AS kind, o.len AS len, o.up AS up, o.at AS at, o.day AS day, o.tags AS tags, o.loose AS loose$$),
       '{"at": "2026-11-08T16:00:00+00:00", "no": 1, "up": true, "day": "2026-11-09", "len": 1.5, "kind": "NONE", "tags": ["a"], "loose": "x"}');
SELECT pg_temp.expect('a missing value is null',
       pg_temp.rows($$MATCH (o:Trail {no: 4}) RETURN o.kind AS kind, o.at AS at, o.up AS up$$),
       '{"at": null, "up": null, "kind": null}');
SELECT pg_temp.expect('group by a bool, a date, a float',
       pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.up AS up, count(*) AS n ORDER BY n DESC$$)
       || ' | ' || pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.day AS d, count(*) AS n ORDER BY d$$)
       || ' | ' || pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.len AS l, sum(o.no) AS n ORDER BY l DESC$$),
       '{"n": 2, "up": true} {"n": 1, "up": false} | {"d": "2026-11-08", "n": 1} {"d": "2026-11-09", "n": 1} {"d": "2026-11-10", "n": 1}'
       || ' | {"l": 2.5, "n": 2} {"l": 1.5, "n": 1} {"l": 0.5, "n": 3}');
SELECT pg_temp.expect('ORDER BY an alias: numbers as numbers',
       pg_temp.rows($$MATCH (o:Trail) RETURN o.no AS x ORDER BY x DESC LIMIT 2$$), '{"x": 4} {"x": 3}');
SELECT pg_temp.expect('ORDER BY an alias: instants in time order',
       pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.no AS no, o.at AS t ORDER BY t$$),
       '{"t": "2026-11-07T16:00:00+00:00", "no": 3} {"t": "2026-11-08T16:00:00+00:00", "no": 1} {"t": "2026-11-09T16:00:00+00:00", "no": 2}');
SELECT pg_temp.expect('DISTINCT',
       pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN DISTINCT o.kind AS g ORDER BY g$$), '{"g": "1+1"} {"g": "NONE"}');
SELECT pg_temp.expect('group by a jsonb property and by one added on first write',
       pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.tags AS g, count(*) AS n ORDER BY n DESC$$)
       || ' | ' || pg_temp.rows($$MATCH (o:Trail) WHERE o.no < 4 RETURN o.loose AS g, count(*) AS n ORDER BY n DESC$$),
       '{"g": ["a"], "n": 2} {"g": ["b"], "n": 1} | {"g": "x", "n": 2} {"g": "y", "n": 1}');

\echo '=== 3. a value carried through WITH is still a scalar binding ==='
SELECT pg_temp.expect('WITH, then compare and return',
       pg_temp.rows($$MATCH (o:Trail) WITH o.no AS x, o.kind AS k WHERE x > 1 AND k = 'NONE' RETURN x, k$$), '{"k": "NONE", "x": 2}');
SELECT pg_temp.expect('WITH an aggregate, then filter on the key',
       pg_temp.rows($$MATCH (o:Trail) WITH o.kind AS k, count(*) AS n WHERE k IS NOT NULL RETURN k, n ORDER BY n DESC$$),
       '{"k": "NONE", "n": 2} {"k": "1+1", "n": 1}');
SELECT pg_temp.expect('WITH a date, then use it as text',
       pg_temp.rows($$MATCH (o:Trail {no: 1}) WITH o.day AS d RETURN toString(d) + 'T00:00' AS s$$), '{"s": "2026-11-09T00:00"}');
SELECT pg_temp.expect('UNION of two projections',
       pg_temp.rows($$MATCH (o:Trail {no: 1}) RETURN o.kind AS x UNION MATCH (o:Trail {no: 3}) RETURN o.kind AS x$$) IN
         ('{"x": "NONE"} {"x": "1+1"}', '{"x": "1+1"} {"x": "NONE"}')::text, 'true');
\echo OG_TEST_END
