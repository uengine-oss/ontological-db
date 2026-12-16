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
    view_properties_without(tid, &[])
}

/// [`view_properties`] leaving out the types in `exclude` (a type about to be
/// dropped or to lose its table, D37).
fn view_properties_without(tid: i32, exclude: &[i32]) -> BTreeMap<String, (String, String)> {
    let subs: Vec<i32> = labeling::og_subtypes(tid).into_iter().filter(|t| !exclude.contains(t)).collect();
    view_properties_among(subs)
}

/// [`view_properties`] of a type whose subtypes (itself included) the caller
/// knows already: `subs` (D45).
pub fn view_properties_among(subs: Vec<i32>) -> BTreeMap<String, (String, String)> {
    let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
    Spi::connect(|client| {
        let rows = client
            .select(
                "SELECT name, column_name, data_type FROM og_catalog.property
                  WHERE type_id = ANY($1) ORDER BY type_id, name",
                None,
                &[subs.into()],
            )
            .expect("property lookup failed");
        for r in rows {
            let name: String = r.get(1).unwrap().unwrap();
            let col: String = r.get(2).unwrap().unwrap();
            let dt: String = r.get(3).unwrap().unwrap();
            // Subtypes may declare the same property with different types
            // (`tier` text on one, int8 on another): the view needs one type
            // per column, or its UNION ALL fails to build.
            match map.get_mut(&name) {
                None => {
                    map.insert(name, (col, dt));
                }
                Some((_, have)) if *have != dt => *have = common_type(have, &dt),
                Some(_) => {}
            }
        }
    });
    map
}

