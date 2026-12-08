//! Graph storage — spec 001.
//!
//! Write paths live here in Rust because they must keep three structures in
//! lock-step inside one transaction (spec 001 FR-012): the registry, the typed
//! property table, and both directions of the adjacency segment.
//!
//! Read paths are deliberately **not** here. The Cypher compiler emits SQL that
//! touches `og_data.og_adj` directly so the PostgreSQL planner sees the whole
//! traversal — that is the difference between this design and a function-call
//! pipeline the optimiser cannot look into.

pub mod adjacency;
pub mod stats;
pub mod traverse;

use crate::catalog::{labeling, types};
use crate::id;
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::Value;

/// Allocate the next local id inside a type's 36-bit space and compose the
/// full identifier.
pub fn alloc_id(type_id: i32) -> i64 {
    let local = crate::spiu::one_mut::<i64>(
        "INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES ($1, 2)
         ON CONFLICT (type_id) DO UPDATE SET next_id = og_id_alloc.next_id + 1
         RETURNING next_id - 1",
        &[type_id.into()],
    )
    .expect("id allocation failed")
    .unwrap();
    id::make_id(0, type_id, local)
}

struct PropPlan {
    columns: Vec<String>,
    exprs: Vec<String>,
    declared: Vec<String>,
    /// Does the payload carry anything that is not a declared column? Only
    /// then does a write touch `__ext` — which matters now that writing it is
    /// a privilege of its own (spec 014: a writer granted named properties
    /// holds no privilege on the overflow payload).
    ext_needed: bool,
}

/// Build the column list / value expressions for a property payload.
///
/// Declared properties become real columns; everything else is funnelled into
/// `__ext`.  All values are extracted from ONE bound jsonb parameter, so no
/// user value is ever interpolated into SQL text (spec 003 FR-026).
/// The column type a JSON value wants.
///
/// Scalars only. An array or an object stays in the extension payload on
/// purpose: the one array property that matters here is `embedding`, and it is
/// declared as `vector(N)` by `og_add_embedding` when a vector index is
/// created. Declaring it as jsonb first would take that away.
fn infer_column_type(v: &Value) -> Option<&'static str> {
    match v {
        Value::Bool(_) => Some("bool"),
        Value::Number(n) => Some(if n.is_i64() || n.is_u64() { "int8" } else { "float8" }),
        Value::String(_) => Some("text"),
        _ => None,
    }
}

/// Column types this module is allowed to widen. Exactly the ones it can
/// create by inference — anything else was declared deliberately.
const WIDENABLE: &[&str] = &["bool", "int8", "float8"];

/// Can a column of `declared` hold a value that wants `wanted`?
fn type_accepts(declared: &str, wanted: &str) -> bool {
    if declared == wanted {
        return true;
    }
    // Widening within numbers is fine; everything else is not.
    matches!((declared, wanted), ("float8", "int8") | ("numeric", "int8") | ("numeric", "float8"))
}

