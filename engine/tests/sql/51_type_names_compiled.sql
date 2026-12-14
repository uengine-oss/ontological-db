-- Type names written in when the query is compiled, for any number of types (D44, 2026-12-14).
--
-- D43 wrote a labelled node's `_type` and labels() as a CASE on the type id
-- for up to 16 types; past that, and for `type(r)` of an unlabelled
-- relationship, they stayed `og_type_name(…)` / `og_supertypes(…)` per row
-- (labels() of a node under a root with 300 subtypes: 1.4 s for 20,000
-- rows). Now more than 16 types are one array subscripted by the type id
-- (`'[lo:hi]={…}'::text[]` / `jsonb[]`), `type(r)` of any relationship lists
-- the graph's relationship types, `n:Label` of a node bound to a subtype of
-- the label is `true` without a list, and the hierarchy is read once per
-- compile. The catalog call stays as the fallback for an id not listed.
--
-- Every answer is checked against the per-row catalog functions themselves
-- (owner and an RLS-limited reader); type names with quotes, backslashes,
-- commas and braces, the name NULL, a type with two parents, the null of an
-- OPTIONAL MATCH; then a new subtype and a renamed type after the queries
-- were compiled and cached.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', what, got, want;
    END IF;
END $$;

-- Rows of q (each with `i`, an element id) whose column `col` differs from
-- what the per-row catalog function gives for that element, and the row
-- count: "<bad> of <rows>". kind: labels, type (a name), or sub:<Label>
-- (n:Label, as og_is_subtype says); a null element's labels() is [], its
-- type and label check null.
CREATE FUNCTION pg_temp.check(q text, col text, kind text) RETURNS text
LANGUAGE plpgsql AS $$
DECLARE bad int; n int;
BEGIN
    SELECT count(*) FILTER (WHERE r -> col IS DISTINCT FROM (
             CASE WHEN kind = 'labels' THEN to_jsonb(ARRAY(
                       SELECT og_type_name(t) FROM unnest(og_supertypes(og_id_type((r ->> 'i')::int8))) AS t))
                  WHEN r -> 'i' = 'null'::jsonb THEN 'null'::jsonb
                  WHEN kind = 'type' THEN to_jsonb(og_type_name(og_id_type((r ->> 'i')::int8)))
                  ELSE to_jsonb(og_is_subtype(og_id_type((r ->> 'i')::int8),
                                              og_type_id('tn', substr(kind, 5))))
             END)),
           count(*)
      INTO bad, n FROM og_cypher('tn', q) AS r;
    RETURN bad || ' of ' || n;
END $$;

-- Whether the compiled SQL of q contains (must = true) or lacks s.
CREATE FUNCTION pg_temp.sql_has(q text, s text, must bool DEFAULT true) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE c text := og_cypher_sql('tn', q);
BEGIN
    IF (position(s IN c) > 0) IS DISTINCT FROM must THEN
        RAISE EXCEPTION 'compiled SQL of % % [%]:%', q,
            CASE WHEN must THEN 'lacks' ELSE 'has' END, s, c;
    END IF;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.expect(text, text, text), pg_temp.check(text, text, text) TO PUBLIC;

SELECT og_create_graph('tn');
-- A > A1..A20 (21 types under A), A3 > A3x, M under A3 and B (two parents),
-- and two awkward names under A.
SELECT og_create_type('tn', 'A', 'entity');
SELECT og_add_property('tn', 'A', 'name', 'string');
SELECT og_create_type('tn', 'B', 'entity');
SELECT og_add_property('tn', 'B', 'name', 'string');
DO $$ BEGIN
  FOR i IN 1..20 LOOP PERFORM og_create_type('tn', 'A' || i, 'entity', ARRAY['A']); END LOOP;
END $$;
SELECT og_create_type('tn', 'A3x', 'entity', ARRAY['A3']);
SELECT og_create_type('tn', 'M', 'entity', ARRAY['A3', 'B']);
SELECT og_create_type('tn', $n$Q"x\y,{}'$n$, 'entity', ARRAY['A']);
SELECT og_create_type('tn', 'NULL', 'entity', ARRAY['A']);
-- 18 relationship types (more than 16).
DO $$ BEGIN
  FOR i IN 1..18 LOOP PERFORM og_create_type('tn', 'R' || i, 'relation'); END LOOP;
END $$;
-- One node per entity type; names starting with h are hidden from the reader.
DO $$ DECLARE t text; k int := 0; BEGIN
  FOR t IN SELECT name FROM og_catalog.type WHERE graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'tn') AND kind = 'e' ORDER BY type_id LOOP
    k := k + 1;
    PERFORM og_create_node('tn', t, jsonb_build_object('name', CASE WHEN k % 5 = 0 THEN 'h' ELSE 'n' END || k));
  END LOOP;
