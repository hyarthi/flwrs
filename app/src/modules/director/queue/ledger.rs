//! The ledger of node queues kept in a message broker (NATS, Kafka). The
//! broker holds the events; what goes with them is kept in a database, in
//! one transaction per change: the queues themselves (for collection),
//! fences per part (a durable queue's part 0, a keyed partition, a Kafka
//! partition) with the broker's last seq when each was raised (`mark`),
//! Kafka's committed offsets and the offsets acknowledged past them (Kafka
//! can't delete single messages), and broadcast readers' places.
//!
//! In cluster mode it's the cluster DB, else the main DB (any backend):
//! tables `queue_ledger_*`, made by both databases' migrations.

use async_trait::async_trait;
use flwrs_core::store::StoreError;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// A broker queue as the ledger knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LedgerQueue {
    /// The store's name (`[stores.<name>]`).
    pub store: String,
    /// Its stream (NATS) or topic (Kafka).
    pub key: String,
    pub scene: String,
    pub node: String,
    /// `durable`, `shared`, `keyed` or `broadcast`.
    pub kind: String,
    /// A hot scene's durable queue: the instance that made it (cluster
    /// mode; a spread scene has one per host).
    pub owner: Option<String>,
}

/// A queue part's row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PartRow {
    pub part: i64,
    /// The highest epoch it was claimed at (0: never).
    pub epoch: i64,
    /// The broker's last seq when that epoch claimed it (-1: unknown).
    pub mark: i64,
    /// Kafka: every offset below it is acknowledged.
    pub committed: i64,
}

/// How a claim went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// Taken (or held already) at that epoch; the part as it now stands.
    Taken(PartRow),
    /// Another holder claimed it at a higher epoch since.
    Refused { theirs: i64 },
}

/// A broadcast reader's row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReaderRow {
    pub reader: String,
    pub place: i64,
    /// Since it last confirmed (the database's clock).
    pub idle_ms: u64,
}

/// What a ledger keeps; every call one transaction.
#[async_trait]
pub(crate) trait QueueLedger: Send + Sync {
    /// Records a queue (kept as it is when it's there).
    async fn register(&self, queue: &LedgerQueue) -> Result<(), StoreError>;
    /// A store's queues.
    async fn queues(&self, store: &str) -> Result<Vec<LedgerQueue>, StoreError>;
    /// Forgets queues with everything kept for them.
    async fn forget(&self, store: &str, keys: &[String]) -> Result<(), StoreError>;
    /// Claims a part at `epoch`: raised to it (with `mark` as the broker's
    /// last seq) unless another holder's is higher; the same epoch again
    /// keeps the first mark.
    async fn claim(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: i64,
        mark: i64,
    ) -> Result<Claim, StoreError>;
    /// A queue's parts.
    async fn parts(&self, store: &str, key: &str) -> Result<Vec<PartRow>, StoreError>;
    /// Records offsets acknowledged in a part, and moves its committed
    /// offset up to `committed` (never back; acks below it are dropped).
    /// With `epoch`: refused (`StoreError::Fenced`) once the part was
    /// claimed at a higher one.
    #[cfg_attr(
        not(feature = "kafka"),
        allow(dead_code, reason = "Kafka's acknowledgements")
    )]
    async fn ack(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: Option<i64>,
        acked: &[i64],
        committed: i64,
    ) -> Result<(), StoreError>;
    /// A part's offsets acknowledged past its committed one, in order.
    #[cfg_attr(
        not(feature = "kafka"),
        allow(dead_code, reason = "Kafka's acknowledgements")
    )]
    async fn acked(&self, store: &str, key: &str, part: i64) -> Result<Vec<i64>, StoreError>;
    /// A broadcast reader's place: kept, or `start` for a new one.
    async fn open_reader(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        start: i64,
    ) -> Result<i64, StoreError>;
    /// A reader has read up to `place` (never back).
    async fn confirm(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        place: i64,
    ) -> Result<(), StoreError>;
    /// A queue's readers.
    async fn readers(&self, store: &str, key: &str) -> Result<Vec<ReaderRow>, StoreError>;
    /// Drops readers.
    async fn drop_readers(
        &self,
        store: &str,
        key: &str,
        readers: &[String],
    ) -> Result<(), StoreError>;
}

