//! SPI helpers.
//!
//! `Spi::get_one_with_args` raises `InvalidPosition` when a query returns no
//! rows, which conflates "nothing matched" with "something broke". Every lookup
//! in this extension needs to tell those apart — a missing type is a normal,
//! reportable condition (spec 008 FR-008), not an internal error.

use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::spi;
use pgrx::PgOid;

type R<T> = Result<Option<T>, spi::Error>;

/// Read-only single-value lookup. Returns `Ok(None)` for an empty result.
pub fn one<'a, T: FromDatum + IntoDatum>(sql: &str, args: &[DatumWithOid<'a>]) -> R<T> {
    Spi::connect(|client| {
        let mut table = client.select(sql, Some(1), args)?;
        match table.next() {
            Some(row) => row.get::<T>(1),
            None => Ok(None),
        }
    })
}

/// Read-only two-value lookup.
pub fn two<'a, A: FromDatum + IntoDatum, B: FromDatum + IntoDatum>(
    sql: &str,
    args: &[DatumWithOid<'a>],
) -> Result<(Option<A>, Option<B>), spi::Error> {
    Spi::connect(|client| {
        let mut table = client.select(sql, Some(1), args)?;
        match table.next() {
            Some(row) => Ok((row.get::<A>(1)?, row.get::<B>(2)?)),
            None => Ok((None, None)),
        }
    })
}

/// Read-write two-value lookup, for a data-modifying CTE that reports back.
pub fn two_mut<'a, A: FromDatum + IntoDatum, B: FromDatum + IntoDatum>(
    sql: &str,
    args: &[DatumWithOid<'a>],
) -> Result<(Option<A>, Option<B>), spi::Error> {
    Spi::connect_mut(|client| {
        let mut table = client.update(sql, Some(1), args)?;
        match table.next() {
            Some(row) => Ok((row.get::<A>(1)?, row.get::<B>(2)?)),
            None => Ok((None, None)),
        }
    })
}

/// Read-write single-value lookup, for `INSERT ... RETURNING` and friends.
pub fn one_mut<'a, T: FromDatum + IntoDatum>(sql: &str, args: &[DatumWithOid<'a>]) -> R<T> {
    Spi::connect_mut(|client| {
        let mut table = client.update(sql, Some(1), args)?;
        match table.next() {
            Some(row) => row.get::<T>(1),
            None => Ok(None),
        }
    })
}

/// `security_invoker` makes a view read its base tables as the querying role
/// rather than as the view's owner. Without it, row-level security on the
/// storage tables is evaluated against whoever installed the extension, so
/// every policy a caller thinks is protecting them is answered by someone
/// else's identity. PostgreSQL gained the option in 15; on 13 and 14 there is
/// no equivalent, and a generated view is a hole straight through RLS.
#[cfg(any(feature = "pg13", feature = "pg14"))]
pub const VIEW_SECURITY: &str = "";
#[cfg(not(any(feature = "pg13", feature = "pg14")))]
pub const VIEW_SECURITY: &str = " WITH (security_invoker = true)";

