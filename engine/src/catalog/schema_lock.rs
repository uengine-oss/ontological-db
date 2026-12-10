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

use crate::catalog::labeling::CATALOG_LOCK_NS;
use pgrx::pg_sys;
use pgrx::prelude::*;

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
    /// The build lock of union view `(type_id, is_edge)` — whether or not the
    /// view exists yet; a reader may be creating it right now.
    ViewBuild(i32, bool),
}

enum Held {
    Rel(pg_sys::Oid),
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
/// What this cannot prevent is a session that already holds a lock the change
/// needs and is itself waiting for the catalog lock (a transaction that read
/// the type and then tries to grow it while another grower holds the catalog
/// lock). That is a real cycle; PostgreSQL's deadlock detector breaks it. The
/// Cypher write path avoids it by taking the catalog lock before its read part
/// when the write may grow the schema (`cypher::write_may_grow_schema`).
pub fn lock_all_or_nothing(needs: &[Need]) {
    if needs.is_empty() {
        return;
    }
    let names: Vec<String> = needs
        .iter()
        .filter_map(|n| match n {
            Need::Relation(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    let ae = pg_sys::AccessExclusiveLock as pg_sys::LOCKMODE;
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
                Need::Relation(_) => {
                    let oid = oids[rel_ix];
                    rel_ix += 1;
                    let Some(oid) = oid else { continue };
                    if unsafe { pg_sys::ConditionalLockRelationOid(oid, ae) } {
                        taken.push(Held::Rel(oid));
                    } else {
                        busy = Some(Held::Rel(oid));
                        break;
                    }
                }
            }
        }
        let Some(wait_for) = busy else { return };
        for h in taken.into_iter().rev() {
            unsafe {
                match h {
                    Held::Rel(oid) => pg_sys::UnlockRelationOid(oid, ae),
                    Held::Adv(tag) => {
                        pg_sys::LockRelease(&tag, ex, false);
                    }
                }
            }
        }
        // Wait for the busy one alone, holding nothing new, then let it go.
        unsafe {
            match wait_for {
                Held::Rel(oid) => {
                    pg_sys::LockRelationOid(oid, ae);
                    pg_sys::UnlockRelationOid(oid, ae);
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
