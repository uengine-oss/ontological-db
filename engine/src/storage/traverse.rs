//! Reachability traversal — the deep-hop path.
//!
//! `og_vlp()` (in `sql/access.sql`) enumerates **trails**: every distinct
//! edge-sequence from the start node, carried in an `int8[]` so a path variable
//! can be bound. That is the right answer for `MATCH p = (a)-[r*1..3]->(b)`
//! and the wrong one for `MATCH (a)-[:K*1..6]->(b) RETURN count(DISTINCT b)`,
//! which is the shape almost every application actually asks. The difference is
//! not a constant factor: trail enumeration produces `degree^k` rows, so on a
//! graph of average degree 20 each extra hop costs 20× the last one and the
//! answer stops being computable somewhere around six hops.
//!
//! Reachability does not need paths. A frontier and a visited set touch every
//! node at most once, so the work is bounded by `|V| + |E|` however deep the
//! question goes. Two implementations of that idea live here:
//!
//! * [`og_reach`] — level-synchronous BFS that reads the adjacency segments
//!   through SPI, one query per level. Ordinary heap reads: MVCC, row-level
//!   security and this transaction's own uncommitted writes all still apply.
//! * [`og_csr_build`] / [`og_csr_reach`] — the pgGraph bet. Compile the
//!   topology once into a backend-local CSR of dense `u32` indices and walk it
//!   with no SPI, no heap and no planner in the loop. Faster, and it gives up
//!   exactly what leaving the heap gives up: the snapshot is frozen at build
//!   time and RLS is never consulted.
//!
//! Both are measured against `og_vlp` by `bench/csr/`.

use pgrx::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Direction letters the adjacency table stores, plus `b` for either.
fn check_dir(dir: &str) -> &str {
    match dir {
        "o" | "i" | "b" => dir,
        _ => error!("direction must be 'o', 'i' or 'b', not '{dir}'"),
    }
}

/// The opposite of a direction — `b` is its own opposite.
fn flip(dir: &str) -> &'static str {
    match dir {
        "o" => "i",
        "i" => "o",
        _ => "b",
    }
}

/// Predicate over `og_adj` for a direction and an optional relation-type list.
///
/// The direction is validated against a three-element set before it reaches
/// here, so the format is not an injection path; the type ids still go in as a
/// bound parameter, because a thousand-element list rewritten per call would be
/// its own cost.
fn adj_where(dir: &str, alias: &str, types_param: &str) -> String {
    let d = match check_dir(dir) {
        "b" => format!("{alias}.dir IN ('o','i')"),
        other => format!("{alias}.dir = '{other}'::\"char\""),
    };
    format!("{d} AND ({types_param}::int4[] IS NULL OR {alias}.etype = ANY({types_param}::int4[]))")
}

// ---------------------------------------------------------------------------
// og_reach — BFS over the heap
// ---------------------------------------------------------------------------

/// Nodes reachable from `src` in `minhop`..`maxhop` hops, each reported once at
/// the depth it was first reached.
///
/// This is `og_vlp` minus the paths: same segments, same visibility rules, but
/// a visited set instead of a trail, so the row count is bounded by the number
/// of reachable nodes rather than by the number of walks.
///
/// The signature deliberately matches `og_vlp`'s up to the path column —
/// `dir` is `"char"`, not `text` — so the Cypher compiler can emit one or the
/// other into the same LATERAL join without reshaping anything around it.
#[pg_extern(stable, parallel_restricted)]
fn og_reach(
    src: i64,
    etypes: Option<Vec<i32>>,
    dir: i8,
    minhop: i32,
    maxhop: i32,
) -> TableIterator<'static, (name!(node, i64), name!(depth, i32))> {
    TableIterator::new(reach(src, etypes, dir, minhop, maxhop, false, false))
}

/// [`og_reach`] as the Cypher compiler emits it. Two differences:
///
/// * row-level security is applied inside the walk: a node the calling role
///   cannot see in its type's table is never entered, emitted or walked
///   through (checked per level, one query per RLS type, as that role); and
/// * `capped`: the pattern wrote no upper bound and `maxhop` is
///   og.max_var_length — when the walk ends with nodes still unreached one
///   hop beyond, it reports the cut (see [`report_cut`]).
///
/// A database whose extension SQL predates it compiles to `og_reach` (no
/// RLS in the graph) or the recursive CTE (RLS) instead.
#[allow(non_snake_case)]
#[pg_extern(stable, parallel_restricted)]
fn og__reach(
    src: i64,
    etypes: Option<Vec<i32>>,
    dir: i8,
    minhop: i32,
    maxhop: i32,
    capped: bool,
) -> TableIterator<'static, (name!(node, i64), name!(depth, i32))> {
    TableIterator::new(reach(src, etypes, dir, minhop, maxhop, capped, true))
}

fn dir_str(dir: i8) -> &'static str {
    match dir as u8 {
        b'o' => "o",
        b'i' => "i",
        b'b' => "b",
        other => error!("direction must be 'o', 'i' or 'b', not '{}'", other as char),
    }
}

/// One adjacency segment as `reach` reads it: its node, the neighbours, and
/// (undirected walks only) the edge ids.
struct Segment {
    src: i64,
    nbrs: Vec<i64>,
    eids: Vec<i64>,
}

