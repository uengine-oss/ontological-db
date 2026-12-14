-- One SET clause, one UPDATE per entity (SV-17).
--
-- Every SET item used to be its own UPDATE. On a bitemporal type the history
-- trigger stamps with the transaction's now(), so the second UPDATE in one
-- statement closed a row with __sys_from = __sys_to — a row no as-of query can
-- ever see. `SET n.a = 1, n.b = 2` wrote one history row and one heap version
-- per property.
--
-- The second half pins what must not change with the batching: values are
-- still evaluated item by item, the last assignment wins, nulls clear, and
-- undeclared properties are promoted with the types their values imply.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

SELECT og_create_graph('sb') \g /dev/null
SELECT og_create_type('sb', 'T', 'entity') \g /dev/null
SELECT og_add_property('sb', 'T', 'k', 'string') \g /dev/null
SELECT og_add_property('sb', 'T', 'a', 'int') \g /dev/null
SELECT og_add_property('sb', 'T', 'b', 'int') \g /dev/null
SELECT og_create_type('sb', 'R', 'relation') \g /dev/null
SELECT og_add_property('sb', 'R', 'w', 'int') \g /dev/null
SELECT og_add_property('sb', 'R', 'x', 'int') \g /dev/null
SELECT og_enable_temporal('sb', 'T') \g /dev/null
SELECT og_enable_temporal('sb', 'R') \g /dev/null

-- History rows of a type, all of them and the zero-length ones.
CREATE FUNCTION pg_temp.hist(t text) RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE n int8;
BEGIN
    EXECUTE format('SELECT count(*) FROM og_data.%I', 'h_' || og_type_id('sb', t)) INTO n;
    RETURN n;
END $$;
CREATE FUNCTION pg_temp.zero_len(t text) RETURNS int8 LANGUAGE plpgsql AS $$
DECLARE n int8;
BEGIN
    EXECUTE format('SELECT count(*) FROM og_data.%I WHERE __sys_to = __sys_from',
                   'h_' || og_type_id('sb', t)) INTO n;
    RETURN n;
END $$;
-- History counts between statements. psql variables do not reach inside a
-- dollar-quoted DO body, so the snapshots go through a table.
CREATE TEMP TABLE hc (step text PRIMARY KEY, n int8);

\echo '--- temporal node: two properties in one SET cost what one does ---'
-- Creation and each SET run as separate statements, so separate transactions:
-- a SET in the creating transaction would close a zero-length row for a reason
-- that lives in the trigger, which is a separate change.
SELECT og_cypher('sb', 'CREATE (:T {k: "one", a: 0, b: 0})') \g /dev/null
SELECT pg_sleep(0.01) \g /dev/null
INSERT INTO hc VALUES ('created', pg_temp.hist('T'));
SELECT og_cypher('sb', 'MATCH (n:T {k: "one"}) SET n.a = 1') \g /dev/null
INSERT INTO hc VALUES ('one prop', pg_temp.hist('T'));
SELECT pg_sleep(0.01) \g /dev/null
SELECT og_cypher('sb', 'MATCH (n:T {k: "one"}) SET n.a = 2, n.b = 2') \g /dev/null
INSERT INTO hc VALUES ('two props', pg_temp.hist('T'));

DO $$
DECLARE c int8; p1 int8; p2 int8; r jsonb;
BEGIN
    SELECT n INTO c  FROM hc WHERE step = 'created';
    SELECT n INTO p1 FROM hc WHERE step = 'one prop';
    SELECT n INTO p2 FROM hc WHERE step = 'two props';
    IF p1 - c = 0 THEN
        RAISE EXCEPTION 'a one-property SET left no history at all';
    END IF;
    IF p2 - p1 <> p1 - c THEN
        RAISE EXCEPTION 'two properties in one SET wrote % history rows, one property wrote %',
            p2 - p1, p1 - c;
    END IF;
    IF pg_temp.zero_len('T') <> 0 THEN
        RAISE EXCEPTION 'SET left % zero-length history rows (__sys_to = __sys_from)',
            pg_temp.zero_len('T');
    END IF;
    r := og_cypher('sb', 'MATCH (n:T {k: "one"}) RETURN n.a AS a, n.b AS b');
    IF (r->>'a')::int <> 2 OR (r->>'b')::int <> 2 THEN
        RAISE EXCEPTION 'batched SET stored %, expected a = 2, b = 2', r;
    END IF;
END $$;

