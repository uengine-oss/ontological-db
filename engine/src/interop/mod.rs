//! PostgreSQL / Supabase interoperability — spec 005.
//!
//! The load-bearing observation: a compiled Cypher query reads ordinary tables.
//! So row-level security applied to those tables applies **mid-traversal**, with
//! no enforcement code of our own — a node the caller cannot see simply fails to
//! join, and every path through it disappears (FR-013). A forked database would
//! have had to build that; an extension inherits it.

// Cypher rows go out as og_cypher writes them: a float of 1e16 or more
// keeps its fraction (D45, `value_fn::json_text`).
use crate::cypher::value_fn::CypherJson;
use crate::catalog::{labeling, types};
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::{json, Value};

/// Enable row-level security on a type and all of its subtypes.
///
/// `policy_expr` is a SQL boolean expression over the type table's columns —
/// e.g. `p_tenant_id = current_setting('app.tenant')::int`.
#[pg_extern]
fn og_enable_rls(graph: &str, type_name: &str, policy_expr: &str) {
    let gid = types::graph_id(graph);
    let tid = rls_change_begin(gid, type_name, true);
    for sub in labeling::og_subtypes(tid) {
        let Some(table) = types::storage_table(sub) else { continue };
        // ENABLE on its own exempts the table's owner, and the storage tables
        // are owned by whoever installed the extension — so a policy without
        // FORCE is not evaluated for the one role most likely to be running the
        // query. Both statements, or the isolation claim is not true.
        Spi::run(&format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"))
            .unwrap_or_else(|e| error!("failed to enable RLS on {table}: {e}"));
        Spi::run(&format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY"))
            .unwrap_or_else(|e| error!("failed to force RLS on {table}: {e}"));
        Spi::run(&format!("DROP POLICY IF EXISTS og_policy ON {table}")).ok();
        Spi::run(&format!(
            "CREATE POLICY og_policy ON {table} USING ({policy_expr})"
        ))
        .unwrap_or_else(|e| error!("failed to create policy on {table}: {e}"));
    }
    // Compiled Cypher depends on which types are under RLS (unlabelled scans
    // and variable-length hops add a visibility check for them), and compiled
    // SQL is cached per schema version — so this is a schema change. The union
    // views are `security_invoker` and do not change, so none is dropped (D37).
    crate::catalog::labeling::record_schema_version(gid, &format!("row-level security on {type_name}"));
}

/// Catalog lock, then every table of the type and its subtypes `ACCESS
/// EXCLUSIVE` all at once or none (D37) — what `ALTER TABLE … ROW LEVEL
/// SECURITY` and `CREATE POLICY` take one table at a time. Returns the type id.
///
/// When the set of RLS node types changes, the `og__rls_ddl` event trigger
/// rewrites the read policies of the shared registries (`og_refresh_rls` →
/// `ALTER POLICY` on og_node, og_edge, og_adj, og_role_player), which takes
/// `ACCESS EXCLUSIVE` on each of them — after this function's own DDL. A
/// reader holding og_adj and waiting for the type's table closed a cycle with
/// that. So those four are locked up front too, in the same all-or-nothing
/// round, whenever the change flips any table's RLS state.
fn rls_change_begin(gid: i32, type_name: &str, enable: bool) -> i32 {
    use crate::catalog::schema_lock::Need;
    labeling::lock_graph_catalog(gid);
    let tid = types::type_id(gid, type_name);
    let tables: Vec<String> = labeling::og_subtypes(tid).into_iter().filter_map(types::storage_table).collect();
    let flips = crate::spiu::one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_class WHERE oid = ANY (SELECT to_regclass(n)::oid FROM unnest($1::text[]) n)
                          AND relkind IN ('r', 'p') AND relrowsecurity IS DISTINCT FROM $2)",
        &[tables.clone().into(), enable.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(true);
    let mut needs: Vec<Need> = tables.into_iter().map(Need::Relation).collect();
    if flips {
        for r in ["og_data.og_node", "og_data.og_edge", "og_data.og_adj", "og_data.og_role_player"] {
            needs.push(Need::Relation(r.to_string()));
        }
    }
    crate::catalog::schema_lock::lock_all_or_nothing(&needs);
    tid
}

/// Undo [`og_enable_rls`] on a type and all of its subtypes: drop the policy it
/// created and switch row-level security off. Anything else on the table —
/// policies someone created by hand — is left as it is, but with RLS disabled
/// none of them is evaluated.
#[pg_extern]
fn og_disable_rls(graph: &str, type_name: &str) {
    let gid = types::graph_id(graph);
    let tid = rls_change_begin(gid, type_name, false);
    for sub in labeling::og_subtypes(tid) {
        let Some(table) = types::storage_table(sub) else { continue };
        Spi::run(&format!("DROP POLICY IF EXISTS og_policy ON {table}")).ok();
        Spi::run(&format!("ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY"))
            .unwrap_or_else(|e| error!("failed to un-force RLS on {table}: {e}"));
        Spi::run(&format!("ALTER TABLE {table} DISABLE ROW LEVEL SECURITY"))
            .unwrap_or_else(|e| error!("failed to disable RLS on {table}: {e}"));
    }
    crate::catalog::labeling::record_schema_version(gid, &format!("row-level security off on {type_name}"));
}

/// PostgREST / supabase-js entry point: one call, one JSON array.
#[pg_extern]
fn og_cypher_json(graph: &str, query: &str, params: default!(JsonB, "'{}'")) -> CypherJson {
    let rows: Vec<Value> = Spi::connect(|client| {
        client
            .select(
                "SELECT coalesce(jsonb_agg(r), '[]'::jsonb) FROM og_cypher($1,$2,$3) r",
                None,
                &[graph.into(), query.into(), params.into()],
            )
            .unwrap_or_else(|e| error!("{e}"))
            .next()
            .and_then(|r| r.get::<JsonB>(1).ok().flatten())
            .map(|j| match j.0 {
                Value::Array(a) => a,
                other => vec![other],
            })
            .unwrap_or_default()
    });
    CypherJson(Value::Array(rows))
}

/// Bolt gateway entry point: one call per RUN instead of four.
///
/// The gateway used to ask `og_cypher_check` (parses? writes?),
/// `og_cypher_columns` (field order), `og_cypher` (rows) and, after a write,
/// `og_cypher_stats` — four statements, each a Parse and an Execute round trip
/// from the `postgres` crate. This returns the same four answers from one
/// statement the gateway prepares once per connection.
///
/// The first row is a header, the rows of `og_cypher` follow it unchanged:
///
/// ```text
/// {"ok": true, "write": bool, "columns": [...], "stats": {...} | null}
/// {"ok": false, "error": "<parse error>"}          -- and no further rows
/// ```
///
/// It is built from the four functions themselves, called through SPI, so
/// parsing, the read/write verdict, `og.max_rows`, audit, error text and change
/// counters are exactly theirs. Only a parse error is reported in the header
/// (the gateway turns it into `Neo.ClientError.Statement.SyntaxError`, as it
/// did with `og_cypher_check`); every other error is raised, as `og_cypher`
/// raises it. Parsing still happens three times inside the engine — that is
/// microseconds; the round trips were the cost. Compiling in the gateway (G1)
/// is what removes the rest.
#[pg_extern(volatile, parallel_unsafe)]
fn og_cypher_run(
    graph: &str,
    query: &str,
    params: default!(JsonB, "'{}'"),
) -> SetOfIterator<'static, CypherJson> {
    let check = Spi::get_one_with_args::<JsonB>("SELECT og_cypher_check($1)", &[query.into()])
        .unwrap_or_else(|e| error!("{e}"))
        .map(|j| j.0)
        .unwrap_or(Value::Null);
    if check.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = check.get("error").and_then(Value::as_str).unwrap_or("query did not parse");
        return SetOfIterator::new(std::iter::once(CypherJson(json!({ "ok": false, "error": msg }))));
    }
    let write = check.get("write").and_then(Value::as_bool).unwrap_or(false);
    let columns: Vec<String> =
        Spi::get_one_with_args::<Vec<String>>("SELECT og_cypher_columns($1)", &[query.into()])
            .unwrap_or_else(|e| error!("{e}"))
            .unwrap_or_default();
    // Read-write SPI: a write query's own statements run inside og_cypher, and
    // they must see this transaction the way a top-level call would.
    let rows: Vec<CypherJson> = Spi::connect_mut(|client| {
        client
            .update("SELECT r FROM og_cypher($1, $2, $3) r", None, &[graph.into(), query.into(), params.into()])
            .unwrap_or_else(|e| error!("{e}"))
            .filter_map(|r| r.get::<JsonB>(1).ok().flatten().map(|j| CypherJson(j.0)))
            .collect()
    });
    let stats = if write {
        Spi::get_one::<JsonB>("SELECT og_cypher_stats()")
            .ok()
            .flatten()
            .map(|j| j.0)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let header = CypherJson(json!({ "ok": true, "write": write, "columns": columns, "stats": stats }));
    SetOfIterator::new(std::iter::once(header).chain(rows))
}

/// `og_cypher_json` at a point in time — see `og_cypher(…, as_of => …)`.
#[pg_extern(name = "og_cypher_json")]
fn og_cypher_json_as_of(
    graph: &str,
    query: &str,
    params: JsonB,
    as_of: Option<pgrx::datum::TimestampWithTimeZone>,
    system_as_of: default!(Option<pgrx::datum::TimestampWithTimeZone>, "NULL"),
) -> CypherJson {
    crate::temporal::with_instant(as_of, system_as_of, || og_cypher_json(graph, query, params))
}

/// Map an existing relational table onto a node type without copying data.
///
/// Creates a view shaped like a generated type table, so the Cypher compiler can
/// treat it exactly like native storage (FR-006..FR-009).
#[pg_extern]
fn og_map_table(
    graph: &str,
    source_table: &str,
    type_name: &str,
    id_column: &str,
    property_map: JsonB,
) {
    let gid = types::graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let tid = types::type_id(gid, type_name);
    let Value::Object(map) = property_map.0 else {
        error!("property_map must be a JSON object of {{ \"graphProperty\": \"sourceColumn\" }}");
    };

    let mut cols: Vec<String> = vec![format!(
        "(og_make_id(0, {tid}, ({id_column})::int8)) AS id"
    )];
    for (prop, col) in &map {
        let Some(src_col) = col.as_str() else {
            error!("property_map values must be column names");
        };
        // Declare the property if the modeller has not already.
        let dtype = crate::spiu::one::<String>(
            "SELECT data_type FROM og_catalog.property WHERE type_id = $1 AND name = $2",
            &[tid.into(), prop.as_str().into()],
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            error!("declare property '{prop}' on '{type_name}' before mapping a column to it")
        });
        cols.push(format!("({src_col})::{dtype} AS {}", types::column_name(prop)));
    }
    cols.push("NULL::jsonb AS __ext".into());

    let table = types::storage_table(tid)
        .unwrap_or_else(|| error!("'{type_name}' is abstract and cannot back a mapping"));
    // The union views of the type and its ancestors read this table; take them
    // out of it before it is dropped, so the `CASCADE` takes none of them (D37).
    let views = crate::cypher::views::begin_change(gid, &[tid], &[tid], crate::cypher::views::rls_registry_needs(&[tid]));
    crate::cypher::views::refresh_views_without(&views, &[tid]);
    Spi::run(&format!("DROP TABLE IF EXISTS {table} CASCADE")).ok();
    Spi::run(&format!(
        "CREATE VIEW {table}{} AS SELECT {} FROM {}",
        crate::spiu::VIEW_SECURITY,
        cols.join(", "),
        crate::spiu::qname(source_table)
    ))
    .unwrap_or_else(|e| error!("failed to create mapping view: {e}"));
    crate::catalog::privileges::apply_to_view(tid, &table);

    Spi::run_with_args(
        "INSERT INTO og_catalog.mapping (type_id, source_table, id_column, property_map, writable)
         VALUES ($1, $2, $3, $4, false)
         ON CONFLICT (type_id) DO UPDATE
            SET source_table = EXCLUDED.source_table, id_column = EXCLUDED.id_column,
                property_map = EXCLUDED.property_map",
        &[tid.into(), source_table.into(), id_column.into(), JsonB(Value::Object(map)).into()],
    )
    .expect("mapping registration failed");

    // A new schema version: the Cypher plan cache is keyed on it, and a cached
    // plan still names the old storage. The views are rebuilt over the new
    // storage in place.
    crate::catalog::labeling::record_schema_version(gid, &format!("map table onto {type_name}"));
    crate::cypher::views::refresh_views(&views);
}

