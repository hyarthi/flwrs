//! What a cluster's own bookkeeping costs its database: a measurement, not a
//! test, run on request only (`test = false` in `Cargo.toml`):
//!
//! ```text
//! FLWRS_TEST_POSTGRES=… cargo test -p flwrs-e2e --test cluster_load -- --nocapture
//! ```
//!
//! `FLWRS_LOAD_INSTANCES` (3) instances with the default timings (`lease_ttl` 15 s, renewals
//! every 5 s, checks every 5 s) run `FLWRS_LOAD_SCENES` scenes (300 by
//! default): half single-host hot scenes, half spread over up to three
//! hosts, each with two error catch nodes (built in: no plugin processes, so
//! what's measured is the cluster's own work); and `FLWRS_LOAD_COOL` cool
//! scenes (10), each with a debug sink kept as two replicas (two processes:
//! hence fewer), whose shared queue sits in the database. Once every scene runs, the database is watched for
//! `FLWRS_LOAD_WINDOW_S` seconds (60) while a client per instance edits a
//! scene every second, as the web UI would:
//!
//! - rows inserted, updated and deleted per table (Postgres
//!   `pg_stat_user_tables`, MySQL `performance_schema`), each table's average
//!   row size, and the bytes rewritten that makes;
//! - the write-ahead log (Postgres) or binary log (MySQL) written in all;
//! - the main DB's write lock: how often a session was seen waiting for it
//!   (sampled every 100 ms), and the edits' latency;
//! - each server's own CPU use (debug builds: only to compare runs);
//! - the connections open to the server (through a pooler, the pooler's: with
//!   the test variable's `…_DIRECT`, the figures are read from the server).
//!
//! The backbone is `FLWRS_LOAD_BACKBONE` (`postgres`, the default, `mysql` or
//! `mariadb`, named by the usual test variables). Run nothing else on the
//! database meanwhile: the log figures are the whole server's. A JSON report
//! goes to `FLWRS_LOAD_OUT` when it's set.

mod common;

use common::cluster::{Backbone, cluster_config, dropped_after, mysql, postgres};
use common::{
    Server, call, free_port, server_binary, spawn, unique_name, wait_for_port, wait_ready,
};
use futures_util::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Calls made at once while scenes are being set up.
const SETUP_AT_ONCE: usize = 8;

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One table's counters at a moment.
#[derive(Debug, Clone, Copy, Default)]
struct Rows {
    inserted: i64,
    updated: i64,
    deleted: i64,
    /// Reads: scans (Postgres: sequential and index scans) or rows fetched
    /// (MySQL).
    read: i64,
}

/// The scan nodes of a Postgres JSON plan that read a table without an
/// index condition (sequential, or a whole index): their cost grows with
/// the table.
fn unconditioned_scans(node: &Value, out: &mut Vec<String>) {
    let kind = node["Node Type"].as_str().unwrap_or_default();
    let relation = node["Relation Name"].as_str().unwrap_or_default();
    let full = match kind {
        "Seq Scan" => true,
        "Index Scan" | "Index Only Scan" | "Bitmap Index Scan" => node.get("Index Cond").is_none(),
        _ => false,
    };
    if full {
        let filter = node["Filter"]
            .as_str()
            .map(|f| format!(", filter {f}"))
            .unwrap_or_default();
        let name = if relation.is_empty() {
            node["Index Name"].as_str().unwrap_or_default()
        } else {
            relation
        };
        out.push(format!("{kind} on {name}{filter}"));
    }
    if let Some(children) = node["Plans"].as_array() {
        for child in children {
            unconditioned_scans(child, out);
        }
    }
}

/// One statement shape's counters at a moment (MySQL's digests).
#[derive(Debug, Clone, Default)]
struct Digest {
    text: String,
    calls: i64,
    examined: i64,
    sent: i64,
    no_index: i64,
    /// A sample statement, to explain.
    sample: Option<String>,
}

/// The database at a moment: per table (`schema.table`, the prefix
/// stripped), the log position, committed transactions.
#[derive(Debug, Default)]
struct Snapshot {
    tables: BTreeMap<String, Rows>,
    log_bytes: i64,
    commits: i64,
    /// Connections (sessions) opened so far.
    connections: i64,
}

/// What's watched, per backend.
enum Watcher {
    Postgres(flwrs_core::postgres::tokio_postgres::Client),
    Mysql(flwrs_core::mysql::mysql_async::Pool),
}

impl Watcher {
    async fn connect(backbone: &Backbone) -> Self {
        match backbone.backend {
            "postgres" => {
                let (client, connection) = flwrs_core::postgres::tokio_postgres::connect(
                    backbone.direct_url.as_ref().unwrap_or(&backbone.url),
                    flwrs_core::postgres::tokio_postgres::NoTls,
                )
                .await
                .expect("the measuring connection");
                tokio::spawn(connection);
                Watcher::Postgres(client)
            }
            _ => Watcher::Mysql(flwrs_core::mysql::mysql_async::Pool::new(
                backbone
                    .direct_url
                    .as_ref()
                    .unwrap_or(&backbone.url)
                    .as_str(),
            )),
        }
    }

