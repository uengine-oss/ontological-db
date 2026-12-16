//! Virtual fabric — external tables as graph types, with no copy (experiment).
//!
//! The question this module answers is whether a Cypher-native graph can also be
//! the data-fabric layer, so that a client never has to notice which labels are
//! stored here and which live in another system.
//!
//! It leans on the same observation as spec 005: a compiled Cypher query reads
//! ordinary relations. A foreign table is an ordinary relation to the planner,
//! so a virtual type is just spec 005's mapping view laid over a foreign table.
//! Filters, sorts, limits — and joins between two tables on the same server —
//! are then pushed to the source by the FDW, which already knows how, and the
//! cross-source joins nobody can push run in PostgreSQL's own executor.
//!
//! Three objects, mirroring MindsDB's surface:
//!
//! | MindsDB                                   | here                       |
//! |-------------------------------------------|----------------------------|
//! | `CREATE DATABASE erp WITH ENGINE=postgres`| `og_create_datasource`     |
//! | a table of that database                  | `og_map_virtual` → a label |
//! | `CREATE VIEW … JOIN …` across databases   | `og_create_virtual_rel`    |
//!
//! The last row is where the two differ. MindsDB federates by letting the user
//! write the join; here the join is declared once, as a relationship type, and
//! every Cypher hop over it becomes that join.

use crate::catalog::types;
use crate::spiu::{ident, lit, one};
use pgrx::pg_sys::panic::CaughtError;
use pgrx::prelude::*;
use std::panic::AssertUnwindSafe;

pub mod sqlish;
use pgrx::JsonB;
use serde_json::{json, Map, Value};

/// 36 bits: the local part of a node identifier (see `id.rs`).
const LOCAL_MASK: i64 = (1_i64 << 36) - 1;

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect()
}

/// One FDW server per distinct connection — engine, server options and the PUBLIC user mapping —
/// shared by every datasource registered with that connection. PostgreSQL offers a join to the
/// FDW (to run at the source) only when both tables are on the same server object, so
/// `kr_oss` and `kr_ran` registered separately against one warehouse were joined here, after
/// fetching both. Datasources stay what they were (a name, a local schema of tables); only
/// the server underneath is shared, named `og_src_<hash of the connection>`.
///
/// The server options are read back from the catalog as `k=v` (sorted); the mapping's are
/// given in the same form, so `og_fabric_share_servers` — which reads both from the catalog —
/// arrives at the same name for servers made before this.
const SRV_OPTS_SQL: &str =
    "coalesce((SELECT string_agg(o, ',' ORDER BY o COLLATE \"C\") FROM unnest(s.srvoptions) o), '')";

fn attach_server(ds: &str, fdw: &str, server_opts: &str, mapping_opts: &str, mapping_key: &str) -> String {
    let tmp = format!("og_new_{}", sanitize(ds));
    Spi::run(&format!("DROP SERVER IF EXISTS {} CASCADE", ident(&tmp))).ok();
    Spi::run(&format!("CREATE SERVER {} FOREIGN DATA WRAPPER {fdw} OPTIONS ({server_opts})", ident(&tmp)))
        .unwrap_or_else(|e| error!("failed to create server for '{ds}': {e}"));
    let srv = one::<String>(
        &format!(
            "SELECT 'og_src_' || left(md5(s.srvfdw::text || '|' || {SRV_OPTS_SQL} || '|' || $2), 12)
               FROM pg_foreign_server s WHERE s.srvname = $1"
        ),
        &[tmp.as_str().into(), mapping_key.into()],
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| error!("failed to name the server of '{ds}'"));
    let exists = one::<bool>("SELECT EXISTS (SELECT 1 FROM pg_foreign_server WHERE srvname = $1)", &[srv.as_str().into()])
        .ok()
        .flatten()
        .unwrap_or(false);
    if exists {
        Spi::run(&format!("DROP SERVER {} CASCADE", ident(&tmp))).expect("drop provisional server");
    } else {
        Spi::run(&format!("ALTER SERVER {} RENAME TO {}", ident(&tmp), ident(&srv))).expect("rename server");
        Spi::run(&format!("CREATE USER MAPPING FOR PUBLIC SERVER {} OPTIONS ({mapping_opts})", ident(&srv)))
            .unwrap_or_else(|e| error!("failed to create user mapping for '{ds}': {e}"));
    }
    srv
}

/// `k=v` pairs as `pg_user_mapping.umoptions` holds them, sorted and joined — the mapping's part
/// of the connection key.
fn mapping_key(pairs: &[(&str, &str)]) -> String {
    let mut kv: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    kv.sort();
    kv.join(",")
}

fn like_ext(d: &str) -> String {
    format!("('og\\_ext\\_' || replace({d}, '_', '\\_') || '\\_\\_%')")
}

/// SQL: schema `nsp` holds tables of datasource `d` (both SQL expressions) — the datasource's own
/// schema, or one of its single-table import schemas `og_ext_<d>__<remote schema>` (when one
/// datasource name extends another, the longer one owns it). A server is no longer one
/// datasource's (see `attach_server`), so ownership is by schema.
pub(crate) fn owns_sql(d: &str, nsp: &str) -> String {
    format!(
        "({nsp} = {d} OR ({nsp} LIKE {} AND NOT EXISTS (SELECT 1 FROM og_catalog.datasource d2
                 WHERE length(d2.name) > length({d}) AND {nsp} LIKE {})))",
        like_ext(d),
        like_ext("d2.name")
    )
}

