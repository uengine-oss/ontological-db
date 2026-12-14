//! Interval (nested-set) labelling of the type hierarchy — spec 002 FR-009..FR-014.
//!
//! This module is the single reason `MATCH (v:Vehicle)` does not degrade as the
//! ontology grows.  Every type carries one `(lft, rgt)` interval per path from a
//! root, so the question *"is X a subtype of Y?"* reduces to
//!
//! ```text
//!     Y.lft <= X.lft  AND  X.rgt <= Y.rgt
//! ```
//!
//! one indexed range comparison — never a recursive CTE (which is what spec 002
//! FR-010 forbids and SC-003 asserts against by inspecting EXPLAIN output).
//!
//! Labels are handed out with a gap of [`GAP`] so that inserting a type in the
//! middle of a hierarchy usually consumes free space instead of renumbering the
//! world (FR-013).

use pgrx::prelude::*;
use std::collections::{HashMap, HashSet};

/// Namespace for the per-graph advisory lock that serialises catalog mutation.
///
/// Relabelling is `DELETE` every label of a graph, then re-`INSERT` them. Two
/// transactions doing that at once both delete a set neither can see the other
/// re-creating, then collide on `type_label_pkey`. Nothing about the statements
/// is wrong; they simply must not interleave. A transaction-scoped advisory
/// lock keyed on the graph serialises them and is released at commit, so no
/// caller has to remember to unlock.
///
/// Chosen arbitrarily but fixed: advisory-lock keys are a flat global space, so
/// the value only has to be one nobody else in this database uses.
pub const CATALOG_LOCK_NS: i32 = 0x6F67_0001u32 as i32;

/// Take the per-graph catalog lock for the rest of this transaction.
///
/// Re-entrant — Postgres counts advisory locks per transaction, so a caller
/// that already holds it (type creation, which then relabels) may take it again.
///
/// The same lock `pg_advisory_xact_lock(CATALOG_LOCK_NS, graph_id)` takes.
/// A transaction that already holds one of the graph's relations does not wait
/// for another session's schema change; it fails with SQLSTATE 40001 (D37, see
/// `schema_lock::lock_graph_catalog`).
pub fn lock_graph_catalog(graph_id: i32) {
    crate::catalog::schema_lock::lock_graph_catalog(graph_id);
}

/// Spacing between successive labels. Inserting a type between a parent and its
/// child costs nothing until 1024 insertions have happened at the same spot.
pub const GAP: i64 = 1024;

/// A single node of the inheritance DAG as loaded from the catalog.
struct TypeNode {
    id: i32,
    children: Vec<i32>,
    parents: Vec<i32>,
}

fn load_dag(graph_id: i32) -> HashMap<i32, TypeNode> {
    let mut dag: HashMap<i32, TypeNode> = HashMap::new();

    Spi::connect(|client| {
        let rows = client
            .select(
                "SELECT type_id FROM og_catalog.type WHERE graph_id = $1",
                None,
                &[graph_id.into()],
            )
            .expect("failed to load types");
        for row in rows {
            let id: i32 = row.get(1).unwrap().unwrap();
            dag.insert(id, TypeNode { id, children: vec![], parents: vec![] });
        }

        let rows = client
            .select(
                "SELECT tp.type_id, tp.parent_id
                   FROM og_catalog.type_parent tp
                   JOIN og_catalog.type t ON t.type_id = tp.type_id
                  WHERE t.graph_id = $1",
                None,
                &[graph_id.into()],
            )
            .expect("failed to load type_parent");
        for row in rows {
            let child: i32 = row.get(1).unwrap().unwrap();
            let parent: i32 = row.get(2).unwrap().unwrap();
            if let Some(p) = dag.get_mut(&parent) {
                p.children.push(child);
            }
            if let Some(c) = dag.get_mut(&child) {
                c.parents.push(parent);
            }
        }
    });

    dag
}

