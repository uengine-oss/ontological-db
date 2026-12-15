//! Reading one node whose type is known only at run time — `og__node_json`
//! and `og__node_prop` — and one relationship likewise, `og__edge_json` and
//! `og__edge_prop` (D45: `og_edge_json` per row, for a relationship matched
//! without a type, cost as `og_node_json` did).
//!
//! A node reached by a hop, named by id or found at the end of a traversal
//! carries no label the compiler could turn into a view, so its properties
//! used to come from `og_node_json(id)`: PL/pgSQL that looks the type up,
//! formats a statement for its table and runs it, about 30–75 µs a row. Here
//! the statement for each (type, property) is written once per backend from
//! the catalog — the same expressions the unlabelled scan uses — prepared, and
//! kept; a call is the execution of a cached plan.
//!
//! The statement runs as the calling role, through SPI, so the type table's
//! row-level security and privileges apply exactly as they do to the
//! `og_node_json` it replaces: a row the role cannot see reads as NULL, a
//! table it may not read is an error.
//!
//! Keeping a prepared statement is safe for the things PostgreSQL tracks
//! itself (the table, its columns, its policies, the role); what it cannot see
//! is the catalog the statement was *written* from — a property declared,
//! promoted or renamed. Those changes advance the schema version, and the
//! compiled SQL passes the version it was compiled under, so a statement
//! written under another version is written again. A statement written in a
//! transaction that changed this graph's schema is used only in that
//! transaction: the version is a sequence and does not roll back, while the
//! columns it names might.
//!
//! The version passed in is only a hint: the functions are callable by
//! anyone, by hand, with any number. A statement is filed under the version
//! read from the sequence just before the catalog was read to write it —
//! never under the argument — so an argument can choose which honestly filed
//! statement it gets, but cannot make one look fresh for a version it was
//! not written under (which would leave every later reader in the backend,
//! of whatever role, with a statement from before the next schema change).
//! The argument matching a kept statement is the hot path: a hash lookup, no
//! catalog read. Anything else reads the current version and answers from
//! the catalog as it is now.

use pgrx::pg_sys;
use pgrx::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;

struct Reader {
    epoch: i64,
    /// Set when the statement was written in a transaction that changed the
    /// graph's schema: usable only while that transaction lasts.
    xid: Option<pg_sys::TransactionId>,
    plan: pg_sys::SPIPlanPtr,
}

/// What the catalog said about one type, as of a schema version: the
/// statements are written from this. None: not a node type stored in a table
/// here.
struct TypeInfo {
    epoch: i64,
    xid: Option<pg_sys::TransactionId>,
    t: Option<super::compile::StoredNodeType>,
}

thread_local! {
    /// (type id, property or None for the whole element, read as a
    /// relationship) → kept statement.
    static READERS: RefCell<HashMap<(i32, Option<String>, bool), Reader>> = RefCell::new(HashMap::new());
    /// type id → its catalog entry. Filled a graph at a time: the first node
    /// of a graph read under a schema version loads all its types in one
    /// query, so a hop that lands on many types pays one catalog read, not
    /// one per type.
    static TYPES: RefCell<HashMap<i32, TypeInfo>> = RefCell::new(HashMap::new());
}

fn usable(epoch: i64, xid: Option<pg_sys::TransactionId>, want: i64) -> bool {
    epoch == want
        && match xid {
            None => true,
            Some(x) => unsafe { pg_sys::TransactionIdIsCurrentTransactionId(x) },
        }
}