/// Declare properties this type has not seen before, so they become real
/// columns instead of living in `__ext`.
///
/// Why this is worth doing at write time: a Cypher application never declares
/// anything — Neo4j has no schema to declare against. Without this every
/// property a Cypher app writes lands in the jsonb payload, where it cannot be
/// indexed, has no statistics, and (before this) lost its type on the way out.
///
/// A property whose value later disagrees with its column is **widened to
/// text** rather than refused. Neo4j allows a property to hold different types
/// on different nodes; text is the one column type that can represent all of
/// them, and widening is one-way so it cannot oscillate.
fn declare_new_props(type_id: i32, props: &Value, existing: &[(String, String, String)]) -> bool {
    let Some(obj) = props.as_object() else { return false };
    // Only a key that is new, or whose column must widen, needs anything done —
    // and only then is it worth asking whether this role may do it.
    let needs_work = obj.iter().any(|(key, value)| match infer_column_type(value) {
        None => false,
        Some(want) => match existing.iter().find(|(n, _, _)| n == key) {
            None => true,
            Some((_, _, dtype)) => WIDENABLE.contains(&dtype.as_str()) && !type_accepts(dtype, want),
        },
    });
    if !needs_work || !crate::security::can_change_schema() {
        // A writer may not change the schema. Undeclared values stay in
        // `__ext`, which is what ADR-025 always said happened here.
        return false;
    }

    let Some((graph, type_name, gid)) = Spi::connect(|client| -> Option<(String, String, i32)> {
        let mut rows = client
            .select(
                "SELECT g.name, t.name, t.graph_id FROM og_catalog.type t
                   JOIN og_catalog.graph g USING (graph_id) WHERE t.type_id = $1",
                Some(1),
                &[type_id.into()],
            )
            .ok()?;
        let r = rows.next()?;
        Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<i32>(3).ok()??))
    }) else {
        return false;
    };

    let mut changed = false;
    let mut widened: Vec<&str> = Vec::new();
    for (key, value) in obj {
        let Some(want) = infer_column_type(value) else { continue };
        match existing.iter().find(|(n, _, _)| n == key) {
            None => {
                // `og_add_property` raises on a duplicate; this branch is the
                // only place that reaches it, and only for names not present.
                if Spi::run_with_args(
                    "SELECT og_add_property($1, $2, $3, $4, false, false)",
                    &[graph.clone().into(), type_name.clone().into(), key.as_str().into(), want.into()],
                )
                .is_ok()
                {
                    changed = true;
                }
            }
            // Widen only what we could have inferred ourselves. A property
            // declared as `vector(1536)` or `timestamptz` was declared on
            // purpose — by `og_add_embedding`, or by an application that knows
            // its own schema — and turning it into text because one write
            // disagreed would destroy that intent. (2026-08-16: doing so broke
            // the vector suite, which is what this guard is for.)
            Some((_, _, dtype))
                if WIDENABLE.contains(&dtype.as_str()) && !type_accepts(dtype, want) =>
            {
                widen_to_text(gid, type_id, &type_name, key, want);
                widened.push(key.as_str());
                changed = true;
            }
            _ => {}
        }
    }
    if !widened.is_empty() {
        // The plan cache is keyed on the schema version (cypher::schema_epoch),
        // and it is per backend: SQL another session compiled against the old
        // column type stays cached until the version moves. `og_add_property`
        // bumps for the branch above; this branch changes a column's type,
        // which is no less a schema change.
        labeling::bump_schema_version(
            gid,
            &format!("widen {type_name}.{} to text", widened.join(", ")),
        );
    }
    changed
}

