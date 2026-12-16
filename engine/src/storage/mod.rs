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
// Property payloads as Cypher writes JSON: a float of 1e16 or more keeps its
// fraction, or jsonb stores it as an integer (D45).
use crate::cypher::value_fn::CypherJson;
use pgrx::JsonB;
use pgrx::PgSqlErrorCode;
use serde_json::Value;

/// Allocate the next local id inside a type's 36-bit space and compose the
/// full identifier.
pub fn alloc_id(type_id: i32) -> i64 {
    if let Some(first) = alloc_kept(type_id, 1) {
        return id::make_id(0, type_id, first);
    }
    let local = crate::spiu::one_mut_kept::<i64>(
        "INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES ($1, 2)
         ON CONFLICT (type_id) DO UPDATE SET next_id = og_id_alloc.next_id + 1
         RETURNING next_id - 1",
        &[type_id.into()],
    )
    .expect("id allocation failed")
    .unwrap();
    keep_alloc(type_id, local + 1);
    id::make_id(0, type_id, local)
}

thread_local! {
    /// Per type: (next local id to hand out, the `next_id` og_id_alloc
    /// holds). See [`alloc_kept`].
    static ID_RUNS: std::cell::RefCell<std::collections::HashMap<i32, (i64, i64)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// The transaction the counters in ID_RUNS belong to.
    static ID_RUNS_XACT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Ids handed out from memory inside a write statement (D45).
///
/// The first allocation for a type in a statement goes to `og_id_alloc` as
/// always and leaves its row locked by this transaction until it ends: no other
/// session can allocate for the type before then. So the ids after it are the
/// ones the next calls would get, in the same order and without gaps, and the
/// counter is written back once — when the statement ends (`statement_scope`)
/// or before anything else here asks `og_id_alloc`. One UPDATE of the same row
/// per id made a chain of row versions that every later allocation of the
/// statement walked: 20,000 edges created row by row spent most of their time
/// there, growing with the square of the rows. If the statement fails, the
/// unwritten counter is dropped along with the rows that used its ids — the
/// failure rolls back to before the first allocation, which happened inside
/// the same statement.
fn alloc_kept(type_id: i32, n: i64) -> Option<i64> {
    if !scoped() {
        return None;
    }
    ID_RUNS.with(|r| {
        let mut r = r.borrow_mut();
        let run = r.get_mut(&type_id)?;
        let first = run.0;
        run.0 += n;
        Some(first)
    })
}

/// After an allocation through `og_id_alloc` that left `next_id` there:
/// the ids after it can come from memory.
fn keep_alloc(type_id: i32, next: i64) {
    if scoped() {
        ID_RUNS_XACT.with(|x| x.set(unsafe { pg_sys::GetCurrentTransactionId() }.into_inner()));
        ID_RUNS.with(|r| r.borrow_mut().insert(type_id, (next, next)));
    }
}

/// Write the kept counters back to `og_id_alloc` and forget them.
///
/// Only counters of the running transaction are written: they are what its
/// rows used. Counters left from a transaction that ended without the
/// statement's end being seen are forgotten (that transaction's rows are gone
/// with it, or committed with the counter already written). `GREATEST` keeps
/// the counter from ever moving back.
fn flush_ids() {
    let runs: Vec<(i32, (i64, i64))> = ID_RUNS.with(|r| r.borrow_mut().drain().collect());
    if runs.is_empty() {
        return;
    }
    let mine = ID_RUNS_XACT.with(|x| x.get()) == unsafe { pg_sys::GetCurrentTransactionIdIfAny() }.into_inner();
    if !mine {
        return;
    }
    for (tid, (next, stored)) in runs {
        if next != stored {
            crate::spiu::run_kept(
                "UPDATE og_data.og_id_alloc SET next_id = GREATEST(next_id, $2) WHERE type_id = $1",
                &[tid.into(), next.into()],
            )
            .expect("id allocation write-back failed");
        }
    }
}

/// Take the insert lock on a type table before allocating ids for it (D27).
///
/// Id allocation holds a row lock on the type's `og_id_alloc` row until commit,
/// and the insert that follows needs `ROW EXCLUSIVE` on the table. A write
/// that grows the type's schema holds `ACCESS EXCLUSIVE` on the table first and
/// allocates afterwards — the opposite order — so a plain write that had just
/// allocated waited for the table while the grower waited for the row:
/// "deadlock detected". Taking the table lock first puts every writer in the
/// same order. The insert would take the same lock a moment later anyway.
pub fn lock_table_for_insert(table: &str) {
    let (schema, rel) = table.split_once('.').unwrap_or(("og_data", table));
    let schema = std::ffi::CString::new(schema).expect("table name");
    let rel = std::ffi::CString::new(rel).expect("table name");
    unsafe {
        let rv = pgrx::pg_sys::makeRangeVar(schema.as_ptr() as *mut _, rel.as_ptr() as *mut _, -1);
        pgrx::pg_sys::RangeVarGetRelidExtended(
            rv,
            pgrx::pg_sys::RowExclusiveLock as pgrx::pg_sys::LOCKMODE,
            0,
            None,
            std::ptr::null_mut(),
        );
    }
}

/// Allocate `n` consecutive local ids in one statement (a bulk write, D18).
/// The same ids `n` calls of `alloc_id` would hand out, in the same order.
pub fn alloc_ids(type_id: i32, n: usize) -> Vec<i64> {
    if n == 0 {
        return Vec::new();
    }
    let n = n as i64;
    let first = match alloc_kept(type_id, n) {
        Some(first) => first,
        None => {
            let first = crate::spiu::one_mut::<i64>(
                "INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES ($1, 1 + $2)
                 ON CONFLICT (type_id) DO UPDATE SET next_id = og_id_alloc.next_id + $2
                 RETURNING next_id - $2",
                &[type_id.into(), n.into()],
            )
            .expect("id allocation failed")
            .unwrap();
            keep_alloc(type_id, first + n);
            first
        }
    };
    (0..n).map(|k| id::make_id(0, type_id, first + k)).collect()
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

/// Column types this module is allowed to widen under `og.type_mismatch =
/// 'text'`. Exactly the ones it can create by inference — anything else was
/// declared deliberately.
const WIDENABLE: &[&str] = &["bool", "int8", "float8"];

/// Column types whose values have a JSON kind of their own. A value of another
/// kind is a type mismatch (D12). Every other column type — `timestamptz`,
/// `date`, `uuid`, `vector(N)`, `text[]`, `jsonb` … — is written from whatever
/// the payload holds and cast by PostgreSQL, as before: a date arrives as a
/// string, and that is not a disagreement.
const KIND_TYPED: &[&str] = &["bool", "int2", "int4", "int8", "float4", "float8", "numeric", "text"];

/// Can a column of `declared` hold a value that wants `wanted`?
fn type_accepts(declared: &str, wanted: &str) -> bool {
    if declared == wanted || !KIND_TYPED.contains(&declared) {
        return true;
    }
    match wanted {
        // An integer fits every number column (PostgreSQL still range-checks
        // `int2`/`int4`); a float fits the columns that keep fractions.
        "int8" => matches!(declared, "int2" | "int4" | "float4" | "float8" | "numeric"),
        "float8" => matches!(declared, "float4" | "numeric"),
        _ => false,
    }
}

/// What a type disagreement does: `og.type_mismatch`.
///
/// `error` (the default) refuses the write. `text` is the behaviour before D12
/// — a column created by inference is widened to `text` for good — kept only
/// while ingestion code that relied on it is audited. It is transitional.
#[derive(Clone, Copy, PartialEq)]
enum MismatchMode {
    Error,
    Text,
}

fn mismatch_mode() -> MismatchMode {
    let v = crate::spiu::one::<String>("SELECT current_setting('og.type_mismatch', true)", &[])
        .ok()
        .flatten()
        .unwrap_or_default();
    match v.trim().to_ascii_lowercase().as_str() {
        "" | "error" => MismatchMode::Error,
        "text" => MismatchMode::Text,
        other => error!("og.type_mismatch must be 'error' or 'text', got '{other}'"),
    }
}

/// Is `og_catalog.property.inferred` present? A database whose `.so` is newer
/// than its catalog has no such column until it is migrated.
pub fn has_inferred_flag() -> bool {
    crate::spiu::one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute
                         WHERE attrelid = 'og_catalog.property'::regclass
                           AND attname = 'inferred' AND NOT attisdropped)",
        &[],
    )
    .ok()
    .flatten()
    .unwrap_or(false)
}

