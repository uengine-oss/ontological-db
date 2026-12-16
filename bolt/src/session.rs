//! One Bolt connection: handshake, message loop, and the mapping between
//! `og_cypher()` results and Bolt values (spec 011, FR-005…FR-017).

use crate::packstream::{self as ps, map, string, Value};
use crate::Config;
use postgres::{Client, NoTls, Statement};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;

const MAGIC: [u8; 4] = [0x60, 0x60, 0xB0, 0x17];
/// Bolt 4.4, encoded as the protocol does it: major in the low byte.
const BOLT_4_4: u32 = 0x0000_0404;
const NO_VERSION: u32 = 0x0000_0000;

// client → server
const HELLO: u8 = 0x01;
const GOODBYE: u8 = 0x02;
const RESET: u8 = 0x0F;
const RUN: u8 = 0x10;
const BEGIN: u8 = 0x11;
const COMMIT: u8 = 0x12;
const ROLLBACK: u8 = 0x13;
const DISCARD: u8 = 0x2F;
const PULL: u8 = 0x3F;
const ROUTE: u8 = 0x66;

// server → client
const SUCCESS: u8 = 0x70;
const RECORD: u8 = 0x71;
const IGNORED: u8 = 0x7E;
const FAILURE: u8 = 0x7F;

// graph structures
const NODE: u8 = 0x4E;
const RELATIONSHIP: u8 = 0x52;

#[derive(PartialEq)]
enum State {
    /// Ready for a query.
    Ready,
    /// A result is open; only PULL/DISCARD/RESET make sense.
    Streaming,
    /// Something failed. Everything is IGNORED until RESET (FR-007).
    Failed,
}

struct Session<'a> {
    config: &'a Config,
    pg: Option<Client>,
    /// HELLO's principal and credentials, kept to open the PostgreSQL connection
    /// again when the server dropped it (a backend crash restarts every backend).
    login: Option<(String, String)>,
    state: State,
    graph: String,
    in_tx: bool,
    /// Rows fetched but not yet PULLed, and the fields they belong to.
    pending: Vec<Value>,
    fields: Vec<String>,
    cursor: usize,
    /// What the open result is: `"r"` or `"w"`, reported as the summary's
    /// `type`. Drivers expose it as `ResultSummary.query_type`, and tools built
    /// on the driver read it to decide whether a statement is allowed to run.
    qtype: &'static str,
    /// Settings from the open transaction's `tx_metadata` (spec 014 FR-010,
    /// spec 013 FR-009), re-applied with every RUN inside it.
    tx_meta: Vec<(String, String)>,
    /// `og_cypher_run`, prepared once per connection when the database has it
    /// (see `prepare_single_call`). `None` means the four-call path.
    run_stmt: Option<Statement>,
    /// Change counters `og_cypher_run` returned with the open result; reported
    /// by PULL instead of asking `og_cypher_stats()` again.
    run_stats: Option<serde_json::Value>,
}

/// The `tx_metadata` keys the gateway understands, and the setting each one
/// becomes. Neo4j drivers already carry application metadata this way, so a
/// client names who it is acting for — or the instant it wants to read at —
/// without a new API. Unknown keys are ignored.
const TX_SETTINGS: &[(&str, &str)] = &[
    ("actor", "og.actor"),
    ("source", "og.source"),
    ("reason", "og.reason"),
    ("request_id", "og.request_id"),
    ("requestId", "og.request_id"),
    ("valid_at", "og.valid_at"),
    ("validAt", "og.valid_at"),
    ("system_at", "og.system_at"),
    ("systemAt", "og.system_at"),
    ("valid_from", "og.valid_from"),
    ("validFrom", "og.valid_from"),
    ("valid_to", "og.valid_to"),
    ("validTo", "og.valid_to"),
];

/// `extra.tx_metadata` → (setting, value) pairs.
fn tx_settings(extra: &Value) -> Vec<(String, String)> {
    let Some(Value::Map(meta)) = extra.map_get("tx_metadata") else { return Vec::new() };
    let mut out = Vec::new();
    for (key, setting) in TX_SETTINGS {
        let Some(v) = meta.get(*key) else { continue };
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Null => continue,
            other => match to_json(other) {
                serde_json::Value::String(s) => s,
                j => j.to_string(),
            },
        };
        if !out.iter().any(|(s, _): &(String, String)| s == setting) {
            out.push((setting.to_string(), text));
        }
    }
    out
}

