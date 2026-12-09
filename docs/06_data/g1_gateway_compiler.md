# G1 — compiling Cypher in the Bolt gateway: catalog interface and first step

Status: design note, 2026-12-09 (plan item D14). Storage stays v1. Measurements
and the edge-row prototype are in `experiments/edge-row/README.md`.

G1 means the gateway parses and compiles Cypher itself and sends PostgreSQL one
statement per Bolt RUN. Two things stand between today's code and that:

1. `engine/src/cypher/compile.rs` asks the database questions while it compiles.
   A compiler outside the database needs those answers through an interface,
   the **Catalog** below.
2. The front end (lexer, AST, parser) lives inside the pgrx crate. It has to
   become a plain crate that both the engine and the gateway link.

## 1. What the compiler asks the database

`compile.rs` has 27 call sites that reach the database or engine state, through
17 distinct callees. Only 3 of them are direct SPI calls in compile.rs. The
other 24 go through `catalog::types`, `catalog::labeling`, `cypher::views`,
`temporal`, `fabric` and `compat::procs`. (Line numbers are on `fb4bc9b`.)

| group | callee (defined in) | compile.rs sites | reads | kind |
|---|---|---|---|---|
| graph / type resolution | `types::graph_id` (catalog/types.rs:177) | 166 (also via UNION, 759) | `og_catalog.graph` | lookup |
| | `types::resolve_label_set` (types.rs:217) | 1134 | `type`, `type_label`; on a miss `nearest_type_names` | lookup; emits a NOTICE for a near-miss label |
| | `types::try_type_id` (types.rs:186) | 1259, 1411, 1599, 1622 | `og_catalog.type` | lookup |
| | `types::try_type_name` (types.rs:81) | 1288 | `og_catalog.type` | lookup |
| hierarchy | `labeling::og_is_subtype` | 1193, 1319 | `type_label` (nested set) | lookup |
| | `labeling::og_subtypes` | 1412 | `type_label` | lookup |
| properties / storage | `views::view_properties` (cypher/views.rs:47) | 1673, 1699, 1797, 1821 | `type_label` + `og_catalog.property` | lookup, not memoised (one query per property reference) |
| | `types::storage_table` (types.rs:1120) | 1440 | `og_catalog.type` | lookup |
| | **`views::ensure_view`** (views.rs:113) | 1206, 1605, 1627 (and procs.rs:272) | `pg_class`; on a miss reads property/type/temporal/`pg_attribute` | **side effect**: `CREATE OR REPLACE VIEW og_data.v_<tid>` / `ve_<tid>` + `GRANT SELECT` per grantee |
| temporal | `temporal::temporal_tables` (temporal/mod.rs:53) | 1385, 1444 | `type`, `og_catalog.temporal`, supertypes | lookup (N+1 queries) |
| | `temporal::is_temporal` (temporal/mod.rs:41) | 1441 | `og_catalog.temporal` + supertypes | lookup |
| | `temporal::edge_relation` (temporal/mod.rs:234) | 1563 | `storage_table` | lookup (the instant is read at run time, not compile time) |
| fabric | `fabric::virtual_rel` (fabric/mod.rs:913) | 1260 | `og_catalog.virtual_rel` | lookup |
| security | inline SPI, `rls_node_tables` | 189 | `og_catalog.type` ⋈ `pg_class.relrowsecurity` | lookup |
| statistics | inline SPI, `prefer_reachability` | 46 | `pg_class.reltuples` of `og_node`, `og_edge` | lookup |
| feature detection | inline SPI, `compile_unwind` | 281 | `to_regprocedure('og__param_list(jsonb,text)')` | lookup |
| procedures | `compat::procs::plan` (compat/procs.rs:80) | 868 | `og_catalog.compat_index` (vector / fulltext procedures) | lookup; fulltext also calls `ensure_view` |

The front-end entry (`cypher/mod.rs`) adds one more: `schema_epoch()`
(`schema_version_seq.last_value`), the cache key.

### Cacheable by schema epoch?

