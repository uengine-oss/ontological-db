-- Property columns keep their type (D12, defect E6).
--
-- Before: a property's column was typed by the first value written, and a
-- later value of another type turned it into `text` for good — after which
-- `m.v + 1` no longer added (`text + integer`, or "11" through a driver).
-- Now:
--   * an integer then a float promotes an inferred int8 column to float8;
--   * any other disagreement is refused, naming the column type and the fix;
--     `og.type_mismatch = 'text'` keeps the old widening reachable (transitional);
--   * declared types have their columns before the first write, and a Neo4j
--     CREATE CONSTRAINT placeholder takes the type of its first value;
--   * og_schema_apply(alter_property_type) turns a widened column back into a
--     number, and reports (does not drop) the rows that cannot convert;
--   * a parent's union view stays readable after a child's promotion;
--   * a role that may not change the schema is refused, never stored wrongly.
\set ON_ERROR_STOP on
SET client_min_messages = warning;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'og_t_writer') THEN
        CREATE ROLE og_t_writer;
    END IF;
END $$;

CREATE FUNCTION pg_temp.expect_fail(q text, pattern text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE failed bool := false; msg text;
BEGIN
    BEGIN
        EXECUTE q;
    EXCEPTION WHEN others THEN
        failed := true; msg := SQLERRM;
    END;
    IF NOT failed THEN
        RAISE EXCEPTION 'expected to fail, but it succeeded: %', q;
    END IF;
    IF pattern IS NOT NULL AND msg NOT LIKE pattern THEN
        RAISE EXCEPTION 'expected message like "%" from [%], got "%"', pattern, q, msg;
    END IF;
END $$;

CREATE FUNCTION pg_temp.coltype(g text, t text, col text) RETURNS text LANGUAGE sql AS $$
    SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a
     WHERE a.attrelid = to_regclass('og_data.n_' || og_type_id(g, t))
       AND a.attname = col AND NOT a.attisdropped
$$;
CREATE FUNCTION pg_temp.dtype(g text, t text, p text) RETURNS text LANGUAGE sql AS $$
    SELECT data_type FROM og_catalog.property WHERE type_id = og_type_id(g, t) AND name = p
$$;
-- "value:jsontype" per row, sorted.
CREATE FUNCTION pg_temp.vals(g text, q text) RETURNS text LANGUAGE sql AS $$
    SELECT string_agg((r->>'x') || ':' || jsonb_typeof(r->'x'), ',' ORDER BY (r->>'x'))
      FROM og_cypher(g, q) r
$$;
CREATE FUNCTION pg_temp.expect(label text, got text, want text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION '%: got [%], want [%]', label, got, want;
    END IF;
END $$;

SELECT og_create_graph('pt') \g /dev/null

\echo '=== 1. integer then float: the column is promoted, arithmetic stays arithmetic ==='
SELECT og_cypher('pt', 'CREATE (:M {v: 1})') \g /dev/null
SELECT pg_temp.expect('inferred int8', pg_temp.dtype('pt', 'M', 'v'), 'int8');
SELECT og_cypher('pt', 'MATCH (m:M) RETURN m.v + 1 AS x') \g /dev/null   -- builds the views first
SELECT og_cypher('pt', 'CREATE (:M {v: 1.5})') \g /dev/null
SELECT pg_temp.expect('catalog float8', pg_temp.dtype('pt', 'M', 'v'), 'float8');
SELECT pg_temp.expect('column float8', pg_temp.coltype('pt', 'M', 'p_v'), 'double precision');
SELECT pg_temp.expect('m.v + 1 numeric for both rows',
       pg_temp.vals('pt', 'MATCH (m:M) RETURN m.v + 1 AS x'), '2.0:number,2.5:number');
SELECT pg_temp.expect('integer into float8 is stored as is',
       (SELECT og_cypher('pt', 'CREATE (:M {v: 7}) RETURN 1 AS ok')->>'ok'), '1');
SELECT pg_temp.expect('promotion recorded a schema version',
       (SELECT count(*)::text FROM og_catalog.schema_version WHERE description LIKE 'promote M.v to float8%'), '1');

\echo '=== 2. number then string: refused by default, widened under og.type_mismatch = text ==='
SELECT og_cypher('pt', 'CREATE (:S {v: 1})') \g /dev/null
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:S {v: "x"})')$q$,
       'OG_TYPE_MISMATCH: cannot store a string value ("x") in property ''v'' of ''S'': the column is int8 (integer)%toInteger()%alter_property_type%');
SELECT pg_temp.expect('still int8 after the refusal', pg_temp.dtype('pt', 'S', 'v'), 'int8');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'MATCH (s:S) SET s.v = true')$q$,
       'OG_TYPE_MISMATCH: cannot store a boolean value (true)%int8%');
SELECT og_cypher('pt', 'CREATE (:B {f: true})') \g /dev/null
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:B {f: 1})')$q$,
       '%integer value (1)%column is bool (boolean)%toBoolean()%');