/// Depth-first assignment of `(lft, rgt)` intervals with [`GAP`] spacing.
///
/// A type reachable through several parents receives one label row per path,
/// which is what keeps multiple inheritance answerable by range comparison
/// (FR-012).
fn assign(
    dag: &HashMap<i32, TypeNode>,
    id: i32,
    depth: i32,
    cursor: &mut i64,
    path_counter: &mut HashMap<i32, i32>,
    out: &mut Vec<(i32, i32, i64, i64, i32)>,
    stack: &mut Vec<i32>,
) {
    if stack.contains(&id) {
        error!("inheritance cycle detected at type {id}");
    }
    stack.push(id);

    let lft = *cursor;
    *cursor += GAP;

    let node = &dag[&id];
    let mut children = node.children.clone();
    children.sort_unstable();
    for child in children {
        assign(dag, child, depth + 1, cursor, path_counter, out, stack);
    }

    let rgt = *cursor;
    *cursor += GAP;

    let path_id = path_counter.entry(id).or_insert(0);
    out.push((id, *path_id, lft, rgt, depth));
    *path_id += 1;

    stack.pop();
}

/// Recompute every interval label for `graph_id`.
///
/// Called on any structural change to the hierarchy. For large ontologies this
/// is the fallback path — [`insert_between`] handles the common case without
/// touching existing labels.
///
/// Every union view of the graph that exists is locked before and rebuilt in
/// place after (D37) — this is the hand-run repair, whose effect on the
/// hierarchy is not known in advance. The schema-change paths use
/// [`relabel_graph_keep_views`] and rebuild the views they affect themselves.
pub fn relabel_graph(graph_id: i32) {
    let views = crate::cypher::views::begin_graph_change(graph_id, Vec::new());
    if relabel_labels(graph_id) {
        record_schema_version(graph_id, "relabel");
    }
    crate::cypher::views::refresh_views(&views);
}

/// [`relabel_graph`] for a change that rebuilds the union views it affects
/// itself (a new type: its ancestors' views, D27) — records the schema version
/// but leaves the graph's other views in place, so readers using them are not
/// in the way.
pub fn relabel_graph_keep_views(graph_id: i32) {
    if relabel_labels(graph_id) {
        record_schema_version(graph_id, "relabel");
    }
}

/// Rewrite the labels; false when the graph has no types.
fn relabel_labels(graph_id: i32) -> bool {
    // Before reading the DAG: the read has to be inside the same critical
    // section as the write, or two callers relabel from the same stale picture.
    lock_graph_catalog(graph_id);

    let dag = load_dag(graph_id);
    if dag.is_empty() {
        return false;
    }

    // Roots = types with no parent inside this graph.
    let mut roots: Vec<i32> = dag.values().filter(|n| n.parents.is_empty()).map(|n| n.id).collect();
    roots.sort_unstable();

    // Detect nodes unreachable from any root: that only happens on a cycle.
    let mut reachable: HashSet<i32> = HashSet::new();
    let mut queue: Vec<i32> = roots.clone();
    let mut guard = 0usize;
    while let Some(id) = queue.pop() {
        guard += 1;
        if guard > dag.len() * 64 {
            error!("inheritance cycle detected while walking the type hierarchy");
        }
        if !reachable.insert(id) {
            continue;
        }
        queue.extend(dag[&id].children.iter().copied());
    }
    if reachable.len() != dag.len() {
        let orphans: Vec<i32> = dag.keys().filter(|k| !reachable.contains(k)).copied().collect();
        error!("inheritance cycle detected involving type(s) {orphans:?}");
    }

    let mut cursor: i64 = 1;
    let mut path_counter: HashMap<i32, i32> = HashMap::new();
    let mut out: Vec<(i32, i32, i64, i64, i32)> = Vec::with_capacity(dag.len());
    let mut stack: Vec<i32> = Vec::new();
    for root in roots {
        assign(&dag, root, 0, &mut cursor, &mut path_counter, &mut out, &mut stack);
    }

    Spi::run_with_args(
        "DELETE FROM og_catalog.type_label WHERE graph_id = $1",
        &[graph_id.into()],
    )
    .expect("failed to clear labels");

    for (type_id, path_id, lft, rgt, depth) in out {
        Spi::run_with_args(
            "INSERT INTO og_catalog.type_label (type_id, path_id, graph_id, lft, rgt, depth)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[type_id.into(), path_id.into(), graph_id.into(), lft.into(), rgt.into(), depth.into()],
        )
        .expect("failed to insert label");
    }
    true
}