pub fn serve(mut stream: TcpStream, config: &Config) -> io::Result<()> {
    if !handshake(&mut stream)? {
        return Ok(());
    }
    stream.set_nodelay(true).ok();
    let mut sess = Session {
        config,
        pg: None,
        login: None,
        state: State::Ready,
        graph: config.default_graph.clone(),
        in_tx: false,
        pending: Vec::new(),
        fields: Vec::new(),
        cursor: 0,
        qtype: "r",
        tx_meta: Vec::new(),
        run_stmt: None,
        run_stats: None,
    };
    sess.run(&mut stream)
}

/// Magic preamble plus four proposed versions; we answer with the one we speak
/// or with zero, which drivers report as a clean negotiation failure (FR-001).
fn handshake(stream: &mut TcpStream) -> io::Result<bool> {
    let mut preamble = [0u8; 20];
    stream.read_exact(&mut preamble)?;
    if preamble[..4] != MAGIC {
        return Ok(false);
    }
    let agreed = preamble[4..]
        .chunks(4)
        .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
        .find(|proposal| speaks(*proposal))
        .map(|_| BOLT_4_4)
        .unwrap_or(NO_VERSION);
    stream.write_all(&agreed.to_be_bytes())?;
    stream.flush()?;
    Ok(agreed != NO_VERSION)
}

/// A proposal may carry a range in its third byte: "4.4 down to 4.0".
fn speaks(proposal: u32) -> bool {
    let major = proposal & 0xFF;
    let minor = (proposal >> 8) & 0xFF;
    let range = (proposal >> 16) & 0xFF;
    major == 4 && minor >= 4 && minor - range.min(minor) <= 4
}