/// Widen property `key` to `text` on every table that carries its column.
///
/// **The set is the declaration's family, not `type_id`'s subtypes.** A
/// property inherited from a parent is a column copied into each descendant,
/// and the parent's union view (`v_<parent>`) stacks those columns with
/// `UNION ALL`. Widening only the written type and its descendants left the
/// parent's view mixing `int8` and `text` in one column, and that view fails to
/// build — so the next `MATCH (:Parent)` broke because of a write to a child.
/// Hence: every ancestor that declares `key`, and all of their descendants.
///
/// Everything here runs inside the caller's write transaction. The physical
/// `ALTER` comes first and the catalog follows it; a failure anywhere is an
/// error, which rolls back the views dropped, the columns altered and the
/// catalog rows together. Nothing is left half-widened.
///
/// The cost is real and stays: `ALTER COLUMN … TYPE` rewrites each table under
/// `ACCESS EXCLUSIVE` until the write commits (SV-05; restricting when this may
/// happen is the next step, not this one).
fn widen_to_text(gid: i32, type_id: i32, type_name: &str, key: &str, want: &str) {
    // (type_id, column, data_type, storage table, type name)
    let family: Vec<(i32, String, String, Option<String>, String)> = Spi::connect(|client| {
        client
            .select(
                "SELECT p.type_id, p.column_name, p.data_type, t.storage_table, t.name
                   FROM og_catalog.property p
                   JOIN og_catalog.type t USING (type_id)
                  WHERE p.name = $2
                    AND p.type_id IN (
                        SELECT d.type_id
                          FROM og_catalog.property rp
                          JOIN og_catalog.type_label a ON a.type_id = rp.type_id
                          JOIN og_catalog.type_label d
                            ON d.graph_id = a.graph_id
                           AND d.lft >= a.lft AND d.rgt <= a.rgt
                         WHERE rp.name = $2 AND rp.type_id = ANY($1))
                  ORDER BY p.type_id",
                None,
                &[labeling::og_supertypes(type_id).into(), key.into()],
            )
            .expect("property family lookup failed")
            .filter_map(|r| {
                Some((
                    r.get::<i32>(1).ok()??,
                    r.get::<String>(2).ok()??,
                    r.get::<String>(3).ok()??,
                    r.get::<String>(4).ok()?,
                    r.get::<String>(5).ok()??,
                ))
            })
            .collect()
    });
    // Members already at `text` need nothing; members declared as something we
    // could not have inferred were declared on purpose (see WIDENABLE).
    let members: Vec<_> = family
        .into_iter()
        .filter(|(_, _, dt, _, _)| WIDENABLE.contains(&dt.as_str()))
        .collect();

    // A virtual type's storage is a view over a foreign table, cast to the
    // declared type. There is no column here to widen, and widening the rest
    // of the family without it would leave the parent's union view unbuildable.
    // Refuse before touching anything.
    for (sub, _, dt, _, name) in &members {
        if let Some(source) = crate::fabric::virtual_source(*sub) {
            error!(
                "cannot store a {want} value in '{key}' on '{type_name}': the property is {dt}, \
                 and widening it to text would also have to change the virtual type '{name}', \
                 whose rows live in {source}. write a {dt} value, or use another property name"
            );
        }
    }

    // `v_<tid>` / `ve_<tid>` select this column, and PostgreSQL refuses to
    // alter the type of a column a view depends on — so once anyone had read
    // the type, this write failed and took the whole transaction with it (the
    // PDF's "case B"). The graph's views, not the type's: a subtype's table is
    // a branch of every ancestor's union view. They are rebuilt lazily.
    crate::cypher::views::drop_views_for_graph(gid);

    let mut done_ids: Vec<i32> = Vec::new();
    let mut done_cols: Vec<String> = Vec::new();
    for (sub, col, dt, table, name) in &members {
        let Some(table) = table else {
            // Abstract: no table, but the catalog row still has to agree with
            // its descendants, or the union view would cast NULL to the old type.
            done_ids.push(*sub);
            done_cols.push(col.clone());
            continue;
        };

        // Whatever else still depends on the column. The type's own alias view
        // (`og_data."<name>"`, `SELECT *`) is ours to rebuild; anything else —
        // a user's view, a query-defined virtual node over this table — is
        // not, and dropping it silently would be worse than refusing.
        let mut has_alias = false;
        let mut blockers: Vec<String> = Vec::new();
        let hist = crate::temporal::history_table(table);
        for rel in std::iter::once(table.as_str()).chain(hist.as_deref()) {
            for (schema, view) in dependent_views(rel, col) {
                if rel == table.as_str() && schema == "og_data" && &view == name {
                    has_alias = true;
                } else {
                    blockers.push(format!("{schema}.{view}"));
                }
            }
        }
        if !blockers.is_empty() {
            error!(
                "cannot store a {want} value in '{key}' on '{type_name}': the property is {dt}, \
                 and widening it to text is blocked by view(s) {} reading {table}.{col}. \
                 drop or redefine those views, or write a {dt} value",
                blockers.join(", ")
            );
        }

        if has_alias {
            types::drop_alias_view(name);
        }
        Spi::run(&format!("ALTER TABLE {table} ALTER COLUMN {col} TYPE text USING {col}::text"))
            .unwrap_or_else(|e| error!("could not widen {table}.{col} to text: {e}"));
        // A temporal type's history table mirrors the storage table's columns;
        // the capture trigger copies whole rows into it, so it must follow.
        // `sync_history` raises on failure itself.
        crate::temporal::sync_history(*sub);
        if has_alias {
            types::ensure_alias_view(*sub, name, table);
        }
        done_ids.push(*sub);
        done_cols.push(col.clone());
    }

    // By (type, column) rather than by name: while a property is being renamed
    // (spec 012) two names share one column, and both must say `text`.
    Spi::run_with_args(
        "UPDATE og_catalog.property p SET data_type = 'text'
           FROM unnest($1::int4[], $2::text[]) AS m(type_id, column_name)
          WHERE p.type_id = m.type_id AND p.column_name = m.column_name",
        &[done_ids.into(), done_cols.into()],
    )
    .unwrap_or_else(|e| error!("could not record '{key}' as text: {e}"));
}

