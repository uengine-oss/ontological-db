-- og.max_var_length and the notice when `*` was cut there (D21, 2026-12-09).
--
-- `*` and `*n..` used to stop at a constant 8 hops (MAX_VAR_LENGTH) without a
-- word: a chain of 11 hops came back as 8 rows and nothing said so. Now the
-- bound of a pattern that writes none is the setting og.max_var_length
-- (default 8, 1..64), a compiled plan does not outlive a change of it, and a
-- NOTICE says when the walk was actually cut — the pattern had no upper bound
-- and a trail could have gone on. An explicit bound (`*..3`, `*3..12`) is the
-- user's and is neither capped nor noticed. Under row-level security an edge
-- onward to a node the role cannot see is not "more".
--
-- Notices do not reach PL/pgSQL (GET STACKED DIAGNOSTICS sees errors only), so
-- the cases that check them run in a second psql session through
-- `\copy ... FROM PROGRAM` and count the NOTICE lines it printed.
\set ON_ERROR_STOP on
\pset pager off

-- vc: a chain n0 -> n1 -> ... -> n11 (11 hops)
SELECT og_create_graph('vc');
SELECT og_cypher('vc', $$UNWIND [0,1,2,3,4,5,6,7,8,9,10,11] AS i CREATE (:N {i: i}) RETURN 1$$);
SELECT og_cypher('vc', $$MATCH (a:N), (b:N) WHERE b.i = a.i + 1 CREATE (a)-[:R]->(b) RETURN 1$$);
-- vr: the same chain with eight parallel edges per hop, so that a
-- reachability-only query compiles to og__reach (the BFS) rather than trails
-- whether or not the tables have been analysed (see prefer_reachability)
SELECT og_create_graph('vr');
SELECT og_cypher('vr', $$UNWIND [0,1,2,3,4,5,6,7,8,9,10,11] AS i CREATE (:N {i: i}) RETURN 1$$);
SELECT og_cypher('vr', $$MATCH (a:N), (b:N) WHERE b.i = a.i + 1
                         CREATE (a)-[:R]->(b), (a)-[:R]->(b), (a)-[:R]->(b), (a)-[:R]->(b),
                                (a)-[:R]->(b), (a)-[:R]->(b), (a)-[:R]->(b), (a)-[:R]->(b) RETURN 1$$);
-- vl: the same chain with row-level security on N (the recursive-CTE path)
SELECT og_create_graph('vl');
SELECT og_cypher('vl', $$UNWIND [0,1,2,3,4,5,6,7,8,9,10,11] AS i CREATE (:N {i: i}) RETURN 1$$);
SELECT og_cypher('vl', $$MATCH (a:N), (b:N) WHERE b.i = a.i + 1 CREATE (a)-[:R]->(b) RETURN 1$$);
SELECT og_enable_rls('vl', 'N', 'p_i <> 9');
DROP ROLE IF EXISTS og_t23_reader;
CREATE ROLE og_t23_reader;
SELECT og_grant('og_t23_reader', 'read', 'vl');

CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $f$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
  END IF;
END
$f$;

