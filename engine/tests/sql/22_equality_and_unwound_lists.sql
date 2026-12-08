-- Equality between two expressions, and UNWIND lists matched against columns
-- (2026-12-08, measured on a 1B-row Databricks project through Studio):
--
--  1. `WHERE a.k = b.k` compiled to `IS NOT DISTINCT FROM`: nulls joined to
--     nulls (Cypher: `null = null` is null, the row is dropped), and a foreign
--     server could not use it — 51.6 s against 1.4 s for `{k: a.k}`.
--  2. `UNWIND $rows AS r MATCH (n {k: r.k})` sent nothing to a foreign
--     server; the whole table came back to be joined (66.8 s). The list is
--     now restated as a constant array the source receives.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('eq');
SELECT og_cypher('eq', $$CREATE (:A {name:'a1', k:1}), (:A {name:'a2'}), (:B {name:'b1', k:1}), (:B {name:'b2'}), (:B {name:'b3', k:3}) RETURN 1$$);

CREATE FUNCTION pg_temp.names(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(coalesce(r->>'x', 'null'), ',' ORDER BY r->>'x'), '')
    FROM og_cypher('eq', q, p) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

\echo '=== 1. = between expressions is three-valued ==='
SELECT pg_temp.expect('WHERE join skips nulls',
       pg_temp.names($$MATCH (a:A), (b:B) WHERE a.k = b.k RETURN b.name AS x$$), 'b1');
SELECT pg_temp.expect('<> skips nulls',
       pg_temp.names($$MATCH (a:A), (b:B) WHERE a.k <> b.k RETURN b.name AS x$$), 'b3');
SELECT pg_temp.expect('null = null returns null',
       pg_temp.names($$MATCH (a:A {name:'a2'}), (b:B {name:'b2'}) RETURN a.k = b.k AS x$$), 'null');
SELECT pg_temp.expect('pattern form agrees',
       pg_temp.names($$MATCH (a:A), (b:B {k: a.k}) RETURN b.name AS x$$), 'b1');
SELECT pg_temp.expect('compiled as =',
       (SELECT (og_cypher_sql('eq', 'MATCH (a:A), (b:B) WHERE a.k = b.k RETURN a') LIKE '%IS NOT DISTINCT%')::text), 'false');

\echo '=== 2. UNWIND $list matched against a typed column ==='
SELECT pg_temp.expect('restated as a constant array',
       (SELECT (og_cypher_sql('eq', 'UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b') LIKE '%og__param_list%')::text), 'true');
SELECT pg_temp.expect('also from WHERE',
       (SELECT (og_cypher_sql('eq', 'UNWIND $rows AS r MATCH (b:B) WHERE b.k = r.k RETURN b') LIKE '%og__param_list%')::text), 'true');
SELECT pg_temp.expect('pattern',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b.name AS x$$, '{"rows":[{"k":1},{"k":3},{"k":9}]}'), 'b1,b3');
SELECT pg_temp.expect('WHERE',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:B) WHERE r.k = b.k RETURN b.name AS x$$, '{"rows":[{"k":3}]}'), 'b3');
SELECT pg_temp.expect('row per list entry',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b.name AS x$$, '{"rows":[{"k":1},{"k":1}]}'), 'b1,b1');
SELECT pg_temp.expect('null and missing keys match nothing',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b.name AS x$$, '{"rows":[{"k":null},{"z":1},{"k":3}]}'), 'b3');
SELECT pg_temp.expect('empty list',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b.name AS x$$, '{"rows":[]}'), '');
SELECT pg_temp.expect('rebound alias is not restated',
       (SELECT (og_cypher_sql('eq', 'UNWIND $rows AS r WITH r.k AS k, {k: 1} AS r MATCH (b:B {k: r.k}) RETURN b') LIKE '%og__param_list%')::text), 'false');
SELECT pg_temp.expect('OPTIONAL MATCH keeps unmatched rows',
       pg_temp.names($$UNWIND $rows AS r OPTIONAL MATCH (b:B {k: r.k}) RETURN coalesce(b.name, 'none') AS x$$, '{"rows":[{"k":1},{"k":9}]}'), 'b1,none');

\echo '=== a database without og__param_list compiles as before ==='
ALTER EXTENSION ontological DROP FUNCTION og__param_list(jsonb, text);
ALTER FUNCTION og__param_list(jsonb, text) RENAME TO og__param_list_away;
SELECT og_cypher('eq', 'CREATE (:C {k: 5}) RETURN 1');  -- new schema version: nothing cached
SELECT pg_temp.expect('no helper, no restatement',
       (SELECT (og_cypher_sql('eq', 'UNWIND $rows AS r MATCH (b:B {k: r.k}) RETURN b') LIKE '%og__param_list%')::text), 'false');
SELECT pg_temp.expect('no helper, same answer',
       pg_temp.names($$UNWIND $rows AS r MATCH (b:C {k: r.k}) RETURN b.k AS x$$, '{"rows":[{"k":5}]}'), '5');
ALTER FUNCTION og__param_list_away(jsonb, text) RENAME TO og__param_list;
ALTER EXTENSION ontological ADD FUNCTION og__param_list(jsonb, text);
\echo OG_TEST_END