/// The statement text for (tid, prop), from the catalog as it is now —
/// `epoch` is the schema version read before it — and the transaction it is
/// confined to; `edge`: for a relationship. Runs inside an SPI connection.
fn reader_sql(tid: i32, prop: Option<&str>, epoch: i64, edge: bool) -> (String, Option<pg_sys::TransactionId>) {
    TYPES.with(|cell| {
        let fresh = cell.borrow().get(&tid).is_some_and(|i| usable(i.epoch, i.xid, epoch));
        if !fresh {
            let types = super::compile::stored_types_beside(tid);
            let xid = match types.first() {
                Some((gid, _)) if super::compile::schema_changed_in_this_transaction(*gid) => {
                    Some(unsafe { pg_sys::GetCurrentTransactionId() })
                }
                _ => None,
            };
            let mut m = cell.borrow_mut();
            for (_, t) in types {
                m.insert(t.tid(), TypeInfo { epoch, xid, t: Some(t) });
            }
            m.entry(tid)
                .and_modify(|i| {
                    if !usable(i.epoch, i.xid, epoch) {
                        *i = TypeInfo { epoch, xid, t: None };
                    }
                })
                .or_insert(TypeInfo { epoch, xid, t: None });
        }
        let m = cell.borrow();
        let info = m.get(&tid).expect("inserted above");
        let f = if edge { "og_edge_json" } else { "og_node_json" };
        let sql = match &info.t {
            Some(t) if t.is_edge() == edge => super::compile::stored_node_read_sql(t, prop),
            // A node asked for as a relationship or the other way round: not
            // in og_edge (og_node), so og_edge_json (og_node_json) is NULL.
            Some(_) => "SELECT NULL::jsonb WHERE $1 IS NULL".to_string(),
            // Not a type stored in a table here (it has no rows in og_node,
            // or its table is gone): whatever og_node_json says.
            None => match prop {
                None => format!("SELECT {f}($1)"),
                Some(p) => format!("SELECT {f}($1) -> {}", super::compile::sql_str(p)),
            },
        };
        (sql, info.xid)
    })
}

/// Write and prepare the statement for (tid, prop). Runs inside an SPI
/// connection.
unsafe fn prepare_reader(tid: i32, prop: Option<&str>, epoch: i64, edge: bool) -> Reader {
    let (sql, xid) = reader_sql(tid, prop, epoch, edge);
    let c = CString::new(sql.as_str()).expect("no NUL in generated SQL");
    let mut argtypes = [pg_sys::INT8OID];
    let plan = pg_sys::SPI_prepare(c.as_ptr(), 1, argtypes.as_mut_ptr());
    if plan.is_null() {
        error!("could not prepare the node read for type {tid}: {sql}");
    }
    pg_sys::SPI_keepplan(plan);
    Reader { epoch, xid, plan }
}

/// Run the kept statement for (tid, prop) on `id`; its one jsonb value, in
/// the caller's memory context, or None.
unsafe fn read(id: i64, tid: i32, prop: Option<String>, epoch: i64, edge: bool) -> Option<pg_sys::Datum> {
    read_as(id, tid, prop, epoch, edge, true)
}

/// [`read`]; `read_only` false for the write path, whose element was written
/// by the statement still running: a read-only execution keeps the
/// statement's snapshot and would not see it (as `og_node_json` called from
/// there does, through a fresh one).
unsafe fn read_as(
    id: i64,
    tid: i32,
    prop: Option<String>,
    epoch: i64,
    edge: bool,
    read_only: bool,
) -> Option<pg_sys::Datum> {
    if pg_sys::SPI_connect() < 0 {
        error!("SPI_connect failed");
    }
    let key = (tid, prop, edge);
    let plan = READERS.with(|cell| {
        let mut m = cell.borrow_mut();
        // Hot path: the compiled SQL's version is the one the kept statement
        // was written under.
        if let Some(r) = m.get(&key).filter(|r| usable(r.epoch, r.xid, epoch)) {
            return r.plan;
        }
        // Otherwise the argument is not trusted: what counts is the version
        // the catalog is at now, read before the catalog itself so that a
        // statement is never filed under a later version than it saw.
        let now = super::schema_epoch();
        if let Some(r) = m.get(&key).filter(|r| usable(r.epoch, r.xid, now)) {
            return r.plan;
        }
        if let Some(old) = m.remove(&key) {
            pg_sys::SPI_freeplan(old.plan);
        }
        // One statement per (type, property) a query reads: bounded in
        // practice, but a caller could name properties without end.
        if m.len() >= 4096 {
            for (_, r) in m.drain() {
                pg_sys::SPI_freeplan(r.plan);
            }
        }
        let r = prepare_reader(key.0, key.1.as_deref(), now, edge);
        let plan = r.plan;
        m.insert(key.clone(), r);
        plan
    });
    let mut values = [pg_sys::Datum::from(id)];
    let nulls = [b' ' as std::ffi::c_char];
    let rc = pg_sys::SPI_execute_plan(plan, values.as_mut_ptr(), nulls.as_ptr(), read_only, 2);
    if rc != pg_sys::SPI_OK_SELECT as i32 {
        error!("node read for type {} failed (SPI code {rc})", key.0);
    }
    let mut out = None;
    if pg_sys::SPI_processed >= 1 {
        let tt = pg_sys::SPI_tuptable;
        let mut isnull = false;
        let d = pg_sys::SPI_getbinval(*(*tt).vals, (*tt).tupdesc, 1, &mut isnull);
        if !isnull {
            // jsonb is varlena: copied out of SPI's memory before it closes.
            out = Some(pg_sys::SPI_datumTransfer(d, false, -1));
        }
    }
    pg_sys::SPI_finish();
    out
}

