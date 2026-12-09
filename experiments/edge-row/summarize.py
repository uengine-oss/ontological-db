#!/usr/bin/env python3
"""Fold runs/*.json (bench.py) and runs/roundtrips.jsonl into results.json + markdown tables.

    python3 summarize.py [run-file ...]     default: every file in runs/
"""
import json, statistics, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
files = [Path(f) for f in sys.argv[1:]] or sorted((HERE / "runs").glob("*.json"))
runs = [json.loads(f.read_text()) | {"file": f.name} for f in files]

reads, writes = {}, {}
for r in runs:
    for q in r.get("reads", []):
        reads.setdefault((r["label"], q["query"]), []).append(q | {"run": r["file"]})
    for w in r.get("writes", []):
        writes.setdefault((r["label"], w["experiment"]), []).append(w | {"run": r["file"]})

REVIEW = {("dense", "1-hop"): ("0.163", "0.107"), ("dense", "2-hop"): ("0.494", "0.452"),
          ("dense", "3-hop"): ("4.26", "3.91"), ("dense", "reach 4"): ("—", "84 (BFS) / 117 (CTE)"),
          ("dense", "reach 6"): ("—", "557 (BFS) / 1,491 (CTE)"), ("dense", "reach 8"): ("—", "495 (BFS) / 2,981 (CTE)")}


def fmt(x):
    return "—" if x is None else (f"{x:,.1f}" if x >= 100 else f"{x:.2f}")


out = {"reads": [], "writes": []}
print("| dataset | query | rows | v1 og_cypher | v1 compiled SQL | v1 SQL, seqscan off | edge-row SQL | edge-row CTE | v1 walk | review v1 / edge-row |")
print("|---|---|---|---|---|---|---|---|---|---|")
for (label, q), rs in reads.items():
    med = {}
    for f in ("v1_cypher", "v1_sql", "v1_sql_noseq", "er_sql", "er_cte"):
        vals = [r["median_ms"][f] for r in rs if f in r["median_ms"]]
        med[f] = vals
    cell = lambda f: " / ".join(fmt(v) for v in med[f]) if med[f] else "—"
    rv = REVIEW.get((label, q), ("", ""))
    print(f"| {label} | {q} | {rs[0]['rows']} | {cell('v1_cypher')} | {cell('v1_sql')} | {cell('v1_sql_noseq')} | "
          f"{cell('er_sql')} | {cell('er_cte')} | {rs[0].get('v1_walk', '')} | {rv[0]} / {rv[1]} |")
    out["reads"].append({"dataset": label, "query": q, "cypher": rs[0]["cypher"], "rows": rs[0]["rows"],
                         "v1_walk": rs[0].get("v1_walk"),
                         "median_ms_per_run": {f: v for f, v in med.items() if v},
                         "load_per_run": [r["load"] for r in rs], "runs": [r["run"] for r in rs]})

print()
print("| dataset | write (20,000 rows) | v1 ms | edge-row ms | ratio | v1 growth MB | edge-row growth MB |")
print("|---|---|---|---|---|---|---|")
for (label, e), ws in writes.items():
    v1 = [w["median_ms"]["v1"] for w in ws if "median_ms" in w]
    er = [w["median_ms"]["er"] for w in ws if "median_ms" in w]
    if not v1:
        ms = [w["runs_ms"]["v1"][0] for w in ws]
        print(f"| {label} | {e} | {' / '.join(fmt(x) for x in ms)} | — | — | {ws[0].get('growth_mb')} | — |")
        out["writes"].append({"dataset": label, "experiment": e, "v1_ms": ms, "v1_growth_mb": ws[0].get("growth_mb")})
        continue
    g1 = [w["growth_mb_median"]["v1"] for w in ws]
    g2 = [w["growth_mb_median"]["er"] for w in ws]
    print(f"| {label} | {e} | {' / '.join(fmt(x) for x in v1)} | {' / '.join(fmt(x) for x in er)} | "
          f"{statistics.median(v1) / statistics.median(er):.0f}× | {' / '.join(map(str, g1))} | {' / '.join(map(str, g2))} |")
    out["writes"].append({"dataset": label, "experiment": e, "median_ms_per_run": {"v1": v1, "er": er},
                          "growth_mb_median_per_run": {"v1": g1, "er": g2},
                          "growth_bytes_first_rep": ws[0]["growth_bytes_first_rep"],
                          "load_per_run": [w["load"] for w in ws], "runs": [w["run"] for w in ws]})

rt = HERE / "runs" / "roundtrips.jsonl"
if rt.exists():
    out["roundtrips"] = [json.loads(l) for l in rt.read_text().splitlines() if l.strip()]
out["machine"] = runs[0]["machine"] if runs else None
out["graphs"] = {r["label"]: r["graph"] for r in runs}
(HERE / "results.json").write_text(json.dumps(out, indent=1, ensure_ascii=False))
