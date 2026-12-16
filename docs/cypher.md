# Cypher reference

What this release supports, precisely — and what it does not. Unsupported syntax
fails at parse or compile time with the construct named and an alternative
suggested. It is never silently reinterpreted.

```sql
SELECT og_cypher(graph, query, params);        -- SETOF jsonb, one object per row
SELECT og_cypher_json(graph, query, params);   -- one jsonb array (PostgREST/RPC)
SELECT og_cypher_sql(graph, query);            -- the compiled SQL
SELECT og_cypher_explain(graph, query, true);  -- compiled SQL + PostgreSQL plan
SELECT og_cypher_check(query);                 -- parse only
SELECT og_cypher_run(graph, query, params);    -- Bolt gateway: header {ok, write, columns, stats}, then the rows
```

---

## Supported

### Reading

| Construct | Notes |
|---|---|
| `MATCH` | multiple patterns, comma-separated |
| `OPTIONAL MATCH` | the whole pattern, its `WHERE` and inline properties included (also those on variables bound before), is one left join: it matches, or gives exactly one row of nulls (also as the first clause, and in the read part of a write statement). A clause that names only variables bound before it (`OPTIONAL MATCH (a) WHERE a.x = 1`, `OPTIONAL MATCH (a:Q)`) binds nothing new and keeps every row as it is |
| `WHERE` | full expression language below |
| `RETURN` | with `DISTINCT`, aliases, `*`. A column without `AS` is named by the expression as written: `RETURN toString(1.0e17), 'a', 1 + 2` gives the columns `toString(1.0e17)`, `'a'`, `1 + 2` (before 2026-12-16 they were rebuilt from the parsed expression: `toString(100000000000000000)`, `"a"`, `expr`) |
| `ORDER BY` | ascending/descending. After `RETURN` or `WITH` it reads a projected name as the projected value, also when a variable bound before has that name (`RETURN n.name AS n ORDER BY n` sorts on the name), and in any expression (`ORDER BY y + 1`); other variables bound before stay visible. After `DISTINCT` or an aggregation only what was projected is left — a projected name, or an expression written exactly as one of the items (`RETURN DISTINCT n.name ORDER BY n.name`); anything else is Neo4j's error `In a WITH/RETURN with DISTINCT or an aggregation, it is not possible to access variables declared before the WITH/RETURN: n`. The same on both paths (before 2026-12-16 the read path read a shadowed name as the variable, and `RETURN count(*) ORDER BY n.x` grouped by `n.x`) |
| `SKIP` / `LIMIT` | expressions allowed |
| `UNWIND … AS x` | over a list expression |
| `UNION` / `UNION ALL` | both sides must return the same column names; `UNION` removes duplicates |

### Patterns

```cypher
(a)                          -- any node
(a:Person)                   -- label; matches every subtype
(a:Person {name: 'Aria'})    -- inline property filter
(a)-[r:KNOWS]->(b)           -- directed, typed, bound
(a)<-[:KNOWS]-(b)            -- reverse
(a)-[:KNOWS]-(b)             -- either direction
(a)-[:KNOWS|FOLLOWS]->(b)    -- type alternatives
(a)-[:KNOWS*1..3]->(b)       -- variable length, trail semantics
(a)-[:KNOWS*]->(b)           -- 1 to og.max_var_length (8) hops
(a)-[:KNOWS*2]->(b)          -- exactly 2 hops
(a)-[:KNOWS*2..]->(b)        -- 2 to og.max_var_length (8) hops
(a)-[:KNOWS*..3]->(b)        -- 1 to 3 hops
(a)-[:KNOWS*0..1]->(b)       -- 0 hops binds b to a itself
p = (a)-[:KNOWS]->(b)        -- path variable
```

A label matches the type **and all of its subtypes**. That is resolved once at
compile time through the interval index, so it costs nothing per row. The same
holds for a label as a predicate — `WHERE n:Label`, `n:A OR n:B`, `RETURN
n:Label`, in `CASE`, after `WITH`: it compiles to `type_id = ANY(<the type and
its subtypes>)`, or to plain `true` (null for a null node) when the node is
bound to the label's type or a subtype of it. A node's `_type`, `labels(n)`,
and `type(r)` — of a labelled or unlabelled element, or one carried through
`WITH` — are constants on the type id too: a CASE for up to 16 types, an
array subscripted by the type id (`'[lo:hi]={…}'::text[]`) for more, up to
4,096 (since 2026-12-14 D44; D43 listed only up to 16 and left `type(r)` of an
unlabelled relationship per row). A type id not listed still asks the catalog.
(Before 2026-12-14 each was a catalog query per row: `og_is_subtype` about
50 µs, `labels()` 60 µs, `_type` 2 µs.) The lists are part of the schema
version the compiled SQL is cached under, so a new subtype, a renamed type or
a new parent is seen by the next run of the same query. The graph's types the
compiler reads for them are kept by the connection under that version too,
so a compile while the schema stands still asks the catalog nothing for them
(2026-12-15: `labels(n)` of a label with 300 subtypes compiles in 0.53 ms
instead of 0.97 ms, `RETURN n` on it in 0.55 ms instead of 0.85 ms); a version moved by a change of any graph, or a change
in the current transaction, has them read again. `labels(n)` lists the type and its
supertypes in ascending type id, that is in creation order, root first (before
2026-12-14 a chain of about 30 came in an arbitrary hash order).

An unlabelled node (`(a)`) matches every node stored in the graph's own tables
— not mapped or virtual types, which register no node ids. It compiles to one
`UNION ALL` over those tables, each branch projecting only what the query reads:
the properties it names, the whole node built in the branch when the node is
returned, nothing beyond the id for `count(n)`. The node reads as
`og_node_json(id)` does: `_id`, `_type`, the type's non-null declared
properties, then the `__ext` object on top. (Before 2026-12-09 it scanned
`og_node` and called `og_node_json` per row: 20,000 nodes took 1.5–2 s, now
about 0.2 s for `RETURN n` and 2 ms for `RETURN count(n)`;
400,000 nodes over 20 types: 53 s → 6.6 s and 45 s → 28 ms.)

That union is for a node that is *scanned*. An unlabelled node named by id
(`id(n) = …`, `elementId(n) = …`, `id(n) IN […]` in the same `MATCH`'s
`WHERE`, or `{_id: …}`), or reached from another node of its pattern that is
labelled, filtered, bound earlier or named by id (`(a:P {k: 1})-[:K]->(m)`,
also over `*1..n`), is read per id: `og_node`, then its type's table for the
properties. For a few rows the union only costs planning a branch per type;
measured on 20–300 types it made a 5-row hop 10–130× slower, so these shapes
keep the per-id plan at every type count.