impl Session<'_> {
    fn run(&mut self, stream: &mut TcpStream) -> io::Result<()> {
        loop {
            let msg = ps::read_message(stream)?;
            let Value::Struct(sig, fields) = msg else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bolt: not a message"));
            };
            if sig == GOODBYE {
                return Ok(());
            }
            if self.state == State::Failed && sig != RESET {
                ps::write_message(stream, &Value::Struct(IGNORED, vec![]))?;
                continue;
            }
            let reply = self.dispatch(sig, fields, stream)?;
            if let Some(reply) = reply {
                ps::write_message(stream, &reply)?;
            }
        }
    }

    /// Returns the message to send back, or None when `dispatch` already wrote
    /// its own (records, then a summary).
    fn dispatch(
        &mut self,
        sig: u8,
        mut fields: Vec<Value>,
        stream: &mut TcpStream,
    ) -> io::Result<Option<Value>> {
        let result = match sig {
            HELLO => self.hello(fields.pop().unwrap_or(Value::Null)),
            RUN => self.run_query(fields),
            PULL => return self.pull(fields.pop().unwrap_or(Value::Null), stream, true),
            DISCARD => return self.pull(fields.pop().unwrap_or(Value::Null), stream, false),
            BEGIN => self.begin(fields.pop().unwrap_or(Value::Null)),
            COMMIT => self.end_tx("COMMIT"),
            ROLLBACK => self.end_tx("ROLLBACK"),
            RESET => self.reset(),
            ROUTE => Ok(self.routing_table()),
            other => Err(Failure::client(
                "Neo.ClientError.Request.Invalid",
                format!("unsupported Bolt message 0x{other:02X}"),
            )),
        };
        Ok(Some(match result {
            Ok(meta) => Value::Struct(SUCCESS, vec![meta]),
            Err(f) => {
                self.state = State::Failed;
                f.into_message()
            }
        }))
    }

    // ------------------------------------------------------------- session

    /// Authentication is PostgreSQL's: the credentials in HELLO are the role's
    /// credentials, and failing to connect is what "unauthorized" means here.
    /// No second user store (FR-015).
    fn hello(&mut self, extra: Value) -> Result<Value, Failure> {
        let user = extra.map_get("principal").and_then(Value::as_str).unwrap_or("").to_string();
        let password =
            extra.map_get("credentials").and_then(Value::as_str).unwrap_or("").to_string();

        let client = self.connect(&user, &password).map_err(|e| {
            Failure::client("Neo.ClientError.Security.Unauthorized", pg_message(&e))
        })?;
        self.pg = Some(client);
        self.prepare_single_call();
        self.login = Some((user, password));

        Ok(map(vec![
            // Drivers gate features on this string; we are Bolt 4.4, so we say so.
            ("server", string("Neo4j/4.4.0 (ontological-bolt)")),
            ("connection_id", string(format!("bolt-{}", std::process::id()))),
            ("hints", Value::Map(BTreeMap::new())),
        ]))
    }

    /// Use the single-call entry point when this database has it.
    ///
    /// The engine ships `og_cypher_run` in its `.so` before an existing
    /// database gets the SQL object (no upgrade script yet), so its presence is
    /// asked, not assumed — here, once, outside any transaction: a failed
    /// prepare inside an explicit transaction would abort it. Absent, or
    /// `OG_BOLT_SINGLE_CALL=0`, the gateway makes the four calls it always made.
    fn prepare_single_call(&mut self) {
        self.run_stmt = None;
        if std::env::var("OG_BOLT_SINGLE_CALL").map_or(false, |v| v == "0") {
            return;
        }
        let Some(pg) = self.pg.as_mut() else { return };
        let have = pg
            .query_one(
                // Present, and callable by this login: a role granted before
                // og_cypher_run was in og_grant's read list cannot execute it.
                "SELECT coalesce(has_function_privilege(to_regprocedure('og_cypher_run(text,text,jsonb)'), 'EXECUTE'), false)",
                &[],
            )
            .map(|r| r.get::<_, bool>(0))
            .unwrap_or(false);
        if have {
            self.run_stmt =
                pg.prepare("SELECT og_cypher_run($1::text, $2::text, $3::text::jsonb)::text").ok();
        }
    }

    fn connect(&self, user: &str, password: &str) -> Result<Client, postgres::Error> {
        let mut cfg = postgres::Config::new();
        cfg.host(&self.config.pg_host)
            .port(self.config.pg_port)
            .dbname(&self.config.pg_database)
            .user(user)
            .application_name("ontological-bolt");
        if !password.is_empty() {
            cfg.password(password);
        }
        cfg.connect(NoTls)
    }

    /// **PostgreSQL 가 연결을 끊었으면(백엔드 하나가 죽으면 서버가 모든 백엔드를 다시
    /// 띄운다) 같은 계정으로 다시 연결한다.** 이것이 없으면 Bolt 연결은 열린 채로 죽은
    /// PostgreSQL 연결을 붙들고, 드라이버 풀에 남은 그 연결의 모든 질의가
    /// `connection closed` 로 끝난다 — 게이트웨이를 다시 띄울 때까지(2026-12-01, FDW 가
    /// 백엔드를 죽인 뒤 Studio·키네틱·코드 앱의 그래프 읽기가 모두 멈춤).
    /// 트랜잭션 안에서는 하지 않는다: 그 트랜잭션은 이미 없어졌고, 새 연결에서 이어
    /// 가면 앞의 문장이 빠진 채로 커밋된다. 실패를 돌려주면 드라이버가 RESET 한다.
    fn revive(&mut self, dropped: bool) -> Result<(), Failure> {
        if self.in_tx || !(dropped || self.pg.as_ref().is_some_and(Client::is_closed)) {
            return Ok(());
        }
        let Some((user, password)) = self.login.clone() else { return Ok(()) };
        let client = self.connect(&user, &password).map_err(|e| Failure::from_pg(&e))?;
        self.pg = Some(client);
        // Statements prepared on the dropped connection are gone with it.
        self.prepare_single_call();
        Ok(())
    }

    fn reset(&mut self) -> Result<Value, Failure> {
        self.pending.clear();
        self.cursor = 0;
        if self.in_tx {
            if let Some(pg) = self.pg.as_mut() {
                let _ = pg.batch_execute("ROLLBACK");
            }
            self.in_tx = false;
        }
        self.state = State::Ready;
        Ok(Value::Map(BTreeMap::new()))
    }

    fn begin(&mut self, extra: Value) -> Result<Value, Failure> {
        self.revive(false)?;
        self.select_graph(&extra);
        self.sql("BEGIN")?;
        self.in_tx = true;
        self.tx_meta = tx_settings(&extra);
        let meta = self.tx_meta.clone();
        self.apply_settings(&meta)?;
        Ok(Value::Map(BTreeMap::new()))
    }

    /// Transaction-local, so nothing outlives the transaction it was sent with.
    fn apply_settings(&mut self, settings: &[(String, String)]) -> Result<(), Failure> {
        for (k, v) in settings {
            let pg = self.client()?;
            pg.execute("SELECT set_config($1, $2, true)", &[k, v])
                .map_err(|e| Failure::from_pg(&e))?;
        }
        Ok(())
    }

    fn end_tx(&mut self, verb: &str) -> Result<Value, Failure> {
        self.sql(verb)?;
        self.in_tx = false;
        self.tx_meta.clear();
        Ok(map(vec![("bookmark", string("ontological:0"))]))
    }

    /// A session's "database" is a graph here (FR-016).
    fn select_graph(&mut self, extra: &Value) {
        if let Some(db) = extra.map_get("db").and_then(Value::as_str) {
            // "neo4j" and "system" are what drivers send when the application
            // named nothing; they mean "the default", not a graph called neo4j.
            if !db.is_empty() && db != "neo4j" && db != "system" {
                self.graph = db.to_string();
                return;
            }
        }
        // Inside an explicit transaction the driver names the database once, on
        // BEGIN, and omits it from every RUN that follows — so an absent `db`
        // means "the one this transaction began with", not "the default".
        if self.in_tx {
            return;
        }
        self.graph = self.config.default_graph.clone();
    }

    // --------------------------------------------------------------- query

    fn run_query(&mut self, mut fields: Vec<Value>) -> Result<Value, Failure> {
        let extra = if fields.len() > 2 { fields.remove(2) } else { Value::Null };
        let params = if fields.len() > 1 { fields.remove(1) } else { Value::Null };
        let query = fields
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Failure::client("Neo.ClientError.Request.Invalid", "RUN without a query".into())
            })?
            .to_string();
        self.select_graph(&extra);

        let params_json = to_json(&params).to_string();

        // `EXPLAIN` / `PROFILE` prefix a query to ask what it *would* do. Neo4j
        // answers with a plan and no records; the one field of that answer that
        // clients act on is the summary's `type`, which is how a driver-side
        // tool tells a read from a write before it runs anything. The official
        // Neo4j MCP server gates both of its query tools on exactly that.
        //
        // The gateway still parses nothing: it asks `og_cypher_check()`, so the
        // read/write verdict is spec 003's, reached through a second transport
        // rather than reimplemented behind one.
        let (body, plan_only) = split_plan_prefix(&query);
        // A connection PostgreSQL dropped is only seen as closed once something
        // was sent on it. Before sending, connect again if it is already known closed.
        // The single call is not retried: it may have written before the drop. Its
        // failure marks the connection closed, so the driver's next RUN reconnects here.
        self.revive(false)?;
        self.run_stats = None;
        if !plan_only {
            if let Some(stmt) = self.run_stmt.clone() {
                return self.run_single_call(&stmt, &query, &params_json, &extra);
            }
        }
        // `og_cypher_check` is the first thing the four-call path sends and it
        // changes nothing, so failing there on a closed connection means nothing
        // ran: connect again and ask once more.
        let write = match self.is_write(body) {
            Err(f) if f.closed && !self.in_tx && self.login.is_some() => {
                self.revive(true)?;
                self.is_write(body)?
            }
            other => other?,
        };
        self.qtype = if write { "w" } else { "r" };

        if plan_only {
            self.fields = Vec::new();
            self.pending = Vec::new();
            self.cursor = 0;
            self.state = State::Streaming;
            return Ok(map(vec![
                ("fields", Value::List(Vec::new())),
                ("t_first", Value::Int(0)),
                ("qid", Value::Int(-1)),
            ]));
        }

        // Field order comes from the parser, not from the row: jsonb sorts its
        // keys, so the row cannot tell us what the query asked for (FR-010).
        let columns: Vec<String> = {
            let pg = self.client()?;
            let row = pg
                .query_one("SELECT og_cypher_columns($1::text)", &[&query])
                .map_err(|e| Failure::from_pg(&e))?;
            row.get(0)
        };

        // An auto-commit RUN may carry its own tx_metadata. Settings are
        // transaction-local, so the query gets a transaction to hold them.
        let own = if self.in_tx { Vec::new() } else { tx_settings(&extra) };
        let wrap = !own.is_empty();
        if wrap {
            self.sql("BEGIN")?;
            if let Err(f) = self.apply_settings(&own) {
                let _ = self.sql("ROLLBACK");
                return Err(f);
            }
        }
        let rows = {
            let graph = self.graph.clone();
            let pg = self.client()?;
            pg.query(
                "SELECT og_cypher($1::text, $2::text, $3::text::jsonb)::text",
                &[&graph, &query, &params_json],
            )
            .map_err(|e| Failure::from_pg(&e))
        };
        let rows = match (rows, wrap) {
            (Ok(r), true) => {
                self.sql("COMMIT")?;
                r
            }
            (Ok(r), false) => r,
            (Err(f), true) => {
                let _ = self.sql("ROLLBACK");
                return Err(f);
            }
            (Err(f), false) => return Err(f),
        };

        let mut records = Vec::with_capacity(rows.len());
        let mut fields_out = columns;
        for row in &rows {
            let raw: Option<String> = row.get(0);
            let json: serde_json::Value = match raw {
                Some(t) => serde_json::from_str(&t).unwrap_or(serde_json::Value::Null),
                None => serde_json::Value::Null,
            };
            if fields_out.is_empty() {
                // `RETURN *` and other cases the parser cannot order: fall back
                // to the row's own keys rather than inventing an order.
                if let serde_json::Value::Object(m) = &json {
                    fields_out = m.keys().cloned().collect();
                }
            }
            records.push(record(&json, &fields_out));
        }

        self.fields = fields_out.clone();
        self.pending = records;
        self.cursor = 0;
        self.state = State::Streaming;

        Ok(map(vec![
            ("fields", Value::List(fields_out.into_iter().map(Value::String).collect())),
            ("t_first", Value::Int(0)),
            ("qid", Value::Int(-1)),
        ]))
    }

    /// `run_query` in one round trip: `og_cypher_run` answers the parse check,
    /// the field order, the rows and (for a write) the change counters at once.
    /// Same transaction handling, same failures as the four-call path.
    fn run_single_call(
        &mut self,
        stmt: &Statement,
        query: &str,
        params_json: &str,
        extra: &Value,
    ) -> Result<Value, Failure> {
        let own = if self.in_tx { Vec::new() } else { tx_settings(extra) };
        let wrap = !own.is_empty();
        if wrap {
            self.sql("BEGIN")?;
            if let Err(f) = self.apply_settings(&own) {
                let _ = self.sql("ROLLBACK");
                return Err(f);
            }
        }
        let graph = self.graph.clone();
        let rows = {
            let pg = self.client()?;
            pg.query(stmt, &[&graph, &query, &params_json]).map_err(|e| Failure::from_pg(&e))
        };
        let mut rows = match rows {
            Ok(r) => r.into_iter(),
            Err(f) => {
                if wrap {
                    let _ = self.sql("ROLLBACK");
                }
                return Err(f);
            }
        };
        let parse = |raw: Option<String>| -> serde_json::Value {
            raw.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::Value::Null)
        };
        let header = parse(rows.next().and_then(|r| r.get::<_, Option<String>>(0)));
        if header.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            if wrap {
                let _ = self.sql("ROLLBACK");
            }
            let msg = header
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("query did not parse")
                .to_string();
            return Err(Failure::client("Neo.ClientError.Statement.SyntaxError", msg));
        }
        if wrap {
            self.sql("COMMIT")?;
        }
        let write = header.get("write").and_then(|v| v.as_bool()).unwrap_or(false);
        self.qtype = if write { "w" } else { "r" };
        self.run_stats = header.get("stats").filter(|s| !s.is_null()).cloned();

        let mut fields_out: Vec<String> = header
            .get("columns")
            .and_then(|c| c.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let json = parse(row.get::<_, Option<String>>(0));
            if fields_out.is_empty() {
                if let serde_json::Value::Object(m) = &json {
                    fields_out = m.keys().cloned().collect();
                }
            }
            records.push(record(&json, &fields_out));
        }
        self.fields = fields_out.clone();
        self.pending = records;
        self.cursor = 0;
        self.state = State::Streaming;
        Ok(map(vec![
            ("fields", Value::List(fields_out.into_iter().map(Value::String).collect())),
            ("t_first", Value::Int(0)),
            ("qid", Value::Int(-1)),
        ]))
    }

    /// PULL streams up to `n` records then summarises; DISCARD drops them and
    /// summarises. `n = -1` means "all" (FR-012).
    fn pull(
        &mut self,
        extra: Value,
        stream: &mut TcpStream,
        deliver: bool,
    ) -> io::Result<Option<Value>> {
        if self.state != State::Streaming {
            let f = Failure::client(
                "Neo.ClientError.Request.Invalid",
                "no result is open on this connection".into(),
            );
            self.state = State::Failed;
            return Ok(Some(f.into_message()));
        }
        let want = extra.map_get("n").and_then(Value::as_i64).unwrap_or(-1);
        let remaining = self.pending.len() - self.cursor;
        let take = if want < 0 { remaining } else { (want as usize).min(remaining) };

        if deliver {
            for i in 0..take {
                let rec = self.pending[self.cursor + i].clone();
                ps::write_message(stream, &Value::Struct(RECORD, vec![rec]))?;
            }
        }
        self.cursor += take;

        let has_more = self.cursor < self.pending.len();
        let mut meta = vec![("t_last", Value::Int(0))];
        if has_more {
            meta.push(("has_more", Value::Bool(true)));
        } else {
            self.state = State::Ready;
            self.pending.clear();
            self.cursor = 0;
            meta.push(("type", string(self.qtype)));
            // A driver exposes this as `ResultSummary.counters`. It is asked for
            // only after a write, on the same connection that performed it —
            // `og_cypher_stats()` reports what the previous call on this
            // backend changed, and there is no other window in which that is
            // the right answer.
            if self.qtype == "w" {
                let stats = match self.run_stats.take() {
                    Some(s) => Some(to_bolt(&s)),
                    None => self.write_stats(),
                };
                if let Some(stats) = stats {
                    meta.push(("stats", stats));
                }
            }
            meta.push(("db", string(self.graph.clone())));
            if !self.in_tx {
                meta.push(("bookmark", string("ontological:0")));
            }
        }
        Ok(Some(Value::Struct(SUCCESS, vec![map(meta)])))
    }

    /// One server, announced as every role. A real routing table belongs to the
    /// cluster spec (007); this exists so `neo4j://` URIs connect at all.
    fn routing_table(&self) -> Value {
        let addr = string(self.config.advertised.clone());
        let servers = ["WRITE", "READ", "ROUTE"]
            .iter()
            .map(|role| {
                map(vec![
                    ("addresses", Value::List(vec![addr.clone()])),
                    ("role", string(*role)),
                ])
            })
            .collect();
        map(vec![(
            "rt",
            map(vec![
                ("ttl", Value::Int(300)),
                ("db", string(self.graph.clone())),
                ("servers", Value::List(servers)),
            ]),
        )])
    }

    // ------------------------------------------------------------ plumbing

    fn client(&mut self) -> Result<&mut Client, Failure> {
        self.pg.as_mut().ok_or_else(|| {
            Failure::client(
                "Neo.ClientError.Security.Unauthorized",
                "no HELLO on this connection".into(),
            )
        })
    }

    fn sql(&mut self, stmt: &str) -> Result<(), Failure> {
        let pg = self.client()?;
        pg.batch_execute(stmt).map_err(|e| Failure::from_pg(&e))
    }

    /// The change counts of the write that just ran, as a Bolt map.
    ///
    /// Best effort on purpose: a summary is not worth failing a successful
    /// write over, so a connection that cannot answer simply reports no
    /// counters — which is what it did before there were any.
    fn write_stats(&mut self) -> Option<Value> {
        let pg = self.pg.as_mut()?;
        let row = pg.query_one("SELECT og_cypher_stats()::text", &[]).ok()?;
        let raw: String = row.get(0);
        let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
        Some(to_bolt(&parsed))
    }

    /// Does this query write? Answered by the engine's own parser, never by a
    /// keyword scan here — `CREATE` inside a string literal is not a write, and
    /// only the parser knows that.
    ///
    /// A query that does not parse gets its syntax error now rather than after
    /// `EXPLAIN` has silently reported it as a read.
    fn is_write(&mut self, query: &str) -> Result<bool, Failure> {
        let pg = self.client()?;
        let row = pg
            .query_one("SELECT og_cypher_check($1::text)::text", &[&query])
            .map_err(|e| Failure::from_pg(&e))?;
        let raw: String = row.get(0);
        let check: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
        if check.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let msg = check
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("query did not parse")
                .to_string();
            return Err(Failure::client("Neo.ClientError.Statement.SyntaxError", msg));
        }
        Ok(check.get("write").and_then(|v| v.as_bool()).unwrap_or(false))
    }
}