/// One SQL type both columns convert to: the wider integer, numeric for mixed
/// numbers, text otherwise.
fn common_type(a: &str, b: &str) -> String {
    const INT: &[&str] = &["int2", "int4", "int8"];
    const NUM: &[&str] = &["int2", "int4", "int8", "numeric", "float4", "float8"];
    if INT.contains(&a) && INT.contains(&b) {
        "int8".into()
    } else if NUM.contains(&a) && NUM.contains(&b) {
        "numeric".into()
    } else {
        "text".into()
    }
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

/// Create the union view for a type if it does not exist yet. Every schema
/// change rebuilds the views it affects in the same transaction, holding them
/// (D27, D37), so "exists" is a valid freshness test.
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
        return format!("({})", view_body(tid, is_edge, &[], &[]).0);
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
    let (body, _) = view_body(tid, is_edge, &[], &[]);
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
/// `lead` is a column order to keep, with each column's type: the columns of
/// the view as it stands, when it is being rebuilt in place. They come first,
/// in that order, and the columns the schema change added follow — which is
/// the one shape `CREATE OR REPLACE VIEW` accepts. A lead column the schema no
/// longer has (a dropped property, a removed subtype's column) stays in place
/// as `NULL::<its type>` and reads from no table (D37): the view keeps its OID
/// and stops depending on the column, so the column can then be dropped. No
/// compiled query selects it, because the compiler takes properties from the
/// catalog. Empty for a new view: id, type_id, [src, dst], the properties by
/// name, `__ext`, as always.
///
/// `exclude` leaves those types' tables and properties out — a type about to
/// be dropped or to have its storage replaced.
fn view_body(tid: i32, is_edge: bool, lead: &[(String, String)], exclude: &[i32]) -> (String, Vec<String>) {
    let props = view_properties_without(tid, exclude);
    let tables: Vec<(i32, String)> =
        concrete_tables(tid, is_edge).into_iter().filter(|(t, _)| !exclude.contains(t)).collect();

    // (column, select-list type for a branch that lacks it) in output order.
    let mut fixed: Vec<(String, String)> = vec![("id".into(), "int8".into()), ("type_id".into(), "int4".into())];
    if is_edge {
        fixed.push(("src".into(), "int8".into()));
        fixed.push(("dst".into(), "int8".into()));
    }
    let mut natural: Vec<(String, String)> = fixed.clone();
    natural.extend(view_columns(&props));
    natural.push(("__ext".into(), "jsonb".into()));
    let mut stale: Vec<String> = Vec::new();
    let order: Vec<(String, String)> = if lead.is_empty() {
        natural
    } else {
        let mut o: Vec<(String, String)> = lead
            .iter()
            .map(|(c, t)| match natural.iter().find(|(n, _)| n == c) {
                Some(found) => found.clone(),
                None => {
                    stale.push(c.clone());
                    (c.clone(), t.clone())
                }
            })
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
                    // A no-op when the column already has the view's type; converts
                    // it when subtypes disagree (see view_properties_among).
                    _ if own.contains(col) && !stale.contains(col) => format!("{col}::{dt} AS {col}"),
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
/// The view is replaced with `CREATE OR REPLACE VIEW`, keeping its existing
/// columns in place and appending new ones: same OID, so whatever depends on it
/// survives and a reader waiting on it carries on with the new definition. A
/// column the schema no longer has stays as a typed NULL (see `view_body`), so
/// a property or subtype going away is in place too (D37). Only a column that
/// changed type cannot be: then the view is dropped and built again under the
/// same name (a reader waiting on the old one resolves the name again once the
/// change commits) — unless a view outside the engine's own depends on it,
/// which is refused (`refuse_user_views`) rather than dropped with it.
/// Views that do not exist are left to be built on first read.
///
/// The caller holds the views' locks (`view_needs`).
pub fn refresh_views(views: &[(i32, bool)]) {
    refresh_views_without(views, &[]);
}

/// [`refresh_views`] with the types in `exclude` left out of every view (D37):
/// run before a type's table is dropped or replaced, so the views stop reading
/// it and the `DROP … CASCADE` that follows takes none of them along.
/// A view of an excluded type itself is rebuilt too (without its own table);
/// a caller removing the type drops that view itself.
pub fn refresh_views_without(views: &[(i32, bool)], exclude: &[i32]) {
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
        if declares_conflicting_types(*tid, exclude) {
            // The types under this view declare one column with two types —
            // a constraint's placeholder adopted under a parent, a moment
            // before the write that retypes it. No view can stack them now;
            // drop it and let the next reader build it, as before D37.
            refuse_user_views(&[(*tid, *is_edge)]);
            Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
            continue;
        }
        let lead: Vec<(String, String)> = current.iter().map(|(c, _, full)| (c.clone(), full.clone())).collect();
        let (body, cols) = view_body(*tid, *is_edge, &lead, exclude);
        let wanted = column_types_of(&body, &cols);
        let in_place = current.iter().all(|(c, t, _)| wanted.iter().any(|(wc, wt)| wc == c && wt == t))
            && cols.iter().take(lead.len()).eq(lead.iter().map(|(c, _)| c));
        if !in_place {
            refuse_user_views(&[(*tid, *is_edge)]);
            Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
            let (body, _) = view_body(*tid, *is_edge, &[], exclude);
            create_view(*tid, &view, &body);
        } else {
            create_view(*tid, &view, &body);
        }
    }
}

/// Do the types under `tid` (less `exclude`) declare one column with two
/// different types? Then their union view cannot be built until a write
/// settles it.
fn declares_conflicting_types(tid: i32, exclude: &[i32]) -> bool {
    let subs: Vec<i32> = labeling::og_subtypes(tid).into_iter().filter(|t| !exclude.contains(t)).collect();
    crate::spiu::one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM og_catalog.property WHERE type_id = ANY($1)
                         GROUP BY column_name HAVING count(DISTINCT data_type) > 1)",
        &[subs.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false)
}

/// Views of anyone else's that are defined on one of `views` (a user's
/// `CREATE VIEW … AS SELECT … FROM og_data.v_<tid>`), as schema-qualified
/// names. The engine's own views never read a union view.
pub fn user_views_on(views: &[(i32, bool)]) -> Vec<String> {
    let names: Vec<String> =
        views.iter().map(|(t, e)| if *e { edge_view(*t) } else { node_view(*t) }).collect();
    Spi::connect(|client| {
        client
            .select(
                "SELECT DISTINCT format('%I.%I', n.nspname, v.relname)
                   FROM unnest($1::text[]) AS u(name)
                   JOIN pg_depend d ON d.refobjid = to_regclass(u.name)
                                   AND d.refclassid = 'pg_class'::regclass
                                   AND d.classid = 'pg_rewrite'::regclass
                   JOIN pg_rewrite r ON r.oid = d.objid
                   JOIN pg_class v ON v.oid = r.ev_class
                   JOIN pg_namespace n ON n.oid = v.relnamespace
                  WHERE v.oid <> d.refobjid
                  ORDER BY 1",
                None,
                &[names.into()],
            )
            .expect("dependent view lookup failed")
            .filter_map(|r| r.get::<String>(1).ok().flatten())
            .collect()
    })
}

/// Refuse a change that would have to drop one of `views` while a view outside
/// the engine depends on it (D37). `DROP VIEW … CASCADE` used to take such a
/// view along without a word; the engine cannot rebuild it (its definition,
/// owner, grants and whatever depends on it in turn are the user's), so the
/// change is refused instead, naming the views — the same answer PostgreSQL
/// gives for `ALTER COLUMN … TYPE` under a view, and the one the int8 → float8
/// promotion already gave for a user's view on the type's table.
pub fn refuse_user_views(views: &[(i32, bool)]) {
    let users = user_views_on(views);
    if users.is_empty() {
        return;
    }
    let rebuilt: Vec<String> =
        views.iter().map(|(t, e)| if *e { edge_view(*t) } else { node_view(*t) }).collect();
    ereport!(
        ERROR,
        pgrx::PgSqlErrorCode::ERRCODE_DEPENDENT_OBJECTS_STILL_EXIST,
        format!(
            "this schema change has to rebuild {} with a column of a different type, and view(s) {} \
             depend on it",
            rebuilt.join(", "),
            users.join(", ")
        ),
        "drop those views, repeat the statement, and create them again"
    );
}

/// Drop `views` (those that exist). For a change that alters a column the views
/// select — `ALTER COLUMN … TYPE` is refused while a view depends on it — and
/// that rebuilds them with `refresh_dropped` afterwards. The caller holds the
/// views' locks. Refused, before anything is dropped, when a view outside the
/// engine depends on one of them (`refuse_user_views`).
pub fn drop_views(views: &[(i32, bool)]) -> Vec<(i32, bool)> {
    let existing: Vec<(i32, bool)> = views
        .iter()
        .filter(|(t, e)| view_exists(&if *e { edge_view(*t) } else { node_view(*t) }))
        .copied()
        .collect();
    refuse_user_views(&existing);
    for (tid, is_edge) in &existing {
        let view = if *is_edge { edge_view(*tid) } else { node_view(*tid) };
        Spi::run(&format!("DROP VIEW IF EXISTS {view} CASCADE")).ok();
    }
    existing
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

/// The union views of graph `gid` that exist now — for a change whose effect
/// on the hierarchy is too wide to work out view by view (TypeQL `define`,
/// `og_relabel`), which locks and rebuilds them all in place (D37).
pub fn graph_views(gid: i32) -> Vec<(i32, bool)> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT t.type_id, c.relname LIKE 've\\_%'
                   FROM og_catalog.type t
                   JOIN pg_class c ON c.relname IN ('v_' || t.type_id, 've_' || t.type_id)
                                  AND c.relnamespace = 'og_data'::regnamespace AND c.relkind = 'v'
                  WHERE t.graph_id = $1
                  ORDER BY 1, 2",
                None,
                &[gid.into()],
            )
            .expect("view scan failed")
            .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<bool>(2).ok()??)))
            .collect()
    })
}

