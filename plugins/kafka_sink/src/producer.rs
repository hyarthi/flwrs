//! Writing records: one producer (made on first use, again after it broke),
//! each record acknowledged once the brokers have it; or, with
//! transactions, records gathered into transactions by one task, each
//! acknowledged once its transaction committed.

use crate::settings::{Acks, Compression, Settings, Transactions};
use flwrs_plugin_kit::kafka::krafka::producer::{
    Acks as KAcks, DeliveryHandle, Producer, TransactionalProducer,
};
use flwrs_plugin_kit::kafka::krafka::{self, Kafka, KrafkaError};
use flwrs_plugin_kit::kafka::retryable;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};

/// Why a record wasn't written.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
}

impl From<KrafkaError> for Failure {
    fn from(e: KrafkaError) -> Failure {
        Failure {
            retry: retryable(&e),
            message: e.to_string(),
        }
    }
}

fn configured(kafka: &Kafka, settings: &Settings) -> krafka::producer::ProducerBuilder {
    let mut builder = kafka
        .producer()
        .acks(match settings.acks {
            Acks::All => KAcks::All,
            Acks::Leader => KAcks::Leader,
            Acks::None => KAcks::None,
        })
        .idempotent(settings.idempotent)
        .compression(match settings.compression {
            Compression::None => krafka::Compression::None,
            Compression::Gzip => krafka::Compression::Gzip,
            Compression::Snappy => krafka::Compression::Snappy,
            Compression::Lz4 => krafka::Compression::Lz4,
            Compression::Zstd => krafka::Compression::Zstd,
        });
    if let Some(l) = settings.linger {
        builder = builder.linger(l);
    }
    if let Some(b) = settings.batch_bytes {
        builder = builder.batch_size(b);
    }
    if let Some(t) = settings.delivery_timeout {
        builder = builder.delivery_timeout(t);
    }
    builder
}

/// Where records go.
pub enum Writer {
    Plain(Plain),
    Transactional(mpsc::Sender<Job>),
}

impl Writer {
    /// `transactional_id`: the node's, for transactions.
    pub fn new(settings: Arc<Settings>, node: String, transactional_id: String) -> Writer {
        match settings.transactions {
            None => Writer::Plain(Plain {
                settings,
                node,
                producer: Mutex::new(None),
            }),
            Some(t) => {
                let (jobs, receiver) = mpsc::channel(t.events * 2);
                tokio::spawn(transactions(settings, node, transactional_id, t, receiver));
                Writer::Transactional(jobs)
            }
        }
    }

    /// Writes a record: done once the brokers have it (or its transaction
    /// committed).
    pub async fn write(&self, record: krafka::Record) -> Result<(), Failure> {
        match self {
            Writer::Plain(p) => p.write(record).await,
            Writer::Transactional(jobs) => {
                let (done, answer) = oneshot::channel();
                jobs.send(Job { record, done }).await.map_err(|_| Failure {
                    message: "the writer stopped".into(),
                    retry: true,
                })?;
                answer.await.unwrap_or_else(|_| {
                    Err(Failure {
                        message: "the writer stopped".into(),
                        retry: true,
                    })
                })
            }
        }
    }

    /// Lets the writer go (what's in flight still goes out).
    pub async fn close(&self) {
        if let Writer::Plain(p) = self
            && let Some(producer) = p.producer.lock().await.take()
        {
            let _ = producer.close().await;
        }
    }
}

/// Records produced one by one (the producer batches them).
pub struct Plain {
    settings: Arc<Settings>,
    node: String,
    producer: Mutex<Option<Arc<Producer>>>,
}

impl Plain {
    async fn producer(&self) -> Result<Arc<Producer>, Failure> {
        let mut held = self.producer.lock().await;
        if let Some(p) = held.as_ref()
            && !p.is_closed()
        {
            return Ok(p.clone());
        }
        let kafka = self.settings.connection.connect(&self.node).await?;
        let producer = Arc::new(configured(&kafka, &self.settings).build().await?);
        *held = Some(producer.clone());
        Ok(producer)
    }