/// Quote a string as a SQL literal.
///
/// Doubling `'` is enough while `standard_conforming_strings` is on, which it
/// has been by default since 9.1 — but it is a per-session setting a caller can
/// turn off, and then a backslash starts escaping again. So a string carrying a
/// backslash gets the explicit `E''` form, which means the same thing either
/// way. This mirrors what libpq's `PQescapeLiteral` does, for the same reason.
pub fn lit(s: &str) -> String {
    if s.contains('\\') {
        format!(" E'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// Quote a string as a SQL identifier.
///
/// Always quoted, never conditionally: deciding that a name "looks safe enough
/// to leave bare" is exactly the judgement that goes wrong. A NUL cannot appear
/// in a PostgreSQL identifier at all, so it is rejected rather than smuggled.
pub fn ident(s: &str) -> String {
    if s.contains('\0') {
        error!("identifier contains a NUL byte");
    }
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Quote a possibly schema-qualified name — `a.b` becomes `"a"."b"`.
///
/// Only the first dot splits: a schema name containing a dot is quoted whole on
/// the right-hand side, which is the reading that cannot invent a schema that
/// was not asked for.
pub fn qname(s: &str) -> String {
    match s.split_once('.') {
        Some((schema, rel)) => format!("{}.{}", ident(schema), ident(rel)),
        None => ident(s),
    }
}

// --------------------------------------------------------------------------
// Kept plans (D45)
// --------------------------------------------------------------------------

/// Kept SPI plans by (SQL text, writes?, argument types). See [`with_kept`].
type PlanKey = (String, bool, Vec<u32>);

thread_local! {
    static KEPT: std::cell::RefCell<std::collections::HashMap<PlanKey, std::rc::Rc<spi::OwnedPreparedStatement>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// How many plans a backend keeps. The write path's statements are a handful
/// of fixed catalog lookups plus one INSERT/UPDATE per (table, column list) a
/// session writes, so this is reached only by a session writing to hundreds of
/// types; then everything is dropped and planned again as it is used.
const KEPT_MAX: usize = 512;

/// Run `sql` through a plan kept for the life of the backend, and hand the
/// result table to `f`.
///
/// The write path ran each of its per-row statements (catalog lookups, the
/// INSERT and UPDATE of a node or edge) through `SPI_execute_with_args`,
/// which parses, analyses and plans the text on every call: 20–60 µs a
/// statement, several statements a row (D45). A kept plan is a PostgreSQL
/// plan-cache entry: it is checked on every use and analysed and planned again
/// when anything it depends on changed (a table altered or dropped, a column's
/// type, `search_path`, the role for row-level security), so what runs is what
/// a fresh parse would run. Only the parse and plan work is saved; locks and
/// snapshots are taken on each execution exactly as before.
pub fn with_kept<'a, T>(
    sql: &str,
    args: &[DatumWithOid<'a>],
    mutating: bool,
    f: impl FnOnce(spi::SpiTupleTable<'_>) -> Result<T, spi::Error>,
) -> Result<T, spi::Error> {
    let oids: Vec<u32> = args.iter().map(|a| a.oid().to_u32()).collect();
    let key: PlanKey = (sql.to_string(), mutating, oids);
    let found = KEPT.with(|k| k.borrow().get(&key).cloned());
    Spi::connect_mut(|client| {
        let plan = match found {
            Some(p) => p,
            None => {
                let types: Vec<PgOid> = args.iter().map(|a| PgOid::from(a.oid())).collect();
                let stmt = if mutating { client.prepare_mut(sql, &types)? } else { client.prepare(sql, &types)? };
                let p = std::rc::Rc::new(stmt.keep());
                KEPT.with(|k| {
                    let mut k = k.borrow_mut();
                    if k.len() >= KEPT_MAX {
                        k.clear();
                    }
                    k.insert(key, p.clone());
                });
                p
            }
        };
        // The Rc keeps the plan alive while it runs, even if a nested call
        // clears the map meanwhile.
        let table = if mutating { client.update(&*plan, None, args)? } else { client.select(&*plan, None, args)? };
        f(table)
    })
}

/// [`one`] through a kept plan.
pub fn one_kept<'a, T: FromDatum + IntoDatum>(sql: &str, args: &[DatumWithOid<'a>]) -> R<T> {
    with_kept(sql, args, false, |mut t| match t.next() {
        Some(row) => row.get::<T>(1),
        None => Ok(None),
    })
}

/// [`one_mut`] through a kept plan.
pub fn one_mut_kept<'a, T: FromDatum + IntoDatum>(sql: &str, args: &[DatumWithOid<'a>]) -> R<T> {
    with_kept(sql, args, true, |mut t| match t.next() {
        Some(row) => row.get::<T>(1),
        None => Ok(None),
    })
}

/// `Spi::run_with_args` through a kept plan; the number of rows processed.
pub fn run_kept<'a>(sql: &str, args: &[DatumWithOid<'a>]) -> Result<usize, spi::Error> {
    with_kept(sql, args, true, |t| Ok(t.len()))
}

/// A kept plan for a statement that finds its rows by key; see
/// [`run_kept_by_key`].
struct ByKey(*mut pg_sys::_SPI_plan);

impl Drop for ByKey {
    fn drop(&mut self) {
        unsafe {
            pg_sys::SPI_freeplan(self.0);
        }
    }
}