/// Views (plain or materialised) that read column `col` of `table`, as
/// (schema, name). Empty when the table does not exist.
fn dependent_views(table: &str, col: &str) -> Vec<(String, String)> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT DISTINCT n.nspname::text, v.relname::text
                   FROM pg_depend d
                   JOIN pg_rewrite r ON r.oid = d.objid
                   JOIN pg_class v ON v.oid = r.ev_class
                   JOIN pg_namespace n ON n.oid = v.relnamespace
                   JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
                  WHERE d.classid = 'pg_rewrite'::regclass
                    AND d.refclassid = 'pg_class'::regclass
                    AND d.refobjid = to_regclass($1)
                    AND a.attname = $2
                    AND v.oid <> d.refobjid",
                None,
                &[table.into(), col.into()],
            )
            .expect("view dependency lookup failed")
            .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
            .collect()
    })
}

fn plan_props(type_id: i32, props: &Value, param: &str) -> PropPlan {
    crate::security::check_reserved_keys(props);
    let rows: Vec<(String, String, String)> = Spi::connect(|client| {
        client
            .select(
                "SELECT name, column_name, data_type FROM og_catalog.property WHERE type_id = $1",
                None,
                &[type_id.into()],
            )
            .expect("property lookup failed")
            .map(|r| {
                (
                    r.get::<String>(1).unwrap().unwrap(),
                    r.get::<String>(2).unwrap().unwrap(),
                    r.get::<String>(3).unwrap().unwrap(),
                )
            })
            .collect()
    });

    // Promote anything new to a real column before planning the write.
    let rows = if declare_new_props(type_id, props, &rows) {
        Spi::connect(|client| {
            client
                .select(
                    "SELECT name, column_name, data_type FROM og_catalog.property WHERE type_id = $1",
                    None,
                    &[type_id.into()],
                )
                .expect("property lookup failed")
                .map(|r| {
                    (
                        r.get::<String>(1).unwrap().unwrap(),
                        r.get::<String>(2).unwrap().unwrap(),
                        r.get::<String>(3).unwrap().unwrap(),
                    )
                })
                .collect()
        })
    } else {
        rows
    };

    let mut plan = PropPlan { columns: vec![], exprs: vec![], declared: vec![], ext_needed: false };
    for (name, col, dtype) in rows {
        plan.declared.push(name.clone());
        if props.get(&name).is_none() {
            continue;
        }
        let lit = quote_json_key(&name);
        let expr = if dtype.ends_with("[]") {
            let elem = dtype.trim_end_matches("[]");
            format!(
                "(SELECT array_agg(x)::{dtype} FROM jsonb_array_elements_text({param}->{lit}) AS t(x_raw), \
                 LATERAL (SELECT t.x_raw::{elem}) AS c(x))"
            )
        } else {
            format!("({param}->>{lit})::{dtype}")
        };
        plan.columns.push(col);
        plan.exprs.push(expr);
    }
    plan.ext_needed = props
        .as_object()
        .map(|o| o.keys().any(|k| !plan.declared.contains(k)))
        .unwrap_or(false);
    plan
}

fn quote_json_key(k: &str) -> String {
    format!("'{}'", k.replace('\'', "''"))
}

