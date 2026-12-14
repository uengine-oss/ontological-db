//! Lock discipline for schema growth while other sessions read and write (D27).
//!
//! A write that grows a graph's schema — a first label, a first relationship
//! type, a first property, an `int8` column promoted to `float8` — runs DDL in
//! the writer's transaction: `ALTER TABLE` on the type table, a rebuild of the
//! type's union view (`og_data.v_<tid>`) and of every ancestor's. Two things
//! made that fail under concurrency (E21):
//!
//! * **Lock order.** A reader locks the views its SQL names, then — when the
//!   rewriter expands them — the tables underneath. The writer locked the
//!   table first (`ALTER TABLE`) and the view afterwards (the drop in the
//!   schema-version bump). Reader holds `v_1` and waits for `n_1`, writer holds
//!   `n_1` and waits for `v_1`: "deadlock detected".
//! * **Look-then-create without a lock.** Two writers of the same new property
//!   both saw it absent and both inserted it (`property_type_id_name_key`); two
//!   readers that found a view missing both created it (`pg_type_typname_nsp_index`).
//!
//! The rules, all in this module:
//!
//! 1. Every schema-growing path takes the per-graph catalog lock
//!    ([`labeling::lock_graph_catalog`]) **before** it reads the catalog to
//!    decide, and decides again after it has the lock. Writes that do not grow
//!    the schema never take it.
//! 2. Before its first DDL statement the writer takes every relation lock the
//!    change needs — the type tables, their history tables and alias views, the
//!    union views it will rebuild — **all at once or none**
//!    ([`lock_all_or_nothing`]). It never holds one `ACCESS EXCLUSIVE` lock
//!    while waiting for another, so a reader halfway through locking a view and
//!    its table cannot close a cycle with it.
//! 3. A union view is built by one session at a time: the builder holds a
//!    per-view lock until it commits. A reader that finds the view missing and
//!    the lock taken does not wait — it reads the view's body inline
//!    (`views::ensure_view`).
//!
//! Locks are taken through the lock manager directly rather than through SQL,
//! because rule 2 has to give back what it took when it cannot have everything,
//! and SQL offers no way to release a transaction-level lock early.
//!
//! D37 extends the rules to every other DDL path (index creation, RLS on/off,
//! schema evolution, label adoption, fabric mapping, temporal/stamping,
//! TypeQL define, type drop) — none of them drops the graph's views any more —
//! and adds rule 4:
//!
//! 4. A transaction that already holds a lock on one of the graph's relations
//!    (it read or wrote a type earlier) and then needs the catalog lock while
//!    another session has it cannot wait: the holder may need that very
//!    relation, and the two would wait on each other until the deadlock
//!    detector aborted one of them — possibly the session that did nothing
//!    wrong. Such a transaction fails at once with SQLSTATE 40001
//!    (`OG_SCHEMA_BUSY`) and can be retried ([`lock_graph_catalog`]).

use crate::catalog::labeling::CATALOG_LOCK_NS;
use pgrx::pg_sys;
use pgrx::prelude::*;
use pgrx::PgSqlErrorCode;

/// Advisory-lock namespace for "this union view is being built". Keyed by
/// `type_id * 2 + is_edge`, next to the catalog namespace.
pub const VIEW_LOCK_NS: i32 = 0x6F67_0002u32 as i32;

/// The tag `pg_advisory_xact_lock(k1, k2)` uses (`SET_LOCKTAG_ADVISORY(…, 2)`),
/// so a lock taken here and one taken from SQL are the same lock.
fn advisory_tag(k1: i32, k2: i32) -> pg_sys::LOCKTAG {
    pg_sys::LOCKTAG {
        locktag_field1: unsafe { pg_sys::MyDatabaseId }.to_u32(),
        locktag_field2: k1 as u32,
        locktag_field3: k2 as u32,
        locktag_field4: 2,
        locktag_type: pg_sys::LockTagType::LOCKTAG_ADVISORY as u8,
        locktag_lockmethodid: pg_sys::USER_LOCKMETHOD as u8,
    }
}

fn graph_tag(gid: i32) -> pg_sys::LOCKTAG {
    advisory_tag(CATALOG_LOCK_NS, gid)
}

fn view_tag(tid: i32, is_edge: bool) -> pg_sys::LOCKTAG {
    advisory_tag(VIEW_LOCK_NS, tid.wrapping_mul(2).wrapping_add(is_edge as i32))
}

/// Does this transaction hold `gid`'s catalog lock — i.e. is it the one
/// changing the schema?
pub fn graph_lock_held_by_me(gid: i32) -> bool {
    let tag = graph_tag(gid);
    unsafe { pg_sys::LockHeldByMe(&tag, pg_sys::ExclusiveLock as pg_sys::LOCKMODE) }
}

