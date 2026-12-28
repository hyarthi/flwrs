//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::sql::args::{ConnectionArgs, ConnectionForm};
use flwrs_plugin_kit::sql::cdc::Op;
use flwrs_plugin_kit::sql::dialect::{Dialect, Mysql, Postgres};
use flwrs_plugin_kit::sql::postgres::cdc::check_name;
use flwrs_plugin_kit::sql::{ConnectionConfig, MysqlConfig, PostgresConfig};
use flwrs_plugin_kit::state::node::{StateArgs, StateSettings};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;

/// Events waiting for the hub's answer at most, by default.
pub const MAX_IN_FLIGHT: usize = 256;
/// Rows read at a time in an initial snapshot, by default.
pub const SNAPSHOT_CHUNK: usize = 1000;

/// flwrs source plugin that streams a PostgreSQL, MySQL or MariaDB database's changes
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// PostgreSQL: the publication whose tables' changes are streamed
    #[arg(long)]
    pub publication: Option<String>,
    /// JSON file: the tables (MySQL / MariaDB: streamed; PostgreSQL: the publication is made with them, if it doesn't exist)
    #[arg(long)]
    pub tables: Option<PathBuf>,
    /// PostgreSQL: the replication slot (default: flwrs_ and the node's id)
    #[arg(long)]
    pub slot: Option<String>,
    /// MySQL / MariaDB: the replica id the node reads the binary log as (default: a number from the node's id)
    #[arg(long)]
    pub server_id: Option<u32>,
    /// MySQL / MariaDB: how the node finds its place again: auto (by GTID where the server has them), file or gtid
    #[arg(long)]
    pub position: Option<String>,
    /// JSON file: the changes that become events (insert, update, delete, truncate)
    #[arg(long)]
    pub operations: Option<PathBuf>,
    /// Before streaming, send the tables' rows as they are (op snapshot), once per table
    #[arg(long)]
    pub snapshot: bool,
    /// Rows read at a time in the snapshot
    #[arg(long)]
    pub snapshot_chunk: Option<usize>,
    /// Events waiting for the hub's answer at most
    #[arg(long)]
    pub max_in_flight: Option<usize>,
    /// JSON file: the events' payload schema (configured)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
    /// JSON file: where the checkpoint is kept ({"backend": "local" |
    /// "server" | "database", "database": …})
    #[arg(long)]
    pub state: Option<PathBuf>,
    #[command(flatten)]
    pub state_db: StateArgs,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out, &mut problems);
        if let Some(publication) = &self.publication {
            out.insert("publication".into(), json!(publication));
        }
        if let Some(slot) = &self.slot {
            out.insert("slot".into(), json!(slot));
        }
        if let Some(id) = self.server_id {
            out.insert("server_id".into(), json!(id));
        }
        if let Some(p) = &self.position {
            out.insert("position".into(), json!(p));
        }
        if let Some(n) = self.max_in_flight {
            out.insert("max_in_flight".into(), json!(n));
        }
        if self.snapshot {
            out.insert("snapshot".into(), json!(true));
        }
        if let Some(n) = self.snapshot_chunk {
            out.insert("snapshot_chunk".into(), json!(n));
        }
        for (key, path) in [
            ("tables", &self.tables),
            ("operations", &self.operations),
            ("out_schema", &self.out_schema),
            ("state", &self.state),
        ] {
            if let Some(path) = path {
                match flwrs_plugin::cli::read_json(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{}: {e}", key.replace('_', "-"))),
                }
            }
        }
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

/// The slot a node uses unless it names one: `flwrs_` and its id (made
/// fit for a slot's name).
pub fn default_slot(id: &str) -> String {
    let id: String = id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut slot = format!("flwrs_{id}");
    slot.truncate(63);
    slot
}

/// The replica id a node reads a MySQL / MariaDB binary log as unless it
/// names one: a number from its id (FNV-1a), above the small ids servers
/// usually have.
pub fn default_server_id(id: &str) -> u32 {
    let hash = id.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    const LOW: u32 = 0x0010_0000;
    LOW + hash % (u32::MAX - LOW)
}

/// How a MySQL / MariaDB node finds its place in the binary log again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionMode {
    /// By GTID when the server has them (MariaDB; MySQL with `gtid_mode =
    /// ON`), else by file and offset.
    Auto,
    /// By file and offset (one server's).
    File,
    /// By GTID (refused without them).
    Gtid,
}

