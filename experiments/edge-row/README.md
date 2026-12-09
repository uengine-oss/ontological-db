# Edge-row prototype measured against the real v1 engine (D14)

The storage review proposed storing one row per relationship, read through two
covering indexes ("관계 1행 + 커버링 인덱스"). It backed the proposal with
numbers from a stand-alone simulation, in which PL/pgSQL imitated v1's segment
write path. This directory replaces that simulation:

- the v1 side is the real engine (`og_cypher`, the SQL it compiles to,
  `og_create_edge` / `og_create_node`);
- the prototype side is the proposed layout, filled from the same graph the
  engine wrote.

Part B, the first G1 step, is summarised in §B. The design note is in
[`docs/06_data/g1_gateway_compiler.md`](../../docs/06_data/g1_gateway_compiler.md).

## Files

| file | what |
|---|---|
| `schema.sql` | the layout, in schema `er`. The edge table is `er.edge(id, type, src, dst, __ext jsonb)` with `edge_out (src, type) INCLUDE (dst, id)` and `edge_in (dst, type) INCLUDE (src, id)`. It also defines `er.reach()` (PL/pgSQL BFS with a visited set; same contract as `og_reach`), `er.reach_sql()` (recursive CTE, `og_reach_sql` shape) and `er.trails()` (edge-unique walks with the path, `og_vlp` shape). |
| `mirror.sql` | copies a graph the engine wrote into `er`, keeping ids (`er.n_<tid>` per node type with the v1 table's columns and indexes, all relationships into `er.edge`). It then checks counts and that every v1 adjacency entry is an edge row. |
| `gen_v1_bulk.sql` | loads a random graph straight into the v1 storage tables. Catalog objects are made by the engine's own functions; `og_adj` is packed as `og_reorganize` leaves it; `og_id_alloc` is advanced. `og_check_integrity()` must come back empty, and it did (0 findings). |
| `load_std_cypher.py` | builds the 12-08 standard dataset **through `og_cypher`** (`UNWIND … CREATE`). |
| `bench.py` | reads and writes, answers checked first (see Method). |
| `rls_demo.sql` | node-type policy plus edge-level policy on the prototype, walked as the calling role. |
| `roundtrips.py` | Part B: the per-RUN cost through psql and through the real Bolt gateway (minimal Bolt 4.4 client). |
| `summarize.py` | builds `results.json` and the tables below from `runs/`. |
| `runs/` | raw output of every run: each timing, the SQL of every form, load. |

To re-run everything:

```bash
W=/path/to/.cache/d-work/<name> experiments/edge-row/run.sh setup reads writes sizes
python3 summarize.py
```

`setup` builds both datasets, takes about 3 minutes, and drops `dense`, `std`
and `wr` first. `reads` takes about 5 minutes; `writes` about 20 minutes
(v1 is slow); `sizes` about 4 minutes. The same script is
`.cache/d-work/g1/bench/run_edge_row.sh`.

## Datasets

| label | graph | how it was built |
|---|---|---|
| `dense` | 50,000 nodes `P`, 999,784 edges `K` (uniform random, out-degree 20, seed 0.42): the review's shape | `gen_v1_bulk.sql`, direct SQL into the v1 tables, 30 s; `og_check_integrity()` 0 findings |
| `std` | 20,000 nodes `P` (`p_id` 1..20000), 60,000 edges (3 out per node, seed 42): the 12-08 standard dataset | `load_std_cypher.py`, through `og_cypher` UNWIND: nodes 20.6 s, edges 100.9 s (E17, as reported), integrity 0 findings |
| `wr` | copy of `std` (`CREATE DATABASE … TEMPLATE std`) | write experiments only |

Both layouts live in the same database, so they share one server, one buffer
cache and one graph. Each graph has a single node type and a single relation
type. That suits the prototype: v1's per-type tables and its `etype` column in
`og_adj` add nothing here.

## Method

- **Answers first.** For every read, every form must return the same sorted
  multiset of rows as `og_cypher` before anything is timed. For reachability,
  the reachable node *sets* are compared as well as the counts. `bench.py`
  exits rather than time a wrong answer.
- **Timing.** psql `\timing` on one connection: the statement goes out and the
  whole result comes back (output discarded). Each form runs once to warm up
  and then 5 times. The forms are interleaved round by round, so load falls on
  them equally. The median is reported. Load average is recorded per query.
- **Read forms.**
  - `v1 og_cypher`: `SELECT * FROM og_cypher('g', …)`.
  - `v1 SQL`: the text `og_cypher_sql()` returns, sent directly.
  - `v1 SQL seqscan off`: the same text with `enable_seqscan = off` (see the
    3-hop finding below).
  - `edge-row SQL`: what a compiler would emit for the layout, written in the
    same shape v1 emits. It is one statement with the same `jsonb_build_object`
    row, the same edge-uniqueness predicates and the walk function joined
    `LATERAL`.
  - `edge-row CTE`: reachability as a recursive CTE instead of the BFS.
- **Queries** (start node `p_id = 7`, labelled endpoints so that both sides read
  typed node tables; an unlabelled endpoint makes v1 call `og_node_json()` per
  row, which is the compiler's cost, not the layout's):
  - *k*-hop: `MATCH (a:P {p_id: 7})-[:K]->(:P)…-[:K]->(c:P) RETURN c.p_id`
  - reach *k*: `MATCH (a:P {p_id: 7})-[:K*1..k]->(b:P) RETURN count(DISTINCT b.p_id) AS n`.
    v1 compiles this to `og_reach` (Rust BFS) or `og_vlp`, depending on its
    walk estimate; the column says which.
  - trail *k*: `MATCH p=(a:P {p_id: 7})-[:K*k..k]->(b:P) RETURN p, b.p_id`
    (the path is returned)
- **Writes** (20,000 rows each, 5 reps, v1 and prototype alternating, a fresh
  hub node per rep):
  - *row by row* is a server-side PL/pgSQL loop, one call or INSERT per row, in
    one transaction.
  - *one statement* is `SELECT og_create_edge(…) FROM set` on the v1 side and
    `INSERT … SELECT` on the prototype side.
  - The v1 path is `og_create_edge` / `og_create_node`. This is the fastest
    supported real path: it skips Cypher parse and compile, and it pays 2
    endpoint lookups that the Cypher path skips. The Cypher route
    (`UNWIND $keys … MATCH … CREATE`) is timed once for comparison.
  - Size is the growth of `pg_total_relation_size` over every relation the
    write touches (heap, indexes, TOAST), measured right after the commit,
    after a CHECKPOINT and before any vacuum.
    - v1 relations: `og_node`, `og_edge`, `og_adj`, `og_id_alloc`, `n_<tid>`, `e_<tid>`
    - prototype relations: `er.edge`, `er.n_<tid>`
- **Machine.** AMD EPYC 7B12, 8 vCPU, 31 GB, local disk. PostgreSQL 16.15 is
  the workspace's private copy: `shared_buffers = 512MB`, `fsync = off`,
  `wal_level = minimal`, `max_wal_size = 4GB`, `jit = on` (default),
  `work_mem = 4MB` (default). Engine: `work/g1` release build (full LTO), same
  engine commit as `base` (`fb4bc9b`) for read run 1 and write run 1. Read run 2, write run 2 and the size runs used the Part B build: the same engine plus `og_cypher_run`, which none of these queries call. Three other agents were
  compiling during the runs; the load is given with each table.

## A. Results

Two full read runs, 5 measured repetitions each. Cells give the run-1 median /
run-2 median in ms; psql round trip including planning.

- Run 1: load average 8–16 on 8 cores, other agents compiling.
- Run 2: load average 6.5–8.1, the calmest the machine got today.

Raw runs: `runs/*-reads-*.json`.

### Reads, `dense` (50,000 nodes, 999,784 edges, degree 20)

| query | rows | v1 `og_cypher` | v1 compiled SQL | edge-row SQL | edge-row CTE | v1 walk | review: v1 / edge-row |
|---|---|---|---|---|---|---|---|
| 1-hop | 20 | 2.55 / 1.33 | 1.47 / 0.63 | 0.82 / 0.64 | | | 0.163 / 0.107 |
| 2-hop | 400 | 12.85 / 6.77 | 11.73 / 6.56 | 7.38 / 4.53 | | | 0.494 / 0.452 |
| 3-hop | 7,995 | 746.7 / 206.5 | 662.0 / 212.0 | **119.9 / 35.9** | | | 4.26 / 3.91 |
| reach ≤4 | 1 (count) | 526.6 / 204.7 | 547.7 / 162.3 | 445.6 / 191.5 | 917.6 / 393.1 | `og_reach` | — / 84 (BFS), 117 (CTE) |
| reach ≤6 | 1 | 358.6 / 235.9 | 308.2 / 243.2 | 737.4 / 731.4 | 1,961 / 1,996 | `og_reach` | — / 557, 1,491 |
| reach ≤8 | 1 | 439.4 / 247.1 | 495.7 / 269.9 | 1,485 / 818.5 | 5,014 / 4,060 | `og_reach` | — / 495, 2,981 |
| trail 3 | 7,995 | 134.4 / 106.2 | 79.3 / 90.7 | 87.4 / 96.4 | | `og_vlp` | |
| trail 4 | 159,873 | 2,182 / 2,625 | 1,473 / 3,067 | 1,588 / 3,707 | | `og_vlp` | |

Trail 5 on `dense` would be about 3.2 million paths, so it was not run there.
v1's fixed-hop SQL with `enable_seqscan = off` took 10.7 / 6.4 ms at 2 hops
and 762 / 177 ms at 3 hops; disabling the seq scan does not cure the 3-hop
plan (see below).

### Reads, `std` (20,000 nodes, 60,000 edges, degree 3; built through `og_cypher`)

| query | rows | v1 `og_cypher` | v1 compiled SQL | edge-row SQL | edge-row CTE | v1 walk |
|---|---|---|---|---|---|---|
| 1-hop | 3 | 0.97 / 2.91 | 0.59 / 2.05 | 0.52 / 1.42 | | |
| 2-hop | 9 | 3.53 / 4.75 | 2.75 / 3.72 | 1.74 / 2.18 | | |
| 3-hop | 27 | 35.1 / 66.3 | 35.9 / 70.5 | **5.5 / 6.9** | | |
| reach ≤4 | 1 | 2.43 / 4.06 | 1.97 / 3.88 | 5.85 / 12.47 | 1.84 / 2.47 | `og_vlp` (estimate below 512 walks) |
| reach ≤6 | 1 | 7.25 / 10.82 | 6.81 / 10.59 | 8.78 / 20.15 | 5.55 / 13.86 | `og_reach` |
| reach ≤8 | 1 | 19.1 / 34.5 | 23.2 / 31.8 | 27.6 / 49.3 | 30.1 / 70.7 | `og_reach` |
| trail 3 | 27 | 1.88 / 3.35 | 1.23 / 2.55 | 1.05 / 1.71 | | `og_vlp` |
| trail 4 | 81 | 2.42 / 5.17 | 2.26 / 3.30 | 1.43 / 2.85 | | `og_vlp` |
| trail 5 | 243 | 5.72 / 10.77 | 4.09 / 6.90 | 3.71 / 6.94 | | `og_vlp` |

### Writes, `std` copy, 20,000 rows each

Cells are the median of 5 alternating reps, run 1 / run 2.

- Run 1: load 5.6–14.9.
- Run 2: load 6.3–10.4.

Each v1 cell is real `og_create_edge` / `og_create_node`.

| write | v1 (real) | edge-row | v1 ÷ edge-row | review: simulated v1 / edge-row |
|---|---|---|---|---|
| hub (one node gets all 20,000), row by row | 50,773 / 39,105 | 423.8 / 233.6 | 120× / 167× | 5,016 / 171 |
| hub, one statement | 51,894 / 42,757 | 194.9 / 212.8 | 266× / 201× | n/a / 102 |
| spread (node k → k+1), row by row | 39,899 / 39,414 | 460.8 / 737.3 | 87× / 53× | |
| spread, one statement | 34,981 / 32,838 | 335.7 / 303.1 | 104× / 108× | |
| 20,000 nodes, row by row | 13,801 / 14,668 | 193.5 / 162.2 | 71× / 90× | |
| 20,000 nodes, one statement | 13,569 / 14,880 | 119.2 / 107.8 | 114× / 138× | |
| hub through Cypher `UNWIND … MATCH … CREATE` (1 run each) | 55,534 / 33,554 | — | | |

The range over all 10 v1 hub-row-by-row reps was 35.7–70.8 s.
Edge-row: 0.21–0.97 s.

The review's 5,016 ms for a 20,000-edge hub came from a PL/pgSQL imitation of
the adjacency append alone. The real path takes **39–71 s**, about 2–2.5 ms
per edge, and it is that slow whether or not the edges go to a hub. Spread
edges cost 31–49 s, and 20,000 plain node inserts already cost 12–17 s.

The cost is therefore not mainly the segment rewrite. It is the per-row
machinery of the write path. By code reading (`storage/mod.rs`
`create_edge_inner`, `adjacency::append`), each edge issues more than a dozen
SPI statements: graph and type lookups, endpoint check, role check, property
plan, privilege check, `og_id_alloc` row update, `og_edge` insert, `e_<tid>`
insert, two adjacency appends and counters. Each statement is parsed and
planned on every call. This PostgreSQL build has no `auto_explain` or
`pg_stat_statements`, so this was not profiled further.

The Cypher route (`UNWIND $keys … MATCH … CREATE`, one run) took 55.5 s for the
same 20,000-edge hub.

### Size growth of a write

Growth is the change in `pg_total_relation_size` after one run of each
experiment, each on a fresh copy of `std` (`run_edge_row.sh sizes`, files
`runs/size-writes-*.json`). Row-by-row and one-statement grew the same.

| 20,000 rows | v1 `og_adj` | v1 `og_edge` | v1 `e_<tid>` / `n_<tid>` | v1 `og_node` | **v1 total** | **edge-row total** |
|---|---|---|---|---|---|---|
| hub edges | 29.3 MB | 2.6 MB | 1.8 MB | — | **33.7 MB** | **3.7 MB** (`er.edge`) |
| spread edges | 5.0 MB | 2.5 MB | 1.7 MB | — | **9.1 MB** | **4.0 MB** |
| nodes | — | — | 1.85 MB | 1.9 MB | **3.7 MB** | **1.85 MB** (`er.n_<tid>`) |

- The review's "2만 건 삽입 후 크기 30 MB vs 3.6 MB" is confirmed on the real
  engine. The hub's adjacency segments were rewritten 20,000 times and grew
  `og_adj` by 29.3 MB of dead tuple versions, plus 4.4 MB for
  `og_edge` + `e_<tid>`. The edge-row table grew 3.7 MB.
- In the 5-rep runs, later reps grow less, because autovacuum had freed
  earlier versions and the new ones reuse that space (v1 hub median 9.5 MB in
  run 1, 18.1 MB in run 2). The space is reclaimable, but only by vacuum.
- Spread edges also rewrite a segment per edge, a small one, so `og_adj` grows
  5 MB. v1 is 2.3× the edge-row size there, and 2× for nodes (the `og_node`
  registry).

Whole-graph storage for relationships, after load and VACUUM:

| | v1: `og_adj` + `og_edge` + `e_<tid>` | edge-row: `er.edge` (heap + 3 indexes) |
|---|---|---|
| dense, 999,784 edges | 57.6 + 125.8 + 88.1 = **271.5 MB** | 57 + 134 = **191.2 MB** |
| std, 60,000 edges | 11.0 + 8.9 + 6.7 = **26.6 MB** | **12.2 MB** |

The review compared `og_adj` alone (55 MB) with the edge table (173 MB) and
called the edge-row side larger. Counting the two registries v1 keeps besides
the segments, edge-row is about 30 % smaller.

### RLS on the edge-row layout (correctness, not timing)

Output of `rls_demo.sql`, on a copy of `std`, as a non-superuser role
`er_reader` (raw output: `runs/rls_demo.out`):

- node policy `p_id % 10 <> 0` on the node table
- edge policy: every 20th edge marked `__ext.secret`, hidden by a policy on
  `er.edge`
- expected answers computed as the superuser from explicitly filtered copies
  of the tables

| start | question | expected | edge-row as `er_reader` | v1 `og_cypher` as the same role, same two policies on `n_<tid>` and `e_<tid>` |
|---|---|---|---|---|
| p_id 14 | 1-hop targets | 6301 | 6301 | **6301, 18919** (the target of a hidden edge) |
| p_id 14 | reachable ≤6 hops | 77 | 77, no hidden node in it | **452** |
| p_id 7 | reachable ≤6 hops | 175 | 175 | **183** |

- On the edge-row layout both policies hold, for the join and for the walk.
  The walk is `er.reach()` with `visible_only` set, which is what the compiler
  would set when a node type has RLS (v1's `Compiler::visible`); it runs as the
  caller.
- Without `visible_only`, the edge policy still holds but the walk passes
  through hidden nodes (468 nodes for p_id 14). The node check stays the
  compiler's job, exactly as in v1.
- v1 enforces the node policy (E7 fix), but not an edge-level policy. Fixed
  hops and `*` walks read `og_adj`, which packs up to 256 neighbours per row
  and never reads `e_<tid>`. So a hidden relationship is still followed. The
  review's claim that only the edge-row layout can enforce relationship-level
  policy holds.

### Where these numbers differ from the review's, and why

1. **Absolute read times are higher than the review's 0.1–4 ms.** These are
   psql round trips that include planning, measured on a loaded machine. The
   review's look like server-side execution times. Compare ratios, not
   absolutes.
2. **1–2 hops: edge-row is as fast or faster** (dense 2-hop 4.5–7.4 against
   6.6–11.7 ms), as the review found.
3. **3 hops: edge-row wins 4–10×, but the cause is v1's plan, not v1's
   layout.** The compiled v1 SQL joins three `LATERAL (… unnest(nbr, eid) …)`
   subqueries. For the third hop the planner hash-joins a scan of *all of*
   `og_adj` (50,000 segments, 1 M unnested entries) instead of probing 400
   segments. `enable_seqscan = off` only swaps in a bitmap scan; forcing nested
   loops made it 54 s. The same 7,995 rows come back through `og_vlp` (trail
   3) in 79–91 ms. Fixed hops through `og_adj` need a better plan shape in the
   compiler either way.
4. **Reachability at 6–8 hops: the real v1 `og_reach` (Rust BFS over segments)
   is about 3× faster than the PL/pgSQL BFS** (243–308 against 731–737 ms at
   6 hops, 247–496 against 818–1,485 ms at 8). The review had no real v1
   figure here; it cited "71 ms" from a document measured on another machine.
   The PL/pgSQL BFS lands near the review's (731 against 557 ms at 6 hops).
   The cause is structural: on a saturating frontier (about 40,000 nodes)
   v1 reads one segment row per node, while edge-row reads 800,000 index
   entries and deduplicates arrays in PL/pgSQL. So the review's "깊은 순회
   성능을 잃는다" is confirmed, and v1 keeps the lead here. At 4 hops the two
   are close.
5. **Trails are a tie** (`og_vlp` and `er.trails` are the same recursive CTE
   over different storage).
6. **Writes.** The review understated the gap by about 10× on the v1 side: real
   writes take 2–2.5 ms per row. Most of that is per-call overhead of the v1
   write path, which a G3 write path built on set SQL would avoid on any
   layout. The segment-rewrite cost the review modelled is real, but it shows
   in size (30.7 MB for one hub) more than in time: hub and spread edges take
   similar times.

### What the prototype does not do

- **Temporal:** no `h_<tid>` history or `og_history`.
- **Constraints:** no role checks (`validate_roles`), no keys or uniqueness.
- **Virtual types / fabric:** no foreign node or relation types.
- **Schema evolution:** no property promotion and no `__ext` → column
  migration.
- **Edge properties:** a jsonb `__ext` column only, with no typed per-relation
  columns. The design would be LIST partitions by `type`.
- **Multiple node types, label hierarchy, union views:** the datasets have one
  node and one relation type.
- **Id allocation:** a sequence in place of `og_id_alloc` and its 36-bit type
  prefix.
- **Write path:** no Cypher write compilation. The prototype writes are
  hand-written INSERTs.
- **Concurrency:** writes were single-session. The 16-session `og_adj_pkey`
  race the review mentions was not re-measured.
- **Index-only scans** rely on the visibility map. Right after heavy writes,
  before vacuum, edge-row hops visit the heap.

## B. First G1 step: one call per Bolt RUN

See [`docs/06_data/g1_gateway_compiler.md`](../../docs/06_data/g1_gateway_compiler.md)
for:

- the catalog interface inventory: 27 call sites and 17 callees in
  `compile.rs`, grouped, with what is cacheable by schema epoch
- the front-end crate extraction plan
- the round-trip table

In short: `og_cypher_run()` plus the gateway change take a Bolt RUN from 6
round trips (8 for a write) to 1. The time per RUN falls from 1.4–2.0 ms to
0.8–1.35 ms for a read and from 3.6–5.5 ms to 2.4–3.2 ms for a write. The
compiled SQL alone takes 0.2 ms.