/// Is a schema change of `gid` in progress — in another session, not yet
/// committed, or in this transaction? SQL compiled now may describe a catalog
/// that is about to change (or roll back) while the schema version it would be
/// cached under has already moved, so the caller must not cache it.
///
/// Never waits: a conditional shared request on the catalog lock, given back at
/// once.
pub fn schema_change_in_flight(gid: i32) -> bool {
    if graph_lock_held_by_me(gid) {
        return true;
    }
    let tag = graph_tag(gid);
    let mode = pg_sys::ShareLock as pg_sys::LOCKMODE;
    unsafe {
        let r = pg_sys::LockAcquire(&tag, mode, false, true);
        if r == pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL {
            return true;
        }
        pg_sys::LockRelease(&tag, mode, false);
    }
    false
}

/// Take the per-graph catalog lock for the rest of this transaction (rule 1
/// and rule 4).
///
/// Re-entrant. When the lock is free it is taken without waiting. When another
/// session holds it, this transaction waits for it only if it holds no lock on
/// a relation of the graph's types (a type table, history table, union or alias
/// view): then nothing it holds can be what the other session is waiting for,
/// and the wait cannot close a cycle. Otherwise — a multi-statement transaction
/// that read a type and now grows the schema, or a write whose growth the
/// up-front check (`cypher::write_may_grow_schema`) could not foresee — it
/// fails with SQLSTATE 40001, which callers treat as "retry the transaction".
/// Before D37 it waited, and PostgreSQL's deadlock detector broke the cycle a
/// second later by aborting whichever of the two ran the check.
pub fn lock_graph_catalog(gid: i32) {
    if graph_lock_held_by_me(gid) {
        return;
    }
    let tag = graph_tag(gid);
    let ex = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;
    let r = unsafe { pg_sys::LockAcquire(&tag, ex, false, true) };
    if r != pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL {
        fresh_snapshots_from_now();
        return;
    }
    if holds_graph_relation(gid) {
        let graph = crate::spiu::one::<String>("SELECT name FROM og_catalog.graph WHERE graph_id = $1", &[gid.into()])
            .ok()
            .flatten()
            .unwrap_or_else(|| gid.to_string());
        ereport!(
            ERROR,
            PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE,
            format!(
                "OG_SCHEMA_BUSY: another session is changing the schema of graph '{graph}', and this \
                 transaction, which already read or wrote that graph's types, would have to wait for it \
                 while holding what it may need"
            ),
            "retry the transaction; to avoid this, change the schema at the start of a transaction \
             (before reading the graph) or in a transaction of its own"
        );
    }
    unsafe {
        pg_sys::LockAcquire(&tag, ex, false, false);
    }
    fresh_snapshots_from_now();
}

/// Make every later SPI statement of this transaction take its own snapshot.
///
/// pgrx runs SPI read-only — on the snapshot of the calling statement — until
/// the transaction has a transaction id. A schema change that committed after
/// that snapshot was taken (one this session just waited for, or one that
/// finished a moment before the lock was free) is then invisible to the
/// catalog reads that decide what to do under the lock, and a table it
/// rewrote looks empty. The caller is about to change the schema or to write,
/// so it needs the id anyway.
fn fresh_snapshots_from_now() {
    unsafe {
        let _ = pg_sys::GetCurrentTransactionId();
    }
}

