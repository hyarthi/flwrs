//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::schedule::{MIN_INTERVAL, Schedule, parse_cron, parse_duration};
use flwrs_plugin_kit::sql::args::{ConnectionArgs, ConnectionForm};
use flwrs_plugin_kit::sql::params;
use flwrs_plugin_kit::state::node::{StateArgs, StateSettings};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;
use std::time::Duration;

/// Events waiting for the hub's answer at most, by default.
pub const MAX_IN_FLIGHT: usize = 256;
/// How often the query runs, by default (trigger interval).
pub const INTERVAL: &str = "10s";

/// flwrs source plugin that turns a SQL query's rows into events
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// File: the SQL query
    #[arg(long)]
    pub query: PathBuf,
    /// interval, cron, once or listen: when the query runs
    #[arg(long)]
    pub trigger: Option<String>,
    /// How often the query runs (interval; listen: as well as on notifications)
    #[arg(long)]
    pub interval: Option<String>,
    /// A cron pattern (cron)
    #[arg(long)]
    pub cron: Option<String>,
    /// The cron pattern's time zone (default: the system's)
    #[arg(long)]
    pub timezone: Option<String>,
    /// JSON file: the channels to LISTEN on (listen)
    #[arg(long)]
    pub channels: Option<PathBuf>,
    /// all, new or changes: which rows become events
    #[arg(long)]
    pub emit: Option<String>,
    /// The column that orders rows (emit new)
    #[arg(long)]
    pub cursor: Option<String>,
    /// JSON file: the cursor's value before the first row (emit new)
    #[arg(long)]
    pub cursor_start: Option<PathBuf>,
    /// JSON file: the columns that identify a row (emit changes)
    #[arg(long)]
    pub key: Option<PathBuf>,
    /// Events waiting for the hub's answer at most
    #[arg(long)]
    pub max_in_flight: Option<usize>,
    /// JSON file: the rows' fields, if not the columns as they come
    #[arg(long)]
    pub row_schema: Option<PathBuf>,
    /// JSON file: the events' payload schema (configured)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
    /// JSON file: where the progress is kept ({"backend": "local" |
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
        for (key, value) in [
            ("trigger", &self.trigger),
            ("interval", &self.interval),
            ("cron", &self.cron),
            ("timezone", &self.timezone),
            ("emit", &self.emit),
            ("cursor", &self.cursor),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.max_in_flight {
            out.insert("max_in_flight".into(), json!(n));
        }
        match flwrs_plugin::cli::read_text(&self.query) {
            Ok(text) => {
                out.insert("query".into(), json!(text));
            }
            Err(e) => problems.push(format!("--query: {e}")),
        }
        for (key, path) in [
            ("channels", &self.channels),
            ("cursor_start", &self.cursor_start),
            ("key", &self.key),
            ("row_schema", &self.row_schema),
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

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum TriggerName {
    #[default]
    Interval,
    Cron,
    Once,
    Listen,
}

/// When the query runs.
#[derive(Debug, Clone)]
pub enum Trigger {
    /// On a schedule (an interval or a cron pattern).
    Every(Schedule),
    /// Once (then again only after a restart of the node).
    Once,
    /// On each notification on the channels, at the start, and every
    /// `every` if given.
    Listen {
        channels: Vec<String>,
        every: Option<Duration>,
    },
}

/// Which rows become events.
#[derive(Debug, Clone, PartialEq)]
pub enum Emit {
    /// Every row of every run.
    All,
    /// The rows past the cursor: the query reads `:@cursor`, the last
    /// confirmed row's `column` (`start` before the first).
    New { column: String, start: Json },
    /// Rows whose content changed since they were last sent, by `key`.
    Changes { key: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub query: String,
    pub trigger: Trigger,
    pub emit: Emit,
    pub max_in_flight: usize,
    pub row_schema: Option<SchemaDefinition>,
    /// The configured payload schema, if set.
    pub out_schema: Option<SchemaDefinition>,
    pub state: StateSettings,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Own {
    query: String,
    trigger: Option<TriggerName>,
    interval: Option<String>,
    cron: Option<String>,
    timezone: Option<String>,
    channels: Option<Vec<String>>,
    emit: Option<String>,
    cursor: Option<String>,
    cursor_start: Option<Json>,
    key: Option<Vec<String>>,
    max_in_flight: Option<usize>,
    row_schema: Option<Json>,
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
        if let Err(e) = params::parse(&own.query, self.connection.connection.placeholders()) {
            problems.push(format!("query: {e}"));
        }
        let interval = own.interval.as_deref().map(|text| {
            parse_duration(text)
                .and_then(|d| {
                    if d < MIN_INTERVAL {
                        Err(format!("at least {MIN_INTERVAL:?}"))
                    } else {
                        Ok(d)
                    }
                })
                .map_err(|e| problems.push(format!("interval: {e}")))
                .ok()
        });
        let name = own.trigger.unwrap_or_default();
        let only = |what: &str, set: bool, for_: &str, problems: &mut Vec<String>| {
            if set {
                problems.push(format!("{what}: for {for_}"));
            }
        };
        if name != TriggerName::Cron {
            only("cron", own.cron.is_some(), "trigger cron", &mut problems);
            only(
                "timezone",
                own.timezone.is_some(),
                "trigger cron",
                &mut problems,
            );
        }
        if name != TriggerName::Listen {
            only(
                "channels",
                own.channels.is_some(),
                "trigger listen",
                &mut problems,
            );
        }
        if matches!(name, TriggerName::Cron | TriggerName::Once) {
            only(
                "interval",
                own.interval.is_some(),
                "trigger interval or listen",
                &mut problems,
            );
        }
        let trigger = match name {
            TriggerName::Interval => {
                let period = interval
                    .flatten()
                    .unwrap_or_else(|| parse_duration(INTERVAL).expect("a duration"));
                Some(Trigger::Every(Schedule::Every {
                    period,
                    anchor: jiff::Timestamp::now(),
                }))
            }
            TriggerName::Once => Some(Trigger::Once),
            TriggerName::Cron => {
                let tz = match own.timezone.as_deref() {
                    None => Some(jiff::tz::TimeZone::system()),
                    Some(name) => jiff::tz::TimeZone::get(name)
                        .map_err(|e| problems.push(format!("timezone {name:?}: {e}")))
                        .ok(),
                };
                let cron = match &own.cron {
                    Some(p) => parse_cron(p)
                        .map_err(|e| problems.push(format!("cron: {e}")))
                        .ok(),
                    None => {
                        problems.push("cron: the pattern (trigger cron)".into());
                        None
                    }
                };
                cron.zip(tz).map(|(cron, tz)| {
                    Trigger::Every(Schedule::Cron {
                        cron: Box::new(cron),
                        tz,
                    })
                })
            }
            TriggerName::Listen => {
                if !matches!(
                    self.connection.connection,
                    flwrs_plugin_kit::sql::ConnectionConfig::Postgres(_)
                ) {
                    problems.push(format!(
                        "trigger listen: {} has no notifications (PostgreSQL's LISTEN): use interval or cron",
                        self.connection.connection.type_name()
                    ));
                }
                if let flwrs_plugin_kit::sql::ConnectionConfig::Postgres(pg) =
                    &self.connection.connection
                    && pg.direct().is_none()
                {
                    problems.push(flwrs_plugin_kit::sql::needs_direct("trigger listen"));
                }
                let channels = own.channels.clone().unwrap_or_default();
                if channels.is_empty() {
                    problems.push("channels: at least one (trigger listen)".into());
                }
                for c in &channels {
                    if c.is_empty() || c.len() > 63 {
                        problems.push(format!("channels: {c:?}: 1 to 63 bytes"));
                    }
                }
                Some(Trigger::Listen {
                    channels,
                    every: interval.flatten(),
                })
            }
        };
        let uses_cursor = params::parse(&own.query, self.connection.connection.placeholders())
            .map(|s| {
                s.params
                    .contains(&flwrs_plugin_kit::sql::params::ParamRef::Cursor)
            })
            .unwrap_or(false);
        let emit = match own.emit.as_deref().unwrap_or("all") {
            "all" => {
                only("cursor", own.cursor.is_some(), "emit new", &mut problems);
                only("key", own.key.is_some(), "emit changes", &mut problems);
                Emit::All
            }
            "new" => {
                only("key", own.key.is_some(), "emit changes", &mut problems);
                if !uses_cursor {
                    problems.push(
                        "query: emit new reads the rows past :@cursor (e.g. WHERE id > :@cursor ORDER BY id)".into(),
                    );
                }
                match own.cursor.clone() {
                    Some(column) if !column.is_empty() => Emit::New {
                        column,
                        start: own.cursor_start.clone().unwrap_or(Json::Null),
                    },
                    _ => {
                        problems.push("cursor: the column that orders the rows (emit new)".into());
                        Emit::All
                    }
                }
            }
            "changes" => {
                only("cursor", own.cursor.is_some(), "emit new", &mut problems);
                let key = own.key.clone().unwrap_or_default();
                if key.is_empty() {
                    problems.push("key: the columns that identify a row (emit changes)".into());
                }
                Emit::Changes { key }
            }
            other => {
                problems.push(format!("emit: {other:?}: all, new or changes"));
                Emit::All
            }
        };
        if own.cursor_start.is_some() && !matches!(emit, Emit::New { .. }) {
            problems.push("cursor_start: for emit new".into());
        }
        if uses_cursor && !matches!(emit, Emit::New { .. }) {
            problems.push("query: :@cursor is for emit new".into());
        }
        let max_in_flight = own.max_in_flight.unwrap_or(MAX_IN_FLIGHT);
        if !(1..=65_536).contains(&max_in_flight) {
            problems.push("max_in_flight: 1 to 65536".into());
        }
        let mut schema = |name: &str, json: &Json| match rules::parse_json(&json.to_string()) {
            Ok(s) => {
                let errors = rules::check_well_formed(&s);
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                Some(s)
            }
            Err(e) => {
                problems.push(format!("{name}: {e}"));
                None
            }
        };
        let row_schema = own
            .row_schema
            .as_ref()
            .and_then(|j| schema("row_schema", j));
        let out_schema = own
            .out_schema
            .as_ref()
            .and_then(|j| schema("out_schema", j));
        problems.extend(own.state.check());
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            connection: self.connection,
            query: own.query,
            trigger: trigger.expect("checked"),
            emit,
            max_in_flight,
            row_schema,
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
            "query": "SELECT id, v FROM t",
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert!(
            matches!(s.trigger, Trigger::Every(Schedule::Every { period, .. }) if period == Duration::from_secs(10))
        );
        assert_eq!(s.emit, Emit::All);
        assert_eq!(s.max_in_flight, MAX_IN_FLIGHT);
    }

    #[test]
    fn modes() {
        let mut a = base();
        a["query"] = json!("SELECT id FROM t WHERE id > :@cursor ORDER BY id");
        a["emit"] = json!("new");
        a["cursor"] = json!("id");
        a["cursor_start"] = json!(0);
        a["trigger"] = json!("listen");
        a["channels"] = json!(["t_changed"]);
        let s = Form::parse(&a).unwrap().check().unwrap();
        assert_eq!(
            s.emit,
            Emit::New {
                column: "id".into(),
                start: json!(0)
            }
        );
        assert!(matches!(s.trigger, Trigger::Listen { every: None, .. }));
        a["connection"]["pooler"] = json!(true);
        let problems = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        assert!(problems.contains("direct_url"), "{problems}");
        a["connection"]["direct_url"] = json!("postgres://flwrs@db/app");
        Form::parse(&a).unwrap().check().unwrap();
    }

    #[test]
    fn every_problem() {
        let mut a = base();
        a["emit"] = json!("new");
        a["trigger"] = json!("cron");
        a["interval"] = json!("1s");
        a["channels"] = json!(["x"]);
        a["key"] = json!(["id"]);
        let all = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "query: emit new reads",
            "cursor: the column",
            "cron: the pattern",
            "channels: for trigger listen",
            "interval: for trigger",
            "key: for emit changes",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
        let mut a = base();
        a["query"] = json!("SELECT :@cursor");
        a["emit"] = json!("changes");
        let all = Form::parse(&a).unwrap().check().unwrap_err().join("\n");
        for needle in ["key: the columns", ":@cursor is for emit new"] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }
}
