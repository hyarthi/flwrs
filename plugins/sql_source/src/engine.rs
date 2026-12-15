//! The query's runs: when the trigger says, the query runs (`:@cursor`
//! bound to the last confirmed row's cursor with emit new), and its rows are
//! sent as events, up to `max_in_flight` waiting for the hub's answer. What
//! the hub confirmed is noted in the state file (every second, and at the
//! end of a run), so a restart goes on after it: each row is sent at least
//! once. Emit new runs again at once after a run that sent rows (a query
//! with a LIMIT catches up in pages).

use crate::settings::{Emit, Settings, Trigger};
use crate::state::State;
use flwrs_plugin::plugin::core::Unconfirmed;
use flwrs_plugin::plugin::error::SourceError;
use flwrs_plugin::schema::payload::{FieldDefinition, PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::sql::Described;
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::bind;
use flwrs_plugin_kit::sql::columns::Column;
use flwrs_plugin_kit::sql::columns::Rows;
use flwrs_plugin_kit::sql::db::Database;
use flwrs_plugin_kit::sql::params::ParamRef;
use flwrs_types::value::{Value, coerce_payload};
use serde_json::Value as Json;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often confirmed progress is noted during a run.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(1);
/// Notifications that come this close together run the query once.
const SETTLE: Duration = Duration::from_millis(50);

/// The hub's answer to an event.
pub type Ticket = Pin<Box<dyn Future<Output = Result<(), Unconfirmed>> + Send>>;

/// Where events go (the hub, through the SDK's `LocalSink`; tests: a list).
pub trait Output: Sync {
    /// Sends the event (waiting for credit); the ticket resolves with the
    /// hub's answer.
    fn send(
        &self,
        payload: PluginPayload,
    ) -> impl Future<Output = Result<Ticket, SourceError>> + Send;
}

/// The query as described: its parameters, its rows, where the cursor and
/// the key are among the columns.
pub struct Plan {
    pub sql: String,
    pub refs: Vec<ParamRef>,
    pub rows: Rows,
    /// The returned columns, as described.
    pub columns: Arc<Vec<Column>>,
    pub cursor: Option<(usize, FieldDefinition)>,
    pub key: Vec<usize>,
}

impl Plan {
    /// The plan for the query as the database described it, with
    /// warnings; problems if the settings don't fit it.
    pub fn new(
        settings: &Settings,
        described: Described,
    ) -> Result<(Plan, Vec<String>), Vec<String>> {
        let mut problems = vec![];
        for r in described.refs() {
            if !matches!(r, ParamRef::Cursor) {
                problems.push(format!(
                    "query: :{}: a source's query has no event to read (only :@cursor, for emit new)",
                    r.name()
                ));
            }
        }
        let index = |name: &str, what: &str, problems: &mut Vec<String>| {
            let i = described.columns.iter().position(|c| c.name == name);
            if i.is_none() {
                problems.push(format!("{what}: the query returns no column {name:?}"));
            }
            i
        };
        let cursor = match &settings.emit {
            Emit::New { column, .. } => index(column, "cursor", &mut problems)
                .map(|i| (i, described.columns[i].field.clone())),
            _ => None,
        };
        let key = match &settings.emit {
            Emit::Changes { key } => key
                .iter()
                .filter_map(|k| index(k, "key", &mut problems))
                .collect(),
            _ => vec![],
        };
        let mut warnings = vec![];
        if matches!(settings.emit, Emit::New { .. })
            && !settings.query.to_ascii_lowercase().contains("order by")
        {
            warnings.push(
                "query: emit new needs the rows in the cursor's order (ORDER BY the cursor column)"
                    .into(),
            );
        }
        let rows = match described.rows(settings.row_schema.as_ref()) {
            Ok((rows, w)) => {
                warnings.extend(w);
                Some(rows)
            }
            Err(p) => {
                problems.extend(p);
                None
            }
        };
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok((
            Plan {
                refs: described.refs(),
                columns: Arc::new(described.columns),
                sql: described.sql,
                rows: rows.expect("checked"),
                cursor,
                key,
            },
            warnings,
        ))
    }

    pub fn out_schema(&self) -> SchemaDefinition {
        SchemaDefinition {
            fields: self.rows.fields.clone(),
        }
    }
}

/// What a confirmed event moves on.
enum Mark {
    None,
    Cursor(Json),
    Seen(String, Vec<u8>),
}

pub struct Engine {
    db: Database,
    settings: Settings,
    out: SchemaDefinition,
    state: State,
    plan: tokio::sync::Mutex<Option<Arc<Plan>>>,
    once_done: AtomicBool,
}

fn sql_error(e: SqlError) -> SourceError {
    SourceError::new(e.message)
}

impl Engine {
    pub fn new(db: Database, settings: Settings, out: SchemaDefinition, state: State) -> Engine {
        Engine {
            db,
            settings,
            out,
            state,
            plan: tokio::sync::Mutex::new(None),
            once_done: AtomicBool::new(false),
        }
    }

    pub fn describe(&self) -> &str {
        self.db.describe()
    }

    pub fn out_schema(&self) -> &SchemaDefinition {
        &self.out
    }

    /// The query described (once, and again after an error), checked
    /// against the configured out schema.
    async fn plan(&self) -> Result<Arc<Plan>, SourceError> {
        let mut slot = self.plan.lock().await;
        if let Some(plan) = &*slot {
            return Ok(plan.clone());
        }
        let described = self
            .db
            .describe_sql(&self.settings.query)
            .await
            .map_err(|e| match e {
                Ok(p) => SourceError::new(format!("query: {}", p.join("; "))),
                Err(e) => sql_error(e),
            })?;
        let (plan, _) =
            Plan::new(&self.settings, described).map_err(|p| SourceError::new(p.join("; ")))?;
        let diff = flwrs_plugin::schema::rules::diff(&plan.out_schema(), &self.out);
        if !diff.is_empty() {
            return Err(SourceError::new(format!(
                "the query's rows changed since the node was configured ({}): configure it again",
                diff.join("; ")
            )));
        }
        let plan = Arc::new(plan);
        *slot = Some(plan.clone());
        Ok(plan)
    }

    pub async fn run(&self, out: &impl Output) -> Result<(), SourceError> {
        match &self.settings.trigger {
            Trigger::Once => {
                if !self.once_done.load(Ordering::Relaxed) {
                    self.catch_up(out).await?;
                    self.once_done.store(true, Ordering::Relaxed);
                    log::info!("the run is done (trigger once)");
                }
                std::future::pending().await
            }
            Trigger::Every(schedule) => {
                let mut first =
                    matches!(schedule, flwrs_plugin_kit::schedule::Schedule::Every { .. });
                loop {
                    if !first {
                        let Some(next) = schedule.next(jiff::Timestamp::now(), false) else {
                            log::info!("the schedule has no more runs");
                            return std::future::pending().await;
                        };
                        wait_until(next).await;
                    }
                    first = false;
                    self.catch_up(out).await?;
                }
            }
            Trigger::Listen { channels, every } => {
                let mut listener = self.db.listen(channels).await.map_err(sql_error)?;
                // What was notified while nobody listened.
                self.catch_up(out).await?;
                loop {
                    let wait = every.unwrap_or(Duration::MAX);
                    tokio::select! {
                        n = listener.next() => {
                            n.map_err(sql_error)?;
                            // A burst of notifications: one run.
                            while let Ok(n) = tokio::time::timeout(SETTLE, listener.next()).await {
                                n.map_err(sql_error)?;
                            }
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                    self.catch_up(out).await?;
                }
            }
        }
    }

    /// Runs the query; emit new runs it again while it sends rows.
    pub async fn catch_up(&self, out: &impl Output) -> Result<(), SourceError> {
        loop {
            let sent = self.pass(out).await?;
            if sent == 0 || !matches!(self.settings.emit, Emit::New { .. }) {
                return Ok(());
            }
        }
    }

    /// One run of the query; answers how many events it sent.
    pub async fn pass(&self, out: &impl Output) -> Result<usize, SourceError> {
        let result = self.pass_inner(out).await;
        if result.is_err() {
            // Described anew next time (the table may have changed).
            *self.plan.lock().await = None;
        }
        result
    }

    async fn pass_inner(&self, out: &impl Output) -> Result<usize, SourceError> {
        let plan = self.plan().await?;
        let cursor = match (&self.settings.emit, &plan.cursor) {
            (Emit::New { start, .. }, Some((_, def))) => {
                let json = self
                    .state
                    .cursor()
                    .map_err(SourceError::new)?
                    .unwrap_or(start.clone());
                flwrs_types::value::from_json(&json, Some(def))
                    .map_err(|e| SourceError::new(format!("the cursor {json}: {e}")))?
            }
            _ => Value::Null,
        };
        let params =
            bind::values(&plan.refs, &Value::Null, None, &cursor).map_err(SourceError::new)?;
        let rows = self
            .db
            .query(&plan.sql, &plan.columns, params)
            .await
            .map_err(sql_error)?;
        let mut flight = Flight {
            state: &self.state,
            queue: VecDeque::new(),
            cursor: None,
            seen: vec![],
            saved: Instant::now(),
        };
        let mut sent = 0;
        for raw in rows {
            let mark = match &self.settings.emit {
                Emit::All => Mark::None,
                Emit::New { .. } => {
                    let (i, _) = plan.cursor.as_ref().expect("planned");
                    let json = flwrs_types::json::to_json(&raw[*i]).map_err(SourceError::new)?;
                    Mark::Cursor(json)
                }
                Emit::Changes { .. } => {
                    let key: Vec<Json> = plan
                        .key
                        .iter()
                        .map(|i| flwrs_types::json::to_json(&raw[*i]))
                        .collect::<Result<_, _>>()
                        .map_err(SourceError::new)?;
                    let key = Json::Array(key).to_string();
                    let whole = flwrs_types::json::encode(&Value::Array(raw.clone()))
                        .map_err(SourceError::new)?;
                    let hash =
                        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, whole.as_bytes())
                            .as_ref()
                            .to_vec();
                    let known = self.state.hash(&key).map_err(SourceError::new)?;
                    if known.as_deref() == Some(hash.as_slice())
                        || flight.seen.iter().any(|(k, h)| *k == key && *h == hash)
                    {
                        continue;
                    }
                    Mark::Seen(key, hash)
                }
            };
            let row = plan.rows.row(raw).map_err(SourceError::new)?;
            let payload = coerce_payload(Value::Object(row), &self.out)
                .and_then(Value::into_payload)
                .map_err(SourceError::new)?;
            let ticket = out.send(payload).await?;
            sent += 1;
            flight.queue.push_back((ticket, mark));
            while flight.queue.len() > self.settings.max_in_flight {
                flight.settle().await?;
            }
            if flight.saved.elapsed() >= CHECKPOINT_EVERY {
                flight.save()?;
            }
        }
        while !flight.queue.is_empty() {
            flight.settle().await?;
        }
        flight.save()?;
        Ok(sent)
    }
}

/// Events waiting for the hub's answer, and what their confirmations move.
struct Flight<'a> {
    state: &'a State,
    queue: VecDeque<(Ticket, Mark)>,
    cursor: Option<Json>,
    seen: Vec<(String, Vec<u8>)>,
    saved: Instant,
}

impl Flight<'_> {
    async fn settle(&mut self) -> Result<(), SourceError> {
        let Some((ticket, mark)) = self.queue.pop_front() else {
            return Ok(());
        };
        match ticket.await {
            Ok(()) => {}
            Err(Unconfirmed::Refused {
                reason,
                retry: false,
            }) => log::warn!("the hub refused a row's event for good: {reason}"),
            Err(e) => {
                // What's confirmed so far is kept; the rest is sent again.
                let _ = self.save();
                return Err(SourceError::new(format!("an event wasn't confirmed: {e}")));
            }
        }
        match mark {
            Mark::None => {}
            Mark::Cursor(c) => self.cursor = Some(c),
            Mark::Seen(k, h) => self.seen.push((k, h)),
        }
        Ok(())
    }

    fn save(&mut self) -> Result<(), SourceError> {
        self.state
            .save(self.cursor.as_ref(), &self.seen)
            .map_err(|e| SourceError::new(format!("the state file: {e}")))?;
        self.seen.clear();
        self.saved = Instant::now();
        Ok(())
    }
}

async fn wait_until(t: jiff::Timestamp) {
    loop {
        let left = t.as_millisecond() - jiff::Timestamp::now().as_millisecond();
        if left <= 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(left.min(5_000) as u64)).await;
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
