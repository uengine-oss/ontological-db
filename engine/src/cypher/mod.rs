//! Cypher engine — spec 003.
//!
//! Pipeline: lex → parse → AST → compile to SQL → PostgreSQL executes.
//!
//! Read queries become a single SQL statement, so the planner owns join order,
//! scan selection and parallelism. Write queries run procedurally over the
//! bindings the read part produced, inside the caller's transaction.

pub mod anchor;
pub mod ast;
pub mod compile;
pub mod eval;
pub mod lexer;
pub mod node_read;
pub mod parser;
pub mod project;
pub mod value_fn;
pub mod views;

use ast::*;
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;

/// Upper bound applied when `*`, `*n..` is written without an explicit
/// maximum and `og.max_var_length` is not set.
pub const MAX_VAR_LENGTH: u32 = 8;
/// The largest value `og.max_var_length` accepts. An explicit bound in the
/// query (`*..200`) is the user's and is not limited by this.
pub const MAX_VAR_LENGTH_LIMIT: u32 = 64;

thread_local! {
    /// Compiled-SQL cache. Parsing and compiling is the expensive part of a
    /// repeated query; PostgreSQL caches the resulting plan itself.
    /// Key: (graph, query, schema epoch, og.max_var_length).
    static PLAN_CACHE: RefCell<HashMap<(String, String, i64, u32), (String, Vec<String>)>> =
        RefCell::new(HashMap::new());
}

/// `og.max_var_length`: the upper bound of a variable-length pattern that
/// gives none (`*`, `*n..`). Unset or empty means [`MAX_VAR_LENGTH`].
///
/// The bound is written into the compiled SQL — it is the recursion limit, and
/// it decides between trail enumeration and reachability — so it is part of
/// the plan-cache key rather than read by the SQL at run time.
pub fn max_var_length() -> u32 {
    let v = crate::spiu::one::<String>("SELECT current_setting('og.max_var_length', true)", &[])
        .ok()
        .flatten()
        .unwrap_or_default();
    let v = v.trim();
    if v.is_empty() {
        return MAX_VAR_LENGTH;
    }
    match v.parse::<i64>() {
        Ok(n) if n >= 1 && n <= MAX_VAR_LENGTH_LIMIT as i64 => n as u32,
        _ => error!(
            "og.max_var_length must be an integer from 1 to {MAX_VAR_LENGTH_LIMIT}, got '{v}' \
             (write an explicit upper bound such as *..100 for a longer walk)"
        ),
    }
}

/// The schema counter, as a cache-key component.
///
/// The cache used to be keyed on `(graph, query)` alone, so a compiled plan
/// outlived the schema it was compiled against. The visible failure is worse
/// than a stale view name: when a property is promoted out of `__ext` into its
/// own column, a cached plan keeps reading `__ext ->> 'x'` while new writes go
/// to `p_x`, and the query returns rows with the value silently missing.
/// Property promotion happens on an ordinary write, so this needs no DDL to
/// trigger.
///
/// Clearing the cache from `bump_schema_version` would only fix the backend
/// that ran the DDL — the cache is thread-local, one per backend — so the
/// version belongs in the key. Reading it costs one lookup of a sequence's
/// `last_value`, which is O(1) and does not grow with the number of schema
/// changes the way `max(version)` over the table would. Through a kept plan
/// (D47): the write path asks once per created element it reads back and per
/// MERGE row, and parsing and planning the lookup each time was most of its
/// cost.
pub(crate) fn schema_epoch() -> i64 {
    crate::spiu::one_kept::<i64>("SELECT last_value FROM og_catalog.schema_version_seq", &[])
        .ok()
        .flatten()
        .unwrap_or(0)
}

fn is_write(q: &Query) -> bool {
    if let Some((_, tail)) = &q.union {
        if is_write(tail) {
            return true;
        }
    }
    q.clauses.iter().any(|c| {
        matches!(
            c,
            Clause::Create(_)
                | Clause::Merge { .. }
                | Clause::Set(_)
                | Clause::Remove(_)
                | Clause::Delete { .. }
                | Clause::Ddl(_)
        )
    })
}

pub(crate) fn compile_cached(graph: &str, query: &str) -> Result<(String, Vec<String>), String> {
    let key = (graph.to_string(), query.to_string(), schema_epoch(), max_var_length());
    if let Some(hit) = PLAN_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(hit);
    }
    let ast = parser::parse(query)?;
    if is_write(&ast) {
        return Err("write queries are not compiled to a single statement".into());
    }
    views::take_created_view();
    let mut c = compile::Compiler::new(graph);
    c.set_epoch(key.2);
    let compiled = c.compile_read(&ast)?;
    let out = (compiled.sql, compiled.columns);
    // A view this compile created exists only once its transaction commits; a
    // rollback drops it, and a cached plan would then name a missing relation
    // ("relation og_data.v_N does not exist") for the rest of the session.
    // Compile again next time — by then the view either exists or is rebuilt.
    if views::take_created_view() {
        return Ok(out);
    }
    // The schema version moves when a change *starts* (a sequence), not when
    // it commits. SQL compiled while a change of this graph is in flight — in
    // another session, or in this transaction — describes the catalog before
    // it, and cached under the new version it would stay wrong after the
    // change commits: a label created a moment ago matching nothing, a new
    // property read as null (D27). Use it, do not keep it.
    let in_flight = crate::spiu::one::<i32>("SELECT graph_id FROM og_catalog.graph WHERE name = $1", &[graph.into()])
        .ok()
        .flatten()
        .is_some_and(crate::catalog::schema_lock::schema_change_in_flight);
    if in_flight {
        return Ok(out);
    }
    PLAN_CACHE.with(|cache| {
        let mut m = cache.borrow_mut();
        if m.len() > 512 {
            m.clear();
        }
        m.insert(key, out.clone());
    });
    Ok(out)
}

/// Show the SQL a Cypher query compiles to.
///
/// This is the honest form of "the optimiser can see your pattern": paste the
/// output into `EXPLAIN` — or into your own SQL — and it behaves like any other
/// query, because it is one.
#[pg_extern(stable)]
fn og_cypher_sql(graph: &str, query: &str) -> String {
    if crate::fabric::sqlish::is_statement(query) {
        return crate::fabric::sqlish::shown_sql(query, graph).unwrap_or_else(|e| error!("fabric statement: {e}"));
    }
    match compile_cached(graph, query) {
        Ok((sql, _)) => sql,
        Err(e) => error!("{e}"),
    }
}

/// Execute a Cypher query. Returns one jsonb object per result row.
#[pg_extern]
fn og_cypher(
    graph: &str,
    query: &str,
    params: default!(JsonB, "'{}'"),
) -> SetOfIterator<'static, value_fn::CypherJson> {
    let cap = max_rows();
    let rows = run_query_capped(graph, query, &params.0, cap);
    SetOfIterator::new(cap_rows(rows, cap).into_iter().map(value_fn::CypherJson))
}

/// Execute a Cypher query at a point in time:
/// `og_cypher(graph, query, params, as_of => …, system_as_of => …)`.
///
/// `as_of` is the valid-time instant (what was true in the world then) and
/// `system_as_of` the system-time one (as the database believed it then) —
/// the `og.valid_at` / `og.system_at` settings, set for this call only. NULL
/// on either axis means "now" there, whatever the session has set.
///
/// A separate function under the same SQL name, so `og_cypher(text, text,
/// jsonb)` keeps its declaration in databases that already have it. `params`
/// has no default here and `as_of` none either: PostgreSQL allows no
/// parameter without a default after one with a default, and a defaulted
/// `as_of` would make every existing two- and three-argument call ambiguous.
/// Two or three arguments therefore always reach the old function.
#[pg_extern(name = "og_cypher")]
fn og_cypher_as_of(
    graph: &str,
    query: &str,
    params: JsonB,
    as_of: Option<pgrx::datum::TimestampWithTimeZone>,
    system_as_of: default!(Option<pgrx::datum::TimestampWithTimeZone>, "NULL"),
) -> SetOfIterator<'static, value_fn::CypherJson> {
    let rows = crate::temporal::with_instant(as_of, system_as_of, || {
        let cap = max_rows();
        cap_rows(run_query_capped(graph, query, &params.0, cap), cap)
    });
    SetOfIterator::new(rows.into_iter().map(value_fn::CypherJson))
}

/// `og.max_rows`, the row cap an agent role sets (`og_apply_role`). Unset,
/// empty, zero or negative means no cap.
///
/// It used to be set and never read, so a role created with
/// `{"max_rows": 1000}` reported the cap as applied while every query
/// returned everything.
pub fn max_rows() -> Option<usize> {
    let v = crate::spiu::one::<String>("SELECT current_setting('og.max_rows', true)", &[])
        .ok()
        .flatten()?;
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    match v.parse::<i64>() {
        Ok(n) if n > 0 => Some(n as usize),
        Ok(_) => None,
        Err(_) => error!("og.max_rows must be an integer, got '{v}'"),
    }
}

/// Keep the first `cap` rows, and say so when anything was cut.
pub fn cap_rows(mut rows: Vec<Value>, cap: Option<usize>) -> Vec<Value> {
    if let Some(n) = cap {
        if rows.len() > n {
            rows.truncate(n);
            notice!("og.max_rows = {n}: the result was cut at {n} rows");
        }
    }
    rows
}

/// The body of `og_cypher`, callable from Rust — actions run their Cypher
/// through here so that it is parsed, checked and audited the same way.
pub fn run_query(graph: &str, query: &str, params: &Value) -> Vec<Value> {
    run_query_capped(graph, query, params, None)
}

/// [`run_query`], reading at most `cap + 1` rows of a read query — one past
/// the cap, so the caller can tell a result that fits from one that was cut.
/// Writes run in full whatever the cap; only what they return is cut.
fn run_query_capped(graph: &str, query: &str, params: &Value, cap: Option<usize>) -> Vec<Value> {
    let started = std::time::Instant::now();
    // Each call reports what *it* changed, so the count starts here rather than
    // accumulating over the connection. See `crate::stats`.
    crate::stats::reset();
    // The og.max_var_length notice is reported once per og_cypher() call.
    crate::storage::traverse::new_statement();
    // A fabric statement (CREATE DATASOURCE, SHOW TABLES, CREATE VIRTUAL NODE …)
    // is not Cypher, but it arrives wherever Cypher does — the Studio, a Bolt
    // driver — so this is where it is recognised and handed on.
    if crate::fabric::sqlish::is_statement(query) {
        let p = match params {
            Value::Object(m) => m.clone(),
            _ => serde_json::Map::new(),
        };
        return crate::fabric::sqlish::run(query, Some(graph), &p);
    }
    let ast = match parser::parse(query) {
        Ok(a) => a,
        Err(e) => {
            audit(graph, query, 0, started, Some(&e));
            error!("cypher parse error: {e}")
        }
    };

    // PostgreSQL's integer overflow errors become Cypher's (D45).
    let rows = value_fn::overflow_net(|| {
        if is_write(&ast) {
            run_write(graph, &ast, params)
        } else {
            run_read(graph, query, params, cap)
        }
    });

    audit(graph, query, rows.len() as i64, started, None);
    rows
}

/// What the last `og_cypher()` on this connection changed.
///
/// Volatile and connection-scoped by construction: it reads state the previous
/// call left behind, so it must be asked on the same connection and before the
/// next query. The Bolt gateway asks it between finishing a write and writing
/// the summary, which is the only window in which the answer means anything.
#[pg_extern(volatile, parallel_unsafe)]
fn og_cypher_stats() -> JsonB {
    JsonB(crate::stats::snapshot())
}

fn audit(graph: &str, query: &str, rows: i64, started: std::time::Instant, err: Option<&str>) {
    crate::security::audit("cypher", graph, query, rows, started, err);
}

fn run_read(graph: &str, query: &str, params: &Value, cap: Option<usize>) -> Vec<Value> {
    let (sql, _cols) = match compile_cached(graph, query) {
        Ok(v) => v,
        Err(e) => error!("cypher error: {e}"),
    };
    match cap {
        // The compiled statement yields one column, `row`. Capping it in SQL
        // means a large result is never built just to be thrown away.
        Some(n) => exec_json(&format!("SELECT row FROM (\n{sql}\n) _og_cap LIMIT {}", n + 1), params),
        None => exec_json(&sql, params),
    }
}

/// Run compiled SQL and collect its one jsonb column.
///
/// The statement is parsed first — which takes its locks, waiting for any
/// schema change holding the views or tables it reads — and only then given a
/// snapshot (D37). SPI in a transaction that has written nothing runs on the
/// snapshot of the calling statement, taken before that wait; a schema change
/// that rewrote a table meanwhile (the int8 -> float8 promotion) left the
/// rewritten rows invisible to it, so a read waiting on a promotion returned
/// an empty type, and a write waiting on one matched nothing and wrote nothing.
fn exec_json(sql: &str, params: &Value) -> Vec<Value> {
    exec_json_owned(sql, params.clone())
}

/// [`exec_json`] taking the parameters, so a large one is not copied.
fn exec_json_owned(sql: &str, params: Value) -> Vec<Value> {
    Spi::connect(|client| {
        let stmt = client
            .prepare(sql, &[pgrx::PgOid::BuiltIn(pgrx::PgBuiltInOids::JSONBOID)])
            .unwrap_or_else(|e| error!("cypher execution failed: {e}\n--- compiled SQL ---\n{sql}"));
        let fresh = unsafe { pg_sys::GetCurrentTransactionIdIfAny() } == pg_sys::InvalidTransactionId;
        if fresh {
            unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
        }
        let table = client
            .select(&stmt, None, &[value_fn::CypherJson(params).into()])
            .unwrap_or_else(|e| error!("cypher execution failed: {e}\n--- compiled SQL ---\n{sql}"));
        let rows: Vec<Value> = table.filter_map(|r| r.get::<JsonB>(1).ok().flatten().map(|j| j.0)).collect();
        if fresh {
            unsafe { pg_sys::PopActiveSnapshot() };
        }
        rows
    })
}

// --------------------------------------------------------------------------
// Write execution
// --------------------------------------------------------------------------