fn ext_expr(plan: &PropPlan, param: &str) -> String {
    if plan.declared.is_empty() {
        format!("NULLIF({param}, '{{}}'::jsonb)")
    } else {
        let list = plan
            .declared
            .iter()
            .map(|d| format!("'{}'", d.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        format!("NULLIF({param} - ARRAY[{list}]::text[], '{{}}'::jsonb)")
    }
}

// --------------------------------------------------------------------------
// Nodes
// --------------------------------------------------------------------------

#[pg_extern]
fn og_create_node(graph: &str, type_name: &str, props: default!(JsonB, "'{}'")) -> i64 {
    let gid = types::graph_id(graph);
    let tid = types::type_id(gid, type_name);
    create_node_inner(gid, tid, type_name, props.0)
}

/// A virtual type's storage is a view over rows that live elsewhere. The view
/// would pass an UPDATE or DELETE on to the source if the fabric account had
/// the right to, so the refusal has to happen here, not depend on that grant.
pub fn refuse_virtual_write(tid: i32) {
    if let Some(source) = crate::fabric::virtual_source(tid) {
        let name = types::try_type_name(tid).unwrap_or_else(|| tid.to_string());
        error!(
            "'{name}' is a virtual node type and read-only: its rows live in {source}. \
             Write to the source system, or MATERIALIZE VIRTUAL NODE {name} to take a copy"
        );
    }
}

pub fn create_node_inner(_gid: i32, tid: i32, type_name: &str, props: Value) -> i64 {
    if types::type_kind(tid) != 'e' {
        error!("'{type_name}' is not an entity type");
    }
    let table = types::storage_table(tid)
        .unwrap_or_else(|| error!("'{type_name}' is abstract and cannot be instantiated"));
    refuse_virtual_write(tid);

    let plan = plan_props(tid, &props, "$2");
    let ext = ext_expr(&plan, "$2");

    let mut cols = vec!["id".to_string()];
    let mut vals = vec!["$1".to_string()];
    cols.extend(plan.columns.iter().cloned());
    vals.extend(plan.exprs.iter().cloned());
    if plan.ext_needed {
        cols.push("__ext".into());
        vals.push(ext);
    }
    crate::security::check_write(tid, &table, crate::security::WriteOp::Create, &cols);
    let nid = alloc_id(tid);

    Spi::run_with_args(
        "INSERT INTO og_data.og_node (id, type_id) VALUES ($1, $2)",
        &[nid.into(), tid.into()],
    )
    .expect("node registry insert failed");

    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        cols.join(", "),
        vals.join(", ")
    );
    // Counted before the value is moved into the statement, and reported only
    // once the statement has succeeded.
    let written = props.clone();
    Spi::run_with_args(&sql, &[nid.into(), JsonB(props).into()])
        .unwrap_or_else(|e| error!("node insert failed: {e}"));
    crate::stats::node_created();
    crate::stats::properties_set(&written);

    nid
}

#[pg_extern]
fn og_set_node_props(id: i64, props: JsonB) {
    set_node_props_inner(id, props.0);
}

pub fn set_node_props_inner(id: i64, props: Value) {
    let tid = id::id_type(id);
    refuse_virtual_write(tid);
    let table = types::storage_table(tid).unwrap_or_else(|| error!("unknown type for id {id}"));
    let plan = plan_props(tid, &props, "$2");
    let written = props.clone();
    let mut touched = plan.columns.clone();
    if plan.ext_needed {
        touched.push("__ext".into());
    }
    crate::security::check_write(tid, &table, crate::security::WriteOp::Set, &touched);
    if !plan.ext_needed && plan.columns.is_empty() {
        return;
    }
    if plan.columns.is_empty() {
        let ext = ext_expr(&plan, "$2");
        Spi::run_with_args(
            &format!("UPDATE {table} SET __ext = COALESCE(__ext,'{{}}'::jsonb) || COALESCE({ext},'{{}}'::jsonb) WHERE id = $1"),
            &[id.into(), JsonB(props).into()],
        )
        .expect("update failed");
        crate::stats::properties_set(&written);
        return;
    }
    let sets: Vec<String> = plan
        .columns
        .iter()
        .zip(plan.exprs.iter())
        .map(|(c, e)| format!("{c} = {e}"))
        .collect();
    let ext = ext_expr(&plan, "$2");
    let sql = if plan.ext_needed {
        format!(
            "UPDATE {table} SET {}, __ext = COALESCE(__ext,'{{}}'::jsonb) || COALESCE({ext},'{{}}'::jsonb) WHERE id = $1",
            sets.join(", ")
        )
    } else {
        format!("UPDATE {table} SET {} WHERE id = $1", sets.join(", "))
    };
    Spi::run_with_args(&sql, &[id.into(), JsonB(props).into()]).expect("update failed");
    crate::stats::properties_set(&written);
}

/// Same, for edges.
pub fn set_edge_props_inner(id: i64, props: Value) {
    let tid = id::id_type(id);
    let table = types::storage_table(tid).unwrap_or_else(|| error!("unknown type for id {id}"));
    let plan = plan_props(tid, &props, "$2");
    let written = props.clone();
    let ext = ext_expr(&plan, "$2");
    let mut touched = plan.columns.clone();
    if plan.ext_needed {
        touched.push("__ext".into());
    }
    crate::security::check_write(tid, &table, crate::security::WriteOp::Set, &touched);
    let mut sets: Vec<String> = plan
        .columns
        .iter()
        .zip(plan.exprs.iter())
        .map(|(c, e)| format!("{c} = {e}"))
        .collect();
    if plan.ext_needed {
        sets.push(format!(
            "__ext = COALESCE(__ext,'{{}}'::jsonb) || COALESCE({ext},'{{}}'::jsonb)"
        ));
    }
    if sets.is_empty() {
        return;
    }
    let sql = format!("UPDATE {table} SET {} WHERE id = $1", sets.join(", "));
    Spi::run_with_args(&sql, &[id.into(), JsonB(props).into()]).expect("update failed");
    crate::stats::properties_set(&written);
}

/// Delete a node and every incident edge (DETACH DELETE semantics).
#[pg_extern]
fn og_delete_node(id: i64) -> i64 {
    delete_node_inner(id)
}

pub fn delete_node_inner(id: i64) -> i64 {
    let tid = id::id_type(id);
    refuse_virtual_write(tid);
    if let Some(table) = types::storage_table(tid) {
        crate::security::check_write(tid, &table, crate::security::WriteOp::Delete, &[]);
    }
    let incident: Vec<i64> = Spi::connect(|client| {
        client
            .select(
                "SELECT DISTINCT e FROM og_data.og_adj a, LATERAL unnest(a.eid) AS e
                  WHERE a.src = $1",
                None,
                &[id.into()],
            )
            .expect("incident edge lookup failed")
            .filter_map(|r| r.get::<i64>(1).ok().flatten())
            .collect()
    });
    let mut removed = 0i64;
    for eid in incident {
        removed += delete_edge_inner(eid);
    }
    if let Some(table) = types::storage_table(tid) {
        Spi::run_with_args(&format!("DELETE FROM {table} WHERE id = $1"), &[id.into()])
            .expect("node delete failed");
    }
    Spi::run_with_args("DELETE FROM og_data.og_node WHERE id = $1", &[id.into()])
        .expect("registry delete failed");
    Spi::run_with_args("DELETE FROM og_data.og_adj WHERE src = $1", &[id.into()]).ok();
    // The incident edges counted themselves on the way through.
    crate::stats::node_deleted();
    removed + 1
}

// --------------------------------------------------------------------------
// Edges
// --------------------------------------------------------------------------

#[pg_extern]
fn og_create_edge(
    graph: &str,
    rel_type: &str,
    src: i64,
    dst: i64,
    props: default!(JsonB, "'{}'"),
) -> i64 {
    let gid = types::graph_id(graph);
    let tid = types::type_id(gid, rel_type);
    check_endpoints(gid, graph, rel_type, src, dst);
    create_edge_inner(gid, tid, rel_type, src, dst, props.0)
}

/// Refuse an edge whose endpoints are not nodes of the relation type's graph.
///
/// Only the SQL entry point needs this. Cypher, TypeQL, the RDF loader and the
/// bulk paths reach `create_edge_inner` with ids they have just matched or
/// created, and charging them two more lookups per edge would buy nothing. SQL
/// takes whatever integer the caller typed — and an edge to a node that does
/// not exist is invisible to every reader (the join drops it) and to
/// `og_check_integrity`, which follows adjacency only as far as the edge.
///
/// A virtual node has no `og_node` row: its instances are rows of a foreign
/// table, and a stored edge may point at one (`13_virtual_fabric.sql`, "a
/// stored edge can hang off a virtual node"). For those the graph is still
/// checked but existence is not — confirming it would be a remote query per
/// edge, against a source that may change under us anyway.
fn check_endpoints(gid: i32, graph: &str, rel_type: &str, src: i64, dst: i64) {
    // One round trip for both ends: (ordinal, id, graph_id, graph name,
    // has a registry row, is virtual). The type comes from the id itself.
    let rows: Vec<(i32, i64, Option<i32>, Option<String>, bool, bool)> = Spi::connect(|client| {
        client
            .select(
                "SELECT e.ord, e.ep, t.graph_id, g.name,
                        EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = e.ep),
                        EXISTS (SELECT 1 FROM og_catalog.mapping m
                                  JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                                 WHERE m.type_id = t.type_id AND c.relkind = 'v')
                   FROM (VALUES (0, $1::int8, $2::int4), (1, $3::int8, $4::int4)) AS e(ord, ep, tid)
                   LEFT JOIN og_catalog.type  t ON t.type_id  = e.tid
                   LEFT JOIN og_catalog.graph g ON g.graph_id = t.graph_id
                  ORDER BY e.ord",
                None,
                &[src.into(), id::id_type(src).into(), dst.into(), id::id_type(dst).into()],
            )
            .expect("endpoint lookup failed")
            .filter_map(|r| {
                Some((
                    r.get::<i32>(1).ok()??,
                    r.get::<i64>(2).ok()??,
                    r.get::<i32>(3).ok()?,
                    r.get::<String>(4).ok()?,
                    r.get::<bool>(5).ok()??,
                    r.get::<bool>(6).ok()??,
                ))
            })
            .collect()
    });
    for (ord, ep, ep_gid, ep_graph, stored, is_virtual) in rows {
        let end = if ord == 0 { "source" } else { "target" };
        match ep_gid {
            None => error!(
                "the {end} of '{rel_type}', {ep}, is not a node id: it names no type in any graph. \
                 pass an id returned by og_create_node or by a MATCH"
            ),
            Some(g) if g != gid => error!(
                "the {end} of '{rel_type}', node {ep}, belongs to graph '{}', not '{graph}': \
                 an edge can only join nodes of its own graph",
                ep_graph.unwrap_or_else(|| format!("#{g}"))
            ),
            Some(_) if !stored && !is_virtual => error!(
                "the {end} of '{rel_type}', node {ep} ('{}'), does not exist in graph '{graph}'. \
                 create it first, or pass an id returned by og_create_node or by a MATCH",
                type_name_of(id::id_type(ep))
            ),
            _ => {}
        }
    }
}