fn reach(
    src: i64,
    etypes: Option<Vec<i32>>,
    dir: i8,
    minhop: i32,
    maxhop: i32,
    capped: bool,
    secure: bool,
) -> Vec<(i64, i32)> {
    let dir = dir_str(dir);
    let undirected = dir == "b";
    let sql = format!(
        "SELECT a.src, a.nbr{} FROM og_data.og_adj a WHERE a.src = ANY($1::int8[]) AND {}",
        if undirected { ", a.eid" } else { "" },
        adj_where(dir, "a", "$2")
    );

    // One SPI connection and one plan for the whole walk, not one per level.
    //
    // This matters far more than it looks. On a graph with a large diameter the
    // frontier can be a single node and the level count can be six figures —
    // a 1,000,000-node chain walked to 100,000 hops does almost no work per
    // level and nothing but levels. Connecting and re-planning inside the loop
    // made that case ten times slower than the same walk written as a plain
    // recursive CTE, which was the measurement that found this.
    Spi::connect(|client| {
        // Row-level security: only nodes the role can see are entered,
        // emitted or walked through (see `Visibility`). Nothing to check for a
        // role that bypasses every policy, or where no node type has RLS.
        let check = secure && any_check(&client);
        if check && visible_of(&client, &[src]).is_empty() {
            return Vec::new();
        }
        let stmt = client
            .prepare(
                sql.as_str(),
                &[
                    PgOid::BuiltIn(PgBuiltInOids::INT8ARRAYOID),
                    PgOid::BuiltIn(PgBuiltInOids::INT4ARRAYOID),
                ],
            )
            .unwrap_or_else(|e| error!("adjacency scan could not be planned: {e}"));
        // Every node whose segments are read has been checked (the start
        // node above, the rest by `screen` before they enter a frontier).
        let read = |frontier: &Vec<i64>| {
            client
                .select(&stmt, None, &[frontier.clone().into(), etypes.clone().into()])
                .unwrap_or_else(|e| error!("adjacency scan failed: {e}"))
        };
        let level = |frontier: &Vec<i64>| -> Vec<Segment> {
            let rows = if check { adjacency_as_owner(&client, || read(frontier)) } else { read(frontier) };
            rows.filter_map(|r| {
                    Some(Segment {
                        src: r.get::<i64>(1).ok()??,
                        nbrs: r.get::<Vec<Option<i64>>>(2).ok()??.into_iter().flatten().collect(),
                        eids: if undirected {
                            r.get::<Vec<Option<i64>>>(3).ok()??.into_iter().flatten().collect()
                        } else {
                            Vec::new()
                        },
                    })
                })
                .collect()
        };

        // Under RLS a level's new nodes are checked together, one query per
        // RLS type, before any of them is entered. Nodes found invisible are
        // remembered and never asked about again.
        let mut hidden: HashSet<i64> = HashSet::new();
        let screen = |segments: &Vec<Segment>,
                      visited: &HashMap<i64, i32>,
                      hidden: &mut HashSet<i64>|
         -> Option<HashSet<i64>> {
            if !check {
                return None;
            }
            let fresh: Vec<i64> = segments
                .iter()
                .flat_map(|seg| seg.nbrs.iter().copied())
                .filter(|n| !visited.contains_key(n) && !hidden.contains(n))
                .collect::<HashSet<i64>>()
                .into_iter()
                .collect();
            let ok = visible_of(&client, &fresh);
            hidden.extend(fresh.into_iter().filter(|n| !ok.contains(n)));
            Some(ok)
        };

        // node -> depth at which it was first reached.
        let mut visited: HashMap<i64, i32> = HashMap::with_capacity(1024);
        visited.insert(src, 0);
        // Undirected only: node -> the first edge of the BFS path that reached
        // it. See `closes` below.
        let mut branch: HashMap<i64, i64> = HashMap::new();
        let mut frontier = vec![src];
        let mut out: Vec<(i64, i32)> = Vec::new();
        // The start node is visited at depth 0 so the frontier never re-expands
        // it, but a cycle that comes back to it still makes it an answer —
        // `(a)-[*1..k]->(b)` binds `b = a` when one exists. Emitted once, at the
        // depth it returns.
        let mut start_done = minhop <= 0;
        if minhop <= 0 {
            out.push((src, 0));
        }
        // Undirected: the shortest closed trail through the start node found
        // so far. Seeing the start node again is not enough there — every
        // neighbour of it leads straight back over the edge that reached it,
        // which a trail may not use twice — so it was emitted for any start
        // node with a neighbour (`MATCH (a)-[*]-(b) RETURN DISTINCT b` listed
        // `a` itself where the trails said otherwise). A closed trail through
        // the start exists exactly when an edge joins two BFS branches (paths
        // leaving the start by different edges), or leads back to the start
        // by an edge other than the one its branch left by; the shortest one
        // is the least d(u) + d(v) + 1 over such edges.
        let mut closes: Option<i32> = None;

        for depth in 1..=maxhop {
            if frontier.is_empty() {
                break;
            }
            let segments = level(&frontier);
            let ok = screen(&segments, &visited, &mut hidden);
            let mut next = Vec::new();
            for seg in segments {
                let du = depth - 1;
                for (i, &nbr) in seg.nbrs.iter().enumerate() {
                    if nbr != src && ok.as_ref().is_some_and(|ok| !ok.contains(&nbr)) {
                        continue;
                    }
                    if undirected {
                        let e = seg.eids.get(i).copied().unwrap_or(0);
                        let bu = if seg.src == src { e } else { branch.get(&seg.src).copied().unwrap_or(0) };
                        let cycle = if nbr == src {
                            // back to the start: only by another edge
                            (seg.src == src || e != bu).then_some(du + 1)
                        } else if let Some(&dv) = visited.get(&nbr) {
                            (branch.get(&nbr).is_some_and(|&bv| bv != bu)).then_some(du + dv + 1)
                        } else {
                            None
                        };
                        if let Some(c) = cycle {
                            closes = Some(closes.map_or(c, |b| b.min(c)));
                        }
                        if !visited.contains_key(&nbr) {
                            branch.insert(nbr, bu);
                        }
                    } else if nbr == src && !start_done && depth >= minhop {
                        start_done = true;
                        out.push((src, depth));
                        continue;
                    }
                    if !visited.contains_key(&nbr) {
                        visited.insert(nbr, depth);
                        next.push(nbr);
                        if depth >= minhop {
                            out.push((nbr, depth));
                        }
                    }
                }
            }
            frontier = next;
        }
        if undirected && !start_done {
            if let Some(c) = closes.filter(|c| *c >= minhop.max(1) && *c <= maxhop) {
                out.push((src, c));
            }
        }

        // Cut at og.max_var_length: is there a node one hop further that the
        // answer does not already hold (and that this role can see)? One more
        // adjacency read of the last frontier, skipped once this statement
        // has reported a cut. (Undirected, a closed trail through the start
        // of exactly maxhop + 1 edges is not looked for.)
        if capped && !frontier.is_empty() && !cut_reported() {
            let segments = level(&frontier);
            let ok = screen(&segments, &visited, &mut hidden);
            let more = segments.into_iter().any(|seg| {
                seg.nbrs.into_iter().any(|nbr| {
                    (nbr == src && !start_done && !undirected)
                        || (!visited.contains_key(&nbr)
                            && ok.as_ref().map_or(true, |ok| ok.contains(&nbr)))
                })
            });
            if more {
                report_cut(maxhop);
            }
        }
        out
    })
}

