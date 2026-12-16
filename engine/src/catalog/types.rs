//! Type, property and role management — spec 002 FR-001..FR-008, FR-015..FR-026.
//!
//! Declaring a type generates real DDL: a per-type table whose declared
//! properties are **actual typed columns**.  That is what makes spec 001's
//! "no per-row JSON parsing" requirement true rather than aspirational, and it
//! hands the PostgreSQL planner column statistics for free.

use crate::catalog::labeling;
use pgrx::prelude::*;
use pgrx::PgTryBuilder;

/// Property types we are willing to materialise as columns. Anything else is
/// rejected at declaration time rather than failing later at write time.
pub fn map_data_type(decl: &str) -> String {
    let d = decl.trim().to_ascii_lowercase();
    match d.as_str() {
        "string" | "text" | "str" => "text".into(),
        "int" | "integer" | "int4" => "int4".into(),
        "long" | "bigint" | "int8" => "int8".into(),
        "float" | "double" | "float8" => "float8".into(),
        "real" | "float4" => "float4".into(),
        "bool" | "boolean" => "bool".into(),
        "datetime" | "timestamptz" | "timestamp" => "timestamptz".into(),
        "date" => "date".into(),
        "uuid" => "uuid".into(),
        "numeric" | "decimal" => "numeric".into(),
        "json" | "jsonb" => "jsonb".into(),
        "text[]" | "string[]" => "text[]".into(),
        "int[]" | "bigint[]" => "int8[]".into(),
        other => {
            // vector(1536), vector(768), ... — spec 004 embeddings live in slots.
            if let Some(rest) = other.strip_prefix("vector(") {
                if let Some(dims) = rest.strip_suffix(')') {
                    if dims.chars().all(|c| c.is_ascii_digit()) && !dims.is_empty() {
                        return format!("vector({dims})");
                    }
                }
            }
            error!(
                "unsupported property type '{decl}'. supported: string, int, long, float, bool, \
                 datetime, date, uuid, numeric, jsonb, text[], int[], vector(N)"
            )
        }
    }
}

/// Physical column name for a declared property. Deterministic and injection-safe.
///
/// Letters outside ASCII are kept rather than folded to `_`: a graph with
/// Korean property names would otherwise map `이름` and `용량` to the same
/// column and silently merge two properties. PostgreSQL accepts those
/// characters in an unquoted identifier under UTF-8, so the name stays usable
/// as written. ASCII mapping is unchanged, so existing columns keep their names.
pub fn column_name(prop: &str) -> String {
    let mut s = String::with_capacity(prop.len() + 2);
    s.push_str("p_");
    for c in prop.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            s.push(c.to_ascii_lowercase());
        } else if c.is_alphanumeric() {
            s.extend(c.to_lowercase());
        } else {
            s.push('_');
        }
    }
    s
}

pub fn node_table(type_id: i32) -> String {
    format!("og_data.n_{type_id}")
}

pub fn edge_table(type_id: i32) -> String {
    format!("og_data.e_{type_id}")
}

/// Create (or move) the human-readable view for a type.
///
/// Named exactly as the type, so `og_data."MeetingRoom"` works in psql and in
/// any BI tool pointed at this database.
pub fn try_type_name(tid: i32) -> Option<String> {
    crate::spiu::one::<String>(
        "SELECT name FROM og_catalog.type WHERE type_id = $1",
        &[tid.into()],
    )
    .ok()
    .flatten()
}

/// Is this alias name already spoken for by a type in **another** graph?
///
/// The alias view lives in one schema (`og_data`) and its name is the bare label,
/// so `Event` in graph A and `Event` in graph B want the same object. The catalog
/// lock is per graph (`lock_graph_catalog`), which is exactly the wrong shape for
/// a schema-global name: it serialises the writers who *cannot* collide and leaves
/// the ones who *can* running side by side.
///
/// Measured 2026-10-15: twenty concurrent creations of the same label name across
/// two graphs failed three times with `pg_type_typname_nsp_index`; done serially,
/// the second graph silently took the first graph's view, so reading
/// `og_data."Event"` in SQL showed **the wrong graph**.
fn alias_taken_by_other_graph(tid: i32, name: &str) -> bool {
    crate::spiu::one::<bool>(
        "SELECT EXISTS (
           SELECT 1 FROM og_catalog.type t
            WHERE t.name = $2
              AND t.graph_id <> (SELECT graph_id FROM og_catalog.type WHERE type_id = $1)
         )",
        &[tid.into(), name.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false)
}

pub fn ensure_alias_view(tid: i32, name: &str, table: &str) {
    // **Do not take a name another graph is using.** Dropping and recreating would
    // leave that graph's alias pointing here, and a person reading `og_data."Event"`
    // would get rows from a project they did not ask about. The convenience is not
    // worth that; the graph that got there first keeps the name.
    if alias_taken_by_other_graph(tid, name) {
        pgrx::log!(
            "alias view for type {tid} ({name}) skipped: another graph already uses that name"
        );
        return;
    }

    let view = alias_view_name(name);
    // A type name is user input; quoting is what makes that safe here.
    //
    // **The whole pair runs inside a subtransaction.** The old code caught the
    // `Err` and logged it, calling itself "never fatal" — but a failed statement
    // aborts the surrounding transaction in PostgreSQL, so catching the Rust-side
    // error changed nothing: the caller died anyway with `duplicate key value
    // violates unique constraint "pg_type_typname_nsp_index"`. That is how a
    // convenience feature took down eleven writes in one ingestion run
    // (2026-10-15). `PgTryBuilder` is what this repository uses for exactly this
    // (docs/05_llm/03_correctable_errors.md).
    //
    // 상류는 이 자리를 하위 트랜잭션 없이 두고, 대신 `apply_to_view` 에
    // `og_data.{name}`(따옴표 없는 꼴)을 넘겨 이중 따옴표 문제를 피했다.
    // 우리는 그 문제를 **받는 쪽에서** 고쳤다 — `apply_to_*` 가 받은 이름을
    // 다시 따옴표로 싸지 않는다(privileges.rs 의 그 긴 주석이 경위다).
    // 그래서 여기서는 우리 꼴을 지킨다: 하위 트랜잭션은 **포기할 수 없다**.
    let created = PgTryBuilder::new(|| {
        let _ = Spi::run(&format!("DROP VIEW IF EXISTS {view}"));
        Spi::run(&format!(
            "CREATE VIEW {view}{} AS SELECT * FROM {table}",
            crate::spiu::VIEW_SECURITY
        ))
        .is_ok()
    })
    .catch_others(|_| {
        // Never fatal — and now that is true rather than intended.
        pgrx::log!("could not create the alias view for type {tid} ({name})");
        false
    })
    .execute();

    if created {
        crate::catalog::privileges::apply_to_view(tid, &view);
    }
}

pub fn drop_alias_view(name: &str) {
    let _ = Spi::run(&format!("DROP VIEW IF EXISTS {}", alias_view_name(name)));
}

pub fn alias_view_name(name: &str) -> String {
    format!("og_data.\"{}\"", name.replace('"', "\"\""))
}

// --------------------------------------------------------------------------
// Lookups
// --------------------------------------------------------------------------

pub fn graph_id(name: &str) -> i32 {
    crate::spiu::one::<i32>(
        "SELECT graph_id FROM og_catalog.graph WHERE name = $1",
        &[name.into()],
    )
    .expect("graph lookup failed")
    .unwrap_or_else(|| error!("graph '{name}' does not exist"))
}

