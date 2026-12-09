-- Add og_cypher_run (D14 Part B) to a database created before the .so that
-- carries it. Extension version stays 0.1.0 and there is no upgrade script, so
-- this is what the migration has to run; the definition is the one pgrx
-- generates into ontological--0.1.0.sql. Until it runs, the Bolt gateway sees
-- no og_cypher_run and keeps making its four calls.
CREATE FUNCTION og_cypher_run(graph text, query text, params jsonb DEFAULT '{}')
RETURNS SETOF jsonb
STRICT VOLATILE PARALLEL UNSAFE
LANGUAGE c AS '$libdir/ontological', 'og_cypher_run_wrapper';
ALTER EXTENSION ontological ADD FUNCTION og_cypher_run(text, text, jsonb);