\echo '--- temporal relationship: the same, through the edge path ---'
SELECT og_cypher('sb', 'CREATE (:T {k: "src"})-[:R {w: 0, x: 0}]->(:T {k: "dst"})') \g /dev/null
SELECT pg_sleep(0.01) \g /dev/null
INSERT INTO hc VALUES ('edge created', pg_temp.hist('R'));
SELECT og_cypher('sb', 'MATCH (:T {k: "src"})-[r:R]->() SET r.w = 1') \g /dev/null
INSERT INTO hc VALUES ('edge one prop', pg_temp.hist('R'));
SELECT pg_sleep(0.01) \g /dev/null
SELECT og_cypher('sb', 'MATCH (:T {k: "src"})-[r:R]->() SET r.w = 2, r.x = 2') \g /dev/null
INSERT INTO hc VALUES ('edge two props', pg_temp.hist('R'));

DO $$
DECLARE c int8; p1 int8; p2 int8; r jsonb;
BEGIN
    SELECT n INTO c  FROM hc WHERE step = 'edge created';
    SELECT n INTO p1 FROM hc WHERE step = 'edge one prop';
    SELECT n INTO p2 FROM hc WHERE step = 'edge two props';
    IF p2 - p1 <> p1 - c THEN
        RAISE EXCEPTION 'two edge properties in one SET wrote % history rows, one wrote %',
            p2 - p1, p1 - c;
    END IF;
    IF pg_temp.zero_len('R') <> 0 THEN
        RAISE EXCEPTION 'edge SET left % zero-length history rows', pg_temp.zero_len('R');
    END IF;
    r := og_cypher('sb', 'MATCH (:T {k: "src"})-[r:R]->() RETURN r.w AS w, r.x AS x');
    IF (r->>'w')::int <> 2 OR (r->>'x')::int <> 2 THEN
        RAISE EXCEPTION 'batched edge SET stored %, expected w = 2, x = 2', r;
    END IF;
END $$;

\echo '--- meaning kept: evaluation order, last write, several variables, nulls ---'
SELECT og_create_type('sb', 'U', 'entity') \g /dev/null
SELECT og_add_property('sb', 'U', 'k', 'string') \g /dev/null
SELECT og_add_property('sb', 'U', 'a', 'int') \g /dev/null
SELECT og_add_property('sb', 'U', 'b', 'int') \g /dev/null
SELECT og_add_property('sb', 'U', 's', 'string') \g /dev/null
SELECT og_add_property('sb', 'U', 't', 'string') \g /dev/null
SELECT og_cypher('sb', 'CREATE (:U {k: "u1", a: 0, b: 0}), (:U {k: "u2", a: 0, b: 0})') \g /dev/null