    async fn snapshot(&self, prefix: &str) -> Snapshot {
        let short = |schema: &str, table: &str| {
            format!(
                "{}.{table}",
                schema.strip_prefix(&format!("{prefix}_")).unwrap_or(schema)
            )
        };
        let mut snapshot = Snapshot::default();
        match self {
            Watcher::Postgres(c) => {
                // Stats a backend holds are flushed at most every second.
                tokio::time::sleep(Duration::from_millis(1_100)).await;
                c.execute("SELECT pg_stat_clear_snapshot()", &[])
                    .await
                    .unwrap();
                for row in c
                    .query(
                        "SELECT schemaname::text, relname::text, n_tup_ins, n_tup_upd, n_tup_del,
                                seq_scan + coalesce(idx_scan, 0)
                         FROM pg_stat_user_tables WHERE schemaname LIKE $1",
                        &[&format!("{prefix}\\_%")],
                    )
                    .await
                    .unwrap()
                {
                    let (schema, table): (String, String) = (row.get(0), row.get(1));
                    snapshot.tables.insert(
                        short(&schema, &table),
                        Rows {
                            inserted: row.get(2),
                            updated: row.get(3),
                            deleted: row.get(4),
                            read: row.get(5),
                        },
                    );
                }
                let row = c
                    .query_one(
                        "SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), '0/0')::bigint,
                                xact_commit, sessions
                         FROM pg_stat_database WHERE datname = current_database()",
                        &[],
                    )
                    .await
                    .unwrap();
                snapshot.log_bytes = row.get(0);
                snapshot.commits = row.get(1);
                snapshot.connections = row.get(2);
            }
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let mut c = pool.get_conn().await.unwrap();
                let rows: Vec<(String, String, i64, i64, i64, i64)> = c
                    .exec(
                        "SELECT OBJECT_SCHEMA, OBJECT_NAME, CAST(COUNT_INSERT AS SIGNED),
                                CAST(COUNT_UPDATE AS SIGNED), CAST(COUNT_DELETE AS SIGNED),
                                CAST(COUNT_FETCH AS SIGNED)
                         FROM performance_schema.table_io_waits_summary_by_table
                         WHERE OBJECT_SCHEMA LIKE ?",
                        (format!("{prefix}\\_%"),),
                    )
                    .await
                    .unwrap();
                for (schema, table, inserted, updated, deleted, read) in rows {
                    snapshot.tables.insert(
                        short(&schema, &table),
                        Rows {
                            inserted,
                            updated,
                            deleted,
                            read,
                        },
                    );
                }
                // Every binary log's size: one that rotated still counts.
                let logs: Vec<flwrs_core::mysql::mysql_async::Row> =
                    c.query("SHOW BINARY LOGS").await.unwrap();
                snapshot.log_bytes = logs
                    .iter()
                    .map(|r| r.get::<u64, _>(1).unwrap_or(0) as i64)
                    .sum();
                let commits: Option<(String, String)> = c
                    .query_first("SHOW GLOBAL STATUS LIKE 'Com_commit'")
                    .await
                    .unwrap();
                snapshot.commits = commits.and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                let connections: Option<(String, String)> = c
                    .query_first("SHOW GLOBAL STATUS LIKE 'Connections'")
                    .await
                    .unwrap();
                snapshot.connections = connections.and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
            }
        }
        snapshot
    }

    /// Starts the statement statistics over (MySQL's digests, Postgres'
    /// `pg_stat_statements` when it's installed), so what's read later is
    /// this run's.
    async fn reset_statements(&self) {
        match self {
            Watcher::Postgres(c) => {
                if c.batch_execute("SELECT pg_stat_statements_reset()")
                    .await
                    .is_err()
                {
                    eprintln!(
                        "note: pg_stat_statements isn't installed: statements come from samples only"
                    );
                }
            }
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                if let Ok(mut c) = pool.get_conn().await {
                    let _ = c
                        .query_drop(
                            "TRUNCATE performance_schema.events_statements_summary_by_digest",
                        )
                        .await;
                }
            }
        }
    }

    /// The statements run so far, by shape: MySQL's digests in the test's
    /// schemas and its prepared statements (the server's are), Postgres'
    /// `pg_stat_statements` (every database user's: run nothing else
    /// meanwhile).
    async fn digests(&self, prefix: &str) -> BTreeMap<String, Digest> {
        let mut out = BTreeMap::new();
        match self {
            Watcher::Postgres(c) => {
                let Ok(rows) = c
                    .query(
                        "SELECT queryid::text, query, calls, rows,
                                (total_exec_time * 1000)::bigint
                         FROM pg_stat_statements
                         WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())",
                        &[],
                    )
                    .await
                else {
                    return out;
                };
                for r in rows {
                    let text: String = r.get(1);
                    out.insert(
                        r.get::<_, String>(0),
                        Digest {
                            sample: Some(text.clone()),
                            text,
                            calls: r.get(2),
                            examined: r.get::<_, i64>(4),
                            sent: r.get(3),
                            no_index: 0,
                        },
                    );
                }
            }
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let Ok(mut c) = pool.get_conn().await else {
                    return out;
                };
                #[allow(clippy::type_complexity)]
                let rows: Vec<(
                    String,
                    Option<String>,
                    i64,
                    i64,
                    i64,
                    i64,
                    Option<String>,
                )> = c
                    .exec(
                        "SELECT DIGEST, DIGEST_TEXT, CAST(COUNT_STAR AS SIGNED),
                                CAST(SUM_ROWS_EXAMINED AS SIGNED), CAST(SUM_ROWS_SENT AS SIGNED),
                                CAST(SUM_NO_INDEX_USED AS SIGNED), QUERY_SAMPLE_TEXT
                         FROM performance_schema.events_statements_summary_by_digest
                         WHERE DIGEST_TEXT LIKE ? AND DIGEST IS NOT NULL",
                        (format!("%{prefix}\\_%"),),
                    )
                    .await
                    .unwrap_or_default();
                for (digest, text, calls, examined, sent, no_index, sample) in rows {
                    out.insert(
                        digest,
                        Digest {
                            text: text.unwrap_or_default(),
                            calls,
                            examined,
                            sent,
                            no_index,
                            sample: sample.filter(|q| !q.ends_with("...")),
                        },
                    );
                }
                // Prepared statements (the server's main queries) aren't
                // digested: their instances, summed by text and schema.
                let prepared: Vec<(String, i64, i64, i64, i64)> = c
                    .exec(
                        "SELECT p.SQL_TEXT, CAST(SUM(p.COUNT_EXECUTE) AS SIGNED),
                                CAST(SUM(p.SUM_ROWS_EXAMINED) AS SIGNED),
                                CAST(SUM(p.SUM_ROWS_SENT) AS SIGNED),
                                CAST(SUM(p.SUM_NO_INDEX_USED) AS SIGNED)
                         FROM performance_schema.prepared_statements_instances p
                         WHERE p.SQL_TEXT LIKE ?
                         GROUP BY p.SQL_TEXT",
                        (format!("%{prefix}\\_%"),),
                    )
                    .await
                    .unwrap_or_default();
                for (text, calls, examined, sent, no_index) in prepared {
                    let entry = out
                        .entry(format!("prepared:{text}"))
                        .or_insert_with(|| Digest {
                            text: text.clone(),
                            sample: Some(text.clone()),
                            ..Digest::default()
                        });
                    entry.calls += calls;
                    entry.examined += examined;
                    entry.sent += sent;
                    entry.no_index += no_index;
                }
            }
        }
        out
    }

    /// Each table's average row size in bytes (`schema.table` as in
    /// snapshots).
    async fn row_sizes(&self, prefix: &str, tables: &[String]) -> BTreeMap<String, f64> {
        let mut sizes = BTreeMap::new();
        for name in tables {
            let (schema, table) = name.split_once('.').unwrap();
            let schema = format!("{prefix}_{schema}");
            let size = match self {
                Watcher::Postgres(c) => c
                    .query_one(
                        &format!(
                            "SELECT coalesce(avg(pg_column_size(t.*)), 0)::float8 FROM \"{schema}\".\"{table}\" t"
                        ),
                        &[],
                    )
                    .await
                    .map(|r| r.get::<_, f64>(0))
                    .unwrap_or(0.0),
                Watcher::Mysql(pool) => {
                    use flwrs_core::mysql::mysql_async::prelude::Queryable;
                    let mut c = pool.get_conn().await.unwrap();
                    let _ = c
                        .query_drop(format!("ANALYZE TABLE `{schema}`.`{table}`"))
                        .await;
                    let size: Option<Option<i64>> = c
                        .exec_first(
                            "SELECT CAST(AVG_ROW_LENGTH AS SIGNED) FROM information_schema.tables
                             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                            (schema.clone(), table),
                        )
                        .await
                        .unwrap_or(None);
                    size.flatten().unwrap_or(0) as f64
                }
            };
            sizes.insert(name.clone(), size);
        }
        sizes
    }

    /// The statements running now (the server's sessions), whole.
    async fn running(&self, prefix: &str) -> Vec<String> {
        match self {
            Watcher::Postgres(c) => c
                .query(
                    "SELECT query FROM pg_stat_activity
                     WHERE state = 'active' AND application_name = 'flwrs'",
                    &[],
                )
                .await
                .map(|rows| rows.into_iter().map(|r| r.get(0)).collect())
                .unwrap_or_default(),
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let Ok(mut c) = pool.get_conn().await else {
                    return vec![];
                };
                c.exec::<Option<String>, _, _>(
                    "SELECT INFO FROM information_schema.PROCESSLIST
                     WHERE COMMAND = 'Query' AND ID <> CONNECTION_ID() AND INFO LIKE ?",
                    (format!("%{prefix}\\_%"),),
                )
                .await
                .map(|v| v.into_iter().flatten().collect())
                .unwrap_or_default()
            }
        }
    }

    /// Statements no index can serve, whatever the tables' sizes: each
    /// statement seen (Postgres: running, sampled; MySQL: every digest's
    /// sample) explained, Postgres with sequential scans off and a generic
    /// plan (a `Seq Scan` left means no index fits), MySQL as `EXPLAIN`
    /// (a full scan, `ALL` or a whole index, with no key it could use).
    /// Each: the statement (shortened) and what scans.
    async fn full_scans(
        &self,
        prefix: &str,
        seen: &[String],
        digests: &BTreeMap<String, Digest>,
    ) -> Vec<Value> {
        let shorten = |q: &str| -> String {
            q.replace(&format!("{prefix}_"), "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(240)
                .collect()
        };
        let mut found = vec![];
        match self {
            Watcher::Postgres(c) => {
                let schemas: Vec<String> = c
                    .query(
                        "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE $1",
                        &[&format!("{prefix}\\_%")],
                    )
                    .await
                    .map(|r| r.into_iter().map(|r| r.get(0)).collect())
                    .unwrap_or_default();
                let mut done = std::collections::BTreeSet::new();
                let texts: Vec<&String> = digests
                    .values()
                    .map(|d| &d.text)
                    .chain(seen.iter())
                    .collect();
                for q in texts {
                    let q = q.trim().trim_end_matches(';');
                    let lower = q.to_ascii_lowercase();
                    if !(lower.starts_with("select")
                        || lower.starts_with("update")
                        || lower.starts_with("delete")
                        || lower.starts_with("with"))
                        || !done.insert(shorten(q))
                    {
                        continue;
                    }
                    for schema in &schemas {
                        let _ = c
                            .batch_execute(&format!(
                                "SET search_path TO \"{schema}\"; SET enable_seqscan = off"
                            ))
                            .await;
                        // The plan comes as `json`: read as text (simple query).
                        let Ok(messages) = c
                            .simple_query(&format!("EXPLAIN (GENERIC_PLAN, FORMAT JSON) {q}"))
                            .await
                        else {
                            continue;
                        };
                        let Some(text) = messages.iter().find_map(|m| match m {
                            flwrs_core::postgres::tokio_postgres::SimpleQueryMessage::Row(r) => {
                                r.get(0).map(str::to_string)
                            }
                            _ => None,
                        }) else {
                            continue;
                        };
                        let plan: Value = serde_json::from_str(&text).unwrap_or_default();
                        let mut scans = vec![];
                        unconditioned_scans(&plan[0]["Plan"], &mut scans);
                        if !scans.is_empty() {
                            found.push(json!({
                                "statement": shorten(q),
                                "scans": scans,
                            }));
                        }
                        break;
                    }
                }
                let _ = c
                    .batch_execute("RESET search_path; RESET enable_seqscan")
                    .await;
            }
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let Ok(mut c) = pool.get_conn().await else {
                    return found;
                };
                for d in digests.values() {
                    let Some(sample) = &d.sample else {
                        continue;
                    };
                    let lower = sample.trim_start().to_ascii_lowercase();
                    if !(lower.starts_with("select")
                        || lower.starts_with("update")
                        || lower.starts_with("delete")
                        || lower.starts_with("with"))
                    {
                        continue;
                    }
                    // A prepared statement's `?`s: values that keep every
                    // index usable.
                    let sample = sample
                        .replace("LIMIT ?", "LIMIT 1")
                        .replace("OFFSET ?", "OFFSET 0")
                        .replace('?', "'0'");
                    let Ok(rows) = c
                        .query::<flwrs_core::mysql::mysql_async::Row, _>(format!(
                            "EXPLAIN {sample}"
                        ))
                        .await
                    else {
                        continue;
                    };
                    let scans: Vec<String> = rows
                        .iter()
                        .filter_map(|r| {
                            let text = |name: &str| -> Option<String> {
                                r.get_opt::<Option<String>, _>(name)
                                    .and_then(|v| v.ok())
                                    .flatten()
                            };
                            let kind = text("type")?;
                            let key = text("key");
                            let possible = text("possible_keys");
                            let whole = !lower.contains(" where ");
                            ((kind == "ALL" || kind == "index") && (possible.is_none() || whole))
                                .then(|| {
                                    format!(
                                        "{} on {} (key {}{})",
                                        kind,
                                        text("table").unwrap_or_default(),
                                        key.unwrap_or_else(|| "none".into()),
                                        if whole { "; no WHERE" } else { "" }
                                    )
                                })
                        })
                        .collect();
                    if !scans.is_empty() {
                        found.push(json!({
                            "statement": shorten(&d.text),
                            "scans": scans,
                        }));
                    }
                }
            }
        }
        found
    }

    /// The cluster's connections open now, busy or idle. Through a pooler:
    /// the pooler's to the server.
    async fn sessions(&self) -> i64 {
        match self {
            Watcher::Postgres(c) => c
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()
                       AND datname = current_database()",
                    &[],
                )
                .await
                .map(|r| r.get(0))
                .unwrap_or(0),
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let Ok(mut c) = pool.get_conn().await else {
                    return 0;
                };
                // The watcher's own aren't told apart: a few at most.
                c.query_first(
                    "SELECT COUNT(*) FROM information_schema.PROCESSLIST
                     WHERE ID <> CONNECTION_ID() AND COMMAND NOT IN ('Daemon', 'Binlog Dump')",
                )
                .await
                .ok()
                .flatten()
                .unwrap_or(0)
            }
        }
    }

    /// Sessions waiting for the main DB's write lock now.
    async fn lock_waiters(&self, prefix: &str) -> i64 {
        match self {
            // `WRITE_LOCK` is a transaction-scoped advisory lock.
            Watcher::Postgres(c) => c
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock' AND wait_event = 'advisory'",
                    &[],
                )
                .await
                .map(|r| r.get(0))
                .unwrap_or(0),
            // `WRITE_LOCK` is a `SELECT … FOR UPDATE` on the main DB's
            // `flwrs_write_lock` row.
            Watcher::Mysql(pool) => {
                use flwrs_core::mysql::mysql_async::prelude::Queryable;
                let Ok(mut c) = pool.get_conn().await else {
                    return 0;
                };
                c.exec_first(
                    "SELECT COUNT(*) FROM performance_schema.data_lock_waits w
                     JOIN performance_schema.data_locks l
                       ON l.ENGINE_LOCK_ID = w.BLOCKING_ENGINE_LOCK_ID
                     WHERE l.OBJECT_SCHEMA = ? AND l.OBJECT_NAME = 'flwrs_write_lock'",
                    (format!("{prefix}_main"),),
                )
                .await
                .ok()
                .flatten()
                .unwrap_or(0)
            }
        }
    }
}