type Opener = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Arc<dyn QueueLedger>, StoreError>> + Send>,
        > + Send
        + Sync,
>;

/// The ledger, opened on first use (the databases open after the
/// director's queue stores are set up).
#[derive(Clone)]
pub(crate) struct Ledger {
    cell: Arc<OnceCell<Arc<dyn QueueLedger>>>,
    open: Opener,
}

impl Ledger {
    /// The server's: the cluster DB in cluster mode, else the main DB.
    pub(crate) fn of_server() -> Self {
        Self {
            cell: Arc::default(),
            open: Arc::new(|| Box::pin(open_server())),
        }
    }

    /// A ledger already open (tests).
    #[cfg_attr(not(test), allow(dead_code, reason = "tests"))]
    pub(crate) fn fixed(ledger: Arc<dyn QueueLedger>) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(ledger.clone());
        Self {
            cell: Arc::new(cell),
            open: Arc::new(move || {
                let ledger = ledger.clone();
                Box::pin(async move { Ok(ledger) })
            }),
        }
    }

    pub(crate) async fn get(&self) -> Result<Arc<dyn QueueLedger>, StoreError> {
        self.cell.get_or_try_init(|| (self.open)()).await.cloned()
    }
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ledger")
    }
}

async fn open_server() -> Result<Arc<dyn QueueLedger>, StoreError> {
    #[cfg(feature = "cluster")]
    if let Some(db) = crate::modules::cluster::database() {
        return of_database(db);
    }
    crate::db::main_db().await;
    let db = crate::db::main_database()
        .ok_or_else(|| StoreError::other("the main database isn't open".to_string()))?;
    of_database(db)
}

/// The ledger in a database the core layer opened.
pub(crate) fn of_database(
    db: &flwrs_core::db::Database,
) -> Result<Arc<dyn QueueLedger>, StoreError> {
    use flwrs_core::db::Database;
    Ok(match db {
        Database::SQLite(db) => Arc::new(super::ledger_sqlite::SqliteLedger::new(db.pool.clone())),
        #[cfg(feature = "postgres")]
        Database::Postgres(db) => {
            Arc::new(super::ledger_postgres::PostgresLedger::new(db.pool.clone()))
        }
        #[cfg(feature = "mysql")]
        Database::Mysql(db) => Arc::new(super::ledger_mysql::MysqlLedger::new(db.pool.clone())),
    })
}

/// A ledger in memory (tests).
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryLedger {
    inner: parking_lot::Mutex<Mem>,
}

#[cfg(test)]
#[derive(Default)]
struct Mem {
    queues: std::collections::BTreeMap<(String, String), LedgerQueue>,
    parts: std::collections::BTreeMap<(String, String, i64), PartRow>,
    acks: std::collections::BTreeSet<(String, String, i64, i64)>,
    readers: std::collections::BTreeMap<(String, String, String), (i64, std::time::Instant)>,
}

#[cfg(test)]
#[async_trait]
impl QueueLedger for MemoryLedger {
    async fn register(&self, queue: &LedgerQueue) -> Result<(), StoreError> {
        self.inner
            .lock()
            .queues
            .entry((queue.store.clone(), queue.key.clone()))
            .or_insert_with(|| queue.clone());
        Ok(())
    }

    async fn queues(&self, store: &str) -> Result<Vec<LedgerQueue>, StoreError> {
        Ok(self
            .inner
            .lock()
            .queues
            .values()
            .filter(|q| q.store == store)
            .cloned()
            .collect())
    }

    async fn forget(&self, store: &str, keys: &[String]) -> Result<(), StoreError> {
        let mut m = self.inner.lock();
        let gone = |s: &String, k: &String| s == store && keys.contains(k);
        m.queues.retain(|(s, k), _| !gone(s, k));
        m.parts.retain(|(s, k, _), _| !gone(s, k));
        m.acks.retain(|(s, k, _, _)| !gone(s, k));
        m.readers.retain(|(s, k, _), _| !gone(s, k));
        Ok(())
    }

