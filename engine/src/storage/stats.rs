//! Storage statistics — spec 001 FR-015, FR-019.
//!
//! Two audiences: the Cypher planner (cardinality & selectivity) and operators /
//! agents (fragmentation, degree distribution, supernodes).

use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::json;

/// Per-type instance counts and degree distribution for one graph.
#[pg_extern(stable, strict)]
fn og_graph_stats(graph: &str) -> JsonB {
    let gid = crate::catalog::types::graph_id(graph);

    let (nodes, edges) = crate::spiu::two::<i64, i64>(
        "SELECT (SELECT count(*) FROM og_data.og_node n
                   JOIN og_catalog.type t ON t.type_id = n.type_id WHERE t.graph_id = $1),
                (SELECT count(*) FROM og_data.og_edge e
                   JOIN og_catalog.type t ON t.type_id = e.type_id WHERE t.graph_id = $1)",
        &[gid.into()],
    )
    .expect("count failed");

    let types: Vec<serde_json::Value> = Spi::connect(|client| {
        client
            .select(
                "SELECT t.name, t.kind::text, t.is_abstract,
                        COALESCE((SELECT count(*) FROM og_data.og_node n WHERE n.type_id = t.type_id), 0)
                      + COALESCE((SELECT count(*) FROM og_data.og_edge e WHERE e.type_id = t.type_id), 0)
                   FROM og_catalog.type t WHERE t.graph_id = $1 ORDER BY t.name",
                None,
                &[gid.into()],
            )
            .expect("type stats failed")
            .map(|r| {
                json!({
                    "name": r.get::<String>(1).unwrap(),
                    "kind": r.get::<String>(2).unwrap(),
                    "abstract": r.get::<bool>(3).unwrap().unwrap_or(false),
                    "instances": r.get::<i64>(4).unwrap().unwrap_or(0),
                })
            })
            .collect()
    });

    let (segments, fill, supernodes) = Spi::connect(|client| {
        client
            .select(
                "SELECT count(*)::int8,
                        COALESCE(avg(n)::float8, 0),
                        count(*) FILTER (WHERE seq > 0)::int8
                   FROM og_data.og_adj",
                None,
                &[],
            )
            .expect("segment stats failed")
            .next()
            .map(|r| {
                (
                    r.get::<i64>(1).unwrap().unwrap_or(0),
                    r.get::<f64>(2).unwrap().unwrap_or(0.0),
                    r.get::<i64>(3).unwrap().unwrap_or(0),
                )
            })
            .unwrap_or((0, 0.0, 0))
    });

    let chunk = crate::storage::adjacency::CHUNK as f64;
    JsonB(json!({
        "graph": graph,
        "nodes": nodes.unwrap_or(0),
        "edges": edges.unwrap_or(0),
        "types": types,
        "adjacency": {
            "segments": segments,
            "avg_fill": fill,
            "chunk_size": chunk,
            // 1.0 = perfectly packed; lower means reorganisation will help.
            "packing_ratio": if segments > 0 { fill / chunk } else { 1.0 },
            "chunked_supernodes": supernodes,
        }
    }))
}

/// Degree histogram — used to spot supernodes before they hurt (FR-020).
#[pg_extern(stable, strict)]
fn og_degree_distribution(graph: &str) -> JsonB {
    let gid = crate::catalog::types::graph_id(graph);
    let buckets: Vec<serde_json::Value> = Spi::connect(|client| {
        client
            .select(
                "WITH d AS (
                     SELECT a.src, sum(a.n) AS deg
                       FROM og_data.og_adj a
                       JOIN og_data.og_node nd ON nd.id = a.src
                       JOIN og_catalog.type t ON t.type_id = nd.type_id AND t.graph_id = $1
                      WHERE a.dir = 'o'
                      GROUP BY a.src)
                 SELECT width_bucket(deg, 0, 1024, 8) AS b, count(*)::int8, max(deg)::int8
                   FROM d GROUP BY b ORDER BY b",
                None,
                &[gid.into()],
            )
            .expect("degree distribution failed")
            .map(|r| {
                json!({
                    "bucket": r.get::<i32>(1).unwrap(),
                    "nodes": r.get::<i64>(2).unwrap().unwrap_or(0),
                    "max_degree": r.get::<i64>(3).unwrap().unwrap_or(0),
                })
            })
            .collect()
    });
    JsonB(json!({ "graph": graph, "buckets": buckets }))
}