/// One scene of the mix: hot on one host, spread, or cool.
#[derive(Clone, Copy)]
enum Kind {
    Hot,
    Spread,
    Cool,
}

impl Kind {
    fn of(i: usize) -> Self {
        [Kind::Hot, Kind::Spread][i % 2]
    }

    fn defaults(self) -> Value {
        match self {
            Kind::Hot => json!({}),
            Kind::Spread => {
                json!({"partitioning": {"slots": 64, "hosts": {"min": 1, "max": 3}}})
            }
            Kind::Cool => json!({"mode": "cool", "replicas": {"min": 2}}),
        }
    }
}

/// Makes and enables one scene through `entry`; its id and its first node's.
async fn make_scene(client: &reqwest::Client, entry: &Server, kind: Kind) -> (String, String) {
    let (status, scene) = call(
        client,
        Method::POST,
        &format!("{}/scenes", entry.base),
        Some(json!({"name": unique_name("load")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let id = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{id}", entry.base);
    let (status, body) = call(
        client,
        Method::PUT,
        &base,
        Some(json!({"name": scene["name"], "defaults": kind.defaults()})),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let mut first = String::new();
    let nodes = match kind {
        Kind::Cool => vec![
            json!({"plugin_id": "flwrs.error-catch", "config": {"launch": "local"}}),
            json!({"plugin_id": "debug-sink", "config": {"launch": "local", "replicas": {"min": 2}}}),
        ],
        _ => vec![json!({"plugin_id": "flwrs.error-catch", "config": {"launch": "local"}}); 2],
    };
    for node in nodes {
        let (status, node) = call(client, Method::POST, &format!("{base}/nodes"), Some(node)).await;
        assert!(status < 300, "{status} {node}");
        if first.is_empty() {
            first = node["id"].as_str().unwrap().to_string();
        }
    }
    let (status, body) = call(client, Method::POST, &format!("{base}/enable"), None).await;
    assert!(status < 300, "{status} {body}");
    (id, first)
}

/// Waits until `/status` shows every scene running somewhere.
async fn until_all_run(client: &reqwest::Client, entry: &Server, scenes: usize) {
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let (status, body) =
            call(client, Method::GET, &format!("{}/status", entry.base), None).await;
        let running = body["scenes"]
            .as_array()
            .map_or(0, |s| s.iter().filter(|s| s["state"] == "RUNNING").count());
        if status == 200 && running >= scenes {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{running} of {scenes} scenes running after 10 minutes"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One client's writes, how long each took.
#[derive(Default)]
struct Edits {
    /// A scene read, renamed and saved.
    saves: Vec<Duration>,
    /// A node moved (layout only).
    layouts: Vec<Duration>,
}

/// The web UI's writes: a client per instance renaming a scene and moving
/// its first node every second, until `stop`; each write's latency.
async fn edit_loop(
    client: reqwest::Client,
    entry: String,
    scenes: Arc<Vec<(String, String)>>,
    offset: usize,
    step: usize,
    stop: Arc<AtomicBool>,
) -> Edits {
    let mut edits = Edits::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut i = offset;
    while !stop.load(Ordering::Relaxed) {
        tick.tick().await;
        let (scene, node) = &scenes[i % scenes.len()];
        i += step;
        let started = Instant::now();
        let (status, body) = call(
            &client,
            Method::GET,
            &format!("{entry}/scenes/by-id/{scene}"),
            None,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = call(
            &client,
            Method::PUT,
            &format!("{entry}/scenes/by-id/{scene}"),
            Some(
                json!({"name": unique_name("edited"), "max_hops": body["max_hops"],
                "defaults": body["defaults"], "groups": body["groups"]}),
            ),
        )
        .await;
        assert!(status < 300 || status == 409, "{status} {body}");
        edits.saves.push(started.elapsed());
        let started = Instant::now();
        let (status, body) = call(
            &client,
            Method::PATCH,
            &format!("{entry}/scenes/by-id/{scene}/layout"),
            Some(json!({"nodes": {node: {"x": (i % 500) as f64, "y": 40.0}}})),
        )
        .await;
        assert!(status < 300, "{status} {body}");
        edits.layouts.push(started.elapsed());
    }
    edits
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i].as_secs_f64() * 1000.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_bookkeeping_load() {
    let which = std::env::var("FLWRS_LOAD_BACKBONE").unwrap_or_else(|_| "postgres".into());
    let backbone = match which.as_str() {
        "postgres" => postgres(),
        "mysql" => mysql("FLWRS_TEST_MYSQL"),
        "mariadb" => mysql("FLWRS_TEST_MARIADB"),
        other => panic!("FLWRS_LOAD_BACKBONE: {other}? postgres, mysql or mariadb"),
    };
    let Some(backbone) = backbone else {
        eprintln!("skipped: no {which} test server named");
        return;
    };
    let hot_count = env_number("FLWRS_LOAD_SCENES", 300) as usize;
    let cool_count = env_number("FLWRS_LOAD_COOL", 10) as usize;
    let scene_count = hot_count + cool_count;
    let packages = tempfile::tempdir().unwrap();
    let debug_sink = {
        let out = packages.path().to_path_buf();
        tokio::task::spawn_blocking(move || common::package("debug_sink", &out))
    };
    let instances = env_number("FLWRS_LOAD_INSTANCES", 3).max(1) as usize;
    let window = Duration::from_secs(env_number("FLWRS_LOAD_WINDOW_S", 60));

    let binary = server_binary();
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..instances)
        .map(|_| tempfile::tempdir().unwrap())
        .collect();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        // The default timings, not the other tests' short ones.
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")))
            .replace("lease_ttl = \"3s\"\n", "")
            .replace("lease_renew_every = \"1s\"\n", "")
            .replace("check_every = \"1s\"\n", "")
            .replace("level = \"INFO\"", "level = \"WARN\"");
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    let client = reqwest::Client::new();
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let servers: Vec<Server> = servers.into_iter().map(|(_, s)| s).collect();
    common::install(&client, &servers[0].base, &debug_sink.await.unwrap()).await;

    // Statements are counted from here: the set-up's too, so every
    // statement the cluster runs gets explained.
    let watcher = Arc::new(Watcher::connect(&backbone).await);
    watcher.reset_statements().await;
    let started = Instant::now();
    let scenes: Vec<(String, String)> = futures_util::stream::iter(0..scene_count)
        .map(|i| {
            let client = client.clone();
            let entry = &servers[i % servers.len()];
            let kind = if i < cool_count {
                Kind::Cool
            } else {
                Kind::of(i)
            };
            async move { make_scene(&client, entry, kind).await }
        })
        .buffer_unordered(SETUP_AT_ONCE)
        .collect()
        .await;
    eprintln!(
        "{scene_count} scenes made in {:.0} s",
        started.elapsed().as_secs_f64()
    );
    until_all_run(&client, &servers[0], scene_count).await;
    eprintln!(
        "all running after {:.0} s; settling 30 s",
        started.elapsed().as_secs_f64()
    );
    tokio::time::sleep(Duration::from_secs(30)).await;

    let before = watcher.snapshot(&prefix).await;
    let digests_before = watcher.digests(&prefix).await;
    let stop = Arc::new(AtomicBool::new(false));
    let scenes = Arc::new(scenes);
    let editors: Vec<_> = servers
        .iter()
        .enumerate()
        .map(|(i, s)| {
            tokio::spawn(edit_loop(
                client.clone(),
                s.base.clone(),
                scenes.clone(),
                i,
                servers.len(),
                stop.clone(),
            ))
        })
        .collect();
    let sampler = {
        let (watcher, stop, prefix) = (watcher.clone(), stop.clone(), prefix.clone());
        tokio::spawn(async move {
            let (mut samples, mut waiting, mut most) = (0u64, 0i64, 0i64);
            let (mut sessions, mut most_sessions) = (0i64, 0i64);
            let mut statements: BTreeMap<String, u64> = BTreeMap::new();
            while !stop.load(Ordering::Relaxed) {
                let n = watcher.lock_waiters(&prefix).await;
                samples += 1;
                waiting += n;
                most = most.max(n);
                let open = watcher.sessions().await;
                sessions += open;
                most_sessions = most_sessions.max(open);
                for q in watcher.running(&prefix).await {
                    *statements.entry(q).or_default() += 1;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (samples, waiting, most, sessions, most_sessions, statements)
        })
    };
    // Each server's own CPU use, as it reports it (its plugins aside): what
    // the cluster's work costs beside the database.
    let cpu = {
        let (client, stop) = (client.clone(), stop.clone());
        let url = format!("{}/status", servers[0].base);
        tokio::spawn(async move {
            let mut seen: BTreeMap<String, Vec<f64>> = BTreeMap::new();
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let (_, body) = call(&client, Method::GET, &url, None).await;
                for i in body["instances"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(cores)) = (
                        i["instance_id"].as_str(),
                        i["process"]["cpu_cores"].as_f64(),
                    ) {
                        seen.entry(id.to_string()).or_default().push(cores);
                    }
                }
            }
            seen.into_iter()
                .map(|(id, v)| (id, v.iter().sum::<f64>() / v.len() as f64))
                .collect::<BTreeMap<String, f64>>()
        })
    };
    let measured = Instant::now();
    tokio::time::sleep(window).await;
    stop.store(true, Ordering::Relaxed);
    let elapsed = measured.elapsed().as_secs_f64();
    let after = watcher.snapshot(&prefix).await;
    let digests_after = watcher.digests(&prefix).await;
    let cpu = cpu.await.unwrap();
    let summary = |mut took: Vec<Duration>| -> Value {
        took.sort();
        json!({
            "count": took.len(),
            "p50_ms": percentile(&took, 0.5),
            "p95_ms": percentile(&took, 0.95),
            "max_ms": percentile(&took, 1.0),
        })
    };
    let (mut saves, mut layouts, mut by_instance) = (vec![], vec![], vec![]);
    for (editor, server) in editors.into_iter().zip(&servers) {
        let edits = editor.await.unwrap();
        // The assigner's instance also plans and checks scenes.
        let (_, seen) = call(
            &client,
            Method::GET,
            &format!("{}/cluster/instances", server.base),
            None,
        )
        .await;
        let mut both = edits.saves.clone();
        both.extend(&edits.layouts);
        let mut entry = summary(both);
        entry["assigner"] = json!(seen["self"]["assigner"]);
        by_instance.push(entry);
        saves.extend(edits.saves);
        layouts.extend(edits.layouts);
    }
    let mut edits = summary(saves.iter().chain(&layouts).copied().collect());
    edits["saves"] = summary(saves);
    edits["layouts"] = summary(layouts);
    edits["by_instance"] = json!(by_instance);
    let (samples, waiting, most, sessions, most_sessions, statements) = sampler.await.unwrap();
    let seen: Vec<String> = statements.keys().cloned().collect();
    let scans_found = watcher.full_scans(&prefix, &seen, &digests_after).await;
    let short = |q: &str| -> String {
        q.replace(&format!("{prefix}_"), "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(110)
            .collect()
    };
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    for (q, n) in statements {
        *merged.entry(short(&q)).or_default() += n;
    }
    let mut statements: Vec<(String, u64)> = merged.into_iter().collect();
    statements.sort_by_key(|s| std::cmp::Reverse(s.1));
    statements.truncate(25);

    let names: Vec<String> = after.tables.keys().cloned().collect();
    let sizes = watcher.row_sizes(&prefix, &names).await;
    let mut tables = vec![];
    let mut total_rows = 0.0;
    let mut total_bytes = 0.0;
    for name in &names {
        let (a, b) = (
            after.tables[name],
            before.tables.get(name).copied().unwrap_or_default(),
        );
        let changed = (a.inserted - b.inserted) + (a.updated - b.updated) + (a.deleted - b.deleted);
        let read = a.read - b.read;
        if changed == 0 && read == 0 {
            continue;
        }
        let per_second = changed as f64 / elapsed;
        let size = sizes.get(name).copied().unwrap_or(0.0);
        total_rows += per_second;
        total_bytes += per_second * size;
        tables.push(json!({
            "table": name,
            "inserted_per_s": (a.inserted - b.inserted) as f64 / elapsed,
            "updated_per_s": (a.updated - b.updated) as f64 / elapsed,
            "deleted_per_s": (a.deleted - b.deleted) as f64 / elapsed,
            "row_bytes": size,
            "bytes_per_s": per_second * size,
            "reads_per_s": read as f64 / elapsed,
        }));
    }
    tables.sort_by(|a, b| {
        b["bytes_per_s"]
            .as_f64()
            .partial_cmp(&a["bytes_per_s"].as_f64())
            .unwrap()
    });
    let mut scans: Vec<Value> = digests_after
        .iter()
        .filter_map(|(k, a)| {
            let b = digests_before.get(k).cloned().unwrap_or_default();
            let examined = a.examined - b.examined;
            (a.calls > b.calls).then(|| {
                let calls = (a.calls - b.calls).max(1);
                json!({
                    "statement": a.text.replace(&format!("{prefix}_"), "").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect::<String>(),
                    "calls_per_s": calls as f64 / elapsed,
                    "examined_per_s": examined as f64 / elapsed,
                    "examined_per_call": examined as f64 / calls as f64,
                    "sent_per_call": (a.sent - b.sent) as f64 / calls as f64,
                    "no_index": a.no_index - b.no_index,
                })
            })
        })
        .collect();
    scans.sort_by(|a, b| {
        b["examined_per_s"]
            .as_f64()
            .partial_cmp(&a["examined_per_s"].as_f64())
            .unwrap()
    });
    // The most often run too: cheap ones add up in round trips and commits.
    let mut often: Vec<Value> = scans.clone();
    often.sort_by(|a, b| {
        b["calls_per_s"]
            .as_f64()
            .partial_cmp(&a["calls_per_s"].as_f64())
            .unwrap()
    });
    let calls: f64 = often.iter().filter_map(|s| s["calls_per_s"].as_f64()).sum();
    often.truncate(25);
    scans.truncate(25);
    let report = json!({
        "backbone": which,
        "instances": instances,
        "scenes": hot_count,
        "cool_scenes": cool_count,
        "window_s": elapsed,
        "log_bytes_per_s": (after.log_bytes - before.log_bytes) as f64 / elapsed,
        "commits_per_s": (after.commits - before.commits) as f64 / elapsed,
        "connections_per_s": (after.connections - before.connections) as f64 / elapsed,
        "sessions": {
            "mean": sessions as f64 / samples.max(1) as f64,
            "most": most_sessions,
        },
        "server_cpu_cores": cpu,
        "rows_per_s": total_rows,
        "row_bytes_per_s": total_bytes,
        "tables": tables,
        "write_lock": {
            "samples": samples,
            "mean_waiting": waiting as f64 / samples.max(1) as f64,
            "most_waiting": most,
        },
        // MySQL: rows examined; Postgres: execution time in µs.
        "statement_cost": if which == "postgres" { "exec_us" } else { "rows_examined" },
        "statements_by_cost": scans,
        "statements_per_s": calls,
        "statements_by_calls": often,
        "full_scans": scans_found,
        "running_statements": statements
            .iter()
            .map(|(q, n)| json!({"statement": q, "seen": n}))
            .collect::<Vec<_>>(),
        "edits": edits,
    });
    eprintln!("{report:#}");
    eprintln!(
        "{:<36} {:>8} {:>8} {:>8} {:>7} {:>10} {:>9}",
        "table", "ins/s", "upd/s", "del/s", "row B", "B/s", "reads/s"
    );
    for t in report["tables"].as_array().unwrap() {
        eprintln!(
            "{:<36} {:>8.1} {:>8.1} {:>8.1} {:>7.0} {:>10.0} {:>9.1}",
            t["table"].as_str().unwrap(),
            t["inserted_per_s"].as_f64().unwrap(),
            t["updated_per_s"].as_f64().unwrap(),
            t["deleted_per_s"].as_f64().unwrap(),
            t["row_bytes"].as_f64().unwrap(),
            t["bytes_per_s"].as_f64().unwrap(),
            t["reads_per_s"].as_f64().unwrap(),
        );
    }
    if let Ok(path) = std::env::var("FLWRS_LOAD_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
    drop(servers);
}
