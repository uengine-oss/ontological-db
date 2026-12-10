//! Per-type union views — the bridge between the type system (002) and the
//! Cypher compiler (003).
//!
//! `MATCH (v:Vehicle)` needs one relation that contains Vehicles, Cars, Trucks
//! and EVs *with their properties as columns*. We materialise that as a view:
//!
//! ```sql
//! CREATE VIEW og_data.v_1 AS
//!   SELECT id, 1::int4 AS type_id, p_model, p_year, NULL::int4 AS p_range_km, __ext FROM og_data.n_1
//!   UNION ALL
//!   SELECT id, 4::int4, p_model, p_year, p_range_km, __ext FROM og_data.n_4
//! ```
//!
//! The descendant set comes from ONE interval-index range scan at compile time
//! (spec 002 FR-009), so the per-row cost of label resolution is zero: by the
//! time the query runs, the label predicate has already become a fixed list of
//! real tables the planner can cost individually.

use crate::catalog::labeling;
use pgrx::prelude::*;
use std::cell::Cell;
use std::collections::BTreeMap;

thread_local! {
    /// Set when this backend created a view since the flag was last taken.
    /// A view created inside a transaction disappears if that transaction
    /// rolls back, so SQL compiled against it must not be cached — see
    /// `compile_cached`.
    static CREATED_VIEW: Cell<bool> = const { Cell::new(false) };
}

/// Mark the SQL being compiled as not cacheable — it names relations that may
/// not survive this transaction. Same flag a created view sets.
pub fn mark_uncacheable() {
    CREATED_VIEW.with(|c| c.set(true));
}

/// Whether a view was created since the last call, clearing the flag.
pub fn take_created_view() -> bool {
    CREATED_VIEW.with(|c| c.replace(false))
}

pub fn node_view(tid: i32) -> String {
    format!("og_data.v_{tid}")
}

pub fn edge_view(tid: i32) -> String {
    format!("og_data.ve_{tid}")
}

/// (property name, column name, sql type) for every property visible on a type
/// or any of its descendants.
pub fn view_properties(tid: i32) -> BTreeMap<String, (String, String)> {
    let subs = labeling::og_subtypes(tid);
    let mut map = BTreeMap::new();
    Spi::connect(|client| {
        let rows = client
            .select(
                "SELECT name, column_name, data_type FROM og_catalog.property
                  WHERE type_id = ANY($1)",
                None,
                &[subs.into()],
            )
            .expect("property lookup failed");
        for r in rows {
            let name: String = r.get(1).unwrap().unwrap();
            let col: String = r.get(2).unwrap().unwrap();
            let dt: String = r.get(3).unwrap().unwrap();
            map.insert(name, (col, dt));
        }
    });
    map
}

fn concrete_tables(tid: i32, want_edge: bool) -> Vec<(i32, String)> {
    let subs = labeling::og_subtypes(tid);
    Spi::connect(|client| {
        client
            .select(
                // Whether a type is reachable as a node or as an edge is decided
                // by the shape of its storage table, not by its conceptual kind.
                // TypeQL (spec 010) reifies relations and materialises attribute
                // instances into node tables; those are nodes to Cypher, and
                // saying so here is what makes spec 010 FR-040 true.
                "SELECT type_id, storage_table FROM og_catalog.type
                  WHERE type_id = ANY($1) AND storage_table IS NOT NULL
                    AND ((NOT $2 AND (storage_table LIKE 'og_data.n\\_%'
                                      OR storage_table LIKE 'og_data.a\\_%'))
                      OR ($2 AND storage_table LIKE 'og_data.e\\_%'))
                  ORDER BY type_id",
                None,
                &[subs.into(), want_edge.into()],
            )
            .expect("storage table lookup failed")
            .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)))
            .collect()
    })
}

fn view_exists(name: &str) -> bool {
    let (schema, rel) = name.split_once('.').unwrap_or(("public", name));
    crate::spiu::one::<bool>(
        "SELECT true FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = $1 AND c.relname = $2",
        &[schema.into(), rel.into()],
    )
    .unwrap_or(None)
    .unwrap_or(false)
}