- **Yes** — everything in the type, hierarchy, property, storage, temporal and
  fabric rows. Each of these changes only through a function that calls
  `bump_schema_version`. A gateway can load them once per
  `(database, schema epoch)` and invalidate the cache when the epoch moves.
  This is the bulk of the interface, about 13 functions.
- **No, or not reliably:**
  - statistics (`reltuples`). It changes with ANALYZE and only chooses between
    `og_reach` and `og_vlp`, so the gateway can refresh it on a timer.
  - feature detection (`og__param_list`). It changes with a migration, not
    with the epoch. Read it once per connection.
  - the RLS flag. `og_enable_rls` bumps the epoch, but a hand-written
    `ALTER TABLE … ENABLE ROW LEVEL SECURITY` does not.
  - `compat_index` lookups. I found no epoch bump on the compat index DDL path.
    Not verified either way.
- **Side effect** — `ensure_view` only. The SQL text does not depend on it: the
  name is always `og_data.v_<tid>` / `ve_<tid>`. Only execution depends on the
  view existing. A gateway compiler can therefore emit the name and leave
  creation to the database: run `og__ensure_view(tid, is_edge)` when a
  statement fails with `undefined_table`, or pre-create the views at
  schema-change time. The `CREATED_VIEW` / no-cache-on-rollback logic in
  `compile_cached` exists only because of this side effect.

The Catalog trait therefore needs about 10 pure methods: graph id, type by
name/id, label-set resolution, subtypes/is_subtype, view properties
(name → column, type), storage table, temporal info, virtual relation, RLS
tables, compat index. It also needs 2 runtime probes (`reltuples`,
`has og__param_list`) and one "make sure this view exists" hook. That list is
the G1 work breakdown. A one-shot `og_catalog_snapshot(graph) → jsonb` SQL
function that returns all of the pure part per epoch would let the gateway
fill its cache in one round trip.

## 2. Moving the front end into its own crate (not done today)

Today the other tracks are editing `parser.rs`, so the files stay where they
are. The move is mechanical:

- `lexer.rs`: no dependency on the crate or on pgrx.
- `ast.rs`: no `use` at all. No inherent `impl` on AST types exists outside
  `ast.rs` (only `impl Expr` at ast.rs:228), so the orphan rule does not get in
  the way.
- `parser.rs`: `use super::ast::*` and `use super::lexer::…` (lines 6–7), and
  `super::MAX_VAR_LENGTH` at lines 778 and 783 plus `super::super::MAX_VAR_LENGTH`
  in a test at 1319. The constant lives in `cypher/mod.rs:24`. No pgrx: errors
  are `Result<_, String>`. Its 7 tests and the lexer's 4 are plain `#[test]`.
- Users elsewhere: `cypher/mod.rs` (parse at 79, 188, 1012, 1033),
  `cypher/compile.rs`, `cypher/eval.rs`, `compat/ddl.rs` (`crate::cypher::ast`),
  `agent/mod.rs:263,341` and `security/action.rs:56,64`
  (`crate::cypher::parser::parse`).

Recipe: create `cypher-front/` (lexer, ast, parser, `MAX_VAR_LENGTH` at its
root). In `cypher/mod.rs` write `pub use cypher_front::{ast, lexer, parser,
MAX_VAR_LENGTH};`. Every `super::ast` / `crate::cypher::parser` path then keeps
resolving, and nothing outside `cypher/mod.rs` and `parser.rs` changes. Two
pure functions the gateway also needs belong in the same crate:

- `is_write` (`cypher/mod.rs:55`)
- the column logic of `og_cypher_columns` (`mod.rs:1029`)

`fabric::sqlish::is_statement` (fabric/sqlish.rs:347, a keyword check) is the
third: the gateway must route fabric statements to the engine untouched.

## 3. Step taken today: one call per Bolt RUN

`og_cypher_run(graph, query, params) RETURNS SETOF jsonb` is new, in
`engine/src/interop/mod.rs`. Its first row is a header:

```json
{"ok": true, "write": false, "columns": ["a.name"], "stats": null}
```

The rows of `og_cypher` follow unchanged. A parse error returns
`{"ok": false, "error": …}` as the only row. The function calls
`og_cypher_check`, `og_cypher_columns`, `og_cypher` and `og_cypher_stats`
through SPI, so verdicts, row cap, audit, errors and counters are theirs.