// ---------------------------------------------------------------------------
// Trails with row-level security (og__trails)
// ---------------------------------------------------------------------------

/// Trails from `src` of `minhop`..`maxhop` edges — `og_vlp`'s answer (trail
/// semantics: no edge twice in one path; the path is the edge ids), walked in
/// Rust with row-level security applied inside the walk.
///
/// What the Cypher compiler emits for a variable-length hop that must
/// enumerate trails (a path or relationship variable, or a projection that
/// sees multiplicity) in a graph where some node type has RLS. It replaced a
/// recursive CTE that checked each node it stepped onto with its own
/// `EXISTS` on the type table; here each level's new nodes are checked
/// together, one query per RLS type, run as the calling role so the table's
/// own policy decides — and a role that bypasses the policies (the owner of
/// a FORCE'd table does not) pays no check at all.
///
/// Level by level: the distinct end nodes of the current trails are read
/// from og_adj in one query, so a node many trails reach is read once.
/// `capped`: `maxhop` is og.max_var_length and a trail that could go on is
/// reported (see [`report_cut`]).
#[allow(non_snake_case)]
#[pg_extern(stable, parallel_restricted)]
fn og__trails(
    src: i64,
    etypes: Option<Vec<i32>>,
    dir: i8,
    minhop: i32,
    maxhop: i32,
    capped: bool,
) -> TableIterator<'static, (name!(node, i64), name!(depth, i32), name!(path, Vec<i64>))> {
    TableIterator::new(trails(src, etypes, dir, minhop, maxhop, capped))
}