SELECT og_cypher('pt', 'CREATE (:T {name: "a"})') \g /dev/null
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:T {name: 5})')$q$,
       '%integer value (5)%column is text (string)%toString()%');
-- Rows of one statement that disagree among themselves.
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'UNWIND [1, "a"] AS x CREATE (:U {v: x})')$q$,
       '%string value ("a")%');
SELECT pg_temp.expect('a failed statement leaves nothing',
       (SELECT count(*)::text FROM og_catalog.type WHERE name = 'U' AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'pt')), '0');
SELECT pg_temp.expect_fail($q$SET og.type_mismatch = 'maybe'; SELECT og_cypher('pt', 'CREATE (:S {v: "x"})')$q$,
       'og.type_mismatch must be ''error'' or ''text''%');
RESET og.type_mismatch;

SET og.type_mismatch = 'text';
SELECT og_cypher('pt', 'CREATE (:S {v: "x"})') \g /dev/null
RESET og.type_mismatch;
SELECT pg_temp.expect('widened under text', pg_temp.dtype('pt', 'S', 'v'), 'text');
SELECT pg_temp.expect('both rows kept', pg_temp.vals('pt', 'MATCH (s:S) RETURN s.v AS x'), '1:string,x:string');

\echo '=== 3. declared types have their columns before the first write ==='
SELECT og_create_type('pt', 'D', 'entity') \g /dev/null
SELECT og_add_property('pt', 'D', 'n', 'long') \g /dev/null
SELECT og_add_property('pt', 'D', 'f', 'float') \g /dev/null
SELECT og_add_property('pt', 'D', 'when', 'datetime') \g /dev/null
SELECT pg_temp.expect('og_add_property long', pg_temp.coltype('pt', 'D', 'p_n'), 'bigint');
SELECT pg_temp.expect('og_add_property float', pg_temp.coltype('pt', 'D', 'p_f'), 'double precision');
SELECT og_schema_apply('pt', '{"kind":"add_property","type":"D","property":"k","data_type":"int"}') \g /dev/null
SELECT pg_temp.expect('og_schema_apply add_property', pg_temp.coltype('pt', 'D', 'p_k'), 'integer');
SELECT og_typeql('pt', 'define attribute colour, value string; attribute weight, value double;') \g /dev/null
SELECT pg_temp.expect('TypeQL define: attribute value column',
       (SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a
         WHERE a.attrelid = (SELECT storage_table FROM og_catalog.type WHERE name = 'weight'
                               AND graph_id = (SELECT graph_id FROM og_catalog.graph WHERE name = 'pt'))::regclass
           AND a.attname = 'val'), 'double precision');
-- Writes that agree with the declaration, including an integer into float and
-- a string into a datetime.
SELECT og_cypher('pt', 'CREATE (:D {n: 2, f: 3, k: 4, when: "2026-12-09T00:00:00Z"})') \g /dev/null
SELECT pg_temp.expect('declared columns hold their values',
       pg_temp.vals('pt', 'MATCH (d:D) RETURN d.f + d.n + d.k AS x'), '9.0:number');
-- A deliberate int8 is not promoted: a float is refused, not truncated.
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:D {n: 2.5})')$q$,
       '%float value (2.5)%column is int8 (integer)%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:D {k: 2.5})')$q$,
       '%float value (2.5)%column is int4 (integer)%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:D {f: "3"})')$q$,
       '%string value ("3")%column is float8 (float)%toFloat()%');
SELECT pg_temp.expect('declared column unchanged', pg_temp.dtype('pt', 'D', 'n'), 'int8');

-- Neo4j declares constraints before it writes. The placeholder column takes
-- the type of the first value instead of refusing it.
SELECT og_cypher('pt', 'CREATE CONSTRAINT p_id IF NOT EXISTS FOR (p:P) REQUIRE p.id IS UNIQUE') \g /dev/null
SELECT pg_temp.expect('constraint declares a column', pg_temp.dtype('pt', 'P', 'id'), 'text');
SELECT og_cypher('pt', 'CREATE (:P {id: 1}), (:P {id: 2})') \g /dev/null
SELECT pg_temp.expect('placeholder took the first value''s type', pg_temp.dtype('pt', 'P', 'id'), 'int8');
SELECT pg_temp.expect('unique index survived the retype',
       (SELECT count(*)::text FROM pg_indexes WHERE tablename = 'n_' || og_type_id('pt', 'P') AND indexdef LIKE 'CREATE UNIQUE%p_id%'), '1');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:P {id: 1})')$q$, '%duplicate key%');
SELECT pg_temp.expect('p.id + 1', pg_temp.vals('pt', 'MATCH (p:P) RETURN p.id + 1 AS x'), '2:number,3:number');
-- Values already written decide the type of a column declared afterwards.
SELECT og_cypher('pt', 'CREATE (:Q {n: 10})') \g /dev/null
SELECT og_cypher('pt', 'CREATE INDEX q_m IF NOT EXISTS FOR (q:Q) ON (q.n)') \g /dev/null
SELECT pg_temp.expect('index on an inferred column keeps it', pg_temp.dtype('pt', 'Q', 'n'), 'int8');