The gateway checks for the function once per connection, right after HELLO and
outside any transaction. If it is present, the gateway prepares
`SELECT og_cypher_run($1,$2,$3::jsonb)::text` and uses it for every RUN,
EXPLAIN excepted. It uses the counters from the header in the PULL summary. If
the function is missing (a database created before this `.so`), or with
`OG_BOLT_SINGLE_CALL=0`, the gateway uses the old four calls.

Round trips per RUN. The counts come from the server log
(`log_min_duration_statement = 0`, which logs every parse, bind and execute).
The `postgres` crate prepares every text query (Parse/Describe/Sync, then
waits), then executes it (Bind/Execute/Sync, then waits).

| | before (four calls) | after (`og_cypher_run`) |
|---|---|---|
| read RUN | 3 calls × 2 = **6** | **1** |
| auto-commit write RUN | 4 calls × 2 = **8** | **1** |
| per connection, once | 0 | 3: the probe (2) and the prepare (1) |

Time per RUN for the same key lookup on the `std` dataset (20,000 nodes):

- read: `MATCH (a:P {p_id: 7}) RETURN a.name`
- write: `MATCH (a:P {p_id: 7}) SET a.name = 'n7'`

Each figure is the median of 1,000 runs after a warm-up, on one connection;
cells give three runs as a / b / c. Gateways ran on 127.0.0.1, the before and
after gateways alternated three times, and load average was 5.8–7.6 on 8
cores. Script: `experiments/edge-row/roundtrips.py`; raw data:
`experiments/edge-row/runs/roundtrips.jsonl`.

| ms per RUN | read | write |
|---|---|---|
| compiled SQL sent directly (psql) | 0.24 / 0.25 / 0.21 | — |
| `og_cypher` (psql, 1 statement) | 0.48 / 0.54 / 0.46 | 2.52 / 1.56 / 1.62 |
| the gateway's four calls (psql, sum of 3–4 statements) | 0.87 / 0.92 / 0.76 | 3.31 / 2.16 / 2.23 |
| `og_cypher_run` (psql, 1 statement) | 0.62 / 0.70 / 0.59 | 2.82 / 1.73 / 1.83 |
| **Bolt RUN+PULL, before** (four calls) | **1.98 / 1.95 / 1.36** | **5.49 / 3.91 / 3.63** |
| **Bolt RUN+PULL, after** (`og_cypher_run`) | **1.35 / 0.76 / 0.86** | **3.22 / 2.44 / 2.60** |

What the table shows:

- For a key lookup, the per-call overhead of `og_cypher` over its own compiled
  SQL is about 0.25 ms: parse, cache lookup, schema-epoch lookup and the audit
  INSERT.
- The four separate calls add about 0.35 ms on top of `og_cypher` over psql,
  where each call is one round trip.
- Through the gateway each call costs two round trips. The single call takes a
  Bolt read from about 1.4–2.0 ms to 0.8–1.4 ms (−35 to −55 %) and a write from
  3.6–5.5 ms to 2.4–3.2 ms (−30 to −40 %).
- What is left over the compiled SQL is about 0.35 ms of in-engine work
  (`og_cypher_run` is +0.13 ms over `og_cypher` because it parses the query
  three times through SPI) plus the gateway itself. Only compiling in the
  gateway removes that.

Checked with the official Neo4j Python driver (6.4.1), each in both modes
(`OG_BOLT_SINGLE_CALL` unset and `=0`):

- `tests/bolt-context/run.py`: all checks pass.
- `tests/neo4j-movies/run.py --no-neo4j`: all 24 queries plus the driver
  checks pass (hydration, field order, parameters, failure plus RESET,
  commit/rollback, 8 concurrent sessions).
- A gateway against a database without `og_cypher_run` falls back to the four
  calls. The server log confirms this, and the answers are the same.

What remains for G1:

- parse once rather than three times inside the engine (needs `mod.rs`)
- the front-end crate
- the Catalog cache
- compile in the gateway and send the compiled SQL with parameters, using the
  883 generated statements as the regression oracle.
