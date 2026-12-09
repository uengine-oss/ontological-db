#!/usr/bin/env python3
"""Build the 12-08 standard dataset THROUGH THE REAL ENGINE (og_cypher).

20,000 nodes of type P (p_id 1..20000), 60,000 edges K (3 outgoing per node,
distinct targets, no self loops, fixed seed). Nodes and edges are created by
Cypher `UNWIND $rows ... CREATE`, in batches, so the v1 tables hold exactly what
the engine writes (E17: this takes minutes). Then og_check_integrity().

    python3 load_std_cypher.py --port 28904 --db std [--nodes 20000 --out 3]
"""
import argparse, json, random, subprocess, sys, time

ap = argparse.ArgumentParser()
ap.add_argument("--host", default="127.0.0.1")
ap.add_argument("--port", required=True)
ap.add_argument("--db", required=True)
ap.add_argument("--psql", default="psql")
ap.add_argument("--nodes", type=int, default=20000)
ap.add_argument("--out", type=int, default=3)
ap.add_argument("--batch", type=int, default=5000)
a = ap.parse_args()


def psql(sql):
    r = subprocess.run([a.psql, "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-h", a.host, "-p", a.port, "-d", a.db],
                       input=sql, text=True, capture_output=True)
    if r.returncode != 0:
        sys.exit(r.stderr)
    return r.stdout


def cypher(q, params):
    p = json.dumps(params).replace("$j$", "")
    return psql(f"SELECT count(*) FROM og_cypher('g', $q${q}$q$, $j${p}$j$::jsonb);")


t0 = time.time()
psql("SELECT og_create_graph('g');")
ids = list(range(1, a.nodes + 1))
for i in range(0, len(ids), a.batch):
    cypher("UNWIND $ids AS i CREATE (:P {p_id: i, name: 'n' + toString(i)})", {"ids": ids[i:i + a.batch]})
psql("SELECT og_create_index('g','P','p_id'); ANALYZE;")
t1 = time.time()

rnd = random.Random(42)
rows = []
for s in ids:
    for d in rnd.sample(range(1, a.nodes + 1), a.out + 1):
        if d != s and len([r for r in rows[-a.out:] if r["a"] == s]) < a.out:
            rows.append({"a": s, "b": d})
for i in range(0, len(rows), a.batch):
    # toInteger: E15 (a map value compared with an int column is text otherwise)
    cypher("UNWIND $rows AS r MATCH (a:P {p_id: toInteger(r.a)}), (b:P {p_id: toInteger(r.b)}) "
           "CREATE (a)-[:K]->(b)", {"rows": rows[i:i + a.batch]})
psql("VACUUM ANALYZE;")
t2 = time.time()
print(psql("SELECT (SELECT count(*) FROM og_data.og_node), (SELECT count(*) FROM og_data.og_edge), "
           "(SELECT count(*) FROM og_check_integrity());").strip(),
      f"nodes {t1 - t0:.1f}s edges {t2 - t1:.1f}s")