/// Strip a leading `EXPLAIN` or `PROFILE`, returning the query underneath and
/// whether one was there.
///
/// Both are planning prefixes in Cypher, not clauses: what follows is an
/// ordinary query. `PROFILE` additionally means "execute and instrument"; there
/// are no plan statistics to instrument here, so it is treated as `EXPLAIN` —
/// the summary is honest about the query type and carries no invented plan.
fn split_plan_prefix(query: &str) -> (&str, bool) {
    let trimmed = query.trim_start();
    for kw in ["explain", "profile"] {
        if trimmed.len() > kw.len()
            && trimmed[..kw.len()].eq_ignore_ascii_case(kw)
            && trimmed.as_bytes()[kw.len()].is_ascii_whitespace()
        {
            let rest = trimmed[kw.len()..].trim_start();
            // `EXPLAIN FABRIC <query>` is a statement of its own — it runs the
            // query and reports what each source was sent — not a request for
            // a plan with no records.
            if rest.len() > 6 && rest[..6].eq_ignore_ascii_case("fabric") && rest.as_bytes()[6].is_ascii_whitespace() {
                return (query, false);
            }
            return (rest, true);
        }
    }
    (query, false)
}

// ------------------------------------------------------------------ values

/// One row, projected into the field order the query asked for.
fn record(json: &serde_json::Value, fields: &[String]) -> Value {
    let values = fields
        .iter()
        .map(|f| json.get(f).map(to_bolt).unwrap_or(Value::Null))
        .collect();
    Value::List(values)
}

