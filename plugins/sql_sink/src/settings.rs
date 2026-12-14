//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::sql::args::{ConnectionArgs, ConnectionForm};
use flwrs_plugin_kit::sql::dialect::{Dialect, Postgres};
use flwrs_plugin_kit::sql::params;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Events per transaction at most, by default.
pub const BATCH_SIZE: usize = 100;
/// How long a batch waits for more events, by default.
pub const BATCH_WAIT_MS: u64 = 20;

/// flwrs sink plugin that writes events to a SQL database
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// File: a SQL statement run per event, with :name parameters
    #[arg(long)]
    pub statement: Option<PathBuf>,
    /// The table events are written to (schema.table or table)
    #[arg(long)]
    pub table: Option<String>,
    /// insert, upsert or delete (table)
    #[arg(long)]
    pub op: Option<String>,
    /// JSON file: the key columns (upsert, delete)
    #[arg(long)]
    pub keys: Option<PathBuf>,
    /// JSON file: column → the event's field (a dot path, or @event_id …)
    #[arg(long)]
    pub columns: Option<PathBuf>,
    /// Events per transaction at most
    #[arg(long)]
    pub batch_size: Option<usize>,
    /// How long a batch waits for more events (ms)
    #[arg(long)]
    pub batch_wait_ms: Option<u64>,
    /// nack or drop: an event the database refuses
    #[arg(long)]
    pub on_error: Option<String>,
    /// JSON file: the events' payload schema ({"fields": […]})
    #[arg(long)]
    pub in_schema: PathBuf,
    /// File: the statement run per event (configured)
    #[arg(long)]
    pub sql: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out, &mut problems);
        for (key, value) in [
            ("table", &self.table),
            ("op", &self.op),
            ("on_error", &self.on_error),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.batch_size {
            out.insert("batch_size".into(), json!(n));
        }
        if let Some(n) = self.batch_wait_ms {
            out.insert("batch_wait_ms".into(), json!(n));
        }
        for (key, path) in [("statement", &self.statement), ("sql", &self.sql)] {
            if let Some(path) = path {
                match flwrs_plugin::cli::read_text(path) {
                    Ok(text) => {
                        out.insert(key.into(), json!(text));
                    }
                    Err(e) => problems.push(format!("--{key}: {e}")),
                }
            }
        }
        for (key, path) in [
            ("in_schema", Some(&self.in_schema)),
            ("keys", self.keys.as_ref()),
            ("columns", self.columns.as_ref()),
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

/// What table mode does with an event.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    #[default]
    Insert,
    Upsert,
    Delete,
}

/// What an event the database refuses does (a database that can't be
/// reached is always retried).
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// Refused for good: the error catch reports it.
    #[default]
    Nack,
    /// Acknowledged and left out, with a WARN (rate-limited).
    Drop,
}