/// Does this transaction hold any lock on a relation of graph `gid`'s types?
/// Only asked when the catalog lock is busy, so the scan of `pg_locks` is off
/// every path that does not have to wait.
fn holds_graph_relation(gid: i32) -> bool {
    crate::spiu::one::<bool>(
        "SELECT EXISTS (
           SELECT 1 FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
            WHERE l.pid = pg_backend_pid() AND l.locktype = 'relation'
              AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
              AND c.relnamespace = 'og_data'::regnamespace
              AND EXISTS (SELECT 1 FROM og_catalog.type t
                           WHERE t.graph_id = $1
                             AND (c.relname = t.name
                                  OR (c.relname ~ '^(v|ve|n|e|a|h)_[0-9]+$'
                                      AND substring(c.relname from '_([0-9]+)$')::int4 = t.type_id))))",
        &[gid.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(true)
}

/// Take the build lock of one union view if nobody else holds it. Held until
/// the transaction ends, like the view the caller is about to create.
pub fn try_view_build_lock(tid: i32, is_edge: bool) -> bool {
    let tag = view_tag(tid, is_edge);
    let r = unsafe { pg_sys::LockAcquire(&tag, pg_sys::ExclusiveLock as pg_sys::LOCKMODE, false, true) };
    r != pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL
}

/// One lock a schema change needs before its first DDL statement.
#[derive(Debug, Clone)]
pub enum Need {
    /// `ACCESS EXCLUSIVE` on a relation, by name. A name that does not resolve
    /// (a view not built yet, a history table not enabled) needs nothing.
    Relation(String),
    /// `SHARE` on a relation, by name — what `CREATE INDEX` takes: readers carry
    /// on, writers wait (D37).
    Shared(String),
    /// The build lock of union view `(type_id, is_edge)` — whether or not the
    /// view exists yet; a reader may be creating it right now.
    ViewBuild(i32, bool),
}

enum Held {
    Rel(pg_sys::Oid, pg_sys::LOCKMODE),
    Adv(pg_sys::LOCKTAG),
}

/// Take every lock in `needs` or none, then return holding all of them (until
/// the transaction ends).
///
/// Each round tries them in order without waiting. On the first one that is
/// busy it gives back what this round took, waits for that one alone, lets it
/// go, and starts over — so the caller never holds a new strong lock while
/// waiting for another. Locks the transaction already held before the call
/// stay held: the lock manager counts each acquisition, and only this round's
/// are released.
///
/// What this cannot prevent by itself is a session that already holds a lock
/// the change needs and is itself waiting for the catalog lock (a transaction
/// that read the type and then tries to grow it while another grower holds the
/// catalog lock). That would be a real cycle, so such a session does not wait:
/// [`lock_graph_catalog`] fails it with SQLSTATE 40001 instead (rule 4). The
/// Cypher write path keeps it rare by taking the catalog lock before its read
/// part when the write may grow the schema (`cypher::write_may_grow_schema`).
pub fn lock_all_or_nothing(needs: &[Need]) {
    if needs.is_empty() {
        return;
    }
    let names: Vec<String> = needs
        .iter()
        .filter_map(|n| match n {
            Need::Relation(r) | Need::Shared(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    let ae = pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE;
    let sh = pg_sys::ShareLock as pg_sys::LOCKMODE;
    let ex = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;
    loop {
        // Resolved again every round: a relation may have been created or
        // dropped while this session waited.
        let oids = resolve(&names);
        let mut rel_ix = 0usize;
        let mut taken: Vec<Held> = Vec::new();
        let mut busy: Option<Held> = None;
        for need in needs {
            match need {
                Need::ViewBuild(tid, edge) => {
                    let tag = view_tag(*tid, *edge);
                    let r = unsafe { pg_sys::LockAcquire(&tag, ex, false, true) };
                    if r == pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL {
                        busy = Some(Held::Adv(tag));
                        break;
                    }
                    taken.push(Held::Adv(tag));
                }
                Need::Relation(_) | Need::Shared(_) => {
                    let mode = if matches!(need, Need::Shared(_)) { sh } else { ae };
                    let oid = oids[rel_ix];
                    rel_ix += 1;
                    let Some(oid) = oid else { continue };
                    if unsafe { pg_sys::ConditionalLockRelationOid(oid, mode) } {
                        taken.push(Held::Rel(oid, mode));
                    } else {
                        busy = Some(Held::Rel(oid, mode));
                        break;
                    }
                }
            }
        }
        let wait_for = match busy {
            Some(w) => Some(w),
            None => {
                // Everything that resolved is held. A name that did not resolve
                // may have been created between the look and the locks — a
                // union view another session built and committed just then —
                // and nothing here holds it: a reader can then take it and wait
                // for a table held here, while this session waits for it to
                // rebuild it (a deadlock seen once in 840 rounds of
                // tests/concurrency-schema.sh, shape `promotion`). Look again
                // now that the build locks are held, so nobody can create those
                // views any more; if a name resolves differently, let
                // everything go and start over.
                unsafe { pg_sys::AcceptInvalidationMessages() };
                if resolve(&names) == oids {
                    return;
                }
                None
            }
        };
        for h in taken.into_iter().rev() {
            unsafe {
                match h {
                    Held::Rel(oid, mode) => pg_sys::UnlockRelationOid(oid, mode),
                    Held::Adv(tag) => {
                        pg_sys::LockRelease(&tag, ex, false);
                    }
                }
            }
        }
        // Wait for the busy one alone, holding nothing new, then let it go.
        let Some(wait_for) = wait_for else {
            pgrx::check_for_interrupts!();
            continue;
        };
        unsafe {
            match wait_for {
                Held::Rel(oid, mode) => {
                    pg_sys::LockRelationOid(oid, mode);
                    pg_sys::UnlockRelationOid(oid, mode);
                }
                Held::Adv(tag) => {
                    pg_sys::LockAcquire(&tag, ex, false, false);
                    pg_sys::LockRelease(&tag, ex, false);
                }
            }
        }
        pgrx::check_for_interrupts!();
    }
}

fn resolve(names: &[String]) -> Vec<Option<pg_sys::Oid>> {
    if names.is_empty() {
        return Vec::new();
    }
    Spi::connect(|client| {
        client
            .select(
                "SELECT to_regclass(n)::oid FROM unnest($1::text[]) WITH ORDINALITY AS u(n, o) ORDER BY o",
                None,
                &[names.to_vec().into()],
            )
            .expect("relation lookup failed")
            .map(|r| r.get::<pg_sys::Oid>(1).ok().flatten())
            .collect()
    })
}