fn trails(
    src: i64,
    etypes: Option<Vec<i32>>,
    dir: i8,
    minhop: i32,
    maxhop: i32,
    capped: bool,
) -> Vec<(i64, i32, Vec<i64>)> {
    let dir = dir_str(dir);
    let sql = format!(
        "SELECT a.src, a.nbr, a.eid FROM og_data.og_adj a WHERE a.src = ANY($1::int8[]) AND {}",
        adj_where(dir, "a", "$2")
    );
    Spi::connect(|client| {
        let check = any_check(&client);
        if check && visible_of(&client, &[src]).is_empty() {
            return Vec::new();
        }
        let stmt = client
            .prepare(
                sql.as_str(),
                &[
                    PgOid::BuiltIn(PgBuiltInOids::INT8ARRAYOID),
                    PgOid::BuiltIn(PgBuiltInOids::INT4ARRAYOID),
                ],
            )
            .unwrap_or_else(|e| error!("adjacency scan could not be planned: {e}"));
        // node -> [(neighbour, edge)], for the distinct nodes of a level.
        let adjacency = |nodes: Vec<i64>| -> HashMap<i64, Vec<(i64, i64)>> {
            let mut out: HashMap<i64, Vec<(i64, i64)>> = HashMap::with_capacity(nodes.len());
            // Only nodes already found visible are read: the start node
            // (checked above) and trail ends that passed `screen`.
            let read = || {
                client
                    .select(&stmt, None, &[nodes.into(), etypes.clone().into()])
                    .unwrap_or_else(|e| error!("adjacency scan failed: {e}"))
            };
            let rows = if check { adjacency_as_owner(&client, read) } else { read() };
            for r in rows {
                let (Ok(Some(s)), Ok(Some(nbr)), Ok(Some(eid))) = (
                    r.get::<i64>(1),
                    r.get::<Vec<Option<i64>>>(2),
                    r.get::<Vec<Option<i64>>>(3),
                ) else {
                    continue;
                };
                let e = out.entry(s).or_default();
                for (n, id) in nbr.into_iter().zip(eid) {
                    if let (Some(n), Some(id)) = (n, id) {
                        e.push((n, id));
                    }
                }
            }
            out
        };
        // Visibility of every node met so far; the start node is visible.
        let mut seen: HashMap<i64, bool> = HashMap::new();
        seen.insert(src, true);
        let screen = |adj: &HashMap<i64, Vec<(i64, i64)>>, seen: &mut HashMap<i64, bool>| {
            if !check {
                return;
            }
            let fresh: Vec<i64> = adj
                .values()
                .flat_map(|v| v.iter().map(|(n, _)| *n))
                .filter(|n| !seen.contains_key(n))
                .collect::<HashSet<i64>>()
                .into_iter()
                .collect();
            if fresh.is_empty() {
                return;
            }
            let ok = visible_of(&client, &fresh);
            for n in fresh {
                let v = ok.contains(&n);
                seen.insert(n, v);
            }
        };
        let distinct = |level: &[(i64, Vec<i64>)]| -> Vec<i64> {
            level.iter().map(|(n, _)| *n).collect::<HashSet<i64>>().into_iter().collect()
        };

        let mut out: Vec<(i64, i32, Vec<i64>)> = Vec::new();
        if minhop <= 0 {
            out.push((src, 0, Vec::new()));
        }
        let mut level: Vec<(i64, Vec<i64>)> = vec![(src, Vec::new())];
        for depth in 1..=maxhop {
            if level.is_empty() {
                break;
            }
            let adj = adjacency(distinct(&level));
            screen(&adj, &mut seen);
            let mut next = Vec::new();
            for (node, path) in &level {
                let Some(steps) = adj.get(node) else { continue };
                for &(nbr, eid) in steps {
                    if path.contains(&eid) || (check && seen.get(&nbr) != Some(&true)) {
                        continue;
                    }
                    let mut p = Vec::with_capacity(path.len() + 1);
                    p.extend_from_slice(path);
                    p.push(eid);
                    if depth >= minhop {
                        out.push((nbr, depth, p.clone()));
                    }
                    next.push((nbr, p));
                }
            }
            level = next;
        }

        // Cut at og.max_var_length: could a trail at the cap go on by an edge
        // not already on it, to a node this role can see?
        if capped && !level.is_empty() && !cut_reported() {
            let adj = adjacency(distinct(&level));
            screen(&adj, &mut seen);
            let more = level.iter().any(|(node, path)| {
                adj.get(node).is_some_and(|steps| {
                    steps.iter().any(|(nbr, eid)| {
                        !path.contains(eid) && (!check || seen.get(nbr) == Some(&true))
                    })
                })
            });
            if more {
                report_cut(maxhop);
            }
        }
        out
    })
}

// ---------------------------------------------------------------------------
// Row-level security inside the walkers
// ---------------------------------------------------------------------------

/// How the current role sees the nodes of one type whose table has RLS on.
enum TypeVis {
    /// The role bypasses the policy (superuser, BYPASSRLS, or the owner of a
    /// table without FORCE): every row is visible, nothing to ask.
    All,
    /// No SELECT on the table: none of it is visible (og__row_visible's rule).
    Nothing,
    /// Ask the table, as the role: `SELECT id FROM <table> WHERE id = ANY($1)`.
    Check(pgrx::spi::OwnedPreparedStatement),
}

/// The RLS node types and how the current role sees each — looked up once per
/// statement and role, not once per start node.
struct Visibility {
    key: (i64, u64, u32, u32),
    types: HashMap<i32, TypeVis>,
    /// The owner of og_adj, when the current role may read og_adj at all.
    /// See [`adjacency_as_owner`].
    adj_owner: Option<pg_sys::Oid>,
}

thread_local! {
    static VISIBILITY: RefCell<Option<Visibility>> = const { RefCell::new(None) };
}

/// Statement, role and command. A SECURITY DEFINER function running compiled
/// SQL inside the same statement runs as another role and gets its own
/// answer. The command id makes a catalog change seen even within one
/// statement: ALTER TABLE (RLS on, FORCE), CREATE POLICY and GRANT/REVOKE
/// write the catalog and so advance the command counter, after which the map
/// is loaded again — a stale map would treat a type that just gained RLS as
/// having none. Plain reads leave the command id alone, so the map is loaded
/// once for all the start nodes of a read statement.
fn vis_key() -> (i64, u64, u32, u32) {
    let (ts, n) = statement_key();
    (
        ts,
        n,
        u32::from(unsafe { pg_sys::GetUserId() }),
        unsafe { pg_sys::GetCurrentCommandId(false) },
    )
}

