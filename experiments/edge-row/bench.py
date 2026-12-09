#!/usr/bin/env python3
"""Edge-row prototype vs the real v1 engine — reads and writes (D14).

Plain psql (no driver is installed on the bench machine). Every timing is
psql's own `\\timing` for one statement on one already-open connection: the
statement goes out, the whole result comes back (output to /dev/null).

    python3 bench.py reads  --port 28904 --db dense --label dense [--trails 3,4]
    python3 bench.py writes --port 28904 --db wr    --label std
    python3 bench.py all    ...   (both, as run for README.md)

Method (12-08-work.md §3): answers are checked equal across all forms FIRST,
then each form is run once to warm and 5 times measured, the forms interleaved
round by round so machine load hits them alike; the median is reported.

Reads, per query, in three or four forms:
  v1_cypher  SELECT * FROM og_cypher('g', <cypher>)             (the real thing)
  v1_sql     the statement og_cypher_sql() returns, run directly (no parse/
             compile/audit: the difference is the per-call overhead G1 removes)
  er_sql     the statement a compiler would emit for the edge-row layout, in
             the same shape v1 emits (one statement, jsonb `row` column)
  er_cte     reachability only: the same with the recursive-CTE walk instead
             of the PL/pgSQL BFS

Writes: see writes() below. Results go to results-<label>-<time>.json next to
this file; README.md tabulates them.
"""
import argparse, datetime, json, os, re, statistics, subprocess, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent

ap = argparse.ArgumentParser()
ap.add_argument("what", choices=["reads", "writes", "all"])
ap.add_argument("--host", default="127.0.0.1")
ap.add_argument("--port", required=True)
ap.add_argument("--db", required=True)
ap.add_argument("--label", required=True)
ap.add_argument("--psql", default=os.environ.get("OG_PSQL", "psql"))
ap.add_argument("--key", type=int, default=7, help="p_id of the start node")
ap.add_argument("--hops", default="1,2,3")
ap.add_argument("--reach", default="4,6,8")
ap.add_argument("--trails", default="3,4,5")
ap.add_argument("--reps", type=int, default=5)
ap.add_argument("--n", type=int, default=20000, help="rows per write experiment")
ap.add_argument("--only", help="writes: run only the experiment with this name")
ap.add_argument("--cypher-writes", action="store_true",
                help="also time the Cypher UNWIND write path once per experiment (slow: E17)")
a = ap.parse_args()