/// The relations of types `tids` a DDL statement on them locks: storage table,
/// history table, alias view (D37). Names that do not resolve need nothing.
pub fn type_relation_needs(tids: &[i32]) -> Vec<crate::catalog::schema_lock::Need> {
    use crate::catalog::schema_lock::Need;
    let mut needs = Vec::new();
    for t in tids {
        if let Some(name) = crate::catalog::types::try_type_name(*t) {
            needs.push(Need::Relation(crate::catalog::types::alias_view_name(&name)));
        }
        if let Some(table) = crate::catalog::types::storage_table(*t) {
            if let Some(h) = crate::temporal::history_table(&table) {
                needs.push(Need::Relation(h));
            }
            needs.push(Need::Relation(table));
        }
    }
    needs
}

/// The shared registries, when dropping the tables of `tids` changes the set
/// of RLS node types: the `og_rls_ddl` event trigger then rewrites their read
/// policies (`ALTER POLICY`, `ACCESS EXCLUSIVE`) after the drop, and they have
/// to be locked with everything else, up front (D37).
pub fn rls_registry_needs(tids: &[i32]) -> Vec<crate::catalog::schema_lock::Need> {
    let tables: Vec<String> = tids.iter().filter_map(|t| crate::catalog::types::storage_table(*t)).collect();
    let rls = crate::spiu::one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_class WHERE oid = ANY (SELECT to_regclass(n)::oid FROM unnest($1::text[]) n)
                          AND relrowsecurity)",
        &[tables.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(true);
    if !rls {
        return Vec::new();
    }
    ["og_data.og_node", "og_data.og_edge", "og_data.og_adj", "og_data.og_role_player"]
        .iter()
        .map(|r| crate::catalog::schema_lock::Need::Relation(r.to_string()))
        .collect()
}