fn load_visibility(client: &pgrx::spi::SpiClient<'_>) -> HashMap<i32, TypeVis> {
    let rows: Vec<(i32, String, bool, bool)> = client
        .select(
            "SELECT t.type_id, t.storage_table, \
                    has_table_privilege(c.oid, 'SELECT'), row_security_active(c.oid) \
               FROM og_catalog.type t \
               JOIN pg_class c ON c.oid = to_regclass(t.storage_table) \
              WHERE t.storage_table LIKE 'og\\_data.n\\_%' \
                AND c.relkind = 'r' AND c.relrowsecurity",
            None,
            &[],
        )
        .unwrap_or_else(|e| error!("row-level security lookup failed: {e}"))
        .filter_map(|r| {
            Some((
                r.get::<i32>(1).ok()??,
                r.get::<String>(2).ok()??,
                r.get::<bool>(3).ok()??,
                r.get::<bool>(4).ok()??,
            ))
        })
        .collect();
    let mut out = HashMap::new();
    for (tid, table, can_read, rls_applies) in rows {
        let v = if !can_read {
            TypeVis::Nothing
        } else if !rls_applies {
            TypeVis::All
        } else {
            // The table name comes from the catalog, never from a caller.
            let stmt = client
                .prepare(
                    format!("SELECT id FROM {table} WHERE id = ANY($1::int8[])").as_str(),
                    &[PgOid::BuiltIn(PgBuiltInOids::INT8ARRAYOID)],
                )
                .unwrap_or_else(|e| error!("visibility check on {table} could not be planned: {e}"));
            TypeVis::Check(stmt.keep())
        };
        out.insert(tid, v);
    }
    out
}

fn with_visibility<T>(
    client: &pgrx::spi::SpiClient<'_>,
    f: impl FnOnce(&Visibility) -> T,
) -> T {
    VISIBILITY.with(|cell| {
        let key = vis_key();
        if cell.borrow().as_ref().map(|v| v.key) != Some(key) {
            let types = load_visibility(client);
            let adj_owner = client
                .select(
                    "SELECT relowner, has_table_privilege(oid, 'SELECT') FROM pg_class \
                      WHERE oid = 'og_data.og_adj'::regclass",
                    None,
                    &[],
                )
                .ok()
                .and_then(|t| t.first().get_two::<pg_sys::Oid, bool>().ok())
                .and_then(|(o, ok)| if ok == Some(true) { o } else { None });
            *cell.borrow_mut() = Some(Visibility { key, types, adj_owner });
        }
        let b = cell.borrow();
        f(b.as_ref().expect("loaded above"))
    })
}

/// Restores the role an adjacency read switched away from, also when the
/// read raises an error (the unwinding drop runs before PostgreSQL's abort,
/// which would restore it too).
struct RestoreUser(pg_sys::Oid, i32);

impl Drop for RestoreUser {
    fn drop(&mut self) {
        unsafe { pg_sys::SetUserIdAndSecContext(self.0, self.1) }
    }
}

/// Run an adjacency read as the owner of og_adj, so that og_adj's read policy
/// is not evaluated — when, and only when, the walker has already checked
/// every node whose segments it reads.
///
/// That policy makes a segment visible exactly when its node is visible
/// (og__row_visible, a PL/pgSQL call and an EXISTS per segment row). The
/// walkers read segments only of the start node and of nodes they have
/// entered, and they enter a node only after `visible_of` found it visible
/// to the calling role, by the same rule — so the policy would only repeat
/// that answer, once per segment, and it was the largest part of a reader's
/// walk. The role switch is local to this one statement (the
/// SECURITY_LOCAL_USERID_CHANGE that SECURITY DEFINER functions use) and is
/// taken only if the calling role may read og_adj at all; otherwise the read
/// runs as the caller and fails or filters as it always did.
fn adjacency_as_owner<T>(client: &pgrx::spi::SpiClient<'_>, read: impl FnOnce() -> T) -> T {
    let Some(owner) = with_visibility(client, |v| v.adj_owner) else { return read() };
    let (mut user, mut ctx) = (pg_sys::Oid::INVALID, 0);
    unsafe { pg_sys::GetUserIdAndSecContext(&mut user, &mut ctx) };
    let _restore = RestoreUser(user, ctx);
    unsafe {
        pg_sys::SetUserIdAndSecContext(owner, ctx | pg_sys::SECURITY_LOCAL_USERID_CHANGE as i32)
    };
    read()
}

/// Does the current role need any node checked? False for a superuser, or
/// where no node type has RLS: the walkers then check nothing.
fn any_check(client: &pgrx::spi::SpiClient<'_>) -> bool {
    with_visibility(client, |v| v.types.values().any(|t| !matches!(t, TypeVis::All)))
}

/// Of `ids`, those the current role can see. A node of a type without RLS is
/// visible; of a type with RLS, exactly when its row is visible in that
/// type's table to this role — the rule the registry policies apply through
/// og__row_visible, asked once per type per batch instead of once per node.
/// Fails closed: a type the role cannot read is invisible, an error is an
/// error.
fn visible_of(client: &pgrx::spi::SpiClient<'_>, ids: &[i64]) -> HashSet<i64> {
    with_visibility(client, |v| {
        let types = &v.types;
        let mut out = HashSet::with_capacity(ids.len());
        let mut ask: HashMap<i32, Vec<i64>> = HashMap::new();
        for &id in ids {
            let t = crate::id::id_type(id);
            match types.get(&t) {
                None | Some(TypeVis::All) => {
                    out.insert(id);
                }
                Some(TypeVis::Nothing) => {}
                Some(TypeVis::Check(_)) => ask.entry(t).or_default().push(id),
            }
        }
        for (t, batch) in ask {
            let Some(TypeVis::Check(stmt)) = types.get(&t) else { continue };
            let rows = client
                .select(stmt, None, &[batch.into()])
                .unwrap_or_else(|e| error!("visibility check failed: {e}"));
            for r in rows {
                if let Ok(Some(id)) = r.get::<i64>(1) {
                    out.insert(id);
                }
            }
        }
        out
    })
}

