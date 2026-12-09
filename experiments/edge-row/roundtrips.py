#!/usr/bin/env python3
"""Per-RUN cost of the Bolt path, split (D14 Part B, storage review "질의 간 왕복").

The same key lookup, timed four ways, each over ONE already-open connection,
median of N after a warm-up:

  sql      the compiled SQL (og_cypher_sql) sent directly            psql, 1 statement
  cypher   SELECT * FROM og_cypher(...)                              psql, 1 statement
  four     og_cypher_check + og_cypher_columns + og_cypher
           (+ og_cypher_stats for a write): the gateway's calls      psql, sum of 3-4 statements
  bolt     a RUN+PULL through the real gateway (ontological-bolt)    minimal Bolt 4.4 client below

psql speaks the simple protocol (one round trip per statement). The gateway's
`postgres` crate prepares every statement it sends as text (Parse/Describe,
then Bind/Execute: two round trips per call), which is why `bolt` can cost
more than `four`.

    python3 roundtrips.py --port 28904 --db std --bolt 127.0.0.1:28950 --label legacy
"""
import argparse, json, os, re, socket, statistics, struct, subprocess, sys, time

ap = argparse.ArgumentParser()
ap.add_argument("--host", default="127.0.0.1")
ap.add_argument("--port", required=True)
ap.add_argument("--db", required=True)
ap.add_argument("--graph", default="g")
ap.add_argument("--psql", default=os.environ.get("OG_PSQL", "psql"))
ap.add_argument("--bolt", help="host:port of a running gateway")
ap.add_argument("--user", default=os.environ.get("USER"))
ap.add_argument("--label", default="")
ap.add_argument("--reps", type=int, default=200)
ap.add_argument("--skip-psql", action="store_true")
ap.add_argument("--out")
a = ap.parse_args()

READ = "MATCH (a:P {p_id: 7}) RETURN a.name"
WRITE = "MATCH (a:P {p_id: 7}) SET a.name = 'n7'"