/// Record a schema version and drop every union view of the graph. Since D37
/// only `og_create_graph` uses it (a new graph has no views); every other
/// schema change locks the views it affects up front and rebuilds them in place
/// (`views::begin_change` / `refresh_views`) with [`record_schema_version`].
pub fn bump_schema_version(graph_id: i32, description: &str) {
    // Generated per-type union views encode the descendant set, so any schema
    // change invalidates them (spec 003 / cypher::views) — but only this
    // graph's, since an inheritance chain never leaves its graph.
    crate::cypher::views::drop_views_for_graph(graph_id);
    record_schema_version(graph_id, description);
}

/// Record a schema version without dropping the graph's union views. For the
/// schema-growth paths (D27), which rebuild exactly the views they change in
/// place (`views::refresh_views`) instead of dropping every view of the graph
/// under the readers using them.
pub fn record_schema_version(graph_id: i32, description: &str) {
    // The whole catalog of the graph as it stands after this change, so "what
    // structure was this written under?" has an answer (spec 012 FR-009).
    Spi::run_with_args(
        "INSERT INTO og_catalog.schema_version (version, graph_id, description, snapshot)
         VALUES (nextval('og_catalog.schema_version_seq'), $1, $2, og__schema_snapshot($1))",
        &[graph_id.into(), description.into()],
    )
    .expect("failed to bump schema version");
    // Answers a write statement kept about the hierarchy and roles (D44).
    crate::storage::forget_statement_answers();
}

// --------------------------------------------------------------------------
// SQL surface — these are what the Cypher compiler emits
// --------------------------------------------------------------------------

/// All type ids that are `type_id` or any of its descendants.
///
/// One indexed range scan on `og_catalog.type_label`. This is the expansion of
/// a label predicate in a compiled Cypher plan.
#[pg_extern(stable, parallel_safe, strict)]
pub fn og_subtypes(type_id: i32) -> Vec<i32> {
    hierarchy_ids(
        0,
        "SELECT DISTINCT d.type_id
           FROM og_catalog.type_label a
           JOIN og_catalog.type_label d
             ON d.graph_id = a.graph_id
            AND d.lft >= a.lft AND d.lft <= a.rgt AND d.rgt <= a.rgt
          WHERE a.type_id = $1
          ORDER BY 1",
        type_id,
    )
}

/// All type ids that are `type_id` or any of its ancestors.
#[pg_extern(stable, parallel_safe, strict)]
pub fn og_supertypes(type_id: i32) -> Vec<i32> {
    hierarchy_ids(
        1,
        "SELECT DISTINCT a.type_id
           FROM og_catalog.type_label d
           JOIN og_catalog.type_label a
             ON a.graph_id = d.graph_id
            AND d.lft >= a.lft AND d.rgt <= a.rgt
          WHERE d.type_id = $1
          ORDER BY 1",
        type_id,
    )
}

/// Constant-time subtype test: `sub ⊑ sup`.
#[pg_extern(stable, parallel_safe, strict)]
pub fn og_is_subtype(sub: i32, sup: i32) -> bool {
    if sub == sup {
        // A type is its own subtype when it is labelled at all — the common
        // case of a check against the declared type, answered by one probe.
        return !hierarchy_ids(2, "SELECT type_id FROM og_catalog.type_label WHERE type_id = $1 LIMIT 1", sub)
            .is_empty();
    }
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[3].is_none() {
                let stmt = client
                    .prepare(
                        "SELECT EXISTS (
                           SELECT 1 FROM og_catalog.type_label d, og_catalog.type_label a
                            WHERE d.type_id = $1 AND a.type_id = $2
                              AND a.graph_id = d.graph_id
                              AND d.lft >= a.lft AND d.rgt <= a.rgt)",
                        &[PgOid::BuiltIn(PgBuiltInOids::INT4OID), PgOid::BuiltIn(PgBuiltInOids::INT4OID)],
                    )
                    .expect("subtype test could not be planned");
                plans[3] = Some(stmt.keep());
            }
            client
                .select(plans[3].as_ref().unwrap(), Some(1), &[sub.into(), sup.into()])
                .expect("subtype test failed")
                .first()
                .get_one::<bool>()
                .ok()
                .flatten()
                .unwrap_or(false)
        })
    })
}