fn run_write(graph: &str, q: &Query, params: &Value) -> Vec<Value> {
    // Label answers are kept for one statement only: the hierarchy can change
    // between statements, never inside one but by a schema command. So are
    // role checks and `SET n:Label` answers (D44); see `statement_scope`.
    let _scope = crate::storage::statement_scope();
    // Schema commands stand alone — Cypher does not let them share a statement
    // with a pattern, so they are handled before any binding work.
    if let Some(Clause::Ddl(stmt)) = q.clauses.first() {
        if q.clauses.len() > 1 {
            error!("a schema command cannot be combined with other clauses");
        }
        let out = crate::compat::ddl::run(graph, stmt, params);
        crate::storage::forget_statement_answers();
        return out;
    }

    if q.union.is_some() {
        error!("UNION cannot be combined with a write clause");
    }
    // The clauses after a RETURN used to run, and their rows were not
    // returned (D42); Cypher ends a query with its RETURN.
    if let Some(i) = q.clauses.iter().position(|c| matches!(c, Clause::Return(_))) {
        if i + 1 < q.clauses.len() {
            error!("RETURN can only be the last clause of a query, not followed by {}", clause_name(&q.clauses[i + 1]));
        }
    }

    let gid = crate::catalog::types::graph_id(graph);

    // A write that may grow the schema takes the graph's catalog lock *before*
    // its read part (D27). The read part locks the views and tables it reads
    // until commit; growing a type it read needs `ACCESS EXCLUSIVE` on them.
    // Taking the catalog lock only then, two such writers each held what the
    // other needed — one waiting for the catalog lock, the other for the
    // table: "deadlock detected". Writes that cannot grow the schema take no
    // lock and do not wait for one another.
    if write_may_grow_schema(gid, q, params) {
        crate::catalog::labeling::lock_graph_catalog(gid);
    }

    // 1. Evaluate the read part (if any) to produce bindings.
    //
    // `WITH` belongs here. It used to stop the `take_while` and then fall
    // through the write loop's catch-all, which meant `MATCH (n) WITH n LIMIT 1
    // DELETE n` dropped the `LIMIT` and deleted the whole label. A clause that
    // changes which rows are written cannot be ignored — either it is honoured
    // or the query is refused.
    let read_clauses: Vec<Clause> = q
        .clauses
        .iter()
        .take_while(|c| {
            matches!(c, Clause::Match { .. } | Clause::Unwind { .. } | Clause::With { .. })
        })
        .cloned()
        .collect();

    let mut envs: Vec<eval::Env> = Vec::new();
    let mut with_proj: Option<Projection> = None;
    if read_clauses.is_empty() {
        envs.push(HashMap::new());
    } else {
        let mut c = compile::Compiler::new(graph);
        for clause in &read_clauses {
            match clause {
                // OPTIONAL MATCH goes through the read path's clause compiler:
                // its patterns and WHERE then form one left join, so a row
                // with no match continues with nulls (D32, E28). Compiled
                // pattern by pattern as below, the clause had no optional
                // scope and its WHERE landed in the statement's WHERE — it
                // dropped the row, as MATCH does. Plain MATCH compiles as it
                // always has.
                Clause::Match { patterns, optional: true, where_ } => {
                    if let Err(e) = c.compile_match(patterns, true, where_.as_ref()) {
                        error!("cypher error: {e}");
                    }
                }
                Clause::Match { patterns, optional, where_ } => {
                    c.begin_match_clause();
                    for p in patterns {
                        if let Err(e) = c.compile_pattern(p, *optional) {
                            error!("cypher error: {e}");
                        }
                    }
                    if let Some(w) = where_ {
                        match c.where_expr(w) {
                            Ok(s) => c.push_where(s),
                            Err(e) => error!("cypher error: {e}"),
                        }
                    }
                }
                Clause::Unwind { expr, alias } => {
                    // `UNWIND $rows AS row MATCH (n) WHERE … SET …` is the
                    // standard way a Neo4j application writes a batch. The
                    // compiler has always been able to produce the rows; only
                    // this path refused them.
                    if let Err(e) = c.compile_unwind(expr, alias) {
                        error!("cypher error: {e}");
                    }
                }
                Clause::With { proj, where_ } => {
                    // What is honoured here is the part of `WITH` that decides
                    // *which rows* reach the write: DISTINCT, ORDER BY, SKIP,
                    // LIMIT, and a trailing WHERE. What is refused is the part
                    // that would re-shape the bindings — expressions, aliases
                    // and aggregates — because the write clauses that follow
                    // address pattern variables, and a projection that renames
                    // or computes them leaves nothing for `DELETE n` to mean.
                    //
                    // Refusing is the point. Every one of these used to be
                    // dropped on the floor along with the LIMIT beside it.
                    if with_proj.is_some() {
                        error!("only one WITH is supported before a write clause");
                    }
                    // 쓰기 절은 패턴 변수를 *이름으로* 지목한다. 따라서 위험한
                    // 것은 이름을 바꾸는 투영뿐이다. 계산된 항목은 새 이름으로
                    // env 에 실릴 뿐 기존 변수를 가리지 않으므로,
                    // `WITH bc, count(x) AS n MERGE …` 같은 형태는 허용한다.
                    if !proj.items.iter().all(|i| match &i.expr {
                        Expr::Var(v) => i.alias.as_deref().unwrap_or(v) == v,
                        _ => i.alias.is_some(),
                    }) {
                        error!(
                            "WITH before a write clause may not rename a variable, and every \
                             computed item needs an alias — the write clauses that follow \
                             address pattern variables by name"
                        );
                    }
                    if let Some(w) = where_ {
                        match c.expr(w, None) {
                            Ok(sql) => c.push_where(sql),
                            Err(e) => error!("cypher error: {e}"),
                        }
                    }
                    with_proj = Some(proj.clone());
                }
                _ => {}
            }
        }
        // A WITH that is not last would mean a second scoping horizon, and the
        // clauses after it were compiled against the first. Refuse rather than
        // compile something that means neither.
        if with_proj.is_some()
            && !matches!(read_clauses.last(), Some(Clause::With { .. }))
        {
            error!("WITH must be the last read clause before a write clause");
        }
        // A node the write only joins a new relationship to needs its id, not
        // its properties: `UNWIND … MATCH (a), (b) CREATE (a)-[:T]->(b)` spent
        // half its time building JSON for nodes nothing reads (D18). Only when
        // CREATE is the sole write clause and no OPTIONAL MATCH can bind null —
        // then `{_id}` is all either CREATE path reads from the binding.
        let slim: Vec<String> = {
            let writes: Vec<&Clause> = q.clauses.iter().skip(read_clauses.len()).collect();
            let no_optional = !read_clauses.iter().any(|c| matches!(c, Clause::Match { optional: true, .. }));
            match writes.as_slice() {
                [Clause::Create(pats)] if with_proj.is_none() && no_optional => {
                    let matched: Vec<&str> = read_clauses
                        .iter()
                        .filter_map(|c| match c {
                            Clause::Match { patterns, .. } => Some(patterns),
                            _ => None,
                        })
                        .flatten()
                        .flat_map(|p| p.elems.iter())
                        .filter_map(|e| match e {
                            PatElem::Node(n) => n.var.as_deref(),
                            _ => None,
                        })
                        .collect();
                    let mut v: Vec<String> = Vec::new();
                    for p in pats {
                        if let [PatElem::Node(a), PatElem::Rel(_), PatElem::Node(b)] = p.elems.as_slice() {
                            for end in [a, b] {
                                if let Some(n) = &end.var {
                                    if matched.contains(&n.as_str()) && !v.contains(n) {
                                        v.push(n.clone());
                                    }
                                }
                            }
                        }
                    }
                    // A variable the CREATE also reads elsewhere (a property
                    // expression, a node pattern) keeps its full binding.
                    v.retain(|n| {
                        pats.iter().all(|p| {
                            p.elems.iter().all(|e| match e {
                                PatElem::Node(np) => {
                                    np.props.iter().all(|(_, x)| !expr_mentions(x, n))
                                        && (np.var.as_deref() != Some(n.as_str())
                                            || (np.labels.is_empty() && np.props.is_empty()))
                                }
                                PatElem::Rel(rp) => rp.props.iter().all(|(_, x)| !expr_mentions(x, n)),
                            })
                        })
                    });
                    v
                }
                _ => Vec::new(),
            }
        };
        let proj = match &with_proj {
            Some(p) => p.clone(),
            None => Projection {
                items: c
                    .bound_vars()
                    .into_iter()
                    .map(|v| {
                        let expr = if slim.contains(&v) {
                            Expr::Func { name: "id".into(), args: vec![Expr::Var(v.clone())], distinct: false }
                        } else {
                            Expr::Var(v.clone())
                        };
                        ReturnItem { expr, alias: Some(v), text: None }
                    })
                    .collect(),
                ..Default::default()
            },
        };
        if proj.items.is_empty() {
            envs.push(HashMap::new());
        } else {
            // A path variable comes with its nodes, for `nodes(p)` after the
            // write (D47); `eval` reads its value as the path's.
            c.set_carry_paths(true);
            let compiled = match c.build_select_pub(&proj) {
                Ok(v) => v,
                Err(e) => error!("cypher error: {e}"),
            };
            for row in exec_json(&compiled.sql, params) {
                let mut env = HashMap::new();
                if let Value::Object(m) = row {
                    for (k, v) in m {
                        let v = if slim.contains(&k) { json!({ "_id": v }) } else { v };
                        env.insert(k, v);
                    }
                }
                envs.push(env);
            }
        }
    }

    // 2. Apply write clauses per binding row.
    let write_clauses: Vec<&Clause> = q
        .clauses
        .iter()
        .skip(read_clauses.len())
        .collect();

    // `REMOVE n:Old SET n:New` — renaming a class. Recognised across the two
    // clauses and applied once to the catalog, before the per-row loop, because
    // it is a schema change and not a per-node one. See `rename_label`.
    let rename = rename_label(gid, &write_clauses);
    let renamed = rename.is_some();
    // The rows were read under the old name; `RETURN labels(n)` after the
    // rename names the new one (D36).
    if let Some((old, new)) = &rename {
        for env in envs.iter_mut() {
            for v in env.values_mut() {
                if v.get("_src").is_none() && v.get("_type").and_then(Value::as_str) == Some(old.as_str()) {
                    v["_type"] = json!(new);
                }
            }
        }
    }

    // What this statement wrote so far, per entity (D36): every row is read
    // before the first write, so a later row — or another variable naming
    // the same node — would otherwise see the entity as it was before.
    let mut written = Written::new();
    // Each MERGE's lookup, compiled once for the statement (D47).
    let mut lookups = MergeLookups::default();
    // RETURN is formed over every row (aggregates, DISTINCT, ORDER BY, SKIP,
    // LIMIT — D38); each row's values are taken as that row reaches it.
    let mut returned = write_clauses.iter().find_map(|c| match c {
        Clause::Return(p) => Some(project::Projector::new(p)),
        _ => None,
    });
    // A WITH that needs every row before it passes any on (aggregates,
    // DISTINCT, ORDER BY, SKIP, LIMIT) splits the clauses: those before it
    // run for every row, then it forms the rows the clauses after it run for
    // (D38, E40: it was ignored, so `SET … WITH n LIMIT 1 SET …` wrote every
    // row twice over). A plain `WITH … WHERE` applies row by row.
    let barrier = |c: &&Clause| matches!(c, Clause::With { proj, .. } if project::Projector::is_barrier(proj));
    // A reading clause after a write — `CREATE … WITH n MATCH (m) …` — splits
    // them too: the writes before it run for every row, then it runs once, as
    // SQL, over all the rows, and the clauses after it run for the rows it
    // produced (D42, E43: it fell through to the catch-all below and was
    // ignored, leaving its variables null).
    let reading = |c: &&Clause| matches!(c, Clause::Match { .. } | Clause::Unwind { .. } | Clause::Call { .. });
    // Per CREATE clause run row by row: the variables it creates that no
    // later clause reads beyond their id (D45). They are bound to the id
    // (and, for a relationship, its type and ends) instead of being read
    // back from the table for every row.
    let unread: Vec<Vec<String>> = write_clauses
        .iter()
        .enumerate()
        .map(|(i, c)| match c {
            Clause::Create(pats) => created_unread(pats, &write_clauses[i + 1..]),
            // What a MERGE creates (D47), read by its ON CREATE SET or later.
            Clause::Merge { pattern, on_create, .. } => {
                let set = Clause::Set(on_create.clone());
                let rest: Vec<&Clause> = std::iter::once(&set).chain(write_clauses[i + 1..].iter().copied()).collect();
                created_unread(std::slice::from_ref(pattern), &rest)
            }
            _ => Vec::new(),
        })
        .collect();
    // Per CREATE clause: the variables it creates that only the final
    // RETURN reads, when every write clause is a CREATE, SET or REMOVE (D48).
    // A row's element is then read back with every other row's, in one
    // statement at the end (`Later`), where it is not known from the write.
    let later_ok = !renamed
        && matches!(write_clauses.last(), Some(Clause::Return(_)))
        && write_clauses[..write_clauses.len() - 1]
            .iter()
            .all(|c| matches!(c, Clause::Create(_) | Clause::Set(_) | Clause::Remove(_)))
        && !read_back_forced();
    let later: Vec<Vec<String>> = write_clauses
        .iter()
        .enumerate()
        .map(|(i, c)| match c {
            Clause::Create(pats) if later_ok => created_unread(pats, &write_clauses[i + 1..write_clauses.len() - 1])
                .into_iter()
                .filter(|v| !unread[i].contains(v))
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    let holding = later.iter().any(|v| !v.is_empty());
    let _frame = holding.then(Later::frame);
    let mut rows = envs;
    let mut start = 0;
    loop {
        let end = write_clauses[start..]
            .iter()
            .position(|c| barrier(&c) || reading(&c))
            .map_or(write_clauses.len(), |i| start + i);
        // `UNWIND $rows AS r CREATE …` and `UNWIND … MATCH (a), (b) CREATE
        // (a)-[:T]->(b)` write the whole batch set-based (D18) when the
        // CREATE is followed, up to the next point where every row is
        // needed, by nothing but `WITH` and `RETURN` — which only read the
        // rows; see `bulk_create` for the shapes covered.
        let bulk_done = !renamed
            && rows.len() >= 2
            && matches!(write_clauses.get(start), Some(Clause::Create(_)))
            && write_clauses[start + 1..end].iter().all(|c| matches!(c, Clause::Return(_) | Clause::With { .. }))
            && bulk_write_enabled()
            && match write_clauses[start] {
                Clause::Create(pats) => bulk_create(graph, gid, pats, &mut rows, params, &write_clauses[start + 1..]),
                _ => false,
            };
        let first = if bulk_done { start + 1 } else { start };
        let mut kept = Vec::with_capacity(rows.len());
        'rows: for mut env in rows {
            for (ci, clause) in write_clauses.iter().enumerate().take(end).skip(first) {
                if renamed && matches!(clause, Clause::Set(items) | Clause::Remove(items)
                    if items.iter().all(|i| matches!(i, SetOp::Label { .. })))
                {
                    continue;
                }
                if !written.is_empty() {
                    catch_up(&mut env, &written);
                }
                match clause {
                    Clause::Create(pats) => {
                        for p in pats {
                            create_pattern(graph, gid, p, &mut env, params, &unread[ci], &later[ci]);
                        }
                    }
                    Clause::Merge { pattern, on_create, on_match } => {
                        merge_pattern(graph, gid, pattern, on_create, on_match, &mut env, params, &mut written, &mut lookups, &unread[ci]);
                    }
                    Clause::Set(items) => apply_set(items, &mut env, params, &mut written),
                    // `REMOVE n:L` changes no node (D45): of the node's own type
                    // or one above it it never did (and `REMOVE n:Old SET n:New`
                    // is the rename, done above); of a label the node does not
                    // carry it is a no-op, as in Neo4j — it went through the
                    // `SET n:L` check and was refused as adding the label.
                    Clause::Remove(items) if items.iter().any(|i| matches!(i, SetOp::Label { .. })) => {
                        let props: Vec<SetOp> =
                            items.iter().filter(|i| !matches!(i, SetOp::Label { .. })).cloned().collect();
                        apply_set(&props, &mut env, params, &mut written)
                    }
                    Clause::Remove(items) => apply_set(items, &mut env, params, &mut written),
                    Clause::Delete { exprs, detach } => {
                        for e in exprs {
                            let v = ev(e, &env, params);
                            if let Some(id) = v.get("_id").and_then(|x| x.as_i64()) {
                                let is_edge = v.get("_src").is_some();
                                if is_edge {
                                    crate::storage::delete_edge_inner(id);
                                } else {
                                    if !*detach {
                                        let deg = crate::spiu::one::<i64>(
                                            "SELECT COALESCE(sum(n),0)::int8 FROM og_data.og_adj WHERE src = $1",
                                            &[id.into()],
                                        )
                                        .ok()
                                        .flatten()
                                        .unwrap_or(0);
                                        if deg > 0 {
                                            error!(
                                                "cannot delete node {id}: it still has {deg} \
                                                 relationship(s). use DETACH DELETE"
                                            );
                                        }
                                    }
                                    crate::storage::delete_node_inner(id);
                                }
                            }
                        }
                    }
                    // `WITH a, b.x AS y WHERE …` row by row: the row continues
                    // with the projected variables, or not at all.
                    Clause::With { proj, where_ } => {
                        // `WITH n, r` that passes on exactly the row's
                        // variables leaves it as it is (D44: a copy per row).
                        let same = where_.is_none()
                            && env.len() == proj.items.len()
                            && proj.items.iter().all(|i| {
                                matches!(&i.expr, Expr::Var(v) if i.alias.as_deref().unwrap_or(v) == v && env.contains_key(v))
                            })
                            && env.keys().all(|k| proj.items.iter().any(|i| matches!(&i.expr, Expr::Var(v) if v == k)));
                        if same {
                            continue;
                        }
                        let next: eval::Env = match project::Projector::project_row(proj, &env, params) {
                            Ok(m) => m.into_iter().collect(),
                            Err(e) => value_fn::raise(&e),
                        };
                        if let Some(w) = where_ {
                            if ev(w, &next, params) != Value::Bool(true) {
                                continue 'rows;
                            }
                        }
                        env = next;
                    }
                    // Held until the elements read later are in (below).
                    Clause::Return(_) if holding => {}
                    Clause::Return(_) => {
                        if let Some(r) = returned.as_mut() {
                            if let Err(e) = r.push(&env, params) {
                                value_fn::raise(&e);
                            }
                        }
                    }
                    // Nothing is skipped silently any more (D42): a clause
                    // this loop does not carry out is refused.
                    other => error!("{} cannot follow a write clause here", clause_name(other)),
                }
            }
            kept.push(env);
        }
        if end == write_clauses.len() {
            if holding {
                let read = Later::finish();
                let vars: Vec<&String> = later.iter().flatten().collect();
                if let Some(r) = returned.as_mut() {
                    for mut env in kept {
                        for v in &vars {
                            if let Some(b) = env.get_mut(v.as_str()) {
                                Later::fill(b, &read);
                            }
                        }
                        if let Err(e) = r.push(&env, params) {
                            value_fn::raise(&e);
                        }
                    }
                }
            }
            break;
        }
        if reading(&write_clauses[end]) {
            // Cypher puts a WITH between an updating clause and a reading one
            // (Neo4j: "WITH is required between CREATE and MATCH"); without
            // one it is not clear which rows the read continues.
            if let Some(prev) = end.checked_sub(1).map(|i| write_clauses[i]) {
                if matches!(prev, Clause::Create(_) | Clause::Merge { .. } | Clause::Set(_)
                    | Clause::Remove(_) | Clause::Delete { .. })
                {
                    error!(
                        "WITH is required between {} and {}",
                        clause_name(prev),
                        clause_name(write_clauses[end])
                    );
                }
            }
            let stop = write_clauses[end..]
                .iter()
                .position(|c| !(reading(c) || matches!(c, Clause::With { .. })))
                .map_or(write_clauses.len(), |i| end + i);
            if stop == write_clauses.len() {
                error!(
                    "a query cannot end with {}: it must end with RETURN or a write clause",
                    clause_name(write_clauses[stop - 1])
                );
            }
            for env in kept.iter_mut() {
                if !written.is_empty() {
                    catch_up(env, &written);
                }
            }
            rows = read_after_write(graph, &write_clauses[end..stop], &write_clauses[stop..], kept, params);
            start = stop;
            continue;
        }
        let Clause::With { proj, where_ } = write_clauses[end] else { unreachable!() };
        let mut with = project::Projector::for_with(proj);
        for env in kept.iter_mut() {
            if !written.is_empty() {
                catch_up(env, &written);
            }
            if let Err(e) = with.push(env, params) {
                value_fn::raise(&e);
            }
        }
        let formed = match with.finish(params) {
            Ok(v) => v,
            Err(e) => value_fn::raise(&e),
        };
        rows = Vec::with_capacity(formed.len());
        for m in formed {
            let env: eval::Env = m.into_iter().collect();
            // WITH's WHERE filters what the projection formed, after its
            // ORDER BY, SKIP and LIMIT.
            if let Some(w) = where_ {
                if ev(w, &env, params) != Value::Bool(true) {
                    continue;
                }
            }
            rows.push(env);
        }
        start = end + 1;
    }
    match returned {
        Some(r) => match r.finish(params) {
            Ok(v) => v.into_iter().map(Value::Object).collect(),
            Err(e) => value_fn::raise(&e),
        },
        None => Vec::new(),
    }
}

/// The clause's keyword, for messages.
fn clause_name(c: &Clause) -> &'static str {
    match c {
        Clause::Match { optional: true, .. } => "OPTIONAL MATCH",
        Clause::Match { .. } => "MATCH",
        Clause::Unwind { .. } => "UNWIND",
        Clause::With { .. } => "WITH",
        Clause::Return(_) => "RETURN",
        Clause::Create(_) => "CREATE",
        Clause::Merge { .. } => "MERGE",
        Clause::Set(_) => "SET",
        Clause::Remove(_) => "REMOVE",
        Clause::Delete { detach: true, .. } => "DETACH DELETE",
        Clause::Delete { .. } => "DELETE",
        Clause::Call { .. } => "CALL",
        Clause::Ddl(_) => "a schema command",
    }
}