/// `og_cypher()` describes a node as `{_id, _type, …props}` and a relationship
/// as `{_id, _type, _src, _dst, …props}`. Drivers want those as structures, so
/// that `Node` and `Relationship` objects come out the other end (FR-011).
fn to_bolt(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(xs) => Value::List(xs.iter().map(to_bolt).collect()),
        serde_json::Value::Object(m) => {
            let id = m.get("_id").and_then(serde_json::Value::as_i64);
            let ty = m.get("_type").and_then(serde_json::Value::as_str);
            let (src, dst) = (
                m.get("_src").and_then(serde_json::Value::as_i64),
                m.get("_dst").and_then(serde_json::Value::as_i64),
            );
            let props = || {
                Value::Map(
                    m.iter()
                        .filter(|(k, _)| !k.starts_with('_'))
                        .map(|(k, v)| (k.clone(), to_bolt(v)))
                        .collect(),
                )
            };
            match (id, ty, src, dst) {
                (Some(id), Some(ty), Some(src), Some(dst)) => Value::Struct(
                    RELATIONSHIP,
                    vec![
                        Value::Int(id),
                        Value::Int(src),
                        Value::Int(dst),
                        string(ty),
                        props(),
                    ],
                ),
                (Some(id), Some(ty), _, _) => Value::Struct(
                    NODE,
                    vec![Value::Int(id), Value::List(vec![string(ty)]), props()],
                ),
                _ => Value::Map(m.iter().map(|(k, v)| (k.clone(), to_bolt(v))).collect()),
            }
        }
    }
}