/// Materialise a mapped type into native storage — spec 005 FR-010.
///
/// Same Cypher queries, same results, native performance.
#[pg_extern]
fn og_materialize_mapping(graph: &str, type_name: &str) -> i64 {
    let gid = types::graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let tid = types::type_id(gid, type_name);
    let table = types::storage_table(tid).unwrap_or_else(|| error!("no storage for '{type_name}'"));

    let is_view = crate::spiu::one::<bool>(
        "SELECT c.relkind = 'v' FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = split_part($1,'.',1) AND c.relname = split_part($1,'.',2)",
        &[table.clone().into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if !is_view {
        error!("'{type_name}' is already stored natively");
    }

    let views = crate::cypher::views::begin_change(gid, &[tid], &[tid], Vec::new());
    let tmp = format!("{table}_mat");
    Spi::run(&format!("CREATE TABLE {tmp} AS SELECT * FROM {table}"))
        .unwrap_or_else(|e| error!("materialisation failed: {e}"));
    crate::cypher::views::refresh_views_without(&views, &[tid]);
    Spi::run(&format!("DROP VIEW {table} CASCADE")).ok();
    Spi::run(&format!("ALTER TABLE {tmp} RENAME TO {}", table.split('.').nth(1).unwrap()))
        .unwrap_or_else(|e| error!("rename failed: {e}"));
    Spi::run(&format!("ALTER TABLE {table} ADD PRIMARY KEY (id)")).ok();

    let n = crate::spiu::one::<i64>(&format!("SELECT count(*) FROM {table}"), &[])
        .ok()
        .flatten()
        .unwrap_or(0);
    Spi::run_with_args(
        "INSERT INTO og_data.og_node (id, type_id) SELECT id, $1 FROM og_data.og_node x
          WHERE false",
        &[tid.into()],
    )
    .ok();
    Spi::run(&format!(
        "INSERT INTO og_data.og_node (id, type_id) SELECT id, {tid} FROM {table}
         ON CONFLICT DO NOTHING"
    ))
    .ok();
    Spi::run_with_args(
        "UPDATE og_catalog.mapping SET writable = true WHERE type_id = $1",
        &[tid.into()],
    )
    .ok();
    crate::catalog::labeling::record_schema_version(gid, &format!("materialize mapping {type_name}"));
    crate::cypher::views::refresh_views(&views);
    n
}

/// Everything a caller needs to know about how the graph is exposed to SQL.
#[pg_extern(stable)]
fn og_interop_report(graph: &str) -> JsonB {
    let gid = types::graph_id(graph);
    let mappings: Vec<Value> = Spi::connect(|client| {
        client
            .select(
                "SELECT t.name, m.source_table, m.id_column, m.writable
                   FROM og_catalog.mapping m JOIN og_catalog.type t ON t.type_id = m.type_id
                  WHERE t.graph_id = $1",
                None,
                &[gid.into()],
            )
            .expect("mapping scan failed")
            .map(|r| {
                json!({
                    "type": r.get::<String>(1).unwrap(),
                    "source_table": r.get::<String>(2).unwrap(),
                    "id_column": r.get::<String>(3).unwrap(),
                    "writable": r.get::<bool>(4).unwrap().unwrap_or(false),
                })
            })
            .collect()
    });

    let secured: Vec<Value> = Spi::connect(|client| {
        client
            .select(
                "SELECT t.name, c.relrowsecurity
                   FROM og_catalog.type t
                   JOIN pg_class c ON c.relname = split_part(t.storage_table, '.', 2)
                   JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = 'og_data'
                  WHERE t.graph_id = $1 AND c.relrowsecurity",
                None,
                &[gid.into()],
            )
            .expect("rls scan failed")
            .map(|r| json!({ "type": r.get::<String>(1).unwrap(), "rls": true }))
            .collect()
    });

    JsonB(json!({
        "graph": graph,
        "relational_views": ["og_node_view", "og_edge_view", "og_type_view", "og_property_view"],
        "rpc_entry_point": "og_cypher_json(graph, query, params)",
        "sql_bridge": "og_cypher_sql(graph, query) returns embeddable SQL",
        "mapped_types": mappings,
        "row_level_security": secured,
    }))
}