DO $$
DECLARE r jsonb; st jsonb;
BEGIN
    -- The same property twice: the last assignment wins, and both count, as
    -- Neo4j counts assignments rather than distinct keys.
    r := og_cypher('sb', 'MATCH (n:U {k: "u1"}) SET n.a = 1, n.a = 2 RETURN n.a AS a');
    st := og_cypher_stats();
    IF (r->>'a')::int <> 2 THEN
        RAISE EXCEPTION 'SET n.a twice returned %, expected 2', r;
    END IF;
    IF (og_cypher('sb', 'MATCH (n:U {k: "u1"}) RETURN n.a AS a')->>'a')::int <> 2 THEN
        RAISE EXCEPTION 'SET n.a twice did not store the last value';
    END IF;
    IF (st->>'properties-set')::int <> 2 THEN
        RAISE EXCEPTION 'SET n.a twice counted % properties, expected 2', st->>'properties-set';
    END IF;

    -- A later item sees an earlier one: values are evaluated in order even
    -- though the write is deferred.
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u1"}) SET n.s = "x", n.t = n.s + "y"');
    r := og_cypher('sb', 'MATCH (n:U {k: "u1"}) RETURN n.s AS s, n.t AS t');
    IF r->>'s' IS DISTINCT FROM 'x' OR r->>'t' IS DISTINCT FROM 'xy' THEN
        RAISE EXCEPTION 'a later SET item did not see the earlier one: %', r;
    END IF;

    -- Several variables in one clause, interleaved.
    PERFORM og_cypher('sb',
        'MATCH (x:U {k: "u1"}), (y:U {k: "u2"}) SET x.a = 10, y.a = 20, x.b = 11, y.b = 21');
    r := og_cypher('sb', 'MATCH (x:U {k: "u1"}), (y:U {k: "u2"})
                          RETURN x.a AS xa, x.b AS xb, y.a AS ya, y.b AS yb');
    IF (r->>'xa')::int <> 10 OR (r->>'xb')::int <> 11
       OR (r->>'ya')::int <> 20 OR (r->>'yb')::int <> 21 THEN
        RAISE EXCEPTION 'SET over two variables stored %', r;
    END IF;

    -- Two variables bound to the same node are one entity; the later item wins.
    PERFORM og_cypher('sb', 'MATCH (x:U {k: "u2"}), (y:U {k: "u2"}) SET x.a = 30, y.a = 31');
    IF (og_cypher('sb', 'MATCH (n:U {k: "u2"}) RETURN n.a AS a')->>'a')::int <> 31 THEN
        RAISE EXCEPTION 'two names for one node: the later assignment did not win';
    END IF;

    -- Null clears, alongside an ordinary assignment, by SET and by REMOVE.
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u1"}) SET n.a = null, n.b = 3');
    r := og_cypher('sb', 'MATCH (n:U {k: "u1"}) RETURN n.a AS a, n.b AS b');
    IF r->>'a' IS NOT NULL OR (r->>'b')::int <> 3 THEN
        RAISE EXCEPTION 'SET n.a = null, n.b = 3 stored %', r;
    END IF;
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u1"}) REMOVE n.b, n.s');
    r := og_cypher('sb', 'MATCH (n:U {k: "u1"}) RETURN n.b AS b, n.s AS s, n.t AS t');
    IF r->>'b' IS NOT NULL OR r->>'s' IS NOT NULL OR r->>'t' IS DISTINCT FROM 'xy' THEN
        RAISE EXCEPTION 'REMOVE of two properties left %', r;
    END IF;

    -- A map merge, a property and a label the node already has, in one clause.
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u2"}) SET n += {a: 40, s: "m"}, n.b = 41, n:U');
    r := og_cypher('sb', 'MATCH (n:U {k: "u2"}) RETURN n.a AS a, n.b AS b, n.s AS s');
    IF (r->>'a')::int <> 40 OR (r->>'b')::int <> 41 OR r->>'s' IS DISTINCT FROM 'm' THEN
        RAISE EXCEPTION 'SET n += {..}, n.b, n:U stored %', r;
    END IF;
    -- `=` replaces: what the map does not name is cleared (D36; it used to
    -- merge like `+=`).
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u2"}) SET n = {k: "u2", t: "r"}');
    r := og_cypher('sb', 'MATCH (n:U {k: "u2"}) RETURN n.t AS t, n.a AS a, n.s AS s');
    IF r->>'t' IS DISTINCT FROM 'r' THEN
        RAISE EXCEPTION 'SET n = {..} did not write its map';
    END IF;
    IF r->>'a' IS NOT NULL OR r->>'s' IS NOT NULL THEN
        RAISE EXCEPTION 'SET n = {..} kept properties it does not name: %', r;
    END IF;
END $$;

\echo '--- meaning kept: undeclared properties are promoted as before ---'
DO $$
DECLARE r jsonb; st jsonb; dt text;
BEGIN
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u1"}) SET n.p = 1, n.q = "x"');
    r := og_cypher('sb', 'MATCH (n:U {k: "u1"}) RETURN n.p AS p, n.q AS q');
    IF (r->>'p')::int <> 1 OR r->>'q' IS DISTINCT FROM 'x' THEN
        RAISE EXCEPTION 'two undeclared properties in one SET stored %', r;
    END IF;
    SELECT data_type INTO dt FROM og_catalog.property
     WHERE type_id = og_type_id('sb', 'U') AND name = 'p';
    IF dt IS DISTINCT FROM 'int8' THEN
        RAISE EXCEPTION 'undeclared p was promoted as %, expected int8', dt;
    END IF;
    SELECT data_type INTO dt FROM og_catalog.property
     WHERE type_id = og_type_id('sb', 'U') AND name = 'q';
    IF dt IS DISTINCT FROM 'text' THEN
        RAISE EXCEPTION 'undeclared q was promoted as %, expected text', dt;
    END IF;

    -- Promotion infers the column from each value it is handed. The first
    -- assignment declares float8; the second fits it. Merging the two into one
    -- payload would hand promotion only the integer and declare int8 instead.
    PERFORM og_cypher('sb', 'MATCH (n:U {k: "u2"}) SET n.r = 1.5, n.r = 2');
    st := og_cypher_stats();
    SELECT data_type INTO dt FROM og_catalog.property
     WHERE type_id = og_type_id('sb', 'U') AND name = 'r';
    IF dt IS DISTINCT FROM 'float8' THEN
        RAISE EXCEPTION 'SET n.r = 1.5, n.r = 2 promoted r as %, expected float8', dt;
    END IF;
    IF (og_cypher('sb', 'MATCH (n:U {k: "u2"}) RETURN n.r AS r')->>'r')::float8 <> 2 THEN
        RAISE EXCEPTION 'SET n.r = 1.5, n.r = 2 did not store 2';
    END IF;
    IF (st->>'properties-set')::int <> 2 THEN
        RAISE EXCEPTION 'SET n.r twice counted % properties, expected 2', st->>'properties-set';
    END IF;
END $$;

SELECT og_drop_graph('sb') \g /dev/null
\echo 17_set_batching: reached the end

-- The suite counts a file as run only if this prints (tests/run.sh).
\echo 'OG_TEST_END'