    async fn claim(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: i64,
        mark: i64,
    ) -> Result<Claim, StoreError> {
        let mut m = self.inner.lock();
        let row = m
            .parts
            .entry((store.into(), key.into(), part))
            .or_insert(PartRow {
                part,
                mark: -1,
                ..Default::default()
            });
        if row.epoch > epoch {
            return Ok(Claim::Refused { theirs: row.epoch });
        }
        if row.epoch < epoch {
            row.epoch = epoch;
            row.mark = mark;
        }
        Ok(Claim::Taken(*row))
    }

    async fn parts(&self, store: &str, key: &str) -> Result<Vec<PartRow>, StoreError> {
        Ok(self
            .inner
            .lock()
            .parts
            .iter()
            .filter(|((s, k, _), _)| s == store && k == key)
            .map(|(_, r)| *r)
            .collect())
    }

    #[cfg_attr(
        not(feature = "kafka"),
        allow(dead_code, reason = "Kafka's acknowledgements")
    )]
    async fn ack(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: Option<i64>,
        acked: &[i64],
        committed: i64,
    ) -> Result<(), StoreError> {
        let mut m = self.inner.lock();
        let row = m
            .parts
            .entry((store.into(), key.into(), part))
            .or_insert(PartRow {
                part,
                mark: -1,
                ..Default::default()
            });
        if let Some(epoch) = epoch
            && row.epoch > epoch
        {
            return Err(StoreError::Fenced(format!(
                "queue {key} part {part}: claimed at epoch {} (this holder's {epoch})",
                row.epoch
            )));
        }
        row.committed = row.committed.max(committed);
        let committed = row.committed;
        for seq in acked {
            if *seq >= committed {
                m.acks.insert((store.into(), key.into(), part, *seq));
            }
        }
        m.acks
            .retain(|(s, k, p, seq)| !(s == store && k == key && *p == part && *seq < committed));
        Ok(())
    }

    #[cfg_attr(
        not(feature = "kafka"),
        allow(dead_code, reason = "Kafka's acknowledgements")
    )]
    async fn acked(&self, store: &str, key: &str, part: i64) -> Result<Vec<i64>, StoreError> {
        Ok(self
            .inner
            .lock()
            .acks
            .iter()
            .filter(|(s, k, p, _)| s == store && k == key && *p == part)
            .map(|(_, _, _, seq)| *seq)
            .collect())
    }

    async fn open_reader(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        start: i64,
    ) -> Result<i64, StoreError> {
        Ok(self
            .inner
            .lock()
            .readers
            .entry((store.into(), key.into(), reader.into()))
            .or_insert((start, std::time::Instant::now()))
            .0)
    }

    async fn confirm(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        place: i64,
    ) -> Result<(), StoreError> {
        let mut m = self.inner.lock();
        let row = m
            .readers
            .entry((store.into(), key.into(), reader.into()))
            .or_insert((place, std::time::Instant::now()));
        row.0 = row.0.max(place);
        row.1 = std::time::Instant::now();
        Ok(())
    }

    async fn readers(&self, store: &str, key: &str) -> Result<Vec<ReaderRow>, StoreError> {
        Ok(self
            .inner
            .lock()
            .readers
            .iter()
            .filter(|((s, k, _), _)| s == store && k == key)
            .map(|((_, _, r), (place, at))| ReaderRow {
                reader: r.clone(),
                place: *place,
                idle_ms: u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
            .collect())
    }

    async fn drop_readers(
        &self,
        store: &str,
        key: &str,
        readers: &[String],
    ) -> Result<(), StoreError> {
        self.inner
            .lock()
            .readers
            .retain(|(s, k, r), _| !(s == store && k == key && readers.contains(r)));
        Ok(())
    }
}

/// What every ledger does (run on memory, SQLite and the test databases).
#[cfg(test)]
pub(crate) async fn check_ledger(l: &dyn QueueLedger) {
    let store = format!("s{}", ulid::Ulid::generate());
    let q = |key: &str| LedgerQueue {
        store: store.clone(),
        key: key.into(),
        scene: "scene".into(),
        node: "node".into(),
        kind: "durable".into(),
        owner: Some("i1".into()),
    };
    l.register(&q("a")).await.unwrap();
    l.register(&q("a")).await.unwrap();
    l.register(&q("b")).await.unwrap();
    let mut keys: Vec<_> = l
        .queues(&store)
        .await
        .unwrap()
        .into_iter()
        .map(|q| q.key)
        .collect();
    keys.sort();
    assert_eq!(keys, ["a", "b"]);
    assert_eq!(l.queues(&q("a").owner.unwrap()).await.unwrap(), vec![]);

    // Claims: higher epochs win, the same epoch keeps its mark.
    let Claim::Taken(row) = l.claim(&store, "a", 0, 3, 10).await.unwrap() else {
        panic!("taken")
    };
    assert_eq!((row.epoch, row.mark, row.committed), (3, 10, 0));
    let Claim::Taken(row) = l.claim(&store, "a", 0, 3, 99).await.unwrap() else {
        panic!("taken again")
    };
    assert_eq!(row.mark, 10);
    assert_eq!(
        l.claim(&store, "a", 0, 2, 0).await.unwrap(),
        Claim::Refused { theirs: 3 }
    );

    // Acks past the committed offset; committed never goes back.
    l.ack(&store, "a", 0, Some(3), &[5, 7, 2], 3).await.unwrap();
    assert_eq!(l.acked(&store, "a", 0).await.unwrap(), [5, 7]);
    l.ack(&store, "a", 0, None, &[], 6).await.unwrap();
    assert_eq!(l.acked(&store, "a", 0).await.unwrap(), [7]);
    l.ack(&store, "a", 0, None, &[], 1).await.unwrap();
    assert_eq!(l.parts(&store, "a").await.unwrap()[0].committed, 6);
    // A former holder's acks are refused.
    l.claim(&store, "a", 0, 4, 20).await.unwrap();
    assert!(matches!(
        l.ack(&store, "a", 0, Some(3), &[8], 6).await,
        Err(StoreError::Fenced(_))
    ));
    // An ack in a part nobody claimed makes it.
    l.ack(&store, "b", 5, None, &[1], 0).await.unwrap();
    assert_eq!(l.parts(&store, "b").await.unwrap()[0].part, 5);

    // Readers.
    assert_eq!(l.open_reader(&store, "a", "r1", 4).await.unwrap(), 4);
    assert_eq!(l.open_reader(&store, "a", "r1", 9).await.unwrap(), 4);
    l.confirm(&store, "a", "r1", 8).await.unwrap();
    l.confirm(&store, "a", "r1", 6).await.unwrap();
    l.open_reader(&store, "a", "r2", 0).await.unwrap();
    let mut readers = l.readers(&store, "a").await.unwrap();
    readers.sort_by(|a, b| a.reader.cmp(&b.reader));
    assert_eq!(
        readers
            .iter()
            .map(|r| (r.reader.as_str(), r.place))
            .collect::<Vec<_>>(),
        [("r1", 8), ("r2", 0)]
    );
    assert!(readers[0].idle_ms < 60_000);
    l.drop_readers(&store, "a", &["r2".into()]).await.unwrap();
    assert_eq!(l.readers(&store, "a").await.unwrap().len(), 1);

    // Every kind the brokers register is taken (the tables' CHECKs list
    // them): durable queues, NATS pull queues, Kafka's by delivery, and a
    // scene's fences (a key of their own, no node).
    let scene = ulid::Ulid::generate().to_string();
    let kinds = [
        ("durable", "node"),
        ("pull", "node"),
        ("pull-shared", "node"),
        ("pull-keyed", "node"),
        ("pull-broadcast", "node"),
        ("fence", ""),
    ];
    for (kind, node) in kinds {
        let key = format!("{kind}:{scene}");
        l.register(&LedgerQueue {
            store: store.clone(),
            key: key.clone(),
            scene: scene.clone(),
            node: node.into(),
            kind: kind.into(),
            owner: None,
        })
        .await
        .unwrap_or_else(|e| panic!("{kind}: {e}"));
        l.forget(&store, &[key]).await.unwrap();
    }

    // Forgetting a queue drops what's kept for it.
    l.forget(&store, &["a".into()]).await.unwrap();
    assert_eq!(l.queues(&store).await.unwrap().len(), 1);
    assert!(l.parts(&store, "a").await.unwrap().is_empty());
    assert!(l.acked(&store, "a", 0).await.unwrap().is_empty());
    assert!(l.readers(&store, "a").await.unwrap().is_empty());
    l.forget(&store, &["b".into()]).await.unwrap();
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn in_memory() {
        super::check_ledger(&super::MemoryLedger::default()).await;
    }
}
