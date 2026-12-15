//! Adjacency segments — spec 001 FR-002, FR-003, FR-014, FR-020.
//!
//! One row of `og_data.og_adj` holds up to [`CHUNK`] neighbours of a single node
//! for a single relation type in a single direction, as two aligned `int8[]`.
//! Expanding a node therefore reads *one heap tuple*, not `degree` index entries.
//!
//! Apache AGE stores each edge as an independent row and reaches neighbours
//! through a B-tree on the endpoint column: every hop costs `degree` index
//! probes plus `degree` random heap fetches. That is the gap this file closes.

use pgrx::prelude::*;

/// Neighbours per segment. 256 * 8B * 2 arrays = 4 KB, comfortably inside one
/// 8 KB heap page, which is what keeps the read sequential.
pub const CHUNK: i32 = 256;

/// The ordinary case: the tail segment exists and has room. A plain UPDATE,
/// which is what an append costs nearly every time.
const APPEND_TAIL: &str = "UPDATE og_data.og_adj a
        SET nbr = a.nbr || $4::int8, eid = a.eid || $5::int8, n = a.n + 1
      WHERE a.src = $1 AND a.etype = $2 AND a.dir = $3::text::\"char\"
        AND a.seq = (SELECT max(seq) FROM og_data.og_adj
                      WHERE src = $1 AND etype = $2 AND dir = $3::text::\"char\")
        AND a.n < $6
      RETURNING a.seq";

/// Open the segment past the tail (seq 0 when there is none). When two sessions
/// open the same one, the second waits on the first's insert and then takes the
/// conflict arm against the committed row instead of failing on the primary
/// key. `WHERE a.n < $6` makes a segment that filled up in the meantime return
/// no row rather than grow past `CHUNK`; that is the caller's cue to go round.
///
/// The target is the tail itself when the tail has room, not blindly the one
/// after it. We get here because the UPDATE saw a full tail — but under
/// contention that view is stale by now: someone else has usually opened the
/// next segment already. Aiming past *that* one leaves it behind with a single
/// neighbour, and nothing ever fills it again (16 writers on 4 nodes: 640
/// segments for 32,000 neighbours instead of 127).
const APPEND_OPEN: &str = "INSERT INTO og_data.og_adj AS a (src, etype, dir, seq, n, nbr, eid)
     VALUES ($1, $2, $3::text::\"char\",
             COALESCE((SELECT CASE WHEN t.n < $6 THEN t.seq ELSE t.seq + 1 END
                         FROM og_data.og_adj t
                        WHERE t.src = $1 AND t.etype = $2 AND t.dir = $3::text::\"char\"
                        ORDER BY t.seq DESC LIMIT 1), 0),
             1, ARRAY[$4::int8], ARRAY[$5::int8])
     ON CONFLICT (src, etype, dir, seq) DO UPDATE
        SET nbr = a.nbr || EXCLUDED.nbr, eid = a.eid || EXCLUDED.eid, n = a.n + 1
      WHERE a.n < $6
     RETURNING seq";

/// Losing the race for a new segment to writers who then fill it, this many
/// times in a row, is not contention — it is a bug.
const APPEND_ATTEMPTS: i32 = 8;

/// Append one neighbour to the tail segment, allocating a new chunk when the
/// tail is full.
///
/// This used to be "UPDATE the tail; if no row, INSERT at `max(seq) + 1`". Two
/// sessions appending to the same `(src, etype, dir)` with a full (or no) tail
/// both chose the same `seq` and the second died on the primary key. Nothing
/// showed it only because `alloc_id` holds the edge type's allocation row until
/// commit, which serialises every write of one relation type; that lock is not
/// this function's to rely on.
///
/// Only the insert needed fixing, so only the insert changed: it is now
/// `ON CONFLICT DO UPDATE`. Folding the tail update into the same statement
/// reads better and measured the same in time, but every append then takes a
/// row lock before its update, and that wrote 4–15% more WAL (100k appends,
/// one hub / 10k nodes). An advisory lock per `(src, etype, dir)` was the other
/// candidate: a round trip more on the hottest write path, and held to commit,
/// so a bulk transaction touching a hundred thousand nodes would hold two
/// hundred thousand of them and run out of `max_locks_per_transaction`.
///
/// The arrays stay aligned because both grow by exactly one element in the
/// same row update, and `n` moves with them.
pub fn append(src: i64, etype: i32, dir: char, nbr: i64, eid: i64) {
    let d = dir.to_string();
    for _ in 0..APPEND_ATTEMPTS {
        for sql in [APPEND_TAIL, APPEND_OPEN] {
            // Planned on every call: og_adj grows under a long write (see
            // `spiu::run_kept_by_key`).
            let (_, placed) = crate::spiu::run_kept_by_key(
                sql,
                &[
                    src.into(),
                    etype.into(),
                    d.clone().into(),
                    nbr.into(),
                    eid.into(),
                    CHUNK.into(),
                ],
            );
            if placed.is_some() {
                return;
            }
        }
    }
    error!(
        "adjacency append for node {src} (relation type {etype}, direction {dir}) found every \
         segment it tried full after {APPEND_ATTEMPTS} attempts"
    );
}

/// Append many neighbours at once — the bulk write path (D18).
///
/// Entry `k` puts `(nbrs[k], eids[k])` on `nodes[k]`'s `(etype, dir)` list.
/// Entries are grouped per node, in the order given, and laid out exactly as
/// that many `append` calls would lay them out: the tail segment filled up to
/// [`CHUNK`], then new segments of `CHUNK` each. That is one locking read of
/// the tails, one UPDATE for all tails and one INSERT for all new segments,
/// instead of one or two statements per entry — and a hub's segment array is
/// rewritten once per batch, not once per edge.
///
/// Concurrency: the tails are read `FOR UPDATE`, so an append racing for the
/// same tail waits. A segment another session opened past a tail we saw is a
/// primary-key conflict on our INSERT; those entries are skipped there
/// (`ON CONFLICT DO NOTHING`) and appended one at a time with `append`, which
/// already handles that race.
pub fn append_bulk(etype: i32, dir: char, nodes: &[i64], nbrs: &[i64], eids: &[i64]) {
    if nodes.is_empty() {
        return;
    }
    let d = dir.to_string();
    // Distinct nodes, first-appearance order.
    let mut distinct: Vec<i64> = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        for n in nodes {
            if seen.insert(*n) {
                distinct.push(*n);
            }
        }
    }
    let tails: std::collections::HashMap<i64, (i32, i32)> = Spi::connect(|client| {
        client
            .select(
                "SELECT a.src, a.seq, a.n FROM og_data.og_adj a
                  WHERE a.etype = $2 AND a.dir = $3::text::\"char\"
                    AND (a.src, a.seq) IN (SELECT src, max(seq) FROM og_data.og_adj
                                             WHERE src = ANY($1) AND etype = $2 AND dir = $3::text::\"char\"
                                             GROUP BY src)
                  FOR UPDATE",
                None,
                &[distinct.into(), etype.into(), d.clone().into()],
            )
            .expect("adjacency tail lookup failed")
            .filter_map(|r| Some((r.get::<i64>(1).ok()??, (r.get::<i32>(2).ok()??, r.get::<i32>(3).ok()??))))
            .collect()
    });

    // Where each entry goes: (node, seq) and whether that segment exists.
    // state per node: (current seq, fill of current seq, current seq exists)
    let mut state: std::collections::HashMap<i64, (i32, i32, bool)> = std::collections::HashMap::new();
    let (mut un, mut us, mut unbr, mut ueid, mut uord) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut inode, mut iseq, mut inbr, mut ieid, mut iord) = (vec![], vec![], vec![], vec![], vec![]);
    for k in 0..nodes.len() {
        let node = nodes[k];
        let st = state.entry(node).or_insert_with(|| match tails.get(&node) {
            Some((seq, n)) => (*seq, *n, true),
            // No segment yet: the first one is seq 0, opened by this batch.
            None => (-1, CHUNK, false),
        });
        if st.1 >= CHUNK {
            *st = (st.0 + 1, 0, false);
        }
        st.1 += 1;
        if st.2 {
            un.push(node);
            us.push(st.0);
            unbr.push(nbrs[k]);
            ueid.push(eids[k]);
            uord.push(k as i64);
        } else {
            inode.push(node);
            iseq.push(st.0);
            inbr.push(nbrs[k]);
            ieid.push(eids[k]);
            iord.push(k as i64);
        }
    }

    if !un.is_empty() {
        Spi::run_with_args(
            "UPDATE og_data.og_adj a
                SET nbr = a.nbr || g.nbrs, eid = a.eid || g.eids, n = a.n + g.c
               FROM (SELECT node, seq, array_agg(nbr ORDER BY ord) AS nbrs,
                            array_agg(eid ORDER BY ord) AS eids, count(*)::int4 AS c
                       FROM unnest($1::int8[], $2::int4[], $3::int8[], $4::int8[], $5::int8[])
                            AS u(node, seq, nbr, eid, ord)
                      GROUP BY node, seq) g
              WHERE a.src = g.node AND a.etype = $6 AND a.dir = $7::text::\"char\" AND a.seq = g.seq",
            &[un.into(), us.into(), unbr.into(), ueid.into(), uord.into(), etype.into(), d.clone().into()],
        )
        .expect("adjacency bulk append failed");
    }
    if !inode.is_empty() {
        let placed: std::collections::HashSet<(i64, i32)> = Spi::connect_mut(|client| {
            client
                .update(
                    "INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
                     SELECT node, $6, $7::text::\"char\", seq, count(*)::int4,
                            array_agg(nbr ORDER BY ord), array_agg(eid ORDER BY ord)
                       FROM unnest($1::int8[], $2::int4[], $3::int8[], $4::int8[], $5::int8[])
                            AS u(node, seq, nbr, eid, ord)
                      GROUP BY node, seq
                     ON CONFLICT (src, etype, dir, seq) DO NOTHING
                     RETURNING src, seq",
                    None,
                    &[
                        inode.clone().into(),
                        iseq.clone().into(),
                        inbr.clone().into(),
                        ieid.clone().into(),
                        iord.into(),
                        etype.into(),
                        d.into(),
                    ],
                )
                .expect("adjacency bulk insert failed")
                .filter_map(|r| Some((r.get::<i64>(1).ok()??, r.get::<i32>(2).ok()??)))
                .collect()
        });
        for k in 0..inode.len() {
            if !placed.contains(&(inode[k], iseq[k])) {
                append(inode[k], etype, dir, inbr[k], ieid[k]);
            }
        }
    }
}