/// The server changes stream from (the connection's).
#[derive(Debug, Clone)]
pub enum Server {
    Postgres(PostgresConfig),
    Mysql(MysqlConfig),
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub server: Server,
    /// PostgreSQL: the publication (required there).
    pub publication: String,
    pub tables: Vec<String>,
    /// None: the node's default ([`default_slot`]).
    pub slot: Option<String>,
    /// None: the node's default ([`default_server_id`]).
    pub server_id: Option<u32>,
    /// MySQL / MariaDB.
    pub position: PositionMode,
    pub operations: Vec<Op>,
    pub max_in_flight: usize,
    /// Send the tables' rows before streaming (once per table).
    pub snapshot: bool,
    /// Rows read at a time in the snapshot.
    pub snapshot_chunk: usize,
    /// The configured payload schema, if set.
    pub out_schema: Option<SchemaDefinition>,
    /// Where the checkpoint is kept.
    pub state: StateSettings,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Own {
    publication: Option<String>,
    tables: Option<Vec<String>>,
    slot: Option<String>,
    server_id: Option<u32>,
    position: Option<PositionMode>,
    operations: Option<Vec<String>>,
    max_in_flight: Option<usize>,
    snapshot: Option<bool>,
    snapshot_chunk: Option<usize>,
    out_schema: Option<Json>,
    #[serde(default)]
    state: StateSettings,
    /// The state database's password and TLS files: the plugin's (secret,
    /// uploads), not the form's.
    #[allow(dead_code)]
    state_password: Option<String>,
    #[allow(dead_code)]
    state_tls_ca: Option<String>,
    #[allow(dead_code)]
    state_tls_cert: Option<String>,
    #[allow(dead_code)]
    state_tls_key: Option<String>,
}

/// The parsed launch args.
#[derive(Debug)]
pub struct Form {
    connection: ConnectionForm,
    own: Own,
}

impl Form {
    pub fn parse(launch_args: &Json) -> Result<Self, Vec<String>> {
        let Json::Object(mut map) = launch_args.clone() else {
            return Err(vec!["the settings: an object".into()]);
        };
        let connection = ConnectionForm::take(&mut map);
        let own = serde_json::from_value::<Own>(Json::Object(map)).map_err(|e| vec![e.to_string()]);
        match (connection, own) {
            (Ok(connection), Ok(own)) => Ok(Form { connection, own }),
            (c, o) => Err(c.err().into_iter().chain(o.err()).flatten().collect()),
        }
    }