pub fn create_edge_inner(
    _gid: i32,
    tid: i32,
    rel_type: &str,
    src: i64,
    dst: i64,
    props: Value,
) -> i64 {
    if types::type_kind(tid) != 'r' {
        error!("'{rel_type}' is not a relation type");
    }
    let table = types::storage_table(tid)
        .unwrap_or_else(|| error!("'{rel_type}' is abstract and cannot be instantiated"));

    validate_roles(tid, rel_type, src, dst);

    let plan = plan_props(tid, &props, "$4");
    let ext = ext_expr(&plan, "$4");

    let mut cols = vec!["id".to_string(), "src".into(), "dst".into()];
    let mut vals = vec!["$1".to_string(), "$2".into(), "$3".into()];
    cols.extend(plan.columns.iter().cloned());
    vals.extend(plan.exprs.iter().cloned());
    if plan.ext_needed {
        cols.push("__ext".into());
        vals.push(ext);
    }
    crate::security::check_write(tid, &table, crate::security::WriteOp::Create, &cols);
    let eid = alloc_id(tid);

    Spi::run_with_args(
        "INSERT INTO og_data.og_edge (id, type_id, src, dst) VALUES ($1, $2, $3, $4)",
        &[eid.into(), tid.into(), src.into(), dst.into()],
    )
    .expect("edge registry insert failed");

    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        cols.join(", "),
        vals.join(", ")
    );
    let written = props.clone();
    Spi::run_with_args(&sql, &[eid.into(), src.into(), dst.into(), JsonB(props).into()])
        .unwrap_or_else(|e| error!("edge insert failed: {e}"));

    // Both adjacency directions, same transaction — spec 001 FR-012.
    adjacency::append(src, tid, 'o', dst, eid);
    adjacency::append(dst, tid, 'i', src, eid);

    crate::stats::relationship_created();
    crate::stats::properties_set(&written);

    eid
}

