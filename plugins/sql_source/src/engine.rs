//! The query's runs: when the trigger says, the query runs (`:@cursor`
//! bound to the last confirmed row's cursor with emit new), and its rows are
//! sent as events, up to `max_in_flight` waiting for the hub's answer. What
//! the hub confirmed is noted in the state file (every second, and at the
//! end of a run), so a restart goes on after it: each row is sent at least
//! once. Emit new runs again at once after a run that read rows (a query
//! with a LIMIT catches up in pages).
//!
//! On several hosts at once (the server's slot claims carry the node's key),
//! each host emits only the rows whose key falls in its slots, and keeps its
//! progress per slot: a slot's cursor or hashes move with the slot. The
//! query's `:@cursor` is then the lowest of the held slots' cursors, then
//! where the run has read to.

use crate::settings::{Emit, Settings, Trigger};
use crate::state::State;
use flwrs_plugin::plugin::core::Unconfirmed;
use flwrs_plugin::plugin::error::SourceError;
use flwrs_plugin::plugin::slots::{Held, Slots};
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
use std::cmp::Ordering as Order;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// How often confirmed progress is noted during a run.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(1);
/// Notifications that come this close together run the query once.
const SETTLE: Duration = Duration::from_millis(50);

/// The hub's answer to an event.
pub type Ticket = Pin<Box<dyn Future<Output = Result<(), Unconfirmed>> + Send>>;

/// Where events go (the hub, through the SDK's `LocalSink`; tests: a list).
pub trait Output: Sync {
    /// Sends the event (waiting for credit); the ticket resolves with the
    /// hub's answer. `queried`: when the query that found it started and
    /// ended.
    fn send(
        &self,
        payload: PluginPayload,
        queried: (SystemTime, SystemTime),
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

/// What a confirmed event moves on (by slot when filtering, else the
/// node's: `None`).
enum Mark {
    None,
    Cursor(Option<u32>, Json),
    Seen(Option<u32>, String, Vec<u8>),
}

/// How two cursor values compare (`None`: they don't).
fn compare(a: &Value, b: &Value) -> Option<Order> {
    use Value as V;
    let int = |v: &Value| match v {
        V::I32(n) => Some(i128::from(*n)),
        V::I64(n) => Some(i128::from(*n)),
        V::U32(n) => Some(i128::from(*n)),
        V::U64(n) => Some(i128::from(*n)),
        _ => None,
    };
    let float = |v: &Value| match v {
        V::F32(n) => Some(f64::from(*n)),
        V::F64(n) => Some(*n),
        other => int(other).map(|n| n as f64),
    };
    match (a, b) {
        (V::String(a), V::String(b)) => Some(a.cmp(b)),
        (V::Bool(a), V::Bool(b)) => Some(a.cmp(b)),
        (V::Bytes(a), V::Bytes(b)) => Some(a.cmp(b)),
        (V::DateTime(a), V::DateTime(b)) => Some((a.seconds, a.nanos).cmp(&(b.seconds, b.nanos))),
        _ => match (int(a), int(b)) {
            (Some(a), Some(b)) => Some(a.cmp(&b)),
            _ => float(a)?.partial_cmp(&float(b)?),
        },
    }
}

pub struct Engine {
    db: Database,
    settings: Settings,
    out: SchemaDefinition,
    state: State,
    plan: tokio::sync::Mutex<Option<Arc<Plan>>>,
    once_done: AtomicBool,
    /// The node's slots, when its plugin offers `SLOTS`.
    slots: Option<Slots>,
    /// Filtering by slot with emit new: where this catch-up has read to.
    scan: parking_lot::Mutex<Option<Value>>,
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
            slots: None,
            scan: parking_lot::Mutex::new(None),
        }
    }

    /// Splits its rows by slot when the server says so (capability `SLOTS`).
    pub fn with_slots(mut self, slots: Slots) -> Engine {
        self.slots = Some(slots);
        self
    }