/// Record that `key` on `type_id` and its subtypes was declared by inference.
pub fn mark_inferred(type_id: i32, key: &str) {
    if !has_inferred_flag() {
        return;
    }
    Spi::run_with_args(
        "UPDATE og_catalog.property SET inferred = true WHERE type_id = ANY($1) AND name = $2",
        &[labeling::og_subtypes(type_id).into(), key.into()],
    )
    .unwrap_or_else(|e| error!("could not mark '{key}' as inferred: {e}"));
}

/// `true`: the column was created by inference (first write, or a Neo4j
/// `CREATE INDEX`/`CONSTRAINT` on a property never written). `false`: declared
/// on purpose. `None`: not known — a property recorded before the flag existed,
/// or a catalog without the column. Read through `to_jsonb` so that a missing
/// column reads as `None` instead of failing.
fn inferred_flag(type_id: i32, key: &str) -> Option<bool> {
    crate::spiu::one::<bool>(
        "SELECT (to_jsonb(p) ->> 'inferred')::bool FROM og_catalog.property p
          WHERE p.type_id = $1 AND p.name = $2",
        &[type_id.into(), key.into()],
    )
    .ok()
    .flatten()
}

/// What one statement wants to write into one property: the column type its
/// values agree on, and the first value that disagrees with the others.
struct KeyWant {
    want: &'static str,
    /// (type wanted, sample) of the first value that cannot share a column
    /// with the ones before it.
    conflict: Option<(&'static str, String)>,
    sample: String,
}

fn sample_of(v: &Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 40 {
        format!("{}…", s.chars().take(40).collect::<String>())
    } else {
        s
    }
}

/// The column types a batch of payloads wants, per key, in first-seen order.
/// Integers and floats share a column (`float8`); any other mix is a conflict,
/// exactly as writing the same rows one at a time would find it.
fn wanted_types(payloads: &[&Value]) -> Vec<(String, KeyWant)> {
    let mut out: Vec<(String, KeyWant)> = Vec::new();
    for p in payloads {
        let Some(obj) = p.as_object() else { continue };
        for (key, value) in obj {
            let Some(w) = infer_column_type(value) else { continue };
            match out.iter_mut().find(|(k, _)| k == key) {
                None => out.push((
                    key.clone(),
                    KeyWant { want: w, conflict: None, sample: sample_of(value) },
                )),
                Some((_, kw)) => {
                    if kw.want == w || kw.conflict.is_some() {
                        continue;
                    }
                    match (kw.want, w) {
                        ("int8", "float8") => {
                            kw.want = "float8";
                            kw.sample = sample_of(value);
                        }
                        ("float8", "int8") => {}
                        _ => kw.conflict = Some((w, sample_of(value))),
                    }
                }
            }
        }
    }
    out
}

/// A Cypher-facing name for a column or value type.
fn kind_name(t: &str) -> &str {
    match t {
        "int2" | "int4" | "int8" => "integer",
        "float4" | "float8" | "numeric" => "float",
        "text" => "string",
        "bool" => "boolean",
        other => other,
    }
}

/// The `og_schema_apply` spelling of a column type.
fn decl_name(t: &str) -> &str {
    match t {
        "int8" => "long",
        "float8" => "float",
        "text" => "string",
        "bool" => "bool",
        other => other,
    }
}

/// Refuse a value whose type the column cannot hold (D12, defect E6).
#[allow(clippy::too_many_arguments)]
fn refuse_mismatch(
    graph: &str,
    type_name: &str,
    key: &str,
    column_type: &str,
    wanted: &str,
    sample: &str,
    why: &str,
) -> ! {
    let fix = match column_type {
        "int2" | "int4" | "int8" => "convert the value with toInteger()",
        "float4" | "float8" | "numeric" => "convert the value with toFloat()",
        "text" => "convert the value with toString()",
        "bool" => "convert the value with toBoolean()",
        _ => "write a value of the column's type",
    };
    let alter = format!(
        "SELECT og_schema_apply('{}', '{{\"kind\":\"alter_property_type\",\"type\":\"{}\",\"property\":\"{}\",\"to\":\"{}\"}}')",
        graph.replace('\'', "''"),
        type_name.replace('\'', "''").replace('"', "\\\""),
        key.replace('\'', "''").replace('"', "\\\""),
        decl_name(wanted)
    );
    ereport!(
        ERROR,
        PgSqlErrorCode::ERRCODE_DATATYPE_MISMATCH,
        format!(
            "OG_TYPE_MISMATCH: cannot store a {} value ({sample}) in property '{key}' of '{type_name}': \
             the column is {column_type} ({}){why}. {fix}, or change the property's type: {alter}",
            kind_name(wanted),
            kind_name(column_type),
        ),
        "SET og.type_mismatch = 'text' restores the widening to text used before; it is transitional"
    );
    // `ereport!(ERROR, …)` does not return; the type system cannot see that.
    #[allow(unreachable_code)]
    loop {}
}

/// One decided change to the schema, made only after every key was checked.
enum SchemaStep<'a> {
    Add(&'a str, &'static str),
    /// Retype the family's `from` columns to `to` (promotion, an empty
    /// inferred placeholder taking its first value's type, or text widening).
    Retype { key: &'a str, from: Vec<&'static str>, to: &'static str, what: &'static str },
}