/// Parameters travel to `og_cypher()` as jsonb, never interpolated into the
/// query text — the injection guarantee is spec 003's FR-026, unchanged here.
fn to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::Value::from(*i),
        Value::Float(f) => serde_json::Value::from(*f),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::List(xs) => serde_json::Value::Array(xs.iter().map(to_json).collect()),
        Value::Map(m) => {
            serde_json::Value::Object(m.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
        // Drivers can send temporal/spatial structures; 4.4 support for those is
        // out of scope (spec 011), and silently mangling them would be worse.
        Value::Struct(sig, _) => serde_json::Value::String(format!("<unsupported struct 0x{sig:02X}>")),
    }
}

// ----------------------------------------------------------------- failures

struct Failure {
    code: String,
    message: String,
    /// PostgreSQL closed the connection (see `Session::revive`).
    closed: bool,
}

impl Failure {
    fn client(code: &str, message: String) -> Self {
        Failure { code: code.to_string(), message, closed: false }
    }

    /// The compiler's message is the valuable part — it names the construct and
    /// suggests the alternative (spec 003 FR-008), and an agent retries on it
    /// (principle VIII). It is passed through verbatim; only the code is ours.
    fn from_pg(e: &postgres::Error) -> Self {
        let message = pg_message(e);

        // 연결이 끊긴 것은 질의 탓이 아니다 — 일시 오류로 보내 드라이버가 재시도하게
        // 한다(다음 RUN 은 `revive` 가 새 연결로 받는다).
        // 57P01·57P02·57P03: 서버가 이 백엔드를 끝낸다고 알리고 끊는 경우(관리자 종료,
        // 다른 백엔드의 충돌, 아직 기동 중).
        let ended = e.as_db_error().is_some_and(|d| matches!(d.code().code(), "57P01" | "57P02" | "57P03"));
        if e.is_closed() || ended {
            return Failure {
                code: "Neo.TransientError.General.DatabaseUnavailable".into(),
                message,
                closed: true,
            };
        }

        // **교착·직렬화 실패는 "질의가 틀렸다" 가 아니다 — 다시 하면 되는 것이다.**
        //
        // 여기에 분기가 없어서 둘 다 아래 `else` 로 떨어져
        // `Neo.ClientError.Statement.ArgumentError` 가 됐다. 드라이버는 그것을
        // "클라이언트 잘못" 으로 올리므로 **재시도하지 말라는 뜻**이 되고, 앱의
        // `with_retry`(ingestion/event_storming/neo4j_ops/_bulk_helper.py)는
        // 문구에서 `DeadlockDetected` 를 찾는데 PostgreSQL 은 `deadlock detected`
        // 라고 쓴다 — **재시도 장치가 있는데 한 번도 안 걸렸다**(2026-10-16 재현).
        //
        // 표준 코드로 보내면 드라이버가 `TransientError` 를 올리고 문구에
        // `DeadlockDetected` 가 들어가 **이미 있는 재시도가 그대로 걸린다.**
        // 메시지는 건드리지 않는다 — PostgreSQL 의 설명이 가장 쓸모 있다.
        if let Some(db) = e.as_db_error() {
            let sqlstate = db.code().code();
            if sqlstate == "40P01" {
                return Failure::client(
                    "Neo.TransientError.Transaction.DeadlockDetected",
                    message,
                );
            }
            if sqlstate == "40001" {
                return Failure::client(
                    "Neo.TransientError.Transaction.Terminated",
                    message,
                );
            }
        }

        let code = if message.contains("not supported")
            || message.contains("expected")
            || message.contains("unknown label")
            || message.contains("is not defined")
        {
            "Neo.ClientError.Statement.SyntaxError"
        } else if message.contains("does not exist") {
            "Neo.ClientError.Database.DatabaseNotFound"
        } else if message.contains("permission denied") {
            "Neo.ClientError.Security.Forbidden"
        } else {
            "Neo.ClientError.Statement.ArgumentError"
        };
        Failure::client(code, message)
    }

    fn into_message(self) -> Value {
        Value::Struct(
            FAILURE,
            vec![map(vec![("code", string(self.code)), ("message", string(self.message))])],
        )
    }
}

fn pg_message(e: &postgres::Error) -> String {
    e.as_db_error().map(|d| d.message().to_string()).unwrap_or_else(|| e.to_string())
}

#[cfg(test)]
mod tx_metadata_tests {
    use super::*;

    #[test]
    fn known_keys_become_settings() {
        let extra = map(vec![(
            "tx_metadata",
            map(vec![
                ("actor", string("agent-7")),
                ("validAt", string("2021-06-01")),
                ("request_id", Value::Int(42)),
                ("unrelated", string("ignored")),
            ]),
        )]);
        let got = tx_settings(&extra);
        assert!(got.contains(&("og.actor".into(), "agent-7".into())));
        assert!(got.contains(&("og.valid_at".into(), "2021-06-01".into())));
        assert!(got.contains(&("og.request_id".into(), "42".into())));
        assert_eq!(got.len(), 3);
    }

    #[test]
    fn no_metadata_no_settings() {
        assert!(tx_settings(&Value::Null).is_empty());
        assert!(tx_settings(&map(vec![("db", string("g"))])).is_empty());
    }
}
