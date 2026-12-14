//! Each event through the statement: its parameters bound from the event,
//! the rows shaped into the outputs as `result` says. The statement is
//! described once (when the first event needs it, and again after the
//! database went away), and its rows must still give the configured out
//! schema.

use crate::configure::schemas;
use crate::settings::{OnEmpty, OnError, ResultMode, Settings};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::EventMetadata;
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::bind;
use flwrs_plugin_kit::sql::columns::Column;
use flwrs_plugin_kit::sql::columns::Rows;
use flwrs_plugin_kit::sql::db::Database;
use flwrs_plugin_kit::sql::params::ParamRef;
use flwrs_types::value::{Value, coerce_payload};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What became of an event.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Out(Vec<PluginPayload>),
    Dropped(String),
    Refused { message: String, retry: bool },
}

/// The described statement.
struct Plan {
    sql: String,
    refs: Vec<ParamRef>,
    columns: Arc<Vec<Column>>,
    rows: Option<Rows>,
}

pub struct Engine {
    db: Database,
    settings: Settings,
    output: SchemaDefinition,
    plan: Option<Plan>,
    last_warn: Option<Instant>,
    dropped: u64,
}

impl Engine {
    pub fn new(db: Database, settings: Settings, output: SchemaDefinition) -> Engine {
        Engine {
            db,
            settings,
            output,
            plan: None,
            last_warn: None,
            dropped: 0,
        }
    }

    pub fn describe(&self) -> &str {
        self.db.describe()
    }

    /// The statement described (once), checked against the configured out
    /// schema.
    async fn plan(&mut self) -> Result<&Plan, SqlError> {
        if self.plan.is_none() {
            let described =
                self.db
                    .describe_sql(&self.settings.query)
                    .await
                    .map_err(|e| match e {
                        Ok(p) => SqlError::permanent(format!("query: {}", p.join("; "))),
                        Err(e) => e,
                    })?;
            let (_, out, _) = schemas(&self.settings, &described)
                .map_err(|p| SqlError::permanent(p.join("; ")))?;
            let diff = flwrs_plugin::schema::rules::diff(&out, &self.output);
            if !diff.is_empty() {
                return Err(SqlError::permanent(format!(
                    "the query's rows changed since the node was configured ({}): configure it again",
                    diff.join("; ")
                )));
            }
            let rows = (self.settings.result != ResultMode::Count)
                .then(|| described.rows(self.settings.row_schema.as_ref()))
                .transpose()
                .map_err(|p| SqlError::permanent(p.join("; ")))?
                .map(|(rows, _)| rows);
            self.plan = Some(Plan {
                refs: described.refs(),
                columns: Arc::new(described.columns.clone()),
                sql: described.sql,
                rows,
            });
        }
        Ok(self.plan.as_ref().expect("set"))
    }

