-- Temporal constructors and list parameters — what "yesterday", "the last 24 hours" and
-- "services whose path contains this cable" need. Before these, date()/duration() were
-- unknown functions, `toString(d) + 'T…'` reached PostgreSQL as text + unknown, and
-- `$id IN n.ids` compared the parameter's text with the list's numbers and never matched.
\set ON_ERROR_STOP on
\pset pager off
SET TimeZone = 'UTC';

SELECT og_create_graph('tl');
SELECT og_create_type('tl', 'Ticket', 'entity');
SELECT og_add_property('tl', 'Ticket', 'no', 'int');
SELECT og_add_property('tl', 'Ticket', 'at', 'datetime');
SELECT og_add_property('tl', 'Ticket', 'cables', 'jsonb');
SELECT og_cypher('tl', $$CREATE (:Ticket {no: 1, at: datetime('2026-11-09T01:00:00+09:00'), cables: [31, 40]})$$);
SELECT og_cypher('tl', $$CREATE (:Ticket {no: 2, at: datetime('2026-11-09T23:30:00+09:00'), cables: [40]})$$);
SELECT og_cypher('tl', $$CREATE (:Ticket {no: 3, at: datetime('2026-11-10T00:10:00+09:00'), cables: []})$$);

DO $$
DECLARE r jsonb;
BEGIN
    -- constructors
    SELECT og_cypher('tl', $q$RETURN date('2026-11-10') - duration('P1D') AS d,
                                     date('2026-11-10') + duration({days: 2}) AS e,
                                     date.truncate('month', date('2026-11-10')) AS m,
                                     toString(date('2026-11-10')) + 'T00:00:00+09:00' AS s$q$) INTO r;
    IF r->>'d' <> '2026-11-09' OR r->>'e' <> '2026-11-12' OR r->>'m' <> '2026-11-01'
       OR r->>'s' <> '2026-11-10T00:00:00+09:00' THEN
        RAISE EXCEPTION 'temporal constructors: %', r;
    END IF;
    IF (og_cypher('tl', $q$RETURN date() AS d$q$)->>'d')::date <> current_date THEN
        RAISE EXCEPTION 'date() is not today';
    END IF;

    -- a KST calendar day, the way an agent asks for "yesterday" in Seoul
    SELECT og_cypher('tl', $q$MATCH (t:Ticket)
        WHERE t.at >= datetime(toString(date('2026-11-10') - duration('P1D')) + 'T00:00:00+09:00')
          AND t.at <  datetime(toString(date('2026-11-10')) + 'T00:00:00+09:00')
        RETURN count(t) AS n$q$) INTO r;
    IF (r->>'n')::int <> 2 THEN RAISE EXCEPTION 'KST day window: expected 2, got %', r; END IF;

    SELECT og_cypher('tl', $q$MATCH (t:Ticket) WHERE t.at >= datetime('2026-11-10T00:10:00+09:00') - duration({hours: 1})
        RETURN count(t) AS n$q$) INTO r;
    IF (r->>'n')::int <> 2 THEN RAISE EXCEPTION 'datetime - duration: expected 2, got %', r; END IF;

    SELECT og_cypher('tl', $q$MATCH (t:Ticket) WHERE date(t.at) = date($d) RETURN count(t) AS n$q$,
                     '{"d": "2026-11-08"}') INTO r;
    IF (r->>'n')::int <> 1 THEN RAISE EXCEPTION 'date(prop) = date($d) in UTC: expected 1, got %', r; END IF;

    -- lists: a literal and a parameter against a list property
    SELECT og_cypher('tl', $q$MATCH (t:Ticket) WHERE 31 IN t.cables RETURN count(t) AS n$q$) INTO r;
    IF (r->>'n')::int <> 1 THEN RAISE EXCEPTION '31 IN list: got %', r; END IF;
    SELECT og_cypher('tl', $q$MATCH (t:Ticket) WHERE $c IN t.cables RETURN count(t) AS n$q$, '{"c": 40}') INTO r;
    IF (r->>'n')::int <> 2 THEN RAISE EXCEPTION '$c IN list: expected 2, got %', r; END IF;
    SELECT og_cypher('tl', $q$MATCH (t:Ticket) UNWIND t.cables AS c WITH c, count(*) AS n
        RETURN c, n ORDER BY n DESC LIMIT 1$q$) INTO r;
    IF (r->>'c')::int <> 40 OR (r->>'n')::int <> 2 THEN RAISE EXCEPTION 'UNWIND list: %', r; END IF;
END
$$;
\echo 'temporal and lists: ok'