/// The datasource's foreign tables, qualified.
fn owned_tables(ds: &str) -> Vec<String> {
    Spi::connect(|c| {
        c.select(
            &format!(
                "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_foreign_table ft
                   JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE {}",
                owns_sql("$1", "n.nspname")
            ),
            None,
            &[ds.into()],
        )
        .expect("foreign table scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    })
}

/// Drop the datasource's foreign tables (and what was built on them, as dropping its own
/// server used to). The server stays: other datasources may share it.
fn drop_owned_tables(ds: &str) {
    for t in owned_tables(ds) {
        Spi::run(&format!("DROP FOREIGN TABLE IF EXISTS {t} CASCADE"))
            .unwrap_or_else(|e| error!("failed to drop {t}: {e}"));
    }
}

/// Fabric servers no datasource names and no foreign table uses any more.
fn drop_unused_servers() {
    let unused: Vec<String> = Spi::connect(|c| {
        c.select(
            "SELECT s.srvname::text FROM pg_foreign_server s
              WHERE (s.srvname LIKE 'og\\_src\\_%' OR s.srvname LIKE 'og\\_ds\\_%' OR s.srvname LIKE 'og\\_new\\_%')
                AND NOT EXISTS (SELECT 1 FROM og_catalog.datasource d WHERE d.server_name = s.srvname)
                AND NOT EXISTS (SELECT 1 FROM pg_foreign_table ft WHERE ft.ftserver = s.oid)",
            None,
            &[],
        )
        .expect("server scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    });
    for s in unused {
        Spi::run(&format!("DROP SERVER IF EXISTS {} CASCADE", ident(&s))).ok();
    }
}

fn foreign_table_count(schema: &str) -> i64 {
    one::<i64>(
        "SELECT count(*) FROM pg_foreign_table ft JOIN pg_class c ON c.oid = ft.ftrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1",
        &[schema.into()],
    )
    .ok()
    .flatten()
    .unwrap_or(0)
}

/// Move the datasources registered before servers were shared onto one server per connection
/// (see `attach_server`). Tables are re-pointed in the catalog — PostgreSQL has no `ALTER
/// FOREIGN TABLE … SERVER` — so the views, virtual types and grants built on them stay as they
/// are. Superuser only (it writes `pg_foreign_table`). Safe to run again: a database already
/// shared reports no moves.
#[pg_extern]
fn og_fabric_share_servers() -> JsonB {
    if !unsafe { pg_sys::superuser() } {
        error!("og_fabric_share_servers: superuser only");
    }
    let rows: Vec<(String, String)> = Spi::connect(|c| {
        c.select(
            &format!(
                "SELECT s.srvname::text, 'og_src_' || left(md5(s.srvfdw::text || '|' || {SRV_OPTS_SQL} || '|' ||
                        coalesce((SELECT string_agg(o, ',' ORDER BY o COLLATE \"C\") FROM pg_user_mapping m, unnest(m.umoptions) o
                                   WHERE m.umserver = s.oid AND m.umuser = 0), '')), 12)
                   FROM pg_foreign_server s
                  WHERE s.srvname IN (SELECT server_name FROM og_catalog.datasource)
                  ORDER BY 1"
            ),
            None,
            &[],
        )
        .expect("server scan failed")
        .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
        .collect()
    });
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (srv, target) in rows {
        match groups.iter_mut().find(|(t, _)| *t == target) {
            Some((_, m)) => m.push(srv),
            None => groups.push((target, vec![srv])),
        }
    }
    let mut report = Map::new();
    for (target, members) in groups {
        let exists = |n: &str| {
            one::<bool>("SELECT EXISTS (SELECT 1 FROM pg_foreign_server WHERE srvname = $1)", &[n.into()])
                .ok()
                .flatten()
                .unwrap_or(false)
        };
        if !exists(&target) {
            Spi::run(&format!("ALTER SERVER {} RENAME TO {}", ident(&members[0]), ident(&target))).expect("rename server");
            Spi::run_with_args(
                "UPDATE og_catalog.datasource SET server_name = $2 WHERE server_name = $1",
                &[members[0].as_str().into(), target.as_str().into()],
            )
            .expect("datasource update");
        }
        let to = one::<pg_sys::Oid>("SELECT oid FROM pg_foreign_server WHERE srvname = $1", &[target.as_str().into()])
            .ok()
            .flatten()
            .unwrap_or_else(|| error!("server {target} vanished"));
        let mut moved = 0i64;
        for m in members.iter().filter(|m| **m != target && exists(m)) {
            let from = one::<pg_sys::Oid>("SELECT oid FROM pg_foreign_server WHERE srvname = $1", &[m.as_str().into()])
                .ok()
                .flatten()
                .unwrap_or_else(|| error!("server {m} vanished"));
            let tables: Vec<pg_sys::Oid> = Spi::connect_mut(|c| {
                c.update(
                    "UPDATE pg_foreign_table SET ftserver = $2 WHERE ftserver = $1 RETURNING ftrelid",
                    None,
                    &[from.into(), to.into()],
                )
                .expect("re-point foreign tables")
                .filter_map(|r| r.get::<pg_sys::Oid>(1).ok().flatten())
                .collect()
            });
            Spi::run_with_args(
                "UPDATE pg_depend SET refobjid = $2
                  WHERE classid = 'pg_class'::regclass AND refclassid = 'pg_foreign_server'::regclass AND refobjid = $1",
                &[from.into(), to.into()],
            )
            .expect("re-point dependencies");
            for t in &tables {
                // plans and relcache entries naming the old server
                unsafe { pg_sys::CacheInvalidateRelcacheByRelid(*t) };
            }
            moved += tables.len() as i64;
            Spi::run_with_args(
                "UPDATE og_catalog.datasource SET server_name = $2 WHERE server_name = $1",
                &[m.as_str().into(), target.as_str().into()],
            )
            .expect("datasource update");
            Spi::run(&format!("DROP SERVER {} CASCADE", ident(m))).expect("drop merged server");
        }
        let names: Vec<Value> = Spi::connect(|c| {
            c.select("SELECT name FROM og_catalog.datasource WHERE server_name = $1 ORDER BY 1", None, &[target.as_str().into()])
                .expect("datasource scan")
                .filter_map(|r| r.get::<String>(1).ok().flatten().map(Value::String))
                .collect()
        });
        report.insert(target, json!({ "datasources": names, "tables_moved": moved }));
    }
    JsonB(Value::Object(report))
}

fn param(params: &Map<String, Value>, k: &str) -> Option<String> {
    params.get(k).map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

fn need(params: &Map<String, Value>, k: &str) -> String {
    param(params, k).unwrap_or_else(|| error!("datasource parameter '{k}' is required"))
}

/// The connector family of an engine name: aliases and wire-compatible engines read the same way.
pub(crate) fn family(engine: &str) -> &'static str {
    match engine {
        "postgres" | "postgresql" | "timescaledb" | "timescale" => "postgres",
        "mysql" | "mariadb" | "mindsdb" => "mysql",
        "oracle" => "oracle",
        "sqlserver" | "mssql" => "sqlserver",
        "databricks" => "databricks",
        "sqlite" => "sqlite",
        "mongodb" | "mongo" => "mongodb",
        "influxdb" | "influx" => "influxdb",
        "clickhouse" => "clickhouse",
        "snowflake" => "snowflake",
        "bigquery" => "bigquery",
        "elasticsearch" | "elastic" | "opensearch" => "elasticsearch",
        _ => "",
    }
}

/// Whether this installation carries an extension (its control file is there).
fn extension_available(name: &str) -> bool {
    one::<bool>("SELECT EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = $1)", &[name.into()])
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Server options taken over as they are from the datasource parameters, when given.
fn push_opts(opts: &mut Vec<String>, p: &Map<String, Value>, keys: &[&str]) {
    for k in keys {
        if let Some(v) = param(p, k).filter(|v| !v.is_empty()) {
            opts.push(format!("{k} {}", lit(&v)));
        }
    }
}

/// Register an external database. `engine` is `postgres` (`timescaledb`), `mysql` (or `mariadb`;
/// og_connectors' og_mysql_fdw, else mysql_fdw), `databricks`, `mindsdb` (MindsDB's MySQL wire
/// endpoint, so that MindsDB itself can be the thing a virtual type points at), `oracle`
/// (oracle_fdw + Oracle Instant Client), `sqlserver` (og_sqlserver_fdw, else tds_fdw + FreeTDS),
/// or one of the og_connectors extension's: `sqlite`,
/// `mongodb`, `influxdb`, `clickhouse`, `snowflake`, `bigquery`, `elasticsearch` (`opensearch`).
///
/// `params`: `host`, `port`, `user`, `password`, and per engine `database` +
/// `schema` (postgres, sqlserver), `database` (mysql), `service` + `schema` (oracle),
/// `database` (sqlite: the file; mongodb, influxdb, clickhouse), `account` + `warehouse` +
/// `database` + `schema` (snowflake), `project` + `dataset` (bigquery), `index` (elasticsearch).
/// The password goes into a user mapping and nowhere else.
#[pg_extern]
fn og_create_datasource(name: &str, engine: &str, params: JsonB) -> String {
    let Value::Object(p) = params.0 else { error!("params must be a JSON object") };
    check_datasource_name(name);
    if let Some(types) = dependent_types(name) {
        error!(
            "datasource '{name}' backs virtual types ({types}); replacing it would drop them. \
             Drop those first, or materialize them"
        );
    }
    let engine = engine.to_ascii_lowercase();
    let fam = family(&engine);
    // a file (sqlite) or a cloud account/project has no host; a key or token may be the only credential
    let host = match fam {
        "sqlite" | "bigquery" | "snowflake" => param(&p, "host").unwrap_or_default(),
        _ => need(&p, "host"),
    };
    let user = match fam {
        "postgres" | "mysql" | "oracle" | "sqlserver" | "databricks" => need(&p, "user"),
        _ => param(&p, "user").unwrap_or_default(),
    };
    let password = param(&p, "password").unwrap_or_default();
    // The zone the source's zone-less date-times (MySQL DATETIME, PostgreSQL timestamp) are in;
    // without it they are read in this server's zone (UTC here), hours off from the source's clock.
    if let Some(tz) = param(&p, "timezone") {
        let known = one::<bool>("SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)", &[tz.as_str().into()])
            .ok()
            .flatten()
            .unwrap_or(false);
        if !known {
            error!("unknown timezone '{tz}': use a name such as 'Asia/Seoul' or 'UTC'");
        }
    }

    let (fdw, server_opts, mapping_pairs): (&str, String, Vec<(&str, String)>) = match fam {
        "postgres" => {
            let port = param(&p, "port").unwrap_or_else(|| "5432".into());
            let db = need(&p, "database");
            (
                "postgres_fdw",
                format!(
                    "host {}, port {}, dbname {}, use_remote_estimate 'true', fetch_size '1000'",
                    lit(&host), lit(&port), lit(&db)
                ),
                vec![("user", user.clone()), ("password", password.clone())],
            )
        }
        // `mariadb` 는 MySQL 과 같은 통신 규약이고 `mysql_fdw` 가 그대로 붙는다.
        // 이름이 없어서 화면이 고르게 해 둔 `mariadb` 가 "unsupported" 로
        // 떨어지고 있었다(ISS-70 · 2026-10-29).
        // og_connectors' pure-Rust wrapper wherever it is installed (every OS the same: text
        // compared byte for byte as PostgreSQL does, joins and GROUP BY sent along); mysql_fdw only
        // without it — and for MindsDB's MySQL endpoint, which mysql_fdw is known to read.
        "mysql" if extension_available("og_connectors") && (engine != "mindsdb" || !extension_available("mysql_fdw")) => {
            let mut opts = vec![format!("host {}", lit(&host))];
            push_opts(&mut opts, &p, &["port", "ssl", "tls_verify"]);
            if engine == "mindsdb" && param(&p, "port").is_none() {
                opts.push("port '47335'".into());
            }
            ("og_mysql_fdw", opts.join(", "), vec![("username", user.clone()), ("password", password.clone())])
        }
        "mysql" => {
            let port = param(&p, "port")
                .unwrap_or_else(|| if engine == "mindsdb" { "47335".into() } else { "3306".into() });
            (
                "mysql_fdw",
                // the connection's character set; mysql_fdw's default ("auto") follows the server
                // process locale, which is C here — Korean text would come back as '?'
                format!("host {}, port {}, character_set 'utf8mb4'", lit(&host), lit(&port)),
                vec![("username", user.clone()), ("password", password.clone())],
            )
        }
        // Oracle: an Easy Connect string. The schema is the owner, in Oracle's own case (usually upper).
        "oracle" => {
            let port = param(&p, "port").unwrap_or_else(|| "1521".into());
            let service = param(&p, "service")
                .or_else(|| param(&p, "database"))
                .unwrap_or_else(|| error!("datasource parameter 'service' is required"));
            (
                "oracle_fdw",
                format!("dbserver {}", lit(&format!("//{host}:{port}/{service}"))),
                vec![("user", user.clone()), ("password", password.clone())],
            )
        }
        // SQL Server (and Azure SQL) over TDS 7.2. With 7.3+ the server sends DATE/TIME/DATETIME2 as
        // native types that DB-Library turns into text like "Sep 30 2026 12:00:00:AM", which a
        // PostgreSQL date column cannot read (FreeTDS' format comes from a compiled-in locales.conf
        // path). Under 7.2 the server sends them as ISO strings. SQL Server 2005+ and Azure SQL speak 7.2.
        // og_connectors' pure-Rust TDS client wherever it is installed (as for mysql); tds_fdw only without it
        "sqlserver" if extension_available("og_connectors") => {
            let db = need(&p, "database");
            let mut opts = vec![format!("servername {}", lit(&host)), format!("database {}", lit(&db))];
            push_opts(&mut opts, &p, &["port", "ssl", "tls_verify"]);
            ("og_sqlserver_fdw", opts.join(", "), vec![("username", user.clone()), ("password", password.clone())])
        }
        "sqlserver" => {
            let port = param(&p, "port").unwrap_or_else(|| "1433".into());
            let db = need(&p, "database");
            (
                "tds_fdw",
                format!(
                    // FreeTDS converts to ISO-8859-1 unless told otherwise
                    "servername {}, port {}, database {}, tds_version '7.2', character_set 'UTF-8'",
                    lit(&host), lit(&port), lit(&db)
                ),
                vec![("username", user.clone()), ("password", password.clone())],
            )
        }
        // Databricks SQL warehouse over its Statement Execution API (databricks_fdw, HTTPS + token).
        // `host` is the workspace host (or a full http(s):// base URL), `warehouse_id` (or `http_path`)
        // the SQL warehouse, `catalog` the Unity Catalog catalog; `user` is 'token', `password` the PAT.
        "databricks" => {
            let mut opts = vec![format!("host {}", lit(&host))];
            if let Some(port) = param(&p, "port") {
                opts.push(format!("port {}", lit(&port)));
            }
            match (param(&p, "warehouse_id"), param(&p, "http_path")) {
                (Some(w), _) => opts.push(format!("warehouse_id {}", lit(&w))),
                (None, Some(h)) => opts.push(format!("http_path {}", lit(&h))),
                _ => error!("datasource parameter 'warehouse_id' (or 'http_path') is required"),
            }
            if let Some(c) = param(&p, "catalog") {
                opts.push(format!("catalog {}", lit(&c)));
            }
            ("databricks_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        // og_connectors: one extension, a wrapper per source (no client library needed)
        "sqlite" => {
            let file = param(&p, "database")
                .or_else(|| param(&p, "file"))
                .unwrap_or_else(|| error!("datasource parameter 'database' (the SQLite file) is required"));
            ("og_sqlite_fdw", format!("database {}", lit(&file)), vec![("user", user.clone())])
        }
        "mongodb" => {
            let mut opts = vec![format!("host {}", lit(&host))];
            push_opts(&mut opts, &p, &["port", "database", "auth_source", "tls", "sample"]);
            ("og_mongodb_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        "influxdb" => {
            let mut opts = vec![format!("host {}", lit(&host))];
            push_opts(&mut opts, &p, &["port", "database", "ssl", "tls_verify"]);
            ("og_influxdb_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        "clickhouse" => {
            let mut opts = vec![format!("host {}", lit(&host))];
            push_opts(&mut opts, &p, &["port", "database", "ssl", "tls_verify"]);
            ("og_clickhouse_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        // Snowflake SQL API: `account` (or `host`), `warehouse`, `database`, `role`; `password` is a
        // programmatic access token or a PKCS#8 private key (key-pair JWT)
        "snowflake" => {
            if param(&p, "account").is_none() && host.is_empty() {
                error!("datasource parameter 'account' is required");
            }
            let mut opts = Vec::new();
            if !host.is_empty() {
                opts.push(format!("host {}", lit(&host)));
            }
            push_opts(&mut opts, &p, &["account", "port", "warehouse", "database", "role", "auth", "ssl", "tls_verify"]);
            ("og_snowflake_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        // BigQuery REST API: `project`, `location`; `password` is a service account key (JSON) or an
        // access token; `host` only for an emulator
        "bigquery" => {
            let mut opts = Vec::new();
            if !host.is_empty() {
                opts.push(format!("host {}", lit(&host)));
            }
            push_opts(&mut opts, &p, &["project", "location", "billing_project", "port", "ssl"]);
            ("og_bigquery_fdw", opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        // Elasticsearch SQL / OpenSearch SQL (each its own wrapper: their SQL quotes names differently)
        "elasticsearch" => {
            let mut opts = vec![format!("host {}", lit(&host))];
            push_opts(&mut opts, &p, &["port", "ssl", "tls_verify"]);
            let fdw = if engine == "opensearch" { "og_opensearch_fdw" } else { "og_elastic_fdw" };
            (fdw, opts.join(", "), vec![("user", user.clone()), ("password", password.clone())])
        }
        _ => error!(
            "unsupported datasource engine '{engine}': postgres, timescaledb, mysql, mariadb, mindsdb, oracle, sqlserver, \
             databricks, sqlite, mongodb, influxdb, clickhouse, snowflake, bigquery, elasticsearch, opensearch"
        ),
    };

    // the og_* wrappers all come with one extension
    let extension = if fdw.starts_with("og_") { "og_connectors" } else { fdw };
    Spi::run(&format!("CREATE EXTENSION IF NOT EXISTS {extension}"))
        .unwrap_or_else(|e| error!("{extension} is not available: {e}"));
    // registered again: its old tables go (as they went with its own server before), the
    // server stays for whoever else shares it
    drop_owned_tables(name);
    let mapping_opts =
        mapping_pairs.iter().map(|(k, v)| format!("{k} {}", lit(v))).collect::<Vec<_>>().join(", ");
    let key = mapping_key(&mapping_pairs.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>());
    let srv = attach_server(name, fdw, &server_opts, &mapping_opts, &key);

    let mut shown = p.clone();
    shown.remove("password");
    Spi::run_with_args(
        "INSERT INTO og_catalog.datasource (name, engine, server_name, options)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (name) DO UPDATE SET engine = EXCLUDED.engine,
             server_name = EXCLUDED.server_name, options = EXCLUDED.options",
        &[name.into(), engine.as_str().into(), srv.as_str().into(), JsonB(Value::Object(shown)).into()],
    )
    .expect("datasource registration failed");
    drop_unused_servers();

    // A datasource that names its schema (PostgreSQL) or database (MySQL) is
    // imported whole, into a local schema of the datasource's own name — so its
    // tables read as `erp.supplier`, the way MindsDB addresses them.
    let imported = match default_remote_schema(&engine, &p) {
        Some(remote) => {
            let local = ident(name);
            let ours = one::<bool>(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                                     WHERE n.nspname = $1 AND c.relkind <> 'f')",
                &[name.into()],
            )
            .ok()
            .flatten()
            .unwrap_or(false);
            if !ours {
                error!("a schema named '{name}' already holds local tables; choose another datasource name");
            }
            Spi::run(&format!("CREATE SCHEMA IF NOT EXISTS {local}")).expect("schema");
            import_schema(&engine, &srv, &remote, "", name)
                .unwrap_or_else(|e| error!("failed to import '{remote}' from '{name}': {e}"));
            protect_tables(name);
            Some(foreign_table_count(name))
        }
        None => None,
    };
    match imported {
        Some(n) => format!("datasource {name} ({engine}): {n} tables as {name}.*"),
        None => format!("datasource {name} ({engine}): no schema named, import tables with og_import_foreign"),
    }
}

/// Give every foreign table of a datasource the trigger that refuses writes, where
/// it does not have it yet.
fn protect_tables(ds: &str) {
    let tables: Vec<String> = Spi::connect(|c| {
        c.select(
            &format!(
                "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_foreign_table ft
                   JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE {}
                    AND NOT EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgrelid = c.oid AND t.tgname = 'og_read_only')",
                owns_sql("$1", "n.nspname")
            ),
            None,
            &[ds.into()],
        )
        .expect("foreign table scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    });
    for t in tables {
        Spi::run(&format!(
            "CREATE TRIGGER og_read_only BEFORE INSERT OR UPDATE OR DELETE OR TRUNCATE ON {t} \
             FOR EACH STATEMENT EXECUTE FUNCTION og_catalog.og_refuse_source_write()"
        ))
        .unwrap_or_else(|e| error!("failed to protect {t}: {e}"));
    }
}

/// postgres_fdw copies each column's collation by default, which means reading the remote
/// `pg_collation` catalog — and read-only accounts on locked-down servers may not see it
/// ("permission denied for table pg_collation"). Reading through the fabric does not need
/// the remote collations, so they are not imported.
///
/// mysql_fdw would map each MySQL ENUM column to a PostgreSQL enum type it expects to exist
/// already ("type … does not exist"); read them as text.
fn import_options(engine: &str) -> &'static str {
    match family(engine) {
        "postgres" => " OPTIONS (import_collate 'false')",
        "mysql" => " OPTIONS (import_enum_as_text 'true')",
        _ => "",
    }
}

/// MySQL column types mysql_fdw's IMPORT writes under their MySQL names, which are no PostgreSQL
/// types (or the wrong ones: `point`, `polygon`) — "type linestring does not exist", "type year
/// does not exist" — with the type each is read as. Spatial values are MySQL's internal form, a
/// 4-byte SRID followed by WKB.
const MYSQL_SHIMS: &[(&str, &str)] = &[
    ("geometry", "bytea"), ("point", "bytea"), ("linestring", "bytea"), ("polygon", "bytea"),
    ("multipoint", "bytea"), ("multilinestring", "bytea"), ("multipolygon", "bytea"),
    ("geometrycollection", "bytea"), ("geomcollection", "bytea"),
    ("year", "smallint"), ("set", "text"), ("tinyblob", "bytea"),
];

/// `IMPORT FOREIGN SCHEMA` for one remote schema, taking the column types a plain import refuses:
///
/// - MySQL types with no PostgreSQL namesake (`MYSQL_SHIMS`): placeholder domains in `pg_temp`
///   (searched first for type names) let the import through; the columns then get their real type.
/// - PostgreSQL enums: postgres_fdw writes such a column as `remote_schema.enum_name`, a type that
///   does not exist here ("schema … does not exist"). A placeholder domain of that name lets the
///   import through; the column then gets a local enum with the remote labels, in the datasource's
///   schema. Comparisons on it run here, since postgres_fdw only ships built-in types — shipping
///   the column as text would send `enum = text` to the source, which it rejects.
///
/// `clause` is the `LIMIT TO (…)` / `EXCEPT (…)` part, `local` the (unquoted) local schema.
fn import_schema(engine: &str, srv: &str, remote: &str, clause: &str, local: &str) -> Result<(), String> {
    let mysql = family(engine) == "mysql";
    let enums = if family(engine) == "postgres" { remote_enums(srv) } else { Vec::new() };
    if mysql {
        for (t, to) in MYSQL_SHIMS {
            Spi::run(&format!("DROP DOMAIN IF EXISTS pg_temp.{t}; CREATE DOMAIN pg_temp.{t} AS {to}")).expect("shim");
        }
    }
    // remote enums with no local type of that name: (shim type, created its schema, remote schema, name, labels)
    let mut shims = Vec::new();
    for (nsp, typ, labels) in enums {
        let qualified = format!("{}.{}", ident(&nsp), ident(&typ));
        if one::<bool>("SELECT to_regtype($1) IS NOT NULL", &[qualified.as_str().into()]).ok().flatten().unwrap_or(false) {
            continue;
        }
        let new_schema = !one::<bool>("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)", &[nsp.as_str().into()])
            .ok()
            .flatten()
            .unwrap_or(false);
        if new_schema {
            Spi::run(&format!("CREATE SCHEMA {}", ident(&nsp))).expect("shim schema");
        }
        Spi::run(&format!("CREATE DOMAIN {qualified} AS text")).expect("shim");
        shims.push((qualified, new_schema, nsp, typ, labels));
    }

    Spi::run(&format!(
        "IMPORT FOREIGN SCHEMA {}{clause} FROM SERVER {} INTO {}{}",
        ident(remote), ident(srv), ident(local), import_options(engine)
    ))
    .map_err(|e| e.to_string())?;

    if mysql {
        for (t, to) in MYSQL_SHIMS {
            let shim = format!("pg_temp.{t}");
            for (table, column, _) in typed_columns(local, &format!("t.oid = {}::regtype", lit(&shim))) {
                Spi::run(&format!("ALTER FOREIGN TABLE {table} ALTER COLUMN {} TYPE {to}", ident(&column))).expect("retype");
            }
            Spi::run(&format!("DROP DOMAIN IF EXISTS {shim}")).ok();
        }
    }
    for (qualified, new_schema, nsp, typ, labels) in shims {
        let cols = typed_columns(local, &format!("t.oid = {}::regtype", lit(&qualified)));
        // off the placeholder first: the local enum may want its name (datasource named like the remote schema)
        for (table, column, array) in &cols {
            let to = if *array { "text[]" } else { "text" };
            Spi::run(&format!("ALTER FOREIGN TABLE {table} ALTER COLUMN {} TYPE {to}", ident(column))).expect("retype");
        }
        Spi::run(&format!("DROP DOMAIN {qualified}")).expect("shim");
        if new_schema {
            Spi::run(&format!("DROP SCHEMA {} RESTRICT", ident(&nsp))).ok();
        }
        if cols.is_empty() {
            continue;
        }
        let name = if nsp == remote { typ.clone() } else { format!("{nsp}__{typ}") };
        let local_type = format!("{}.{}", ident(local), ident(&name));
        let exists = one::<bool>("SELECT to_regtype($1) IS NOT NULL", &[local_type.as_str().into()]).ok().flatten().unwrap_or(false);
        if !exists {
            let list = labels.iter().map(|l| lit(l)).collect::<Vec<_>>().join(", ");
            Spi::run(&format!("CREATE TYPE {local_type} AS ENUM ({list})")).expect("local enum");
            Spi::run(&format!("COMMENT ON TYPE {local_type} IS {}", lit(&format!("og_fabric: enum {nsp}.{typ} of the source"))))
                .expect("local enum");
        }
        for (table, column, array) in &cols {
            let to = if *array { format!("{local_type}[]") } else { local_type.clone() };
            // a foreign table's column type is only a declaration: no rewrite, no cast needed
            Spi::run(&format!("ALTER FOREIGN TABLE {table} ALTER COLUMN {} TYPE {to}", ident(column))).expect("retype");
        }
    }
    Ok(())
}

/// Columns of the foreign tables in local schema `local` whose type (or element type) matches
/// `cond` on `pg_type t`: (qualified table, column, is it the array type). By schema, not server:
/// a server is shared by the datasources of one connection.
fn typed_columns(local: &str, cond: &str) -> Vec<(String, String, bool)> {
    Spi::connect(|c| {
        c.select(
            &format!(
                "SELECT format('%I.%I', n.nspname, cl.relname), a.attname::text, a.atttypid = t.typarray
                   FROM pg_foreign_table ft
                   JOIN pg_class cl ON cl.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = cl.relnamespace
                   JOIN pg_attribute a ON a.attrelid = cl.oid AND a.attnum > 0 AND NOT a.attisdropped
                   JOIN pg_type t ON a.atttypid IN (t.oid, t.typarray)
                  WHERE n.nspname = $1 AND {cond}"
            ),
            None,
            &[local.into()],
        )
        .expect("column scan failed")
        .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<bool>(3).ok()??)))
        .collect()
    })
}

/// The source's enum types (outside its system schemas), read through the server itself:
/// (schema, name, labels in order).
fn remote_enums(srv: &str) -> Vec<(String, String, Vec<String>)> {
    let scan = "og_fabric_scan";
    Spi::run(&format!(
        "DROP SCHEMA IF EXISTS {scan} CASCADE; CREATE SCHEMA {scan};
         CREATE FOREIGN TABLE {scan}.t (oid oid, typname name, typnamespace oid, typtype \"char\") SERVER {s}
           OPTIONS (schema_name 'pg_catalog', table_name 'pg_type');
         CREATE FOREIGN TABLE {scan}.n (oid oid, nspname name) SERVER {s}
           OPTIONS (schema_name 'pg_catalog', table_name 'pg_namespace');
         CREATE FOREIGN TABLE {scan}.e (enumtypid oid, enumsortorder real, enumlabel name) SERVER {s}
           OPTIONS (schema_name 'pg_catalog', table_name 'pg_enum')",
        s = ident(srv)
    ))
    .expect("enum scan");
    let found: Vec<(String, String, String)> = Spi::connect(|c| {
        c.select(
            &format!(
                "SELECT n.nspname::text, t.typname::text, json_agg(e.enumlabel::text ORDER BY e.enumsortorder)::text
                   FROM {scan}.t t JOIN {scan}.n n ON n.oid = t.typnamespace JOIN {scan}.e e ON e.enumtypid = t.oid
                  WHERE t.typtype = 'e' AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                  GROUP BY 1, 2"
            ),
            None,
            &[],
        )
        .map(|rows| {
            rows.filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<String>(3).ok()??)))
                .collect()
        })
        .unwrap_or_default()
    });
    Spi::run(&format!("DROP SCHEMA {scan} CASCADE")).expect("enum scan");
    found
        .into_iter()
        .map(|(n, t, l)| (n, t, serde_json::from_str(&l).unwrap_or_default()))
        .collect()
}

/// The remote schema a datasource is about, if its parameters name one.
fn default_remote_schema(engine: &str, p: &Map<String, Value>) -> Option<String> {
    match family(engine) {
        "postgres" => param(p, "schema"),
        "mysql" => param(p, "database"),
        "oracle" => param(p, "schema"),
        "sqlserver" => Some(param(p, "schema").unwrap_or_else(|| "dbo".into())),
        // `schema` alone (the server's `catalog` is used) or `catalog.schema`
        "databricks" => param(p, "schema"),
        "sqlite" => Some("main".into()),
        "mongodb" | "influxdb" => param(p, "database"),
        "clickhouse" => Some(param(p, "database").unwrap_or_else(|| "default".into())),
        // `schema` (of the server's `database`) or `database.schema`
        "snowflake" => param(p, "schema"),
        // `dataset` (of `project`) or `project.dataset`
        "bigquery" => param(p, "dataset").or_else(|| param(p, "schema")),
        // an index pattern; all indices when none is named
        "elasticsearch" => Some(param(p, "index").or_else(|| param(p, "schema")).unwrap_or_else(|| "*".into())),
        _ => None,
    }
}

fn check_datasource_name(name: &str) {
    let ok = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    let reserved = ["public", "og_catalog", "og_data", "information_schema"];
    if !ok || reserved.contains(&name) || name.starts_with("pg_") || name.starts_with("og_") {
        error!("'{name}' cannot name a datasource: use lower-case letters, digits and '_', and not a system schema");
    }
}

/// Virtual types whose storage reads this datasource's foreign tables — directly, or
/// through views built on them. Dropping the tables would take them along.
fn dependent_types(ds: &str) -> Option<String> {
    one::<String>(
        &format!("WITH RECURSIVE dep(oid) AS (
             SELECT ft.ftrelid FROM pg_foreign_table ft
               JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE {}
             UNION
             SELECT r.ev_class FROM dep
               JOIN pg_depend d ON d.refobjid = dep.oid AND d.classid = 'pg_rewrite'::regclass
               JOIN pg_rewrite r ON r.oid = d.objid)
         SELECT string_agg(DISTINCT t.name, ', ' ORDER BY t.name)
           FROM dep JOIN pg_class c ON c.oid = dep.oid AND c.relkind = 'v'
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN og_catalog.type t ON t.storage_table = n.nspname || '.' || c.relname", owns_sql("$1", "n.nspname")),
        &[ds.into()],
    )
    .ok()
    .flatten()
}

/// Forget a datasource: its server, its foreign tables and its local schema.
/// Refused while virtual types still read from it.
#[pg_extern]
fn og_drop_datasource(name: &str) -> String {
    one::<String>("SELECT server_name FROM og_catalog.datasource WHERE name = $1", &[name.into()])
        .ok()
        .flatten()
        .unwrap_or_else(|| error!("datasource '{name}' is not registered"));
    if let Some(types) = dependent_types(name) {
        error!("datasource '{name}' still backs virtual types ({types}); drop or materialize them first");
    }
    let ext_schemas: Vec<String> = Spi::connect(|c| {
        c.select(
            &format!("SELECT n.nspname::text FROM pg_namespace n WHERE n.nspname <> $1 AND {}", owns_sql("$1", "n.nspname")),
            None,
            &[name.into()],
        )
        .expect("schema scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    });
    drop_owned_tables(name);
    // Only ever held foreign tables, dropped just now, and the enums made for them
    // (import_schema) — those of the og_ext_* schemas of single imports too.
    let enums: Vec<String> = Spi::connect(|c| {
        c.select(
            "SELECT format('%I.%I', n.nspname, t.typname) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
              WHERE t.typtype = 'e' AND obj_description(t.oid, 'pg_type') LIKE 'og_fabric:%'
                AND (n.nspname = $1 OR n.nspname LIKE 'og\\_ext\\_' || $2 || '\\_\\_%')",
            None,
            &[name.into(), sanitize(name).into()],
        )
        .expect("enum scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    });
    for t in enums {
        Spi::run(&format!("DROP TYPE IF EXISTS {t}")).ok();
    }
    Spi::run(&format!("DROP SCHEMA IF EXISTS {} RESTRICT", ident(name))).ok();
    for s in ext_schemas {
        Spi::run(&format!("DROP SCHEMA IF EXISTS {} RESTRICT", ident(&s))).ok();
    }
    Spi::run_with_args("DELETE FROM og_catalog.datasource WHERE name = $1", &[name.into()])
        .expect("datasource removal failed");
    // the server goes with the last datasource on it
    drop_unused_servers();
    format!("datasource {name} dropped")
}

/// Pick up tables added at the source since the datasource was created, and
/// warn about virtual types reading tables or columns it has since lost.
#[pg_extern]
fn og_refresh_datasource(name: &str) -> String {
    let (srv, engine, opts) = Spi::connect(|c| {
        c.select("SELECT server_name, engine, options FROM og_catalog.datasource WHERE name = $1", Some(1), &[name.into()])
            .ok()?
            .next()
            .and_then(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<JsonB>(3).ok()??)))
    })
    .unwrap_or_else(|| error!("datasource '{name}' is not registered"));
    let Value::Object(p) = opts.0 else { error!("datasource options are not an object") };
    let remote = default_remote_schema(&engine, &p)
        .unwrap_or_else(|| error!("datasource '{name}' names no schema to refresh"));
    let have: Vec<String> = Spi::connect(|c| {
        c.select(
            "SELECT c.relname::text FROM pg_foreign_table ft JOIN pg_class c ON c.oid = ft.ftrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1",
            None,
            &[name.into()],
        )
        .expect("foreign table scan failed")
        .filter_map(|r| r.get::<String>(1).ok().flatten())
        .collect()
    });
    let except = if have.is_empty() {
        String::new()
    } else {
        format!(" EXCEPT ({})", have.iter().map(|t| ident(t)).collect::<Vec<_>>().join(", "))
    };
    import_schema(&engine, &srv, &remote, &except, name)
        .unwrap_or_else(|e| error!("failed to refresh '{name}': {e}"));
    protect_tables(name);
    let now = foreign_table_count(name);
    report_vanished(name, &srv);
    format!("datasource {name}: {} new tables, {now} in all", now - have.len() as i64)
}

/// Warn about virtual types that read a table or a column the source no
/// longer has. Nothing is dropped or remapped: whether the type should go,
/// point elsewhere, or wait for the source to come back is the user's call.
///
/// The local foreign tables cannot answer this. They are definitions taken at
/// import time, and a refresh only adds tables (`EXCEPT` the ones it has), so a
/// column dropped at the source is still a column here — until a query sends
/// it and the source refuses. The source's present shape is what a fresh
/// `IMPORT FOREIGN SCHEMA` produces, so each remote schema is imported again,
/// limited to the tables we have, into a scratch schema that is dropped
/// straight after. That reads only the source's catalog, never its rows, and
/// it works the same through postgres_fdw and mysql_fdw.
///
/// Which types are hit is read from the dependencies PostgreSQL recorded for
/// the views: a view depends on exactly the columns it reads, so a type is
/// reported only for a column it actually uses — through a mapping view
/// directly, or through a view (a query-defined node) in between.
fn report_vanished(ds: &str, srv: &str) {
    // (local foreign table, remote schema, remote table), the remote names as
    // the FDW will use them: its options when set, otherwise the local names
    // (postgres_fdw's own defaults). `dbname` is mysql_fdw's schema.
    let tables: Vec<(String, String, String)> = Spi::connect(|c| {
        c.select(
            "SELECT format('%I.%I', n.nspname, c.relname),
                    coalesce((SELECT substr(o, 13) FROM unnest(ft.ftoptions) o WHERE left(o, 12) = 'schema_name='),
                             (SELECT substr(o, 8) FROM unnest(ft.ftoptions) o WHERE left(o, 7) = 'dbname='),
                             n.nspname::text),
                    coalesce((SELECT substr(o, 12) FROM unnest(ft.ftoptions) o WHERE left(o, 11) = 'table_name='),
                             c.relname::text)
               FROM pg_foreign_table ft
               JOIN pg_foreign_server s ON s.oid = ft.ftserver
               JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE s.srvname = $1 AND n.nspname = $2
              ORDER BY 2, 3",
            None,
            &[srv.into(), ds.into()],
        )
        .expect("foreign table scan failed")
        .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??, r.get::<String>(3).ok()??)))
        .collect()
    });
    let mut schemas: Vec<&str> = tables.iter().map(|(_, s, _)| s.as_str()).collect();
    schemas.dedup(); // sorted by the query

    for (i, rschema) in schemas.into_iter().enumerate() {
        let group: Vec<&(String, String, String)> = tables.iter().filter(|(_, s, _)| s == rschema).collect();
        // Per backend, so two sessions refreshing at once cannot collide.
        let stage = format!("og_refresh_{}_{i}", std::process::id());
        // The import reaches the source and the comparison runs DDL; either
        // failing must cost only this check, not the refresh that already
        // succeeded. The subtransaction also takes the scratch schema with it.
        let found = in_subtransaction(|| {
            Spi::run(&format!("CREATE SCHEMA {}", ident(&stage))).map_err(|e| e.to_string())?;
            let limit = group.iter().map(|(_, _, t)| ident(t)).collect::<Vec<_>>().join(", ");
            Spi::run(&format!(
                "IMPORT FOREIGN SCHEMA {} LIMIT TO ({limit}) FROM SERVER {} INTO {}",
                ident(rschema), ident(srv), ident(&stage)
            ))
            .map_err(|e| e.to_string())?;
            let mut found = Vec::new();
            for (local, _, rtable) in &group {
                let fresh = format!("{}.{}", ident(&stage), ident(rtable));
                if let Some(hit) = vanished_in(local, &fresh) {
                    found.push((local.clone(), hit));
                }
            }
            Spi::run(&format!("DROP SCHEMA {} CASCADE", ident(&stage))).map_err(|e| e.to_string())?;
            Ok::<_, String>(found)
        })
        .and_then(|r| r);

        match found {
            Err(why) => warning!(
                "datasource {ds}: could not check schema '{rschema}' at the source for tables or columns \
                 that have gone: {why}"
            ),
            Ok(found) => {
                for (local, (table_gone, users)) in found {
                    for (ty, cols) in users {
                        if table_gone {
                            warning!(
                                "datasource {ds}: virtual type {ty} reads {local}, which the source no longer \
                                 has. Every query over {ty} will fail until the table is back or the type \
                                 is remapped or dropped"
                            );
                        } else {
                            warning!(
                                "datasource {ds}: virtual type {ty} reads column(s) {cols} of {local}, which \
                                 the source no longer has. Queries that read them will fail until they are \
                                 back or the type is remapped"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// What `local` has that the freshly imported `fresh` does not, and which
/// virtual types read it: `(whole table gone, [(graph.type, columns)])`, or
/// `None` when nothing a type reads has gone.
///
/// Columns are matched by their remote name (`column_name` option, else the
/// local name), which is what the FDW sends.
fn vanished_in(local: &str, fresh: &str) -> Option<(bool, Vec<(String, String)>)> {
    let table_gone = one::<bool>("SELECT to_regclass($1) IS NULL", &[fresh.into()])
        .ok()
        .flatten()
        .unwrap_or(false);
    let (attnums, names): (Vec<i32>, Vec<String>) = Spi::connect(|c| {
        c.select(
            "WITH remote_name AS (
                 SELECT a.attrelid, a.attnum, a.attname::text AS attname,
                        coalesce((SELECT substr(o, 13) FROM unnest(a.attfdwoptions) o
                                   WHERE left(o, 12) = 'column_name='), a.attname::text) AS rname
                   FROM pg_attribute a WHERE a.attnum > 0 AND NOT a.attisdropped)
             SELECT l.attnum::int4, l.attname FROM remote_name l
              WHERE l.attrelid = $1::regclass
                AND ($3 OR l.rname NOT IN (SELECT f.rname FROM remote_name f
                                             WHERE f.attrelid = to_regclass($2)))
              ORDER BY l.attnum",
            None,
            &[local.into(), fresh.into(), table_gone.into()],
        )
        .expect("column comparison failed")
        .filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??)))
        .unzip()
    });
    if attnums.is_empty() {
        return None;
    }
    // A view's rewrite rule depends on each column it reads (`refobjsubid`), or
    // on the whole row (0). From there, anything built on such a view fails
    // with it, so the walk upward follows every dependency.
    let users: Vec<(String, String)> = Spi::connect(|c| {
        c.select(
            "WITH RECURSIVE gone(attnum, col) AS (
                 SELECT * FROM unnest($2::int4[], $3::text[])),
             dep(oid, col) AS (
                 SELECT r.ev_class, g.col FROM gone g
                   JOIN pg_depend d ON d.refclassid = 'pg_class'::regclass AND d.refobjid = $1::regclass
                                   AND d.classid = 'pg_rewrite'::regclass
                                   AND d.refobjsubid IN (g.attnum, 0)
                   JOIN pg_rewrite r ON r.oid = d.objid
                 UNION
                 SELECT r.ev_class, dep.col FROM dep
                   JOIN pg_depend d ON d.refobjid = dep.oid AND d.classid = 'pg_rewrite'::regclass
                   JOIN pg_rewrite r ON r.oid = d.objid)
             SELECT g.name || '.' || t.name, string_agg(DISTINCT dep.col, ', ' ORDER BY dep.col)
               FROM dep JOIN pg_class c ON c.oid = dep.oid AND c.relkind = 'v'
               JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN og_catalog.type t ON t.storage_table = n.nspname || '.' || c.relname
               JOIN og_catalog.graph g ON g.graph_id = t.graph_id
              GROUP BY 1 ORDER BY 1",
            None,
            &[local.into(), attnums.into(), names.into()],
        )
        .expect("dependent type lookup failed")
        .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
        .collect()
    });
    if users.is_empty() {
        None
    } else {
        Some((table_gone, users))
    }
}


/// Local schema that holds the foreign tables of one remote schema.
fn local_schema(ds: &str, remote_schema: &str) -> String {
    let default = Spi::connect(|c| {
        c.select("SELECT engine, options FROM og_catalog.datasource WHERE name = $1", Some(1), &[ds.into()])
            .ok()?
            .next()
            .and_then(|r| Some((r.get::<String>(1).ok()??, r.get::<JsonB>(2).ok()??)))
    })
    .and_then(|(engine, opts)| match opts.0 {
        Value::Object(p) => default_remote_schema(&engine, &p),
        _ => None,
    });
    if default.as_deref() == Some(remote_schema) {
        return ds.to_string();
    }
    format!("og_ext_{}__{}", sanitize(ds), sanitize(remote_schema))
}

/// The ontology type a remote column type maps to, and the cast to apply.
fn og_type_of(pg_type: &str) -> &'static str {
    match pg_type {
        "smallint" | "integer" => "int",
        "bigint" => "long",
        "numeric" => "numeric",
        "real" | "double precision" => "float",
        "boolean" => "bool",
        "date" => "date",
        t if t.starts_with("timestamp") => "datetime",
        "json" | "jsonb" => "jsonb",
        // arrays come from foreign_columns as "ARRAY:<udt>": a Cypher list is jsonb here, so an
        // array column is read as one (to_jsonb in map_relation) — UNWIND, IN and size() then work
        t if t.starts_with("ARRAY:") => "jsonb",
        _ => "string",
    }
}

fn foreign_columns(schema: &str, table: &str) -> Vec<(String, String)> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT column_name::text,
                        CASE WHEN data_type = 'ARRAY' THEN 'ARRAY:' || udt_name ELSE data_type END::text
                   FROM information_schema.columns
                  WHERE table_schema = $1 AND table_name = $2 ORDER BY ordinal_position",
                None,
                &[schema.into(), table.into()],
            )
            .expect("column lookup failed")
            .filter_map(|r| Some((r.get::<String>(1).ok()??, r.get::<String>(2).ok()??)))
            .collect()
    })
}

/// Bring one remote table in as a foreign table, columns and types read from
/// the source, and return its local name. Building block for views that give a
/// remote table a key it lacks, or join several (see `og_map_relation`).
#[pg_extern]
fn og_import_foreign(datasource: &str, remote: &str) -> String {
    let (s, t) = import_foreign(datasource, remote);
    format!("{s}.{t}")
}

fn import_foreign(datasource: &str, remote: &str) -> (String, String) {
    let srv = one::<String>(
        "SELECT server_name FROM og_catalog.datasource WHERE name = $1",
        &[datasource.into()],
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| error!("datasource '{datasource}' is not registered"));
    let (rschema, rtable) = remote
        .split_once('.')
        .unwrap_or_else(|| error!("remote must be 'schema.table', got '{remote}'"));

    let lschema = local_schema(datasource, rschema);
    Spi::run(&format!("CREATE SCHEMA IF NOT EXISTS {}", ident(&lschema))).expect("schema");
    // Already imported: keep it. Views built on it (og_map_relation) depend on
    // it, and dropping it would take them along.
    let exists = one::<bool>(
        "SELECT to_regclass($1) IS NOT NULL",
        &[format!("{}.{}", ident(&lschema), ident(rtable)).into()],
    )
    .ok()
    .flatten()
    .unwrap_or(false);
    if exists {
        return (lschema, rtable.to_string());
    }
    let engine = one::<String>("SELECT engine FROM og_catalog.datasource WHERE name = $1", &[datasource.into()])
        .ok()
        .flatten()
        .unwrap_or_default();
    import_schema(&engine, &srv, rschema, &format!(" LIMIT TO ({})", ident(rtable)), &lschema)
        .unwrap_or_else(|e| error!("failed to import {remote} from '{datasource}': {e}"));
    protect_tables(datasource);
    (lschema, rtable.to_string())
}

/// Expose a remote table as a node type.
///
/// `remote` is `schema.table` (for MySQL the schema is the database). The type
/// is created if it does not exist, and every remote column becomes a property
/// unless `property_map` (`{"property": "column"}`) picks a subset or renames.
///
/// Node identity is derived from `key_column`. An integer key is used as is; any
/// other key is hashed into the 36-bit local part, so two keys *can* collide —
/// at a million rows the chance is about one in 140,000. A virtual node's id is
/// a handle for this query, not a durable reference; the key property is.
#[pg_extern]
fn og_map_virtual(
    graph: &str,
    type_name: &str,
    datasource: &str,
    remote: &str,
    key_column: &str,
    property_map: default!(Option<JsonB>, "NULL"),
) -> JsonB {
    let (lschema, rtable) = import_foreign(datasource, remote);
    let mut out = map_relation(graph, type_name, &lschema, &rtable, key_column, property_map);
    if let Value::Object(m) = &mut out.0 {
        m.insert("datasource".into(), Value::String(datasource.into()));
    }
    out
}

/// Expose any local relation — a foreign table created by hand, or a view that
/// joins several of them (MindsDB's "virtual view") — as a node type.
#[pg_extern]
fn og_map_relation(
    graph: &str,
    type_name: &str,
    relation: &str,
    key_column: &str,
    property_map: default!(Option<JsonB>, "NULL"),
) -> JsonB {
    let (schema, rel) = relation
        .split_once('.')
        .unwrap_or_else(|| error!("relation must be 'schema.name', got '{relation}'"));
    map_relation(graph, type_name, schema, rel, key_column, property_map)
}

pub(crate) fn map_relation(
    graph: &str,
    type_name: &str,
    lschema: &str,
    rtable: &str,
    key_column: &str,
    property_map: Option<JsonB>,
) -> JsonB {
    let remote = format!("{lschema}.{rtable}");
    let cols = foreign_columns(lschema, rtable);
    if cols.is_empty() {
        error!("'{remote}' has no columns, or does not exist");
    }
    let key_type = cols
        .iter()
        .find(|(c, _)| c == key_column)
        .map(|(_, t)| t.clone())
        .unwrap_or_else(|| error!("key column '{key_column}' is not a column of '{remote}'"));

    // 2. Which properties, from which columns.
    let picks: Vec<(String, String, String)> = match property_map.map(|j| j.0) {
        Some(Value::Object(m)) => m
            .iter()
            .map(|(prop, col)| {
                let col = col.as_str().unwrap_or_else(|| error!("property_map values are column names"));
                let t = cols
                    .iter()
                    .find(|(c, _)| c == col)
                    .map(|(_, t)| t.clone())
                    .unwrap_or_else(|| error!("'{col}' is not a column of '{remote}'"));
                (prop.clone(), col.to_string(), t)
            })
            .collect(),
        _ => cols.iter().map(|(c, t)| (c.clone(), c.clone(), t.clone())).collect(),
    };

    // 3. The type and its properties, declared while its table is still a table.
    let gid = types::graph_id(graph);
    crate::catalog::labeling::lock_graph_catalog(gid);
    let tid = match types::try_type_id(gid, type_name) {
        Some(t) => t,
        None => types::create_type_inner(graph, type_name, "entity", &[], false),
    };
    for (prop, _, rtype) in &picks {
        let declared = one::<String>(
            "SELECT data_type FROM og_catalog.property WHERE type_id = $1 AND name = $2",
            &[tid.into(), prop.as_str().into()],
        )
        .ok()
        .flatten();
        if declared.is_none() {
            Spi::run_with_args(
                "SELECT og_add_property($1, $2, $3, $4)",
                &[graph.into(), type_name.into(), prop.as_str().into(), og_type_of(rtype).into()],
            )
            .unwrap_or_else(|e| error!("failed to declare {type_name}.{prop}: {e}"));
        }
    }

    // 4. Replace the type's table with a view over the foreign table.
    let ftable = format!("{}.{}", ident(lschema), ident(rtable));
    let key = ident(key_column);
    let id_expr = match key_type.as_str() {
        "smallint" | "integer" | "bigint" => format!("og_make_id(0, {tid}, ({key})::int8)"),
        _ => format!("og_make_id(0, {tid}, hashtextextended(({key})::text, 0) & {LOCAL_MASK})"),
    };
    let mut select = vec![format!("{id_expr} AS id")];
    // a datetime property is timestamptz: a zone-less source column is placed in the datasource's zone
    let tz = datasource_of(&format!("{}.{}", ident(lschema), ident(rtable))).and_then(|d| {
        one::<String>("SELECT options->>'timezone' FROM og_catalog.datasource WHERE name = $1", &[d.as_str().into()])
            .ok()
            .flatten()
    });
    for (prop, col, rtype) in &picks {
        let dtype = one::<String>(
            "SELECT data_type FROM og_catalog.property WHERE type_id = $1 AND name = $2",
            &[tid.into(), prop.as_str().into()],
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| "text".into());
        let value = match &tz {
            Some(tz) if rtype == "timestamp without time zone" && dtype == "timestamptz" => {
                format!("{} AT TIME ZONE {}", ident(col), lit(tz))
            }
            // an array has no cast to jsonb, only a conversion
            _ if rtype.starts_with("ARRAY:") && dtype == "jsonb" => format!("to_jsonb({})", ident(col)),
            _ => ident(col),
        };
        select.push(format!("({value})::{dtype} AS {}", types::column_name(prop)));
    }
    select.push("NULL::jsonb AS __ext".into());

    let table = types::storage_table(tid)
        .unwrap_or_else(|| error!("'{type_name}' is abstract and cannot be virtual"));
    // The type's storage may already be a view from an earlier mapping.
    let is_view = one::<bool>("SELECT relkind = 'v' FROM pg_class WHERE oid = $1::regclass", &[table.as_str().into()])
        .ok()
        .flatten()
        .unwrap_or(false);
    let kind = if is_view { "VIEW" } else { "TABLE" };
    // The union views of the type and its ancestors read the storage being
    // replaced: lock them with it, take them off it before the drop so the
    // `CASCADE` takes none of them, and rebuild them over the new view in place
    // afterwards (D37). Before, the bump below dropped every view of the graph.
    let views = crate::cypher::views::begin_change(gid, &[tid], &[tid], crate::cypher::views::rls_registry_needs(&[tid]));
    crate::cypher::views::refresh_views_without(&views, &[tid]);
    Spi::run(&format!("DROP {kind} IF EXISTS {table} CASCADE"))
        .unwrap_or_else(|e| error!("failed to drop storage of '{type_name}': {e}"));
    Spi::run(&format!(
        "CREATE VIEW {table}{} AS SELECT {} FROM {ftable}",
        crate::spiu::VIEW_SECURITY,
        select.join(", ")
    ))
    .unwrap_or_else(|e| error!("failed to create virtual view for '{type_name}': {e}"));
    // (tid, view) — the grants replayed onto a new view are the ones that
    // reach this type's graph, not every grant on record (see `reaching`).
    crate::catalog::privileges::apply_to_view(tid, &table);

    let pmap: Map<String, Value> =
        picks.iter().map(|(p, c, _)| (p.clone(), Value::String(c.clone()))).collect();
    Spi::run_with_args(
        "INSERT INTO og_catalog.mapping (type_id, source_table, id_column, property_map, writable)
         VALUES ($1, $2, $3, $4, false)
         ON CONFLICT (type_id) DO UPDATE
            SET source_table = EXCLUDED.source_table, id_column = EXCLUDED.id_column,
                property_map = EXCLUDED.property_map",
        &[tid.into(), ftable.as_str().into(), key_column.into(), JsonB(Value::Object(pmap.clone())).into()],
    )
    .expect("mapping registration failed");
    crate::catalog::labeling::record_schema_version(gid, &format!("virtual type {type_name} → {remote}"));
    crate::cypher::views::refresh_views(&views);

    JsonB(json!({
        "type": type_name, "type_id": tid,
        "foreign_table": ftable, "key": key_column, "properties": pmap,
    }))
}

/// Declare `(a:src_type)-[:rel_name]->(b:dst_type)` to hold exactly when
/// `a.src_prop = b.dst_prop`. Either side may be virtual or native, which is the
/// point: a node stored here can reach rows that are not.
///
/// Refused when PostgreSQL has no `=` between the two properties' types. A
/// relationship that joins no rows, or whose sources cannot be reached to find
/// out, is still created, with a NOTICE or a WARNING respectively.
#[pg_extern]
fn og_create_virtual_rel(
    graph: &str,
    rel_name: &str,
    src_type: &str,
    src_prop: &str,
    dst_type: &str,
    dst_prop: &str,
) -> i32 {
    let gid = types::graph_id(graph);
    crate::catalog::labeling::lock_graph_catalog(gid);
    let s = types::type_id(gid, src_type);
    let d = types::type_id(gid, dst_type);
    let mut declared = Vec::with_capacity(2);
    for (t, tn, p) in [(s, src_type, src_prop), (d, dst_type, dst_prop)] {
        let dtype = one::<String>(
            "SELECT data_type FROM og_catalog.property WHERE type_id = $1 AND name = $2",
            &[t.into(), p.into()],
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| error!("'{tn}' has no declared property '{p}' to join on"));
        declared.push(dtype);
    }
    // The compiler joins the two ends with a bare `lhs = rhs`, no cast
    // (`join_virtual_rel`). Where PostgreSQL has no `=` between the two types —
    // text against int4, '00031' against 31 — every query that crosses the
    // relationship fails with "operator does not exist", and the cause is far
    // from the query that shows it. So it is refused here. Asking PostgreSQL
    // rather than keeping a table of "families" keeps every pair it can compare
    // (int4 = int8, int4 = numeric, date = timestamptz) accepted, as before.
    if let Err(why) = comparable(&declared[0], &declared[1]) {
        error!(
            "{src_type}.{src_prop} ({}) and {dst_type}.{dst_prop} ({}) cannot be compared ({why}), so a \
             relationship joining them on equal values cannot run. Give one side a converted column with \
             a view node — CREATE VIRTUAL NODE … KEY … AS SELECT <converted> AS <column>, … FROM … — \
             and join on that",
            declared[0], declared[1]
        );
    }
    let rid = match types::try_type_id(gid, rel_name) {
        Some(r) => r,
        None => types::create_type_inner(graph, rel_name, "relation", &[], false),
    };
    Spi::run_with_args(
        "INSERT INTO og_catalog.virtual_rel (type_id, src_type, src_prop, dst_type, dst_prop)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (type_id) DO UPDATE SET src_type = EXCLUDED.src_type,
             src_prop = EXCLUDED.src_prop, dst_type = EXCLUDED.dst_type, dst_prop = EXCLUDED.dst_prop",
        &[rid.into(), s.into(), src_prop.into(), d.into(), dst_prop.into()],
    )
    .expect("virtual relationship registration failed");
    // Catalog rows only; no union view reads `virtual_rel` (D37).
    crate::catalog::labeling::record_schema_version(
        gid,
        &format!("virtual relationship {src_type}.{src_prop} -[{rel_name}]-> {dst_type}.{dst_prop}"),
    );
    probe_virtual_rel(graph, rel_name, src_type, src_prop, dst_type, dst_prop);
    rid
}

/// `Ok` when PostgreSQL can resolve `a = b` for values of these two types.
///
/// The question is put to the parser itself, on typed NULLs, so the answer is
/// whatever operator resolution would give the compiled join — implicit casts
/// included. Nothing is read. A type name the catalog cannot resolve (an
/// extension type that has since gone) is not judged here.
fn comparable(a: &str, b: &str) -> Result<(), String> {
    // `regtype` output is a properly quoted type name, so it can be spliced.
    let resolve = |t: &str| {
        one::<String>("SELECT to_regtype($1)::text", &[t.into()]).ok().flatten()
    };
    let (Some(ra), Some(rb)) = (resolve(a), resolve(b)) else { return Ok(()) };
    if ra == rb {
        return Ok(());
    }
    // A parse error aborts what it runs in, hence the subtransaction.
    in_subtransaction(|| Spi::run(&format!("SELECT NULL::{ra} = NULL::{rb}")).map_err(|e| e.to_string()))
        .and_then(|r| r)
}

/// Say whether a new virtual relationship joins any rows at all.
///
/// A relationship that joins nothing is legal — a native end may simply be
/// empty yet — but it is also what a wrong key pair looks like, and the user
/// would otherwise find out from a query that silently returns no rows. So
/// it is a NOTICE, not a refusal.
///
/// The check runs the same SQL a Cypher hop over the relationship compiles to,
/// cut to its first row. It reaches the sources, which is exactly why a failure
/// here must not cost the definition: a source that is down for a minute is
/// no reason to refuse a relationship that is correct. So the probe runs in a
/// subtransaction of its own and a failure becomes a WARNING. What it cannot
/// bound is how long an unreachable host takes to refuse a connection; that is
/// the server's `connect_timeout`, when it has one.
fn probe_virtual_rel(graph: &str, rel: &str, src: &str, src_prop: &str, dst: &str, dst_prop: &str) {
    let what = format!("{src}.{src_prop} -[{rel}]-> {dst}.{dst_prop}");
    // The lexer reads a back-quoted name up to the next back quote, with no
    // escape for one inside it. Such a name cannot be written as Cypher, so it
    // cannot be probed this way either.
    if [rel, src, dst].iter().any(|n| n.contains('`')) {
        notice!("virtual relationship {what}: not checked for rows (a name contains a back quote)");
        return;
    }
    let query = format!("MATCH (a:`{src}`)-[:`{rel}`]->(b:`{dst}`) RETURN 1 AS hit LIMIT 1");
    let found = in_subtransaction(|| {
        // Compiling inside the subtransaction too: it may build the type views
        // it reads, and a failure there belongs to the probe, not the caller.
        let (sql, _) = crate::cypher::compile_cached(graph, &query)?;
        one::<bool>(&format!("SELECT EXISTS ({sql})"), &[JsonB(json!({})).into()])
            .map(|v| v.unwrap_or(false))
            .map_err(|e| e.to_string())
    })
    .and_then(|r| r);
    match found {
        Ok(true) => {}
        Ok(false) => notice!(
            "virtual relationship {what} joins no rows: no {src}.{src_prop} equals any {dst}.{dst_prop} \
             right now. If the keys are right and the data is just not there yet, ignore this"
        ),
        Err(why) => warning!(
            "virtual relationship {what} was created, but whether it joins any rows could not be \
             checked: {why}"
        ),
    }
}

/// Run `f` in a subtransaction of its own, and hand back a failure as its
/// message instead of an aborted statement.
///
/// `PgTryBuilder` alone is not enough for this. It stops the unwind, but what
/// the failed statement held — portals, snapshots, locks, and postgres_fdw's
/// remote transaction, which it only cleans up from its (sub)transaction-abort
/// callback — is released only by aborting a (sub)transaction. Catching without
/// one leaves all of that behind for the rest of the transaction. This is the
/// pattern PL/pgSQL's EXCEPTION block and PL/Python's subtransactions use:
/// begin, and on error flush the error state, roll back, and put the caller's
/// memory context and resource owner back, since ending a subtransaction does
/// not.
fn in_subtransaction<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    // Kept as integers so the catch handler, which must be unwind-safe, can
    // carry them without an argument about raw pointers.
    let (cxt, owner) =
        unsafe { (pg_sys::CurrentMemoryContext as usize, pg_sys::CurrentResourceOwner as usize) };
    let restore = move || unsafe {
        pg_sys::CurrentMemoryContext = cxt as pg_sys::MemoryContext;
        pg_sys::CurrentResourceOwner = owner as pg_sys::ResourceOwner;
    };
    unsafe { pg_sys::BeginInternalSubTransaction(std::ptr::null()) };
    PgTryBuilder::new(AssertUnwindSafe(|| {
        let out = f();
        unsafe { pg_sys::ReleaseCurrentSubTransaction() };
        restore();
        Ok(out)
    }))
    .catch_others(move |e| {
        unsafe {
            pg_sys::FlushErrorState();
            pg_sys::RollbackAndReleaseCurrentSubTransaction();
        }
        restore();
        Err(match e {
            CaughtError::PostgresError(r)
            | CaughtError::ErrorReport(r)
            | CaughtError::RustPanic { ereport: r, .. } => r.message().to_string(),
        })
    })
    .execute()
}

/// A virtual relationship's definition, if `rel_tid` is one.
pub struct VirtualRel {
    pub src_type: i32,
    pub src_prop: String,
    pub dst_type: i32,
    pub dst_prop: String,
}

pub fn virtual_rel(rel_tid: i32) -> Option<VirtualRel> {
    Spi::connect(|client| {
        client
            .select(
                "SELECT src_type, src_prop, dst_type, dst_prop FROM og_catalog.virtual_rel
                  WHERE type_id = $1",
                Some(1),
                &[rel_tid.into()],
            )
            .ok()?
            .next()
            .and_then(|r| {
                Some(VirtualRel {
                    src_type: r.get::<i32>(1).ok()??,
                    src_prop: r.get::<String>(2).ok()??,
                    dst_type: r.get::<i32>(3).ok()??,
                    dst_prop: r.get::<String>(4).ok()??,
                })
            })
    })
}

/// What a datasource-backed graph looks like, for an agent deciding what to ask.
#[pg_extern]
fn og_fabric_catalog(graph: &str) -> JsonB {
    let gid = types::graph_id(graph);
    let v = one::<JsonB>(
        "SELECT jsonb_build_object(
            'datasources', (SELECT coalesce(jsonb_agg(jsonb_build_object('name', name, 'engine', engine,
                                    'options', options)), '[]') FROM og_catalog.datasource),
            'virtual_types', (SELECT coalesce(jsonb_agg(jsonb_build_object('type', t.name,
                                    'source', m.source_table, 'key', m.id_column)), '[]')
                                FROM og_catalog.mapping m JOIN og_catalog.type t USING (type_id)
                                JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                               WHERE t.graph_id = $1 AND c.relkind = 'v'),
            'materialized_types', (SELECT coalesce(jsonb_agg(jsonb_build_object('type', t.name,
                                    'copied_from', m.source_table)), '[]')
                                FROM og_catalog.mapping m JOIN og_catalog.type t USING (type_id)
                                JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
                               WHERE t.graph_id = $1 AND c.relkind <> 'v'),
            'virtual_rels', (SELECT coalesce(jsonb_agg(jsonb_build_object('rel', r.name,
                                    'from', s.name || '.' || v.src_prop, 'to', d.name || '.' || v.dst_prop)), '[]')
                               FROM og_catalog.virtual_rel v
                               JOIN og_catalog.type r ON r.type_id = v.type_id
                               JOIN og_catalog.type s ON s.type_id = v.src_type
                               JOIN og_catalog.type d ON d.type_id = v.dst_type
                              WHERE r.graph_id = $1))",
        &[gid.into()],
    )
    .ok()
    .flatten();
    v.unwrap_or(JsonB(json!({})))
}

/// Where a virtual type's rows live, if `tid` is one: its storage is a view
/// laid over a mapped relation rather than a table of its own.
pub fn virtual_source(tid: i32) -> Option<String> {
    one::<String>(
        "SELECT m.source_table FROM og_catalog.mapping m
           JOIN og_catalog.type t USING (type_id)
           JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
          WHERE m.type_id = $1 AND c.relkind = 'v'",
        &[tid.into()],
    )
    .ok()
    .flatten()
}

/// The datasource a foreign table belongs to, by its local name.
///
/// postgres_fdw names the local foreign table in a plan; mysql_fdw names the
/// remote `database.table`, so that is tried second, against the table options.
fn datasource_of(relation: &str) -> Option<String> {
    let by_local = one::<String>(
        &format!(
            "SELECT d.name FROM pg_foreign_table ft
               JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN og_catalog.datasource d ON {}
              WHERE ft.ftrelid = to_regclass($1)",
            owns_sql("d.name", "n.nspname")
        ),
        &[relation.into()],
    )
    .ok()
    .flatten();
    if by_local.is_some() {
        return by_local;
    }
    let (db, table) = relation.split_once('.')?;
    one::<String>(
        &format!(
            "SELECT d.name FROM pg_foreign_table ft
               JOIN pg_class c ON c.oid = ft.ftrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN og_catalog.datasource d ON {}
              WHERE ft.ftoptions @> ARRAY['dbname=' || $1, 'table_name=' || $2]
              ORDER BY d.name LIMIT 1",
            owns_sql("d.name", "n.nspname")
        ),
        &[db.into(), table.into()],
    )
    .ok()
    .flatten()
}

/// What a Cypher query sends to each source, and what is left to do here.
///
/// One row per step of the plan that matters to federation: a `remote` step is
/// the SQL a source receives (a scan, or a whole join when both tables live on
/// one server); a `local` step is a join PostgreSQL performs on what came back.
/// With `analyze`, the query is run and `rows` is how many rows each step
/// produced — for a remote step, how many crossed the wire.
#[pg_extern]
fn og_fabric_explain(
    graph: &str,
    query: &str,
    analyze: default!(bool, false),
    params: default!(JsonB, "'{}'"),
) -> TableIterator<
    'static,
    (
        name!(step, i32),
        name!(place, String),
        name!(operation, String),
        name!(detail, String),
        name!(rows, Option<i64>),
    ),
> {
    let (sql, _) = crate::cypher::compile_cached(graph, query).unwrap_or_else(|e| error!("{e}"));
    let opts = if analyze { "ANALYZE, VERBOSE, FORMAT JSON" } else { "VERBOSE, FORMAT JSON" };
    // EXPLAIN's JSON format is `json`, not `jsonb`.
    let plan = crate::spiu::one_mut::<pgrx::Json>(&format!("EXPLAIN ({opts}) {sql}"), &[params.into()])
        .unwrap_or_else(|e| error!("{e}"))
        .map(|j| j.0)
        .unwrap_or(Value::Null);

    let mut out: Vec<(i32, String, String, String, Option<i64>)> = Vec::new();
    fn walk(n: &Value, out: &mut Vec<(i32, String, String, String, Option<i64>)>) {
        // Children first: the sources are read before anything joins them.
        if let Some(Value::Array(kids)) = n.get("Plans") {
            for k in kids {
                walk(k, out);
            }
        }
        let node_type = n.get("Node Type").and_then(Value::as_str).unwrap_or("");
        // Rows a node handed up, plus the ones it read and then discarded: for
        // a remote step that sum is what the source actually sent.
        let loops = n.get("Actual Loops").and_then(Value::as_f64).unwrap_or(1.0);
        let dropped = n.get("Rows Removed by Filter").and_then(Value::as_f64).unwrap_or(0.0);
        let rows = n
            .get("Actual Rows")
            .and_then(Value::as_f64)
            .map(|r| ((r + dropped) * loops) as i64);
        let text = |k: &str| n.get(k).and_then(Value::as_str).map(str::to_string);
        if node_type == "Foreign Scan" {
            let remote = text("Remote SQL").or_else(|| text("Remote query")).unwrap_or_default();
            // A single table names itself; a pushed-down join lists its members.
            let (rel, op) = match (text("Schema"), text("Relation Name"), text("Relations")) {
                (Some(s), Some(r), _) => (Some(format!("{s}.{r}")), "scan"),
                (_, _, Some(rels)) => {
                    let first = rels
                        .split(|c: char| c == '(' || c == ')' || c.is_whitespace())
                        .find(|t| t.contains('.'))
                        .map(str::to_string);
                    (first, if rels.starts_with("Aggregate") { "aggregate" } else { "join" })
                }
                _ => (None, "scan"),
            };
            let ds = rel.as_deref().and_then(datasource_of).unwrap_or_else(|| "?".into());
            // A condition the source could not be given is applied here, to
            // rows that have already crossed the wire.
            let detail = match text("Filter") {
                Some(f) => format!("{remote}\n   └ filtered here, after fetching: {f}"),
                None => remote,
            };
            out.push((0, format!("remote:{ds}"), op.to_string(), detail, rows));
        } else if node_type.ends_with("Join") || node_type == "Nested Loop" {
            let cond = text("Hash Cond")
                .or_else(|| text("Merge Cond"))
                .or_else(|| text("Join Filter"))
                .unwrap_or_default();
            // A join on `.nbr` is a hop over stored adjacency: the graph's own
            // edges, joined to whatever the sources returned. One with no
            // condition is the lateral lookup underneath it, which says nothing.
            if cond.contains(".nbr") {
                out.push((0, "local".into(), "stored edge".into(), cond, rows));
            } else if !cond.is_empty() {
                out.push((0, "local".into(), node_type.to_string(), cond, rows));
            }
        }
    }
    if let Some(root) = plan.get(0).and_then(|p| p.get("Plan")) {
        walk(root, &mut out);
    }
    for (i, row) in out.iter_mut().enumerate() {
        row.0 = i as i32 + 1;
    }
    TableIterator::new(out)
}