    pub async fn process(&mut self, payload: Value, meta: Option<&EventMetadata>) -> Outcome {
        match self.run(&payload, meta).await {
            Ok(Some(outputs)) => {
                match outputs
                    .into_iter()
                    .map(|v| coerce_payload(v, &self.output).and_then(Value::into_payload))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(p) => Outcome::Out(p),
                    Err(e) => self.failed(payload, SqlError::permanent(e)),
                }
            }
            Ok(None) => Outcome::Dropped("no row".into()),
            Err(e) => {
                if e.retryable {
                    // A connection that broke may have gone with the
                    // statement's server-side state: described anew.
                    self.plan = None;
                }
                self.failed(payload, e)
            }
        }
    }

    /// The outputs, or None (dropped: no row).
    async fn run(
        &mut self,
        payload: &Value,
        meta: Option<&EventMetadata>,
    ) -> Result<Option<Vec<Value>>, SqlError> {
        let settings = self.settings.clone();
        let plan = self.plan().await?;
        let params =
            bind::values(&plan.refs, payload, meta, &Value::Null).map_err(SqlError::permanent)?;
        let sql = plan.sql.clone();
        let columns = plan.columns.clone();
        let rows_plan = plan.rows.clone();
        let fields = |v: &Value| match v {
            Value::Object(f) => f.clone(),
            _ => vec![],
        };
        let with = |name: &str, value: Value| {
            let mut out = fields(payload);
            match out.iter_mut().find(|(k, _)| k == name) {
                Some(slot) => slot.1 = value,
                None => out.push((name.to_string(), value)),
            }
            Value::Object(out)
        };
        if settings.result == ResultMode::Count {
            let n = self.db.execute(&sql, params).await?;
            let name = settings.output.as_deref().expect("checked");
            return Ok(Some(vec![with(name, Value::I64(n as i64))]));
        }
        let rows_plan = rows_plan.expect("rows");
        let rows = self.db.query(&sql, &columns, params).await?;
        if matches!(settings.result, ResultMode::All | ResultMode::Each)
            && rows.len() > settings.max_rows
        {
            return Err(SqlError::permanent(format!(
                "the query returned {} rows: more than max_rows ({})",
                rows.len(),
                settings.max_rows
            )));
        }
        let mut shaped = rows
            .into_iter()
            .map(|r| rows_plan.row(r).map_err(SqlError::permanent))
            .collect::<Result<Vec<_>, _>>()?;
        let one = |row: Vec<(String, Value)>| match settings.output.as_deref() {
            Some(name) => with(name, Value::Object(row)),
            None => {
                let mut out = fields(payload);
                for (k, v) in row {
                    match out.iter_mut().find(|(key, _)| *key == k) {
                        Some(slot) => slot.1 = v,
                        None => out.push((k, v)),
                    }
                }
                Value::Object(out)
            }
        };
        let empty_row = || {
            rows_plan
                .fields
                .iter()
                .map(|f| (f.key.clone(), Value::Null))
                .collect::<Vec<_>>()
        };
        if shaped.is_empty() && settings.result != ResultMode::All {
            return match settings.on_empty {
                OnEmpty::Drop => Ok(None),
                OnEmpty::Nack => Err(SqlError::permanent("the query returned no row")),
                OnEmpty::Emit => Ok(Some(vec![match settings.output.as_deref() {
                    Some(name) => with(name, Value::Null),
                    None => one(empty_row()),
                }])),
            };
        }
        Ok(Some(match settings.result {
            ResultMode::First => vec![one(shaped.swap_remove(0))],
            ResultMode::Each => shaped.into_iter().map(one).collect(),
            ResultMode::All => {
                let name = settings.output.as_deref().expect("checked");
                vec![with(
                    name,
                    Value::Array(shaped.into_iter().map(Value::Object).collect()),
                )]
            }
            ResultMode::Count => unreachable!(),
        }))
    }

    fn failed(&mut self, payload: Value, e: SqlError) -> Outcome {
        if e.retryable {
            return Outcome::Refused {
                message: e.message,
                retry: true,
            };
        }
        match self.settings.on_error {
            OnError::Nack => Outcome::Refused {
                message: e.message,
                retry: false,
            },
            OnError::Drop => {
                self.dropped += 1;
                let now = Instant::now();
                if self
                    .last_warn
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60))
                {
                    log::warn!(
                        "Dropped an event the database refused ({} so far): {}",
                        self.dropped,
                        e.message
                    );
                    self.last_warn = Some(now);
                }
                Outcome::Dropped(e.message)
            }
            OnError::Emit => {
                let mut fields = match payload {
                    Value::Object(f) => f,
                    _ => vec![],
                };
                fields.push((self.settings.error_field.clone(), Value::String(e.message)));
                match coerce_payload(Value::Object(fields), &self.output)
                    .and_then(Value::into_payload)
                {
                    Ok(p) => Outcome::Out(vec![p]),
                    Err(e) => Outcome::Refused {
                        message: e,
                        retry: false,
                    },
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
