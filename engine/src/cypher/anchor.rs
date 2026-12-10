//! How many rows an anchor `(a:T {k: v, …})` is expected to match — the
//! input of D26's decision to drive a fixed-hop chain hop by hop.
//!
//! Asked only where the answer can change the SQL (a pattern with at least
//! two fixed hops from such an anchor), and cheaply: everything is read
//! through statements prepared once per backend and kept, because planning
//! the `pg_stats` view is what costs (about 2 ms a query unprepared against
//! 0.02–0.07 ms executed from a kept plan). In order, stopping at the first
//! answer per table: a unique index covered by the keys (one row), then the
//! key columns' statistics. What the catalog says about a type — its tables
//! and the column of each property — is kept per (type, schema version).
//!
//! Everything runs as the calling role: `pg_class`, `pg_index`,
//! `pg_attribute` and `pg_stats` (which shows a role only the columns it may
//! read, and nothing of a table under row-level security that applies to
//! it) need no privilege beyond the caller's.

use pgrx::pg_sys;
use pgrx::prelude::*;
use pgrx::{FromDatum, IntoDatum};
use std::ffi::CString;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::ast::{Expr, Lit};

/// A table holding nodes of the type (or a subtype): its oid, and the column
/// of each property it has.
struct Table {
    oid: i64,
    cols: HashMap<String, String>,
}

/// Prepared with a generic plan: a kept statement would otherwise be
/// planned again for each of its first five executions (custom plans), and
/// planning the `pg_stats` view is the cost being avoided.
struct Kept {
    unique: pg_sys::SPIPlanPtr,
    stats: pg_sys::SPIPlanPtr,
}

thread_local! {
    static SHAPES: RefCell<HashMap<(i32, i64), Rc<Vec<Table>>>> = RefCell::new(HashMap::new());
    static KEPT: RefCell<Option<Rc<Kept>>> = const { RefCell::new(None) };
}

/// Is there a unique index on table $1 all of whose columns are among $2?
const UNIQUE_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM pg_index i
     WHERE i.indrelid = $1::oid AND i.indisunique AND i.indpred IS NULL AND i.indexprs IS NULL
       AND NOT EXISTS (
             SELECT 1 FROM unnest(i.indkey::int2[]) AS k(n)
              WHERE NOT EXISTS (SELECT 1 FROM pg_attribute a
                                 WHERE a.attrelid = $1::oid AND a.attnum = k.n AND a.attname = ANY($2))))";

/// Table $1's row estimate and RLS flag, and the statistics of its column $2
/// as the calling role may see them (one row of `pg_stats`, or NULLs).
const STATS_SQL: &str = "SELECT c.reltuples::float8, c.relrowsecurity, s.null_frac::float8,
        s.n_distinct::float8, s.most_common_vals::text::text[], s.most_common_freqs::float8[]
   FROM pg_class c
   JOIN pg_namespace ns ON ns.oid = c.relnamespace
   LEFT JOIN pg_stats s ON s.schemaname = ns.nspname AND s.tablename = c.relname AND s.attname = $2
  WHERE c.oid = $1::oid";

unsafe fn prepare_generic(sql: &str, argtypes: &mut [pg_sys::Oid]) -> pg_sys::SPIPlanPtr {
    let c = CString::new(sql).expect("no NUL in SQL");
    let plan = pg_sys::SPI_prepare_cursor(
        c.as_ptr(),
        argtypes.len() as i32,
        argtypes.as_mut_ptr(),
        pg_sys::CURSOR_OPT_GENERIC_PLAN as i32,
    );
    if plan.is_null() {
        error!("could not prepare an anchor estimate statement");
    }
    pg_sys::SPI_keepplan(plan);
    plan
}

fn kept() -> Rc<Kept> {
    if let Some(k) = KEPT.with(|c| c.borrow().clone()) {
        return k;
    }
    let k = Spi::connect(|_| unsafe {
        Rc::new(Kept {
            unique: prepare_generic(UNIQUE_SQL, &mut [pg_sys::INT8OID, pg_sys::TEXTARRAYOID]),
            stats: prepare_generic(STATS_SQL, &mut [pg_sys::INT8OID, pg_sys::TEXTOID]),
        })
    });
    KEPT.with(|c| *c.borrow_mut() = Some(k.clone()));
    k
}

/// Run kept `plan` read-only with `args` (inside an SPI connection) and
/// hand its first row to `f`, column by column; None without a row.
unsafe fn first_row<R>(
    plan: pg_sys::SPIPlanPtr,
    args: Vec<Option<pg_sys::Datum>>,
    f: impl FnOnce(&dyn Fn(i32) -> (pg_sys::Datum, bool, pg_sys::Oid)) -> R,
) -> Option<R> {
    let mut values: Vec<pg_sys::Datum> = args.iter().map(|a| a.unwrap_or(pg_sys::Datum::from(0))).collect();
    let nulls: Vec<std::ffi::c_char> =
        args.iter().map(|a| if a.is_some() { b' ' } else { b'n' } as std::ffi::c_char).collect();
    let rc = pg_sys::SPI_execute_plan(plan, values.as_mut_ptr(), nulls.as_ptr(), true, 1);
    if rc != pg_sys::SPI_OK_SELECT as i32 || pg_sys::SPI_processed < 1 {
        return None;
    }
    let tt = pg_sys::SPI_tuptable;
    let tup = *(*tt).vals;
    let desc = (*tt).tupdesc;
    let col = |i: i32| {
        let mut isnull = false;
        let d = pg_sys::SPI_getbinval(tup, desc, i, &mut isnull);
        (d, isnull, pg_sys::SPI_gettypeid(desc, i))
    };
    Some(f(&col))
}

