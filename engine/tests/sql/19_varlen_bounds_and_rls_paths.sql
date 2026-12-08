-- Two defects found by running the shipped engine (2026-12-08):
--
--  1. `[:K*]` with no bounds compiled to exactly one hop. Cypher reads a bare
--     `*` as 1..unbounded (capped here at MAX_VAR_LENGTH = 8).
--  2. Row-level security on a node type did not stop a path through a hidden
--     node: an unlabelled pattern scanned the shared og_node and a
--     variable-length hop walked og_adj, neither of which carries the type's
--     policy. The path came back with the hidden node's properties null, and
--     traversal went on past it.
\set ON_ERROR_STOP on
\pset pager off

SELECT og_create_graph('v');
-- a -> b -> c -> d, and c -> q (q is another type, never hidden)
SELECT og_cypher('v', $$CREATE (a:P {name:'a'})-[:K]->(b:P {name:'b'})-[:K]->(c:P {name:'c'})-[:K]->(d:P {name:'d'}), (c)-[:K]->(:Q {name:'q'}) RETURN 1$$);

CREATE FUNCTION pg_temp.names(q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r->>'x', ',' ORDER BY r->>'x'), '')
    FROM og_cypher('v', q) AS r
$f$;

CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

\echo '=== variable-length bounds ==='
SELECT pg_temp.expect('bare *',  pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$),    'b,c,d,q');
SELECT pg_temp.expect('untyped *', pg_temp.names($$MATCH (a:P {name:'a'})-[*]->(n) RETURN n.name AS x$$),    'b,c,d,q');
SELECT pg_temp.expect('*2',      pg_temp.names($$MATCH (a:P {name:'a'})-[:K*2]->(n) RETURN n.name AS x$$),   'c');
SELECT pg_temp.expect('*2..',    pg_temp.names($$MATCH (a:P {name:'a'})-[:K*2..]->(n) RETURN n.name AS x$$), 'c,d,q');
SELECT pg_temp.expect('*..2',    pg_temp.names($$MATCH (a:P {name:'a'})-[:K*..2]->(n) RETURN n.name AS x$$), 'b,c');
SELECT pg_temp.expect('*1..3',   pg_temp.names($$MATCH (a:P {name:'a'})-[:K*1..3]->(n) RETURN n.name AS x$$), 'b,c,d,q');

\echo '=== row-level security holds along paths ==='
DROP ROLE IF EXISTS og_t16_reader;
CREATE ROLE og_t16_reader;
SELECT og_grant('og_t16_reader', 'read', 'v');
SELECT og_enable_rls('v', 'P', $$p_name <> 'b'$$);
GRANT EXECUTE ON FUNCTION pg_temp.names(text), pg_temp.expect(text, text, text) TO og_t16_reader;

SET ROLE og_t16_reader;
SELECT pg_temp.expect('labelled scan',   pg_temp.names($$MATCH (n:P) RETURN n.name AS x$$), 'a,c,d');
SELECT pg_temp.expect('unlabelled scan', pg_temp.names($$MATCH (n) RETURN n.name AS x$$),   'a,c,d,q');
SELECT pg_temp.expect('fixed path through hidden node',
       pg_temp.names($$MATCH (a:P {name:'a'})-[:K]->(m)-[:K]->(n) RETURN n.name AS x$$), '');
SELECT pg_temp.expect('one hop onto hidden node',
       pg_temp.names($$MATCH (a:P {name:'a'})-->(n) RETURN n.name AS x$$), '');
SELECT pg_temp.expect('var-length through hidden node',
       pg_temp.names($$MATCH (a:P {name:'a'})-[:K*1..3]->(n) RETURN n.name AS x$$), '');
SELECT pg_temp.expect('bare * through hidden node',
       pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), '');
SELECT pg_temp.expect('var-length from a visible node',
       pg_temp.names($$MATCH (c:P {name:'c'})-[:K*]->(n) RETURN n.name AS x$$), 'd,q');
SELECT pg_temp.expect('optional hop onto hidden node keeps the row',
       (SELECT string_agg(coalesce(r->>'x', 'null'), ',') FROM og_cypher('v',
         $$MATCH (a:P {name:'a'}) OPTIONAL MATCH (a)-[:K]->(m) RETURN m.name AS x$$) r), 'null');
RESET ROLE;

\echo '=== the owner still sees everything ==='
SELECT pg_temp.expect('superuser *', pg_temp.names($$MATCH (a:P {name:'a'})-[:K*]->(n) RETURN n.name AS x$$), 'b,c,d,q');

DROP OWNED BY og_t16_reader;
DROP ROLE og_t16_reader;
\echo OG_TEST_END