The per-id read goes through `og__node_json(id, type_id, epoch)` (the whole
node) and `og__node_prop(id, type_id, prop, epoch)` (one property). Each runs a
statement written once per connection and node type from the catalog — the
same expressions as the union's branches, so the answer is the one
`og_node_json(id)` gives — and kept prepared; `m.name` reads the property's
column and `__ext`, not the whole row. `epoch` is the schema version the query
was compiled under: a declared, promoted or renamed property makes the
statement be written again. The `epoch` passed is only a hint — anyone may
call the functions by hand with any number — so a statement is filed under
the schema version read just before the catalog it was written from, never
under the argument; a version that matches nothing kept is answered from the
catalog as it is now. They run as the calling role, so the type table's
privileges and row-level security apply as they did to `og_node_json`; with
column grants, a property the role may read now comes back where
`og_node_json` (which read the whole row) failed. `count(m)` reads no
property, and `labels(m)` is a constant per type (a `CASE` on the type id),
not a catalog walk per row. (Before 2026-12-10 each row called `og_node_json`, PL/pgSQL that
plans a statement per call: 3,000 rows reached by one hop took about 90–115 ms
here, now 17–33 ms.) A database whose SQL
predates the two functions compiles to `og_node_json` as before.

A relationship matched without a type (`()-[r]->()`, `(a:P)-[r]->(b)`) is read
the same way, by `og__edge_json(id, epoch)` and `og__edge_prop(id, prop,
epoch)`: a statement per relationship type over its table, the type being the
one in the id. They give what `og_edge_json(id)` gives, including its
row-level security: a relationship with an end the role cannot see is NULL.
A hop that binds both ends in the same row — not `OPTIONAL`, not over a
temporal type, at most 64 stored relationship types in the graph — reads the
relationship by id from its type's table in the compiled SQL instead
(`CASE og_id_type(id) WHEN <type> THEN (SELECT … FROM <its table> WHERE id = …)`),
without `og_edge`'s per-row check: its ends came through their tables'
row-level security, which is when `og_edge` shows it, and a typed `[r:K]` relies
on the same. (Before 2026-12-15 each row called `og_edge_json`: `MATCH
()-[r]->() RETURN r` over the 60,000 relationships of the standard graph took
1.9 s; 0.57 s, 0.96 s for a reader under row-level security, until 2026-12-16;
now about 0.35 s for both, as a typed `[r:K]`.) A database whose SQL predates
them compiles to `og_edge_json` as before. Nodes and relationships the write path creates are read back the same
way, not through `og_node_json` / `og_edge_json`.

Variable-length paths never repeat a relationship within one path, which is what
keeps a cycle from expanding forever. A bound left out follows Cypher: a missing
lower bound is 1, a missing upper bound is unbounded — capped here at the
setting `og.max_var_length` (default 8, accepted 1..64; anything else is an
error when the query runs). `*n` alone means exactly `n`. (Before 2026-12-08 a
bare `*` was read as exactly one hop.) The start node itself is an answer
only when a trail leads back to it; before 2026-12-09 an undirected
reachability query (`MATCH (a)-[*]-(b) RETURN DISTINCT b`) listed `a` whenever
it had a neighbour.