/// Reading clauses that follow a write — `MATCH`, `OPTIONAL MATCH`,
/// `UNWIND`, `CALL` and the `WITH`s among them — over the rows the clauses
/// before produced (D42).
///
/// The rows go to the read compiler as a parameter, `UNWIND $__og_rows`
/// numbered by its position, and each variable in scope the clauses name
/// comes out of it under its own name, as a value carried through `WITH` does
/// in a read query (one that they do not name stays here, and is put back on
/// the rows by their number). A node variable the clauses
/// use in a pattern is then looked up by its id, like any node carried
/// through a `WITH`; so the read is the read path's own SQL: the same
/// row-level security, the same `OPTIONAL MATCH`, `WHERE` and `WITH`. A
/// variable the clauses only pass on keeps the value it had.
///
/// It runs after the writes before it have run for every row, in the same
/// transaction: SPI runs it under a new command id, so it sees them (and the
/// rows they deleted are gone from it). Rows come out in the order they came
/// in unless a `WITH` among the clauses orders them.
fn read_after_write(
    graph: &str,
    clauses: &[&Clause],
    rest: &[&Clause],
    rows: Vec<eval::Env>,
    params: &Value,
) -> Vec<eval::Env> {
    if rows.is_empty() {
        return rows;
    }
    const ROWS: &str = "__og_rows";
    const ORD: &str = "__og_i";
    let mut names: Vec<String> = Vec::new();
    for env in &rows {
        for k in env.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
    }
    names.sort();
    let named: String = clauses.iter().map(|c| format!("{c:?}")).collect();
    // A variable the clauses do not name passes through them unchanged when
    // they only match and unwind (no WITH or CALL to end its scope): it stays
    // here and is put back on every row its row produced, instead of going to
    // SQL and back as JSON (D44: in `UNWIND $rows AS r CREATE (n …) WITH n, r
    // MATCH (m {k: r.u}) CREATE (n)-[:R]->(m)` that was `n` on 20,000 rows).
    let simple = clauses.iter().all(|c| matches!(c, Clause::Match { .. } | Clause::Unwind { .. }));
    let (passed, sent): (Vec<String>, Vec<String>) =
        names.into_iter().partition(|k| simple && !named.contains(&format!("{k:?}")));
    // The sent variables that are paths, carried with their nodes (D47).
    let paths: Vec<String> =
        sent.iter().filter(|k| rows.iter().any(|env| env.get(*k).is_some_and(eval::is_carried_path))).cloned().collect();
    // And those that are lists of them, `collect(p)` (D48): marked `*`.
    let paths: Vec<String> = paths
        .into_iter()
        .chain(sent.iter().filter(|k| {
            rows.iter().any(|env| matches!(env.get(*k), Some(Value::Array(xs)) if eval::is_carried_path_list(xs)))
        }).map(|k| format!("*{k}")))
        .collect();
    // What is sent comes back from SQL (or is not needed after): taken out of
    // the rows, not copied; the rows keep what passes through.
    let mut rows = rows;
    let payload: Vec<Value> = rows
        .iter_mut()
        .map(|env| {
            // One variable goes as itself, more as a map of them; the SQL
            // numbers the rows (`compile_after_write`).
            match sent.as_slice() {
                [] => Value::Null,
                [k] => env.remove(k).unwrap_or(Value::Null),
                _ => Value::Object(sent.iter().filter_map(|k| env.remove(k).map(|v| (k.clone(), v))).collect()),
            }
        })
        .collect();
    // The query's own parameters, those the clauses name: an import's
    // `$rows` is already in the rows, as `r`, and need not travel twice.
    let mut p: Map<String, Value> = match params {
        Value::Object(m) => m
            .iter()
            .filter(|(k, _)| named.contains(&format!("Param({k:?})")))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => Map::new(),
    };
    p.insert(ROWS.into(), Value::Array(payload));

    // The SQL depends on the graph, the clauses, the variables sent and what
    // the clauses after use; it is kept like a read query's (`compile_cached`,
    // same key parts and the same reasons not to keep it). D44: compiling it
    // was a fixed 0.2 ms of every such statement.
    let later: String = rest.iter().map(|c| format!("{c:?}")).collect();
    let key = (graph.to_string(), format!("{named}\u{1}{}\u{1}{later}\u{1}{}", sent.join(","), paths.join(",")), schema_epoch(), max_var_length());
    let hit = RAW_CACHE.with(|c| c.borrow().get(&key).cloned());
    let (sql, slim, ordered) = match hit {
        Some(v) => v,
        None => {
            views::take_created_view();
            let v = compile_after_write(graph, clauses, rest, &sent, &paths);
            let in_flight = views::take_created_view()
                || crate::spiu::one::<i32>("SELECT graph_id FROM og_catalog.graph WHERE name = $1", &[graph.into()])
                    .ok()
                    .flatten()
                    .is_some_and(crate::catalog::schema_lock::schema_change_in_flight);
            if !in_flight {
                RAW_CACHE.with(|cache| {
                    let mut m = cache.borrow_mut();
                    if m.len() > 512 {
                        m.clear();
                    }
                    m.insert(key, v.clone());
                });
            }
            v
        }
    };
    let mut out = exec_json_owned(&sql, Value::Object(p));
    // Back in input order (sorted here: in SQL the key is a jsonb value and
    // the sort of 20,000 rows went to disk).
    if ordered {
        out.sort_by_key(|r| r.get(ORD).and_then(Value::as_u64).unwrap_or(u64::MAX));
    }
    out.into_iter()
        .map(|row| match row {
            Value::Object(m) => {
                let mut env: eval::Env = HashMap::with_capacity(m.len() + passed.len());
                if !passed.is_empty() {
                    let from = m.get(ORD).and_then(Value::as_u64).and_then(|i| rows.get(i as usize));
                    let from = from.unwrap_or_else(|| error!("reading after a write: a row lost its origin"));
                    for k in &passed {
                        if let Some(v) = from.get(k) {
                            env.insert(k.clone(), v.clone());
                        }
                    }
                }
                for (k, v) in m {
                    if k.starts_with("__og_") {
                        continue;
                    }
                    // An OPTIONAL MATCH that found nothing: null, not {_id: null}.
                    let v = if slim.contains(&k) && !v.is_null() { json!({ "_id": v }) } else { v };
                    env.insert(k, v);
                }
                env
            }
            _ => HashMap::new(),
        })
        .collect()
}

thread_local! {
    /// `read_after_write`'s compiled SQL, with the variables it returns as ids
    /// and whether its rows come back in input order. Key: (graph, clauses,
    /// variables sent, clauses after, schema epoch, og.max_var_length).
    static RAW_CACHE: RefCell<HashMap<(String, String, i64, u32), (String, Vec<String>, bool)>> =
        RefCell::new(HashMap::new());
}