// ---------------------------------------------------------------------------
// og.max_var_length — reporting a walk that was cut at the cap
// ---------------------------------------------------------------------------

thread_local! {
    /// Bumped by every `og_cypher()` call: one report per call.
    static STATEMENT: Cell<u64> = const { Cell::new(0) };
    /// The (statement start, call) in which a cut was last reported.
    static CUT_REPORTED: Cell<Option<(i64, u64)>> = const { Cell::new(None) };
    /// The onward-edge probe of [`og__vl_more`], planned once per backend and
    /// direction ('o', 'i', 'b').
    static PROBES: RefCell<[Option<pgrx::spi::OwnedPreparedStatement>; 3]> =
        const { RefCell::new([None, None, None]) };
}

/// Start of an `og_cypher()` call.
pub fn new_statement() {
    STATEMENT.with(|s| s.set(s.get().wrapping_add(1)));
}

/// What identifies "this statement": the top-level statement's start time
/// (so compiled SQL run by hand reports once per statement too) and the
/// `og_cypher()` call within it.
fn statement_key() -> (i64, u64) {
    (unsafe { pg_sys::GetCurrentStatementStartTimestamp() }, STATEMENT.with(Cell::get))
}

fn cut_reported() -> bool {
    CUT_REPORTED.with(|c| c.get()) == Some(statement_key())
}

/// Say once per statement that a pattern with no upper bound stopped at
/// `og.max_var_length` while there was more beyond it.
fn report_cut(max: i32) {
    if cut_reported() {
        return;
    }
    CUT_REPORTED.with(|c| c.set(Some(statement_key())));
    notice!(
        "og.max_var_length = {max}: a variable-length pattern with no upper bound stopped at \
         {max} hops and the graph goes further; write an upper bound (*..n) or raise \
         og.max_var_length"
    );
}

/// Probe for a trail that `og_vlp` (or the row-level-security walk the Cypher
/// compiler writes) ended at `maxhop` = `og.max_var_length`: could the trail
/// ending at `node` along `path` be extended by one more edge — one not on
/// the trail, to a node the current role can see? If so, report the cut.
///
/// Always true: the compiler adds it as `depth < max OR og__vl_more(...)`, so
/// it filters nothing; it is there for the side effect. It costs one
/// adjacency probe per trail at the cap, stopping at the first edge found,
/// and after the first cut in a statement nothing at all.
///
/// Runs as the calling role, so the adjacency rows it reads and the
/// visibility of the node it would step onto are decided by that role's
/// policies (`og__row_visible`, as the registry policies use it): an edge
/// onward to a node the role cannot see is not "more".
#[allow(non_snake_case)]
#[pg_extern(volatile, parallel_restricted)]
fn og__vl_more(
    node: i64,
    // Arrays, not Vecs: they are read only when the probe actually runs, and
    // after the first cut in a statement it never does.
    path: Option<pgrx::datum::Array<'_, i64>>,
    etypes: Option<pgrx::datum::Array<'_, i32>>,
    dir: i8,
    maxhop: i32,
) -> bool {
    if cut_reported() {
        return true;
    }
    let path: Vec<i64> = path.map(|a| a.iter().flatten().collect()).unwrap_or_default();
    let etypes: Option<Vec<i32>> = etypes.map(|a| a.iter().flatten().collect());
    let d = dir_str(dir);
    let slot = match d {
        "o" => 0,
        "i" => 1,
        _ => 2,
    };
    let more = PROBES.with(|p| {
        let mut probes = p.borrow_mut();
        Spi::connect(|client| {
            if probes[slot].is_none() {
                let sql = format!(
                    "SELECT EXISTS (SELECT 1 FROM og_data.og_adj a, \
                       LATERAL unnest(a.nbr, a.eid) AS u(nbr, eid) \
                      WHERE a.src = $1 AND {} AND u.eid <> ALL ($3::int8[]) \
                        AND og__row_visible(og_id_type(u.nbr), u.nbr))",
                    adj_where(d, "a", "$2")
                );
                let stmt = client
                    .prepare(
                        sql.as_str(),
                        &[
                            PgOid::BuiltIn(PgBuiltInOids::INT8OID),
                            PgOid::BuiltIn(PgBuiltInOids::INT4ARRAYOID),
                            PgOid::BuiltIn(PgBuiltInOids::INT8ARRAYOID),
                        ],
                    )
                    .unwrap_or_else(|e| error!("onward-edge probe could not be planned: {e}"));
                probes[slot] = Some(stmt.keep());
            }
            let stmt = probes[slot].as_ref().expect("prepared above");
            client
                .select(stmt, Some(1), &[node.into(), etypes.into(), path.into()])
                .unwrap_or_else(|e| error!("onward-edge probe failed: {e}"))
                .first()
                .get_one::<bool>()
                .ok()
                .flatten()
                .unwrap_or(false)
        })
    });
    if more {
        report_cut(maxhop);
    }
    true
}

// ---------------------------------------------------------------------------
// Backend-local CSR — the pgGraph shape
// ---------------------------------------------------------------------------