/// Enforce role player types declared on the relation — spec 002 FR-017.
fn validate_roles(tid: i32, rel_type: &str, src: i64, dst: i64) {
    let roles: Vec<(String, i32, i32)> = Spi::connect(|client| {
        client
            .select(
                "SELECT name, ordinal, player_type_id FROM og_catalog.role
                  WHERE rel_type_id = ANY($1) AND player_type_id IS NOT NULL AND ordinal IN (0,1)",
                None,
                &[labeling::og_supertypes(tid).into()],
            )
            .expect("role lookup failed")
            .filter_map(|r| {
                Some((
                    r.get::<String>(1).ok()??,
                    r.get::<i32>(2).ok()??,
                    r.get::<i32>(3).ok()??,
                ))
            })
            .collect()
    });
    for (name, ordinal, player) in roles {
        let actual = if ordinal == 0 { id::id_type(src) } else { id::id_type(dst) };
        if !labeling::og_is_subtype(actual, player) {
            let expected = type_name_of(player);
            let got = type_name_of(actual);
            error!(
                "role '{name}' of relation '{rel_type}' requires a '{expected}', got '{got}'"
            );
        }
    }
}

pub fn type_name_of(tid: i32) -> String {
    crate::spiu::one::<String>(
        "SELECT name FROM og_catalog.type WHERE type_id = $1",
        &[tid.into()],
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| format!("type#{tid}"))
}