pub fn try_type_id(gid: i32, name: &str) -> Option<i32> {
    crate::spiu::one::<i32>(
        "SELECT type_id FROM og_catalog.type WHERE graph_id = $1 AND name = $2",
        &[gid.into(), name.into()],
    )
    .expect("type lookup failed")
}

pub fn type_id(gid: i32, name: &str) -> i32 {
    try_type_id(gid, name).unwrap_or_else(|| {
        let hint = nearest_type_names(gid, name);
        if hint.is_empty() {
            error!("type '{name}' does not exist in this graph");
        } else {
            error!("type '{name}' does not exist. did you mean: {}", hint.join(", "));
        }
    })
}

/// Resolve a Cypher label *set* — `(:A:B:C)` — to the single type that stands
/// for it.
///
/// Neo4j lets a node carry several independent labels; here a node has one type
/// and inherits the names above it. The two line up exactly when the labels in
/// a pattern form a chain: `(:_Entity:Doc)` is the node whose type is `Doc`,
/// because `Doc` already *is* an `_Entity`. So the label set resolves to its
/// most specific member. A set with no most-specific member — labels on
/// different chains — is `Several`: only a type with several parents, under
/// each of the labels, carries them all, and a MATCH reads those types (D47).
/// Writing such a set creates nothing (`resolve_or_create_label_set`).
///
/// A label that does not exist makes the set `Nothing`.
pub fn resolve_label_set(gid: i32, graph: &str, labels: &[String]) -> Result<LabelMatch, String> {
    if labels.is_empty() {
        return Ok(LabelMatch::Any);
    }
    let mut ids = Vec::with_capacity(labels.len());
    for name in labels {
        match try_type_id(gid, name) {
            Some(t) => ids.push(t),
            None => {
                // A label nothing has ever been written under is not an error —
                // in Cypher it simply matches nothing, and a caller that probes
                // for a label before creating it relies on that. The spelling
                // hint still goes out, as a notice, so a typo stays findable
                // (spec 008 FR-008) without turning a legal query into a failure.
                let near = nearest_type_names(gid, name);
                if !near.is_empty() {
                    pgrx::notice!(
                        "label '{name}' does not exist in graph '{graph}' — matching nothing. \
                         did you mean: {}",
                        near.join(", ")
                    );
                }
                return Ok(LabelMatch::Nothing);
            }
        }
    }
    // The most specific label is the one that is a subtype of every other.
    let most_specific = ids
        .iter()
        .copied()
        .find(|c| ids.iter().all(|o| c == o || labeling::og_is_subtype(*c, *o)));
    match most_specific {
        Some(t) => Ok(LabelMatch::Type(t)),
        // Labels on different chains: a node carries them all when its type
        // is under every one of them — a type with several parents (D47).
        // Which types those are is the caller's question; it may know the
        // hierarchy already.
        None => Ok(LabelMatch::Several(ids)),
    }
}

/// What a label set resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelMatch {
    /// No label written — every node qualifies.
    Any,
    /// One concrete type, subtypes included.
    Type(i32),
    /// Nothing can satisfy this label set. Not an error: an empty result.
    Nothing,
    /// Labels no one of which is under all the others (their type ids, in
    /// the order written). A node has them all when its type is a subtype
    /// of each — possible only below a type with several parents.
    Several(Vec<i32>),
}

/// Same resolution as `resolve_label_set`, but on the write path, where an
/// unknown label is created instead of refused — that is what Neo4j does, and
/// standing in for Neo4j is the point.
///
/// Labels are read as widening-to-narrowing left to right: writing
/// `(:_Entity:Doc)` when `Doc` is new declares `Doc` as a subtype of `_Entity`.
/// That is the only reading under which a label list carries a hierarchy, and it
/// is the shape every `(:Super:Sub)` writer already uses.
pub fn resolve_or_create_label_set(gid: i32, graph: &str, labels: &[String], kind: &str) -> i32 {
    if labels.is_empty() {
        error!("CREATE requires a label per new node");
    }
    // Every label already exists and sits on one chain, widest first: nothing
    // to create or adopt, so no catalog lock (D27). Taking it here on every
    // write serialised all Cypher writes to a graph until commit, whether or
    // not they changed its schema.
    if let Some(t) = crate::storage::label_chain_kept(gid, labels, || {
        existing_label_chain(gid, labels).or_else(|| existing_common_subtype(labels, gid))
    }) {
        return t;
    }
    // Hold the graph's catalog lock across the whole look-then-create loop.
    // Taking it only inside `create_type_inner` would still let two writers of
    // the *same* new label both read "absent" here, and the loser would fail
    // with "type already exists" — a spurious error for a write that is legal
    // in Neo4j. The lock is re-entrant within a transaction, so the nested take
    // inside `create_type_inner` costs nothing.
    labeling::lock_graph_catalog(gid);
    let mut parents: Vec<String> = Vec::new();
    for name in labels {
        match try_type_id(gid, name) {
            None => {
                create_type_inner(graph, name, kind, &parents, false);
            }
            // The type already exists. It may still be unplaced: `CREATE
            // CONSTRAINT FOR (n:Doc) …` declares `Doc` before any node carries
            // it, and a constraint says nothing about where `Doc` sits in the
            // hierarchy. Left as a root, the first `(:_Entity:Doc)` write would
            // then fail forever — the labels are not on one chain, and no
            // amount of retrying changes that.
            //
            // So adopt it now, under the same left-to-right reading that
            // governs a freshly created label. Only when it is safe: a root
            // with no instances, which is exactly the "declared but never
            // used" case a constraint leaves behind.
            Some(tid) => adopt_if_unplaced(gid, tid, name, &parents),
        }
        parents.push(name.clone());
    }
    match resolve_label_set(gid, graph, labels) {
        Ok(LabelMatch::Type(t)) => t,
        Ok(LabelMatch::Any) => error!("CREATE requires a label per new node"),
        Ok(LabelMatch::Nothing | LabelMatch::Several(_)) => error!(
            "no node can carry the labels (:{}) at once — they are not on one \
             inheritance chain and no type is under all of them, so there is no type \
             to create. Declare one with these labels as its parents to create such nodes",
            labels.join(":")
        ),
        Err(e) => error!("{e}"),
    }
}

/// The type a label list names when every label exists and each one is a
/// subtype of all the labels before it — the case in which
/// `resolve_or_create_label_set` would create nothing and adopt nothing.
fn existing_label_chain(gid: i32, labels: &[String]) -> Option<i32> {
    let mut ids: Vec<i32> = Vec::with_capacity(labels.len());
    for name in labels {
        let t = try_type_id(gid, name)?;
        if !ids.iter().all(|p| *p == t || labeling::og_is_subtype(t, *p)) {
            return None;
        }
        ids.push(t);
    }
    ids.last().copied()
}

/// The type to create for labels that all exist but lie on different
/// inheritance chains (`(:A:D)`, D48): the one type under all of them that
/// `MATCH (n:A:D)` compiles to — the single widest type below every label. A
/// node of it carries every label written. Several such types: an error naming
/// them, since which one is meant is not written. None: `None`, and the caller
/// goes on as before (adopting a constraint's placeholder type, else refusing).
/// A label set on one chain, or with a label not yet declared, is not this
/// case (`None`).
fn existing_common_subtype(labels: &[String], gid: i32) -> Option<i32> {
    if labels.len() < 2 {
        return None;
    }
    let mut ids: Vec<i32> = Vec::with_capacity(labels.len());
    for name in labels {
        ids.push(try_type_id(gid, name)?);
    }
    if ids.iter().any(|c| ids.iter().all(|o| c == o || labeling::og_is_subtype(*c, *o))) {
        return None;
    }
    let tops = common_subtype_tops(&ids);
    match tops.as_slice() {
        [] => None,
        [t] => Some(*t),
        _ => error!(
            "the labels (:{}) are carried by nodes of several types ({}) — name the one \
             to create, e.g. (:{})",
            labels.join(":"),
            tops.iter().map(|t| crate::storage::type_name_of(*t)).collect::<Vec<_>>().join(", "),
            crate::storage::type_name_of(tops[0])
        ),
    }
}