    pub fn check(self) -> Result<Settings, Vec<String>> {
        let own = self.own;
        let mut problems = vec![];
        let server = match &self.connection.connection {
            // The stream, and what's asked around it, on the server itself.
            ConnectionConfig::Postgres(pg) => Some(Server::Postgres(match pg.direct() {
                Some(direct) => direct,
                None => {
                    problems.push(flwrs_plugin_kit::sql::needs_direct("the change stream"));
                    pg.clone()
                }
            })),
            ConnectionConfig::Mysql(my) => Some(Server::Mysql(match my.direct() {
                Some(direct) => direct,
                None => {
                    problems.push(flwrs_plugin_kit::sql::needs_direct("the change stream"));
                    my.clone()
                }
            })),
            other => {
                problems.push(format!(
                    "connection: changes stream from PostgreSQL, MySQL or MariaDB, not {}",
                    other.type_name()
                ));
                None
            }
        };
        let tables = own.tables.unwrap_or_default();
        match &server {
            Some(Server::Postgres(_)) | None => {
                match &own.publication {
                    Some(p) => {
                        if let Err(e) = check_name("publication", p) {
                            problems.push(e);
                        }
                    }
                    None if server.is_some() => problems.push(
                        "publication: PostgreSQL streams a publication's tables: name it".into(),
                    ),
                    None => {}
                }
                if let Some(slot) = &own.slot
                    && let Err(e) = check_name("slot", slot)
                {
                    problems.push(e);
                }
                if server.is_some() && own.server_id.is_some() {
                    problems.push("server_id: MySQL / MariaDB only (PostgreSQL has a slot)".into());
                }
                if server.is_some() && own.position.is_some() {
                    problems.push("position: MySQL / MariaDB only (PostgreSQL has a slot)".into());
                }
                for t in &tables {
                    if let Err(e) = Postgres.table(t) {
                        problems.push(format!("tables: {e}"));
                    }
                }
            }
            Some(Server::Mysql(_)) => {
                for (key, set) in [
                    ("publication", own.publication.is_some()),
                    ("slot", own.slot.is_some()),
                ] {
                    if set {
                        problems.push(format!(
                            "{key}: PostgreSQL only (MySQL / MariaDB stream the listed tables)"
                        ));
                    }
                }
                if own.server_id == Some(0) {
                    problems.push("server_id: 1 or more".into());
                }
                if tables.is_empty() {
                    problems.push("tables: list the tables whose changes stream".into());
                }
                for t in &tables {
                    if let Err(e) = Mysql.table(t) {
                        problems.push(format!("tables: {e}"));
                    }
                }
            }
        }
        let operations = match own.operations {
            None => vec![Op::Insert, Op::Update, Op::Delete, Op::Truncate],
            Some(names) => {
                if names.is_empty() {
                    problems.push("operations: at least one".into());
                }
                names
                    .iter()
                    .filter_map(|n| {
                        let op = Op::parse(n).filter(|op| *op != Op::Snapshot);
                        if op.is_none() {
                            problems.push(format!(
                                "operations: {n:?}: insert, update, delete or truncate"
                            ));
                        }
                        op
                    })
                    .collect()
            }
        };
        let max_in_flight = own.max_in_flight.unwrap_or(MAX_IN_FLIGHT);
        if !(1..=65_536).contains(&max_in_flight) {
            problems.push("max_in_flight: 1 to 65536".into());
        }
        let snapshot_chunk = own.snapshot_chunk.unwrap_or(SNAPSHOT_CHUNK);
        if !(1..=1_000_000).contains(&snapshot_chunk) {
            problems.push("snapshot_chunk: 1 to 1000000".into());
        }
        let out_schema =
            own.out_schema
                .as_ref()
                .and_then(|json| match rules::parse_json(&json.to_string()) {
                    Ok(s) => {
                        let errors = rules::check_well_formed(&s);
                        problems.extend(errors.into_iter().map(|e| format!("out_schema: {e}")));
                        Some(s)
                    }
                    Err(e) => {
                        problems.push(format!("out_schema: {e}"));
                        None
                    }
                });
        problems.extend(own.state.check());
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            server: server.expect("checked"),
            connection: self.connection,
            publication: own.publication.unwrap_or_default(),
            tables,
            slot: own.slot,
            server_id: own.server_id,
            position: own.position.unwrap_or(PositionMode::Auto),
            operations,
            max_in_flight,
            snapshot: own.snapshot.unwrap_or(false),
            snapshot_chunk,
            out_schema,
            state: own.state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Json {
        json!({
            "connection": {"type": "postgres", "url": "postgres://flwrs@db/app"},
            "publication": "orders",
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert_eq!(s.operations.len(), 4);
        assert_eq!(s.slot, None);
        assert!(s.tables.is_empty());
        assert_eq!(s.max_in_flight, MAX_IN_FLIGHT);
    }

    /// Behind a pooler, everything goes to the server itself.
    #[test]
    fn behind_a_pooler() {
        let mut a = base();
        a["connection"]["pooler"] = json!(true);
        let all = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        assert!(all.contains("direct_url"), "{all}");
        a["connection"]["direct_url"] = json!("postgres://flwrs@server/app");
        let s = Form::parse(&a).unwrap().check().unwrap();
        let Server::Postgres(pg) = s.server else {
            panic!()
        };
        assert_eq!(pg.url, "postgres://flwrs@server/app");
        assert!(!pg.pooler);
    }

    #[test]
    fn every_problem() {
        let mut a = base();
        a["publication"] = json!("Orders");
        a["slot"] = json!("a-b");
        a["tables"] = json!(["a.b.c"]);
        a["operations"] = json!(["insert", "upsert"]);
        a["max_in_flight"] = json!(0);
        let all = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "publication \"Orders\"",
            "slot \"a-b\"",
            "tables: table \"a.b.c\"",
            "operations: \"upsert\"",
            "max_in_flight",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }

    #[test]
    fn mysql() {
        let a = json!({
            "connection": {"type": "mysql", "url": "mysql://flwrs@db/app"},
            "tables": ["orders", "app.items"],
            "server_id": 7,
        });
        let s = Form::parse(&a).unwrap().check().unwrap();
        assert!(matches!(s.server, Server::Mysql(_)));
        assert_eq!(s.server_id, Some(7));
        let a = json!({
            "connection": {"type": "mysql", "url": "mysql://flwrs@db/app"},
            "publication": "orders",
            "slot": "s",
            "server_id": 0,
        });
        let all = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "publication: PostgreSQL only",
            "slot: PostgreSQL only",
            "server_id: 1",
            "tables: list",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
        let mut b = base();
        b["server_id"] = json!(3);
        b.as_object_mut().unwrap().remove("publication");
        let all = Form::parse(&b).unwrap().check().unwrap_err().join("\n");
        assert!(all.contains("server_id: MySQL"), "{all}");
        assert!(all.contains("publication: PostgreSQL streams"), "{all}");
    }

    #[test]
    fn default_server_ids() {
        let a = default_server_id("01JF8ZK3QW1V6Y5N7M2C4B9DXE");
        assert_eq!(a, default_server_id("01JF8ZK3QW1V6Y5N7M2C4B9DXE"));
        assert_ne!(a, default_server_id("01JF8ZK3QW1V6Y5N7M2C4B9DXF"));
        assert!(a >= 0x0010_0000);
    }

    #[test]
    fn default_slots_fit() {
        assert_eq!(
            default_slot("01JF8ZK3QW1V6Y5N7M2C4B9DXE"),
            "flwrs_01jf8zk3qw1v6y5n7m2c4b9dxe"
        );
        assert_eq!(default_slot("edge-box.1"), "flwrs_edge_box_1");
        assert_eq!(default_slot(&"x".repeat(100)).len(), 63);
        assert!(check_name("slot", &default_slot("Some id!")).is_ok());
    }
}