END $$;
-- Edges of every relationship type, from each node to the next.
DO $$ DECLARE ids int8[]; BEGIN
  SELECT array_agg((r ->> 'i')::int8 ORDER BY (r ->> 'i')::int8) INTO ids FROM og_cypher('tn', 'MATCH (n) RETURN id(n) AS i') r;
  FOR i IN 1..array_length(ids, 1) - 1 LOOP
    PERFORM og_create_edge('tn', 'R' || (1 + i % 18), ids[i], ids[i + 1]);
  END LOOP;
END $$;
SELECT og_enable_rls('tn', 'A', $$p_name NOT LIKE 'h%'$$);
SELECT og_enable_rls('tn', 'B', $$p_name NOT LIKE 'h%'$$);
ANALYZE;
DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t51_reader') THEN CREATE ROLE og_t51_reader; END IF;
END $$;
SELECT og_grant('og_t51_reader', 'read', 'tn');

CREATE TEMP TABLE cases (q text, col text, kind text, owner text, reader text);
GRANT SELECT ON cases TO og_t51_reader;
INSERT INTO cases VALUES
  ('MATCH (n:A) RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 25', '0 of 20'),
  ('MATCH (n:A) RETURN id(n) AS i, n AS m', 'm', 'node', '0 of 25', '0 of 20'),
  ('MATCH (n:A3) RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 3', '0 of 2'),
  ('MATCH (n:B) RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 2', '0 of 2'),
  ('MATCH (n:A) WITH n RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 25', '0 of 20'),
  ('MATCH (n) RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 26', '0 of 21'),
  ('MATCH (a)-[:R1]->(n) RETURN id(n) AS i, labels(n) AS l', 'l', 'labels', '0 of 1', '0 of 1'),
  ('MATCH ()-[r]->() RETURN id(r) AS i, type(r) AS t', 't', 'type', '0 of 25', '0 of 15'),
  ('MATCH (a:A)-[r]->(b) RETURN id(r) AS i, type(r) AS t', 't', 'type', '0 of 24', '0 of 14'),
  ('MATCH ()-[r]->() WITH r RETURN id(r) AS i, type(r) AS t', 't', 'type', '0 of 25', '0 of 15'),
  ('MATCH (n:A3) RETURN id(n) AS i, n:A AS x', 'x', 'sub:A', '0 of 3', '0 of 2'),
  ('MATCH (n:A3) RETURN id(n) AS i, n:B AS x', 'x', 'sub:B', '0 of 3', '0 of 2'),
  ('MATCH (n:A) RETURN id(n) AS i, n:A3 AS x', 'x', 'sub:A3', '0 of 25', '0 of 20'),
  ('MATCH (n:A) WITH n RETURN id(n) AS i, n:B AS x', 'x', 'sub:B', '0 of 25', '0 of 20'),
  -- an OPTIONAL MATCH that finds nothing: null id, null labels, null label check
  ('MATCH (a:B) OPTIONAL MATCH (a)-[:R1]->(m:A20) RETURN id(m) AS i, labels(m) AS l', 'l', 'labels', '0 of 2', '0 of 2'),
  ('MATCH (a:B) OPTIONAL MATCH (a)-[:R1]->(m:A20) RETURN id(m) AS i, m:A AS x', 'x', 'sub:A', '0 of 2', '0 of 2');