/// The SQL of `read_after_write`: `UNWIND $__og_rows`, each sent variable out
/// of it under its own name, the clauses, and every variable bound after them
/// that a later clause names (a node only read by id comes out as its id).
fn compile_after_write(graph: &str, clauses: &[&Clause], rest: &[&Clause], sent: &[String], paths: &[String]) -> (String, Vec<String>, bool) {
    const ROWS: &str = "__og_rows";
    const ROW: &str = "__og_r";
    const ORD: &str = "__og_i";
    let mut c = compile::Compiler::new(graph);
    let carry = Clause::With {
        proj: Projection {
            items: std::iter::once(ReturnItem { expr: Expr::Var(ORD.into()), alias: Some(ORD.into()), text: None })
                .chain(sent.iter().map(|k| {
                    let expr = match sent {
                        [_] => Expr::Var(ROW.into()),
                        _ => Expr::Prop(Box::new(Expr::Var(ROW.into())), k.clone()),
                    };
                    ReturnItem { expr, alias: Some(k.clone()), text: None }
                }))
                .collect(),
            ..Default::default()
        },
        where_: None,
    };
    // A node the clauses after the read use only by its id (`… MATCH (m …)
    // CREATE (n)-[:R]->(m)`) comes out as its id, not as JSON built for it; a
    // variable no later clause names (`r` there) does not come out at all.
    let mut slim: Vec<String> = Vec::new();
    (|| -> Result<(String, Vec<String>, bool), String> {
        c.compile_unwind_numbered(&Expr::Param(ROWS.into()), ROW, ORD)?;
        c.compile_read_clause(&carry)?;
        for p in paths {
            match p.strip_prefix('*') {
                Some(l) => c.rebind_carried_path_list(l),
                None => c.rebind_carried_path(p),
            }
        }
        for cl in clauses {
            c.compile_read_clause(cl)?;
        }
        let vars = c.bound_vars();
        let ordered = vars.iter().any(|v| v == ORD) && !clauses.iter().any(|c| matches!(c, Clause::With { .. }));
        let vars: Vec<String> = vars.into_iter().filter(|v| v == ORD || clauses_name(rest, v)).collect();
        for v in &vars {
            if matches!(c.binding(v), Some(compile::Bind::Node { .. })) && !clauses_read(rest, v) {
                slim.push(v.clone());
            }
        }
        let proj = Projection {
            items: vars
                .into_iter()
                .map(|v| {
                    let expr = if slim.contains(&v) {
                        Expr::Func { name: "id".into(), args: vec![Expr::Var(v.clone())], distinct: false }
                    } else {
                        Expr::Var(v.clone())
                    };
                    ReturnItem { expr, alias: Some(v), text: None }
                })
                .collect(),
            ..Default::default()
        };
        c.set_carry_paths(true);
        c.build_select_pub(&proj).map(|compiled| (compiled.sql, slim.clone(), ordered))
    })()
    .unwrap_or_else(|e| error!("cypher error: {e}"))
}

/// Could `clauses` name `var` at all — or every variable, through `*`?
/// Conservative, from the debug form (any quoted `"var"` counts).
fn clauses_name(clauses: &[&Clause], var: &str) -> bool {
    let q = format!("{var:?}");
    clauses.iter().any(|c| match c {
        Clause::Return(p) | Clause::With { proj: p, .. } if p.items.iter().any(|i| matches!(i.expr, Expr::Star)) => true,
        _ => format!("{c:?}").contains(&q),
    })
}

/// An expression's value on the write path: a Cypher type error is raised
/// as the read path raises it (D38: `SET n.c = 1 + true` stored "1true");
/// anything else the evaluator cannot answer is null, as before.
fn ev(e: &Expr, env: &eval::Env, params: &Value) -> Value {
    match eval::eval_or_null(e, env, params) {
        Ok(v) => v,
        Err(m) => value_fn::raise(&m),
    }
}