#[pg_extern]
fn og_delete_edge(id: i64) -> i64 {
    delete_edge_inner(id)
}

pub fn delete_edge_inner(eid: i64) -> i64 {
    let tid = id::id_type(eid);
    let endpoints = Spi::connect(|client| {
        client
            .select(
                "SELECT src, dst FROM og_data.og_edge WHERE id = $1",
                None,
                &[eid.into()],
            )
            .expect("edge lookup failed")
            .next()
            .map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap()))
    });
    let Some((src, dst)) = endpoints else { return 0 };
    if let Some(table) = types::storage_table(tid) {
        crate::security::check_write(tid, &table, crate::security::WriteOp::Delete, &[]);
    }

    adjacency::remove(src, tid, 'o', eid);
    adjacency::remove(dst, tid, 'i', eid);

    if let Some(table) = types::storage_table(tid) {
        Spi::run_with_args(&format!("DELETE FROM {table} WHERE id = $1"), &[eid.into()])
            .expect("edge delete failed");
    }
    Spi::run_with_args("DELETE FROM og_data.og_edge WHERE id = $1", &[eid.into()])
        .expect("registry delete failed");
    Spi::run_with_args("DELETE FROM og_data.og_role_player WHERE edge_id = $1", &[eid.into()]).ok();
    crate::stats::relationship_deleted();
    1
}

/// Attach an extra role player for an n-ary relation — spec 002 FR-005.
#[pg_extern]
fn og_add_role_player(graph: &str, rel_type: &str, edge_id: i64, role: &str, player: i64) {
    let gid = types::graph_id(graph);
    let rid = types::type_id(gid, rel_type);
    let role_row = crate::spiu::two::<i32, i32>(
        "SELECT role_id, coalesce(player_type_id, 0) FROM og_catalog.role
          WHERE rel_type_id = ANY($1) AND name = $2",
        &[labeling::og_supertypes(rid).into(), role.into()],
    )
    .expect("role lookup failed");
    let (Some(role_id), player_type) = role_row else {
        error!("relation '{rel_type}' has no role named '{role}'");
    };
    if let Some(pt) = player_type {
        if pt != 0 && !labeling::og_is_subtype(id::id_type(player), pt) {
            error!(
                "role '{role}' requires a '{}', got '{}'",
                type_name_of(pt),
                type_name_of(id::id_type(player))
            );
        }
    }
    Spi::run_with_args(
        "INSERT INTO og_data.og_role_player (edge_id, role_id, player_id) VALUES ($1,$2,$3)
         ON CONFLICT DO NOTHING",
        &[edge_id.into(), role_id.into(), player.into()],
    )
    .expect("role player insert failed");
}