\echo '=== answers as the per-row catalog functions give them (owner, reader) ==='
-- `n AS m`: its `_type`, checked as a name.
CREATE FUNCTION pg_temp.run(who text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE c record; got text;
BEGIN
    FOR c IN SELECT * FROM cases LOOP
        IF c.kind = 'node' THEN
            SELECT count(*) FILTER (WHERE r -> 'm' ->> '_type' IS DISTINCT FROM og_type_name(og_id_type((r ->> 'i')::int8)))
                   || ' of ' || count(*) INTO got FROM og_cypher('tn', c.q) r;
        ELSE
            got := pg_temp.check(c.q, c.col, c.kind);
        END IF;
        PERFORM pg_temp.expect(who || ': ' || c.q, got, CASE WHEN who = 'owner' THEN c.owner ELSE c.reader END);
    END LOOP;
END $$;
GRANT EXECUTE ON FUNCTION pg_temp.run(text) TO PUBLIC;
SELECT pg_temp.run('owner');
SET ROLE og_t51_reader;
SELECT pg_temp.run('reader');
RESET ROLE;
-- The awkward names come out as they are.
SELECT pg_temp.expect('awkward names',
       (SELECT string_agg(jsonb_build_object('l', r -> 'l', 't', r -> 'm' -> '_type')::text, ' | ' ORDER BY r::text)
          FROM og_cypher('tn', 'MATCH (n:A) RETURN labels(n) AS l, n AS m') r
         WHERE r -> 'l' ->> 1 IN ('NULL', $n$Q"x\y,{}'$n$)),
       $${"l": ["A", "NULL"], "t": "NULL"} | {"l": ["A", "Q\"x\\y,{}'"], "t": "Q\"x\\y,{}'"}$$);

\echo '=== the compiled SQL: constants, not a catalog call per row ==='
SELECT pg_temp.sql_has('MATCH (n:A) RETURN labels(n)', '::jsonb[])[n1.type_id]');
SELECT pg_temp.sql_has('MATCH (n:A) RETURN n', '::text[])[n1.type_id]');
SELECT pg_temp.sql_has('MATCH (n:A) WITH n RETURN labels(n)', '::jsonb[])[og_id_type(');
SELECT pg_temp.sql_has('MATCH ()-[r]->() RETURN type(r)', '::text[])[og_id_type(');
SELECT pg_temp.sql_has('MATCH ()-[r]->() RETURN type(r)', 'og_type_name(og_id_type(u4.eid)) AS c0', false);
-- Up to 16 types it is still the CASE of D43.
SELECT pg_temp.sql_has('MATCH (n:A3) RETURN labels(n)', 'WHEN ');
-- A node bound to a subtype of the label has it: no list.
SELECT pg_temp.sql_has('MATCH (n:A3) RETURN n:A', 'ELSE true END');
SELECT pg_temp.sql_has('MATCH (n:A3) RETURN n:A', '= ANY(', false);
-- labels() / id() of an unlabelled node do not build its value.
SELECT pg_temp.sql_has('MATCH (n) RETURN labels(n), id(n)', 'og_j', false);

\echo '=== compiled and cached, then a new subtype and a renamed type ==='
SELECT pg_temp.run('owner');
SELECT og_create_type('tn', 'A21', 'entity', ARRAY['A20']);
SELECT og_create_type('tn', 'R19', 'relation');
SELECT og_cypher('tn', $$MATCH (a:A1) CREATE (a)-[:R19]->(:A21 {name: 'n99'}) RETURN 1$$);
SELECT og_schema_apply('tn', '{"kind":"rename_type","type":"A3x","new_name":"A3y"}') IS NOT NULL AS applied;
SELECT og_schema_apply('tn', '{"kind":"rename_type","type":"R2","new_name":"R2b"}') IS NOT NULL AS applied;
UPDATE cases SET owner = '0 of 26' WHERE owner = '0 of 25' AND q NOT LIKE '%[r]%' AND q NOT LIKE '%:A)-[r]%';
UPDATE cases SET owner = '0 of 27' WHERE owner = '0 of 26' AND q = 'MATCH (n) RETURN id(n) AS i, labels(n) AS l';
UPDATE cases SET owner = '0 of 26' WHERE q LIKE '%()-[r]->()%';
UPDATE cases SET owner = '0 of 25' WHERE q = 'MATCH (a:A)-[r]->(b) RETURN id(r) AS i, type(r) AS t';
SELECT pg_temp.run('owner');
SELECT pg_temp.expect('new subtype seen',
       (SELECT string_agg(r::text, ' | ') FROM og_cypher('tn',
          $$MATCH (a:A1)-[r]->(m) WHERE m.name = 'n99' RETURN type(r) AS r, labels(m) AS l, m:A20 AS x$$) r),
       '{"l": ["A", "A20", "A21"], "r": "R19", "x": true}');
SELECT pg_temp.expect('renamed types seen',
       (SELECT string_agg(r::text, ' | ') FROM og_cypher('tn',
          $$MATCH (n:A) WHERE 'A3y' IN labels(n) MATCH ()-[r]->() WHERE type(r) = 'R2b'
            RETURN count(DISTINCT n) AS n, count(DISTINCT r) AS r$$) r),
       (SELECT format('{"n": 1, "r": %s}', count(*)) FROM og_cypher('tn', 'MATCH ()-[r]->() RETURN id(r) AS i') r
         WHERE og_type_name(og_id_type((r ->> 'i')::int8)) = 'R2b'));

\echo OG_TEST_END