/// `type_id` and its subtypes with their names, by type id; at most `limit`
/// of them (None when there are more). What the Cypher compiler writes into
/// SQL instead of a catalog lookup per row (E44).
pub fn subtype_names(type_id: i32, limit: usize) -> Option<Vec<(i32, String)>> {
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[4].is_none() {
                let stmt = client
                    .prepare(
                        // No ORDER BY / LIMIT: with them the kept generic
                        // plan walked every type of the database against the
                        // subtree (5 ms for a subtree of 300, D44). `d.lft <=
                        // a.rgt` holds anyway (lft < rgt) and ends the index
                        // range at the subtree's end.
                        "SELECT d.type_id, t.name
                           FROM og_catalog.type_label a
                           JOIN og_catalog.type_label d
                             ON d.graph_id = a.graph_id
                            AND d.lft >= a.lft AND d.lft <= a.rgt AND d.rgt <= a.rgt
                           JOIN og_catalog.type t ON t.type_id = d.type_id
                          WHERE a.type_id = $1",
                        &[PgOid::BuiltIn(PgBuiltInOids::INT4OID)],
                    )
                    .expect("subtype lookup could not be planned");
                plans[4] = Some(stmt.keep());
            }
            let mut rows: Vec<(i32, String)> = client
                .select(plans[4].as_ref().unwrap(), None, &[type_id.into()])
                .expect("subtype lookup failed")
                .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)))
                .collect();
            // A type under two parents has a label row per path.
            rows.sort_unstable_by_key(|r| r.0);
            rows.dedup_by_key(|r| r.0);
            (rows.len() <= limit).then_some(rows)
        })
    })
}

/// Every type of graph `graph_id`: (type id, name, is a relationship type,
/// a parent), one row per parent and one with no parent for a root; None when
/// that is more than `limit` rows. The Cypher compiler reads it once per
/// compile and answers supertype and name questions from it (D44).
///
/// From `type_parent`, not `type_label`: the labels are derived from these
/// edges (`relabel_labels`, in the same transaction as every change of them),
/// so both say the same, and `type_label` is the table each type creation
/// rewrites — mostly dead rows after a few hundred types, which made reading
/// a graph's labels slower than reading its types. One row of arrays rather
/// than a row per type (300 rows cost 0.1 ms more to fetch), and a hash join
/// (`+ 0`): the kept generic plan otherwise probes `type_parent` once per
/// type, twice as slow at 300 types.
pub fn graph_hierarchy(graph_id: i32, limit: usize) -> Option<Vec<(i32, String, bool, Option<i32>)>> {
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[5].is_none() {
                let stmt = client
                    .prepare(
                        "SELECT array_agg(s.type_id), array_agg(s.name), array_agg(s.rel), array_agg(s.parent_id)
                           FROM (SELECT t.type_id, t.name, t.kind = 'r' AS rel, tp.parent_id
                                   FROM og_catalog.type t
                                   LEFT JOIN og_catalog.type_parent tp ON tp.type_id + 0 = t.type_id
                                  WHERE t.graph_id = $1
                                  LIMIT $2) s",
                        &[PgOid::BuiltIn(PgBuiltInOids::INT4OID), PgOid::BuiltIn(PgBuiltInOids::INT8OID)],
                    )
                    .expect("type hierarchy lookup could not be planned");
                plans[5] = Some(stmt.keep());
            }
            let rows = client
                .select(plans[5].as_ref().unwrap(), Some(1), &[graph_id.into(), (limit as i64 + 1).into()])
                .expect("type hierarchy lookup failed");
            let r = rows.first();
            let ids: Vec<Option<i32>> = r.get::<Vec<Option<i32>>>(1).ok().flatten().unwrap_or_default();
            let names: Vec<Option<String>> = r.get::<Vec<Option<String>>>(2).ok().flatten().unwrap_or_default();
            let rels: Vec<Option<bool>> = r.get::<Vec<Option<bool>>>(3).ok().flatten().unwrap_or_default();
            let parents: Vec<Option<i32>> = r.get::<Vec<Option<i32>>>(4).ok().flatten().unwrap_or_default();
            if ids.len() > limit {
                return None;
            }
            Some(
                ids.into_iter()
                    .zip(names)
                    .zip(rels)
                    .zip(parents)
                    .filter_map(|(((t, n), k), p)| Some((t?, n?, k?, p)))
                    .collect(),
            )
        })
    })
}