/// `og__node_json(id, type_id, epoch)`: `og_node_json(id)` for a node of the
/// given type that is in `og_node` — the compiled SQL passes the `type_id`
/// of the `og_node` row it joined, and the schema version it was compiled
/// under. STRICT: a NULL id (an OPTIONAL MATCH that matched nothing) is NULL.
#[no_mangle]
pub extern "C" fn pg_finfo_og__node_json() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__node_json(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let id = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 0).unwrap_or_default();
    let tid = pgrx::fcinfo::pg_getarg::<i32>(fcinfo, 1).unwrap_or_default();
    let epoch = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 2).unwrap_or_default();
    match read(id, tid, None, epoch, false) {
        Some(d) => d,
        None => pgrx::fcinfo::pg_return_null(fcinfo),
    }
}

/// `og__node_prop(id, type_id, prop, epoch)`: `og_node_json(id) -> prop`,
/// reading only what that property can come from (`__ext`, its column).
#[no_mangle]
pub extern "C" fn pg_finfo_og__node_prop() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__node_prop(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let id = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 0).unwrap_or_default();
    let tid = pgrx::fcinfo::pg_getarg::<i32>(fcinfo, 1).unwrap_or_default();
    let prop = pgrx::fcinfo::pg_getarg::<String>(fcinfo, 2).unwrap_or_default();
    let epoch = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 3).unwrap_or_default();
    match read(id, tid, Some(prop), epoch, false) {
        Some(d) => d,
        None => pgrx::fcinfo::pg_return_null(fcinfo),
    }
}

/// `og__edge_json(id, epoch)`: `og_edge_json(id)` from a kept statement over
/// the table of the relationship's type — the type in its id, which a
/// relationship keeps for life (D45). As `og__node_json`, it runs as the
/// caller: the table's privileges and row-level security decide. STRICT.
#[no_mangle]
pub extern "C" fn pg_finfo_og__edge_json() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__edge_json(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let id = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 0).unwrap_or_default();
    let epoch = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 1).unwrap_or_default();
    match read(id, crate::id::id_type(id), None, epoch, true) {
        Some(d) => d,
        None => pgrx::fcinfo::pg_return_null(fcinfo),
    }
}

/// `og__edge_prop(id, prop, epoch)`: `og_edge_json(id) -> prop`.
#[no_mangle]
pub extern "C" fn pg_finfo_og__edge_prop() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__edge_prop(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let id = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 0).unwrap_or_default();
    let prop = pgrx::fcinfo::pg_getarg::<String>(fcinfo, 1).unwrap_or_default();
    let epoch = pgrx::fcinfo::pg_getarg::<i64>(fcinfo, 2).unwrap_or_default();
    match read(id, crate::id::id_type(id), Some(prop), epoch, true) {
        Some(d) => d,
        None => pgrx::fcinfo::pg_return_null(fcinfo),
    }
}

/// `og_node_json(id)` (`edge`: `og_edge_json(id)`) of an element of type
/// `tid`, for the write path: the kept statement, under the schema version
/// as it is now (D45).
pub(crate) fn element_value(id: i64, tid: i32, edge: bool) -> Option<serde_json::Value> {
    use pgrx::datum::FromDatum;
    unsafe {
        // No version to offer: `read` takes the one the catalog is at.
        let d = read_as(id, tid, None, i64::MIN, edge, false)?;
        pgrx::JsonB::from_polymorphic_datum(d, false, pg_sys::JSONBOID).map(|j| j.0)
    }
}