    /// What's held now (none: not split), once there's something to go
    /// by: with `SLOTS` on, the claims come right after the handshake.
    async fn held(&self) -> Held {
        let Some(slots) = &self.slots else {
            return Held::default();
        };
        let mut held = slots.held();
        while held.enabled && held.slots == 0 {
            held = slots.changed(&held).await;
        }
        held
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

    /// Runs the query; emit new runs it again while it reads rows.
    pub async fn catch_up(&self, out: &impl Output) -> Result<(), SourceError> {
        *self.scan.lock() = None;
        loop {
            let (_, read) = self.pass_counted(out).await?;
            if read == 0 || !matches!(self.settings.emit, Emit::New { .. }) {
                return Ok(());
            }
        }
    }

    /// One run of the query; answers how many events it sent.
    pub async fn pass(&self, out: &impl Output) -> Result<usize, SourceError> {
        Ok(self.pass_counted(out).await?.0)
    }

    /// One run: the events sent, the rows read.
    async fn pass_counted(&self, out: &impl Output) -> Result<(usize, usize), SourceError> {
        let held = self.held().await;
        let result = self.pass_inner(out, &held).await;
        if result.is_err() {
            // Described anew next time (the table may have changed).
            *self.plan.lock().await = None;
            *self.scan.lock() = None;
        }
        result
    }

    /// A stored cursor as a value of the cursor column's type.
    fn cursor_value(&self, slot: Option<u32>, def: &FieldDefinition) -> Result<Value, SourceError> {
        let Emit::New { start, .. } = &self.settings.emit else {
            return Ok(Value::Null);
        };
        let json = self
            .state
            .cursor(slot)
            .map_err(SourceError::new)?
            .unwrap_or(start.clone());
        flwrs_types::value::from_json(&json, Some(def))
            .map_err(|e| SourceError::new(format!("the cursor {json}: {e}")))
    }

    async fn pass_inner(
        &self,
        out: &impl Output,
        held: &Held,
    ) -> Result<(usize, usize), SourceError> {
        let plan = self.plan().await?;
        let filtering = held.filters();
        // Filtering: each held slot's own cursor, rows at or before it
        // skipped.
        let mut slot_cursors: BTreeMap<u32, Value> = BTreeMap::new();
        let cursor = match (&self.settings.emit, &plan.cursor) {
            (Emit::New { .. }, Some((_, def))) if filtering => {
                for slot in held.iter() {
                    slot_cursors.insert(slot, self.cursor_value(Some(slot), def)?);
                }
                let lowest = slot_cursors
                    .values()
                    .min_by(|a, b| compare(a, b).unwrap_or(Order::Equal))
                    .cloned()
                    .unwrap_or(Value::Null);
                match self.scan.lock().clone() {
                    Some(scan) if compare(&scan, &lowest) == Some(Order::Greater) => scan,
                    _ => lowest,
                }
            }
            (Emit::New { .. }, Some((_, def))) => self.cursor_value(None, def)?,
            _ => Value::Null,
        };
        let params =
            bind::values(&plan.refs, &Value::Null, None, &cursor).map_err(SourceError::new)?;
        let started = SystemTime::now();
        let rows = self
            .db
            .query(&plan.sql, &plan.columns, params)
            .await
            .map_err(sql_error)?;
        let mut flight = Flight {
            state: &self.state,
            slots: self.slots.as_ref(),
            queue: VecDeque::new(),
            cursors: BTreeMap::new(),
            seen: vec![],
            saved: Instant::now(),
        };
        let queried = (started, SystemTime::now());
        let mut sent = 0;
        let read = rows.len();
        for raw in rows {
            let row = plan.rows.row(raw.clone()).map_err(SourceError::new)?;
            let payload = coerce_payload(Value::Object(row), &self.out)
                .and_then(Value::into_payload)
                .map_err(SourceError::new)?;
            let slot = held.slot_for(&payload);
            if filtering && let Some((i, _)) = &plan.cursor {
                *self.scan.lock() = Some(raw[*i].clone());
            }
            if slot.is_some_and(|s| !held.holds(s)) {
                // Another host's.
                continue;
            }
            let mark = match &self.settings.emit {
                Emit::All => Mark::None,
                Emit::New { .. } => {
                    let (i, _) = plan.cursor.as_ref().expect("planned");
                    if let Some(at) = slot.and_then(|s| slot_cursors.get(&s))
                        && compare(&raw[*i], at).is_some_and(|o| o != Order::Greater)
                    {
                        // Already sent from this slot.
                        continue;
                    }
                    let json = flwrs_types::json::to_json(&raw[*i]).map_err(SourceError::new)?;
                    Mark::Cursor(slot, json)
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
                    let known = self.state.hash(slot, &key).map_err(SourceError::new)?;
                    if known.as_deref() == Some(hash.as_slice())
                        || flight.seen.iter().any(|(_, k, h)| *k == key && *h == hash)
                    {
                        continue;
                    }
                    Mark::Seen(slot, key, hash)
                }
            };
            let ticket = out.send(payload, queried).await?;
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
        Ok((sent, read))
    }
}

/// Events waiting for the hub's answer, and what their confirmations move.
struct Flight<'a> {
    state: &'a State,
    slots: Option<&'a Slots>,
    queue: VecDeque<(Ticket, Mark)>,
    cursors: BTreeMap<Option<u32>, Json>,
    seen: Vec<(Option<u32>, String, Vec<u8>)>,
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
            Mark::Cursor(slot, c) => {
                self.cursors.insert(slot, c);
            }
            Mark::Seen(slot, k, h) => self.seen.push((slot, k, h)),
        }
        Ok(())
    }

    fn save(&mut self) -> Result<(), SourceError> {
        // A slot handed over meanwhile is no longer this host's to write.
        if let Some(slots) = self.slots {
            let held = slots.held();
            self.cursors
                .retain(|slot, _| slot.is_none_or(|s| held.holds(s)));
            self.seen
                .retain(|(slot, _, _)| slot.is_none_or(|s| held.holds(s)));
        }
        self.state
            .save(&self.cursors, &self.seen)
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