/// `type_id` and its ancestors with their names, ascending — `og_supertypes`
/// with the names (D44).
pub fn supertype_names(type_id: i32) -> Vec<(i32, String)> {
    let mut rows = kept_pairs(
        7,
        "SELECT a.type_id, t.name
           FROM og_catalog.type_label d
           JOIN og_catalog.type_label a
             ON a.graph_id = d.graph_id
            AND d.lft >= a.lft AND d.rgt <= a.rgt
           JOIN og_catalog.type t ON t.type_id = a.type_id
          WHERE d.type_id = $1",
        PgOid::BuiltIn(PgBuiltInOids::INT4OID),
        type_id.into(),
        |r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)),
    );
    rows.sort_unstable_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    rows
}

/// (type, parent) for each parent of each of `type_ids` (D44).
pub fn parents_of(type_ids: Vec<i32>) -> Vec<(i32, i32)> {
    kept_pairs(
        8,
        "SELECT type_id, parent_id FROM og_catalog.type_parent WHERE type_id = ANY($1)",
        PgOid::BuiltIn(PgBuiltInOids::INT4ARRAYOID),
        type_ids.into(),
        |r| Some((r.get::<i32>(1).ok()??, r.get::<i32>(2).ok()??)),
    )
}

/// Run hierarchy query number `slot` (`sql`, one argument of type `ty`)
/// through its kept plan and map every row with `f`.
fn kept_pairs<T>(
    slot: usize,
    sql: &'static str,
    ty: PgOid,
    arg: pgrx::datum::DatumWithOid<'_>,
    f: impl Fn(&pgrx::spi::SpiHeapTupleData) -> Option<T>,
) -> Vec<T> {
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[slot].is_none() {
                let stmt = client.prepare(sql, &[ty]).expect("type hierarchy lookup could not be planned");
                plans[slot] = Some(stmt.keep());
            }
            client
                .select(plans[slot].as_ref().unwrap(), None, &[arg])
                .expect("type hierarchy lookup failed")
                .filter_map(|r| f(&r))
                .collect()
        })
    })
}

/// The relationship types of graph `graph_id` with their names, ascending;
/// None when there are more than `limit`. What `type(r)` of an unlabelled
/// relationship can be (D44).
pub fn relationship_type_names(graph_id: i32, limit: usize) -> Option<Vec<(i32, String)>> {
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[6].is_none() {
                let stmt = client
                    .prepare(
                        "SELECT type_id, name FROM og_catalog.type
                          WHERE graph_id = $1 AND kind = 'r' ORDER BY type_id LIMIT $2",
                        &[PgOid::BuiltIn(PgBuiltInOids::INT4OID), PgOid::BuiltIn(PgBuiltInOids::INT8OID)],
                    )
                    .expect("relationship type lookup could not be planned");
                plans[6] = Some(stmt.keep());
            }
            let rows: Vec<(i32, String)> = client
                .select(plans[6].as_ref().unwrap(), None, &[graph_id.into(), (limit as i64 + 1).into()])
                .expect("relationship type lookup failed")
                .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)))
                .collect();
            (rows.len() <= limit).then_some(rows)
        })
    })
}

thread_local! {
    /// The hierarchy lookups above, planned once per backend (E44): unplanned,
    /// each call was a parse and plan of its query — about 50 µs, which a
    /// compile paid per label and a per-row caller paid per row. A kept plan
    /// is replanned by PostgreSQL's plan cache when the catalog tables or the
    /// role it depends on change.
    static HIERARCHY_PLANS: std::cell::RefCell<[Option<pgrx::spi::OwnedPreparedStatement>; 9]> =
        const { std::cell::RefCell::new([None, None, None, None, None, None, None, None, None]) };
}

/// Run hierarchy query number `slot` (`sql`, one int4 argument) through its
/// kept plan and return the first column of every row.
fn hierarchy_ids(slot: usize, sql: &'static str, arg: i32) -> Vec<i32> {
    HIERARCHY_PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        Spi::connect(|client| {
            if plans[slot].is_none() {
                let stmt = client
                    .prepare(sql, &[PgOid::BuiltIn(PgBuiltInOids::INT4OID)])
                    .expect("type hierarchy lookup could not be planned");
                plans[slot] = Some(stmt.keep());
            }
            client
                .select(plans[slot].as_ref().unwrap(), None, &[arg.into()])
                .expect("type hierarchy lookup failed")
                .map(|r| r.get::<i32>(1).unwrap().unwrap())
                .collect()
        })
    })
}

/// Re-run labelling by hand (diagnostics / repair).
#[pg_extern(strict)]
fn og_relabel(graph_id: i32) {
    relabel_graph(graph_id);
}