def psql_times(stmts):
    script = "\\timing on\n\\o /dev/null\n" + "".join(s + ";\n" for s in stmts)
    r = subprocess.run([a.psql, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-h", a.host, "-p", a.port, "-d", a.db],
                       input=script, text=True, capture_output=True)
    if r.returncode:
        sys.exit(r.stderr)
    t = [float(x) for x in re.findall(r"^Time: ([0-9.]+) ms", r.stdout, re.M)]
    assert len(t) == len(stmts), (len(t), len(stmts))
    return t


def lit(s):
    return "$q$" + s + "$q$"


def psql_side(q, write):
    sql = subprocess.run([a.psql, "-X", "-At", "-h", a.host, "-p", a.port, "-d", a.db, "-c",
                          f"SELECT og_cypher_sql('{a.graph}', {lit(q)})"], text=True,
                         capture_output=True).stdout.strip().replace("$1", "'{}'::jsonb") if not write else None
    four = [f"SELECT og_cypher_check({lit(q)})", f"SELECT og_cypher_columns({lit(q)})",
            f"SELECT * FROM og_cypher('{a.graph}', {lit(q)})"] + (["SELECT og_cypher_stats()"] if write else [])
    one = f"SELECT * FROM og_cypher('{a.graph}', {lit(q)})"
    run = f"SELECT * FROM og_cypher_run('{a.graph}', {lit(q)})"
    have_run = subprocess.run([a.psql, "-X", "-At", "-h", a.host, "-p", a.port, "-d", a.db, "-c",
                               "SELECT to_regprocedure('og_cypher_run(text,text,jsonb)') IS NOT NULL"],
                              text=True, capture_output=True).stdout.strip() == "t"
    rnd = ([sql] if sql else []) + [one] + four + ([run] if have_run else [])
    t = psql_times(rnd * (a.reps + 1))[len(rnd):]  # first round = warm-up
    k = len(rnd)
    i = 0
    res = {}
    if sql:
        res["sql"] = t[i::k]; i += 1
    res["cypher"] = t[i::k]; i += 1
    res["four"] = [sum(t[j + i + n] for n in range(len(four))) for j in range(0, len(t), k)]
    i += len(four)
    if have_run:
        res["og_cypher_run"] = t[i::k]
    return res


# ------------------------------------------------------------ minimal Bolt 4.4

def pack(v):
    if v is None:
        return b"\xC0"
    if isinstance(v, bool):
        return b"\xC3" if v else b"\xC2"
    if isinstance(v, int):
        if -16 <= v < 128:
            return struct.pack(">b", v)
        return b"\xCB" + struct.pack(">q", v)
    if isinstance(v, str):
        b = v.encode()
        if len(b) < 16:
            return bytes([0x80 + len(b)]) + b
        if len(b) < 256:
            return b"\xD0" + bytes([len(b)]) + b
        return b"\xD1" + struct.pack(">H", len(b)) + b
    if isinstance(v, dict):
        assert len(v) < 16
        return bytes([0xA0 + len(v)]) + b"".join(pack(k) + pack(x) for k, x in v.items())
    raise TypeError(v)


def message(sig, *fields):
    body = bytes([0xB0 + len(fields), sig]) + b"".join(pack(f) for f in fields)
    return struct.pack(">H", len(body)) + body + b"\x00\x00"


class Bolt:
    def __init__(self, hostport):
        h, p = hostport.rsplit(":", 1)
        self.s = socket.create_connection((h, int(p)))
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.s.sendall(b"\x60\x60\xB0\x17" + struct.pack(">IIII", 0x0404, 0, 0, 0))
        assert self.recvn(4) == struct.pack(">I", 0x0404)
        self.s.sendall(message(0x01, {"user_agent": "rt/1", "scheme": "basic",
                                      "principal": a.user, "credentials": ""}))
        assert self.read()[1] == 0x70, "HELLO failed"

    def recvn(self, n):
        buf = b""
        while len(buf) < n:
            c = self.s.recv(n - len(buf))
            if not c:
                raise EOFError
            buf += c
        return buf

    def read(self):
        data = b""
        while True:
            (n,) = struct.unpack(">H", self.recvn(2))
            if n == 0:
                return data
            data += self.recvn(n)

    def run(self, q):
        """RUN + PULL pipelined, as drivers send them; returns (records, last summary bytes)."""
        self.s.sendall(message(0x10, q, {}, {"db": a.graph}) + message(0x3F, {"n": -1}))
        m = self.read()
        if m[1] != 0x70:
            raise RuntimeError(f"RUN failed: {m!r}")
        recs = 0
        while True:
            m = self.read()
            if m[1] == 0x71:
                recs += 1
                continue
            if m[1] != 0x70:
                raise RuntimeError(f"PULL failed: {m!r}")
            return recs, m


def bolt_side(q):
    b = Bolt(a.bolt)
    recs, summary = b.run(q)  # warm-up
    t = []
    for _ in range(a.reps):
        t0 = time.perf_counter()
        b.run(q)
        t.append((time.perf_counter() - t0) * 1000)
    b.s.sendall(message(0x02))
    return t, recs, summary


out = {"label": a.label, "reps": a.reps, "load_start": open("/proc/loadavg").read().split()[:3]}
for name, q, write in (("read", READ, False), ("write", WRITE, True)):
    res = {} if a.skip_psql else psql_side(q, write)
    if a.bolt:
        t, recs, summary = bolt_side(q)
        res["bolt"] = t
        out[f"{name}_bolt_records"] = recs
        out[f"{name}_bolt_summary_has_stats"] = b"stats" in summary
    out[name] = {k: round(statistics.median(v), 3) for k, v in res.items()}
    print(f"{a.label:8} {name:5} " + "  ".join(f"{k}={statistics.median(v):7.3f}" for k, v in res.items()) + " ms",
          flush=True)
out["load_end"] = open("/proc/loadavg").read().split()[:3]
if a.out:
    with open(a.out, "a") as f:
        f.write(json.dumps(out) + "\n")