thread_local! {
    static BY_KEY: std::cell::RefCell<std::collections::HashMap<(String, Vec<u32>), std::rc::Rc<ByKey>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Run a writing statement that reaches its rows through a unique index —
/// `UPDATE <type table> … WHERE id = $1`, the adjacency append — through a
/// kept plan, and hand back the number of rows processed and the first column
/// of the first row returned (an `int4`, or None).
///
/// A kept plan is planned once (`CURSOR_OPT_GENERIC_PLAN`) and then reused
/// until something it depends on changes, so it is fixed at the table size it
/// was planned at. A type table that held no rows when it was last analysed
/// was planned as a sequential scan, and kept so while the statement grew it
/// to 20,000 rows — each UPDATE then read the whole table (measured: 20,000
/// edges created and SET row by row went from 14 s to 29 s). Planning every
/// execution instead (as the one-shot statements did, from the table's
/// current size) cost 9 µs per UPDATE and 40 µs per adjacency statement. So
/// the plan is made with `enable_seqscan` off: these statements name every
/// column of a unique index, and the index is the right way in at any size.
/// The setting holds only while the statement runs (it is what a function's
/// `SET` clause does) and only matters when PostgreSQL plans it — the first
/// time, and again after an invalidation (the table altered, analysed, the
/// role changed under row-level security).
pub fn run_kept_by_key<'a>(sql: &str, args: &[DatumWithOid<'a>]) -> (u64, Option<i32>) {
    let oids: Vec<u32> = args.iter().map(|a| a.oid().to_u32()).collect();
    let key = (sql.to_string(), oids);
    let found = BY_KEY.with(|k| k.borrow().get(&key).cloned());
    Spi::connect_mut(|_client| -> Result<(u64, Option<i32>), spi::Error> {
        unsafe {
            // What `SpiClient::update` does first: the transaction writes from
            // here on, so SPI runs the statement read-write.
            pg_sys::GetCurrentTransactionId();
            let plan = match found {
                Some(p) => p,
                None => {
                    let c = std::ffi::CString::new(sql).expect("no NUL in generated SQL");
                    let mut types: Vec<pg_sys::Oid> = args.iter().map(|a| a.oid()).collect();
                    let raw = pg_sys::SPI_prepare_cursor(
                        c.as_ptr(),
                        types.len() as i32,
                        types.as_mut_ptr(),
                        pg_sys::CURSOR_OPT_GENERIC_PLAN as i32,
                    );
                    if raw.is_null() {
                        error!("could not prepare: {sql}");
                    }
                    pg_sys::SPI_keepplan(raw);
                    let p = std::rc::Rc::new(ByKey(raw));
                    BY_KEY.with(|k| {
                        let mut k = k.borrow_mut();
                        if k.len() >= KEPT_MAX {
                            k.clear();
                        }
                        k.insert(key, p.clone());
                    });
                    p
                }
            };
            let mut values: Vec<pg_sys::Datum> = Vec::with_capacity(args.len());
            let mut nulls: Vec<std::ffi::c_char> = Vec::with_capacity(args.len());
            for a in args {
                match a.datum() {
                    Some(d) => {
                        values.push(d.sans_lifetime());
                        nulls.push(b' ' as std::ffi::c_char);
                    }
                    None => {
                        values.push(pg_sys::Datum::from(0usize));
                        nulls.push(b'n' as std::ffi::c_char);
                    }
                }
            }
            // Restored by AtEOXact_GUC below, or by the (sub)transaction's
            // abort if the statement fails.
            let level = pg_sys::NewGUCNestLevel();
            pg_sys::set_config_option(
                c"enable_seqscan".as_ptr(),
                c"off".as_ptr(),
                pg_sys::GucContext::PGC_USERSET,
                pg_sys::GucSource::PGC_S_SESSION,
                pg_sys::GucAction::GUC_ACTION_SAVE,
                true,
                0,
                false,
            );
            pg_sys::SPI_tuptable = std::ptr::null_mut();
            let rc = pg_sys::SPI_execute_plan(plan.0, values.as_mut_ptr(), nulls.as_ptr(), false, 0);
            pg_sys::AtEOXact_GUC(true, level);
            if rc < 0 {
                error!("statement failed (SPI code {rc}): {sql}");
            }
            let processed = pg_sys::SPI_processed;
            let tt = pg_sys::SPI_tuptable;
            let mut first = None;
            if processed >= 1 && !tt.is_null() {
                let mut isnull = false;
                let d = pg_sys::SPI_getbinval(*(*tt).vals, (*tt).tupdesc, 1, &mut isnull);
                if !isnull {
                    first = Some(d.value() as i32);
                }
            }
            drop(plan);
            Ok((processed, first))
        }
    })
    .expect("SPI connection failed")
}