/// Bring the schema in line with what a write is about to store, or refuse it.
///
/// * A key the type has never seen becomes a typed column, as before — so a
///   Cypher application, which never declares anything, still gets columns
///   it can index and that keep their type.
/// * A value the column holds as it is (an integer in a `float8` column, a
///   string in a `timestamptz` one) needs nothing.
/// * A float written to an `int8` column created by inference promotes the
///   column to `float8`; numbers stay numbers and `m.v + 1` stays arithmetic.
/// * An inferred column that holds no value yet — the placeholder a Neo4j
///   `CREATE CONSTRAINT … IS UNIQUE` declares before the first write — takes
///   the type of its first value.
/// * Every other disagreement is refused (`og.type_mismatch = 'error'`, the
///   default) or, under `'text'`, widened to text as before D12.
///
/// All keys are decided before anything changes. A role that may not change
/// the schema keeps writing new keys into `__ext` (ADR-025); a mismatch that
/// would need a schema change is refused for it, in both modes, unless `text`
/// mode left the old behaviour (a cast) in place.
///
/// `payloads` is one write's properties, or every row of a bulk write: the
/// decision is made once over the union of keys, with the same errors.
fn reconcile_props(type_id: i32, payloads: &[&Value], existing: &[(String, String, String)]) -> bool {
    let wants = wanted_types(payloads);
    if wants.is_empty() {
        return false;
    }
    // Fast path: nothing new and nothing that disagrees.
    let clean = wants.iter().all(|(key, kw)| {
        kw.conflict.is_none()
            && match existing.iter().find(|(n, _, _)| n == key) {
                None => false,
                Some((_, _, dt)) => type_accepts(dt, kw.want),
            }
    });
    if clean {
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

    // The schema has to grow (or a column change type). Decide under the
    // graph's catalog lock, from the catalog as it is once the lock is held
    // (D27): another session may have added the same column a moment ago, and
    // adding it again failed on `property_type_id_name_key`. The caller reads
    // the property rows again whenever this returns true, so it plans against
    // the same catalog.
    labeling::lock_graph_catalog(gid);
    let fresh = property_rows_fresh(type_id);
    let existing: &[(String, String, String)] = &fresh;
    let clean = wants.iter().all(|(key, kw)| {
        kw.conflict.is_none()
            && match existing.iter().find(|(n, _, _)| n == key) {
                None => false,
                Some((_, _, dt)) => type_accepts(dt, kw.want),
            }
    });
    if clean {
        return true;
    }

    let mut mode_cache: Option<MismatchMode> = None;
    let mut mode = move || *mode_cache.get_or_insert_with(mismatch_mode);
    let mut schema_cache: Option<bool> = None;
    let mut may_change = move || *schema_cache.get_or_insert_with(crate::security::can_change_schema);

    let mut steps: Vec<SchemaStep> = Vec::new();
    for (key, kw) in &wants {
        let column = existing.iter().find(|(n, _, _)| n == key).map(|(_, _, dt)| dt.as_str());
        // A conflict inside the statement itself: the column the first values
        // ask for cannot hold a later one.
        let (want, conflict) = match (&kw.conflict, mode()) {
            (Some(_), MismatchMode::Text) => ("text", None),
            (c, _) => (kw.want, c.as_ref()),
        };
        match column {
            None => {
                // A role that may not change the schema keeps the key in
                // `__ext`, as ADR-025 says — whatever its values' types, as
                // writing the rows one at a time would.
                if !may_change() {
                    continue;
                }
                if let Some((w, s)) = conflict {
                    refuse_mismatch(&graph, &type_name, key, want, w, s, " (an earlier value in this statement declared it)");
                }
                steps.push(SchemaStep::Add(key, want));
            }
            Some(dt) => {
                if let Some((w, s)) = conflict {
                    if !type_accepts(dt, w) {
                        refuse_mismatch(&graph, &type_name, key, dt, w, s, "");
                    }
                }
                if type_accepts(dt, want) {
                    continue;
                }
                let flag = inferred_flag(type_id, key);
                let step = if dt == "int8" && want == "float8" && flag != Some(false) {
                    Some(SchemaStep::Retype { key, from: vec!["int8"], to: "float8", what: "promote" })
                } else if flag == Some(true)
                    && WIDENABLE.iter().chain(["text"].iter()).any(|t| *t == dt)
                    && !family_has_values(type_id, key)
                {
                    let from: &'static str = match dt {
                        "bool" => "bool",
                        "int8" => "int8",
                        "float8" => "float8",
                        _ => "text",
                    };
                    Some(SchemaStep::Retype { key, from: vec![from], to: want, what: "retype empty" })
                } else if mode() == MismatchMode::Text {
                    // The behaviour before D12, exactly: inferable columns
                    // widen to text, deliberate ones are left to the cast.
                    if WIDENABLE.contains(&dt) {
                        Some(SchemaStep::Retype {
                            key,
                            from: WIDENABLE.to_vec(),
                            to: "text",
                            what: "widen",
                        })
                    } else {
                        None
                    }
                } else {
                    refuse_mismatch(&graph, &type_name, key, dt, want, &kw.sample, "");
                };
                match step {
                    Some(s) if may_change() => steps.push(s),
                    Some(_) if mode() == MismatchMode::Text => {}
                    Some(_) => refuse_mismatch(
                        &graph,
                        &type_name,
                        key,
                        dt,
                        want,
                        &kw.sample,
                        ", and changing the column's type is a schema change this role may not make",
                    ),
                    None => {}
                }
            }
        }
    }

    // Elements the running Cypher statement put off reading are read as they
    // are before the change (D48).
    if !steps.is_empty() {
        crate::cypher::read_later_now();
    }
    let mut changed = true;
    let mut retyped: Vec<String> = Vec::new();
    for step in steps {
        match step {
            SchemaStep::Add(key, want) => {
                // `og_add_property` raises on a duplicate; this branch is the
                // only place that reaches it, and only for names not present.
                if Spi::run_with_args(
                    "SELECT og_add_property($1, $2, $3, $4, false, false)",
                    &[graph.clone().into(), type_name.clone().into(), key.into(), want.into()],
                )
                .is_ok()
                {
                    mark_inferred(type_id, key);
                    changed = true;
                }
            }
            SchemaStep::Retype { key, from, to, what } => {
                retype_family(gid, type_id, &type_name, key, &from, to);
                retyped.push(format!("{what} {type_name}.{key} to {to}"));
                changed = true;
            }
        }
    }
    if !retyped.is_empty() {
        // The plan cache is keyed on the schema version (cypher::schema_epoch),
        // and it is per backend: SQL another session compiled against the old
        // column type stays cached until the version moves. `og_add_property`
        // bumps for the branch above; a column's type changing is no less a
        // schema change. `retype_family` has rebuilt the views it touched.
        labeling::record_schema_version(gid, &retyped.join(", "));
    }
    changed
}