/// Could this write add a label, a relationship type or a property column, or
/// change a column's type? Decided from the query and the catalog before
/// anything runs (see `run_write`). Erring towards yes only costs
/// serialisation; a no that turns out wrong falls back to taking the catalog
/// lock where the schema actually grows, as every write did before.
///
/// Yes when a CREATE/MERGE names a label or relationship type that does not
/// exist, or writes a key its type does not declare; when SET writes a key the
/// variable's type does not declare (any type of the graph, when the variable
/// has no label); when a float literal goes into an `int8` column. Keys of a
/// `SET n += $map` parameter are read from the parameter.
///
/// D37 closes the forms this used to miss, whose growth then happened after the
/// read part had locked the tables it needed (two such writes deadlocked):
/// * `SET n += <map>` where the map is not a literal or a direct parameter —
///   an `UNWIND $rows AS row … SET n += row` (or `row.props`) reads the keys
///   and values of every element of the parameter; any other map expression
///   counts as growth, since its keys are unknown until it runs;
/// * a float parameter (or a float field of an `UNWIND`ed parameter, or an
///   expression over one, or `toFloat()`) into an `int8` column — the
///   promotion;
/// * a variable without a label: the key must be declared on *every* stored
///   type of the graph, not just on some type, and not as `int8` when the value
///   may be a float — the row may be of any of them;
/// * `SET n:New` naming a label that does not exist (`REMOVE n:Old SET n:New`
///   renames a type).
/// What remains unforeseeable (a value read from a float property into an
/// `int8` one, say) takes the lock where the schema grows; if this transaction
/// already holds a table of the graph by then and another session is changing
/// the schema, that is a clean 40001 (`schema_lock::lock_graph_catalog`).
fn write_may_grow_schema(gid: i32, q: &Query, params: &Value) -> bool {
    use crate::catalog::types::try_type_id;
    // `UNWIND $p AS alias`: the elements the alias takes, for reading keys and
    // value kinds before anything runs.
    let unwound: HashMap<String, Vec<Value>> = q
        .clauses
        .iter()
        .filter_map(|c| match c {
            Clause::Unwind { expr: Expr::Param(p), alias } => match params.get(p) {
                Some(Value::Array(a)) => Some((alias.clone(), a.clone())),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let is_float = |v: &Value| matches!(v, Value::Number(n) if n.is_f64());
    // Could this expression evaluate to a non-integral number?
    fn may_be_float(e: &Expr, params: &Value, unwound: &HashMap<String, Vec<Value>>) -> bool {
        let fl = |v: &Value| matches!(v, Value::Number(n) if n.is_f64());
        match e {
            Expr::Lit(Lit::Float(_)) => true,
            Expr::Param(p) => params.get(p).is_some_and(fl),
            Expr::Prop(base, key) => match base.as_ref() {
                Expr::Var(a) => unwound.get(a).is_some_and(|rows| rows.iter().any(|r| r.get(key).is_some_and(fl))),
                Expr::Param(p) => params.get(p).and_then(|m| m.get(key)).is_some_and(fl),
                _ => false,
            },
            Expr::Binary(_, a, b) => may_be_float(a, params, unwound) || may_be_float(b, params, unwound),
            Expr::Neg(a) => may_be_float(a, params, unwound),
            Expr::Case { whens, else_, .. } => {
                whens.iter().any(|(_, t)| may_be_float(t, params, unwound))
                    || else_.as_ref().is_some_and(|x| may_be_float(x, params, unwound))
            }
            Expr::Func { name, args, .. } => {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "tofloat" | "rand" | "sqrt" | "exp" | "log" | "log10" | "avg" | "pi" | "e" | "sin" | "cos"
                        | "tan" | "atan" | "atan2" | "asin" | "acos" | "radians" | "degrees" | "haversin"
                ) || (matches!(name.to_ascii_lowercase().as_str(), "coalesce" | "abs" | "round" | "ceil" | "floor" | "sign" | "max" | "min" | "sum")
                    && args.iter().any(|a| may_be_float(a, params, unwound)))
            }
            _ => false,
        }
    }
    // A value as `keys_grow` judges it: a float stands for itself, anything
    // else for "not a float".
    let as_judged = |e: &Expr| -> Expr {
        if may_be_float(e, params, &unwound) {
            Expr::Lit(Lit::Float(0.5))
        } else {
            Expr::Lit(Lit::Null)
        }
    };
    let keys_of = |v: &Value| -> Vec<(String, Expr)> {
        match v {
            Value::Object(m) => m
                .iter()
                .map(|(k, x)| (k.clone(), if is_float(x) { Expr::Lit(Lit::Float(0.5)) } else { Expr::Lit(Lit::Null) }))
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut props: HashMap<i32, Vec<(String, String)>> = HashMap::new();
    let mut declared = |tid: i32| -> Vec<(String, String)> {
        props
            .entry(tid)
            .or_insert_with(|| {
                Spi::connect(|client| {
                    client
                        .select(
                            "SELECT name, data_type FROM og_catalog.property WHERE type_id = $1",
                            None,
                            &[tid.into()],
                        )
                        .map(|t| {
                            t.filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })
            .clone()
    };
    // label (most specific) each variable is written or matched under
    let mut var_type: HashMap<String, Option<i32>> = HashMap::new();
    // Variables bound by a relationship pattern (the rest are nodes).
    let mut rel_vars: Vec<String> = Vec::new();
    let type_of = |labels: &[String]| -> Result<Option<i32>, ()> {
        let mut last = None;
        for l in labels {
            match try_type_id(gid, l) {
                Some(t) => last = Some(t),
                None => return Err(()),
            }
        }
        Ok(last)
    };
    let keys_grow = |tid: i32, keys: &[(String, Expr)], declared: &mut dyn FnMut(i32) -> Vec<(String, String)>| -> bool {
        let d = declared(tid);
        keys.iter().any(|(k, v)| match d.iter().find(|(n, _)| n == k) {
            None => true,
            Some((_, dt)) => dt == "int8" && matches!(as_judged(v), Expr::Lit(Lit::Float(_))),
        })
    };
    let mut patterns: Vec<(&Pattern, bool)> = Vec::new();
    let mut sets: Vec<&SetOp> = Vec::new();
    for c in &q.clauses {
        match c {
            Clause::Match { patterns: ps, .. } => patterns.extend(ps.iter().map(|p| (p, false))),
            Clause::Create(ps) => patterns.extend(ps.iter().map(|p| (p, true))),
            Clause::Merge { pattern, on_create, on_match } => {
                patterns.push((pattern, true));
                sets.extend(on_create.iter().chain(on_match.iter()));
            }
            Clause::Set(items) => sets.extend(items.iter()),
            _ => {}
        }
    }
    for (p, writes) in &patterns {
        for e in &p.elems {
            match e {
                PatElem::Node(np) => {
                    let bound_ref = np.labels.is_empty()
                        && np.var.as_ref().is_some_and(|v| var_type.contains_key(v));
                    if bound_ref {
                        continue;
                    }
                    let t = match type_of(&np.labels) {
                        Ok(t) => t,
                        Err(()) if *writes => return true,
                        Err(()) => None,
                    };
                    if let Some(v) = &np.var {
                        var_type.entry(v.clone()).or_insert(t);
                    }
                    if *writes {
                        if let Some(t) = t {
                            if keys_grow(t, &np.props, &mut declared) {
                                return true;
                            }
                        }
                    }
                }
                PatElem::Rel(rp) => {
                    let t = match type_of(&rp.types[..rp.types.len().min(1)]) {
                        Ok(t) => t,
                        Err(()) if *writes => return true,
                        Err(()) => None,
                    };
                    if let Some(v) = &rp.var {
                        var_type.entry(v.clone()).or_insert(t);
                        rel_vars.push(v.clone());
                    }
                    if *writes {
                        if let Some(t) = t {
                            if keys_grow(t, &rp.props, &mut declared) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    for op in sets {
        let (var, keys): (&String, Vec<(String, Expr)>) = match op {
            SetOp::Prop { var, prop, value } => (var, vec![(prop.clone(), value.clone())]),
            SetOp::Map { var, value, .. } => match value {
                Expr::Map(items) => (var, items.clone()),
                Expr::Param(name) => match params.get(name) {
                    Some(v @ Value::Object(_)) => (var, keys_of(v)),
                    // Not a map: the write itself refuses it.
                    _ => continue,
                },
                // `UNWIND $rows AS row … SET n += row` / `+= row.props`: every
                // element's keys (D37).
                Expr::Var(a) if unwound.contains_key(a) => {
                    let mut ks: Vec<(String, Expr)> = Vec::new();
                    for r in &unwound[a] {
                        ks.extend(keys_of(r));
                    }
                    (var, ks)
                }
                Expr::Prop(base, field) if matches!(base.as_ref(), Expr::Var(a) if unwound.contains_key(a)) => {
                    let Expr::Var(a) = base.as_ref() else { unreachable!() };
                    let mut ks: Vec<(String, Expr)> = Vec::new();
                    for r in &unwound[a] {
                        if let Some(m) = r.get(field) {
                            ks.extend(keys_of(m));
                        }
                    }
                    (var, ks)
                }
                // Keys unknown until it runs (D37: this used to count as "no").
                _ => return true,
            },
            SetOp::Label { labels, .. } => {
                // `SET n:New` with a label that does not exist yet is the
                // second half of a rename (`rename_label`), a schema change.
                if labels.iter().any(|l| try_type_id(gid, l).is_none()) {
                    return true;
                }
                continue;
            }
        };
        match var_type.get(var).copied().flatten() {
            Some(t) => {
                if keys_grow(t, &keys, &mut declared) {
                    return true;
                }
            }
            None => {
                // No label to go by: the row may be of any stored type of the
                // graph, so a key some stored type does not declare — or
                // declares as `int8` while the value may be a float — may grow
                // it (D37; this used to ask only whether *some* type had it).
                let floats: Vec<bool> =
                    keys.iter().map(|(_, v)| matches!(as_judged(v), Expr::Lit(Lit::Float(_)))).collect();
                // Stored types of the variable's kind: relationship types for a
                // relationship variable, node types otherwise.
                let known = crate::spiu::one::<bool>(
                    "SELECT NOT EXISTS (
                       SELECT 1 FROM og_catalog.type t, unnest($2::text[], $3::bool[]) AS u(k, fl)
                        WHERE t.graph_id = $1 AND t.storage_table IS NOT NULL
                          AND (t.storage_table LIKE 'og_data.e\\_%') = $4
                          AND NOT EXISTS (SELECT 1 FROM og_catalog.property p
                                           WHERE p.type_id = t.type_id AND p.name = u.k
                                             AND NOT (u.fl AND p.data_type = 'int8')))",
                    &[
                        gid.into(),
                        keys.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>().into(),
                        floats.into(),
                        rel_vars.contains(var).into(),
                    ],
                )
                .ok()
                .flatten()
                .unwrap_or(false);
                if !known {
                    return true;
                }
            }
        }
    }
    false
}

/// `og.bulk_write` — `on` (the default) or `off`, which sends every write
/// through the per-row path. For comparing the two paths, and as a way out
/// should the bulk path ever disagree with it.
fn bulk_write_enabled() -> bool {
    let v = crate::spiu::one::<String>("SELECT current_setting('og.bulk_write', true)", &[])
        .ok()
        .flatten()
        .unwrap_or_default();
    match v.trim().to_ascii_lowercase().as_str() {
        "" | "on" | "true" | "1" => true,
        "off" | "false" | "0" => false,
        other => error!("og.bulk_write must be 'on' or 'off', got '{other}'"),
    }
}

/// One CREATE over every binding row at once (D18, defect E17).
///
/// Covered: a CREATE clause whose patterns are each either a single new node
/// `(n:L {…})` — its variable unbound — or one relationship between two nodes
/// already bound `(a)-[r:T {…}]->(b)` (bound by the read part or by an earlier
/// node pattern of the same clause), followed by nothing but `WITH` and
/// `RETURN` up to the point where every row is needed anyway (a reading
/// clause, an aggregating WITH, the end — see `run_write`); `rest` is every
/// clause after it, which decides whether the created entities are read back.
/// Each pattern becomes one `storage::create_nodes_bulk` /
/// `create_edges_bulk` call over all rows. Anything else — `MERGE`, `SET`
/// after the CREATE, a path through a new node, a path variable, an endpoint
/// that is null in some row (OPTIONAL MATCH), a variable-length or untyped
/// relationship — returns `false` before writing anything, and the per-row
/// path runs as it always has.
///
/// Differences from the per-row path, all invisible to the result: ids of one
/// type are allocated in row order as before, but two node patterns of the
/// same type in one clause are allocated pattern by pattern rather than
/// interleaved; and `RETURN` sees the nodes after every row was written, which
/// is also what Neo4j does.
fn bulk_create(
    graph: &str,
    gid: i32,
    pats: &[Pattern],
    envs: &mut [eval::Env],
    params: &Value,
    rest: &[&Clause],
) -> bool {
    enum Step<'a> {
        Node(&'a NodePat),
        Edge(&'a NodePat, &'a RelPat, &'a NodePat),
    }
    let bound_id = |env: &eval::Env, v: &Option<String>| -> bool {
        v.as_ref()
            .and_then(|v| env.get(v))
            .and_then(|x| x.get("_id"))
            .and_then(Value::as_i64)
            .is_some()
    };
    let mut steps: Vec<Step> = Vec::new();
    let mut created: Vec<&str> = Vec::new();
    for p in pats {
        if p.path_var.is_some() {
            return false;
        }
        match p.elems.as_slice() {
            [PatElem::Node(np)] => {
                if np.labels.is_empty() {
                    return false;
                }
                if let Some(v) = &np.var {
                    if created.contains(&v.as_str()) || envs.iter().any(|e| e.contains_key(v)) {
                        return false;
                    }
                    created.push(v);
                }
                steps.push(Step::Node(np));
            }
            [PatElem::Node(a), PatElem::Rel(r), PatElem::Node(b)] => {
                if r.types.len() != 1 || r.range.is_some() {
                    return false;
                }
                for end in [a, b] {
                    let Some(v) = &end.var else { return false };
                    let from_clause = created.contains(&v.as_str());
                    if !from_clause && !envs.iter().all(|e| bound_id(e, &end.var)) {
                        return false;
                    }
                }
                if let Some(v) = &r.var {
                    if created.contains(&v.as_str()) || envs.iter().any(|e| e.contains_key(v)) {
                        return false;
                    }
                    created.push(v);
                }
                steps.push(Step::Edge(a, r, b));
            }
            _ => return false,
        }
    }

    let id_of = |env: &eval::Env, v: &Option<String>| -> i64 {
        v.as_ref()
            .and_then(|v| env.get(v))
            .and_then(|x| x.get("_id"))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| error!("bulk CREATE: an endpoint lost its binding"))
    };
    for step in steps {
        match step {
            Step::Node(np) => {
                let tid = crate::catalog::types::resolve_or_create_label_set(gid, graph, &np.labels, "entity");
                let label = np.labels.last().map(String::as_str).unwrap_or("");
                let payloads: Vec<Value> = envs.iter().map(|env| props_json(&np.props, env, params)).collect();
                let ids = crate::storage::create_nodes_bulk(tid, label, payloads);
                if let Some(v) = &np.var {
                    bind_bulk(envs, v, &ids, clauses_read(rest, v), Some(tid));
                }
            }
            Step::Edge(a, r, b) => {
                let mut src = Vec::with_capacity(envs.len());
                let mut dst = Vec::with_capacity(envs.len());
                for env in envs.iter() {
                    let (x, y) = (id_of(env, &a.var), id_of(env, &b.var));
                    let (s, d) = match r.dir {
                        Dir::In => (y, x),
                        _ => (x, y),
                    };
                    src.push(s);
                    dst.push(d);
                }
                let tid = crate::catalog::types::resolve_or_create_label_set(gid, graph, &r.types[..1], "relation");
                let payloads: Vec<Value> = envs.iter().map(|env| props_json(&r.props, env, params)).collect();
                let ends = r.var.as_ref().map(|_| (src.clone(), dst.clone()));
                let ids = crate::storage::create_edges_bulk(tid, &r.types[0], src, dst, payloads);
                if let (Some(v), Some((src, dst))) = (&r.var, ends) {
                    if clauses_read_as(rest, v, true) {
                        bind_bulk(envs, v, &ids, true, None);
                    } else {
                        // With its type and ends, as a row-by-row CREATE binds
                        // one: `type(w)` needs no read either (D48).
                        for (env, (id, (s, d))) in envs.iter_mut().zip(ids.iter().zip(src.iter().zip(&dst))) {
                            env.insert(v.clone(), json!({ "_id": id, "_type": r.types[0], "_src": s, "_dst": d }));
                        }
                    }
                }
            }
        }
    }
    true
}

/// Does `e` mention variable `var` anywhere? Conservative: any `Var(var)` in
/// the expression's debug form counts.
fn expr_mentions(e: &Expr, var: &str) -> bool {
    format!("{e:?}").contains(&format!("Var({var:?})"))
}

/// Does the debug form `d` of an expression mention `var` in any way — as a
/// variable, as the subject of a map projection, or inside a pattern?
/// Conservative.
fn mentioned_in(d: &str, var: &str) -> bool {
    d.contains(&format!("Var({var:?})"))
        || d.contains(&format!("var: {var:?}"))
        || d.contains(&format!("var: Some({var:?})"))
}

/// [`mentions`], leaving out `id(var)`, `elementId(var)` and `labels(var)`
/// — and with `rel`, `type(var)` — the functions a binding without the
/// element's properties answers as one with them does: `{_id}` for a node
/// (`labels` reads the type from the id), `{_id, _type, _src, _dst}` for a
/// relationship (D48: `CREATE … RETURN id(w)` read every `w` back).
fn reads_beyond_identity(e: &Expr, var: &str, rel: bool) -> bool {
    let d = format!("{e:?}");
    const HEAD: &str = "Func { name: \"";
    let tail = format!("\", args: [Var({var:?})], distinct: false }}");
    let mut kept = String::with_capacity(d.len());
    let mut rest = d.as_str();
    while let Some(i) = rest.find(HEAD) {
        let after = &rest[i + HEAD.len()..];
        let name = after.split('"').next().unwrap_or_default().to_ascii_lowercase();
        let identity = matches!(name.as_str(), "id" | "elementid" | "labels") || (rel && name == "type");
        if identity && after[name.len()..].starts_with(&tail) {
            kept.push_str(&rest[..i]);
            kept.push_str("Lit(Null)");
            rest = &after[name.len() + tail.len()..];
        } else {
            kept.push_str(&rest[..i + HEAD.len()]);
            rest = after;
        }
    }
    kept.push_str(rest);
    mentioned_in(&kept, var)
}

/// Could `clauses` — everything after the point where `var` was bound — read
/// more of the entity `var` names than its id? When not, the write path binds
/// it to `{_id}` only and skips building its JSON (D42; the same rule decides
/// whether a bulk CREATE reads its nodes back).
///
/// Only the id is read where the variable is an endpoint of a relationship a
/// CREATE makes, a node of a MATCH pattern (matched again by its id, its
/// properties then read from the table), or an item a WITH passes on under
/// its own name; a WITH that does not pass it on ends its scope. Anything
/// else that mentions it — an expression, RETURN, SET, MERGE, DELETE, `*` —
/// counts as reading it, except `id(var)`, `elementId(var)` and
/// `labels(var)`, which need only the id (D48; see `reads_beyond_identity`).
fn clauses_read(clauses: &[&Clause], var: &str) -> bool {
    clauses_read_as(clauses, var, false)
}

/// [`clauses_read`]; `rel`: `var` is a relationship bound with its type
/// (`{_id, _type, _src, _dst}`), so `type(var)` does not read it either.
fn clauses_read_as(clauses: &[&Clause], var: &str, rel: bool) -> bool {
    let in_expr = |e: &Expr| reads_beyond_identity(e, var, rel);
    let in_props = |props: &[(String, Expr)]| props.iter().any(|(_, e)| in_expr(e));
    let in_pattern = |p: &Pattern| {
        p.path_var.as_deref() == Some(var)
            || p.elems.iter().any(|el| match el {
                PatElem::Node(n) => in_props(&n.props),
                PatElem::Rel(r) => r.var.as_deref() == Some(var) || in_props(&r.props),
            })
    };
    for c in clauses {
        match c {
            Clause::Create(pats) => {
                if pats.iter().any(|p| in_pattern(p)) {
                    return true;
                }
            }
            Clause::Match { patterns, where_, .. } => {
                if patterns.iter().any(|p| in_pattern(p)) || where_.as_ref().is_some_and(|w| in_expr(w)) {
                    return true;
                }
            }
            Clause::With { proj, where_ } => {
                let mut passed = false;
                for i in &proj.items {
                    match &i.expr {
                        Expr::Star => return true,
                        Expr::Var(v) if v == var && i.alias.as_deref().unwrap_or(v) == var => passed = true,
                        e if in_expr(e) => return true,
                        _ => {}
                    }
                }
                let modifiers = proj.order.iter().map(|o| &o.expr).chain(&proj.skip).chain(&proj.limit).chain(where_);
                if modifiers.into_iter().any(|e| in_expr(e)) {
                    return true;
                }
                if !passed {
                    return false;
                }
            }
            // `RETURN count(*)` reads no variable; `RETURN *` reads them all.
            Clause::Return(proj) => {
                let exprs = proj.items.iter().map(|i| &i.expr).chain(proj.order.iter().map(|o| &o.expr));
                if proj.items.iter().any(|i| matches!(i.expr, Expr::Star))
                    || exprs.chain(&proj.skip).chain(&proj.limit).any(|e| in_expr(e))
                {
                    return true;
                }
            }
            other => {
                let d = format!("{other:?}");
                if d.contains("Star")
                    || d.contains(&format!("Var({var:?})"))
                    || d.contains(&format!("var: {var:?}"))
                    || d.contains(&format!("var: Some({var:?})"))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// The variables a CREATE clause run row by row creates whose properties no
/// later clause reads (D45): `rest` reads them only by id, or writes their
/// properties without reading them — `SET w.k = 1`, `SET w += {k: 1}`,
/// `SET w:L`. Each of those was read back from its table after every row's
/// CREATE (`og_node_json` / `og_edge_json`, about half of the cost of 20,000
/// `CREATE (a)-[w:T]->(b) SET w.k = …` rows). `SET w = {…}` replaces, which
/// needs the properties it clears, so it counts as reading; so does any
/// expression naming the variable, and anything `clauses_read` counts.
fn created_unread(pats: &[Pattern], rest: &[&Clause]) -> Vec<String> {
    // (variable, is a relationship)
    let mut created: Vec<(&str, bool)> = Vec::new();
    for p in pats {
        if p.path_var.is_some() {
            return Vec::new();
        }
        for el in &p.elems {
            match el {
                PatElem::Node(n) if !n.labels.is_empty() || !n.props.is_empty() => {
                    created.extend(n.var.as_deref().map(|v| (v, false)))
                }
                PatElem::Rel(r) => created.extend(r.var.as_deref().map(|v| (v, true))),
                _ => {}
            }
        }
    }
    let in_clause = |v: &str, rel: bool| {
        pats.iter().any(|p| {
            p.elems.iter().any(|el| match el {
                PatElem::Node(n) => n.props.iter().any(|(_, e)| reads_beyond_identity(e, v, rel)),
                PatElem::Rel(r) => r.props.iter().any(|(_, e)| reads_beyond_identity(e, v, rel)),
            })
        })
    };
    created
        .into_iter()
        .filter(|(v, rel)| !in_clause(v, *rel) && !clauses_read_beyond_set(rest, v, *rel))
        .map(|(v, _)| v.to_string())
        .collect()
}

/// `clauses_read`, except that a SET or REMOVE that only writes properties or
/// labels of `var` — values that do not mention it, a merging map — does not
/// read it.
fn clauses_read_beyond_set(clauses: &[&Clause], var: &str, rel: bool) -> bool {
    for (i, c) in clauses.iter().enumerate() {
        match c {
            Clause::Set(items) | Clause::Remove(items) => {
                let reads = items.iter().any(|it| match it {
                    SetOp::Prop { value, .. } => reads_beyond_identity(value, var, rel),
                    SetOp::Map { var: v, value, merge } => {
                        reads_beyond_identity(value, var, rel) || (v == var && !*merge)
                    }
                    SetOp::Label { .. } => false,
                });
                if reads {
                    return true;
                }
            }
            Clause::With { proj, .. } => {
                if clauses_read_as(&clauses[i..=i], var, rel) {
                    return true;
                }
                let passed = proj
                    .items
                    .iter()
                    .any(|it| matches!(&it.expr, Expr::Var(v) if v == var && it.alias.as_deref().unwrap_or(v) == var));
                if !passed {
                    return false;
                }
            }
            _ => {
                if clauses_read_as(&clauses[i..=i], var, rel) {
                    return true;
                }
            }
        }
    }
    false
}

/// Bind `var` to the created ids in every row: the whole entity when a later
/// clause may read it, otherwise only the id a later pattern needs.
///
/// Nodes of a type stored in a table are read back in one statement over that
/// table, with the expression the read path builds a node with (E46: calling
/// `og_node_json` once per id was about 500 of the 640 ms of a 20,000-row
/// `UNWIND … CREATE … RETURN n.x`). It runs as the calling role, as
/// `og_node_json` did: a row the role cannot see reads as null, and the
/// binding is then the id alone, as before. Edges, and a type not stored in a
/// table here, are read per id as before.
fn bind_bulk(envs: &mut [eval::Env], var: &str, ids: &[i64], full: bool, node_type: Option<i32>) {
    let values: Vec<Value> = match (full, node_type, ids.first()) {
        (true, Some(tid), _) => read_back(ids, tid, false),
        // Edges of one type, in its table, likewise (D45).
        (true, None, Some(first)) => read_back(ids, crate::id::id_type(*first), true),
        _ => ids.iter().map(|id| json!({ "_id": id })).collect(),
    };
    for (env, (v, id)) in envs.iter_mut().zip(values.into_iter().zip(ids)) {
        let v = if v.is_null() { json!({ "_id": id }) } else { v };
        env.insert(var.to_string(), v);
    }
}

/// `unread`: variables bound to what was created without reading it back —
/// see `created_unread`; `later`: those read at the end of the statement
/// where the write does not say what a read gives (`Later`).
#[allow(clippy::too_many_arguments)]
fn create_pattern(
    graph: &str,
    gid: i32,
    p: &Pattern,
    env: &mut eval::Env,
    params: &Value,
    unread: &[String],
    later: &[String],
) {
    let mut prev: Option<i64> = None;
    let mut pending: Option<&RelPat> = None;

    for elem in &p.elems {
        match elem {
            PatElem::Node(np) => {
                let id = match np.var.as_ref().and_then(|v| env.get(v)) {
                    Some(v) if v.get("_id").is_some() => v["_id"].as_i64().unwrap(),
                    // Bound, but to null — an OPTIONAL MATCH that matched
                    // nothing (D32). Creating a fresh node in its place would
                    // invent the endpoint; Cypher refuses the row.
                    Some(Value::Null) => error!(
                        "cannot CREATE with node '{}': it is null (an OPTIONAL MATCH found nothing)",
                        np.var.as_deref().unwrap_or_default()
                    ),
                    _ => {
                        let tid = crate::catalog::types::resolve_or_create_label_set(
                            gid,
                            graph,
                            &np.labels,
                            "entity",
                        );
                        let label = np.labels.last().map(String::as_str).unwrap_or("");
                        let props = props_json(&np.props, env, params);
                        let read = np.var.as_ref().filter(|v| !unread.contains(v)).map(|_| props.clone());
                        let id = crate::storage::create_node_inner(gid, tid, label, props);
                        if let Some(v) = &np.var {
                            let bound = match &read {
                                None => json!({ "_id": id }),
                                Some(p) => written_or_read(tid, id, None, p, later.contains(v)),
                            };
                            env.insert(v.clone(), bound);
                        }
                        id
                    }
                };
                if let (Some(src), Some(rel)) = (prev, pending.take()) {
                    create_rel(graph, gid, rel, src, id, env, params, unread, later);
                }
                prev = Some(id);
            }
            PatElem::Rel(rp) => pending = Some(rp),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_rel(
    graph: &str,
    gid: i32,
    rel: &RelPat,
    a: i64,
    b: i64,
    env: &mut eval::Env,
    params: &Value,
    unread: &[String],
    later: &[String],
) {
    if rel.types.len() != 1 {
        error!("CREATE requires exactly one relationship type");
    }
    let (src, dst) = match rel.dir {
        Dir::In => (b, a),
        _ => (a, b),
    };
    // Same rule as node labels: a relationship type written for the first time
    // is declared, not refused.
    let tid = crate::catalog::types::resolve_or_create_label_set(
        gid,
        graph,
        &rel.types[..1],
        "relation",
    );
    let props = props_json(&rel.props, env, params);
    let read = rel.var.as_ref().filter(|v| !unread.contains(v)).map(|_| props.clone());
    let eid = crate::storage::create_edge_inner(gid, tid, &rel.types[0], src, dst, props);
    if let Some(v) = &rel.var {
        // `_src` is what tells a relationship from a node (`apply_set`).
        let bound = match &read {
            None => json!({ "_id": eid, "_type": rel.types[0], "_src": src, "_dst": dst }),
            // What was written, where that is what a read would give (D48).
            Some(p) => written_or_read(tid, eid, Some((src, dst, &rel.types[0])), p, later.contains(v)),
        };
        env.insert(v.clone(), bound);
    }
}

/// A created element's value: what was written where that is what a read
/// gives (`storage::written_element`, D48), else read back — with `later`,
/// at the end of the statement (`Later`), bound meanwhile as an unread one
/// is. `og.read_back_created = on` reads every one back at once, as before
/// D48 (for comparing the two).
fn written_or_read(tid: i32, id: i64, ends: Option<(i64, i64, &str)>, props: &Value, later: bool) -> Value {
    if !read_back_forced() {
        if let Some(v) = crate::storage::written_element(tid, id, ends.map(|(s, d, _)| (s, d)), props) {
            return v;
        }
    }
    if later {
        return Later::add(id, tid, ends);
    }
    match ends {
        None => node_json(id, tid),
        Some(_) => edge_json(id),
    }
}

/// Created elements whose read back is put off to the end of the write
/// statement (D48): one statement per type for every row, where each row
/// read its own (about 20 µs a row: an SPI execution that sees the
/// statement's own writes). Only where nothing but the final RETURN reads
/// them and nothing but this row's SET and REMOVE writes them — every write
/// clause a CREATE, SET or REMOVE (`run_write`) — so the table at the end
/// holds what it held after the row's CREATE, but for those writes, which
/// the row's binding carries and lays over the read (`fill`). A schema
/// change the statement makes (a column declared or promoted by a later
/// row's write, which could change how a row already written reads) reads
/// what is pending first (`read_now`, from `storage::reconcile_props`).
///
/// One frame per write statement running in this backend, innermost last.
#[derive(Default)]
struct Later {
    /// (id, type, is a relationship) not read yet, in order.
    pending: Vec<(i64, i32, bool)>,
    /// What was read: the element, or null where the role cannot see it.
    read: HashMap<i64, Value>,
}

thread_local! {
    static LATER: RefCell<Vec<Later>> = const { RefCell::new(Vec::new()) };
}

/// The frame of one statement, taken off when it ends, also by an error.
struct LaterFrame;

impl Drop for LaterFrame {
    fn drop(&mut self) {
        LATER.with(|l| l.borrow_mut().pop());
    }
}

impl Later {
    fn frame() -> LaterFrame {
        LATER.with(|l| l.borrow_mut().push(Later::default()));
        LaterFrame
    }

    /// Put off reading element `id`; its binding until then, as an unread
    /// one, marked `_later` (see `see_write`).
    fn add(id: i64, tid: i32, ends: Option<(i64, i64, &str)>) -> Value {
        LATER.with(|l| {
            if let Some(f) = l.borrow_mut().last_mut() {
                f.pending.push((id, tid, ends.is_some()));
            }
        });
        match ends {
            None => json!({ "_id": id, "_later": true }),
            Some((src, dst, ty)) => json!({
                "_id": id,
                "_type": ty,
                "_src": src,
                "_dst": dst,
                "_later": true,
            }),
        }
    }

    /// Read every element pending in any frame.
    fn read_now() {
        let pending: Vec<(usize, Vec<(i64, i32, bool)>)> = LATER.with(|l| {
            l.borrow_mut()
                .iter_mut()
                .enumerate()
                .filter(|(_, f)| !f.pending.is_empty())
                .map(|(i, f)| (i, std::mem::take(&mut f.pending)))
                .collect()
        });
        for (i, p) in pending {
            // One statement per (type, kind), in the order first met.
            let mut groups: Vec<((i32, bool), Vec<i64>)> = Vec::new();
            for (id, tid, edge) in p {
                match groups.iter_mut().find(|(k, _)| *k == (tid, edge)) {
                    Some((_, ids)) => ids.push(id),
                    None => groups.push(((tid, edge), vec![id])),
                }
            }
            let mut got: Vec<(i64, Value)> = Vec::new();
            for ((tid, edge), ids) in groups {
                let values = read_back(&ids, tid, edge);
                got.extend(ids.into_iter().zip(values));
            }
            LATER.with(|l| {
                if let Some(f) = l.borrow_mut().get_mut(i) {
                    f.read.extend(got);
                }
            });
        }
    }

    /// Read what is pending and hand back everything read in this
    /// statement's frame.
    fn finish() -> HashMap<i64, Value> {
        Self::read_now();
        LATER.with(|l| l.borrow_mut().last_mut().map(|f| std::mem::take(&mut f.read)).unwrap_or_default())
    }

    /// The binding `b` of a variable whose element was read later: as it
    /// would be had it been read at its CREATE — the element read (or only
    /// its id, where the role cannot see it) with the properties the row's
    /// SET and REMOVE wrote since laid over it, a removed one (null) taken
    /// off.
    fn fill(b: &mut Value, read: &HashMap<i64, Value>) {
        if b.get("_later").is_none() {
            return;
        }
        let Some(id) = b.get("_id").and_then(Value::as_i64) else { return };
        let mut v = match read.get(&id) {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            _ => json!({ "_id": id }),
        };
        if let (Value::Object(m), Value::Object(w)) = (&mut v, &*b) {
            for (k, x) in w {
                if k.starts_with('_') {
                    continue;
                }
                if x.is_null() {
                    m.remove(k);
                } else {
                    m.insert(k.clone(), x.clone());
                }
            }
        }
        *b = v;
    }
}

/// Before the statement changes the schema (`storage::reconcile_props`):
/// read the elements whose read was put off, as they are before it.
pub(crate) fn read_later_now() {
    Later::read_now();
}

/// Elements `ids`, all of type `tid` (`edge`: relationships), as reading
/// each back by its id gives it (`og_node_json` / `og_edge_json`, or the
/// kept statement `node_read::element_value` uses), in one statement;
/// null where the role cannot see one.
fn read_back(ids: &[i64], tid: i32, edge: bool) -> Vec<Value> {
    let stored = if edge {
        compile::stored_types_beside(tid).into_iter().map(|(_, t)| t).find(|t| t.tid() == tid && t.is_edge())
    } else {
        compile::stored_node_types_beside(tid).into_iter().map(|(_, t)| t).find(|t| t.tid() == tid)
    };
    let sql = match &stored {
        Some(t) => format!(
            "SELECT (SELECT {} FROM {} WHERE id = u.id{}) \
               FROM unnest($1::int8[]) WITH ORDINALITY AS u(id, o) ORDER BY u.o",
            compile::stored_node_json(t),
            t.table(),
            compile::stored_visible(t, "u.id")
        ),
        None => {
            let json_fn = if edge { "og_edge_json" } else { "og_node_json" };
            format!("SELECT {json_fn}(u.id) FROM unnest($1::int8[]) WITH ORDINALITY AS u(id, o) ORDER BY u.o")
        }
    };
    Spi::connect(|client| {
        client
            .select(&sql, None, &[ids.to_vec().into()])
            .unwrap_or_else(|e| error!("could not read back the created rows: {e}"))
            .map(|r| r.get::<JsonB>(1).ok().flatten().map(|j| j.0).unwrap_or(Value::Null))
            .collect()
    })
}

/// `og.read_back_created`: on reads every created element back by its id
/// (the behaviour before D48); off or unset, the default, does not where the
/// write itself says what the read would give. Read without SPI: it is asked
/// for every created row.
fn read_back_forced() -> bool {
    let v = unsafe { pg_sys::GetConfigOption(c"og.read_back_created".as_ptr(), true, false) };
    if v.is_null() {
        return false;
    }
    let s = unsafe { std::ffi::CStr::from_ptr(v) }.to_string_lossy().trim().to_ascii_lowercase();
    match s.as_str() {
        "" | "off" | "false" | "0" => false,
        "on" | "true" | "1" => true,
        other => error!("og.read_back_created must be 'on' or 'off', got '{other}'"),
    }
}

/// A MERGE key value as the literal the lookup compares with.
fn lit_of(v: &Value) -> Option<Expr> {
    match v {
        Value::String(s) => Some(Expr::Lit(Lit::Str(s.clone()))),
        Value::Bool(b) => Some(Expr::Lit(Lit::Bool(*b))),
        Value::Number(n) => n
            .as_i64()
            .map(|i| Expr::Lit(Lit::Int(i)))
            .or_else(|| n.as_f64().map(|f| Expr::Lit(Lit::Float(f)))),
        // Null and containers are deliberately not frozen. A null key would
        // match everything with that column unset, and a list or map is not
        // a scalar the pattern compiler can compare against a column.
        _ => None,
    }
}

/// Freeze a MERGE pattern's inline properties into literals, using the bindings
/// the write path already has.
///
/// The lookup below compiles the pattern to SQL and runs it with `params`. But
/// `MERGE (f:F {fid: item.fid})` under an `UNWIND` names `item`, and an UNWIND
/// row lives in `env`, not in the compiled read scope — so `item.fid` resolved
/// to nothing, the key never matched, and MERGE created a row every time. With
/// a unique constraint on that property the second call did not merely duplicate,
/// it failed outright:
///
/// ```text
/// duplicate key value violates unique constraint "uq_1058_function_id"
/// ```
///
/// Evaluating the property expressions here — where `env` is in hand — and
/// handing the compiler plain literals is what makes the key mean the same thing
/// on both sides. Expressions that do not resolve are left alone: they may be
/// parameter references the compiler handles on its own, and replacing those
/// with NULL would turn a working lookup into a broken one.
fn freeze_pattern_props(p: &Pattern, env: &eval::Env, params: &Value) -> Pattern {
    fn freeze(props: &[(String, Expr)], env: &eval::Env, params: &Value) -> Vec<(String, Expr)> {
        props
            .iter()
            .map(|(k, e)| {
                let frozen = match e {
                    // Already a literal — nothing to resolve.
                    Expr::Lit(_) => None,
                    _ => eval::eval(e, env, params).ok().as_ref().and_then(lit_of),
                };
                (k.clone(), frozen.unwrap_or_else(|| e.clone()))
            })
            .collect()
    }
    Pattern {
        path_var: p.path_var.clone(),
        elems: p
            .elems
            .iter()
            .map(|el| match el {
                PatElem::Node(n) => PatElem::Node(NodePat {
                    props: freeze(&n.props, env, params),
                    ..n.clone()
                }),
                PatElem::Rel(r) => PatElem::Rel(RelPat {
                    props: freeze(&r.props, env, params),
                    ..r.clone()
                }),
            })
            .collect(),
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_pattern(
    graph: &str,
    gid: i32,
    p: &Pattern,
    on_create: &[SetOp],
    on_match: &[SetOp],
    env: &mut eval::Env,
    params: &Value,
    written: &mut Written,
    lookups: &mut MergeLookups,
    unread: &[String],
) {
    // Try to find it first, with the pattern's inline properties as the key.
    // The key has to be resolved against `env` before compiling — see
    // `freeze_pattern_props`.
    // A variable bound to null (an OPTIONAL MATCH that found nothing, D32)
    // would match any node below and be created afresh otherwise.
    for el in &p.elems {
        let var = match el {
            PatElem::Node(n) => n.var.as_deref(),
            PatElem::Rel(r) => r.var.as_deref(),
        };
        if let Some(v) = var {
            if matches!(env.get(v), Some(Value::Null)) {
                error!("cannot MERGE with '{v}': it is null (an OPTIONAL MATCH found nothing)");
            }
        }
    }
    let frozen = freeze_pattern_props(p, env, params);
    let found = match merge_find(graph, gid, p, &frozen, env, params, lookups) {
        Some(found) => found,
        None => merge_find_frozen(graph, &frozen, env, params),
    };
    if let Some(m) = found {
        for (k, v) in m {
            env.insert(k, v);
        }
        apply_set(on_match, env, params, written);
        return;
    }
    create_pattern(graph, gid, &frozen, env, params, unread, &[]);
    apply_set(on_create, env, params, written);
}

/// The lookup of a MERGE as it was compiled for every row: the key values
/// frozen into literals, the bound variables pinned to their ids.
fn merge_find_frozen(graph: &str, p: &Pattern, env: &eval::Env, params: &Value) -> Option<Map<String, Value>> {
    let mut c = compile::Compiler::new(graph);
    c.compile_pattern(p, false).ok()?;
    let vars = c.bound_vars();
    // Variables an earlier clause already bound are fixed points, not free
    // ones to match again: `MERGE (a)-[:DIRECTED]->(m)` must look for an
    // edge between *these* two nodes. Without pinning, the pattern matches
    // any DIRECTED edge in the graph and MERGE never creates a second one.
    for v in &vars {
        let Some(id) = env.get(v).and_then(|e| e.get("_id")).and_then(Value::as_i64) else {
            continue;
        };
        match c.binding(v) {
            Some(compile::Bind::Node { alias, .. }) | Some(compile::Bind::Rel { alias: Some(alias), .. }) => {
                let w = format!("{alias}.id = {id}");
                c.push_where(w);
            }
            _ => {}
        }
    }
    let proj = merge_projection(&vars)?;
    let compiled = c.build_select_pub(&proj).ok()?;
    match exec_json(&compiled.sql, params).into_iter().next() {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// `RETURN v AS v, … LIMIT 1` over the lookup's variables; None without any.
fn merge_projection(vars: &[String]) -> Option<Projection> {
    if vars.is_empty() {
        return None;
    }
    Some(Projection {
        items: vars.iter().map(|v| ReturnItem { expr: Expr::Var(v.clone()), alias: Some(v.clone()), text: None }).collect(),
        limit: Some(Expr::Lit(Lit::Int(1))),
        ..Default::default()
    })
}

/// The MERGE lookups of one statement (D47), by (pattern, kinds of its key
/// values, variables pinned to ids, schema version): the SQL and whether it
/// may be run through a kept plan.
///
/// A row-by-row MERGE compiled its lookup for every row (0.44 ms) with the
/// key values and the bound ids written into the SQL as literals, so
/// PostgreSQL parsed and planned a new statement every row as well — 2.35 ms
/// a row for 2,000 `MERGE (a)-[:W]->(b)`. Now each value is a parameter
/// (`Compiler::merge_slot` says where that compares exactly as the literal
/// did; elsewhere the literal stays and the SQL is used for that row only),
/// the SQL is compiled once and run through a kept plan.
///
/// The schema version is part of the key, so a label or property column a
/// row creates (write-time promotion, D27) is seen by the next row's lookup
/// as it was when every row compiled afresh. SQL compiled while another
/// session's schema change is in flight is not kept (as `compile_cached`).
/// The map lives for one statement.
#[derive(Default)]
struct MergeLookups {
    sql: HashMap<(usize, String, Vec<String>, i64), std::rc::Rc<String>>,
}

/// The name of key slot `i` in the lookup's parameters; no Cypher parameter
/// can be spelt so without backquotes.
fn merge_slot_name(i: usize) -> String {
    format!("og:mk{i}")
}

/// Find the MERGE pattern `p` for this row through the statement's compiled
/// lookup: `Some(found)`, or None when the lookup cannot be formed with
/// parameters (the caller compiles it with literals, as before). `frozen` is
/// `p` after `freeze_pattern_props`: the key values this row looks for (and
/// creates with).
fn merge_find(
    graph: &str,
    gid: i32,
    p: &Pattern,
    frozen: &Pattern,
    env: &eval::Env,
    params: &Value,
    lookups: &mut MergeLookups,
) -> Option<Option<Map<String, Value>>> {
    // Each key value written as an expression that froze to a literal is put
    // in a parameter slot; what did not freeze stays as written.
    let mut kinds = String::new();
    let mut slots: Vec<(String, Expr)> = Vec::new();
    let mut args = Map::new();
    let mut slot = |props: &[(String, Expr)], frozen: &[(String, Expr)]| -> Vec<(String, Expr)> {
        props
            .iter()
            .zip(frozen)
            .map(|((k, e), (_, f))| {
                let v = match (e, f) {
                    (Expr::Lit(_), _) => return (k.clone(), e.clone()),
                    (_, Expr::Lit(Lit::Int(i))) => json!(i),
                    (_, Expr::Lit(Lit::Float(x))) => json!(x),
                    (_, Expr::Lit(Lit::Str(x))) => json!(x),
                    (_, Expr::Lit(Lit::Bool(b))) => json!(b),
                    _ => {
                        kinds.push('x');
                        return (k.clone(), e.clone());
                    }
                };
                kinds.push(match f {
                    Expr::Lit(Lit::Int(_)) => 'i',
                    Expr::Lit(Lit::Float(_)) => 'f',
                    Expr::Lit(Lit::Str(_)) => 's',
                    _ => 'b',
                });
                let name = merge_slot_name(slots.len());
                args.insert(name.clone(), v);
                slots.push((name.clone(), f.clone()));
                (k.clone(), Expr::Param(name))
            })
            .collect()
    };
    let slotted = Pattern {
        path_var: p.path_var.clone(),
        elems: p
            .elems
            .iter()
            .zip(&frozen.elems)
            .map(|(el, fr)| match (el, fr) {
                (PatElem::Node(n), PatElem::Node(f)) => PatElem::Node(NodePat { props: slot(&n.props, &f.props), ..n.clone() }),
                (PatElem::Rel(r), PatElem::Rel(f)) => PatElem::Rel(RelPat { props: slot(&r.props, &f.props), ..r.clone() }),
                _ => el.clone(),
            })
            .collect(),
    };
    // The pattern's variables an earlier clause bound, pinned to their ids.
    let mut pinned: Vec<String> = Vec::new();
    for el in &p.elems {
        let var = match el {
            PatElem::Node(n) => n.var.as_deref(),
            PatElem::Rel(r) => r.var.as_deref(),
        };
        if let Some(v) = var {
            if let Some(id) = env.get(v).and_then(|e| e.get("_id")).and_then(Value::as_i64) {
                if !pinned.iter().any(|x| x == v) {
                    pinned.push(v.to_string());
                    args.insert(format!("og:id:{v}"), json!(id));
                }
            }
        }
    }
    pinned.sort();
    // A parameter of the query the pattern still names is passed along.
    let named = format!("{slotted:?}");
    if named.matches("Param(").count() > named.matches("Param(\"og:mk").count() {
        if let Value::Object(m) = params {
            for (k, v) in m {
                args.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }
    let epoch = schema_epoch();
    let key = (p as *const Pattern as usize, kinds, pinned, epoch);
    let (sql, kept) = match lookups.sql.get(&key) {
        Some(sql) => (sql.clone(), true),
        None => {
            let mut c = compile::Compiler::new(graph);
            c.set_epoch(epoch);
            c.merge_slots = slots.iter().cloned().collect();
            c.compile_pattern(&slotted, false).ok()?;
            let vars = c.bound_vars();
            for v in &key.2 {
                match c.binding(v) {
                    Some(compile::Bind::Node { alias, .. }) | Some(compile::Bind::Rel { alias: Some(alias), .. }) => {
                        let w = format!("{alias}.id = ({} ->> {})::int8", compile::PARAM, crate::spiu::lit(&format!("og:id:{v}")));
                        c.push_where(w);
                    }
                    _ => {}
                }
            }
            let proj = merge_projection(&vars)?;
            let compiled = c.build_select_pub(&proj).ok()?;
            // Every slot is compiled once, at a property filter; anything
            // else is a shape this was not written for.
            let (as_param, as_lit) = c.merge_slot_uses;
            if as_param + as_lit != slots.len() {
                return None;
            }
            let sql = std::rc::Rc::new(compiled.sql);
            let keep = as_lit == 0
                && (crate::catalog::schema_lock::graph_lock_held_by_me(gid)
                    || !crate::catalog::schema_lock::schema_change_in_flight(gid));
            if keep {
                lookups.sql.insert(key, sql.clone());
            }
            (sql, keep)
        }
    };
    let rows = if kept { exec_json_kept(&sql, Value::Object(args)) } else { exec_json_owned(&sql, Value::Object(args)) };
    Some(match rows.into_iter().next() {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    })
}

/// [`exec_json_owned`] through a kept plan (`spiu::with_kept`): for SQL run
/// many times in a statement with different parameters.
fn exec_json_kept(sql: &str, params: Value) -> Vec<Value> {
    let fresh = unsafe { pg_sys::GetCurrentTransactionIdIfAny() } == pg_sys::InvalidTransactionId;
    if fresh {
        unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
    }
    let rows = crate::spiu::with_kept(sql, &[value_fn::CypherJson(params).into()], false, |t| {
        Ok(t.filter_map(|r| r.get::<JsonB>(1).ok().flatten().map(|j| j.0)).collect::<Vec<Value>>())
    })
    .unwrap_or_else(|e| error!("cypher execution failed: {e}\n--- compiled SQL ---\n{sql}"));
    if fresh {
        unsafe { pg_sys::PopActiveSnapshot() };
    }
    rows
}

/// Recognise `REMOVE n:Old SET n:New` and carry it out as a rename.
///
/// A node's type is encoded in its identifier here, so a node cannot change
/// type without changing identity — and changing identity would invalidate
/// every adjacency entry pointing at it. Renaming the *type* achieves what this
/// query means, for every instance at once, in constant time and with all
/// identifiers intact.
///
/// The narrow shape is deliberate: it applies only when the removed label is a
/// real type and the added one is free. Anything else is a genuine retype and is
/// refused by `apply_set` with that said plainly.
fn rename_label(gid: i32, clauses: &[&Clause]) -> Option<(String, String)> {
    let mut removed: Option<(&str, &str)> = None; // (var, label)
    let mut added: Option<(&str, &str)> = None;

    for clause in clauses {
        let (items, is_remove) = match clause {
            Clause::Remove(items) => (items, true),
            Clause::Set(items) => (items, false),
            _ => continue,
        };
        for item in items {
            if let SetOp::Label { var, labels } = item {
                if labels.len() != 1 {
                    return None;
                }
                let slot = if is_remove { &mut removed } else { &mut added };
                if slot.is_some() {
                    return None;
                }
                *slot = Some((var.as_str(), labels[0].as_str()));
            }
        }
    }

    let (Some((rv, old)), Some((av, new))) = (removed, added) else { return None };
    if rv != av {
        return None;
    }
    let renamed = Some((old.to_string(), new.to_string()));
    let Some(old_id) = crate::catalog::types::try_type_id(gid, old) else {
        // Already renamed — a repeat of the same statement, which must not fail.
        return renamed.filter(|_| crate::catalog::types::try_type_id(gid, new).is_some());
    };
    if crate::catalog::types::try_type_id(gid, new).is_some() {
        // Both exist: this is a move between types, not a rename.
        return None;
    }

    // A schema change: the catalog lock (taken before the read part, since
    // `write_may_grow_schema` sees the new label), then the alias views it
    // replaces (D37). The union views are named by type id and do not change.
    crate::catalog::labeling::lock_graph_catalog(gid);
    crate::catalog::schema_lock::lock_all_or_nothing(&[
        crate::catalog::schema_lock::Need::Relation(crate::catalog::types::alias_view_name(old)),
        crate::catalog::schema_lock::Need::Relation(crate::catalog::types::alias_view_name(new)),
    ]);
    Spi::run_with_args(
        "UPDATE og_catalog.type SET name = $2 WHERE type_id = $1",
        &[old_id.into(), new.into()],
    )
    .unwrap_or_else(|e| error!("failed to rename label '{old}' to '{new}': {e}"));
    // The human-readable view is named after the type, so it moves with it.
    crate::catalog::types::drop_alias_view(old);
    if let Some(table) = crate::catalog::types::storage_table(old_id) {
        crate::catalog::types::ensure_alias_view(old_id, new, &table);
    }
    // Named indexes point at the label by name. Leaving them behind would keep
    // the name resolvable while what it names no longer exists.
    Spi::run_with_args(
        "UPDATE og_catalog.compat_index SET type_name = $3
          WHERE graph_id = $1 AND type_name = $2",
        &[gid.into(), old.into(), new.into()],
    )
    .unwrap_or_else(|e| error!("failed to move indexes from '{old}' to '{new}': {e}"));
    crate::catalog::labeling::record_schema_version(gid, &format!("rename {old} -> {new}"));
    renamed
}

/// The property writes of one `SET` / `REMOVE` clause, one entry per entity.
///
/// Each item used to be its own UPDATE. On a bitemporal type every UPDATE
/// fires the history trigger, and the trigger stamps rows with the
/// transaction's `now()` — so the second UPDATE of a statement closed a row
/// with `__sys_from = __sys_to`, which no as-of query can ever see. `SET n.a = 1,
/// n.b = 2` cost one history row and one heap version per property.
///
/// Only the *writes* are collected. Values are still evaluated item by item
/// against `env`, which is updated as before, so a later item sees exactly what
/// it saw when every item wrote immediately: `eval` reads the bound row, never
/// the table, so an UPDATE that has not happened yet is invisible to it either
/// way.
///
/// A key that is already pending for the same entity flushes that entity
/// first instead of overwriting it in the map. Merging would leave the final
/// value the same, but two things would change: `properties-set` counts every
/// assignment (Neo4j's rule, see `crate::stats`), and write-time promotion
/// infers the column type from the value it sees — `SET n.x = 1.5, n.x = 2`
/// declares `float8` today and would declare `int8` if only the last value
/// reached it. Assigning one property twice in a clause is rare enough that
/// the extra UPDATE is the cheaper price.
#[derive(Default)]
struct PendingWrites {
    /// `(id, is_edge, props)` in order of first appearance. A clause names a
    /// handful of entities at most, so a linear scan beats a map here.
    entries: Vec<(i64, bool, Map<String, Value>)>,
}

impl PendingWrites {
    /// Queue `props` for an entity. An empty map still registers the entity,
    /// so the write — and the checks it runs (virtual type, privileges) —
    /// happens at flush just as it did when `SET n = {}` wrote immediately.
    fn add(&mut self, id: i64, is_edge: bool, props: Map<String, Value>) {
        let idx = match self.entries.iter().position(|(eid, _, _)| *eid == id) {
            Some(i) => i,
            None => {
                self.entries.push((id, is_edge, Map::new()));
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[idx];
        if props.keys().any(|k| entry.2.contains_key(k)) {
            write_props(entry.0, entry.1, Value::Object(std::mem::take(&mut entry.2)));
        }
        entry.2.extend(props);
    }

    /// One UPDATE per entity. Must run before the next clause: `MERGE`,
    /// `DELETE` and the read inside `MERGE` look at the tables, not at `env`.
    fn flush(self) {
        for (id, is_edge, props) in self.entries {
            write_props(id, is_edge, Value::Object(props));
        }
    }
}

/// Entities this statement has written, by id: the value a variable bound to
/// one of them must have from then on (D36). See `catch_up`.
type Written = HashMap<i64, Value>;

/// Rebind every variable of `env` that names an entity written since the row
/// was read.
fn catch_up(env: &mut eval::Env, written: &Written) {
    for v in env.values_mut() {
        if let Some(w) = v.get("_id").and_then(Value::as_i64).and_then(|id| written.get(&id)) {
            *v = w.clone();
        }
    }
}

/// Apply a property change to entity `id` as the statement sees it: in every
/// variable of the row bound to it, and in `written` for the rows after this
/// one. A null value removes the key, as a later read would show it.
fn see_write(
    env: &mut eval::Env,
    written: &mut Written,
    id: i64,
    replace: bool,
    props: &Map<String, Value>,
) {
    let mut last = None;
    for v in env.values_mut() {
        if v.get("_id").and_then(Value::as_i64) != Some(id) {
            continue;
        }
        if let Value::Object(e) = v {
            if replace {
                e.retain(|k, _| k.starts_with('_'));
            }
            // An element read later keeps a removal as null, to take the
            // property off what is read (`Later::fill`).
            let later = e.contains_key("_later");
            for (k, x) in props {
                if x.is_null() && !later {
                    e.remove(k);
                } else {
                    e.insert(k.clone(), x.clone());
                }
            }
            last = Some(v.clone());
        }
    }
    if let Some(v) = last {
        written.insert(id, v);
    }
}

fn apply_set(items: &[SetOp], env: &mut eval::Env, params: &Value, written: &mut Written) {
    let mut pending = PendingWrites::default();
    for item in items {
        match item {
            SetOp::Prop { var, prop, value } => {
                let Some(entity) = env.get(var).cloned() else {
                    error!("SET refers to unbound variable '{var}'");
                };
                let Some(id) = entity.get("_id").and_then(|x| x.as_i64()) else { continue };
                let v = ev(value, env, params);
                let mut m = Map::new();
                m.insert(prop.clone(), v);
                see_write(env, written, id, false, &m);
                pending.add(id, entity.get("_src").is_some(), m);
            }
            SetOp::Map { var, value, merge } => {
                let Some(entity) = env.get(var).cloned() else {
                    error!("SET refers to unbound variable '{var}'");
                };
                let Some(id) = entity.get("_id").and_then(|x| x.as_i64()) else { continue };
                let v = ev(value, env, params);
                // A value that is not a map (`SET n += null`) carries no keys;
                // a node or relationship (`SET n = m`) carries its properties.
                let mut m: Map<String, Value> = match v {
                    Value::Object(m) => m.into_iter().filter(|(k, _)| !k.starts_with('_')).collect(),
                    _ => Map::new(),
                };
                // `SET a = {..}` replaces: every property of the entity the
                // map does not name is cleared (D36). The storage layer only
                // ever merges — `=` used to behave as `+=` — so the clearing
                // is written as nulls. The entity's bound value holds every
                // stored property and every one queued earlier in this
                // clause, so both are cleared.
                if !*merge {
                    if let Some(Value::Object(e)) = env.get(var) {
                        for k in e.keys() {
                            if !k.starts_with('_') && !m.contains_key(k) {
                                m.insert(k.clone(), Value::Null);
                            }
                        }
                    }
                }
                // The write is visible to the rest of the statement: a later
                // item, a later clause, `RETURN n.x` (D36).
                see_write(env, written, id, !*merge, &m);
                pending.add(id, entity.get("_src").is_some(), m);
            }
            SetOp::Label { var, labels } => {
                // Adding a label the node already carries — its own type or one
                // above it — is what `SET n:Label` usually means in code that
                // re-tags on every write. That is a no-op here, not an error.
                let Some(entity) = env.get(var).cloned() else {
                    error!("SET/REMOVE refers to unbound variable '{var}'");
                };
                let Some(id) = entity.get("_id").and_then(|x| x.as_i64()) else { continue };

                for l in labels {
                    // The node's type is the label's type of its graph, or a
                    // subtype of it: the `n:Label` answer, kept per (type,
                    // label) for the statement (D44: three catalog queries
                    // per row).
                    let already = eval::has_labels(id, std::slice::from_ref(l)).unwrap_or_else(|e| error!("{e}"));
                    if already {
                        continue;
                    }
                    if let Some(msg) = add_label_refusal(id, l) {
                        error!("{msg}");
                    }
                    error!(
                        "cannot add label '{l}' to this node: a node's type is part of its \
                         identifier here, so it cannot gain one after creation. To rename a \
                         class, write `REMOVE n:Old SET n:New` — that is applied to the type. \
                         To move a node between types, create it under the target type."
                    );
                }
            }
        }
    }
    pending.flush();
}

/// Why `SET n:L` is refused when `L` exists on another chain than the node's
/// type and one type is under both (D48): the node would have to become that
/// type, and a node's type is part of its identifier — its id, and every
/// relationship and reference holding it, would change. `None` when this is
/// not the case (the general refusal applies). Only on the error path.
fn add_label_refusal(id: i64, label: &str) -> Option<String> {
    let own = crate::id::id_type(id);
    let lt = crate::spiu::one::<i32>(
        "SELECT t.type_id FROM og_catalog.type t JOIN og_catalog.type o ON o.graph_id = t.graph_id
          WHERE o.type_id = $1 AND t.name = $2",
        &[own.into(), label.into()],
    )
    .ok()
    .flatten()?;
    let own_name = crate::storage::type_name_of(own);
    let tops = crate::catalog::types::common_subtype_tops(&[own, lt]);
    let names: Vec<String> = tops.iter().map(|t| crate::storage::type_name_of(*t)).collect();
    let (target, create) = match names.as_slice() {
        // Labels no node can carry together: the general refusal says it.
        [] => return None,
        [t] => (
            format!("a node with both labels is a '{t}', the one type under '{own_name}' and '{label}'"),
            format!("(:{own_name}:{label})"),
        ),
        _ => (
            format!("nodes with both labels are of the types {}", names.join(", ")),
            format!("(:{})", names[0]),
        ),
    };
    Some(format!(
        "cannot add label '{label}' to this node of type '{own_name}': {target}, and a node's type \
         is part of its identifier here, so it cannot change after creation. To give a node both \
         labels, create it with them, e.g. {create}. To rename a class, write \
         `REMOVE n:Old SET n:New` — that is applied to the type."
    ))
}

fn write_props(id: i64, is_edge: bool, props: Value) {
    if is_edge {
        crate::storage::set_edge_props_inner(id, props);
    } else {
        crate::storage::set_node_props_inner(id, props);
    }
}

fn props_json(props: &[(String, Expr)], env: &eval::Env, params: &Value) -> Value {
    let mut m = Map::new();
    for (k, v) in props {
        m.insert(k.clone(), ev(v, env, params));
    }
    Value::Object(m)
}

/// `og_node_json(id)` of a node just created as type `tid`, from the kept
/// statement for that type (D45: the PL/pgSQL one per row).
fn node_json(id: i64, tid: i32) -> Value {
    node_read::element_value(id, tid, false).unwrap_or(json!({ "_id": id }))
}

fn edge_json(id: i64) -> Value {
    node_read::element_value(id, crate::id::id_type(id), true).unwrap_or(json!({ "_id": id }))
}

// --------------------------------------------------------------------------
// Diagnostics
// --------------------------------------------------------------------------

/// `EXPLAIN` for a Cypher query — spec 003 FR-017.
#[pg_extern]
fn og_cypher_explain(graph: &str, query: &str, analyze: default!(bool, false)) -> JsonB {
    let (sql, cols) = match compile_cached(graph, query) {
        Ok(v) => v,
        Err(e) => error!("{e}"),
    };
    let opts = if analyze { "ANALYZE, BUFFERS, FORMAT JSON" } else { "FORMAT JSON" };
    // EXPLAIN's JSON format is `json`, not `jsonb` — read as jsonb it fails,
    // and the `.ok()` below turned that into a plan of null.
    let plan = crate::spiu::one_mut::<pgrx::Json>(
        &format!("EXPLAIN ({opts}) {sql}"),
        &[JsonB(json!({})).into()],
    )
    .ok()
    .flatten()
    .map(|j| j.0)
    .unwrap_or(Value::Null);
    JsonB(json!({
        "columns": cols,
        "sql": sql,
        "plan": plan,
    }))
}

/// Parse only — used by the portal and by agents to validate before executing.
#[pg_extern(immutable, parallel_safe)]
fn og_cypher_check(query: &str) -> JsonB {
    if crate::fabric::sqlish::is_statement(query) {
        return JsonB(json!({
            "ok": true,
            "clauses": 1,
            "write": crate::fabric::sqlish::is_write(query),
            "fabric": true,
        }));
    }
    match parser::parse(query) {
        Ok(q) => JsonB(json!({
            "ok": true,
            "clauses": q.clauses.len(),
            "write": is_write(&q),
        })),
        Err(e) => JsonB(json!({ "ok": false, "error": e })),
    }
}

/// The result column names, in `RETURN` order.
///
/// `og_cypher()` returns jsonb objects, and jsonb sorts its keys — so the row
/// itself cannot tell you the order the query asked for. The Bolt gateway
/// (spec 011) has to announce `fields` before the first record, so it asks the
/// parser instead of guessing. Parse only; no database access.
#[pg_extern(immutable, parallel_safe)]
fn og_cypher_columns(query: &str) -> Vec<String> {
    if crate::fabric::sqlish::is_statement(query) {
        return crate::fabric::sqlish::columns(query);
    }
    let q = match parser::parse(query) {
        Ok(q) => q,
        Err(e) => error!("{e}"),
    };
    let Some(Clause::Return(proj)) =
        q.clauses.iter().rev().find(|c| matches!(c, Clause::Return(_)))
    else {
        return Vec::new();
    };
    // `RETURN *` expands to the variables the patterns bound, which the parser
    // alone cannot know. Report nothing rather than a wrong order; the caller
    // falls back to the keys of the first row.
    if proj.items.iter().any(|it| matches!(it.expr, Expr::Star)) {
        return Vec::new();
    }
    proj.items
        .iter()
        .map(|it| it.name())
        .collect()
}

/// Compile without executing — used by the diagnostics surface (spec 008).
pub fn compile_for_diagnostics(graph: &str, query: &str) -> Result<String, String> {
    compile_cached(graph, query).map(|(sql, _)| sql)
}

/// Walk a MATCH pattern element by element, counting rows after each addition.
/// The first zero is where the match died (spec 008 FR-010).
pub fn diagnose_pattern(graph: &str, q: &Query) -> Vec<Value> {
    let mut steps = Vec::new();
    let Some(Clause::Match { patterns, where_, .. }) =
        q.clauses.iter().find(|c| matches!(c, Clause::Match { .. }))
    else {
        return steps;
    };

    for pattern in patterns {
        let mut upto = Vec::new();
        for elem in &pattern.elems {
            upto.push(elem.clone());
            // A pattern must end on a node to be well formed.
            if matches!(elem, PatElem::Rel(_)) {
                continue;
            }
            let partial = Pattern { path_var: None, elems: upto.clone() };
            let mut c = compile::Compiler::new(graph);
            if c.compile_pattern(&partial, false).is_err() {
                continue;
            }
            let proj = Projection {
                items: vec![ReturnItem {
                    expr: Expr::Func { name: "count".into(), args: vec![Expr::Star], distinct: false },
                    alias: Some("n".into()),
                    text: None,
                }],
                ..Default::default()
            };
            let Ok(compiled) = c.build_select_pub(&proj) else { continue };
            let n = exec_json(&compiled.sql, &json!({}))
                .first()
                .and_then(|v| v.get("n").and_then(|x| x.as_i64()))
                .unwrap_or(-1);
            steps.push(json!({
                "elements": upto.len(),
                "description": describe(&upto),
                "rows": n,
            }));
            if n == 0 {
                steps.push(json!({
                    "verdict": "this is where the match became empty",
                    "hint": "check the label spelling, the relationship type, and the direction \
                             of the arrow at this step",
                }));
                return steps;
            }
        }
    }

    if where_.is_some() {
        steps.push(json!({
            "verdict": "the pattern matched; the WHERE clause removed every row",
            "hint": "relax the predicate or check property names with og_schema()",
        }));
    }
    steps
}

fn describe(elems: &[PatElem]) -> String {
    elems
        .iter()
        .map(|e| match e {
            PatElem::Node(n) => {
                let l = if n.labels.is_empty() { String::new() } else { format!(":{}", n.labels.join(":")) };
                format!("({}{})", n.var.clone().unwrap_or_default(), l)
            }
            PatElem::Rel(r) => {
                let t = if r.types.is_empty() { String::new() } else { format!(":{}", r.types.join("|")) };
                match r.dir {
                    Dir::Out => format!("-[{t}]->"),
                    Dir::In => format!("<-[{t}]-"),
                    Dir::Both => format!("-[{t}]-"),
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expr(s: &str) -> Expr {
        match parser::parse(&format!("RETURN {s} AS x")).unwrap().clauses.remove(0) {
            Clause::Return(p) => p.items[0].expr.clone(),
            _ => unreachable!(),
        }
    }

    /// D48: the functions a binding without the element's properties
    /// answers as well do not count as reading it.
    #[test]
    fn identity_functions_do_not_read() {
        for s in ["id(w)", "elementId(w)", "ID(w)", "labels(w)", "[id(w), elementId(w)]", "id(w) + 1", "toString(id(w))", "x"] {
            assert!(!reads_beyond_identity(&expr(s), "w", false), "{s}");
        }
        assert!(!reads_beyond_identity(&expr("type(w)"), "w", true));
        for s in ["w", "w.k", "type(w)", "properties(w)", "keys(w)", "id(w) + w.k", "w {.k}", "[x IN [w] | id(x)]", "id(ww) + w.k"] {
            assert!(reads_beyond_identity(&expr(s), "w", false), "{s}");
        }
        assert!(reads_beyond_identity(&expr("startNode(w)"), "w", true));
        assert!(!reads_beyond_identity(&expr("id(ww)"), "w", false));
    }
}