/// One direction of a compiled adjacency: `nbrs[offs[i]..offs[i+1]]`.
struct Adj {
    offs: Vec<u32>,
    nbrs: Vec<u32>,
}

impl Adj {
    fn of(&self, i: u32) -> &[u32] {
        &self.nbrs[self.offs[i as usize] as usize..self.offs[i as usize + 1] as usize]
    }
    fn bytes(&self) -> usize {
        self.offs.len() * 4 + self.nbrs.len() * 4
    }
}

/// Compiled topology: dense indices, contiguous neighbour arrays, both ways.
///
/// Node ids are 64-bit and sparse; the CSR stores `u32` positions into a sorted
/// id vector instead, which halves the arrays and keeps a frontier scan inside
/// cache. `ids` is the only thing that turns a position back into an id. The
/// reverse direction is compiled too — `og_adj` already stores it, and a
/// bidirectional shortest path is not correct without it.
struct Csr {
    key: String,
    ids: Vec<i64>,
    fwd: Adj,
    rev: Adj,
}

impl Csr {
    fn index_of(&self, id: i64) -> Option<u32> {
        self.ids.binary_search(&id).ok().map(|p| p as u32)
    }
    fn bytes(&self) -> usize {
        self.ids.len() * 8 + self.fwd.bytes() + self.rev.bytes()
    }
}

thread_local! {
    /// One compiled graph per backend. Rust-heap allocated on purpose: a
    /// PostgreSQL memory context would free it at end of transaction, and the
    /// whole point is that the next statement finds it already built.
    static CSR: RefCell<Option<Csr>> = const { RefCell::new(None) };
}

fn build_key(etypes: &Option<Vec<i32>>, dir: &str) -> String {
    match etypes {
        Some(t) => {
            let mut t = t.clone();
            t.sort_unstable();
            format!("{dir}:{t:?}")
        }
        None => format!("{dir}:*"),
    }
}

/// Turn an edge list of dense positions into CSR. Counting sort, two passes.
fn pack(n: usize, edges: &[(u32, u32)]) -> Adj {
    let mut offs = vec![0u32; n + 1];
    for (s, _) in edges {
        offs[*s as usize + 1] += 1;
    }
    for i in 0..n {
        offs[i + 1] += offs[i];
    }
    let mut nbrs = vec![0u32; edges.len()];
    let mut fill = offs.clone();
    for (s, d) in edges {
        nbrs[fill[*s as usize] as usize] = *d;
        fill[*s as usize] += 1;
    }
    Adj { offs, nbrs }
}

fn compile(etypes: Option<Vec<i32>>, dir: &str) -> Csr {
    // One scan covers both directions: `og_adj` stores an 'i' segment for every
    // 'o' segment, so the reverse CSR costs no extra I/O.
    let sql = format!(
        "SELECT a.src, a.dir::text, a.nbr FROM og_data.og_adj a WHERE {}",
        adj_where("b", "a", "$1")
    );
    let rows: Vec<(i64, String, Vec<Option<i64>>)> = Spi::connect(|client| {
        client
            .select(&sql, None, &[etypes.clone().into()])
            .unwrap_or_else(|e| error!("adjacency scan failed: {e}"))
            .filter_map(|r| {
                Some((
                    r.get::<i64>(1).ok()??,
                    r.get::<String>(2).ok()??,
                    r.get::<Vec<Option<i64>>>(3).ok()??,
                ))
            })
            .collect()
    });

    // Every id that appears on either end becomes a dense position. Sorting
    // once is cheaper than a hash map probed |E| times, and it leaves the
    // neighbour lists in a layout a prefetcher can follow.
    let mut ids: Vec<i64> = Vec::with_capacity(rows.len() * 2);
    for (src, _, seg) in &rows {
        ids.push(*src);
        ids.extend(seg.iter().flatten().copied());
    }
    ids.sort_unstable();
    ids.dedup();
    let pos = |id: i64| ids.binary_search(&id).expect("id present by construction") as u32;

    let want = check_dir(dir);
    let back = flip(want);
    let (mut fwd_e, mut rev_e) = (Vec::new(), Vec::new());
    for (src, d, seg) in &rows {
        let s = pos(*src);
        for nbr in seg.iter().flatten() {
            let t = pos(*nbr);
            if want == "b" || d == want {
                fwd_e.push((s, t));
            }
            if want == "b" || d == back {
                rev_e.push((s, t));
            }
        }
    }

    let n = ids.len();
    Csr { key: build_key(&etypes, want), fwd: pack(n, &fwd_e), rev: pack(n, &rev_e), ids }
}

/// Compile the topology into this backend's memory. Returns what it built.
#[pg_extern]
fn og_csr_build(
    etypes: Option<Vec<i32>>,
    dir: default!(&str, "'o'"),
) -> TableIterator<
    'static,
    (name!(nodes, i64), name!(edges, i64), name!(bytes, i64), name!(build_ms, f64)),
> {
    let t0 = std::time::Instant::now();
    let csr = compile(etypes, dir);
    let row = (
        csr.ids.len() as i64,
        csr.fwd.nbrs.len() as i64,
        csr.bytes() as i64,
        t0.elapsed().as_secs_f64() * 1000.0,
    );
    CSR.with(|c| *c.borrow_mut() = Some(csr));
    TableIterator::once(row)
}