/// The tables carrying property `key` for `type_id`'s declaration family:
/// (type_id, column, data_type, storage table, type name).
///
/// **The set is the declaration's family, not `type_id`'s subtypes.** A
/// property inherited from a parent is a column copied into each descendant,
/// and the parent's union view (`v_<parent>`) stacks those columns with
/// `UNION ALL`. Retyping only the written type and its descendants left the
/// parent's view mixing `int8` and `text` in one column, and that view fails to
/// build — so the next `MATCH (:Parent)` broke because of a write to a child.
/// Hence: every ancestor that declares `key`, and all of their descendants.
fn property_family(type_id: i32, key: &str) -> Vec<(i32, String, String, Option<String>, String)> {
    Spi::connect(|client| {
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
    })
}

/// Does any table of the family (or its history) hold a value for `key`?
fn family_has_values(type_id: i32, key: &str) -> bool {
    property_family(type_id, key).into_iter().any(|(_, col, _, table, _)| {
        let Some(table) = table else { return false };
        let hist = crate::temporal::history_table(&table);
        std::iter::once(table.clone()).chain(hist).any(|rel| {
            // A history table exists only once history is enabled.
            let present = crate::spiu::one::<bool>("SELECT to_regclass($1) IS NOT NULL", &[rel.as_str().into()])
                .ok()
                .flatten()
                .unwrap_or(false);
            present
                && crate::spiu::one::<bool>(
                    &format!("SELECT EXISTS (SELECT 1 FROM {rel} WHERE {col} IS NOT NULL)"),
                    &[],
                )
                .ok()
                .flatten()
                .unwrap_or(true)
        })
    })
}

/// Change property `key`'s column from one of `from` to `to` on every table of
/// its declaration family (see `property_family`).
///
/// Used for the three changes a write may make to a column's type: `int8 →
/// float8` (numbers stay numbers), an empty inferred placeholder taking the
/// type of its first value, and — only under `og.type_mismatch = 'text'` — the
/// old widening to text.
///
/// Everything here runs inside the caller's write transaction. The physical
/// `ALTER` comes first and the catalog follows it; a failure anywhere is an
/// error, which rolls back the views dropped, the columns altered and the
/// catalog rows together. Nothing is left half-changed.
///
/// The cost is real and stays: `ALTER COLUMN … TYPE` rewrites each table under
/// `ACCESS EXCLUSIVE` until the write commits (SV-05).
fn retype_family(gid: i32, type_id: i32, type_name: &str, key: &str, from: &[&str], to: &str) {
    let family = property_family(type_id, key);
    // Members already at `to` need nothing; members of any other type were
    // declared on purpose and are left alone.
    let members: Vec<_> = family
        .into_iter()
        .filter(|(_, _, dt, _, _)| dt != to && from.contains(&dt.as_str()))
        .collect();

    // A virtual type's storage is a view over a foreign table, cast to the
    // declared type. There is no column here to change, and changing the rest
    // of the family without it would leave the parent's union view unbuildable.
    // Refuse before touching anything.
    for (sub, _, dt, _, name) in &members {
        if let Some(source) = crate::fabric::virtual_source(*sub) {
            error!(
                "cannot store a {} value in '{key}' on '{type_name}': the property is {dt}, \
                 and changing it to {to} would also have to change the virtual type '{name}', \
                 whose rows live in {source}. write a {dt} value, or use another property name",
                kind_name(to)
            );
        }
    }

    // `v_<tid>` / `ve_<tid>` select this column, and PostgreSQL refuses to
    // alter the type of a column a view depends on — so once anyone had read
    // the type, this write failed and took the whole transaction with it (the
    // PDF's "case B"). The views of every type above a family member: a
    // subtype's table is a branch of every ancestor's union view.
    //
    // D27: everything this change alters is locked at once before the first
    // DDL statement (views, tables, history tables, alias views), and the views
    // are rebuilt before the write commits, so a reader never finds them
    // missing. Dropping the whole graph's views instead deadlocked
    // with readers holding a view of an unrelated type.
    let _ = gid;
    let member_ids: Vec<i32> = members.iter().map(|m| m.0).collect();
    let views = crate::cypher::views::affected_views(&member_ids);
    let mut needs = crate::cypher::views::view_needs(&views);
    for (_, _, _, table, name) in &members {
        needs.push(crate::catalog::schema_lock::Need::Relation(format!(
            "og_data.\"{}\"",
            name.replace('"', "\"\"")
        )));
        if let Some(table) = table {
            if let Some(h) = crate::temporal::history_table(table) {
                needs.push(crate::catalog::schema_lock::Need::Relation(h));
            }
            needs.push(crate::catalog::schema_lock::Need::Relation(table.clone()));
        }
    }
    crate::catalog::schema_lock::lock_all_or_nothing(&needs);
    // D37: the views stop reading the members' tables first (rebuilt in place
    // without them), so the `ALTER COLUMN … TYPE` below has no view in its way;
    // they are rebuilt with them once the columns have their new type. A view
    // whose column keeps its type (an ancestor stacking a member whose
    // placeholder settles to the parent's type) keeps its OID and the views
    // built on it; one whose column changes type is dropped and built again —
    // and refused, before anything commits, when a user's view depends on it
    // (`views::refresh_views`). Before, every affected view was dropped
    // `CASCADE`, taking users' views along.
    crate::cypher::views::refresh_views_without(&views, &member_ids);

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
                "cannot store a {} value in '{key}' on '{type_name}': the property is {dt}, \
                 and changing it to {to} is blocked by view(s) {} reading {table}.{col}. \
                 drop or redefine those views, or write a {dt} value",
                kind_name(to),
                blockers.join(", ")
            );
        }

        if has_alias {
            types::drop_alias_view(name);
        }
        Spi::run(&format!("ALTER TABLE {table} ALTER COLUMN {col} TYPE {to} USING {col}::{to}"))
            .unwrap_or_else(|e| error!("could not change {table}.{col} to {to}: {e}"));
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
    // (spec 012) two names share one column, and both must say the new type.
    Spi::run_with_args(
        "UPDATE og_catalog.property p SET data_type = $3
           FROM unnest($1::int4[], $2::text[]) AS m(type_id, column_name)
          WHERE p.type_id = m.type_id AND p.column_name = m.column_name",
        &[done_ids.into(), done_cols.into(), to.into()],
    )
    .unwrap_or_else(|e| error!("could not record '{key}' as {to}: {e}"));
    crate::cypher::views::refresh_views(&views);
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

/// The type's properties as (name, column, data type), read now.
fn property_rows_fresh(type_id: i32) -> Vec<(String, String, String)> {
    crate::spiu::with_kept(
        "SELECT name, column_name, data_type FROM og_catalog.property WHERE type_id = $1",
        &[type_id.into()],
        false,
        |t| {
            Ok(t.map(|r| {
                (
                    r.get::<String>(1).unwrap().unwrap(),
                    r.get::<String>(2).unwrap().unwrap(),
                    r.get::<String>(3).unwrap().unwrap(),
                )
            })
            .collect())
        },
    )
    .expect("property lookup failed")
}