-- The cases, kept in a table so the second session can run them by number.
CREATE TABLE t23_case (n int PRIMARY KEY, graph text, cap text, reader bool, q text);
GRANT SELECT ON t23_case TO og_t23_reader;
INSERT INTO t23_case VALUES
  -- og_vlp (trails)
  (1,  'vc', '',   false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (2,  'vc', '12', false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (3,  'vc', '',   false, $$MATCH (a:N {i:3})-[:R*]->(b) RETURN b.i AS x$$),
  (4,  'vc', '',   false, $$MATCH (a:N {i:0})-[:R*..3]->(b) RETURN b.i AS x$$),
  (5,  'vc', '',   false, $$MATCH (a:N {i:0})-[:R*3..]->(b) RETURN b.i AS x$$),
  (6,  'vc', '',   false, $$MATCH (a:N {i:0})-[:R*9..]->(b) RETURN b.i AS x$$),
  (7,  'vc', '',   false, $$MATCH (a:N {i:3})-[:R*]-(b) RETURN b.i AS x$$),
  (8,  'vc', '',   false, $$MATCH (a:N {i:0})-[:R*]-(b) RETURN b.i AS x$$),
  (9,  'vc', '',   false, $$MATCH p = (a:N {i:0})-[:R*]->(b) RETURN b.i AS x, p AS path$$),
  (10, 'vc', '',   false, $$MATCH (a:N)-[:R*]->(b) RETURN a.i AS x$$),
  (11, 'vc', '11', false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (12, 'vc', '',   false, $$MATCH (a:N {i:0}) OPTIONAL MATCH (a)-[:R*]->(b) RETURN b.i AS x$$),
  -- og__reach (reachability)
  (20, 'vr', '',   false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN count(DISTINCT b) AS x$$),
  (21, 'vr', '',   false, $$MATCH (a:N {i:3})-[:R*]->(b) RETURN count(DISTINCT b) AS x$$),
  (22, 'vr', '12', false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN count(DISTINCT b) AS x$$),
  (23, 'vr', '',   false, $$MATCH (a:N {i:3})-[:R*]-(b) RETURN count(DISTINCT b) AS x$$),
  -- row-level security (n9 hidden from the reader)
  (30, 'vl', '',   false, $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (31, 'vl', '',   true,  $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (32, 'vl', '7',  true,  $$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$),
  (33, 'vl', '',   true,  $$MATCH (a:N {i:1})-[:R*]->(b) RETURN b.i AS x$$);

-- Run case n; the answer as a sorted list.
CREATE FUNCTION t23_run(n int) RETURNS text LANGUAGE plpgsql AS $f$
DECLARE c t23_case; out text;
BEGIN
  SELECT * INTO c FROM t23_case WHERE t23_case.n = t23_run.n;
  PERFORM set_config('og.max_var_length', c.cap, false);
  SELECT coalesce(string_agg(coalesce(r->>'x', 'null'), ',' ORDER BY (r->>'x')::int), '')
    INTO out FROM og_cypher(c.graph, c.q) AS r;
  RETURN out;
END
$f$;
GRANT EXECUTE ON FUNCTION t23_run(int) TO og_t23_reader;

-- The second session connects where this one did.
\setenv PGHOST :HOST
\setenv PGPORT :PORT
\setenv PGDATABASE :DBNAME
\setenv PGUSER :USER
CREATE TEMP TABLE out (n int, line text);
CREATE FUNCTION pg_temp.notices(case_n int) RETURNS int LANGUAGE sql AS $f$
  SELECT count(*)::int FROM out WHERE n = case_n AND line LIKE 'NOTICE:  og.max_var_length = %'
$f$;
CREATE FUNCTION pg_temp.answer(case_n int) RETURNS text LANGUAGE sql AS $f$
  SELECT line FROM out WHERE n = case_n AND line NOT LIKE 'NOTICE:%' AND line NOT LIKE 'SET%'
$f$;

\echo '=== og_vlp: trails ==='
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(1)" 2>&1'
UPDATE out SET n = 1 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(2)" 2>&1'
UPDATE out SET n = 2 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(3)" 2>&1'
UPDATE out SET n = 3 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(4)" 2>&1'
UPDATE out SET n = 4 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(5)" 2>&1'
UPDATE out SET n = 5 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(6)" 2>&1'
UPDATE out SET n = 6 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(7)" 2>&1'
UPDATE out SET n = 7 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(8)" 2>&1'
UPDATE out SET n = 8 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(9)" 2>&1'
UPDATE out SET n = 9 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(10)" 2>&1'
UPDATE out SET n = 10 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(11)" 2>&1'
UPDATE out SET n = 11 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(12)" 2>&1'
UPDATE out SET n = 12 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(20)" 2>&1'
UPDATE out SET n = 20 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(21)" 2>&1'
UPDATE out SET n = 21 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(22)" 2>&1'
UPDATE out SET n = 22 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(23)" 2>&1'
UPDATE out SET n = 23 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SELECT t23_run(30)" 2>&1'
UPDATE out SET n = 30 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SET ROLE og_t23_reader" -c "SELECT t23_run(31)" 2>&1'
UPDATE out SET n = 31 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SET ROLE og_t23_reader" -c "SELECT t23_run(32)" 2>&1'
UPDATE out SET n = 32 WHERE n IS NULL;
\copy out(line) FROM PROGRAM 'psql -X -q -At -c "SET ROLE og_t23_reader" -c "SELECT t23_run(33)" 2>&1'
UPDATE out SET n = 33 WHERE n IS NULL;
SELECT n, line FROM out ORDER BY n;

-- default cap: stops at 8 and says so
SELECT pg_temp.expect('1 answer',  pg_temp.answer(1), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('1 notice',  pg_temp.notices(1)::text, '1');
-- og.max_var_length = 12: the 10-hop node is there, nothing was cut
SELECT pg_temp.expect('2 answer',  pg_temp.answer(2), '1,2,3,4,5,6,7,8,9,10,11');
SELECT pg_temp.expect('2 notice',  pg_temp.notices(2)::text, '0');
-- exactly 8 hops to the end of the chain: nothing past the cap
SELECT pg_temp.expect('3 answer',  pg_temp.answer(3), '4,5,6,7,8,9,10,11');
SELECT pg_temp.expect('3 notice',  pg_temp.notices(3)::text, '0');
-- an explicit bound is not noticed
SELECT pg_temp.expect('4 answer',  pg_temp.answer(4), '1,2,3');
SELECT pg_temp.expect('4 notice',  pg_temp.notices(4)::text, '0');
-- *3.. has no upper bound: capped and noticed
SELECT pg_temp.expect('5 answer',  pg_temp.answer(5), '3,4,5,6,7,8');
SELECT pg_temp.expect('5 notice',  pg_temp.notices(5)::text, '1');
-- *9.. with a cap of 8 walks to its minimum, and there is more past 9
SELECT pg_temp.expect('6 answer',  pg_temp.answer(6), '9');
SELECT pg_temp.expect('6 notice',  pg_temp.notices(6)::text, '1');
-- undirected from n3: 8 hops reach both ends; the edge it came by is not "more"
SELECT pg_temp.expect('7 answer',  pg_temp.answer(7), '0,1,2,4,5,6,7,8,9,10,11');
SELECT pg_temp.expect('7 notice',  pg_temp.notices(7)::text, '0');
SELECT pg_temp.expect('8 answer',  pg_temp.answer(8), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('8 notice',  pg_temp.notices(8)::text, '1');
-- a path variable
SELECT pg_temp.expect('9 answer',  pg_temp.answer(9), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('9 notice',  pg_temp.notices(9)::text, '1');
-- four start nodes are cut (n0..n3 reach past 8 hops): one notice per statement
SELECT pg_temp.expect('10 notice', pg_temp.notices(10)::text, '1');
-- a cap of exactly the chain's length: everything, no notice
SELECT pg_temp.expect('11 answer', pg_temp.answer(11), '1,2,3,4,5,6,7,8,9,10,11');
SELECT pg_temp.expect('11 notice', pg_temp.notices(11)::text, '0');
-- OPTIONAL MATCH
SELECT pg_temp.expect('12 answer', pg_temp.answer(12), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('12 notice', pg_temp.notices(12)::text, '1');

\echo '=== og__reach: reachability ==='
SELECT pg_temp.expect('reachability compiles to og__reach',
       (og_cypher_sql('vr', (SELECT q FROM t23_case WHERE n = 20)) LIKE '%og__reach(%')::text, 'true');
SELECT pg_temp.expect('20 answer', pg_temp.answer(20), '8');
SELECT pg_temp.expect('20 notice', pg_temp.notices(20)::text, '1');
SELECT pg_temp.expect('21 answer', pg_temp.answer(21), '8');
SELECT pg_temp.expect('21 notice', pg_temp.notices(21)::text, '0');
SELECT pg_temp.expect('22 answer', pg_temp.answer(22), '11');
SELECT pg_temp.expect('22 notice', pg_temp.notices(22)::text, '0');
-- undirected: every node at the cap has the edges it came by; not "more"
SELECT pg_temp.expect('23 answer', pg_temp.answer(23), '12');
SELECT pg_temp.expect('23 notice', pg_temp.notices(23)::text, '0');

\echo '=== row-level security: the recursive walk ==='
SELECT pg_temp.expect('30 admin answer',  pg_temp.answer(30), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('30 admin notice',  pg_temp.notices(30)::text, '1');
-- n8 -> n9 is the only way on, and the reader cannot see n9: nothing was cut
SELECT pg_temp.expect('31 reader answer', pg_temp.answer(31), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('31 reader notice', pg_temp.notices(31)::text, '0');
-- a cap of 7: n7 -> n8 is visible to the reader, so the walk was cut
SELECT pg_temp.expect('32 reader answer', pg_temp.answer(32), '1,2,3,4,5,6,7');
SELECT pg_temp.expect('32 reader notice', pg_temp.notices(32)::text, '1');
-- from n1 the walk stops at n8 because n9 is hidden, not because of the cap
SELECT pg_temp.expect('33 reader answer', pg_temp.answer(33), '2,3,4,5,6,7,8');
SELECT pg_temp.expect('33 reader notice', pg_temp.notices(33)::text, '0');

\echo '=== a cached plan follows the setting ==='
CREATE FUNCTION pg_temp.chain(q text) RETURNS text LANGUAGE sql AS $f$
  SELECT coalesce(string_agg(r->>'x', ',' ORDER BY (r->>'x')::int), '') FROM og_cypher('vc', q) AS r
$f$;
SELECT pg_temp.expect('default', pg_temp.chain($$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$), '1,2,3,4,5,6,7,8');
SET og.max_var_length = 10;
SELECT pg_temp.expect('set 10', pg_temp.chain($$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$), '1,2,3,4,5,6,7,8,9,10');
SET og.max_var_length = 2;
SELECT pg_temp.expect('set 2', pg_temp.chain($$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$), '1,2');
SELECT pg_temp.expect('explicit bound ignores the setting',
       pg_temp.chain($$MATCH (a:N {i:0})-[:R*..5]->(b) RETURN b.i AS x$$), '1,2,3,4,5');
RESET og.max_var_length;
SELECT pg_temp.expect('reset', pg_temp.chain($$MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i AS x$$), '1,2,3,4,5,6,7,8');
SELECT pg_temp.expect('explicit bound past the old cap',
       pg_temp.chain($$MATCH (a:N {i:0})-[:R*3..11]->(b) RETURN b.i AS x$$), '3,4,5,6,7,8,9,10,11');

\echo '=== the setting is validated ==='
DO $$
DECLARE v text; msg text;
BEGIN
  FOREACH v IN ARRAY ARRAY['0', '-1', '65', 'eight'] LOOP
    PERFORM set_config('og.max_var_length', v, true);
    BEGIN
      PERFORM og_cypher('vc', 'MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i');
      RAISE EXCEPTION 'og.max_var_length = % was accepted', v;
    EXCEPTION WHEN OTHERS THEN
      GET STACKED DIAGNOSTICS msg = MESSAGE_TEXT;
      IF msg NOT LIKE 'og.max_var_length must be an integer from 1 to 64%' THEN
        RAISE EXCEPTION 'og.max_var_length = %: unexpected error %', v, msg;
      END IF;
    END;
  END LOOP;
  PERFORM set_config('og.max_var_length', '64', true);
  PERFORM og_cypher('vc', 'MATCH (a:N {i:0})-[:R*]->(b) RETURN b.i');
END $$;
RESET og.max_var_length;

DROP TABLE t23_case;
DROP FUNCTION t23_run(int);
DROP OWNED BY og_t23_reader;
DROP ROLE og_t23_reader;
\echo OG_TEST_END