/// Discard this backend's compiled graph.
#[pg_extern]
fn og_csr_drop() {
    CSR.with(|c| *c.borrow_mut() = None);
}

/// What this backend currently holds, if anything.
#[pg_extern]
fn og_csr_stats() -> TableIterator<
    'static,
    (name!(built_for, Option<String>), name!(nodes, i64), name!(edges, i64), name!(bytes, i64)),
> {
    let row = CSR.with(|c| match &*c.borrow() {
        Some(g) => {
            (Some(g.key.clone()), g.ids.len() as i64, g.fwd.nbrs.len() as i64, g.bytes() as i64)
        }
        None => (None, 0, 0, 0),
    });
    TableIterator::once(row)
}

fn with_csr<T>(f: impl FnOnce(&Csr) -> T) -> T {
    CSR.with(|c| {
        let borrow = c.borrow();
        let g = borrow.as_ref().unwrap_or_else(|| {
            error!("no compiled graph in this backend — call og_csr_build() first")
        });
        f(g)
    })
}

/// Set a bit; report whether it was clear before.
#[inline]
fn mark(seen: &mut [u64], i: u32) -> bool {
    let (w, b) = ((i >> 6) as usize, 1u64 << (i & 63));
    let fresh = seen[w] & b == 0;
    seen[w] |= b;
    fresh
}

/// Nodes reachable from `src`, walked entirely inside the compiled array.
///
/// No SPI, no heap, no planner. Build it first with [`og_csr_build`]; the
/// snapshot is whatever was committed and visible then.
#[pg_extern(stable, parallel_restricted)]
fn og_csr_reach(
    src: i64,
    minhop: i32,
    maxhop: i32,
) -> TableIterator<'static, (name!(node, i64), name!(depth, i32))> {
    let out = with_csr(|g| {
        let Some(start) = g.index_of(src) else { return Vec::new() };

        let mut seen = vec![0u64; g.ids.len().div_ceil(64)];
        mark(&mut seen, start);

        let mut out: Vec<(i64, i32)> = Vec::new();
        // See `og_reach`: the start node is an answer too if a cycle returns to it.
        let mut start_done = minhop <= 0;
        if minhop <= 0 {
            out.push((src, 0));
        }
        let (mut frontier, mut next) = (vec![start], Vec::new());
        for depth in 1..=maxhop {
            if frontier.is_empty() {
                break;
            }
            next.clear();
            for &n in &frontier {
                for &m in g.fwd.of(n) {
                    if mark(&mut seen, m) {
                        next.push(m);
                        if depth >= minhop {
                            out.push((g.ids[m as usize], depth));
                        }
                    } else if m == start && !start_done && depth >= minhop {
                        start_done = true;
                        out.push((src, depth));
                    }
                }
            }
            std::mem::swap(&mut frontier, &mut next);
        }
        out
    });
    TableIterator::new(out)
}

/// One level of a bidirectional search: advance `frontier` by a hop, recording
/// distances in `near`, and report the best `near + far` meeting found. The
/// whole level is scanned before the caller may answer, because a meeting found
/// early in a level is not necessarily the shortest one in it.
fn level(
    adj: &Adj,
    frontier: &[u32],
    near: &mut [i32],
    far: &[i32],
    maxhop: i32,
) -> (Vec<u32>, i32) {
    let mut next = Vec::new();
    let mut best = i32::MAX;
    for &n in frontier {
        let dn = near[n as usize];
        if dn >= maxhop {
            continue;
        }
        for &m in adj.of(n) {
            if near[m as usize] < 0 {
                near[m as usize] = dn + 1;
                next.push(m);
            }
            if far[m as usize] >= 0 {
                best = best.min(near[m as usize] + far[m as usize]);
            }
        }
    }
    (next, best)
}

/// Hop count of the shortest path between two nodes, NULL if unreachable
/// within `maxhop`.
///
/// Bidirectional: two frontiers meeting in the middle explore roughly
/// `2·d^(k/2)` nodes instead of `d^k`. The reverse frontier walks the reverse
/// CSR, so this is a directed shortest path when the graph was built directed.
/// A level is always finished before answering — stopping at the first meeting
/// would report a path one hop longer than the shortest often enough to matter.
#[pg_extern(stable, parallel_restricted)]
fn og_csr_hops(src: i64, dst: i64, maxhop: default!(i32, 32)) -> Option<i32> {
    with_csr(|g| {
        let (s, d) = (g.index_of(src)?, g.index_of(dst)?);
        if s == d {
            return Some(0);
        }
        const UNSEEN: i32 = -1;
        let mut ds = vec![UNSEEN; g.ids.len()];
        let mut dd = vec![UNSEEN; g.ids.len()];
        ds[s as usize] = 0;
        dd[d as usize] = 0;
        let (mut fs, mut fd) = (vec![s], vec![d]);

        while !fs.is_empty() && !fd.is_empty() {
            // Expand whichever frontier is smaller — that is what keeps the
            // search balanced on a skewed graph.
            let forward = fs.len() <= fd.len();
            let (next, best) = if forward {
                level(&g.fwd, &fs, &mut ds, &dd, maxhop)
            } else {
                level(&g.rev, &fd, &mut dd, &ds, maxhop)
            };
            if best <= maxhop {
                return Some(best);
            }
            if forward {
                fs = next;
            } else {
                fd = next;
            }
        }
        None
    })
}