/// [`property_rows_fresh`], once per type and statement (D45).
fn property_rows(type_id: i32) -> std::rc::Rc<Vec<(String, String, String)>> {
    kept(
        |a| a.props.get(&type_id).cloned(),
        |a, v| { a.props.insert(type_id, v); },
        || std::rc::Rc::new(property_rows_fresh(type_id)),
    )
}

/// Read the type's properties again and keep that for the statement: the
/// catalog may have moved since they were kept (another session's property,
/// seen once the catalog lock was taken in `reconcile_props`).
fn refresh_property_rows(type_id: i32) -> std::rc::Rc<Vec<(String, String, String)>> {
    let rows = std::rc::Rc::new(property_rows_fresh(type_id));
    if scoped() {
        ANSWERS.with(|a| a.borrow_mut().props.insert(type_id, rows.clone()));
    }
    rows
}

fn plan_props(type_id: i32, props: &Value, param: &str) -> PropPlan {
    plan_props_bulk(type_id, &[props], param)
}

/// `plan_props` over the payloads of a bulk write: one schema decision over
/// the union of keys (D18), and one column list — a payload without a key
/// writes NULL there, which is what leaving the column out writes too.
fn plan_props_bulk(type_id: i32, payloads: &[&Value], param: &str) -> PropPlan {
    for p in payloads {
        crate::security::check_reserved_keys(p);
    }
    let rows = property_rows(type_id);

    // Promote anything new to a real column, and settle type disagreements,
    // before planning the write.
    let rows = if reconcile_props(type_id, payloads, &rows) { refresh_property_rows(type_id) } else { rows };

    let present = |k: &str| payloads.iter().any(|p| p.get(k).is_some());
    let mut plan = PropPlan { columns: vec![], exprs: vec![], declared: vec![], ext_needed: false };
    for (name, col, dtype) in rows.iter() {
        plan.declared.push(name.clone());
        if !present(name) {
            continue;
        }
        let lit = quote_json_key(name);
        let expr = if dtype.ends_with("[]") {
            let elem = dtype.trim_end_matches("[]");
            format!(
                "(SELECT array_agg(x)::{dtype} FROM jsonb_array_elements_text({param}->{lit}) AS t(x_raw), \
                 LATERAL (SELECT t.x_raw::{elem}) AS c(x))"
            )
        } else {
            format!("({param}->>{lit})::{dtype}")
        };
        plan.columns.push(col.clone());
        plan.exprs.push(expr);
    }
    plan.ext_needed = payloads.iter().any(|p| {
        p.as_object().map(|o| o.keys().any(|k| !plan.declared.contains(k))).unwrap_or(false)
    });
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
    if let Some(source) = virtual_source_of(tid) {
        let name = types::try_type_name(tid).unwrap_or_else(|| tid.to_string());
        error!(
            "'{name}' is a virtual node type and read-only: its rows live in {source}. \
             Write to the source system, or MATERIALIZE VIRTUAL NODE {name} to take a copy"
        );
    }
}