    async fn write(&self, record: krafka::Record) -> Result<(), Failure> {
        let producer = self.producer().await?;
        match producer.send(record).await {
            Ok(_) => Ok(()),
            Err(e) => {
                if e.is_fatal() {
                    // Made again for the next record.
                    let mut held = self.producer.lock().await;
                    if held.as_ref().is_some_and(|p| Arc::ptr_eq(p, &producer)) {
                        *held = None;
                    }
                }
                Err(e.into())
            }
        }
    }
}

/// A record and who waits for it.
pub struct Job {
    record: krafka::Record,
    done: oneshot::Sender<Result<(), Failure>>,
}

/// Gathers records into transactions: up to `events`, or what came within
/// `wait` of the first; each acknowledged once its transaction committed.
/// A transaction that fails is aborted, and its records are refused
/// (retryable, unless the record itself was refused for good).
async fn transactions(
    settings: Arc<Settings>,
    node: String,
    transactional_id: String,
    t: Transactions,
    mut jobs: mpsc::Receiver<Job>,
) {
    let mut producer: Option<TransactionalProducer> = None;
    while let Some(first) = jobs.recv().await {
        let mut batch = vec![first];
        let deadline = tokio::time::Instant::now() + t.wait;
        while batch.len() < t.events {
            match tokio::time::timeout_at(deadline, jobs.recv()).await {
                Ok(Some(job)) => batch.push(job),
                _ => break,
            }
        }
        if producer.is_none() {
            let made = async {
                let kafka = settings.connection.connect(&node).await?;
                configured(&kafka, &settings)
                    .transaction_timeout(Duration::from_secs(60))
                    .build_transactional(transactional_id.clone())
                    .await
            };
            match made.await {
                Ok(p) => producer = Some(p),
                Err(e) => {
                    log::warn!("Kafka {}: {e}", settings.connection.describe());
                    let retry = retryable(&e) || e.is_fatal();
                    for job in batch {
                        let _ = job.done.send(Err(Failure {
                            message: e.to_string(),
                            retry,
                        }));
                    }
                    continue;
                }
            }
        }
        let p = producer.as_ref().expect("made above");
        let outcome = transaction(p, &mut batch).await;
        match outcome {
            Ok(()) => {
                for job in batch {
                    let _ = job.done.send(Ok(()));
                }
            }
            Err((e, refused)) => {
                log::warn!("a transaction of {} records failed: {e}", batch.len());
                if p.state() != krafka::producer::TransactionState::Ready
                    && let Err(abort) = p.abort().await
                {
                    log::debug!("aborting: {abort}");
                }
                if (e.is_fatal() || p.is_closed())
                    && let Some(p) = producer.take()
                {
                    let _ = p.close().await;
                }
                for (i, job) in batch.into_iter().enumerate() {
                    let failure = match refused.iter().find(|(j, _)| *j == i) {
                        Some((_, f)) => Failure {
                            message: f.message.clone(),
                            retry: f.retry,
                        },
                        None => Failure {
                            message: format!("its transaction failed: {e}"),
                            retry: true,
                        },
                    };
                    let _ = job.done.send(Err(failure));
                }
            }
        }
    }
    if let Some(p) = producer {
        let _ = p.close().await;
    }
}

/// One transaction: begun, every record sent, committed. An error comes
/// with the records refused on their own (by index).
async fn transaction(
    p: &TransactionalProducer,
    batch: &mut [Job],
) -> Result<(), (KrafkaError, Vec<(usize, Failure)>)> {
    p.begin().map_err(|e| (e, vec![]))?;
    let mut handles: Vec<DeliveryHandle> = Vec::with_capacity(batch.len());
    for job in batch.iter_mut() {
        let record = std::mem::replace(
            &mut job.record,
            krafka::Record::new("", bytes::Bytes::new()),
        );
        match p.enqueue(record).await {
            Ok(h) => handles.push(h),
            Err(e) => return Err((e, vec![])),
        }
    }
    let committed = p.commit().await;
    let mut refused = vec![];
    let mut first = None;
    for (i, h) in handles.into_iter().enumerate() {
        if let Err(e) = h.await {
            if !retryable(&e) {
                refused.push((i, Failure::from(e.clone())));
            }
            first.get_or_insert(e);
        }
    }
    match (committed, first) {
        (Ok(()), None) => Ok(()),
        (Err(e), _) | (Ok(()), Some(e)) => Err((e, refused)),
    }
}