\echo '=== 4. explicit type change converts back, and reports what it cannot ==='
SET og.type_mismatch = 'text';
SELECT og_cypher('pt', 'CREATE (:W {v: 1})') \g /dev/null
SELECT og_cypher('pt', 'CREATE (:W {v: 2.5})') \g /dev/null
SELECT og_cypher('pt', 'CREATE (:W {v: "abc"})') \g /dev/null
RESET og.type_mismatch;
SELECT pg_temp.expect('widened', pg_temp.dtype('pt', 'W', 'v'), 'text');
SELECT pg_temp.expect_fail($q$SELECT og_schema_apply('pt', '{"kind":"alter_property_type","type":"W","property":"v","to":"float"}')$q$,
       'OG_SCHEMA_VIOLATION: 1 row(s)%');
SELECT pg_temp.expect('refused change left the column', pg_temp.dtype('pt', 'W', 'v'), 'text');
SELECT og_schema_plan('pt', '{"kind":"alter_property_type","type":"W","property":"v","to":"float"}') AS cid \gset
SELECT pg_temp.expect('plan reports the row that cannot convert',
       (SELECT (report->>'uncastable') || ':' || jsonb_array_length(report->'uncastable_samples')
          FROM og_catalog.schema_change WHERE change_id = :cid),
       '1:1');
SELECT og_schema_abort(:cid) \g /dev/null
SELECT og_cypher('pt', 'MATCH (w:W) WHERE w.v = "abc" DELETE w') \g /dev/null
SELECT og_schema_apply('pt', '{"kind":"alter_property_type","type":"W","property":"v","to":"float"}') \g /dev/null
SELECT pg_temp.expect('converted back', pg_temp.dtype('pt', 'W', 'v'), 'float8');
SELECT pg_temp.expect('w.v + 1 numeric again', pg_temp.vals('pt', 'MATCH (w:W) RETURN w.v + 1 AS x'), '2.0:number,3.5:number');
SELECT pg_temp.expect('an explicit type is a declared one',
       (SELECT inferred::text FROM og_catalog.property WHERE type_id = og_type_id('pt', 'W') AND name = 'v'), 'false');

\echo '=== 5. a parent family stays queryable after a promotion ==='
SELECT og_create_type('pt', 'Base', 'entity') \g /dev/null
SELECT og_cypher('pt', 'CREATE (:Base {r: 1})') \g /dev/null
SELECT og_create_type('pt', 'Kid', 'entity', ARRAY['Base']) \g /dev/null
SELECT pg_temp.expect('inherited copy is inferred too',
       (SELECT inferred::text FROM og_catalog.property WHERE type_id = og_type_id('pt', 'Kid') AND name = 'r'), 'true');
SELECT og_cypher('pt', 'CREATE (:Kid {r: 2})') \g /dev/null
SELECT og_cypher('pt', 'MATCH (b:Base) RETURN b.r AS x') \g /dev/null
SELECT og_cypher('pt', 'CREATE (:Kid {r: 2.5})') \g /dev/null
SELECT pg_temp.expect('parent column promoted with the child', pg_temp.coltype('pt', 'Base', 'p_r'), 'double precision');
SELECT pg_temp.expect('parent read', pg_temp.vals('pt', 'MATCH (b:Base) RETURN b.r + 1 AS x'), '2.0:number,3.0:number,3.5:number');
SELECT pg_temp.expect('child read', pg_temp.vals('pt', 'MATCH (k:Kid) RETURN k.r AS x'), '2.0:number,2.5:number');

\echo '=== 6. a role that may not change the schema ==='
SELECT og_grant('og_t_writer', 'write') \g /dev/null
SELECT og_cypher('pt', 'CREATE (:R {v: 1})') \g /dev/null
SET ROLE og_t_writer;
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:R {v: 1.5})')$q$,
       '%float value (1.5)%column is int8%schema change this role may not make%');
SELECT pg_temp.expect_fail($q$SELECT og_cypher('pt', 'CREATE (:R {v: "s"})')$q$,
       '%string value ("s")%column is int8%');
-- An undeclared key still goes to __ext, as before.
SELECT og_cypher('pt', 'CREATE (:R {v: 2, note: "n"})') \g /dev/null
RESET ROLE;
SELECT pg_temp.expect('writer stored no mismatched value', pg_temp.dtype('pt', 'R', 'v'), 'int8');
SELECT pg_temp.expect('undeclared key kept in __ext',
       (SELECT count(*)::text FROM og_catalog.property WHERE type_id = og_type_id('pt', 'R') AND name = 'note'), '0');
SELECT pg_temp.expect('and readable', pg_temp.vals('pt', 'MATCH (r:R) WHERE r.v = 2 RETURN r.note AS x'), 'n:string');

DO $$ BEGIN
    IF (SELECT count(*) FROM og_check_integrity()) <> 0 THEN
        RAISE EXCEPTION 'integrity: %', (SELECT string_agg(x::text, '; ') FROM og_check_integrity() x);
    END IF;
END $$;
\echo OG_TEST_END
