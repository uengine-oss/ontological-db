-- String functions a join on a rebuilt code needs (2026-12-09, found comparing a
-- 10-hop path on a 1B-row Databricks project with Neo4j Virtual Graph — an optical
-- route names its cable 'L00003590', the cable table has the number 3590):
--
--  1. `right('00000000' + toString(k.no), 8)` — left(), right(), ltrim(), rtrim(),
--     lpad(), rpad() were unknown functions.
--  2. `size(toString(k.no))` compiled to jsonb_array_length(text): size()/length()
--     of a string is its length in characters.
--  3. The rebuilt code compares as plain SQL text functions, the form a foreign
--     source can evaluate (databricks_fdw sends substring/left/right/lpad/rpad/
--     char_length/|| and text → integer casts with constant arguments).
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('sf');
SELECT og_create_type('sf', 'Cable', 'entity');
SELECT og_add_property('sf', 'Cable', 'no', 'int');
SELECT og_add_property('sf', 'Cable', 'name', 'string');
SELECT og_create_type('sf', 'Route', 'entity');
SELECT og_add_property('sf', 'Route', 'cable_ref', 'string');
SELECT og_cypher('sf', $$CREATE (:Cable {no: 32, name: '백본 #2'}), (:Cable {no: 3590, name: 'access'}),
                              (:Route {cable_ref: 'L00000032', hop: 1}), (:Route {cable_ref: 'L00003590', hop: 2}),
                              (:Route {cable_ref: 'L00000007', hop: 3}),
                              (:Loose {code: 'abc', tags: ['x', 'y', 'z']}) RETURN 1$$);

CREATE FUNCTION pg_temp.one(q text, p jsonb DEFAULT '{}') RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(coalesce(r->>'x', 'null'), ',' ORDER BY r->>'x'), '')
    FROM og_cypher('sf', q, p) AS r
$f$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

\echo '=== 1. left / right / ltrim / rtrim / lpad / rpad ==='
SELECT pg_temp.expect('left',  pg_temp.one($$RETURN left('abcdef', 2) AS x$$), 'ab');
SELECT pg_temp.expect('right', pg_temp.one($$RETURN right('abcdef', 2) AS x$$), 'ef');
SELECT pg_temp.expect('right, shorter than asked', pg_temp.one($$RETURN right('ab', 5) AS x$$), 'ab');
SELECT pg_temp.expect('ltrim', pg_temp.one($$RETURN ltrim('  a b ') + '|' AS x$$), 'a b |');
SELECT pg_temp.expect('rtrim', pg_temp.one($$RETURN '|' + rtrim('  a b ') AS x$$), '|  a b');
SELECT pg_temp.expect('lpad',  pg_temp.one($$RETURN lpad('32', 8, '0') AS x$$), '00000032');
SELECT pg_temp.expect('lpad, default fill', pg_temp.one($$RETURN lpad('ab', 4) + '|' AS x$$), '  ab|');
SELECT pg_temp.expect('rpad',  pg_temp.one($$RETURN rpad('ab', 5, 'xy') AS x$$), 'abxyx');
SELECT pg_temp.expect('apoc.text.lpad', pg_temp.one($$RETURN apoc.text.lpad('7', 3, '0') AS x$$), '007');
SELECT pg_temp.expect('on a typed number',
       pg_temp.one($$MATCH (k:Cable {no: 32}) RETURN 'L' + right('00000000' + toString(k.no), 8) AS x$$), 'L00000032');
SELECT pg_temp.expect('on a parameter',
       pg_temp.one($$RETURN right($s, 3) AS x$$, '{"s": "L00003590"}'), '590');
SELECT pg_temp.expect('on an unwound value',
       pg_temp.one($$UNWIND ['L00000032', 'L00003590'] AS s RETURN right(s, 4) AS x$$), '0032,3590');
SELECT pg_temp.expect('on an element of a list',
       pg_temp.one($$MATCH (n:Loose) RETURN lpad(head(n.tags), 3, '-') AS x$$), '--x');
DO $$
BEGIN
  PERFORM og_cypher('sf', 'RETURN left(''abc'') AS x');
  RAISE EXCEPTION 'left() with one argument compiled';
EXCEPTION WHEN OTHERS THEN
  IF SQLERRM NOT LIKE '%argument(s) it does not take%' THEN RAISE; END IF;
END
$$;

\echo '=== 2. size() / length() of a string ==='
SELECT pg_temp.expect('size of toString()',
       pg_temp.one($$MATCH (k:Cable {no: 3590}) RETURN size(toString(k.no)) AS x$$), '4');
SELECT pg_temp.expect('size of a typed string, in characters',
       pg_temp.one($$MATCH (k:Cable {no: 32}) RETURN size(k.name) AS x$$), '5');
SELECT pg_temp.expect('size of a literal', pg_temp.one($$RETURN size('한글ab') AS x$$), '4');
SELECT pg_temp.expect('size of a concatenation', pg_temp.one($$RETURN size('L' + 'ab') AS x$$), '3');
SELECT pg_temp.expect('size of an undeclared string property',
       pg_temp.one($$MATCH (n:Loose) RETURN size(n.code) AS x$$), '3');
SELECT pg_temp.expect('size of an undeclared list property',
       pg_temp.one($$MATCH (n:Loose) RETURN size(n.tags) AS x$$), '3');
SELECT pg_temp.expect('size of a missing property is null',
       pg_temp.one($$MATCH (n:Loose) RETURN size(n.nothing) AS x$$), 'null');
SELECT pg_temp.expect('size of an unwound string',
       pg_temp.one($$UNWIND ['ab', 'abcd'] AS s RETURN size(s) AS x$$), '2,4');
SELECT pg_temp.expect('size of a list literal', pg_temp.one($$RETURN size([1, 2, 3]) AS x$$), '3');
SELECT pg_temp.expect('size of collect()',
       pg_temp.one($$MATCH (r:Route) RETURN size(collect(r.hop)) AS x$$), '3');
SELECT pg_temp.expect('padding to a width computed from size()',
       pg_temp.one($$MATCH (k:Cable {no: 32}) RETURN substring('L00000000', 0, 9 - size(toString(k.no))) + toString(k.no) AS x$$),
       'L00000032');

\echo '=== 3. a join on the rebuilt code ==='
SELECT pg_temp.expect('number → code, right()',
       pg_temp.one($$MATCH (k:Cable), (r:Route) WHERE r.cable_ref = 'L' + right('00000000' + toString(k.no), 8) RETURN r.hop AS x$$), '1,2');
SELECT pg_temp.expect('number → code, lpad()',
       pg_temp.one($$MATCH (k:Cable), (r:Route) WHERE r.cable_ref = 'L' + lpad(toString(k.no), 8, '0') RETURN r.hop AS x$$), '1,2');
SELECT pg_temp.expect('code → number',
       pg_temp.one($$MATCH (k:Cable), (r:Route) WHERE toInteger(substring(r.cable_ref, 1)) = k.no RETURN r.hop AS x$$), '1,2');
-- the comparison stays plain SQL on plain columns: no jsonb, no IS NOT DISTINCT FROM
SELECT pg_temp.expect('compiled as text functions',
       (SELECT (sql LIKE '%right((%' AND sql NOT LIKE '%jsonb_array_length%' AND sql NOT LIKE '%IS NOT DISTINCT%')::text
          FROM og_cypher_sql('sf', $$MATCH (k:Cable), (r:Route) WHERE r.cable_ref = 'L' + right('00000000' + toString(k.no), 8) RETURN r.hop AS x$$) AS sql),
       'true');

\echo OG_TEST_END
