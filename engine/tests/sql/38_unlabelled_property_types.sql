-- Property comparisons on unlabelled nodes follow Cypher's value equality (D33, defect E31).
--
-- An unlabelled node's property has no declared column: it is read out of the
-- union of the graph's node types, out of __ext, or per id through
-- og__node_prop when a hop reaches the node. It was read as text, so
--   * `(m {x: 1})`, `MERGE (n:NewLabel {x: 1})` failed with `text = integer`;
--   * `WHERE m.x = 1` cast the text to bigint and failed on the first string;
--   * `WHERE m.k IN [1, 2]` looked for the JSON string "1" and found nothing;
--   * `ORDER BY m.x` sorted numbers as text (10 before 9);
--   * `m.x = '1'` matched a stored integer 1.
-- Now the JSON value is compared: 1 = 1.0, 1 <> '1', an ordering only between
-- numbers, strings or booleans (null otherwise), lists element by element. A
-- declared column against a literal of another kind answers the same way
-- (it used to cast the literal), so `(m {x: v})` equals the union over every
-- type T of `(m:T {x: v})`, which this file checks for each query shape.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- The k of every row, sorted, comma-separated ('' for none).
CREATE FUNCTION pg_temp.ks(q text, params jsonb DEFAULT '{}') RETURNS text
LANGUAGE sql AS $$
    SELECT coalesce(string_agg(r ->> 'k', ',' ORDER BY (r ->> 'k')::int), '')
      FROM og_cypher('u', q, params) r
$$;

-- `tmpl` with {L} unlabelled, against the union of {L} = :A, :B, ... — and
-- against the expected keys.
CREATE FUNCTION pg_temp.same(tmpl text, want text, params jsonb DEFAULT '{}') RETURNS void
LANGUAGE plpgsql AS $$
DECLARE un text; lab text; l text; parts text[] := '{}';
BEGIN
    un := pg_temp.ks(replace(tmpl, '{L}', ''), params);
    -- F (a date column) has its own checks below: a string literal that is
    -- not a date is an error against it, labelled, as it always was.
    FOREACH l IN ARRAY ARRAY['A', 'B', 'C', 'D', 'E', 'G'] LOOP
        parts := parts || pg_temp.ks(replace(tmpl, '{L}', ':' || l), params);
    END LOOP;
    SELECT coalesce(string_agg(x, ',' ORDER BY x::int), '') INTO lab
      FROM unnest(parts) p, regexp_split_to_table(p, ',') x WHERE x <> '';
    PERFORM pg_temp.expect(tmpl || ' (unlabelled)', un, want);
    -- k 12 is F's node: the unlabelled answer has it, the union here not.
    PERFORM pg_temp.expect(tmpl || ' (labelled, per type)', lab,
                           array_to_string(array_remove(string_to_array(want, ','), '12'), ','));
END $$;

-- x is bigint on A, text on B, float on C, boolean on D, a list (kept in
-- __ext) on E, a date on F; G has no x. S reaches every node by one hop.
SELECT og_create_graph('u');
SELECT og_create_type('u', 'F', 'entity');
SELECT og_add_property('u', 'F', 'x', 'date');
SELECT og_cypher('u', 'CREATE (:A {x: 1, k: 1}), (:A {x: 2, k: 2}), (:A {x: 10, k: 3})');
SELECT og_cypher('u', 'CREATE (:B {x: ''1'', k: 4}), (:B {x: ''abc'', k: 5}), (:B {x: ''10'', k: 6})');
SELECT og_cypher('u', 'CREATE (:C {x: 1.0, k: 7}), (:C {x: 2.5, k: 8})');
SELECT og_cypher('u', 'CREATE (:D {x: true, k: 9}), (:D {x: false, k: 10})');
SELECT og_cypher('u', 'CREATE (:E {x: [1, 2], k: 11})');
SELECT og_cypher('u', 'CREATE (:F {x: ''2024-01-02'', k: 12})');
SELECT og_cypher('u', 'CREATE (:G {k: 13})');
SELECT og_cypher('u', 'CREATE (:S {k: 0})');
SELECT og_cypher('u', 'MATCH (s:S), (m) WHERE NOT m:S CREATE (s)-[:R]->(m)');