/// Start a schema change of graph `gid` that is not growth (D37): take the
/// catalog lock, then — all at once or none — the union views of `view_tids`
/// and their ancestors (which the change will rebuild in place), the tables,
/// history tables and alias views of `rel_tids` (which its DDL alters), and
/// `extra`. Returns the views to pass to [`refresh_views`] once the change is
/// made. Before D37 these paths ran their DDL first and then dropped every view
/// of the graph: a reader holding one of those views and waiting for a table
/// the DDL held deadlocked with it, and a reader that had compiled a view name
/// just before got "relation does not exist".
pub fn begin_change(
    gid: i32,
    view_tids: &[i32],
    rel_tids: &[i32],
    extra: Vec<crate::catalog::schema_lock::Need>,
) -> Vec<(i32, bool)> {
    labeling::lock_graph_catalog(gid);
    let views = affected_views(view_tids);
    let mut needs = view_needs(&views);
    needs.extend(type_relation_needs(rel_tids));
    needs.extend(extra);
    crate::catalog::schema_lock::lock_all_or_nothing(&needs);
    views
}

/// [`begin_change`] for every union view of the graph that exists.
pub fn begin_graph_change(gid: i32, extra: Vec<crate::catalog::schema_lock::Need>) -> Vec<(i32, bool)> {
    labeling::lock_graph_catalog(gid);
    let views = graph_views(gid);
    let mut needs = view_needs(&views);
    needs.extend(extra);
    crate::catalog::schema_lock::lock_all_or_nothing(&needs);
    views
}

/// (column, type, type with modifier) of an existing relation, in column
/// order. Empty when it does not exist.
fn view_column_types(rel: &str) -> Vec<(String, String, String)> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT a.attname::text, format_type(a.atttypid, NULL), format_type(a.atttypid, a.atttypmod)
                   FROM pg_attribute a
                  WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped
                  ORDER BY a.attnum",
                None,
                &[rel.into()],
            )
            .expect("view column lookup failed")
            .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<String>(3).ok()??)))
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