/// Remove one edge from a segment. Keeps the two arrays aligned by splicing at
/// the same index.
pub fn remove(src: i64, etype: i32, dir: char, eid: i64) {
    let d = dir.to_string();
    Spi::run_with_args(
        "UPDATE og_data.og_adj a
            SET nbr = a.nbr[1 : i.idx - 1] || a.nbr[i.idx + 1 : array_length(a.nbr, 1)],
                eid = a.eid[1 : i.idx - 1] || a.eid[i.idx + 1 : array_length(a.eid, 1)],
                n   = a.n - 1
           FROM (SELECT src, etype, dir, seq, array_position(eid, $4::int8) AS idx
                   FROM og_data.og_adj
                  WHERE src = $1 AND etype = $2 AND dir = $3::text::\"char\"
                    AND $4::int8 = ANY(eid)
                  LIMIT 1) i
          WHERE a.src = i.src AND a.etype = i.etype AND a.dir = i.dir AND a.seq = i.seq",
        &[src.into(), etype.into(), d.clone().into(), eid.into()],
    )
    .expect("adjacency remove failed");

    // Reclaim emptied segments so scans stay dense.
    Spi::run_with_args(
        "DELETE FROM og_data.og_adj
          WHERE src = $1 AND etype = $2 AND dir = $3::text::\"char\" AND n = 0",
        &[src.into(), etype.into(), d.into()],
    )
    .ok();
}

/// Degree of a node for a relation type and direction — the statistic the
/// Cypher planner uses to pick an expansion order (spec 001 FR-015).
#[pg_extern(stable, parallel_safe, strict)]
pub fn og_degree(src: i64, etype: i32, dir: &str) -> i64 {
    crate::spiu::one::<i64>(
        "SELECT COALESCE(sum(n), 0)::int8 FROM og_data.og_adj
          WHERE src = $1 AND etype = $2 AND dir = $3::text::\"char\"",
        &[src.into(), etype.into(), dir.into()],
    )
    .expect("degree lookup failed")
    .unwrap_or(0)
}

/// Total degree across all relation types in a direction.
#[pg_extern(stable, parallel_safe, strict)]
pub fn og_degree_all(src: i64, dir: &str) -> i64 {
    crate::spiu::one::<i64>(
        "SELECT COALESCE(sum(n), 0)::int8 FROM og_data.og_adj
          WHERE src = $1 AND dir = $2::text::\"char\"",
        &[src.into(), dir.into()],
    )
    .expect("degree lookup failed")
    .unwrap_or(0)
}