A path variable (`p = (a)-[:K*1..3]->(b)`) is a list of the ids of the
path's relationships, in order — the same value for fixed and
variable-length hops, which are spliced in: `[e1, e2, e3]`, `[]` for a
path of length 0 (`*0..`, or `p = (a)`). `length(p)` is the number of
relationships. `nodes(p)` lists the path's nodes in order, start first,
each as `RETURN n` gives it; `relationships(p)` its relationships as
`RETURN r` gives them (`[]` for length 0). Both read their elements by id
as the calling role, in the statement itself (no function call per element
since 2026-12-16's D48: `*1..2` from 1,000 nodes, `[n IN nodes(p) | n.p_id]`,
373 → 218 ms), and work after `WITH p`, after a write clause, and on a path
unwound from `collect(p)` (`WITH collect(p) AS ps UNWIND ps AS q RETURN
nodes(q)`; the list itself is still the list of the paths' values). `nodes()`
and `relationships()` of anything else — an element taken out of such a list
by `ps[0]` or a comprehension, a list of ids — is an error (before D48 the
value itself came back, a path's relationship ids as its "nodes"). An
`OPTIONAL MATCH` that matched nothing binds the path to null, so `length`,
`nodes` and `relationships` of it are null too. (Before 2026-12-16 a
variable-length hop was one nested element — `length(p)` was 1 for every
such path —, an unmatched optional path was `[null]` of length 1, and
`nodes(p)` / `relationships(p)` returned the path value itself.) A
variable-length relationship variable (`[r:K*1..3]`) is the list of the
relationships walked, in order, each as `RETURN r` of one relationship gives
it: `size(r)`, `r[0].k`, `last(r)`, `[x IN r | x.k]`, `type(r[0])`, `UNWIND r
AS e`, also through `WITH` and after a write clause; `[]` for a walk of length
0, null for an unmatched `OPTIONAL MATCH` (before D48 it was the list of their
ids). `size(r)` does not read them. Under row-level security the walk has
already left out every path through a hidden node. Queries that do not use
the path or relationship variable compile as before.

When a pattern with no upper bound (`*`, `*n..`) was actually cut — a path
reached the cap and could have gone on by a relationship not already on it —
the query raises one NOTICE per statement:
`og.max_var_length = 8: a variable-length pattern with no upper bound stopped at
8 hops and the graph goes further …`. Nothing is said when nothing lay beyond
the cap. Under row-level security a relationship onward to a node the role
cannot see does not count. An explicit bound (`*..12`, `*3..20`) is the
query's own: it is not capped by the setting and never noticed. Raise the cap
for a session with `SET og.max_var_length = 12`; a compiled plan is cached per
value of the setting, so the change applies to the next query.

Relationships match isomorphically, as in Cypher: one `MATCH` clause never
traverses the same relationship twice. That is what stops
`(a)-[:ACTED_IN]->(m)<-[:ACTED_IN]-(b)` from returning `a` as their own
co-actor. The rule is scoped to the clause, so two separate `MATCH` clauses may
still bind the same relationship.

A chain of fixed hops that starts at a narrow anchor — `id(a) = …` in the
`WHERE`, inline properties (`(a:P {id: 7})`) expected to match at most 10
rows, or a variable an earlier such pattern bound and expected to number as
few — is driven hop by hop: each hop's adjacency read is written as
a subquery the planner cannot pull up (`OFFSET 0`), so it stays an index probe
per row of the hop before. Pulled up, a 3-hop chain is ten relations, past
PostgreSQL's `join_collapse_limit`, and the third hop became a scan of all of
`og_adj` (1M edges, 7,995 rows: 83–88 ms → 24–25 ms, against 26 ms for the
same walk as `*3..3`; 2026-12-10). This applies while the fan-out from one
anchor (average out-degree from the planner's statistics, to the power of the
number of hops) stays under 20,000 rows; a longer or wider chain, and any
chain from a scan (a label alone, a `WHERE` range or equality), is planned as
before, where a hash join is the right plan. Inline properties are counted
from the schema and the statistics at compile time: a unique index covered by
the properties (a key property, a uniqueness or node-key constraint) is one
row per table; otherwise the column's statistics, as the planner reads them
(a `$parameter` as 1/n_distinct). A type with row-level security uses only
the unique index — its statistics count rows some roles cannot see, and the
compiled SQL is shared between roles. All this is asked only of a pattern
that could be fenced (two or more fixed hops from such an anchor), through
statements kept prepared per connection: a lookup or a single hop compiles
without it. Fenced, an anchor of 500 nodes took
3 hops from 0.6 s to 1.9 s; 10 anchors broke even, 20 lost (2026-12-10).

### Writing

| Construct | Notes |
|---|---|
| `CREATE` | nodes and relationships; exactly one label/type per new element |
| `MERGE` | match-or-create, with `ON CREATE SET` / `ON MATCH SET` |
| `SET` | `a.prop = expr`, `a += {…}` (merge), `a = {…}` (replace: properties the map does not name are cleared; before 2026-12-14 it merged like `+=`) |
| `REMOVE` | `a.prop` |
| `DELETE` / `DETACH DELETE` | plain `DELETE` refuses a node that still has relationships |

Write clauses run over the bindings the read part produced, inside the caller's
transaction. Adjacency is maintained in both directions in the same transaction.
A row whose `OPTIONAL MATCH` found nothing reaches the write clauses with that
variable null: `SET`/`REMOVE` on it and `DELETE` of it do nothing, while
`CREATE` or `MERGE` with it as an endpoint is an error (before 2026-12-14 such
a row was dropped, as under `MATCH`).
A write is visible to the rest of its statement: a later item or clause,
`RETURN`, another variable bound to the same entity, and every later row (rows
run one after the other, so `UNWIND [1, 2, 3] AS i MATCH (n …) SET n.c =
coalesce(n.c, 0) + i RETURN n.c` gives 1, 3, 6). Before 2026-12-14 only
`SET a.prop` was seen, and only by the same variable in the same row.
Expressions in write clauses give the answers the same expression gives in a
read query (operators, comparisons, `keys()`, `properties()`; see "Values"
below): integer with integer stays an integer (division truncates), anything
with null is null, and a type error such as `SET n.c = 1 + true` is raised
(before 2026-12-14 it stored `"1true"`).
`WITH` and `RETURN` after a write clause are complete projections: grouping
keys and aggregates, `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT`, and `WITH …
WHERE`. Every clause before such a `WITH` runs for every row first; the `WITH`
then decides which rows continue, so `MATCH (n:L) SET n.x = 1 WITH n LIMIT 1
SET n.y = 2` sets `x` on every node and `y` on one. (Before 2026-12-14 these
modifiers were ignored after a write, an aggregate ignored the grouping keys,
and `sum` of integers was a float.) A `WITH` without aggregates or modifiers
applies row by row, so each row still sees the writes of the rows before it.
A reading clause after a write — `MATCH`, `OPTIONAL MATCH`, `UNWIND`, `CALL`,
and the `WITH`s between them — runs once, after the writes before it have run
for every row, as the read path's SQL over all those rows: `CREATE (n:Y) WITH n
MATCH (m:Z) CREATE (n)-[:R]->(m)` gives one row per Z, and so does the import
shape `UNWIND $rows AS r CREATE (n:T {…}) WITH n, r MATCH (m:U {id: r.u})
CREATE (n)-[:R]->(m)` (a row whose MATCH finds nothing goes no further; its
`n` was created). The read sees the statement's own writes (created, changed
and deleted entities), under the same row-level security as any read; a node
variable used in its patterns is looked up again by id, a variable it only
passes on keeps its value. Cypher's rules are enforced: a `WITH` is required
between a write clause and a reading clause, a query cannot end with a reading
clause, `RETURN` must be the last clause, and a schema command cannot follow a
write. A `CALL` before the first write clause (`CALL db.labels() YIELD label
CREATE …`) runs the same way. (Before 2026-12-14 these clauses were skipped
without an error, so their variables were null.) Only the variables the
reading clauses name go to that SQL; the others stay with their row, and only
the variables a later clause names come back. Its SQL is kept like a read
query's (per graph, clauses and schema version), so the import shape above
takes no longer as one statement than as two (`CREATE` the nodes, then `MATCH`
both ends and `CREATE` the relationships).

Answers that depend only on types are asked once per write statement, not per
row: whether a node's type carries a label (`SET n:L`, `REMOVE n:L`, `n:L` in
an expression after a write) and whether a relationship's endpoint types are
the role players its type declares. A schema change inside the statement —
a label set that places a declared type under a new parent, say — forgets
them; a role or hierarchy change in another statement is always seen.
`og_create_edge()` called from SQL checks the roles on every call. (Before
2026-12-14, 20,000 `SET n:L` took 0.7 s rather than 0.07 s, and a label check
asked before such a change inside the statement kept its old answer.)

The same holds for what a property write or a row-by-row creation asks about
its type (since 2026-12-15, D45): the type's table, kind and property columns
and the role's write privileges are asked once per statement, and the write
statements themselves (the UPDATE or INSERT per row, the adjacency append) are
planned once per connection, not per row. Ids created row by row come from the
type's counter once per statement; it is written back when the statement ends.
A variable created row by row that the rest of the statement only writes to
(`CREATE (a)-[w:T]->(b) SET w.k = 1`) is not read back from its table. A
property another session adds while the statement runs is picked up by the
next row that writes it. 20,000 rows of `MATCH (n:P) SET n.v = 1` take about
0.27 s (before: 3.0 s); 20,000 relationships created and `SET` row by row
1.4 s (before: 14 s).

`MERGE` run for many rows (since 2026-12-16, D47) compiles its lookup once per
statement: the key values and the ids of bound variables are parameters, and
the lookup runs through a plan kept for the connection. A key is a parameter
where it compares exactly as the literal did — a whole number against an
integer, numeric or float8 property, a float against a number property, a
string against a string or date/time property, a boolean against a boolean
one, and any of these against a property not declared on the type (kept in
`__ext`, compared as JSON values; since 2026-12-16, D48 — before, that lookup
was compiled for every row: 2,000 such `MERGE`s by a role that may not
declare properties, half of them new, 0.50 s, before 0.87 s; each still scans
the type's `__ext`); against a kind that never matches the value is written
into the lookup for that row, as before. A label or property
column an earlier row of the statement creates or promotes is seen by the next
row's lookup, as is one another session commits meanwhile. What a `MERGE`
creates and nothing reads afterwards (`ON CREATE SET n.c = 1` writes, it does
not read) is not read back. 2,000 `MERGE (a)-[:W]->(b)` between matched nodes
take about 0.18 s (before: 5.0 s); 20,000 `MERGE (n:X {x_id: r.id})` on an
indexed key, half of them new, 0.36 s (before: 132 s). Without an index on the
key each row still scans the type's table (20,000 rows over 20,000 nodes:
13 s, before: 157 s). Two sessions merging the same keys at
once are not serialised by `MERGE` itself: without a uniqueness constraint a
key both looked up before either created it is created twice; with one, the
later session fails on the constraint.

**Created elements read back** (since 2026-12-16, D48). A node or relationship
a `CREATE` or `MERGE` creates row by row and a later clause reads is not read
back from its table where what was written is exactly what the read gives: a
table of this engine with no trigger, rule, column default, identity,
generated or domain-typed column, no row-level security applying to the role
(for a relationship, nor on `og_edge`) and `SELECT` on it, and every written
value one its column returns unchanged — an integer in an integer column, a
string in a text column, a boolean, a number in a float column (as the float
it reads as), anything kept in `__ext`. Otherwise, when only the final
`RETURN` reads the variable and every write clause is a `CREATE`, `SET` or
`REMOVE`, the elements of all rows are read back in one statement per type at
the end (before a schema change the statement makes, such as a column a later
row promotes, what is pending is read first), and the row's own `SET` and
`REMOVE` are laid over what was read, as before; anything else is read back
row by row as before. `SET og.read_back_created = on` reads every one back
row by row, as before (for comparing). `id(x)`, `elementId(x)`, `labels(x)`
and, for a relationship, `type(x)` do not count as reading `x`: they need
only what the write already has. 2,000 `CREATE (a)-[w:W]->(b) SET w.k = 1
RETURN w` take 0.14 s, about as long as without `RETURN w` (before: 0.17 s);
2,000 nodes read at the end (a date column) 0.064 s against 0.048 s unread
(before: 0.076 s).

**Bulk creation.** `UNWIND $rows AS r CREATE (n:L {…})` and
`UNWIND $rows AS r MATCH (a …), (b …) CREATE (a)-[:T {…}]->(b)` are written
set-based: one id range, one insert per table and one adjacency write per
`(node, type, direction)` for the whole batch, and the type decision (below)
made once over all rows. Covered: a `CREATE` clause whose patterns are
new single nodes or one relationship between already-bound nodes, followed by
nothing but `WITH` and `RETURN` up to the next reading clause, aggregating
`WITH` or the end — so both `CREATE`s of the import shape above qualify.
Created nodes are read back only when a later clause reads them (`RETURN n`,
`RETURN n.x`; not `RETURN count(*)`), in one statement over the type's table:
20,000 rows with `RETURN count(*)` take about as long as without a `RETURN`
(before 2026-12-14 each node was read back by itself, 600-700 ms). Returned
rows keep the order of the input rows. Anything else runs row by row as before:
`MERGE`; `SET`, `REMOVE`, `DELETE` or another `CREATE` after the `CREATE` before
the next reading clause or aggregating `WITH`; a path through a new node or a
path variable; a variable-length or untyped relationship; endpoints that are
null in some row (`OPTIONAL MATCH`); a `CREATE` that reaches fewer than two
rows; and every write under `SET og.bulk_write = off`. Constraints, privileges, RLS,
temporal columns and `og_cypher_stats()` counters behave the same either way,
and a failing row still fails the whole statement.

**Property types.** The first value written to a new property types its column
(`int8`, `float8`, `bool`, `text`). After that the column keeps its type:

- an integer written to a float column is stored as a float; a float written to
  an `int8` column that a write created promotes it to `float8`, so `n.v + 1`
  stays arithmetic for every row;
- any other disagreement — number, string and boolean in each other's columns,
  or a float into a column declared as an integer — is refused with
  `OG_TYPE_MISMATCH`, which names the column type and the fix (`toInteger()`,
  `toFloat()`, `toString()`, `toBoolean()`, or
  `og_schema_apply(graph, '{"kind":"alter_property_type",…}')`);
- a column declared by `CREATE CONSTRAINT`/`CREATE INDEX` before anything was
  written takes the type of its first value.

`SET og.type_mismatch = 'text'` restores the behaviour before 2026-12-09 (the
column is widened to `text` for good). It is transitional and will go away.

**Concurrent writes and schema growth.** A write that adds a label, a
relationship type or a property column, or promotes a column to `float8`,
changes the schema inside the writer's transaction. Such writes to one graph
are serialised by a per-graph lock, taken before the statement's read part when
the query shows it may grow the schema, and each decides again once it holds
the lock — so sessions introducing the same new label, type or property at once
all succeed and it is created once. Writes into existing labels and properties
take no such lock. (Writes that create nodes or relationships of the *same*
type still queue on that type's id allocation until commit, as before.) The
union views a change affects — the changed type's and its ancestors' — are
rebuilt in place before the write commits (`CREATE OR REPLACE VIEW` when only
columns were added, so objects depending on them survive); other views are not
touched, and readers running meanwhile wait for the change or read the view's
body inline, never failing with "relation does not exist". `og_add_property`
with exactly the declaration that already exists does nothing; a different
declaration of the same name is refused.

**Other schema changes (since 2026-12-14).** `og_create_index`,
`og_enable_rls` / `og_disable_rls`, the `og_schema_*` phases, label adoption,
`og_map_table` / `og_materialize_mapping`, virtual types, `og_enable_temporal`,
`og_enable_stamping`, `og_add_role` / `og_add_rule`, `og_drop_type`,
`og_relabel`, TypeQL `define` and the `REMOVE n:Old SET n:New` rename no longer
drop the graph's union views. Each takes the graph's lock, then everything it
will change at once, and rebuilds the affected views in place, keeping their
OIDs: a dropped property or subtype stays in the view as a column of NULLs
(the compiler never selects it). Only a column that changes type — a promotion
or `alter_property_type` — needs the view dropped and built again; if a view
of your own is defined on that union view, the change is now **refused**
naming it (before, it was dropped with `CASCADE`). Drop your view, repeat, and
create it again.

The up-front check also recognises `SET n += row` / `SET n += row.field` over
an `UNWIND $param`, any other computed map (counted as growth), a float
parameter (or float field of an unwound parameter, or `toFloat()`) into an
`int8` column, a variable without a label writing a key that not every stored
type declares, and `SET n:New` for a new label. A transaction that has already
read or written a graph and then grows its schema while another session is
changing it fails at once with SQLSTATE `40001` (`OG_SCHEMA_BUSY`); retry the
transaction, or change the schema at its start. A read or write that waited for
a schema change sees what that change committed (before, a read that waited
for a promotion saw the type empty).

### Expressions

```
literals      42   3.14   'text'   "text"   true   false   null   [1,2]   {k: v}
parameters    $name                                (bound, never interpolated)
properties    a.name    r.since
comparison    =  <>  !=  <  <=  >  >=   IS NULL   IS NOT NULL   IN
string        STARTS WITH   ENDS WITH   CONTAINS   =~
boolean       AND  OR  XOR  NOT
arithmetic    +  -  *  /  %  ^  ||
conditional   CASE … WHEN … THEN … ELSE … END
```

List and map literals, map projections, `RETURN` lists and whole nodes or
relationships have no length limit (before 2026-12-10, more than 100 list
elements or 50 keys/columns/properties failed with "cannot pass more than 100
arguments to a function"). A literal made only of constants is compiled to
one jsonb constant; `x IN [constants]` against a declared property is SQL's
`IN`, whatever the length.

A key of any map reads with `.`: `{v: 1}.v`, `m.a.b`, `$m.v`, `[{v: 1}][0].v`;
a missing key is null. (Before 2026-12-15 only a variable's key read on the read
path — the others failed with "property access is only supported on pattern
variables" — while the write path answered.) `x.k` of null is null; of a string,
number, boolean or list it is a Cypher type error, SQLSTATE 22000 `Cypher type
error: cannot read property 'k' of a value of type string (expected a map, node
or relationship)`, as in Neo4j — in `RETURN`, `WHERE`, `ORDER BY` and `WITH`,
on both paths (before 2026-12-16 it was null, so `RETURN n.name AS n ORDER BY
n.x` sorted by nothing). A property of a node or relationship compiles as
before; a value whose type is known only when the query runs (an `UNWIND` or
`WITH` variable, a parameter, a key of a key) has its type tested only when the
key reads null.

Comparisons follow Cypher's value equality whether or not the property has a
declared column. A property without one — on an unlabelled node (`(m {x: 1})`,
also when a hop reaches it), in `__ext`, on a label `MERGE` creates — is
compared as its JSON value: `1 = 1.0` is true, `1 = '1'` false, `<`/`>` only
order numbers with numbers, strings with strings and booleans with booleans
(anything else is null), lists compare element by element, `IN` finds a list
only as a whole element, and `ORDER BY` sorts numbers as numbers and mixed
kinds in Cypher's order (lists, strings, booleans, numbers, null last). A
declared column against a literal or column of another kind answers the same
way: `(m:T {x: '1'})` on a bigint `x` matches nothing. A string literal
against a date or time column is still read as that type (it is how such a
value is written), and a parameter is still read at the column's type (see
Parameters). A declared column against a value typed only at run time — a list
element (`{p_id: e[0]}`, `$l[1]`), a key of a map (`m.a`, `$m.a`), `head`,
`last`, `coalesce` over such values — reads the value at the column's type
when it is of the column's kind, so the column's index serves it, and answers
as for a literal of another kind otherwise: `=` false, `<>` true, `<` null
(no error); against an integer column `2.0` is 2 and `< 2.5` is `<= 2`.
(Before 2026-12-16's D48 a list element failed with `bigint = jsonb` and a
map key of another kind with `invalid input syntax for type bigint`.) A bare
variable from `UNWIND` or `WITH` (`UNWIND $ids AS id MATCH (n {k: id})`) and
the batch form `UNWIND $rows AS r … {k: r.k}` are still read by a cast at
the column's type, as before. (Before 2026-12-14 an unlabelled `(m {x: 1})` or `MERGE
(n:NewLabel {x: 1})` failed with `text = integer`, `WHERE m.x = 1` failed on
the first string value, `m.k IN [1, 2]` found nothing, `ORDER BY m.x` sorted
as text, and a declared bigint matched `'1'`.) The unlabelled form scans every
type's table; `(m {p_id: 7})` on 20,000 nodes takes about 1.4 ms against 0.7 ms
for `(m:P {p_id: 7})`, which uses the index. Against a number or string
constant each type's table reads the property as that kind directly (an
integer or text column without building its JSON), so `MATCH (m) WHERE m.p_id
< 5000` takes 1.6 ms (6 ms before 2026-12-14's D41). `ORDER BY` on such a value
reads it once and sorts numbers on a numeric key; with a `LIMIT` the result
rows are built only for the rows kept (`MATCH (m) RETURN m.p_id ORDER BY m.p_id
DESC LIMIT 10`: 14 ms, 30 ms before D41).

Arithmetic follows the operands' types. On declared columns and literals it is
plain SQL. On a value whose type is known only at run time — a variable from
`UNWIND` or `WITH`, a key of such a map (`row.a`), a list element (`xs[0]`), a
parameter, a property without a column — it is decided per value: number op
number is a number (`1 + 2` is 3, `1.5 * 2` is 3.0), `/` of two
integers divides as integers toward zero; `+` concatenates
strings (also a string with a number or a boolean: `'a' + 1` is `'a1'`, `'a' +
true` is `'atrue'`) and lists; null propagates (`[1] + null` is null); anything
else fails with `Cypher type error: cannot apply + to boolean and number`, on
literals and declared columns too, on both paths as SQLSTATE 22000 with no
other text (before D44 the read path wrapped it in `invalid input syntax for
type integer: "…"` with the compiled SQL as context; a database whose SQL
predates `og__type_error` still does). `x / 0` and `x % 0` are null, as on
columns. `sum` of integers is an integer, `avg` a float,
and `min`/`max` over mixed values follow Cypher's order — strings, then
booleans, then numbers — so `min` of `[1, 'a']` is `'a'` and `max` is 1; lists
and maps take no part. (Before 2026-12-14 `v + 1` concatenated
lists, `sum(v)` and `-v` failed, `'a' + 'b'` was "operator is not unique".)

Numbers have Cypher's two types, on the read and the write path alike. An
integer (a JSON number written without a fraction, an integer column) stays an
integer, exact within the 64-bit range. A result outside it — `+ - * /`, unary
`-`, `abs`, `toInteger`, the total of a `sum` — is an error on both paths,
SQLSTATE 22003 `Cypher integer overflow in +` (`in unary -`, `in sum()`, …),
without the compiled SQL as context; a `sum` fails only when its total does,
not a partial sum. A JSON number past the 64-bit range is a float. (Before
2026-12-15 the read path raised PostgreSQL's `bigint out of range` with the
compiled SQL, or went on in numeric; the write path turned the result into a
rounded float: `9223372036854775807 + 1` was 9223372036854776000. `2147483647 +
1` failed as 32-bit arithmetic.) `toInteger` truncates toward zero on both paths
(the read path rounded a float, and failed on a string with a fraction). A float is an IEEE double wherever it comes
from — a float literal, a float column, a parameter or unwound value with a
fraction, `toFloat`, `avg`, `round`, `ceil`, `floor`, `sqrt`, `^` — and any
arithmetic with a float is the double's: `0.1 + 0.2` is 0.30000000000000004
from literals, columns and parameters alike, `sum` of floats adds doubles,
`5.1 % 2` is 1.0999999999999996 (fmod, also far outside the divisor's
magnitude, where the read path used to take the decimal's remainder). A float always comes back with a
fraction: `RETURN 2.5 * 2` is 5.0, a float column holding 2 is 2.0 in `RETURN
n.f`, in `RETURN n`, in lists, maps and `collect`, through `CASE` and
`coalesce` (a `CASE` or `coalesce` with both an integer and a float among its
results gives each as it is: `coalesce(n.f, 0)` is 7.0 or 0), and through a
key of a map carried by `WITH` or `UNWIND` (`[m.f]`, `collect(m.f)`). Digits are the shortest that
read back as the same double, written out without an exponent: `1.0e17` is
100000000000000000.0, and `toString` and `'a' + x` write a float the same way
(`toString(2.0)` is "2.0"). (Before 2026-12-15 a float of 1e16 or more came back
as an integer, `1e16` as 10000000000000000, and `toString` gave "2" and "1e+17"
on the read path.) In a JSON parameter a number is a float when it is written
with a fraction: `{"x": 1e17}` is the integer 100000000000000000, as jsonb
reads it. NaN and
±Infinity have no JSON number: what would be one is null, on both paths —
`toFloat('NaN')`, `sqrt(-1)`, and since 2026-12-15 a float overflow
(`1e308 * 10`, a `sum` of floats past the double range), as 0 to a negative
power, a negative number to a fraction and `x / 0` are; an underflow is the 0 it
is. (Before D44 the read path gave the strings "NaN",
"Infinity" and failed on `sqrt(-1)`; before 2026-12-15 it raised `value out of
range: overflow` or `underflow` where the write path gave null or 0.0.) Two
cases keep PostgreSQL's float8 operators and so an error,
SQLSTATE 22003 `Cypher float overflow` without the compiled SQL: an aggregate
over a declared float column (`sum(n.f)` past the double range), and any float
arithmetic in a graph with a type mapped onto a foreign table or a view (a
virtual type, `og_map_relation` of a view), where a source database receives
`+ - *` of floats as written. A type mapped onto a plain table of this database
sends nothing anywhere and gives null as every other graph (before 2026-12-16
any mapping kept the operators). A column that once held
integers and was promoted to `float8` returns them as floats (2.0). (Before
2026-12-14 a whole float on the read path came back as an integer — `RETURN 2.5
* 2` was 5, `n.f` of 2.0 was 2 —, values typed at run time were computed as
decimals on the read path (`$a + $b` of 0.1 and 0.2 was 0.3) and as doubles
after a write clause, `RETURN $p` was a string ("3"), and `round`, `ceil`,
`floor`, `sqrt` were null after a write clause.)

`^` is always a float, on any operands: `2 ^ 3` is 8.0 (before 2026-12-14 the
read path gave 8); 0 to a negative power and a negative number to a fraction
are null. `sum` with a float adds every value as a double in order, as the
write path does (before D44 the read path added the floats and the integers
apart). `sum` of nothing is 0 (it was null), `avg` is a float, `collect`
skips nulls (an `OPTIONAL MATCH` miss or a missing property was collected as
null). Comparisons follow
Cypher on every operand: with a null they are null (`$a = $b` with a null
parameter was false); values of different types are unequal and do not order
(`1 < 's'` is null); two parameters compare by their JSON values (`$a < $b`
with 10 and 9 compared the strings). `keys(x)` and `properties(x)` of a node or
relationship list its properties only — not `_id`, `_type`, `_src`, `_dst`
(before 2026-12-14 `keys(n)` listed them, and `properties(r)` kept `_src` and
`_dst`); `keys()` lists names shortest first, then by bytes. A returned node or
relationship (`RETURN n`) still carries `_id` and `_type` (and `_src`, `_dst`):
that is the wire format. Read as properties they are what `RETURN n` shows —
`n._id`, `n._type`, and for a relationship `r._src`, `r._dst` — in `RETURN`,
`WHERE`, `ORDER BY`, a pattern map (`{_type: 'B'}`), after `WITH`, labelled or
not, on the read and the write path. `n._type` is the node's own type, the
last of `labels(n)`. (Before 2026-12-15 `n._type` was null when `n` was
matched with a label, and so were `r._type`, `r._src`, `r._dst` for a typed
relationship.) The names cannot be written (`OG_RESERVED_PROPERTY`).
A `WITH` column keeps the type of an integer, text or boolean property,
literal or `count` it was projected from, so arithmetic and `ORDER BY` on it
need no per-value dispatch: `WITH n.p_id AS x RETURN sum(x * 2)` on 20,000
nodes takes 6 ms (14 ms with dispatch). A float column is not carried this way
(its JSON may be the string "NaN"). Arithmetic and `sum` over values typed
at run time go through `og__arith` and the `og__sum` aggregate, which read each
value's jsonb once (D44): `UNWIND $xs AS v RETURN v * 2` on 100,000 values
takes about 170 ms (190 ms with the per-value CASE it replaced), `RETURN
sum(v + 1)` 50 ms (74 ms), `sum(v)` of floats 51 ms (82 ms). A float result
becomes JSON through `og__float_json`. A database whose SQL predates these
helpers gets the CASE forms (same answers, slower) until it is migrated.

### Functions

| Group | Functions |
|---|---|
| aggregate | `count` (incl. `DISTINCT` and `count(*)`), `sum`, `avg`, `min`, `max`, `collect`, `stdev` |
| graph | `id`, `labels`, `type`, `nodes`, `relationships`, `length`, `size` |
| list | `head`, `last`, `range(start, end[, step])` |
| string | `toUpper`, `toLower`, `trim`, `substring`, `replace`, `split` |
| numeric | `abs`, `ceil`, `floor`, `round`, `sqrt`, `sign`, `rand` |
| conversion | `toString`, `toInteger`, `toFloat` |
| temporal | `timestamp`, `datetime` |
| other | `coalesce`, `keys`, `exists` |
| **vector** | `vector.similarity(a, b)`, `vector.distance(a, b)`, `vector.l2(a, b)`, `genai.vector.encode(text, provider, config)` |

`abs`, `ceil`, `floor`, `round`, `sqrt` and `sign` take a number or null; a
string (also a numeric one), a boolean, a list, a map or a node is a Cypher type
error, SQLSTATE 22000 `Cypher type error: cannot apply abs() to string`, as in
Neo4j. `sign` is an integer, -1, 0 or 1. `toInteger` takes a number, a string
(null when it is no number) or a boolean (1 or 0); `toFloat` a number or a
string (null when it is no number, or past the float range: `toFloat('1e400')`
is null); anything else is the same type error. The same on both paths (before
2026-12-16 the write path read a numeric string as a number — `abs('-3')` was
3.0 — and gave null for the rest, while the read path gave null, a PostgreSQL
error, or for `toFloat('1e400')` a float overflow error; `sign` did not exist).

`vector.similarity` compiles to `1 - (a <=> b)` on a pgvector column, so it uses
the HNSW index when the query is shaped for it.

### Parameters

```sql
SELECT og_cypher('kb',
  $$ MATCH (p:Person) WHERE p.age > $min AND p.city = $city RETURN p.name $$,
  '{"min": 30, "city": "Seoul"}');
```

A parameter is cast to the declared type of the column it is compared against,
so the index stays usable. `n.k IN $list` against a declared column (or
`id(n) IN $ids`) reads the list once per execution as a sub-select of the
elements of the column's kind, which the planner joins to (a hash of the list,
or the column's index): 300 ids on 20,000 nodes take about 2 ms, as the same
list written literally does (before 2026-12-14 it was a containment test per
row: 62–70 ms, and 730 ms in a generic plan). The answer is the one
containment gave: only elements of the column's kind match, null elements
match nothing, a scalar parameter is a list of one, a string holding JSON is
parsed, and a missing, null or map parameter matches nothing. A property with
no declared column (an unlabelled node) is joined to the list by JSON value the
same way. (So `{"v": "7"}` still matches a bigint 7 — the one
place a declared column does not apply Cypher's `7 <> '7'`; against a property
without a column the parameter's JSON value is compared.) A parameter can never change the structure of a
query, which makes injection structurally impossible rather than filtered.

The same holds for a key of a map parameter — the usual batch shape:

```sql
SELECT og_cypher('kb',
  $$ UNWIND $rows AS r MATCH (p:Person {id: r.id}) SET p.score = r.score $$,
  '{"rows": [{"id": 1, "score": 0.9}, {"id": 2, "score": 0.4}]}');
```

`r.id` is read at the type of `p.id`. (Before 2026-12-08 it was read as text,
and a bigint property failed with `operator does not exist: bigint = text`.)

A list parameter is used as jsonb as it is: since 2026-12-10 it is no longer
printed to text and parsed again for the `UNWIND` and for each key filter, which
on a 60,000-row batch was 100–200 ms of planning per statement. A null or
missing parameter unwinds to no rows; a string holding a JSON list is still
parsed; a number or a map is refused ("cannot extract elements from a
scalar/object") — all as before.

---

## The Neo4j surface

Cypher written for Neo4j does not stop at the query language. Applications
create indexes by name and then query them by that name, call `db.*`
procedures, and reach for a few APOC helpers. All of that is here, **under the
original names**, so an application moves by changing its URI.

### Clauses

| Construct | Notes |
|---|---|
| `WITH` | the query horizon: aggregation, then `WHERE` on the grouped rows, then the next segment. `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT` all apply. A node that crossed it (or arrived by `UNWIND`/`YIELD` as a map with `_id`) can be matched again — `WITH p MATCH (p)-[:K]->(m)`, `WITH p MATCH (p:Q) WHERE p.x = 1` — by one index lookup of its id, in this graph only and visible to the role; an `_id` of another graph or of a hidden node matches nothing. Under `OPTIONAL MATCH` such a node stays bound when the clause does not match |
| `CALL … YIELD …` | the procedures below; yielded columns bind like anything else |
| `[x IN xs WHERE p \| e]` | list comprehension, both halves optional |
| `[(a)-[:R]->(m) WHERE p \| e]` | pattern comprehension; variable-length patterns included |
| `any` / `all` / `none` / `single` `(x IN xs WHERE p)` | list predicates |
| multi-label patterns `(a:A:B)` | labels on one inheritance chain: the most specific decides. Labels on different chains: a node has them all when its type is under each (a type with several parents), in a pattern, in `WHERE a:A:B` and in `RETURN a:A:B` alike (before 2026-12-16 the pattern and the predicate matched nothing). `CREATE (:A:B)` / `MERGE (:A:B …)` of such labels create a node of the one widest type under all of them — the type `MATCH (n:A:B)` reads; with several such types the error names them, with none it says so (before 2026-12-16 both were refused). See "Differences" |
| `CREATE`/`DROP INDEX`, `CREATE`/`DROP CONSTRAINT` | see below |

### Procedures

| Procedure | Reaches |
|---|---|
| `db.index.vector.queryNodes(name, k, vector)` | `og_vector_search` |
| `db.index.fulltext.queryNodes(name, query)` | PostgreSQL full-text search — **not equivalent**, see below |
| `apoc.neighbors.tohop(node, relFilter, hops)` | the variable-length walk (`og_vlp`) |
| `apoc.meta.schema({sample: n})` | the type catalog, in APOC's shape — `og_apoc_meta_schema` |
| `db.labels()`, `db.relationshipTypes()`, `db.propertyKeys()` | the type catalog |
| `dbms.components()` | version reporting |
| `db.awaitIndex`, `db.awaitIndexes`, `db.clearQueryCaches` | accepted, do nothing — indexes here are built synchronously |

The registry is closed: any other procedure is refused **by name**. An
application calling something unsupported is told so rather than handed an empty
result it cannot tell from "no matches".

`apoc.meta.schema` is the one that most Neo4j tooling reaches for first, because
Neo4j has no declared schema to read and APOC has to *sample* the store to guess
one. Here the schema is declared, so mostly nothing is sampled: `count` is a
count rather than an estimate, property types are the ones the catalog holds,
and relationship direction comes from the declared roles instead of from
whichever direction the sample happened to contain.

The exception is a relationship type created the Neo4j way — by writing
`(a)-[:LINKS]->(b)` without declaring it. That type has no roles, so its
endpoints are read from its edges, bounded by `sample` (default 1000). Those
pairs are APOC's kind of answer and carry APOC's caveat: they describe what the
sample contained, not a constraint the database will enforce.

### `genai.vector.encode`

Vector search takes a vector; a question is a string. `genai.vector.encode` is
Neo4j's answer to that gap and this is the same function under the same name, so
the resolution is one statement:

```cypher
CALL db.index.vector.queryNodes('room_name', 3, genai.vector.encode($text))
YIELD node, score RETURN node.name, score
```

Which matters more than it looks: a client with only Cypher — an MCP server, a
BI tool, a driver — has no way to produce an embedding, so keeping the step
inside the query is what keeps semantic search reachable from one at all. It
also means the stored vectors and the query vector come from the same
configuration by construction, rather than by two codebases agreeing.

It is **off by default**, because it makes a PostgreSQL backend block on an
external HTTP server:

```sql
SELECT og_set_setting('genai.enabled',    'on');
SELECT og_set_setting('genai.endpoint',   'http://localhost:11434/api/embed');
SELECT og_set_setting('genai.provider',   'ollama');   -- or OpenAI-compatible
SELECT og_set_setting('genai.model',      'qwen3-embedding:latest');
SELECT og_set_setting('genai.dimensions', '1024');     -- truncate, then re-normalise
SELECT og_set_setting('genai.token',      '…');        -- optional bearer token
SELECT og_set_setting('genai.timeout_ms', '5000');
```

**The endpoint is configuration, never an argument** — the one place this
deliberately departs from Neo4j, which lets the call name its own. Here a caller
who can write Cypher cannot make the server fetch a URL of their choosing:
query rights are not fetch rights.

`dimensions` truncates and re-normalises. That is sound for a Matryoshka-trained
model, whose prefix is a valid smaller embedding, and it is necessary for one
wider than 2000 dimensions because that is where pgvector's HNSW index stops.

### `EXPLAIN` and `PROFILE`

Both prefixes are accepted. The query is parsed and classified but **not run**,
and the result is empty with the summary's `type` set to `r` or `w`. That field
is how driver-side tooling tells a read from a write before executing it — the
Neo4j MCP server gates both of its query tools on it — so it is answered from
the parser rather than from a keyword scan.

No plan is returned. Neo4j's `EXPLAIN` describes its own operators, and inventing
an equivalent for a query that becomes ordinary SQL would be fiction; use
`og_cypher_sql()` for the statement and `EXPLAIN` it as SQL, or
`og_cypher_explain()` for both at once. `PROFILE` is treated as `EXPLAIN` for
the same reason.

An index name must be a literal string — it is resolved when the query is
compiled, so a parameter cannot name one.

### Index and constraint DDL

`CREATE INDEX`, `CREATE TEXT|RANGE|POINT INDEX`, `CREATE VECTOR INDEX`,
`CREATE FULLTEXT INDEX`, `CREATE CONSTRAINT … REQUIRE … IS UNIQUE | IS NOT NULL
| IS NODE KEY` (and Neo4j 4's `ASSERT`), with `IF NOT EXISTS`; `DROP INDEX` /
`DROP CONSTRAINT` with `IF EXISTS`.

The name is recorded in `og_catalog.compat_index` and is what
`db.index.*.queryNodes` resolves. A property that has not been declared is
declared on the way — including moving values already written under it into the
new column, because "write first, index later" is the ordinary order.

`DROP INDEX` forgets the name; it does not drop the property or its data.

---

## Equality and foreign sources

`=` and `<>` are three-valued, as in Cypher: `null = null` is null, so
`WHERE a.k = b.k` does not pair two nodes that both lack `k`. They compile to
SQL `=` / `<>`, which a foreign source receives as a join or filter it can use
(Databricks, 1B rows: a one-hop `WHERE` join went from 51.6 s to 1.4 s).

`UNWIND $rows AS r MATCH (n:T {k: r.k})` (or `WHERE n.k = r.k`) against a
typed column also adds `n.k = ANY(<every r.k>)` as a constant array, so a
source that only takes constant conditions gets the whole list at once instead
of sending its table back (same source: 66.8 s → about 1.7 s).

## Row-level security and row caps

A query reads ordinary tables as the calling role, so PostgreSQL row-level
security applies to it. `og_enable_rls(graph, type, expr)` puts a policy on a
type (and its subtypes); `og_disable_rls(graph, type)` takes it off.

A node the role cannot see is gone from every place a query could meet it:

- a labelled pattern (`(n:Person)`) reads the type's table, so it is not there;
- an unlabelled pattern reads every type's table too, and every node a
  variable-length hop passes through is checked against its type's table, so a
  path through a hidden node is dropped, not returned with that node's
  properties null. A variable-length hop is walked by `og__trails` (paths) or
  `og__reach` (reachability), which check each level's new nodes in one query
  per RLS type, as the calling role; a role that bypasses the policies (a
  superuser) pays no check. Having checked a node, the walker reads its
  adjacency as the owner of `og_adj`, so `og_adj`'s policy does not check the
  same node again per segment;
- a virtual relationship joins two labelled ends, so the same holds;
- a node matched again after `WITH` (or from an `_id` in `UNWIND`) is looked
  up in this graph's nodes and checked the same way, so a role needs rights on
  this graph only (before 2026-12-14 it could fail with "permission denied"
  on another graph's table). A node that a pattern of the same statement
  bound and `WITH` carried (`MATCH (p:P) WITH p MATCH (p)-[:K]->(m)`) is not
  looked up again: the role was shown it by the same policies in the same
  statement, so its `_id` is used as it is. An `_id` from a parameter, an
  `UNWIND`ed list or a procedure is always looked up;
- `OPTIONAL MATCH` gives one null row only when nothing visible matches, so a
  node with 2 visible and 3 hidden neighbours gives 2 rows and one with only
  hidden neighbours gives 1 — the answers of the graph without those nodes
  (before 2026-12-10 each hidden neighbour added a row with the end null);
- the shared registries (`og_node`, `og_edge`, `og_adj`, `og_role_player`)
  hide that node's rows, and the edges and adjacency segments that touch it,
  from a direct `SELECT` too.

Graphs with no RLS compile and read exactly as before. With RLS on, on 20,000
nodes / 60,000 edges with 10% hidden, the walk of `*` (1..8 hops, 5,228
trails for a reader) takes about 20 ms against 45 ms for the recursive CTE
it replaced (2026-12-09). The end nodes' properties are read through
`og__node_prop` / `og__node_json` (see unlabelled nodes above): end to end
the reader's `*` query went from about 250 ms to 70 ms on 2026-12-10. RLS
switched on or off with plain `ALTER TABLE … ROW LEVEL SECURITY` is noticed too
(an event trigger), so a plan compiled before the change is not reused.

`og.max_rows` caps what `og_cypher`, `og_cypher_json` and `og_typeql` return.
An agent role sets it (`og_create_role(name, '{"max_rows": 1000}')`, then
`og_apply_role(name)`), or set it directly. A read query is cut in SQL, so a
large result is never built; a write runs in full and only what it returns is
cut. A NOTICE says when anything was cut. Unset, `0` or empty means no cap.

---

## Not supported in this release

| Construct | What happens | Alternative |
|---|---|---|
| `FOREACH` | rejected at parse time | `UNWIND` + write clause |
| `CALL { … }` subqueries | rejected at parse time | `WITH` chains, or SQL around `og_cypher()` |
| `SET a:Label` adding a *new* label | rejected with the reason | a node's type is part of its identifier here. To rename a class write `REMOVE n:Old SET n:New`; to move a node between types, create it under the target type. When a type is under both the node's type and the label, the message names it and suggests creating the node with both labels |
| `shortestPath`, `SHORTEST k` | not implemented | `og_vlp()` ordered by depth |
| `range()` | unknown function | pass the list as a parameter, or `UNWIND` a literal list |
| user-defined procedures | no mechanism | the `og_*` SQL function surface |

Check the current state programmatically:

```sql
SELECT og_cypher_check('MATCH (a) WITH a RETURN a');
-- {"ok": true, "clauses": 3, "write": false}
SELECT og_explain_error('kb', 'MATCH (a) RETURN nosuchfunction(a)');
-- {"ok": false, "code": "UNSUPPORTED_SYNTAX", "message": "unknown function …"}
```

---

## Known differences

Two behaviours match Neo4j's *shape* but not its *result*. Both are listed here
rather than counted as equivalences.

**Full-text search is weaker.** `db.index.fulltext.queryNodes` runs PostgreSQL
full-text search with the `simple` dictionary — no stemming, no CJK
segmentation. Recall differs from Neo4j's Lucene index, most visibly for Korean,
and a hybrid ranking that fuses full-text with vector scores will weight the
full-text component differently as a result.

**Renaming a class renames the type.** `REMOVE n:Old SET n:New` is recognised
across the two clauses and applied to the catalog once, for every instance, in
constant time — not per node. The effect matches Neo4j; the cost and the
granularity do not. It applies only when `Old` is a real type and `New` is free;
anything else is a genuine retype and is refused.

`REMOVE n:L` on its own changes no node. Of a label the node does not carry it
is a no-op, as in Neo4j (before 2026-12-15 it failed with "cannot add label");
of the node's own type or a supertype it is a no-op too, since the type is part
of the node's id — `labels(n)` after it still lists the label.

---

## Differences from Neo4j worth knowing

**Labels are types, and types are hierarchical.** `MATCH (v:Vehicle)` returns
`Car` and `EV` instances without anyone attaching a second label. In Neo4j the
equivalent requires either multi-labelling every node or a `UNION`.

**Relationships have roles.** A relation type declares named participant slots
with type constraints, and the database enforces them:

```
ERROR:  role 'owner' of relation 'OWNS' requires a 'Person', got 'EV'
```

**Properties have declared types.** Undeclared properties still work — they land
in a `jsonb` extension column — but they do not get a typed column, an index, or
a statistics entry. The type system is optional, and you pay for what you skip.

**Errors carry corrections.** An unknown label reports the nearest valid names by
edit distance, which is what lets an agent fix itself in one retry:

```
ERROR:  unknown label 'Persn' in graph 'social'. did you mean: Person
```

**Results are `jsonb`, not an opaque type.** Any PostgreSQL driver reads them
without a special library, and any SQL query can join against them.

**Two ways in, one query path.** Cypher arrives over the PostgreSQL wire
protocol (spec 003, FR-024) or over **Bolt**, through the gateway beside the
database (spec 011, `bolt/`). A Neo4j driver connects to the gateway and the
application above it does not change — same sessions, same transactions, same
`Node` and `Relationship` objects. Both paths call the same `og_cypher()`, so
neither has semantics the other lacks: what fails here fails there, identically.

`tests/neo4j-movies/` runs the official Movie Graph sample — its dataset and all
24 guide queries — over **both** paths and compares every result against a Neo4j
instance holding the same data.
