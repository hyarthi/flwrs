//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::sql::args::{ConnectionArgs, ConnectionForm};
use flwrs_plugin_kit::sql::params;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;

/// Rows per event at most, by default (result all / each).
pub const MAX_ROWS: usize = 1000;

/// flwrs transform plugin that runs a SQL statement per event
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// File: the SQL statement, with :name parameters
    #[arg(long)]
    pub query: PathBuf,
    /// first, all, each or count: what the event gets from the statement
    #[arg(long)]
    pub result: Option<String>,
    /// The top-level field the result goes to (first / each: else the
    /// columns are added to the event)
    #[arg(long)]
    pub output: Option<String>,
    /// emit, drop or nack: an event whose statement returns no row
    #[arg(long)]
    pub on_empty: Option<String>,
    /// Rows per event at most (all / each)
    #[arg(long)]
    pub max_rows: Option<usize>,
    /// nack, drop or emit: an event the database refuses
    #[arg(long)]
    pub on_error: Option<String>,
    /// The field emit writes the error to
    #[arg(long)]
    pub error_field: Option<String>,
    /// JSON file: the events' payload schema ({"fields": […]})
    #[arg(long)]
    pub in_schema: PathBuf,
    /// JSON file: the rows' fields, if not the columns as they come
    #[arg(long)]
    pub row_schema: Option<PathBuf>,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out, &mut problems);
        for (key, value) in [
            ("result", &self.result),
            ("output", &self.output),
            ("on_empty", &self.on_empty),
            ("on_error", &self.on_error),
            ("error_field", &self.error_field),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.max_rows {
            out.insert("max_rows".into(), json!(n));
        }
        match flwrs_plugin::cli::read_text(&self.query) {
            Ok(text) => {
                out.insert("query".into(), json!(text));
            }
            Err(e) => problems.push(format!("--query: {e}")),
        }
        for (key, path) in [
            ("in_schema", Some(&self.in_schema)),
            ("row_schema", self.row_schema.as_ref()),
            ("schemas", self.schemas.as_ref()),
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

/// What the event gets from the statement.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResultMode {
    /// The first row (the rest ignored): its columns added to the event,
    /// or an OBJECT in `output`.
    #[default]
    First,
    /// Every row, an ARRAY of OBJECTs in `output`.
    All,
    /// An event per row, each as `first` makes it.
    Each,
    /// The number of rows the statement changed (I64) in `output`.
    Count,
}

/// What an event whose statement returns no row does.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnEmpty {
    /// Sent on, its row's fields null.
    #[default]
    Emit,
    /// Left out.
    Drop,
    /// Refused for good.
    Nack,
}

/// What an event the database refuses does (a database that can't be
/// reached is always retried).
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// Refused for good: the error catch reports it.
    #[default]
    Nack,
    /// Left out, with a WARN (rate-limited).
    Drop,
    /// Sent on with `error_field` set (route it with an edge's `when`).
    Emit,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub query: String,
    pub result: ResultMode,
    pub output: Option<String>,
    pub on_empty: OnEmpty,
    pub max_rows: usize,
    pub on_error: OnError,
    pub error_field: String,
    pub in_schema: SchemaDefinition,
    pub row_schema: Option<SchemaDefinition>,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

/// The launch args as JSON, without the connection's (see
/// [`ConnectionForm::take`]).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Own {
    query: String,
    result: Option<ResultMode>,
    output: Option<String>,
    on_empty: Option<OnEmpty>,
    max_rows: Option<usize>,
    on_error: Option<OnError>,
    error_field: Option<String>,
    in_schema: Json,
    row_schema: Option<Json>,
    schemas: Option<Json>,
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
        if let Err(e) = params::parse(&own.query, self.connection.connection.placeholders()) {
            problems.push(format!("query: {e}"));
        }
        let result = own.result.unwrap_or_default();
        let field_name = |name: &str| !name.is_empty() && !name.contains('.');
        if let Some(output) = &own.output
            && !field_name(output)
        {
            problems.push("output: a top-level field's name".into());
        }
        if matches!(result, ResultMode::All | ResultMode::Count) && own.output.is_none() {
            problems.push(format!(
                "output: where the result goes (result {})",
                if result == ResultMode::All {
                    "all"
                } else {
                    "count"
                }
            ));
        }
        if own.on_empty.is_some() && matches!(result, ResultMode::All | ResultMode::Count) {
            problems.push("on_empty: for result first or each".into());
        }
        if own.max_rows.is_some() && matches!(result, ResultMode::First | ResultMode::Count) {
            problems.push("max_rows: for result all or each".into());
        }
        let max_rows = own.max_rows.unwrap_or(MAX_ROWS);
        if max_rows == 0 {
            problems.push("max_rows: at least 1".into());
        }
        if own.row_schema.is_some() && result == ResultMode::Count {
            problems.push("row_schema: result count has no rows".into());
        }
        let error_field = own.error_field.unwrap_or_else(|| "sql_error".into());
        if !field_name(&error_field) {
            problems.push("error_field: a top-level field's name".into());
        }
        let in_schema = schema_of("in_schema", &own.in_schema, &mut problems);
        let row_schema = own
            .row_schema
            .as_ref()
            .and_then(|j| schema_of("row_schema", j, &mut problems));
        let schemas = own.schemas.as_ref().and_then(|j| {
            let input = schema_of(
                "schemas.in",
                j.get("in").unwrap_or(&Json::Null),
                &mut problems,
            );
            let output = schema_of(
                "schemas.out",
                j.get("out").unwrap_or(&Json::Null),
                &mut problems,
            );
            input.zip(output)
        });
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            connection: self.connection,
            query: own.query,
            result,
            output: own.output,
            on_empty: own.on_empty.unwrap_or_default(),
            max_rows,
            on_error: own.on_error.unwrap_or_default(),
            error_field,
            in_schema: in_schema.expect("checked"),
            row_schema,
            schemas,
        })
    }
}

pub fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                Some(schema)
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Json {
        json!({
            "connection": {"type": "postgres", "url": "postgres://flwrs@db/app"},
            "query": "SELECT name FROM devices WHERE id = :device",
            "in_schema": {"fields": [{"key": "device", "type": "STRING"}]}
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert_eq!(s.result, ResultMode::First);
        assert_eq!(s.on_empty, OnEmpty::Emit);
        assert_eq!(s.on_error, OnError::Nack);
        assert_eq!(s.max_rows, MAX_ROWS);
        assert_eq!(s.error_field, "sql_error");
    }

    #[test]
    fn every_problem() {
        let mut args = base();
        args["connection"] = json!({"type": "postgres", "url": "", "max_connections": 0});
        args["query"] = json!("SELECT $1");
        args["result"] = json!("all");
        args["on_empty"] = json!("drop");
        args["error_field"] = json!("a.b");
        args["tls_cert"] = json!("c.pem");
        let all = Form::parse(&args)
            .and_then(Form::check)
            .unwrap_err()
            .join("\n");
        for needle in [
            "connection.url",
            "connection.max_connections",
            "tls_cert and tls_key",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
        args["connection"] = base()["connection"].clone();
        args.as_object_mut().unwrap().remove("tls_cert");
        let all = Form::parse(&args).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "query: line 1: positional",
            "output: where",
            "on_empty: for",
            "error_field",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }
}