/// The widest types under every type in `ids`: of the types that are a subtype
/// of each, those not under another such type. The rule `MATCH` uses for a
/// label set on different chains (`common_subtypes` in the Cypher compiler).
pub fn common_subtype_tops(ids: &[i32]) -> Vec<i32> {
    let Some((first, rest)) = ids.split_first() else { return Vec::new() };
    let common: Vec<i32> = labeling::og_subtypes(*first)
        .into_iter()
        .filter(|c| rest.iter().all(|o| c == o || labeling::og_is_subtype(*c, *o)))
        .collect();
    common
        .iter()
        .copied()
        .filter(|m| !common.iter().any(|c| c != m && labeling::og_is_subtype(*m, *c)))
        .collect()
}

/// Place an already-declared type under `parents`, if that is safe.
///
/// "Safe" is narrow on purpose:
///
///   * it is already a subtype of every parent — nothing to do;
///   * it has parents of its own — someone placed it deliberately, and moving
///     it would silently rewrite a hierarchy the author chose;
///   * it holds rows — a type's storage table is its own, but its inherited
///     columns come from its parents, so adopting a populated type would mean
///     backfilling. Refuse rather than half-do it.
///
/// What remains is the case this exists for: a root type with no instances,
/// which is what `CREATE CONSTRAINT` leaves behind.
fn adopt_if_unplaced(gid: i32, tid: i32, name: &str, parents: &[String]) {
    if parents.is_empty() {
        return;
    }
    let parent_ids: Vec<i32> = parents.iter().map(|p| type_id(gid, p)).collect();
    if parent_ids.iter().all(|p| *p == tid || labeling::og_is_subtype(tid, *p)) {
        return;
    }
    let has_parent = crate::spiu::one::<bool>(
        "SELECT true FROM og_catalog.type_parent WHERE type_id = $1 LIMIT 1",
        &[tid.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if has_parent {
        return;
    }

    let kind = type_kind(tid);
    let table = match kind {
        'e' => node_table(tid),
        'r' => edge_table(tid),
        // Attribute types have no storage and no instances to weigh.
        _ => return,
    };
    let occupied = crate::spiu::one::<bool>(
        &format!("SELECT true FROM {table} LIMIT 1"),
        &[],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if occupied {
        return;
    }
    if parent_ids.iter().any(|pid| type_kind(*pid) != kind) {
        return;
    }

    // The adopted type joins its new ancestors' union views and gains their
    // columns: lock those views and its own relations before the first DDL,
    // all at once (D37), and rebuild just those views afterwards. Before, the
    // adoption dropped every view of the graph after its DDL. The caller
    // (`resolve_or_create_label_set`) holds the catalog lock already.
    let mut view_tids = parent_ids.clone();
    view_tids.push(tid);
    let views = crate::cypher::views::begin_change(gid, &view_tids, &[tid], Vec::new());

    // A placeholder the constraint left behind (an inferred property, on a
    // type with no rows) may have a type other than the one the new parents
    // declare for the same name — `CREATE CONSTRAINT … REQUIRE d.id IS UNIQUE`
    // records `id` as text, the parent has it as int8. The write that follows
    // would retype the empty column anyway; doing it here lets the parents'
    // views be rebuilt in place now (D37) instead of failing to stack the two.
    let mut inherited: Vec<i32> = Vec::new();
    for pid in &parent_ids {
        for a in labeling::og_supertypes(*pid) {
            if !inherited.contains(&a) {
                inherited.push(a);
            }
        }
    }
    let settle: Vec<(String, String)> = if crate::storage::has_inferred_flag() {
        Spi::connect(|client| {
            client
                .select(
                    "SELECT DISTINCT ON (c.column_name) c.column_name, p.data_type
                       FROM og_catalog.property c
                       JOIN og_catalog.property p ON p.name = c.name AND p.type_id = ANY($2)
                      WHERE c.type_id = $1 AND c.inferred AND p.data_type <> c.data_type
                      ORDER BY c.column_name, p.type_id",
                    None,
                    &[tid.into(), inherited.into()],
                )
                .expect("placeholder lookup failed")
                .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
                .collect()
        })
    } else {
        Vec::new()
    };
    if !settle.is_empty() {
        // Nothing may read the columns while they change type: the views stop
        // reading this type's table first, then its alias view goes.
        crate::cypher::views::refresh_views_without(&views, &[tid]);
        drop_alias_view(name);
        for (col, to) in &settle {
            Spi::run(&format!("ALTER TABLE {table} ALTER COLUMN {col} TYPE {to} USING NULL"))
                .unwrap_or_else(|e| error!("could not settle {table}.{col} to {to}: {e}"));
            Spi::run_with_args(
                "UPDATE og_catalog.property SET data_type = $3 WHERE type_id = $1 AND column_name = $2",
                &[tid.into(), col.clone().into(), to.clone().into()],
            )
            .expect("placeholder retype failed");
        }
        crate::temporal::sync_history(tid);
        ensure_alias_view(tid, name, &table);
    }

    for pid in parent_ids {
        Spi::run_with_args(
            "INSERT INTO og_catalog.type_parent (type_id, parent_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
            &[tid.into(), pid.into()],
        )
        .expect("parent insert failed");
        copy_inherited_properties(pid, tid, &table);
    }
    // Subtype tests read the nested-set intervals in `og_catalog.type_label`,
    // not `type_parent` directly. Without this the edge exists and
    // `og_is_subtype` still says no — the adoption would look like it did
    // nothing at all.
    labeling::relabel_graph_keep_views(gid);
    labeling::record_schema_version(gid, &format!("adopt {name} under {}", parents.join(":")));
    crate::cypher::views::refresh_views(&views);
    log!("type '{name}' adopted under ({}) on first labelled write", parents.join(":"));
}

/// Nearest type names by edit distance — feeds spec 008 FR-008 (correctable
/// errors). Computed in Rust so the extension does not depend on
/// `fuzzystrmatch` being installed.
pub fn nearest_type_names(gid: i32, name: &str) -> Vec<String> {
    let all: Vec<String> = Spi::connect(|client| {
        client
            .select(
                "SELECT name FROM og_catalog.type WHERE graph_id = $1",
                None,
                &[gid.into()],
            )
            .map(|rows| rows.filter_map(|r| r.get::<String>(1).ok().flatten()).collect())
            .unwrap_or_default()
    });
    let target = name.to_ascii_lowercase();
    let mut scored: Vec<(usize, String)> = all
        .into_iter()
        .map(|n| (edit_distance(&n.to_ascii_lowercase(), &target), n))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    // Only suggest names that are plausibly what the caller meant.
    let cutoff = (target.chars().count() / 2).max(2);
    scored
        .into_iter()
        .filter(|(d, _)| *d <= cutoff)
        .take(3)
        .map(|(_, n)| n)
        .collect()
}

/// Levenshtein distance, two-row variant.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

pub fn type_kind(tid: i32) -> char {
    crate::spiu::one::<String>(
        "SELECT kind::text FROM og_catalog.type WHERE type_id = $1",
        &[tid.into()],
    )
    .expect("kind lookup failed")
    .and_then(|s| s.chars().next())
    .unwrap_or_else(|| error!("type {tid} does not exist"))
}

// --------------------------------------------------------------------------
// Graph / type creation
// --------------------------------------------------------------------------

#[pg_extern]
fn og_create_graph(name: &str) -> i32 {
    if let Some(existing) = crate::spiu::one::<i32>(
        "SELECT graph_id FROM og_catalog.graph WHERE name = $1",
        &[name.into()],
    )
    .expect("graph lookup failed")
    {
        return existing;
    }
    let gid = crate::spiu::one_mut::<i32>(
        "INSERT INTO og_catalog.graph (graph_id, name)
         VALUES (nextval('og_catalog.graph_id_seq')::int4, $1) RETURNING graph_id",
        &[name.into()],
    )
    .expect("graph insert failed")
    .unwrap();
    labeling::bump_schema_version(gid, "create graph");
    gid
}

/// Drop a graph and everything stored under it.
///
/// Deleting the `graph` row cascades through the catalog, but most of what a
/// graph leaves behind is not reachable by a foreign key: the shared registries
/// in `og_data` carry no FK (they are the hottest write path), history tables
/// do not depend on the storage table they copy, action functions only have a
/// catalog row pointing at them, and grants and settings record the graph by
/// **name** — so a graph recreated under the same name would inherit them.
/// Each of those is removed here explicitly (docs/06_data/11, SV-01).
///
/// `og_data.og_history` (spec 008) is left alone, as `og_drop_type` leaves it:
/// it is the record of who wrote what, keyed by entity id, and outlives the
/// entity on purpose.
#[pg_extern]
fn og_drop_graph(name: &str) {
    let gid = graph_id(name);
    // The ids are the only handle on most of what is removed below, and the
    // catalog rows that hold them go last — so read them first.
    let tids: Vec<i32> = Spi::connect(|client| {
        client
            .select(
                "SELECT type_id FROM og_catalog.type WHERE graph_id = $1 ORDER BY type_id",
                None,
                &[gid.into()],
            )
            .expect("type lookup failed")
            .filter_map(|r| r.get::<i32>(1).ok().flatten())
            .collect()
    });

    // Generated union views of an abstract type with no concrete descendant
    // depend on no storage table, so dropping the tables would not take them.
    crate::cypher::views::drop_views_for_graph(gid);
    purge_types(name, &tids);

    // Action functions: the catalog row cascades, the function would not.
    let action_fns: Vec<String> = Spi::connect(|client| {
        client
            .select(
                "SELECT fn_name FROM og_catalog.action WHERE graph_id = $1 AND fn_name <> ''",
                None,
                &[gid.into()],
            )
            .expect("action lookup failed")
            .filter_map(|r| r.get::<String>(1).ok().flatten())
            .collect()
    });
    for f in action_fns {
        Spi::run(&format!(
            "DROP FUNCTION IF EXISTS og_action.{}(jsonb)",
            crate::spiu::ident(&f)
        ))
        .unwrap_or_else(|e| error!("could not drop action function og_action.{f}: {e}"));
    }

    // Recorded by name or by a bare graph_id without a foreign key.
    Spi::run_with_args("DELETE FROM og_catalog.grantee WHERE graph = $1", &[name.into()])
        .expect("grantee cleanup failed");
    Spi::run_with_args(
        "DELETE FROM og_catalog.schema_version WHERE graph_id = $1",
        &[gid.into()],
    )
    .expect("schema version cleanup failed");
    Spi::run_with_args(
        "DELETE FROM og_data.og_triple_overflow WHERE graph_id = $1",
        &[gid.into()],
    )
    .expect("triple overflow cleanup failed");

    // A role names its player type through a foreign key with no cascade, and
    // the cascade from `graph` removes types in an order of its own: a player
    // type that goes before the relation naming it fails the whole delete.
    Spi::run_with_args(
        "DELETE FROM og_catalog.role WHERE rel_type_id = ANY($1)",
        &[tids.to_vec().into()],
    )
    .expect("role cleanup failed");

    Spi::run_with_args("DELETE FROM og_catalog.graph WHERE graph_id = $1", &[gid.into()])
        .expect("graph delete failed");
}

/// The type bits of an identifier column, as a SQL expression — what
/// `og_id_type()` computes, spelled out so a scan over a whole registry does
/// not pay a function call per row.
pub fn id_type_sql(col: &str) -> String {
    format!(
        "(({col} >> {}) & {})::int4",
        crate::id::TYPE_SHIFT,
        crate::id::TYPE_MASK
    )
}

/// `pg_class.relkind` of a relation, or `None` when it does not exist.
fn relkind(rel: &str) -> Option<char> {
    crate::spiu::one::<String>(
        "SELECT c.relkind::text FROM pg_class c WHERE c.oid = to_regclass($1)",
        &[rel.into()],
    )
    .expect("relation lookup failed")
    .and_then(|s| s.chars().next())
}

/// Drop a type's relation, whatever it currently is.
///
/// A type's storage is a table until it is mapped onto rows that live
/// elsewhere, and then it is a view (`fabric::map_relation`, `og_map_table`).
/// `DROP TABLE` on a view is an error, not a no-op, so asking first is what
/// lets a graph holding a virtual type be dropped at all.
fn drop_relation(rel: &str) {
    let what = match relkind(rel) {
        None => return,
        Some('v') => "VIEW",
        Some('m') => "MATERIALIZED VIEW",
        Some('f') => "FOREIGN TABLE",
        Some(_) => "TABLE",
    };
    Spi::run(&format!("DROP {what} IF EXISTS {rel} CASCADE"))
        .unwrap_or_else(|e| error!("failed to drop {rel}: {e}"));
}

/// Edges of types **outside** `tids` with an endpoint of a type inside it.
fn count_reaching_edges(tids: &[i32]) -> i64 {
    crate::spiu::one::<i64>(
        &format!(
            "SELECT count(*) FROM og_data.og_edge e
              WHERE e.type_id <> ALL($1) AND ({} = ANY($1) OR {} = ANY($1))",
            id_type_sql("e.src"),
            id_type_sql("e.dst")
        ),
        &[tids.to_vec().into()],
    )
    .expect("reaching edge count failed")
    .unwrap_or(0)
}

/// Remove the edges of other types that end on a node of `tids`, the way
/// `storage::delete_edge_inner` removes one edge — adjacency on the surviving
/// end, typed row, registry row, role players — but one statement per step
/// rather than several per edge. A type with a million nodes would otherwise
/// cost several million SPI round trips here.
///
/// The node side needs nothing: its segments are deleted wholesale with the
/// type (`purge_types`).
fn detach_reaching_edges(tids: &[i32]) {
    let ids = tids.to_vec();
    let etypes: Vec<i32> = Spi::connect(|client| {
        client
            .select(
                &format!(
                    "SELECT DISTINCT e.type_id FROM og_data.og_edge e
                      WHERE e.type_id <> ALL($1) AND ({} = ANY($1) OR {} = ANY($1))",
                    id_type_sql("e.src"),
                    id_type_sql("e.dst")
                ),
                None,
                &[ids.clone().into()],
            )
            .expect("reaching edge lookup failed")
            .filter_map(|r| r.get::<i32>(1).ok().flatten())
            .collect()
    });
    if etypes.is_empty() {
        return;
    }

    // 1. Splice the doomed edges out of the surviving endpoint's segments.
    //    Those segments are found by their primary-key prefix (src, etype, dir)
    //    from the doomed edges themselves; the arrays are rebuilt in order
    //    without the doomed entries, and a segment left empty is deleted, as
    //    `adjacency::remove` does. Must run while the og_edge rows still exist.
    Spi::run_with_args(
        &format!(
            "WITH doomed AS (
                 SELECT e.id, e.type_id, e.src, e.dst FROM og_data.og_edge e
                  WHERE e.type_id = ANY($2) AND ({es} = ANY($1) OR {ed} = ANY($1))
             ),
             ends AS (
                 SELECT d.src AS node, d.type_id AS etype, 'o'::\"char\" AS dir
                   FROM doomed d WHERE {ds} <> ALL($1)
                 UNION
                 SELECT d.dst, d.type_id, 'i'::\"char\"
                   FROM doomed d WHERE {dd} <> ALL($1)
             ),
             kept AS (
                 SELECT a.src, a.etype, a.dir, a.seq,
                        COALESCE(array_agg(u.nbr ORDER BY u.ord) FILTER (WHERE g.id IS NULL),
                                 '{{}}'::int8[]) AS nbr,
                        COALESCE(array_agg(u.eid ORDER BY u.ord) FILTER (WHERE g.id IS NULL),
                                 '{{}}'::int8[]) AS eid
                   FROM og_data.og_adj a
                   JOIN ends x ON x.node = a.src AND x.etype = a.etype AND x.dir = a.dir
                   CROSS JOIN LATERAL unnest(a.nbr, a.eid) WITH ORDINALITY AS u(nbr, eid, ord)
                   LEFT JOIN doomed g ON g.id = u.eid
                  GROUP BY a.src, a.etype, a.dir, a.seq
                 HAVING bool_or(g.id IS NOT NULL)
             ),
             emptied AS (
                 DELETE FROM og_data.og_adj a USING kept k
                  WHERE a.src = k.src AND a.etype = k.etype AND a.dir = k.dir AND a.seq = k.seq
                    AND cardinality(k.eid) = 0
             )
             UPDATE og_data.og_adj a
                SET nbr = k.nbr, eid = k.eid, n = cardinality(k.eid)
               FROM kept k
              WHERE a.src = k.src AND a.etype = k.etype AND a.dir = k.dir AND a.seq = k.seq
                AND cardinality(k.eid) > 0",
            es = id_type_sql("e.src"),
            ed = id_type_sql("e.dst"),
            ds = id_type_sql("d.src"),
            dd = id_type_sql("d.dst"),
        ),
        &[ids.clone().into(), etypes.clone().into()],
    )
    .unwrap_or_else(|e| error!("could not detach adjacency of reaching edges: {e}"));

    // 2. The typed rows. A plain DELETE, so history and temporal triggers on
    //    those tables record the removal like any other.
    for et in &etypes {
        let Some(table) = storage_table(*et) else { continue };
        if !matches!(relkind(&table), Some('r' | 'p')) {
            continue;
        }
        Spi::run_with_args(
            &format!(
                "DELETE FROM {table} WHERE {} = ANY($1) OR {} = ANY($1)",
                id_type_sql("src"),
                id_type_sql("dst")
            ),
            &[ids.clone().into()],
        )
        .unwrap_or_else(|e| error!("could not delete reaching edges from {table}: {e}"));
    }

    // 3. Registry rows, and the role players hanging off them.
    Spi::run_with_args(
        &format!(
            "WITH gone AS (
                 DELETE FROM og_data.og_edge e
                  WHERE e.type_id = ANY($2) AND ({} = ANY($1) OR {} = ANY($1))
                 RETURNING e.id
             )
             DELETE FROM og_data.og_role_player rp USING gone WHERE rp.edge_id = gone.id",
            id_type_sql("e.src"),
            id_type_sql("e.dst")
        ),
        &[ids.into(), etypes.into()],
    )
    .unwrap_or_else(|e| error!("could not delete reaching edges: {e}"));
}

/// Remove everything stored under `tids` short of their catalog rows: edges of
/// other types ending on them, storage and history relations, and every
/// registry row whose identifier carries one of these types.
///
/// The catalog rows must still exist while this runs. Row-level security on
/// the registries (`og_type_priv` in access.sql) treats a type whose storage is
/// gone as deletable but a type that is not in the catalog at all as not —
/// so for anyone but the owner, deleting the type first would leave its rows
/// silently in place.
fn purge_types(graph: &str, tids: &[i32]) {
    if tids.is_empty() {
        return;
    }
    let ids = tids.to_vec();
    detach_reaching_edges(&ids);

    for &tid in tids {
        if let Some(table) = storage_table(tid) {
            drop_relation(&table);
        }
        // `h_<tid>` is created `LIKE` the storage table, not from it, so the
        // CASCADE above does not reach it (temporal::enable_table).
        drop_relation(&format!("og_data.h_{tid}"));
    }

    // Identifiers embed their type, so "belongs to one of these types" is a
    // bit test even where the row itself records no type.
    let by_id = |col: &str| format!("{} = ANY($1)", id_type_sql(col));
    let statements = [
        "DELETE FROM og_data.og_node WHERE type_id = ANY($1)".to_string(),
        "DELETE FROM og_data.og_edge WHERE type_id = ANY($1)".to_string(),
        // Segments of these relation types, and every segment *of* these
        // nodes — the latter hold edges of other types that
        // `detach_reaching_edges` has just removed. One scan for both: there is
        // no index on `etype` (DATA-03).
        format!("DELETE FROM og_data.og_adj WHERE etype = ANY($1) OR {}", by_id("src")),
        "DELETE FROM og_data.og_id_alloc WHERE type_id = ANY($1)".to_string(),
        format!(
            "DELETE FROM og_data.og_role_player
              WHERE {} OR {}
                 OR role_id IN (SELECT role_id FROM og_catalog.role WHERE rel_type_id = ANY($1))",
            by_id("edge_id"),
            by_id("player_id")
        ),
        format!("DELETE FROM og_data.og_embedding_state WHERE {}", by_id("entity_id")),
        format!("DELETE FROM og_data.og_source WHERE {}", by_id("entity_id")),
        format!("DELETE FROM og_data.og_iri WHERE {}", by_id("entity_id")),
    ];
    for sql in &statements {
        Spi::run_with_args(sql, &[ids.clone().into()])
            .unwrap_or_else(|e| error!("type cleanup failed ({sql}): {e}"));
    }

    // `og_enable_history` records its switch by graph and type *name*. Left
    // behind, it would turn capture back on for a type recreated under the
    // same name (`inherit_history_capture`).
    Spi::run_with_args(
        "DELETE FROM og_catalog.setting
          WHERE key IN (SELECT 'history.' || $1 || '.' || t.name
                          FROM og_catalog.type t WHERE t.type_id = ANY($2))",
        &[graph.into(), ids.into()],
    )
    .expect("history setting cleanup failed");
}

/// Declare a type.
///
/// * `kind` — `entity` | `relation` | `attribute`
/// * `parents` — supertypes; multiple entries make this multiple inheritance
///
/// Creates the backing storage table and re-labels the hierarchy.
#[pg_extern]
fn og_create_type(
    graph: &str,
    name: &str,
    kind: &str,
    parents: default!(Vec<Option<String>>, "'{}'"),
    is_abstract: default!(bool, false),
) -> i32 {
    let parent_names: Vec<String> = parents.into_iter().flatten().collect();
    create_type_inner(graph, name, kind, &parent_names, is_abstract)
}

/// The body of `og_create_type`, callable from Rust. The Cypher write path
/// needs it: Neo4j creates a label the first time it is written, and a graph
/// that refuses to do the same cannot stand in for one.
pub fn create_type_inner(
    graph: &str,
    name: &str,
    kind: &str,
    parents: &[String],
    is_abstract: bool,
) -> i32 {
    let gid = graph_id(graph);
    // Serialise catalog mutation for this graph before looking: the existence
    // check and the insert have to be one step. Two writers creating the first
    // node of the same label otherwise both see "absent" and both insert, and
    // two writers creating *different* labels both relabel the whole graph and
    // collide on `type_label_pkey`. Cypher creates labels on first write, so
    // any parallel ingestion hits this — the legacy analyzer did, halfway
    // through loading an AST.
    labeling::lock_graph_catalog(gid);
    if try_type_id(gid, name).is_some() {
        error!("type '{name}' already exists in graph '{graph}'");
    }
    let k = match kind.to_ascii_lowercase().as_str() {
        "entity" | "e" | "node" => 'e',
        "relation" | "r" | "rel" | "edge" => 'r',
        "attribute" | "a" | "attr" => 'a',
        other => error!("unknown type kind '{other}' (entity | relation | attribute)"),
    };

    let parent_ids: Vec<i32> = parents
        .iter()
        .map(|p| {
            let pid = type_id(gid, p);
            let pk = type_kind(pid);
            if pk != k {
                error!("type '{name}' ({kind}) cannot inherit from '{p}' of kind '{pk}'");
            }
            pid
        })
        .collect();

    // The new type joins the union views of its ancestors. Lock them (and
    // their build locks) before any DDL, all at once (D27); a root type
    // touches no existing view at all.
    let ancestor_tids: Vec<i32> = {
        let mut v: Vec<i32> = Vec::new();
        for pid in &parent_ids {
            for a in labeling::og_supertypes(*pid) {
                if !v.contains(&a) {
                    v.push(a);
                }
            }
        }
        v
    };
    let ancestor_views = crate::cypher::views::affected_views(&ancestor_tids);
    crate::catalog::schema_lock::lock_all_or_nothing(&crate::cypher::views::view_needs(&ancestor_views));

    let tid = crate::spiu::one_mut::<i32>(
        "INSERT INTO og_catalog.type (type_id, graph_id, name, kind, is_abstract)
         VALUES (nextval('og_catalog.type_id_seq')::int4, $1, $2, $3::text::\"char\", $4)
         RETURNING type_id",
        &[gid.into(), name.into(), k.to_string().into(), is_abstract.into()],
    )
    .expect("type insert failed")
    .unwrap();

    for pid in &parent_ids {
        Spi::run_with_args(
            "INSERT INTO og_catalog.type_parent (type_id, parent_id) VALUES ($1, $2)",
            &[tid.into(), (*pid).into()],
        )
        .expect("parent insert failed");
    }

    // Storage table. Abstract types get none — they are never instantiated.
    if !is_abstract && k != 'a' {
        let table = if k == 'e' { node_table(tid) } else { edge_table(tid) };
        let base = if k == 'e' {
            format!("CREATE TABLE {table} (id int8 PRIMARY KEY, __ext jsonb)")
        } else {
            format!(
                "CREATE TABLE {table} (id int8 PRIMARY KEY, src int8 NOT NULL, \
                 dst int8 NOT NULL, __ext jsonb)"
            )
        };
        Spi::run(&base).expect("type table creation failed");
        crate::catalog::privileges::apply_to_table(tid, &table);
        // A view named after the type. The physical table is `n_<type_id>`
        // because a type can be renamed in constant time and its identifier
        // must not move; the cost is that `\dt` shows `n_45` and nothing about
        // MeetingRoom. This view puts the name back where a person looking at
        // the database can find it. It is a view, so it costs nothing to keep.
        ensure_alias_view(tid, name, &table);
        if k == 'r' {
            Spi::run(&format!("CREATE INDEX ON {table} (src)")).expect("index failed");
            Spi::run(&format!("CREATE INDEX ON {table} (dst)")).expect("index failed");
        }
        Spi::run_with_args(
            "UPDATE og_catalog.type SET storage_table = $2 WHERE type_id = $1",
            &[tid.into(), table.clone().into()],
        )
        .expect("storage_table update failed");

        // Inherited properties become columns on the child table too.
        for pid in &parent_ids {
            copy_inherited_properties(*pid, tid, &table);
        }
    }

    Spi::run_with_args(
        "INSERT INTO og_data.og_id_alloc (type_id, next_id) VALUES ($1, 1)
         ON CONFLICT DO NOTHING",
        &[tid.into()],
    )
    .expect("id alloc init failed");

    // Only the ancestors' views change; the graph's other views stay where
    // readers are using them (D27).
    labeling::relabel_graph_keep_views(gid);

    // Settings declared on an ancestor reach a subtype created later: the
    // labels above are what make the ancestry visible, so this comes after.
    if !is_abstract && k != 'a' {
        if crate::security::inherits_stamping(tid) {
            if let Some(table) = storage_table(tid) {
                crate::security::stamp_table(&table);
            }
        }
        if crate::temporal::is_temporal(tid) {
            crate::temporal::enable_table(tid);
        }
        inherit_history_capture(graph, tid);
        crate::security::replay_write_grants(tid);
    }
    crate::cypher::views::refresh_views(&ancestor_views);
    tid
}

/// `og_enable_history` on an ancestor covers a subtype created afterwards.
fn inherit_history_capture(graph: &str, tid: i32) {
    let on = crate::spiu::one::<bool>(
        "SELECT true FROM og_catalog.setting s
           JOIN og_catalog.type t ON s.key = 'history.' || $1 || '.' || t.name
          WHERE t.type_id = ANY($2) AND s.value = 'on' LIMIT 1",
        &[graph.into(), labeling::og_supertypes(tid).into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if let (true, Some(table)) = (on, storage_table(tid)) {
        Spi::run(&format!(
            "CREATE OR REPLACE TRIGGER og_hist_{tid}
               AFTER INSERT OR UPDATE OR DELETE ON {table}
               FOR EACH ROW EXECUTE FUNCTION og_capture_history()"
        ))
        .unwrap_or_else(|e| error!("failed to enable history on {table}: {e}"));
    }
}

pub fn copy_inherited_properties(parent: i32, child: i32, child_table: &str) {
    let props: Vec<(String, String, String, bool, bool)> = Spi::connect(|client| {
        client
            .select(
                "WITH RECURSIVE anc(type_id) AS (
                     SELECT $1
                     UNION
                     SELECT tp.parent_id FROM og_catalog.type_parent tp JOIN anc ON anc.type_id = tp.type_id
                 )
                 SELECT p.name, p.data_type, p.column_name, p.required, p.is_key
                   FROM og_catalog.property p JOIN anc ON anc.type_id = p.type_id",
                None,
                &[parent.into()],
            )
            .expect("inherited property lookup failed")
            .map(|r| {
                (
                    r.get::<String>(1).unwrap().unwrap(),
                    r.get::<String>(2).unwrap().unwrap(),
                    r.get::<String>(3).unwrap().unwrap(),
                    r.get::<bool>(4).unwrap().unwrap_or(false),
                    r.get::<bool>(5).unwrap().unwrap_or(false),
                )
            })
            .collect()
    });
    for (name, dtype, col, required, is_key) in props {
        Spi::run(&format!("ALTER TABLE {child_table} ADD COLUMN IF NOT EXISTS {col} {dtype}"))
            .expect("inherited column add failed");
        if required {
            Spi::run(&format!("ALTER TABLE {child_table} ALTER COLUMN {col} SET NOT NULL")).ok();
        }
        if is_key {
            Spi::run(&format!("CREATE UNIQUE INDEX ON {child_table} ({col})")).ok();
        }
        Spi::run_with_args(
            "INSERT INTO og_catalog.property
                (prop_id, type_id, name, data_type, column_name, required, is_key)
             VALUES (nextval('og_catalog.property_id_seq')::int4, $1, $2, $3, $4, $5, $6)
             ON CONFLICT (type_id, name) DO NOTHING",
            &[
                child.into(),
                name.into(),
                dtype.into(),
                col.into(),
                required.into(),
                is_key.into(),
            ],
        )
        .expect("inherited property record failed");
    }
    // A copy is as inferred as the declaration it copies (D12: only an
    // inferred column may be retyped by a write). Skipped on a catalog that
    // has not been migrated to carry the flag.
    if crate::storage::has_inferred_flag() {
        Spi::run_with_args(
            "UPDATE og_catalog.property c SET inferred = true
              WHERE c.type_id = $2 AND c.inferred IS DISTINCT FROM true
                AND EXISTS (SELECT 1 FROM og_catalog.property p
                             WHERE p.type_id = ANY($1) AND p.name = c.name AND p.inferred)",
            &[labeling::og_supertypes(parent).into(), child.into()],
        )
        .expect("inherited property flag failed");
    }
}

/// Declare a property. Optional properties are added without rewriting existing
/// rows (PostgreSQL 11+ fast default) — spec 002 SC-004.
#[pg_extern]
fn og_add_property(
    graph: &str,
    type_name: &str,
    prop: &str,
    data_type: &str,
    required: default!(bool, false),
    is_key: default!(bool, false),
) {
    let gid = graph_id(graph);
    // The look and the change are one step per graph (D27): two sessions
    // adding the same property both saw it absent and the loser failed on
    // `property_type_id_name_key`.
    labeling::lock_graph_catalog(gid);
    let tid = type_id(gid, type_name);
    let dtype = map_data_type(data_type);
    let col = column_name(prop);

    // Declaring what is already declared, exactly as it is, changes nothing —
    // so a second session declaring the same property is not an error.
    if let Some((dt, req, key)) = Spi::connect(|client| {
        client
            .select(
                "SELECT data_type, coalesce(required, false), coalesce(is_key, false)
                   FROM og_catalog.property WHERE type_id = $1 AND name = $2",
                Some(1),
                &[tid.into(), prop.into()],
            )
            .ok()
            .and_then(|mut r| r.next())
            .and_then(|r| Some((r.get::<String>(1).ok()??, r.get::<bool>(2).ok()??, r.get::<bool>(3).ok()??)))
    }) {
        if dt == dtype && req == required && key == is_key {
            return;
        }
        error!(
            "property '{prop}' already exists on '{type_name}' as {dt}{}{}; \
             it cannot be declared again as {dtype}{}{}",
            if req { " required" } else { "" },
            if key { " key" } else { "" },
            if required { " required" } else { "" },
            if is_key { " key" } else { "" },
        );
    }

    // Every relation this change alters or rebuilds, locked all at once before
    // the first DDL statement (D27): the type tables of the type and its
    // subtypes, their history tables and alias views, and the union views of
    // every type above them.
    let subs = labeling::og_subtypes(tid);
    let views = crate::cypher::views::affected_views(&subs);
    let mut needs = crate::cypher::views::view_needs(&views);
    for sub in &subs {
        if let Some(sub_name) = try_type_name(*sub) {
            needs.push(crate::catalog::schema_lock::Need::Relation(alias_view_name(&sub_name)));
        }
        if let Some(table) = storage_table(*sub) {
            if let Some(h) = crate::temporal::history_table(&table) {
                needs.push(crate::catalog::schema_lock::Need::Relation(h));
            }
            needs.push(crate::catalog::schema_lock::Need::Relation(table));
        }
    }
    crate::catalog::schema_lock::lock_all_or_nothing(&needs);

    if required {
        // Relation instances live in og_edge, not og_node; counting only nodes
        // let a required property onto a relation type with edges in it.
        let n = crate::spiu::one::<i64>(
            "SELECT (SELECT count(*) FROM og_data.og_node WHERE type_id = ANY($1))
                  + (SELECT count(*) FROM og_data.og_edge WHERE type_id = ANY($1))",
            &[labeling::og_subtypes(tid).into()],
        )
        .expect("count failed")
        .unwrap_or(0);
        if n > 0 {
            error!(
                "cannot add required property '{prop}' to '{type_name}': {n} existing instance(s) \
                 would violate it. add it as optional, backfill, then tighten."
            );
        }
    }

    Spi::run_with_args(
        "INSERT INTO og_catalog.property
            (prop_id, type_id, name, data_type, column_name, required, is_key)
         VALUES (nextval('og_catalog.property_id_seq')::int4, $1, $2, $3, $4, $5, $6)",
        &[tid.into(), prop.into(), dtype.clone().into(), col.clone().into(), required.into(), is_key.into()],
    )
    .expect("property insert failed");

    // Apply to this type and every descendant (inheritance is by column copy).
    for sub in labeling::og_subtypes(tid) {
        if let Some(table) = storage_table(sub) {
            Spi::run(&format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {col} {dtype}"))
                .expect("column add failed");
            if required {
                Spi::run(&format!("ALTER TABLE {table} ALTER COLUMN {col} SET NOT NULL"))
                    .expect("not-null failed");
            }
            // Values written before the property was declared live in the
            // extension payload. Declaring the property has to bring them into
            // the column, or an index built on it would see nothing — which is
            // exactly what "write first, index later" produces, and that is the
            // ordinary order for an application coming from a schemaless graph.
            Spi::run(&format!(
                "UPDATE {table} SET {col} = (__ext ->> {}) ::{dtype}, __ext = __ext - {} \
                  WHERE __ext ? {}",
                crate::cypher::compile::sql_str(prop),
                crate::cypher::compile::sql_str(prop),
                crate::cypher::compile::sql_str(prop),
            ))
            .unwrap_or_else(|e| {
                error!("failed to move existing '{prop}' values into its column: {e}")
            });

            if is_key {
                Spi::run(&format!(
                    "CREATE UNIQUE INDEX IF NOT EXISTS uq_{sub}_{col} ON {table} ({col})"
                ))
                .expect("unique index failed");
            }
            crate::temporal::sync_history(sub);
            if sub != tid {
                Spi::run_with_args(
                    "INSERT INTO og_catalog.property
                        (prop_id, type_id, name, data_type, column_name, required, is_key)
                     VALUES (nextval('og_catalog.property_id_seq')::int4, $1, $2, $3, $4, $5, $6)
                     ON CONFLICT (type_id, name) DO NOTHING",
                    &[sub.into(), prop.into(), dtype.clone().into(), col.clone().into(),
                      required.into(), is_key.into()],
                )
                .expect("descendant property record failed");
            }
        }
    }
    // A view freezes its column list when it is created, so the type's
    // human-readable view has to be rebuilt whenever the type gains a column —
    // otherwise `og_data."Room"` keeps showing the shape it had on day one.
    for sub in labeling::og_subtypes(tid) {
        if let (Some(table), Some(sub_name)) = (storage_table(sub), try_type_name(sub)) {
            ensure_alias_view(sub, &sub_name, &table);
        }
        // A grant on "every property" of a type covers this column too.
        crate::security::replay_write_grants(sub);
    }
    // Rebuild the views that select the new column in place rather than
    // dropping every view of the graph (D27).
    labeling::record_schema_version(gid, &format!("add property {type_name}.{prop}"));
    crate::cypher::views::refresh_views(&views);
}

/// Create a secondary index on a declared property (spec 001 FR-016).
///
/// No union view changes: an index is not part of any view's definition. The
/// tables are locked `SHARE` (what `CREATE INDEX` takes) all at once before
/// the first index is built, under the catalog lock (D37) — so readers carry
/// on, and a writer holding one subtype's table while wanting another's cannot
/// close a cycle with a build holding the other. Before, it dropped every view
/// of the graph after building, which deadlocked with readers and left a
/// reader that had just compiled a view name with "relation does not exist".
#[pg_extern]
fn og_create_index(graph: &str, type_name: &str, prop: &str) {
    let gid = graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let tid = type_id(gid, type_name);
    let col = column_name(prop);
    let tables: Vec<(i32, String)> =
        labeling::og_subtypes(tid).into_iter().filter_map(|sub| storage_table(sub).map(|t| (sub, t))).collect();
    crate::catalog::schema_lock::lock_all_or_nothing(
        &tables.iter().map(|(_, t)| crate::catalog::schema_lock::Need::Shared(t.clone())).collect::<Vec<_>>(),
    );
    for (sub, table) in &tables {
        Spi::run(&format!("CREATE INDEX IF NOT EXISTS ix_{sub}_{col} ON {table} ({col})"))
            .expect("index creation failed");
    }
    labeling::record_schema_version(gid, &format!("create index {type_name}.{prop}"));
}

pub fn storage_table(tid: i32) -> Option<String> {
    crate::spiu::one::<String>(
        "SELECT storage_table FROM og_catalog.type WHERE type_id = $1",
        &[tid.into()],
    )
    .expect("storage_table lookup failed")
}

/// Declare a role on a relation type — spec 002 FR-004..FR-006.
#[pg_extern]
fn og_add_role(
    graph: &str,
    rel_type: &str,
    role: &str,
    player_type: Option<&str>,
    ordinal: i32,
    card_min: default!(i32, 0),
    card_max: default!(Option<i32>, "NULL"),
) {
    let gid = graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let rid = type_id(gid, rel_type);
    if type_kind(rid) != 'r' {
        error!("'{rel_type}' is not a relation type; roles only exist on relations");
    }
    let player = player_type.map(|p| type_id(gid, p));
    Spi::run_with_args(
        "INSERT INTO og_catalog.role
            (role_id, rel_type_id, name, player_type_id, ordinal, card_min, card_max)
         VALUES (nextval('og_catalog.role_id_seq')::int4, $1, $2, $3, $4, $5, $6)
         ON CONFLICT (rel_type_id, name) DO UPDATE
            SET player_type_id = EXCLUDED.player_type_id,
                ordinal = EXCLUDED.ordinal,
                card_min = EXCLUDED.card_min,
                card_max = EXCLUDED.card_max",
        &[rid.into(), role.into(), player.into(), ordinal.into(), card_min.into(), card_max.into()],
    )
    .expect("role insert failed");
    // Catalog rows only: no union view reads roles, so none is touched (D37).
    labeling::record_schema_version(gid, &format!("add role {rel_type}.{role}"));
}

/// Declare a relation characteristic driving inference — spec 002 FR-027.
#[pg_extern]
fn og_add_rule(
    graph: &str,
    rel_type: &str,
    characteristic: &str,
    target_type: default!(Option<&str>, "NULL"),
) {
    let gid = graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let rid = type_id(gid, rel_type);
    let c = characteristic.to_ascii_lowercase();
    if !["transitive", "symmetric", "reflexive", "inverse"].contains(&c.as_str()) {
        error!("unknown characteristic '{characteristic}' (transitive|symmetric|reflexive|inverse)");
    }
    if c == "inverse" && target_type.is_none() {
        error!("characteristic 'inverse' requires a target relation type");
    }
    let target = target_type.map(|t| type_id(gid, t));
    Spi::run_with_args(
        "INSERT INTO og_catalog.rule (rule_id, rel_type_id, characteristic, target_type_id)
         VALUES (nextval('og_catalog.rule_id_seq')::int4, $1, $2, $3)
         ON CONFLICT DO NOTHING",
        &[rid.into(), c.into(), target.into()],
    )
    .expect("rule insert failed");
    labeling::record_schema_version(gid, &format!("add rule on {rel_type}"));
}

/// Drop a type. Refuses when instances exist unless `cascade` — spec 002 FR-024.
#[pg_extern]
fn og_drop_type(graph: &str, name: &str, cascade: default!(bool, false)) {
    let gid = graph_id(graph);
    labeling::lock_graph_catalog(gid);
    let tid = type_id(gid, name);
    let subs = labeling::og_subtypes(tid);
    let n = crate::spiu::one::<i64>(
        "SELECT (SELECT count(*) FROM og_data.og_node WHERE type_id = ANY($1))
              + (SELECT count(*) FROM og_data.og_edge WHERE type_id = ANY($1))",
        &[subs.clone().into()],
    )
    .expect("instance count failed")
    .unwrap_or(0);
    if n > 0 && !cascade {
        error!("type '{name}' has {n} instance(s) (including subtypes). pass cascade => true to remove them");
    }
    // Edges of *other* types that end here go with the type — left in place
    // they point at nothing and no check found them (SV-02). For a stored type
    // they only exist alongside instances, so the count above already refused;
    // a virtual type has no instances here and can still have stored edges
    // hanging off its rows, and those are data the caller should be told about.
    if !cascade {
        let reaching = count_reaching_edges(&subs);
        if reaching > 0 {
            error!(
                "type '{name}' has {reaching} relationship(s) of other types ending on it. \
                 pass cascade => true to remove them"
            );
        }
    }
    // The ancestors' union views stack the doomed tables. Dropping a table
    // `CASCADE` used to take those views along, and then the relabel dropped
    // every other view of the graph too. Now (D37): lock the views and the
    // doomed relations all at once, rebuild the ancestors' views in place
    // without the doomed types (same OIDs, no dependency left on the tables),
    // and only then drop the tables. The doomed types' own views go with them.
    let views = crate::cypher::views::begin_change(gid, &subs, &subs, crate::cypher::views::rls_registry_needs(&subs));
    let (doomed, kept): (Vec<(i32, bool)>, Vec<(i32, bool)>) = views.into_iter().partition(|(t, _)| subs.contains(t));
    for (t, e) in doomed {
        let v = if e { crate::cypher::views::edge_view(t) } else { crate::cypher::views::node_view(t) };
        Spi::run(&format!("DROP VIEW IF EXISTS {v} CASCADE")).ok();
    }
    crate::cypher::views::refresh_views_without(&kept, &subs);
    // `og_data.og_history` rows are kept: it is the change record keyed by
    // entity id, and outliving the entity is what it is for. The per-type
    // `h_<tid>` tables go with the type (`purge_types`).
    purge_types(graph, &subs);
    Spi::run_with_args("DELETE FROM og_catalog.type WHERE type_id = ANY($1)", &[subs.into()])
        .expect("type delete failed");
    labeling::relabel_graph_keep_views(gid);
    labeling::record_schema_version(gid, &format!("drop type {name}"));
}