/// Create the union view for a type if it does not exist yet. Views are dropped
/// wholesale whenever the schema changes, so "exists" is a valid freshness test.
///
/// Views are created lazily by whoever queries first, and most roles cannot
/// create anything in `og_data` — so a role without that privilege builds the
/// view through `og__ensure_view`, which runs as the extension owner. The view
/// is `security_invoker`, so who created it does not change who may read
/// through it.
///
/// One builder at a time (D27). Sessions that found the view missing at the
/// same moment used to create it side by side, and all but one failed with
/// `duplicate key value violates unique constraint "pg_type_typname_nsp_index"`.
/// The builder now holds the view's build lock until it commits. A session
/// that finds the lock taken — another reader building it, or a writer
/// rebuilding it after a schema change — does not wait for that transaction:
/// it reads the view's body inline, `(SELECT … UNION ALL …)`, which is what
/// the planner expands the view to anyway, and does not cache the SQL.
pub fn ensure_view(tid: i32, is_edge: bool) -> String {
    let view = if is_edge { edge_view(tid) } else { node_view(tid) };
    if view_exists(&view) {
        return view;
    }
    if !crate::catalog::schema_lock::try_view_build_lock(tid, is_edge) {
        CREATED_VIEW.with(|c| c.set(true));
        return format!("({})", view_body(tid, is_edge, &[]).0);
    }
    // Someone may have committed it between the look and the lock.
    unsafe { pgrx::pg_sys::AcceptInvalidationMessages() };
    if view_exists(&view) {
        return view;
    }
    let can_create = crate::spiu::one::<bool>(
        "SELECT has_schema_privilege('og_data', 'CREATE')",
        &[],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    CREATED_VIEW.with(|c| c.set(true));
    if can_create {
        build_view(tid, is_edge)
    } else {
        crate::spiu::one_mut::<String>(
            "SELECT og__ensure_view($1, $2)",
            &[tid.into(), is_edge.into()],
        )
        .unwrap_or_else(|e| error!("failed to build type view for type {tid}: {e}"))
        .unwrap_or(view)
    }
}

/// Build a generated type view as the extension owner. It takes a type id and
/// a flag, and can only ever produce the view `ensure_view` would have built.
#[allow(non_snake_case)]
#[pg_extern(security_definer)]
#[search_path(@extschema@, pg_catalog, pg_temp)]
fn og__ensure_view(tid: i32, is_edge: bool) -> String {
    let view = if is_edge { edge_view(tid) } else { node_view(tid) };
    if view_exists(&view) {
        return view;
    }
    build_view(tid, is_edge)
}

fn build_view(tid: i32, is_edge: bool) -> String {
    let view = if is_edge { edge_view(tid) } else { node_view(tid) };
    let (body, _) = view_body(tid, is_edge, &[]);
    create_view(tid, &view, &body);
    view
}

fn create_view(tid: i32, view: &str, body: &str) {
    Spi::run(&format!("CREATE OR REPLACE VIEW {view}{} AS {body}", crate::spiu::VIEW_SECURITY))
        .unwrap_or_else(|e| error!("failed to build type view for type {tid}: {e}"));
    crate::catalog::privileges::apply_to_view(tid, view);
}

/// The view's `SELECT … UNION ALL …` and its column names in order.
///
/// `lead` is a column order to keep: the columns of the view as it stands,
/// when it is being rebuilt in place. They come first, in that order, and the
/// columns the schema change added follow — which is the one shape `CREATE OR
/// REPLACE VIEW` accepts. Empty for a new view: id, type_id, [src, dst], the
/// properties by name, `__ext`, as always.
fn view_body(tid: i32, is_edge: bool, lead: &[String]) -> (String, Vec<String>) {
    let props = view_properties(tid);
    let tables = concrete_tables(tid, is_edge);

    // (column, select-list type for a branch that lacks it) in output order.
    let mut fixed: Vec<(String, String)> = vec![("id".into(), "int8".into()), ("type_id".into(), "int4".into())];
    if is_edge {
        fixed.push(("src".into(), "int8".into()));
        fixed.push(("dst".into(), "int8".into()));
    }
    let mut natural: Vec<(String, String)> = fixed.clone();
    natural.extend(view_columns(&props));
    natural.push(("__ext".into(), "jsonb".into()));
    let order: Vec<(String, String)> = if lead.is_empty() {
        natural
    } else {
        let mut o: Vec<(String, String)> = lead
            .iter()
            .filter_map(|c| natural.iter().find(|(n, _)| n == c).cloned())
            .collect();
        for c in natural {
            if !o.iter().any(|(n, _)| *n == c.0) {
                o.push(c);
            }
        }
        o
    };

    let mut selects: Vec<String> = Vec::new();
    for (sub, table) in &tables {
        // A temporal type contributes its current rows and, when an instant
        // is set, its history rows — both filtered to that instant (spec 013).
        let temporal = crate::temporal::is_temporal(*sub);
        let mut sources: Vec<(String, String)> = Vec::new();
        if temporal {
            let (cur, open, closed) = crate::temporal::visibility_predicates();
            sources.push((table.clone(), format!(" WHERE {cur}")));
            if let Some(h) = crate::temporal::history_table(table) {
                sources.push((h.clone(), format!(" WHERE {open}")));
                sources.push((h, format!(" WHERE {closed}")));
            }
        } else {
            sources.push((table.clone(), String::new()));
        }
        for (rel, filter) in sources {
            let own = own_columns(&rel);
            let cols: Vec<String> = order
                .iter()
                .map(|(col, dt)| match col.as_str() {
                    "type_id" => format!("{sub}::int4 AS type_id"),
                    "id" | "src" | "dst" | "__ext" => col.clone(),
                    _ if own.contains(col) => col.clone(),
                    _ => format!("NULL::{dt} AS {col}"),
                })
                .collect();
            selects.push(format!("SELECT {} FROM {}{}", cols.join(", "), rel, filter));
        }
    }

    if selects.is_empty() {
        // Abstract type with no concrete descendants: an empty, correctly shaped relation.
        let cols: Vec<String> = order.iter().map(|(col, dt)| format!("NULL::{dt} AS {col}")).collect();
        selects.push(format!("SELECT {} WHERE false", cols.join(", ")));
    }
    (selects.join("\nUNION ALL\n"), order.into_iter().map(|(c, _)| c).collect())
}

/// Union views a change to the types `tids` makes stale: the views of each
/// type and of every ancestor, because a view stacks its type's descendants.
/// Views of unrelated types — even in the same graph — stay valid.
pub fn affected_views(tids: &[i32]) -> Vec<(i32, bool)> {
    let mut out: Vec<(i32, bool)> = Vec::new();
    for t in tids {
        for a in labeling::og_supertypes(*t) {
            for e in [false, true] {
                if !out.contains(&(a, e)) {
                    out.push((a, e));
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// What a schema change rebuilding `views` must lock first (see
/// `schema_lock::lock_all_or_nothing`): each view's build lock, and the view
/// itself where it exists.
pub fn view_needs(views: &[(i32, bool)]) -> Vec<crate::catalog::schema_lock::Need> {
    use crate::catalog::schema_lock::Need;
    let mut needs: Vec<Need> = views.iter().map(|(t, e)| Need::ViewBuild(*t, *e)).collect();
    needs.extend(
        views
            .iter()
            .map(|(t, e)| Need::Relation(if *e { edge_view(*t) } else { node_view(*t) })),
    );
    needs
}

/// Rebuild, in place, those of `views` that exist (D27).
///
/// Before, every schema change dropped every union view of the graph and left
/// the next reader to build them again. Readers that had already compiled a
/// reference to `v_<tid>` failed with "relation does not exist", readers that
/// found it missing at the same time collided creating it, and the drop is what
/// closed the deadlock with a reader that held the view and wanted the table.
///
/// When the change only adds columns, the view is replaced with `CREATE OR
/// REPLACE VIEW`, keeping its existing columns in place and appending the new
/// ones: same OID, so whatever depends on it survives and a reader waiting on
/// it carries on with the new definition. When a column disappeared or changed
/// type, the view is dropped and built again under the same name (a reader
/// waiting on the old one resolves the name again once the change commits).
/// Views that do not exist are left to be built on first read.
///
/// The caller holds the views' locks (`view_needs`).
pub fn refresh_views(views: &[(i32, bool)]) {
    for (tid, is_edge) in views {
        let view = if *is_edge { edge_view(*tid) } else { node_view(*tid) };
        let current = view_column_types(&view);
        if current.is_empty() {
            continue;
        }
        if crate::cypher::views::graph_of_type(*tid).is_none() {
            // The type itself is gone; nothing to rebuild it from.
            Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
            continue;
        }
        let lead: Vec<String> = current.iter().map(|(c, _)| c.clone()).collect();
        let (body, cols) = view_body(*tid, *is_edge, &lead);
        let wanted = column_types_of(&body, &cols);
        let in_place = current.iter().all(|(c, t)| wanted.iter().any(|(wc, wt)| wc == c && wt == t))
            && cols.iter().take(lead.len()).eq(lead.iter());
        if !in_place {
            Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
            let (body, _) = view_body(*tid, *is_edge, &[]);
            create_view(*tid, &view, &body);
        } else {
            create_view(*tid, &view, &body);
        }
    }
}

/// Drop `views` (those that exist). For a change that alters a column the views
/// select — `ALTER COLUMN … TYPE` is refused while a view depends on it — and
/// that rebuilds them with `refresh_dropped` afterwards. The caller holds the
/// views' locks.
pub fn drop_views(views: &[(i32, bool)]) -> Vec<(i32, bool)> {
    let mut dropped = Vec::new();
    for (tid, is_edge) in views {
        let view = if *is_edge { edge_view(*tid) } else { node_view(*tid) };
        if view_exists(&view) {
            Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
            dropped.push((*tid, *is_edge));
        }
    }
    dropped
}

/// Build again the views `drop_views` dropped, in the same transaction, so no
/// reader ever finds them missing.
pub fn refresh_dropped(views: &[(i32, bool)]) {
    for (tid, is_edge) in views {
        if graph_of_type(*tid).is_some() {
            build_view(*tid, *is_edge);
        }
    }
}

/// (column, type) of an existing relation, in column order. Empty when it
/// does not exist.
fn view_column_types(rel: &str) -> Vec<(String, String)> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT a.attname::text, format_type(a.atttypid, NULL)
                   FROM pg_attribute a
                  WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY a.attnum",
                None,
                &[rel.into()],
            )
            .expect("view column lookup failed")
            .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
            .collect()
    })
}

/// (column, type) the body would produce, without creating anything: the
/// result description of the body run for zero rows.
fn column_types_of(body: &str, cols: &[String]) -> Vec<(String, String)> {
    let oids: Vec<pgrx::pg_sys::Oid> = Spi::connect(|client| {
        match client.select(&format!("SELECT * FROM ({body}) _b LIMIT 0"), None, &[]) {
            Ok(t) => (1..=t.columns().unwrap_or(0))
                .map(|i| t.column_type_oid(i).map(|o| o.value()).unwrap_or(pgrx::pg_sys::InvalidOid))
                .collect(),
            Err(_) => Vec::new(),
        }
    });
    cols.iter().cloned().zip(oids.into_iter().map(format_type)).collect()
}

fn format_type(oid: pgrx::pg_sys::Oid) -> String {
    crate::spiu::one::<String>("SELECT format_type($1, NULL)", &[oid.into()])
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Each physical column once. While a property is being renamed (spec 012) it
/// has two names for one column, and a view cannot select a column twice.
fn view_columns(props: &BTreeMap<String, (String, String)>) -> Vec<(String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    props
        .values()
        .filter(|(col, _)| seen.insert(col.clone()))
        .cloned()
        .collect()
}

fn own_columns(table: &str) -> Vec<String> {
    let (schema, rel) = table.split_once('.').unwrap_or(("public", table));
    Spi::connect(|client| {
        client
            .select(
                "SELECT a.attname::text FROM pg_attribute a
                   JOIN pg_class c ON c.oid = a.attrelid
                   JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
                None,
                &[schema.into(), rel.into()],
            )
            .expect("column lookup failed")
            .filter_map(|r| r.get::<String>(1).ok().flatten())
            .collect()
    })
}

/// Invalidate the generated views of one graph. Called on any schema change.
///
/// Scoped on purpose. A generated view encodes its type's descendant set, so a
/// schema change does invalidate it — but only within the graph that changed:
/// `og_create_type` resolves parents with `type_id(gid, name)`, so an
/// inheritance chain never leaves its graph.
///
/// Dropping every view instead made one graph's writes break another graph's
/// reads. Views are rebuilt lazily, so a reader that had already compiled a
/// reference to `og_data.v_<tid>` failed with `relation … does not exist` and
/// the next attempt succeeded — a one-shot error that points nowhere near its
/// cause.
pub fn drop_views_for_graph(graph_id: i32) {
    let views: Vec<String> = Spi::connect(|client| {
        client
            .select(
                "SELECT 'og_data.' || c.relname
                   FROM pg_class c
                   JOIN pg_namespace n ON n.oid = c.relnamespace
                   JOIN og_catalog.type t
                     ON c.relname = 'v_'  || t.type_id::text
                     OR c.relname = 've_' || t.type_id::text
                  WHERE n.nspname = 'og_data' AND c.relkind = 'v'
                    AND t.graph_id = $1",
                None,
                &[graph_id.into()],
            )
            .expect("view scan failed")
            .filter_map(|r| r.get::<String>(1).ok().flatten())
            .collect()
    });
    for v in views {
        Spi::run(&format!("DROP VIEW IF EXISTS {v} CASCADE")).ok();
    }
}

/// The graph a type belongs to, for callers that hold a `type_id` rather than a
/// graph.
pub fn graph_of_type(tid: i32) -> Option<i32> {
    crate::spiu::one::<i32>("SELECT graph_id FROM og_catalog.type WHERE type_id = $1", &[tid.into()])
        .ok()
        .flatten()
}