DO $$
DECLARE hop text := 'MATCH (s:S {k: 0})-[:R]->(m{L})';
BEGIN
    -- Equality: 1 = 1.0, 1 <> '1', true is not 1.
    PERFORM pg_temp.same('MATCH (m{L} {x: 1}) RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = 1 RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = 1.0 RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same('MATCH (m{L} {x: ''1''}) RETURN m.k AS k', '4');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = ''1'' RETURN m.k AS k', '4');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = true RETURN m.k AS k', '9');
    PERFORM pg_temp.same('MATCH (m{L} {x: false}) RETURN m.k AS k', '10');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = [1, 2] RETURN m.k AS k', '11');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x = -3 RETURN m.k AS k', '');
    -- <> is true across kinds and null where x is missing.
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x <> 1 RETURN m.k AS k', '2,3,4,5,6,8,9,10,11,12');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE NOT (m.x = 1) RETURN m.k AS k', '2,3,4,5,6,8,9,10,11,12');
    -- Orderings compare like with like only.
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x > 1 RETURN m.k AS k', '2,3,8');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x >= 2 RETURN m.k AS k', '2,3,8');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE 2 > m.x RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE NOT (m.x > 1) RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x < ''b'' RETURN m.k AS k', '4,5,6,12');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x > false RETURN m.k AS k', '9');
    -- String predicates read the value as text, as on a declared column.
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x STARTS WITH ''1'' RETURN m.k AS k', '1,3,4,6,7');
    -- IS NULL.
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x IS NULL AND m.k > 0 RETURN m.k AS k', '13');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x IS NOT NULL AND m.k < 5 RETURN m.k AS k', '1,2,3,4');
    -- IN: numbers find numbers, a list finds an equal list and not its elements.
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.k IN [1, 2] RETURN m.k AS k', '1,2');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x IN [1, ''abc''] RETURN m.k AS k', '1,5,7');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x IN [[1, 2], 3] RETURN m.k AS k', '11');
    PERFORM pg_temp.same('MATCH (m{L}) WHERE m.x IN [1, 2, 3] AND m.k > 2 RETURN m.k AS k', '7');
    -- Parameters and values of another node.
    -- (A parameter against a declared column keeps its old reading; see below.)
    PERFORM pg_temp.expect('param 1', pg_temp.ks('MATCH (m) WHERE m.x = $v RETURN m.k AS k', '{"v": 1}'), '1,7');
    PERFORM pg_temp.expect('param abc', pg_temp.ks('MATCH (m) WHERE m.x = $v RETURN m.k AS k', '{"v": "abc"}'), '5');
    PERFORM pg_temp.expect('param 2.5', pg_temp.ks('MATCH (m {x: $v}) RETURN m.k AS k', '{"v": 2.5}'), '8');
    PERFORM pg_temp.expect('param list', pg_temp.ks('MATCH (m {x: $v}) RETURN m.k AS k', '{"v": [1, 2]}'), '11');
    PERFORM pg_temp.expect('param missing', pg_temp.ks('MATCH (m {x: $v}) RETURN m.k AS k'), '');
    PERFORM pg_temp.same('MATCH (a:A {k: 2}), (m{L}) WHERE m.x = a.x RETURN m.k AS k', '2');
    PERFORM pg_temp.same('MATCH (b:B {k: 6}), (m{L}) WHERE m.x = b.x RETURN m.k AS k', '6');
    -- The same through a hop: the node is read per id (og__node_prop).
    PERFORM pg_temp.same(hop || ' WHERE m.x = 1 RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same(replace(hop, '(m{L})', '(m{L} {x: 1})') || ' RETURN m.k AS k', '1,7');
    PERFORM pg_temp.same(hop || ' WHERE m.x > 1 RETURN m.k AS k', '2,3,8');
    PERFORM pg_temp.same(hop || ' WHERE m.x IN [2, ''10''] RETURN m.k AS k', '2,6');
    PERFORM pg_temp.same(hop || ' WHERE m.x = ''abc'' RETURN m.k AS k', '5');
END $$;

-- The date column: a string is how a date is written, so it is compared at
-- the column's type labelled and as the stored string unlabelled; a number
-- or a boolean equals no date.
SELECT pg_temp.expect('date, labelled', pg_temp.ks('MATCH (m:F {x: ''2024-01-02''}) RETURN m.k AS k'), '12');
SELECT pg_temp.expect('date, unlabelled', pg_temp.ks('MATCH (m {x: ''2024-01-02''}) RETURN m.k AS k'), '12');
SELECT pg_temp.expect('date range, labelled',
    pg_temp.ks('MATCH (m:F) WHERE m.x > ''2024-01-01'' AND m.x < ''2025-01-01'' RETURN m.k AS k'), '12');
SELECT pg_temp.expect('date range, unlabelled',
    pg_temp.ks('MATCH (m) WHERE m.x > ''2024-01-01'' AND m.x < ''2025-01-01'' RETURN m.k AS k'), '12');
SELECT pg_temp.expect('date against a number', pg_temp.ks('MATCH (m:F) WHERE m.x = 1 OR m.x IN [1, true] RETURN m.k AS k'), '');
SELECT pg_temp.expect('date against a string column',
    pg_temp.ks('MATCH (m:F), (b:B) WHERE m.x = b.x RETURN m.k AS k'), '');

-- A parameter against a declared column is still read at the column's type
-- (a driver may send a number as a string, and the index stays usable): the
-- one place a labelled node still says 1 = '1' (and 1 = true on a boolean).
SELECT pg_temp.expect('parameter on a text column', pg_temp.ks('MATCH (m:B) WHERE m.x = $v RETURN m.k AS k', '{"v": 1}'), '4');
SELECT pg_temp.expect('parameter on a bigint column', pg_temp.ks('MATCH (m:A) WHERE m.x = $v RETURN m.k AS k', '{"v": "1"}'), '1');

-- ORDER BY: numbers as numbers, kinds in Cypher's order (lists, strings,
-- booleans, numbers, then null); descending reverses all of it.
SELECT pg_temp.expect('order by, unlabelled',
    (SELECT string_agg(r ->> 'k', ',') FROM og_cypher('u', 'MATCH (m) WHERE m.k > 0 RETURN m.k AS k ORDER BY m.x, m.k') r),
    '11,4,6,12,5,10,9,1,7,2,8,3,13');