/// What's written: a statement, or rows of a table.
#[derive(Debug, Clone)]
pub enum Target {
    Statement(String),
    Table {
        table: String,
        op: Op,
        keys: Vec<String>,
        /// Column → parameter (a dot path or `@…`); None: the input's
        /// fields named like the table's columns.
        columns: Option<BTreeMap<String, String>>,
    },
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub target: Target,
    pub batch_size: usize,
    pub batch_wait_ms: u64,
    pub on_error: OnError,
    pub in_schema: SchemaDefinition,
    /// The configured statement, if set.
    pub sql: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Own {
    statement: Option<String>,
    table: Option<String>,
    op: Option<Op>,
    keys: Option<Vec<String>>,
    columns: Option<BTreeMap<String, String>>,
    batch_size: Option<usize>,
    batch_wait_ms: Option<u64>,
    on_error: Option<OnError>,
    in_schema: Json,
    sql: Option<String>,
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
        let table_only = [
            ("op", own.op.is_some()),
            ("keys", own.keys.is_some()),
            ("columns", own.columns.is_some()),
        ];
        let target = match (own.statement, own.table) {
            (Some(statement), None) => {
                if let Err(e) = params::parse(&statement, self.connection.connection.placeholders())
                {
                    problems.push(format!("statement: {e}"));
                }
                for (name, set) in table_only {
                    if set {
                        problems.push(format!("{name}: for table, not statement"));
                    }
                }
                Some(Target::Statement(statement))
            }
            (None, Some(table)) => {
                if let Err(e) = Postgres.table(&table) {
                    problems.push(e);
                }
                let op = own.op.unwrap_or_default();
                let keys = own.keys.unwrap_or_default();
                match op {
                    Op::Insert if !keys.is_empty() => {
                        problems.push("keys: for upsert and delete".into())
                    }
                    Op::Upsert | Op::Delete if keys.is_empty() => problems.push(format!(
                        "keys: the columns that find a row ({})",
                        if op == Op::Upsert { "upsert" } else { "delete" }
                    )),
                    _ => {}
                }
                if let Some(columns) = &own.columns {
                    if columns.is_empty() {
                        problems.push("columns: at least one".into());
                    }
                    for (column, field) in columns {
                        let text = format!("SELECT :{field}");
                        if params::parse(&text, self.connection.connection.placeholders())
                            .map(|s| s.params.len())
                            .unwrap_or(0)
                            != 1
                            || field.contains(char::is_whitespace)
                        {
                            problems.push(format!(
                                "columns.{column}: {field:?} isn't a field (a dot path, or @event_id, @trace_id, @origin_node_id, @create_time, @payload)"
                            ));
                        }
                    }
                    for key in &keys {
                        if !columns.contains_key(key) {
                            problems.push(format!("keys: {key:?} isn't one of the columns"));
                        }
                    }
                }
                Some(Target::Table {
                    table,
                    op,
                    keys,
                    columns: own.columns,
                })
            }
            (Some(_), Some(_)) => {
                problems.push("statement or table, not both".into());
                None
            }
            (None, None) => {
                problems.push("statement or table: what's written".into());
                None
            }
        };
        let batch_size = own.batch_size.unwrap_or(BATCH_SIZE);
        if !(1..=10_000).contains(&batch_size) {
            problems.push("batch_size: 1 to 10000".into());
        }
        let batch_wait_ms = own.batch_wait_ms.unwrap_or(BATCH_WAIT_MS);
        if batch_wait_ms > 60_000 {
            problems.push("batch_wait_ms: at most 60000".into());
        }
        let in_schema = match rules::parse_json(&own.in_schema.to_string()) {
            Ok(s) => {
                let errors = rules::check_well_formed(&s);
                problems.extend(errors.into_iter().map(|e| format!("in_schema: {e}")));
                Some(s)
            }
            Err(e) => {
                problems.push(format!("in_schema: {e}"));
                None
            }
        };
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            connection: self.connection,
            target: target.expect("checked"),
            batch_size,
            batch_wait_ms,
            on_error: own.on_error.unwrap_or_default(),
            in_schema: in_schema.expect("checked"),
            sql: own.sql,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Json {
        json!({
            "connection": {"type": "postgres", "url": "postgres://flwrs@db/app"},
            "table": "readings",
            "in_schema": {"fields": [{"key": "device", "type": "STRING"}]}
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert!(matches!(s.target, Target::Table { op: Op::Insert, .. }));
        assert_eq!(s.batch_size, BATCH_SIZE);
        assert_eq!(s.on_error, OnError::Nack);
    }

    #[test]
    fn every_problem() {
        let mut args = base();
        args["table"] = json!("a.b.c");
        args["op"] = json!("upsert");
        args["columns"] = json!({"id": "@event_id", "v": "not a field"});
        args["batch_size"] = json!(0);
        let all = Form::parse(&args).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "table \"a.b.c\"",
            "keys: the columns",
            "columns.v",
            "batch_size",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
        let mut args = base();
        args["statement"] = json!("INSERT INTO t VALUES (:a)");
        let all = Form::parse(&args).unwrap().check().unwrap_err().join("\n");
        assert!(all.contains("not both"), "{all}");
        args.as_object_mut().unwrap().remove("table");
        args["keys"] = json!(["id"]);
        let all = Form::parse(&args).unwrap().check().unwrap_err().join("\n");
        assert!(all.contains("keys: for table"), "{all}");
    }
}