fn get<T: FromDatum>(c: (pg_sys::Datum, bool, pg_sys::Oid)) -> Option<T> {
    unsafe { T::from_polymorphic_datum(c.0, c.1, c.2) }
}

/// The tables under type `tid` and their property columns, as of the
/// current schema version.
fn shape(tid: i32) -> Rc<Vec<Table>> {
    let epoch = super::schema_epoch();
    if let Some(s) = SHAPES.with(|c| c.borrow().get(&(tid, epoch)).cloned()) {
        return s;
    }
    let tables: Vec<Table> = Spi::connect(|client| {
        client
            .select(
                "SELECT c.oid::int8,
                        (SELECT coalesce(jsonb_object_agg(p.name, p.column_name), '{}'::jsonb)
                           FROM og_catalog.property p
                          WHERE p.type_id = ANY(og_supertypes(t.type_id)))
                   FROM og_catalog.type t
                   JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                  WHERE t.type_id = ANY(og_subtypes($1)) AND NOT t.is_abstract",
                None,
                &[tid.into()],
            )
            .map(|rows| {
                rows.filter_map(|r| {
                    let oid = r.get::<i64>(1).ok().flatten()?;
                    let cols = match r.get::<pgrx::JsonB>(2).ok().flatten() {
                        Some(pgrx::JsonB(serde_json::Value::Object(m))) => m
                            .into_iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                            .collect(),
                        _ => HashMap::new(),
                    };
                    Some(Table { oid, cols })
                })
                .collect()
            })
            .unwrap_or_default()
    });
    let s = Rc::new(tables);
    SHAPES.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() > 1024 {
            m.clear();
        }
        m.insert((tid, epoch), s.clone());
    });
    s
}

/// The value of a literal as `most_common_vals::text::text[]` spells it;
/// None for anything else (a parameter, an expression).
fn literal_text(e: &Expr) -> Option<String> {
    match e {
        Expr::Lit(Lit::Int(i)) => Some(i.to_string()),
        Expr::Lit(Lit::Str(s)) => Some(s.clone()),
        Expr::Lit(Lit::Float(f)) => Some(f.to_string()),
        Expr::Lit(Lit::Bool(b)) => Some(if *b { "t" } else { "f" }.to_string()),
        _ => None,
    }
}

/// Rows of one table matching all keys, from the statistics: `reltuples`
/// times the selectivity of the most selective key — for a parameter
/// 1/n_distinct, for a literal its most-common frequency when it is among
/// them, else the even share of the rest. None without statistics, or when
/// the table has row-level security: its statistics count rows some roles
/// cannot see, and compiled SQL is shared between roles.
fn stats_rows(k: &Kept, t: &Table, keys: &[(&str, Option<String>)]) -> Option<f64> {
    Spi::connect(|_| {
        let mut best: Option<f64> = None;
        let mut n = None;
        for (col, val) in keys {
            let row = unsafe {
                first_row(k.stats, vec![t.oid.into_datum(), (*col).into_datum()], |c| {
                    (
                        get::<f64>(c(1)),
                        get::<bool>(c(2)),
                        get::<f64>(c(3)),
                        get::<f64>(c(4)),
                        get::<Vec<Option<String>>>(c(5)),
                        get::<Vec<Option<f64>>>(c(6)),
                    )
                })
            }?;
            let reltuples = row.0?;
            if row.1.unwrap_or(true) || reltuples < 0.0 {
                return None;
            }
            n = Some(reltuples);
            let Some(null_frac) = row.2 else { continue };
            let nd = row.3.unwrap_or(0.0);
            let nd = if nd < 0.0 { -nd * reltuples } else { nd };
            let vals = row.4.unwrap_or_default();
            let freqs = row.5.unwrap_or_default();
            let sel = match val {
                None => (1.0 - null_frac) / nd.max(1.0),
                Some(v) => match vals.iter().position(|x| x.as_deref() == Some(v.as_str())) {
                    Some(i) => freqs.get(i).copied().flatten().unwrap_or(0.0),
                    None => {
                        let mcf: f64 = freqs.iter().flatten().sum();
                        (1.0 - null_frac - mcf) / (nd - freqs.len() as f64).max(1.0)
                    }
                },
            };
            best = Some(best.map_or(sel, |b: f64| b.min(sel)));
        }
        Some(n? * best?)
    })
}

/// Expected rows of `(a:T {k: v, …})` for the type `tid`, summed over its
/// tables; None when some table cannot say.
pub(crate) fn inline_rows(tid: i32, props: &[(String, Expr)]) -> Option<f64> {
    let tables = shape(tid);
    if tables.is_empty() {
        return None;
    }
    let k = kept();
    let mut sum = 0.0;
    for t in tables.iter() {
        let keys: Vec<(&str, Option<String>)> = props
            .iter()
            .filter_map(|(p, v)| t.cols.get(p).map(|c| (c.as_str(), literal_text(v))))
            .collect();
        if keys.is_empty() {
            return None;
        }
        let cols: Vec<String> = keys.iter().map(|(c, _)| c.to_string()).collect();
        let unique = Spi::connect(|_| unsafe {
            first_row(k.unique, vec![t.oid.into_datum(), cols.into_datum()], |c| get::<bool>(c(1)))
        })
        .flatten()
        .unwrap_or(false);
        sum += if unique { 1.0 } else { stats_rows(&k, t, &keys)? };
    }
    Some(sum)
}
