//! The batcher: events wait (up to `batch_wait_ms`, `batch_size` of them)
//! and are written in one transaction, each acknowledged once it commits.
//! When the database refuses one, the batch is undone and its events are
//! written one by one, so only the refused one fails.

use crate::settings::{OnError, Settings};
use flwrs_plugin::plugin::trace::{self, Span, SpanKind, TraceContext};
use flwrs_plugin::schema::protocol::EventMetadata;
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::bind;
use flwrs_plugin_kit::sql::db::Database;
use flwrs_plugin_kit::sql::params::ParamRef;
use flwrs_types::value::Value;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// An event to write, and where its outcome goes.
pub struct Job {
    pub payload: Value,
    pub meta: Option<EventMetadata>,
    /// The span its event is handled in, if its trace is recorded.
    pub trace: Option<TraceContext>,
    pub done: oneshot::Sender<Result<(), SqlError>>,
}

/// The statement as described, once.
struct Plan {
    sql: String,
    refs: Vec<ParamRef>,
}

pub struct Engine {
    db: Database,
    sql: String,
    batch_size: usize,
    batch_wait: Duration,
    on_error: OnError,
    plan: Option<Plan>,
    last_warn: Option<Instant>,
    dropped: u64,
}

impl Engine {
    /// `sql`: the configured statement.
    pub fn new(db: Database, settings: &Settings, sql: String) -> Engine {
        Engine {
            db,
            sql,
            batch_size: settings.batch_size,
            batch_wait: Duration::from_millis(settings.batch_wait_ms),
            on_error: settings.on_error,
            plan: None,
            last_warn: None,
            dropped: 0,
        }
    }

    pub fn describe(&self) -> &str {
        self.db.describe()
    }

    /// Runs the batcher until every sender is gone.
    pub async fn run(mut self, mut jobs: mpsc::Receiver<Job>) {
        while let Some(first) = jobs.recv().await {
            let mut batch = vec![first];
            let deadline = tokio::time::Instant::now() + self.batch_wait;
            while batch.len() < self.batch_size {
                match tokio::time::timeout_at(deadline, jobs.recv()).await {
                    Ok(Some(job)) => batch.push(job),
                    _ => break,
                }
            }
            self.write(batch).await;
        }
    }

    async fn plan(&mut self) -> Result<&Plan, SqlError> {
        if self.plan.is_none() {
            let described = self.db.describe_sql(&self.sql).await.map_err(|e| match e {
                Ok(p) => SqlError::permanent(format!(
                    "the statement: {} (configure the node again?)",
                    p.join("; ")
                )),
                Err(e) => e,
            })?;
            self.plan = Some(Plan {
                refs: described.refs(),
                sql: described.sql,
            });
        }
        Ok(self.plan.as_ref().expect("set"))
    }

    /// Writes a batch and answers each of its jobs.
    pub async fn write(&mut self, batch: Vec<Job>) {
        let outcome = self.transaction(&batch).await;
        let results: Vec<Result<(), SqlError>> = match outcome {
            Ok(()) => batch.iter().map(|_| Ok(())).collect(),
            Err(e) if e.retryable || batch.len() == 1 => {
                if e.retryable {
                    self.plan = None;
                }
                batch.iter().map(|_| Err(e.clone())).collect()
            }
            // One of them was refused: each on its own.
            Err(_) => {
                let mut results = vec![];
                for job in &batch {
                    results.push(self.transaction(std::slice::from_ref(job)).await);
                }
                results
            }
        };
        for (job, result) in batch.into_iter().zip(results) {
            let result = match result {
                Err(e) if !e.retryable && self.on_error == OnError::Drop => {
                    self.warn_dropped(&e);
                    Ok(())
                }
                other => other,
            };
            let _ = job.done.send(result);
        }
    }

    async fn transaction(&mut self, jobs: &[Job]) -> Result<(), SqlError> {
        let plan = self.plan().await?;
        let (sql, refs) = (plan.sql.clone(), plan.refs.clone());
        let batch = jobs
            .iter()
            .map(|job| bind::values(&refs, &job.payload, job.meta.as_ref(), &Value::Null))
            .collect::<Result<Vec<_>, _>>()
            .map_err(SqlError::permanent)?;
        // The transaction is every event's: a span in each one's trace.
        let mut spans: Vec<Span> = jobs
            .iter()
            .filter(|job| job.trace.is_some())
            .map(|job| {
                trace::start_in(job.trace.as_ref(), SpanKind::Client, "write batch")
                    .with("db.system.name", self.db.system())
                    .with("db.operation.batch.size", jobs.len())
            })
            .collect();
        let result = self.db.execute_all(&sql, batch).await;
        if let Err(e) = &result {
            spans.iter_mut().for_each(|s| s.fail(e));
        }
        result
    }

    fn warn_dropped(&mut self, e: &SqlError) {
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
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