SELECT pg_temp.expect('order by desc, unlabelled',
    (SELECT string_agg(r ->> 'k', ',') FROM og_cypher('u', 'MATCH (m) WHERE m.k > 0 AND m.k <> 13 RETURN m.k AS k ORDER BY m.x DESC, m.k') r),
    '3,8,2,1,7,9,10,5,12,6,4,11');
SELECT pg_temp.expect('order by a number, unlabelled',
    (SELECT string_agg(r ->> 'k', ',') FROM og_cypher('u', 'MATCH (m) RETURN m.k AS k ORDER BY m.k DESC LIMIT 5') r),
    '13,12,11,10,9');
SELECT pg_temp.expect('order by, hop',
    (SELECT string_agg(r ->> 'k', ',') FROM og_cypher('u', 'MATCH (:S)-[:R]->(m) WHERE m:A OR m:C RETURN m.k AS k ORDER BY m.x DESC, m.k') r),
    '3,8,2,1,7');
SELECT pg_temp.expect('order by with aggregate',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MATCH (m) WHERE m:A OR m:C RETURN m.x AS x, count(*) AS n ORDER BY m.x') r),
    '{"n": 2, "x": 1} {"n": 1, "x": 2} {"n": 1, "x": 2.5} {"n": 1, "x": 10}');

-- MERGE on a label that does not exist yet compiles its match against the
-- unlabelled reading; it creates once and then finds what it created.
SELECT pg_temp.expect('merge new label',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MERGE (n:NewL {x: 1, s: ''a''}) RETURN n.x AS x, n.s AS s') r),
    '{"s": "a", "x": 1}');
SELECT pg_temp.expect('merge new label again',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MERGE (n:NewL {x: 1, s: ''a''}) RETURN n.x AS x') r),
    '{"x": 1}');
SELECT pg_temp.expect('merge created once',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MATCH (n:NewL) RETURN count(n) AS c') r), '{"c": 1}');
SELECT pg_temp.expect('merge a float on the new label finds the integer',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MERGE (n:NewL {x: 1.0}) RETURN count(n) AS c') r), '{"c": 1}');
SELECT pg_temp.expect('still one',
    (SELECT string_agg(r::text, ' ') FROM og_cypher('u', 'MATCH (n:NewL) RETURN count(n) AS c') r), '{"c": 1}');

-- A relationship's undeclared property (kept in __ext: a list) compares the same way.
SELECT og_cypher('u', 'MATCH (a:A {k: 1}), (b:A {k: 2}) CREATE (a)-[:T {w: [1, 2]}]->(b)');
SELECT pg_temp.expect('rel list property',
    pg_temp.ks('MATCH (a)-[t:T {w: [1, 2]}]->(b) RETURN b.k AS k'), '2');
SELECT pg_temp.expect('rel list property, where',
    pg_temp.ks('MATCH (a)-[t:T]->(b) WHERE t.w = [1, 2] RETURN b.k AS k'), '2');

-- The same on the per-id read a database without og__node_prop uses.
ALTER EXTENSION ontological DROP FUNCTION og__node_json(int8, int4, int8);
ALTER EXTENSION ontological DROP FUNCTION og__node_prop(int8, int4, text, int8);
DROP FUNCTION og__node_json(int8, int4, int8);
DROP FUNCTION og__node_prop(int8, int4, text, int8);
\c
\set ON_ERROR_STOP on
SET client_min_messages = warning;
DO $$
DECLARE r text;
BEGIN
    SELECT coalesce(string_agg(x ->> 'k', ',' ORDER BY (x ->> 'k')::int), '') INTO r
      FROM og_cypher('u', 'MATCH (s:S {k: 0})-[:R]->(m) WHERE m.x = 1 RETURN m.k AS k') x;
    IF r <> '1,7' THEN RAISE EXCEPTION 'old per-id read: got %', r; END IF;
    SELECT coalesce(string_agg(x ->> 'k', ',' ORDER BY (x ->> 'k')::int), '') INTO r
      FROM og_cypher('u', 'MATCH (s:S {k: 0})-[:R]->(m {x: 1}) RETURN m.k AS k') x;
    IF r <> '1,7' THEN RAISE EXCEPTION 'old per-id read, inline: got %', r; END IF;
    SELECT coalesce(string_agg(x ->> 'k', ',' ORDER BY (x ->> 'k')::int), '') INTO r
      FROM og_cypher('u', 'MATCH (s:S {k: 0})-[:R]->(m) WHERE m.x > 1 RETURN m.k AS k') x;
    IF r <> '2,3,8' THEN RAISE EXCEPTION 'old per-id read, ordering: got %', r; END IF;
END $$;

\echo OG_TEST_END