/// Online reorganisation — spec 001 FR-018.
///
/// Repacks fragmented adjacency segments for a graph without blocking readers:
/// each node's segments are rewritten in one small transaction-local update.
#[pg_extern]
fn og_reorganize(graph: &str) -> i64 {
    let gid = crate::catalog::types::graph_id(graph);
    let targets: Vec<(i64, i32, String)> = Spi::connect(|client| {
        client
            .select(
                "SELECT a.src, a.etype, a.dir::text
                   FROM og_data.og_adj a
                   JOIN og_data.og_node nd ON nd.id = a.src
                   JOIN og_catalog.type t ON t.type_id = nd.type_id AND t.graph_id = $1
                  GROUP BY a.src, a.etype, a.dir
                 HAVING count(*) > 1 AND sum(a.n) <= count(*) * $2 - $2",
                None,
                &[gid.into(), crate::storage::adjacency::CHUNK.into()],
            )
            .expect("reorg scan failed")
            .filter_map(|r| {
                Some((r.get::<i64>(1).ok()??, r.get::<i32>(2).ok()??, r.get::<String>(3).ok()??))
            })
            .collect()
    });

    let mut repacked = 0i64;
    for (src, etype, dir) in targets {
        Spi::run_with_args(
            "WITH flat AS (
                 SELECT u.nbr, u.eid,
                        ((row_number() OVER (ORDER BY a.seq)) - 1) / $4 AS newseq
                   FROM og_data.og_adj a, LATERAL unnest(a.nbr, a.eid) AS u(nbr, eid)
                  WHERE a.src = $1 AND a.etype = $2 AND a.dir = $3::text::\"char\"),
             packed AS (
                 SELECT newseq, count(*)::int4 AS n,
                        array_agg(nbr) AS nbr, array_agg(eid) AS eid
                   FROM flat GROUP BY newseq),
             wipe AS (
                 DELETE FROM og_data.og_adj
                  WHERE src = $1 AND etype = $2 AND dir = $3::text::\"char\")
             INSERT INTO og_data.og_adj (src, etype, dir, seq, n, nbr, eid)
             SELECT $1, $2, $3::text::\"char\", newseq::int4, n, nbr, eid FROM packed",
            &[src.into(), etype.into(), dir.into(), (crate::storage::adjacency::CHUNK as i64).into()],
        )
        .expect("repack failed");
        repacked += 1;
    }
    repacked
}

/// Structural integrity checker — spec 009 FR-015.
///
/// Cross-checks registry, typed tables and adjacency segments. Returns one row
/// per inconsistency; an empty result is the pass condition.
#[pg_extern(stable)]
fn og_check_integrity() -> TableIterator<
    'static,
    (
        name!(kind, String),
        name!(entity_id, Option<i64>),
        name!(detail, String),
    ),
> {
    let mut findings: Vec<(String, Option<i64>, String)> = Vec::new();

    Spi::connect(|client| {
        // 1. adjacency entries pointing at edges that no longer exist
        let rows = client
            .select(
                "SELECT DISTINCT e FROM og_data.og_adj a, LATERAL unnest(a.eid) AS e
                  WHERE NOT EXISTS (SELECT 1 FROM og_data.og_edge x WHERE x.id = e) LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 1 failed");
        for r in rows {
            findings.push((
                "dangling_adjacency".into(),
                r.get::<i64>(1).ok().flatten(),
                "adjacency references a non-existent edge".into(),
            ));
        }

        // 2. edges whose adjacency entry is missing in either direction
        let rows = client
            .select(
                "SELECT e.id FROM og_data.og_edge e
                  WHERE NOT EXISTS (
                        SELECT 1 FROM og_data.og_adj a
                         WHERE a.src = e.src AND a.dir = 'o' AND e.id = ANY(a.eid))
                     OR NOT EXISTS (
                        SELECT 1 FROM og_data.og_adj a
                         WHERE a.src = e.dst AND a.dir = 'i' AND e.id = ANY(a.eid))
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 2 failed");
        for r in rows {
            findings.push((
                "missing_adjacency".into(),
                r.get::<i64>(1).ok().flatten(),
                "edge is not reachable from one of its endpoints".into(),
            ));
        }

        // 3. array length vs n
        let rows = client
            .select(
                "SELECT src FROM og_data.og_adj
                  WHERE n <> COALESCE(array_length(nbr,1),0)
                     OR COALESCE(array_length(nbr,1),0) <> COALESCE(array_length(eid,1),0)
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 3 failed");
        for r in rows {
            findings.push((
                "segment_length_mismatch".into(),
                r.get::<i64>(1).ok().flatten(),
                "segment count does not match array length".into(),
            ));
        }

        // 4. registry vs typed table
        let rows = client
            .select(
                "SELECT n.id FROM og_data.og_node n
                  WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = n.type_id)
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 4 failed");
        for r in rows {
            findings.push((
                "orphan_node".into(),
                r.get::<i64>(1).ok().flatten(),
                "node references an unknown type".into(),
            ));
        }

        // 5. edges whose endpoint node does not exist. Check 1 does not catch
        //    this: the edge row is still there, only the node is gone — which
        //    is what dropping an endpoint's type used to leave (SV-02). A
        //    virtual node has no registry row by design, so an endpoint whose
        //    type is mapped elsewhere (`og_catalog.mapping`) is not missing.
        let rows = client
            .select(
                "SELECT e.id,
                        CASE WHEN NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = e.src)
                              AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m
                                               WHERE m.type_id = og_id_type(e.src))
                             THEN format('source node %s does not exist', e.src)
                             ELSE format('target node %s does not exist', e.dst) END
                   FROM og_data.og_edge e
                  WHERE (NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = e.src)
                         AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m
                                          WHERE m.type_id = og_id_type(e.src)))
                     OR (NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = e.dst)
                         AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m
                                          WHERE m.type_id = og_id_type(e.dst)))
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 5 failed");
        for r in rows {
            findings.push((
                "dangling_endpoint".into(),
                r.get::<i64>(1).ok().flatten(),
                r.get::<String>(2).ok().flatten().unwrap_or_default(),
            ));
        }

        // 6. the edge registry against each relation type's own table. Every
        //    write path inserts and deletes both; a difference means one half
        //    of a write survived without the other. Only stored relation
        //    tables (`e_<tid>`) qualify: TypeQL reifies its relations as nodes
        //    (`n_<tid>`), and a view has nothing to compare.
        let tables: Vec<(i32, String)> = client
            .select(
                "SELECT t.type_id, t.storage_table
                   FROM og_catalog.type t
                   JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                  WHERE t.kind = 'r' AND c.relkind IN ('r', 'p')
                    AND t.storage_table LIKE 'og\\_data.e\\_%'
                  ORDER BY t.type_id",
                None,
                &[],
            )
            .expect("integrity scan 6 failed")
            .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)))
            .collect();
        let mut mismatches = 0usize;
        for (tid, table) in tables {
            if mismatches >= 100 {
                break;
            }
            let rows = client
                .select(
                    &format!(
                        "SELECT COALESCE(r.id, x.id),
                                CASE WHEN x.id IS NULL THEN 'registered edge has no row in {table}'
                                     WHEN r.id IS NULL THEN 'row of {table} is not in og_edge'
                                     ELSE 'og_edge and {table} disagree on src/dst' END
                           FROM (SELECT id, src, dst FROM og_data.og_edge WHERE type_id = $1) r
                           FULL JOIN {table} x ON x.id = r.id
                          WHERE r.id IS NULL OR x.id IS NULL
                             OR r.src IS DISTINCT FROM x.src OR r.dst IS DISTINCT FROM x.dst
                          LIMIT {}",
                        100 - mismatches
                    ),
                    None,
                    &[tid.into()],
                )
                .expect("integrity scan 6 failed");
            for r in rows {
                mismatches += 1;
                findings.push((
                    "edge_table_mismatch".into(),
                    r.get::<i64>(1).ok().flatten(),
                    r.get::<String>(2).ok().flatten().unwrap_or_default(),
                ));
            }
        }

        // 7. role players with nothing behind them: an unknown role, a relation
        //    instance that is neither an edge nor (TypeQL's reified form) a
        //    node, or a player that does not exist and is not virtual.
        let rows = client
            .select(
                "SELECT rp.edge_id,
                        CASE WHEN NOT EXISTS (SELECT 1 FROM og_catalog.role r WHERE r.role_id = rp.role_id)
                               THEN format('role %s does not exist', rp.role_id)
                             WHEN NOT EXISTS (SELECT 1 FROM og_data.og_edge e WHERE e.id = rp.edge_id)
                              AND NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = rp.edge_id)
                               THEN 'relation instance does not exist'
                             ELSE format('player %s does not exist', rp.player_id) END
                   FROM og_data.og_role_player rp
                  WHERE NOT EXISTS (SELECT 1 FROM og_catalog.role r WHERE r.role_id = rp.role_id)
                     OR (NOT EXISTS (SELECT 1 FROM og_data.og_edge e WHERE e.id = rp.edge_id)
                         AND NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = rp.edge_id))
                     OR (NOT EXISTS (SELECT 1 FROM og_data.og_node n WHERE n.id = rp.player_id)
                         AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m
                                          WHERE m.type_id = og_id_type(rp.player_id)))
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 7 failed");
        for r in rows {
            findings.push((
                "orphan_role_player".into(),
                r.get::<i64>(1).ok().flatten(),
                r.get::<String>(2).ok().flatten().unwrap_or_default(),
            ));
        }

        // 8. history tables whose type is gone. `h_<tid>` does not depend on
        //    the storage table it copies, so nothing drops it by cascade.
        let rows = client
            .select(
                "SELECT c.relname::text
                   FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE n.nspname = 'og_data' AND c.relkind IN ('r', 'p')
                    AND c.relname ~ '^h_[0-9]{1,9}$'
                    AND NOT EXISTS (SELECT 1 FROM og_catalog.type t
                                     WHERE t.type_id = substr(c.relname, 3)::int4)
                  ORDER BY 1 LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 8 failed");
        for r in rows {
            let rel = r.get::<String>(1).ok().flatten().unwrap_or_default();
            findings.push((
                "orphan_history_table".into(),
                None,
                format!("og_data.{rel} belongs to a type that no longer exists"),
            ));
        }

        // 9. registry rows of types the catalog no longer has (check 4 covers
        //    og_node). Type ids are never reused, so such a row cannot belong
        //    to anything live. For og_adj both the relation type and the node
        //    whose segment it is count: a node's segments outlive it otherwise.
        let rows = client
            .select(
                "(SELECT e.id, format('og_edge row of unknown type %s', e.type_id)
                    FROM og_data.og_edge e
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = e.type_id)
                   LIMIT 100)
                 UNION ALL
                 (SELECT a.src, format('og_adj segment (etype %s, dir %s, seq %s) of unknown type',
                                       a.etype, a.dir, a.seq)
                    FROM og_data.og_adj a
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = a.etype)
                      OR NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = og_id_type(a.src))
                   LIMIT 100)
                 UNION ALL
                 (SELECT NULL::int8, format('og_id_alloc row of unknown type %s', a.type_id)
                    FROM og_data.og_id_alloc a
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = a.type_id)
                   LIMIT 100)
                 UNION ALL
                 (SELECT s.entity_id, 'og_embedding_state row of unknown type'
                    FROM og_data.og_embedding_state s
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = og_id_type(s.entity_id))
                   LIMIT 100)
                 UNION ALL
                 (SELECT s.entity_id, 'og_source row of unknown type'
                    FROM og_data.og_source s
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = og_id_type(s.entity_id))
                   LIMIT 100)
                 UNION ALL
                 (SELECT i.entity_id, 'og_iri row of unknown type'
                    FROM og_data.og_iri i
                   WHERE NOT EXISTS (SELECT 1 FROM og_catalog.type t WHERE t.type_id = og_id_type(i.entity_id))
                   LIMIT 100)",
                None,
                &[],
            )
            .expect("integrity scan 9 failed");
        for r in rows {
            findings.push((
                "orphan_registry_row".into(),
                r.get::<i64>(1).ok().flatten(),
                r.get::<String>(2).ok().flatten().unwrap_or_default(),
            ));
        }

        // 10. declared properties against the columns that are really there
        //     (SV-24). `data_type` holds a PostgreSQL type name as written by
        //     `map_data_type` — `int8`, `timestamptz`, `vector(4)`, `text[]` —
        //     or TypeQL's `value_type_sql`, so `to_regtype` reads every form;
        //     comparing OIDs ignores the typmod, which `vector(N)` carries. A
        //     name that does not resolve (an extension type that is not
        //     installed) is left to the missing-column test alone.
        //
        //     Excluded on purpose: types with no storage relation (abstract,
        //     attribute types outside TypeQL), and mapped types — their
        //     storage is a view over someone else's rows and drifts with the
        //     source, which is a different question (SV-23). Widening to text
        //     at write time updates the catalog in the same step, so a
        //     difference after it means the ALTER did not happen.
        let rows = client
            .select(
                "SELECT format('%s.%s: declared %s, column %s is %s',
                               t.name, p.name, p.data_type, p.column_name,
                               COALESCE(format_type(a.atttypid, a.atttypmod), 'missing'))
                   FROM og_catalog.property p
                   JOIN og_catalog.type t ON t.type_id = p.type_id
                   JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                   LEFT JOIN pg_attribute a
                          ON a.attrelid = c.oid AND a.attname = p.column_name
                         AND a.attnum > 0 AND NOT a.attisdropped
                  WHERE c.relkind IN ('r', 'p')
                    AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m WHERE m.type_id = t.type_id)
                    AND (a.attname IS NULL
                         OR (to_regtype(p.data_type) IS NOT NULL
                             AND a.atttypid <> to_regtype(p.data_type)::oid))
                  ORDER BY t.type_id, p.name
                  LIMIT 100",
                None,
                &[],
            )
            .expect("integrity scan 10 failed");
        for r in rows {
            findings.push((
                "property_column_drift".into(),
                None,
                r.get::<String>(1).ok().flatten().unwrap_or_default(),
            ));
        }
    });

    TableIterator::new(findings)
}