def psql(sql, tuples=True, check=True):
    args = [a.psql, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-h", a.host, "-p", str(a.port), "-d", a.db]
    if tuples:
        args.append("-At")
    r = subprocess.run(args, input=sql, text=True, capture_output=True)
    if check and r.returncode != 0:
        sys.exit(f"psql failed:\n{r.stderr}\n--- sql ---\n{sql[:2000]}")
    return r.stdout


def timed_session(statements):
    """Run statements on ONE connection with \\timing; return ms per statement.

    A statement may be a (setup, sql, teardown) tuple: all three run, only the
    middle one's time is kept (used for planner-setting variants)."""
    flat, keep = [], []
    for st in statements:
        parts = list(st) if isinstance(st, tuple) else [st]
        keep.append(len(flat) + (1 if isinstance(st, tuple) else 0))
        flat += parts
    script = "\\timing on\n\\o /dev/null\n" + "".join(s.rstrip().rstrip(";") + ";\n" for s in flat)
    out = psql(script, tuples=False)
    times = [float(m) for m in re.findall(r"^Time: ([0-9.]+) ms", out, re.M)]
    if len(times) != len(flat):
        sys.exit(f"expected {len(flat)} timings, got {len(times)}:\n{out[:3000]}")
    return [times[i] for i in keep]


NOSEQ = ("SET enable_seqscan = off", None, "RESET enable_seqscan")


def uptime():
    return open("/proc/loadavg").read().split()[:3]


def ids():
    g = psql("SELECT og_type_id('g','P'), og_type_id('g','K')").split("|")
    return int(g[0]), int(g[1])


T, R = ids()


def compiled(cypher):
    sql = psql(f"SELECT og_cypher_sql('g', $q${cypher}$q$)")
    # The compiled statement takes the query parameters as $1 jsonb; these
    # queries have none.
    return sql.replace("$1", "'{}'::jsonb").strip()


def cy(q):
    return f"SELECT * FROM og_cypher('g', $q${q}$q$)"


# ---------------------------------------------------------------- reads

def hop_query(k):
    pat = "(a:P {p_id: %d})" % a.key + "".join("-[:K]->(:P)" for _ in range(k - 1)) + "-[:K]->(c:P)"
    cypher = f"MATCH {pat} RETURN c.p_id"
    joins, conds = [], [f"n0.p_p_id = {a.key}"]
    for i in range(1, k + 1):
        joins.append(f"  JOIN er.edge e{i} ON e{i}.src = n{i-1}.id AND e{i}.type = ANY(ARRAY[{R}]::int4[])\n"
                     f"  JOIN er.n_{T} n{i} ON n{i}.id = e{i}.dst")
        conds += [f"e{i}.id <> e{j}.id" for j in range(1, i)]
    er = (f"SELECT jsonb_build_object('c.p_id', t.c0) AS row FROM (\n"
          f"SELECT to_jsonb(n{k}.p_p_id) AS c0 FROM er.n_{T} n0\n" + "\n".join(joins) +
          "\n WHERE " + "\n   AND ".join(conds) + "\n) t")
    return cypher, {"er_sql": er}


def reach_query(k):
    cypher = f"MATCH (a:P {{p_id: {a.key}}})-[:K*1..{k}]->(b:P) RETURN count(DISTINCT b.p_id) AS n"

    def shape(walk):
        return (f"SELECT jsonb_build_object('n', t.c0) AS row FROM (\n"
                f"SELECT count(DISTINCT n2.p_p_id) AS c0 FROM er.n_{T} n1\n"
                f"  CROSS JOIN LATERAL {walk} vl3\n"
                f"  JOIN er.n_{T} n2 ON n2.id = vl3.node\n"
                f" WHERE n1.p_p_id = {a.key}\n) t")
    return cypher, {"er_sql": shape(f"er.reach(n1.id, ARRAY[{R}]::int4[], 'o'::\"char\", 1, {k})"),
                    "er_cte": shape(f"er.reach_sql(n1.id, ARRAY[{R}]::int4[], 1, {k})")}


def trail_query(k):
    cypher = f"MATCH p=(a:P {{p_id: {a.key}}})-[:K*{k}..{k}]->(b:P) RETURN p, b.p_id"
    er = (f"SELECT jsonb_build_object('p', t.c0, 'b.p_id', t.c1) AS row FROM (\n"
          f"SELECT jsonb_build_array(to_jsonb(vl3.path)) AS c0, to_jsonb(n2.p_p_id) AS c1 FROM er.n_{T} n1\n"
          f"  CROSS JOIN LATERAL er.trails(n1.id, ARRAY[{R}]::int4[], {k}, {k}) vl3\n"
          f"  JOIN er.n_{T} n2 ON n2.id = vl3.node\n"
          f" WHERE n1.p_p_id = {a.key}\n) t")
    return cypher, {"er_sql": er}


def answer(sql):
    return sorted(psql(sql).splitlines())


def reads():
    qs = []
    qs += [(f"{k}-hop", *hop_query(k)) for k in map(int, filter(None, a.hops.split(",")))]
    qs += [(f"reach {k}", *reach_query(k)) for k in map(int, filter(None, a.reach.split(",")))]
    qs += [(f"trail {k}", *trail_query(k)) for k in map(int, filter(None, a.trails.split(",")))]
    out = []
    for name, cypher, er in qs:
        forms = {"v1_cypher": cy(cypher), "v1_sql": compiled(cypher), **er}
        if name.endswith("-hop") and name != "1-hop":
            # The plan v1's compiled SQL gets for fixed hops can be a parallel
            # seq scan of all of og_adj (unnest is estimated at 10 rows); this
            # form shows the same SQL with that path taken away.
            forms["v1_sql_noseq"] = (NOSEQ[0], forms["v1_sql"], NOSEQ[2])
        # 1. answers first
        ans = {f: answer("; ".join(s) if isinstance(s, tuple) else s) for f, s in forms.items()}
        ref = ans["v1_cypher"]
        for f, v in ans.items():
            if v != ref:
                sys.exit(f"{name}: {f} answered {len(v)} rows, v1_cypher {len(ref)} — not timing a wrong answer\n"
                         f"first diff: {next((x for x in zip(v, ref) if x[0] != x[1]), None)}")
        if name.startswith("reach"):
            # the count could agree by accident; the node sets must too
            dq = cypher.replace("count(DISTINCT b.p_id) AS n", "DISTINCT b.p_id")
            v1set = answer(cy(dq))
            erset = answer(f"SELECT to_jsonb(n2.p_p_id) FROM er.n_{T} n1 CROSS JOIN LATERAL "
                           f"er.reach(n1.id, ARRAY[{R}]::int4[], 'o', 1, {name.split()[1]}) vl "
                           f"JOIN er.n_{T} n2 ON n2.id = vl.node WHERE n1.p_p_id = {a.key}")
            v1set = sorted(json.loads(x)["b.p_id"] for x in v1set)
            erset = sorted(json.loads(x) for x in erset)
            if v1set != erset:
                sys.exit(f"{name}: reachable sets differ ({len(v1set)} vs {len(erset)})")
        # 2. warm once, then reps rounds, forms interleaved
        names = list(forms)
        stmts = [forms[f] for f in names]
        for _ in range(a.reps):
            stmts += [forms[f] for f in names]
        load0 = uptime()
        t = timed_session(stmts)
        load1 = uptime()
        per = {f: t[len(names) + i::len(names)] for i, f in enumerate(names)}
        row = {"query": name, "cypher": cypher, "rows": len(ref), "load": [load0, load1],
               "median_ms": {f: round(statistics.median(v), 3) for f, v in per.items()},
               "runs_ms": per, "sql": forms}
        if name.startswith("reach") or name.startswith("trail"):
            row["v1_walk"] = "og_reach" if "og_reach(" in forms["v1_sql"] else "og_vlp"
        out.append(row)
        m = row["median_ms"]
        print(f"{a.label:6} {name:8} rows={len(ref):7} " +
              "  ".join(f"{f}={m[f]:9.3f}" for f in names) + f"  load={load0[0]}", flush=True)
    return out


# ---------------------------------------------------------------- writes

V1_RELS = ["og_data.og_node", "og_data.og_edge", "og_data.og_adj", "og_data.og_id_alloc",
           "og_data.n_{T}", "og_data.e_{R}"]
ER_RELS = ["er.edge", "er.n_{T}"]


def sizes():
    rels = [r.format(T=T, R=R) for r in V1_RELS + ER_RELS]
    q = "SELECT " + ", ".join(f"pg_total_relation_size('{r}')" for r in rels)
    vals = list(map(int, psql(q).split("|")))
    return dict(zip(rels, vals))


def writes():
    """Each experiment n (= 20,000) rows, `reps` times, v1 and prototype interleaved.

    v1 is the real write path: og_create_edge / og_create_node, the fastest
    supported route (no Cypher parse/compile per row; it does check both
    endpoints). Row by row = a server-side PL/pgSQL loop calling it once per
    row, one transaction; one statement = SELECT og_create_edge(...) FROM a set.
    The prototype side is a plain INSERT, row by row in the same kind of loop,
    or INSERT ... SELECT. Sizes: growth of pg_total_relation_size of every
    relation the write touches, measured right after the commit (dead tuples
    the write left behind included — that is the cost of rewriting segments).
    """
    n = a.n
    targets = f"(SELECT id FROM og_data.n_{T} ORDER BY id LIMIT {n})"
    psql(f"CREATE TABLE IF NOT EXISTS public.wr_targets AS SELECT id, row_number() OVER (ORDER BY id) AS k "
         f"FROM {targets} t; ANALYZE public.wr_targets;")
    have = int(psql("SELECT count(*) FROM public.wr_targets"))
    if have < n:
        sys.exit(f"need {n} nodes, have {have}")

    def hub(side, rep):
        # a fresh hub node per rep and side, created through the engine
        key = -(1000 * (1 if side == "v1" else 2) + rep)
        if side == "v1":
            return int(psql(f"SELECT og_create_node('g','P','{{\"p_id\": {key}}}'::jsonb)"))
        return int(psql(f"INSERT INTO er.n_{T} (id, p_p_id) VALUES (nextval('er.id_seq'), {key}) RETURNING id"))

    exps = {
        "hub, row by row": {
            "v1": lambda h: f"DO $$DECLARE t int8; BEGIN FOR t IN SELECT id FROM public.wr_targets LOOP "
                            f"PERFORM og_create_edge('g','K',{h},t); END LOOP; END$$",
            "er": lambda h: f"DO $$DECLARE t int8; BEGIN FOR t IN SELECT id FROM public.wr_targets LOOP "
                            f"INSERT INTO er.edge (id, type, src, dst) VALUES (nextval('er.id_seq'), {R}, {h}, t); "
                            f"END LOOP; END$$"},
        "hub, one statement": {
            "v1": lambda h: f"SELECT count(og_create_edge('g','K',{h},id)) FROM public.wr_targets",
            "er": lambda h: f"INSERT INTO er.edge (id, type, src, dst) "
                            f"SELECT nextval('er.id_seq'), {R}, {h}, id FROM public.wr_targets"},
        "spread, row by row": {
            # node k -> node k+1 (wrapping): every edge goes to a different
            # source's and a different target's adjacency
            "v1": lambda h: f"DO $$DECLARE r record; BEGIN FOR r IN SELECT a.id s, b.id d FROM public.wr_targets a "
                            f"JOIN public.wr_targets b ON b.k = a.k % {n} + 1 LOOP "
                            f"PERFORM og_create_edge('g','K',r.s,r.d); END LOOP; END$$",
            "er": lambda h: f"DO $$DECLARE r record; BEGIN FOR r IN SELECT a.id s, b.id d FROM public.wr_targets a "
                            f"JOIN public.wr_targets b ON b.k = a.k % {n} + 1 LOOP "
                            f"INSERT INTO er.edge (id, type, src, dst) VALUES (nextval('er.id_seq'), {R}, r.s, r.d); "
                            f"END LOOP; END$$"},
        "spread, one statement": {
            "v1": lambda h: f"SELECT count(og_create_edge('g','K',a.id,b.id)) FROM public.wr_targets a "
                            f"JOIN public.wr_targets b ON b.k = a.k % {n} + 1",
            "er": lambda h: f"INSERT INTO er.edge (id, type, src, dst) SELECT nextval('er.id_seq'), {R}, a.id, b.id "
                            f"FROM public.wr_targets a JOIN public.wr_targets b ON b.k = a.k % {n} + 1"},
        "nodes, row by row": {
            "v1": lambda h: f"DO $$DECLARE i int; BEGIN FOR i IN 1..{n} LOOP "
                            f"PERFORM og_create_node('g','P',jsonb_build_object('p_id', 100000+i, 'name', 'w'||i)); "
                            f"END LOOP; END$$",
            "er": lambda h: f"DO $$DECLARE i int; BEGIN FOR i IN 1..{n} LOOP "
                            f"INSERT INTO er.n_{T} (id, p_p_id, p_name) VALUES (nextval('er.id_seq'), 100000+i, 'w'||i); "
                            f"END LOOP; END$$"},
        "nodes, one statement": {
            "v1": lambda h: f"SELECT count(og_create_node('g','P',jsonb_build_object('p_id', 100000+i, 'name', 'w'||i))) "
                            f"FROM generate_series(1,{n}) i",
            "er": lambda h: f"INSERT INTO er.n_{T} (id, p_p_id, p_name) SELECT nextval('er.id_seq'), 100000+i, 'w'||i "
                            f"FROM generate_series(1,{n}) i"},
    }
    out = []
    for name, sides in exps.items():
        if a.only and name != a.only:
            continue
        runs = {"v1": [], "er": []}
        grow = {"v1": [], "er": []}
        load0 = uptime()
        for rep in range(a.reps):
            for side in ("v1", "er"):
                h = hub(side, rep) if name.startswith("hub") else None
                psql("CHECKPOINT")
                s0 = sizes()
                ms = timed_session([sides[side](h)])[0]
                s1 = sizes()
                runs[side].append(ms)
                rels = [r for r in s0 if (r.startswith("er.") == (side == "er"))]
                grow[side].append({r: s1[r] - s0[r] for r in rels})
        load1 = uptime()
        row = {"experiment": name, "rows": n, "load": [load0, load1], "runs_ms": runs,
               "median_ms": {s: round(statistics.median(v), 1) for s, v in runs.items()},
               "growth_bytes_first_rep": {s: grow[s][0] for s in grow},
               "growth_mb_median": {s: round(statistics.median(sum(g.values()) for g in grow[s]) / 1048576, 2)
                                    for s in grow}}
        out.append(row)
        print(f"{a.label:6} {name:22} v1={row['median_ms']['v1']:9.1f} ms  er={row['median_ms']['er']:8.1f} ms"
              f"  grow v1={row['growth_mb_median']['v1']:6.2f} MB er={row['growth_mb_median']['er']:5.2f} MB"
              f"  load={load0[0]}", flush=True)

    if a.cypher_writes:
        # The Cypher route, once: UNWIND a list of keys, MATCH both ends, CREATE.
        keys = psql(f"SELECT json_agg(p_p_id) FROM og_data.n_{T} WHERE p_p_id > 0 AND p_p_id <= {n}").strip()
        h = hub("v1", 99)
        hk = psql(f"SELECT p_p_id FROM og_data.n_{T} WHERE id = {h}").strip()
        s0 = sizes()
        ms = timed_session([f"SELECT count(*) FROM og_cypher('g', $q$UNWIND $ks AS k MATCH (h:P {{p_id: {hk}}}), "
                            f"(b:P {{p_id: k}}) CREATE (h)-[:K]->(b)$q$, $j${{\"ks\": {keys}}}$j$::jsonb)"])[0]
        s1 = sizes()
        out.append({"experiment": "hub, Cypher UNWIND (v1 only, 1 run)", "rows": n, "runs_ms": {"v1": [ms]},
                    "growth_mb": round(sum(s1[r] - s0[r] for r in s0 if not r.startswith("er.")) / 1048576, 2),
                    "load": uptime()})
        print(f"{a.label:6} hub via Cypher UNWIND  v1={ms:9.1f} ms (1 run)", flush=True)
    return out


def machine():
    cpu = next((l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), "?")
    settings = psql("SELECT string_agg(name||'='||setting, ' ' ORDER BY name) FROM pg_settings WHERE name IN "
                    "('shared_buffers','work_mem','fsync','wal_level','max_wal_size','jit','server_version',"
                    "'synchronous_commit','random_page_cost','effective_cache_size')").strip()
    return {"cpu": cpu, "cores": os.cpu_count(), "pg": settings}


res = {"label": a.label, "db": a.db, "started": datetime.datetime.now().isoformat(timespec="seconds"),
       "machine": machine(), "key": a.key, "reps": a.reps,
       "graph": psql("SELECT (SELECT count(*) FROM og_data.og_node) || ' nodes, ' || "
                     "(SELECT count(*) FROM og_data.og_edge) || ' edges'").strip()}
if a.what in ("reads", "all"):
    res["reads"] = reads()
if a.what in ("writes", "all"):
    res["writes"] = writes()
res["finished"] = datetime.datetime.now().isoformat(timespec="seconds")
path = HERE / "runs" / f"{a.label}-{a.what}-{datetime.datetime.now():%Y%m%dT%H%M%S}.json"
path.parent.mkdir(exist_ok=True)
path.write_text(json.dumps(res, indent=1))
print("wrote", path)