pub fn create_node_inner(_gid: i32, tid: i32, type_name: &str, props: Value) -> i64 {
    if type_kind_of(tid) != 'e' {
        error!("'{type_name}' is not an entity type");
    }
    let table = storage_table_of(tid)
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
    check_write_once(tid, &table, crate::security::WriteOp::Create, &cols);
    lock_table_for_insert(&table);
    let nid = alloc_id(tid);

    crate::spiu::run_kept(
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
    crate::spiu::run_kept(&sql, &[nid.into(), CypherJson(props).into()])
        .unwrap_or_else(|e| error!("node insert failed: {e}"));
    crate::stats::node_created();
    crate::stats::properties_set(&written);

    nid
}

/// `create_node_inner` for many nodes of one type at once (D18): one id range,
/// one registry insert, one insert into the type table, one schema decision
/// over the union of keys. Constraints (unique, required), RLS `WITH CHECK`,
/// temporal capture and column privileges act on every row exactly as they do
/// on single inserts; a failing row fails the statement, as before.
pub fn create_nodes_bulk(tid: i32, type_name: &str, payloads: Vec<Value>) -> Vec<i64> {
    if payloads.is_empty() {
        return Vec::new();
    }
    if type_kind_of(tid) != 'e' {
        error!("'{type_name}' is not an entity type");
    }
    let table = storage_table_of(tid)
        .unwrap_or_else(|| error!("'{type_name}' is abstract and cannot be instantiated"));
    refuse_virtual_write(tid);

    let refs: Vec<&Value> = payloads.iter().collect();
    let plan = plan_props_bulk(tid, &refs, "r.p");
    let ext = ext_expr(&plan, "r.p");

    let mut cols = vec!["id".to_string()];
    let mut vals = vec!["($1::int8[])[r.i]".to_string()];
    cols.extend(plan.columns.iter().cloned());
    vals.extend(plan.exprs.iter().cloned());
    if plan.ext_needed {
        cols.push("__ext".into());
        vals.push(ext);
    }
    check_write_once(tid, &table, crate::security::WriteOp::Create, &cols);
    lock_table_for_insert(&table);
    let ids = alloc_ids(tid, payloads.len());

    Spi::run_with_args(
        "INSERT INTO og_data.og_node (id, type_id) SELECT unnest($1::int8[]), $2",
        &[ids.clone().into(), tid.into()],
    )
    .expect("node registry insert failed");

    let props_set: i64 = payloads.iter().map(|p| p.as_object().map_or(0, |o| o.len() as i64)).sum();
    let sql = format!(
        "INSERT INTO {table} ({}) SELECT {} FROM jsonb_array_elements($2) WITH ORDINALITY AS r(p, i)",
        cols.join(", "),
        vals.join(", ")
    );
    Spi::run_with_args(&sql, &[ids.clone().into(), CypherJson(Value::Array(payloads)).into()])
        .unwrap_or_else(|e| error!("node insert failed: {e}"));
    crate::stats::nodes_created(ids.len() as i64);
    crate::stats::bump_properties(props_set);
    ids
}

#[pg_extern]
fn og_set_node_props(id: i64, props: JsonB) {
    set_node_props_inner(id, props.0);
}

pub fn set_node_props_inner(id: i64, props: Value) {
    let tid = id::id_type(id);
    refuse_virtual_write(tid);
    let table = storage_table_of(tid).unwrap_or_else(|| error!("unknown type for id {id}"));
    let plan = plan_props(tid, &props, "$2");
    let written = props.clone();
    let mut touched = plan.columns.clone();
    if plan.ext_needed {
        touched.push("__ext".into());
    }
    check_write_once(tid, &table, crate::security::WriteOp::Set, &touched);
    if !plan.ext_needed && plan.columns.is_empty() {
        return;
    }
    if plan.columns.is_empty() {
        let ext = ext_expr(&plan, "$2");
        crate::spiu::run_kept_by_key(
            &format!("UPDATE {table} SET __ext = COALESCE(__ext,'{{}}'::jsonb) || COALESCE({ext},'{{}}'::jsonb) WHERE id = $1"),
            &[id.into(), CypherJson(props).into()],
        );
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
    crate::spiu::run_kept_by_key(&sql, &[id.into(), CypherJson(props).into()]);
    crate::stats::properties_set(&written);
}

/// Same, for edges.
pub fn set_edge_props_inner(id: i64, props: Value) {
    let tid = id::id_type(id);
    let table = storage_table_of(tid).unwrap_or_else(|| error!("unknown type for id {id}"));
    let plan = plan_props(tid, &props, "$2");
    let written = props.clone();
    let ext = ext_expr(&plan, "$2");
    let mut touched = plan.columns.clone();
    if plan.ext_needed {
        touched.push("__ext".into());
    }
    check_write_once(tid, &table, crate::security::WriteOp::Set, &touched);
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
    crate::spiu::run_kept_by_key(&sql, &[id.into(), CypherJson(props).into()]);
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
    if type_kind_of(tid) != 'r' {
        error!("'{rel_type}' is not a relation type");
    }
    let table = storage_table_of(tid)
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
    check_write_once(tid, &table, crate::security::WriteOp::Create, &cols);
    lock_table_for_insert(&table);
    let eid = alloc_id(tid);

    crate::spiu::run_kept(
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
    crate::spiu::run_kept(&sql, &[eid.into(), src.into(), dst.into(), CypherJson(props).into()])
        .unwrap_or_else(|e| error!("edge insert failed: {e}"));

    // Both adjacency directions, same transaction — spec 001 FR-012.
    adjacency::append(src, tid, 'o', dst, eid);
    adjacency::append(dst, tid, 'i', src, eid);

    crate::stats::relationship_created();
    crate::stats::properties_set(&written);

    eid
}

/// `create_edge_inner` for many edges of one relation type at once (D18).
///
/// One id range, one registry insert, one insert into the type table, and the
/// adjacency appended per `(node, direction)` group instead of per edge
/// (`adjacency::append_bulk`). Role player types are checked once per distinct
/// endpoint type. Everything else is what the single-edge path does.
pub fn create_edges_bulk(tid: i32, rel_type: &str, src: Vec<i64>, dst: Vec<i64>, payloads: Vec<Value>) -> Vec<i64> {
    if payloads.is_empty() {
        return Vec::new();
    }
    if type_kind_of(tid) != 'r' {
        error!("'{rel_type}' is not a relation type");
    }
    let table = storage_table_of(tid)
        .unwrap_or_else(|| error!("'{rel_type}' is abstract and cannot be instantiated"));

    // Role checks depend only on the endpoint types; check each pair once, in
    // the order the rows would have met them.
    let mut seen: Vec<(i32, i32)> = Vec::new();
    for (s, d) in src.iter().zip(dst.iter()) {
        let pair = (id::id_type(*s), id::id_type(*d));
        if !seen.contains(&pair) {
            seen.push(pair);
            validate_roles(tid, rel_type, *s, *d);
        }
    }

    let refs: Vec<&Value> = payloads.iter().collect();
    let plan = plan_props_bulk(tid, &refs, "r.p");
    let ext = ext_expr(&plan, "r.p");

    let mut cols = vec!["id".to_string(), "src".into(), "dst".into()];
    let mut vals = vec![
        "($1::int8[])[r.i]".to_string(),
        "($2::int8[])[r.i]".into(),
        "($3::int8[])[r.i]".into(),
    ];
    cols.extend(plan.columns.iter().cloned());
    vals.extend(plan.exprs.iter().cloned());
    if plan.ext_needed {
        cols.push("__ext".into());
        vals.push(ext);
    }
    check_write_once(tid, &table, crate::security::WriteOp::Create, &cols);
    lock_table_for_insert(&table);
    let ids = alloc_ids(tid, payloads.len());

    Spi::run_with_args(
        "INSERT INTO og_data.og_edge (id, type_id, src, dst)
         SELECT e.id, $4, e.src, e.dst FROM unnest($1::int8[], $2::int8[], $3::int8[]) AS e(id, src, dst)",
        &[ids.clone().into(), src.clone().into(), dst.clone().into(), tid.into()],
    )
    .expect("edge registry insert failed");

    let props_set: i64 = payloads.iter().map(|p| p.as_object().map_or(0, |o| o.len() as i64)).sum();
    let sql = format!(
        "INSERT INTO {table} ({}) SELECT {} FROM jsonb_array_elements($4) WITH ORDINALITY AS r(p, i)",
        cols.join(", "),
        vals.join(", ")
    );
    Spi::run_with_args(
        &sql,
        &[ids.clone().into(), src.clone().into(), dst.clone().into(), CypherJson(Value::Array(payloads)).into()],
    )
    .unwrap_or_else(|e| error!("edge insert failed: {e}"));

    // Both adjacency directions, same transaction — spec 001 FR-012.
    adjacency::append_bulk(tid, 'o', &src, &dst, &ids);
    adjacency::append_bulk(tid, 'i', &dst, &src, &ids);

    crate::stats::relationships_created(ids.len() as i64);
    crate::stats::bump_properties(props_set);
    ids
}

thread_local! {
    /// How many Cypher write statements are running on this backend (see
    /// [`statement_scope`]); the caches below are used only while it is not 0.
    static SCOPE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The top-level statement the scope was taken in: should a scope ever
    /// outlive its statement without being dropped, nothing kept is used.
    static SCOPE_STMT: std::cell::Cell<i64> = const { std::cell::Cell::new(i64::MIN) };
    /// (relation type, source type, target type) whose role player types
    /// passed `validate_roles` in the running statement. Only passes are kept:
    /// a failure raises and ends the statement.
    static ROLES_OK: std::cell::RefCell<std::collections::HashSet<(i32, i32, i32)>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    /// Catalog answers by type id for the running statement (D45); see
    /// [`StatementAnswers`].
    static ANSWERS: std::cell::RefCell<StatementAnswers> = std::cell::RefCell::new(StatementAnswers::default());
}

/// What a write statement asks the catalog about a type, once per type rather
/// than once per row (D45). Kept only inside [`statement_scope`] and forgotten
/// with the role checks (`forget_statement_answers`): at the end of the
/// statement and after every schema change it makes (`record_schema_version`).
/// A change another session commits while the statement runs is picked up
/// where it matters: a property write whose keys or value types the kept
/// column list does not cover re-reads the catalog under the graph's catalog
/// lock (`reconcile_props`), as before.
#[derive(Default)]
struct StatementAnswers {
    table: std::collections::HashMap<i32, Option<String>>,
    kind: std::collections::HashMap<i32, char>,
    virtual_source: std::collections::HashMap<i32, Option<String>>,
    props: std::collections::HashMap<i32, std::rc::Rc<Vec<(String, String, String)>>>,
    /// (type, operation, columns, role) a write check passed for.
    write_ok: std::collections::HashSet<(i32, u8, Vec<String>, u32)>,
    /// (graph, label set) -> the type an existing label chain resolves to.
    chain: std::collections::HashMap<(i32, Vec<String>), i32>,
    /// (type, role) -> how its rows read back, when that is known from a
    /// write alone ([`written_element`], D48).
    echo: std::collections::HashMap<(i32, u32), Option<std::rc::Rc<Echo>>>,
}

/// What reading a row of one type back gives, as far as a write decides it
/// (D48): the type's name and, per declared property, how its column gives
/// back a value written to it.
struct Echo {
    name: String,
    /// property -> 'i' (an integer column), 'f' (float8), 's' (text,
    /// varchar), 'b' (bool), 'x' (any other: a value written there is
    /// read back as the column's type makes it, not as written).
    cols: std::collections::HashMap<String, char>,
}

/// The element a CREATE has just written, as reading it back by its id
/// (`og_node_json` / `og_edge_json`, the write path's `element_value`) would
/// give it — built from what was written, without the read (D48: about
/// 20 µs a row, an SPI execution that must see the statement's own write).
///
/// Only where the two are equal by construction, else None and the caller
/// reads:
/// * the table is a plain table of this engine (`og_data.n_`/`a_`/`e_`) with
///   no trigger of its own, no rule, no column default, identity, generated
///   column or column of a domain type — nothing but the written values
///   lands in the row;
/// * no row-level security applies to the caller on it (nor, for a
///   relationship, on `og_edge`, which decides whether one is shown), and the
///   caller may SELECT from it: the read would see the row;
/// * every written value is one its column gives back unchanged — an
///   integer in an integer column, a string in text, a boolean in bool, a
///   number in float8 (as the float the read prints; a fraction, or a whole
///   number from 1e15 on, only while `extra_float_digits` keeps float8 text
///   exact) — or is kept in `__ext`, where it is read back as written (a
///   null there too). A null in a declared column is no property.
///
/// Called after the INSERT, so the columns are the ones a write-time
/// promotion of this very write declared. Only inside a statement scope:
/// what is kept per type is forgotten when the schema changes.
pub fn written_element(tid: i32, id: i64, ends: Option<(i64, i64)>, props: &Value) -> Option<Value> {
    if !scoped() {
        return None;
    }
    let role = unsafe { pg_sys::GetUserId() }.to_u32();
    let echo = match ANSWERS.with(|a| a.borrow().echo.get(&(tid, role)).cloned()) {
        Some(e) => e,
        None => {
            let e = echo_of(tid, ends.is_some()).map(std::rc::Rc::new);
            ANSWERS.with(|a| a.borrow_mut().echo.insert((tid, role), e.clone()));
            e
        }
    }?;
    let exact_floats = unsafe { pg_sys::extra_float_digits } >= 1;
    let mut m = serde_json::Map::new();
    for (k, v) in props.as_object()? {
        let Some(kind) = echo.cols.get(k) else {
            // Not declared: in `__ext`, as written.
            m.insert(k.clone(), v.clone());
            continue;
        };
        let x = match (kind, v) {
            (_, Value::Null) => continue,
            ('i', Value::Number(n)) if n.is_i64() => v.clone(),
            ('s', Value::String(_)) | ('b', Value::Bool(_)) => v.clone(),
            ('f', Value::Number(n)) => {
                let f = match n.as_i64() {
                    Some(i) if i.unsigned_abs() <= 1 << 53 => i as f64,
                    Some(_) => return None,
                    None if n.is_f64() => n.as_f64()?,
                    None => return None,
                };
                // -0.0 reads back as 0.0.
                if f == 0.0 && f.is_sign_negative() {
                    return None;
                }
                if !(exact_floats || (f == f.trunc() && f.abs() < 1e15)) {
                    return None;
                }
                serde_json::json!(f)
            }
            _ => return None,
        };
        m.insert(k.clone(), x);
    }
    m.insert("_id".into(), serde_json::json!(id));
    m.insert("_type".into(), Value::String(echo.name.clone()));
    if let Some((src, dst)) = ends {
        m.insert("_src".into(), serde_json::json!(src));
        m.insert("_dst".into(), serde_json::json!(dst));
    }
    Some(Value::Object(m))
}

/// [`Echo`] of type `tid` for the calling role, or None where a write does
/// not decide what the read gives (see [`written_element`]). From the
/// relation cache, which DDL on the table invalidates; the catalog only for
/// the table's and the properties' names.
fn echo_of(tid: i32, edge: bool) -> Option<Echo> {
    let table = storage_table_of(tid)?;
    let ours = if edge { table.starts_with("og_data.e_") } else { table.starts_with("og_data.n_") || table.starts_with("og_data.a_") };
    if !ours {
        return None;
    }
    let (oid, edge_oid) = crate::spiu::with_kept(
        "SELECT to_regclass($1)::oid, 'og_data.og_edge'::regclass::oid",
        &[table.as_str().into()],
        false,
        |mut t| match t.next() {
            Some(r) => Ok((r.get::<pg_sys::Oid>(1)?, r.get::<pg_sys::Oid>(2)?)),
            None => Ok((None, None)),
        },
    )
    .ok()?;
    let (oid, edge_oid) = (oid?, edge_oid?);
    let name = types::try_type_name(tid)?;
    let visible = |rel: pg_sys::Oid| unsafe {
        pg_sys::check_enable_rls(rel, pg_sys::InvalidOid, false) as u32 != pg_sys::CheckEnableRlsResult::RLS_ENABLED
            && pg_sys::pg_class_aclcheck(rel, pg_sys::GetUserId(), pg_sys::ACL_SELECT as pg_sys::AclMode)
                == pg_sys::AclResult::ACLCHECK_OK
    };
    if !visible(oid) || (edge && !visible(edge_oid)) {
        return None;
    }
    // Column -> type of every column the table has, if nothing but the
    // written values can land in a row.
    let columns: Vec<(String, pg_sys::Oid)> = unsafe {
        let rel = pg_sys::RelationIdGetRelation(oid);
        if rel.is_null() {
            return None;
        }
        let plain = (|| {
            if (*(*rel).rd_rel).relkind as u8 != pg_sys::RELKIND_RELATION || !(*rel).rd_rules.is_null() {
                return None;
            }
            let trig = (*rel).trigdesc;
            if !trig.is_null() {
                let all = std::slice::from_raw_parts((*trig).triggers, (*trig).numtriggers as usize);
                if all.iter().any(|t| !t.tgisinternal) {
                    return None;
                }
            }
            let td = (*rel).rd_att;
            let constr = (*td).constr;
            if !constr.is_null() && ((*constr).num_defval > 0 || (*constr).has_generated_stored) {
                return None;
            }
            let mut cols = Vec::new();
            for a in (*td).attrs.as_slice((*td).natts as usize) {
                if a.attisdropped {
                    continue;
                }
                if a.attidentity != 0 || a.attgenerated != 0 || pg_sys::get_typtype(a.atttypid) as u8 == pg_sys::TYPTYPE_DOMAIN {
                    return None;
                }
                let n = std::ffi::CStr::from_ptr(a.attname.data.as_ptr()).to_string_lossy().into_owned();
                cols.push((n, a.atttypid));
            }
            Some(cols)
        })();
        pg_sys::RelationClose(rel);
        plain?
    };
    let mut cols = std::collections::HashMap::new();
    for (prop, col, _) in property_rows(tid).iter() {
        let kind = match columns.iter().find(|(c, _)| c == col).map(|(_, t)| *t) {
            Some(pg_sys::INT2OID | pg_sys::INT4OID | pg_sys::INT8OID) => 'i',
            Some(pg_sys::FLOAT8OID) => 'f',
            Some(pg_sys::TEXTOID | pg_sys::VARCHAROID) => 's',
            Some(pg_sys::BOOLOID) => 'b',
            _ => 'x',
        };
        cols.insert(prop.clone(), kind);
    }
    Some(Echo { name, cols })
}

/// Is a statement scope open for the statement running now?
fn scoped() -> bool {
    SCOPE_DEPTH.with(|d| d.get() > 0)
        && SCOPE_STMT.with(|s| s.get()) == unsafe { pg_sys::GetCurrentStatementStartTimestamp() }
}

/// `f()`, kept for the statement when a scope is open: `get` reads the kept
/// answer, `put` stores one.
fn kept<T: Clone>(
    get: impl FnOnce(&StatementAnswers) -> Option<T>,
    put: impl FnOnce(&mut StatementAnswers, T),
    f: impl FnOnce() -> T,
) -> T {
    if !scoped() {
        return f();
    }
    if let Some(v) = ANSWERS.with(|a| get(&a.borrow())) {
        return v;
    }
    let v = f();
    ANSWERS.with(|a| put(&mut a.borrow_mut(), v.clone()));
    v
}

/// `types::storage_table`, once per type and statement.
pub fn storage_table_of(tid: i32) -> Option<String> {
    kept(|a| a.table.get(&tid).cloned(), |a, v| { a.table.insert(tid, v); }, || types::storage_table(tid))
}

/// `types::type_kind`, once per type and statement.
fn type_kind_of(tid: i32) -> char {
    kept(|a| a.kind.get(&tid).copied(), |a, v| { a.kind.insert(tid, v); }, || types::type_kind(tid))
}

/// `fabric::virtual_source`, once per type and statement.
fn virtual_source_of(tid: i32) -> Option<String> {
    kept(
        |a| a.virtual_source.get(&tid).cloned(),
        |a, v| { a.virtual_source.insert(tid, v); },
        || crate::fabric::virtual_source(tid),
    )
}

/// `security::check_write`, once per (type, operation, columns, role) and
/// statement: only a pass is kept, a refusal raises. PostgreSQL checks the
/// privileges again when the INSERT or UPDATE runs; this check is there for
/// the readable message.
fn check_write_once(tid: i32, table: &str, op: crate::security::WriteOp, cols: &[String]) {
    let code = match op {
        crate::security::WriteOp::Create => 0u8,
        crate::security::WriteOp::Set => 1,
        crate::security::WriteOp::Delete => 2,
    };
    if !scoped() {
        return crate::security::check_write(tid, table, op, cols);
    }
    let key = (tid, code, cols.to_vec(), unsafe { pg_sys::GetUserId() }.to_u32());
    if ANSWERS.with(|a| a.borrow().write_ok.contains(&key)) {
        return;
    }
    crate::security::check_write(tid, table, op, cols);
    ANSWERS.with(|a| a.borrow_mut().write_ok.insert(key));
}

/// The type an existing chain of labels resolves to, kept for the statement
/// (`types::resolve_or_create_label_set` asks it for every row a CREATE
/// writes). Only a found chain is kept; one that must be created is not.
pub fn label_chain_kept(gid: i32, labels: &[String], f: impl FnOnce() -> Option<i32>) -> Option<i32> {
    if !scoped() {
        return f();
    }
    let key = (gid, labels.to_vec());
    if let Some(t) = ANSWERS.with(|a| a.borrow().chain.get(&key).copied()) {
        return Some(t);
    }
    let t = f();
    if let Some(t) = t {
        ANSWERS.with(|a| a.borrow_mut().chain.insert(key, t));
    }
    t
}

/// While the returned guard lives, catalog answers that depend only on type
/// ids (the role check of a relation's endpoint types) are kept, so a write
/// statement asks each once rather than once per row (D44). Taken by the Cypher
/// write path for one statement; dropped — also when the statement fails — at
/// its end. Outside it (`og_create_edge` called from SQL, row by row in its own
/// statements) nothing is kept: a role or hierarchy change between two calls
/// is seen. A schema change inside the statement forgets what was kept
/// (`forget_statement_answers`, from `record_schema_version`).
pub fn statement_scope() -> StatementScope {
    // An enclosing statement's kept id counters (a write statement run from
    // inside another) are written back before this one asks og_id_alloc.
    flush_ids();
    SCOPE_DEPTH.with(|d| d.set(d.get() + 1));
    SCOPE_STMT.with(|s| s.set(unsafe { pg_sys::GetCurrentStatementStartTimestamp() }));
    forget_statement_answers();
    StatementScope(())
}

pub struct StatementScope(());

impl Drop for StatementScope {
    fn drop(&mut self) {
        // The statement succeeded: its id counters go back to og_id_alloc.
        // It failed: the rows that used them are rolled back with the first
        // allocation, so the counters are only forgotten.
        if std::thread::panicking() {
            ID_RUNS.with(|r| r.borrow_mut().clear());
        } else {
            flush_ids();
        }
        SCOPE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        forget_statement_answers();
    }
}

/// Forget every answer kept for the running statement: the role checks here
/// and the write path's label answers (`cypher::eval`).
pub fn forget_statement_answers() {
    ROLES_OK.with(|c| c.borrow_mut().clear());
    ANSWERS.with(|a| *a.borrow_mut() = StatementAnswers::default());
    crate::cypher::eval::clear_label_cache();
}

/// Enforce role player types declared on the relation — spec 002 FR-017.
/// Within a Cypher write statement each (relation type, endpoint types) is
/// checked once (`statement_scope`).
fn validate_roles(tid: i32, rel_type: &str, src: i64, dst: i64) {
    let key = (tid, id::id_type(src), id::id_type(dst));
    let scoped = scoped();
    if scoped && ROLES_OK.with(|c| c.borrow().contains(&key)) {
        return;
    }
    validate_roles_uncached(tid, rel_type, src, dst);
    if scoped {
        ROLES_OK.with(|c| c.borrow_mut().insert(key));
    }
}

fn validate_roles_uncached(tid: i32, rel_type: &str, src: i64, dst: i64) {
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
