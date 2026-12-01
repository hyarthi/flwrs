//! The spill task: the only code that touches a queue's spool file. It
//! refills memory from disk (oldest first) and writes pending events to disk
//! in batches, one after the other, so the queue's order holds across
//! memory → disk → memory.
//!
//! The spool file is `<spool_dir>/<scene-id>/<node-id>.<ulid>.db`, created on the
//! first spill (the scene's folder is wiped when the scene launches, so it's
//! always new) and deleted when the queue finishes. Table:
//! `events(seq, enqueue_time, size, header, event)`: `header` is a protobuf
//! `FrameHeader` with the event's metadata and attempt, `event` its encoded
//! body, as it will go on the wire. WAL with
//! `synchronous = NORMAL`: delivery is at-most-once, so an fsync per batch
//! isn't worth it.

use super::index::list_rows;
use super::{Hold, NodeQueue, Pending, Queued, SoftShare, SpillSettings};
use crate::modules::hub::wire::DataEvent;
use crate::modules::rate_limit::RateLimit;
use flwrs_plugin::schema::protocol::FrameHeader;
use prost::Message;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Row, SqlitePool};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long to wait for more events before writing a partial batch.
const BATCH_WINDOW: Duration = Duration::from_millis(5);
/// How often to recheck free space while the guard holds writes back.
const BLOCKED_RECHECK: Duration = Duration::from_secs(1);

pub(super) async fn run(queue: Arc<NodeQueue>) {
    let spill = queue
        .spill
        .clone()
        .expect("spill task without spill settings");
    let mut store: Option<Store> = None;
    let guard_log = RateLimit::new(Duration::from_secs(60));
    loop {
        if queue.state().closed {
            break;
        }
        let purge = queue.state().purge_disk.take();
        if let Some(done) = purge {
            let n = purge_disk(&queue, &spill, store.take()).await;
            let _ = done.send(n);
        }
        let deleted = delete_evicted(&queue, &spill, &store).await;
        let listed = list(&queue, &spill, &store).await;
        let refilled = refill(&queue, &spill, &mut store).await;
        // Give a burst a moment to fill the batch.
        let partial = {
            let state = queue.state();
            !state.pending.is_empty()
                && !state.disk_blocked
                && state.pending.len() < spill.spec.write_batch
        };
        if partial {
            tokio::time::sleep(BATCH_WINDOW).await;
        }
        let wrote = flush(&queue, &spill, &mut store, &guard_log).await;
        if deleted || listed || refilled || wrote {
            continue;
        }
        // Nothing could move (e.g. memory is full, or the next event on disk
        // doesn't fit beside what's in memory yet): sleep until a push, a pop
        // or close wakes us. A wake-up sent meanwhile is kept by `Notify`.
        if queue.state().disk_blocked {
            let _ = tokio::time::timeout(BLOCKED_RECHECK, queue.work.notified()).await;
        } else {
            queue.work.notified().await;
        }
    }
    remove(&queue, &spill, store).await;
}

/// Moves the oldest events back into memory if it's below the watermark:
/// from disk, or straight from `pending` once the disk is empty. Switches the
/// queue back to memory-only when nothing is left outside memory. One read
/// per call: the task calls again while it makes progress.
///
/// When memory is empty, the oldest event comes back even if it's larger than
/// the memory soft limit (that's what the limit being soft means), so a big
/// event can't block the queue. Returns whether anything changed.
async fn refill(queue: &NodeQueue, spill: &SpillSettings, store: &mut Option<Store>) -> bool {
    let (first, last) = {
        let mut state = queue.state();
        if state.closed || !queue.needs_refill(&state) {
            return false;
        }
        let room_events = spill
            .spec
            .memory_max_events
            .saturating_sub(state.items.len());
        let room_bytes = spill.spec.memory_max_bytes.saturating_sub(state.bytes);
        let at_least_one = state.items.is_empty();
        if room_events == 0 && !at_least_one {
            return false; // full by count; the byte watermark alone doesn't help
        }
        if state.disk_len == 0 {
            // Nothing on disk: pending events are next in line.
            return state.writing == 0
                && move_pending(
                    queue,
                    spill,
                    &mut state,
                    room_events,
                    room_bytes,
                    at_least_one,
                ) > 0;
        }
        // The listed rows that fit: only those are read.
        match state
            .disk_index
            .fitting(room_events, room_bytes, at_least_one)
        {
            Some(range) => range,
            // None fits yet, or none is listed yet (the next pass lists them).
            None => return false,
        }
    };
    let Some(open) = store.as_ref() else {
        return false; // disk_len > 0 means it's open
    };
    let rows = match open.take(first, last).await {
        Ok(rows) => rows,
        Err(err) => {
            log::error!("Spool {}: couldn't read: {err}", spill.file.display());
            return false;
        }
    };
    let emptied = {
        let mut state = queue.state();
        if state.closed {
            return false;
        }
        for (seq, event, size) in rows {
            // A row `drop_oldest` evicted while this read ran is skipped:
            // its bytes go when `delete_evicted` has run.
            if state.disk_index.front().is_none_or(|next| seq < next) {
                continue;
            }
            forget_missing(spill, &mut state, seq - 1);
            state.disk_index.pop_front();
            if let Some(event) = event {
                push_memory(spill, &mut state, event, size);
                queue.counters.refilled.fetch_add(1, Ordering::Relaxed);
            }
            state.disk_len -= 1;
            state.disk_bytes -= size as u64;
            spill.shared.disk.sub(size as u64);
        }
        // Listed rows up to `last` that the read didn't return.
        forget_missing(spill, &mut state, last);
        let emptied = state.disk_len == 0;
        if emptied && state.pending.is_empty() && state.writing == 0 {
            state.spilling = false;
        }
        emptied
    };
    queue.pushed.notify_waiters();
    queue.popped.notify_waiters();
    if emptied && let Some(open) = store.as_ref() {
        open.vacuum().await;
    }
    true
}

/// Listed rows up to `through` that the file no longer has (can't happen for
/// files we wrote): counted gone rather than waited for forever.
fn forget_missing(spill: &SpillSettings, state: &mut super::State, through: i64) {
    while let Some(next) = state.disk_index.front()
        && next <= through
    {
        log::error!("Spool: an event is missing from the file");
        let (_, missing) = state.disk_index.pop_front().expect("peeked");
        state.disk_len -= 1;
        state.disk_bytes -= missing as u64;
        spill.shared.disk.sub(missing as u64);
    }
}

fn move_pending(
    queue: &NodeQueue,
    spill: &SpillSettings,
    state: &mut super::State,
    room_events: usize,
    room_bytes: usize,
    at_least_one: bool,
) -> usize {
    let (mut moved, mut moved_bytes) = (0usize, 0usize);
    while let Some(next) = state.pending.front() {
        let fits = moved < room_events && moved_bytes + next.size <= room_bytes;
        if !fits && !(at_least_one && moved == 0) {
            break;
        }
        let Pending { event, size } = state.pending.pop_front().expect("peeked");
        state.pending_bytes -= size;
        spill.shared.disk.sub(size as u64);
        push_memory(spill, state, event, size);
        moved += 1;
        moved_bytes += size;
    }
    if state.pending.is_empty() {
        state.spilling = false;
    }
    if moved > 0 {
        queue.pushed.notify_waiters();
        queue.popped.notify_waiters();
    }
    moved
}

/// Into memory, counted against the hub-wide soft limit (which a refill may
/// exceed: it's soft).
fn push_memory(spill: &SpillSettings, state: &mut super::State, event: DataEvent, size: usize) {
    spill.shared.memory.add(size as u64);
    state.bytes += size;
    let epoch = state.epoch;
    state.items.push_back(Queued {
        event,
        size,
        row: None,
        epoch,
        _hold: Hold::Soft(SoftShare {
            gauge: spill.shared.memory.clone(),
            bytes: size as u64,
        }),
    });
}

/// Lists more of the rows on disk in memory: a top-up once the list is low,
/// or what `drop_oldest` asked for. Returns whether it listed any.
async fn list(queue: &NodeQueue, spill: &SpillSettings, store: &Option<Store>) -> bool {
    let spec = &spill.spec;
    let listing = {
        let mut state = queue.state();
        if state.closed {
            return false;
        }
        state
            .disk_index
            .listing(spec.index_max_events, spec.refill_watermark)
    };
    let (Some(listing), Some(open)) = (listing, store.as_ref()) else {
        return false;
    };
    let rows = match list_rows(&open.pool, &listing).await {
        Ok(rows) => rows,
        Err(err) => {
            log::error!("Spool {}: couldn't read: {err}", spill.file.display());
            return false;
        }
    };
    {
        let mut state = queue.state();
        let (missing, missing_bytes) = state.disk_index.listed(rows, &listing);
        state.disk_len -= missing;
        state.disk_bytes -= missing_bytes;
        spill.shared.disk.sub(missing_bytes);
    }
    // A `drop_oldest` push waiting for candidates tries again.
    queue.popped.notify_waiters();
    true
}

/// Writes one batch of pending events, unless the free-space guard says no.
/// One per call, so the task refills memory between batches: a steady stream
/// of pushes can't hold up delivery. Returns whether a batch was written (or
/// dropped by a disk error).
async fn flush(
    queue: &NodeQueue,
    spill: &SpillSettings,
    store: &mut Option<Store>,
    guard_log: &RateLimit,
) -> bool {
    let batch: Vec<Pending> = {
        let mut state = queue.state();
        if state.closed || state.pending.is_empty() {
            return false;
        }
        let n = state.pending.len().min(spill.spec.write_batch.max(1));
        let batch: Vec<Pending> = state.pending.drain(..n).collect();
        let bytes: usize = batch.iter().map(|p| p.size).sum();
        state.pending_bytes -= bytes;
        state.writing = batch.len();
        state.writing_bytes = bytes;
        batch
    };
    let bytes: usize = batch.iter().map(|p| p.size).sum();
    // Free-space guard: never let a burst fill the device.
    let dir = spill.file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let space = match tokio::fs::create_dir_all(&dir).await {
        Ok(()) => available_space(&dir).await,
        Err(err) => Err(err),
    };
    let enough = match space {
        Ok(free) => free >= spill.shared.min_free_bytes.saturating_add(bytes as u64),
        Err(err) => {
            log::error!("Spool {}: can't check free space: {err}", dir.display());
            false
        }
    };
    if !enough {
        if guard_log.allow() {
            log::warn!(
                "Spool {}: less than {} bytes would be left free; holding spilled events in memory",
                dir.display(),
                spill.shared.min_free_bytes
            );
        }
        let mut state = queue.state();
        for p in batch.into_iter().rev() {
            state.pending_bytes += p.size;
            state.pending.push_front(p);
        }
        state.writing = 0;
        state.writing_bytes = 0;
        state.disk_blocked = true;
        return false;
    }
    if store.is_none() {
        match Store::open(&spill.file).await {
            Ok(opened) => *store = Some(opened),
            Err(err) => {
                log::error!("Spool {}: couldn't open: {err}", spill.file.display());
            }
        }
    }
    let written = match store.as_ref() {
        Some(open) => open.append(&batch).await,
        None => Err(sqlx::Error::PoolClosed),
    };
    let sizes: Vec<usize> = batch.iter().map(|p| p.size).collect();
    {
        let mut state = queue.state();
        state.disk_blocked = false;
        state.writing = 0;
        state.writing_bytes = 0;
        match written {
            Ok(seqs) => {
                for (seq, size) in seqs.into_iter().zip(sizes) {
                    state
                        .disk_index
                        .written(seq, size, spill.spec.index_max_events);
                }
                state.disk_len += batch.len() as u64;
                state.disk_bytes += bytes as u64;
                let c = &queue.counters;
                c.spilled.fetch_add(batch.len() as u64, Ordering::Relaxed);
                c.disk_bytes_written
                    .fetch_add(bytes as u64, Ordering::Relaxed);
            }
            Err(err) => {
                log::error!(
                    "Spool {}: couldn't write {} events, dropped: {err}",
                    spill.file.display(),
                    batch.len()
                );
                spill.shared.disk.sub(bytes as u64);
                queue
                    .counters
                    .dropped_disk_error
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
            }
        }
    }
    // Either way the pending list has room again (and on an error, the
    // disk too): wake blocked producers.
    queue.popped.notify_waiters();
    true
}

/// Deletes the rows `drop_oldest` evicted from disk, and gives their bytes
/// back to the hub-wide gauge. Returns whether there were any.
async fn delete_evicted(queue: &NodeQueue, spill: &SpillSettings, store: &Option<Store>) -> bool {
    let rows = std::mem::take(&mut queue.state().disk_evicted);
    let Some(&(last, _)) = rows.iter().max_by_key(|(seq, _)| *seq) else {
        return false;
    };
    // Every row up to the last one evicted is gone: evicted, or refilled.
    if let Some(open) = store
        && let Err(err) = open.delete_through(last).await
    {
        // The next refill reads them, skips them and deletes them.
        log::error!(
            "Spool {}: couldn't delete evicted events: {err}",
            spill.file.display()
        );
    }
    spill
        .shared
        .disk
        .sub(rows.iter().map(|(_, size)| *size as u64).sum());
    queue.popped.notify_waiters();
    true
}

/// A purge: deletes the spool file whatever state it's in (WAL and
/// shared-memory files too); the next spill starts a fresh one. Returns how
/// many events were on disk.
async fn purge_disk(queue: &NodeQueue, spill: &SpillSettings, store: Option<Store>) -> u64 {
    let (n, bytes) = {
        let mut state = queue.state();
        let evicted: u64 = state.disk_evicted.drain(..).map(|(_, s)| s as u64).sum();
        let n = (state.disk_len, state.disk_bytes + evicted);
        state.disk_len = 0;
        state.disk_bytes = 0;
        state.disk_index.clear();
        if state.pending.is_empty() && state.writing == 0 {
            state.spilling = false;
        }
        n
    };
    spill.shared.disk.sub(bytes);
    if let Some(store) = store {
        store.pool.close().await;
    }
    // Even if it was never opened (or couldn't be): nothing else uses it.
    delete_files(&spill.file).await;
    queue.popped.notify_waiters();
    n
}

/// Closes and deletes the spool file; events still on disk are dropped.
async fn remove(queue: &NodeQueue, spill: &SpillSettings, store: Option<Store>) {
    let (left, left_bytes) = {
        let mut state = queue.state();
        let evicted: u64 = state.disk_evicted.drain(..).map(|(_, s)| s as u64).sum();
        let left = (state.disk_len, state.disk_bytes + evicted);
        state.disk_len = 0;
        state.disk_bytes = 0;
        state.disk_index.clear();
        left
    };
    spill.shared.disk.sub(left_bytes);
    if let Some(open) = store {
        open.pool.close().await;
        delete_files(&spill.file).await;
        if left > 0 {
            log::info!(
                "Spool {}: dropped {left} spilled events (at-most-once delivery)",
                spill.file.display()
            );
        }
    }
}

use super::delete_files;

async fn available_space(dir: &Path) -> std::io::Result<u64> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || fs4::available_space(dir))
        .await
        .map_err(std::io::Error::other)?
}

struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Creates the spool file. The scene's spool folder is wiped when the
    /// scene launches, so there's no leftover to deal with here.
    async fn open(file: &Path) -> Result<Self, sqlx::Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(file)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(SqliteSynchronous::Normal)
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS events (
                seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                enqueue_time INTEGER NOT NULL,
                size         INTEGER NOT NULL,
                header       BLOB    NOT NULL,
                event        BLOB    NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    /// One transaction for the whole batch; returns the new rows' seqs.
    async fn append(&self, batch: &[Pending]) -> Result<Vec<i64>, sqlx::Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let mut tx = self.pool.begin().await?;
        let mut seqs = Vec::with_capacity(batch.len());
        for p in batch {
            let row = sqlx::query(
                "INSERT INTO events (enqueue_time, size, header, event) VALUES ($1, $2, $3, $4) RETURNING seq",
            )
            .bind(now)
            .bind(i64::try_from(p.size).unwrap_or(i64::MAX))
            .bind(encode_header(&p.event))
            .bind(p.event.body.to_vec())
            .fetch_one(&mut *tx)
            .await?;
            seqs.push(row.get::<i64, _>("seq"));
        }
        tx.commit().await?;
        Ok(seqs)
    }

    /// Deletes every row up to `last`.
    async fn delete_through(&self, last: i64) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM events WHERE seq <= $1")
            .bind(last)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    /// The rows from `first` to `last` (what a refill planned from the
    /// index), removed from the file, with every row before them.
    async fn take(
        &self,
        first: i64,
        last: i64,
    ) -> Result<Vec<(i64, Option<DataEvent>, usize)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT seq, size, header, event FROM events WHERE seq >= $1 AND seq <= $2 ORDER BY seq",
        )
        .bind(first)
        .bind(last)
        .fetch_all(&self.pool)
        .await?;
        let out = rows
            .into_iter()
            .map(|row| {
                let size = usize::try_from(row.get::<i64, _>("size")).unwrap_or(usize::MAX);
                let event = decode(&row.get::<Vec<u8>, _>("header"), row.get("event"));
                if event.is_none() {
                    // Can't happen for files we wrote; skip rather than stall.
                    log::error!("Spool: skipped an unreadable event");
                }
                (row.get::<i64, _>("seq"), event, size)
            })
            .collect();
        self.delete_through(last).await?;
        Ok(out)
    }

    async fn vacuum(&self) {
        let _ = sqlx::query("PRAGMA incremental_vacuum")
            .execute(&self.pool)
            .await;
    }
}

/// The event's metadata and attempt, as a `FrameHeader` (the rest of the
/// header is filled in when it's sent).
fn encode_header(event: &DataEvent) -> Vec<u8> {
    FrameHeader {
        metadata: event.metadata.clone(),
        attempt: event.attempt,
        ..Default::default()
    }
    .encode_to_vec()
}

fn decode(header: &[u8], body: Vec<u8>) -> Option<DataEvent> {
    let header = FrameHeader::decode(header).ok()?;
    Some(DataEvent {
        body: body.into(),
        metadata: header.metadata,
        attempt: header.attempt,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{DropReason, NodeQueue, Pushed, QueueSettings, SpillShared};
    use super::*;
    use crate::modules::node_config::WhenFull;
    use crate::modules::supervisor::SpillSpec;

    const SIZE: usize = 10;
    const WAIT: Duration = Duration::from_secs(5);

    fn event(n: usize) -> DataEvent {
        DataEvent {
            body: n.to_string().into(),
            ..Default::default()
        }
    }

    fn shared(dir: &Path, memory_soft: u64, min_free: u64) -> SpillShared {
        SpillShared::new(dir.join("spool"), true, memory_soft, 1 << 30, min_free)
    }

    struct Limits {
        memory_events: usize,
        memory_bytes: usize,
        disk_events: u64,
        disk_bytes: u64,
        write_batch: usize,
        index_max_events: usize,
        when_full: WhenFull,
        max_evictions: Option<usize>,
    }

    impl Default for Limits {
        fn default() -> Self {
            Self {
                memory_events: 4,
                memory_bytes: 1 << 20,
                disk_events: 1_000,
                disk_bytes: 1 << 20,
                write_batch: 3,
                index_max_events: 1 << 16,
                when_full: WhenFull::Block,
                max_evictions: None,
            }
        }
    }

    fn queue(shared: &SpillShared, node: &str, limits: Limits) -> Arc<NodeQueue> {
        NodeQueue::new(
            QueueSettings {
                capacity: 0, // unused with spill
                max_bytes: 0,
                when_full: limits.when_full,
                block_timeout: Duration::from_millis(200),
                max_evictions: limits.max_evictions,
            },
            Budget::new(1 << 30), // the hub-wide hard limit decides "too large"
            Some(SpillSettings {
                spec: SpillSpec {
                    memory_max_events: limits.memory_events,
                    memory_max_bytes: limits.memory_bytes,
                    disk_max_events: limits.disk_events,
                    disk_max_bytes: limits.disk_bytes,
                    refill_watermark: 0.25,
                    write_batch: limits.write_batch,
                    index_max_events: limits.index_max_events,
                },
                file: shared.scene_dir("scene").join(format!("{node}.db")),
                shared: shared.clone(),
            }),
        )
    }

    use super::super::Budget;

    async fn pop(q: &NodeQueue) -> String {
        tokio::time::timeout(WAIT, q.pop())
            .await
            .expect("timed out popping")
            .expect("queue closed")
            .event
            .label()
    }

    async fn wait_until(q: &NodeQueue, what: &str, f: impl Fn(&super::super::QueueStats) -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        while !f(&q.stats()) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                q.stats()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn order_is_kept_across_memory_disk_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        // A small deterministic random sequence (no rand dependency).
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 33
        };
        for round in 0..4 {
            // Every other round lists only two rows on disk at a time.
            let limits = Limits {
                index_max_events: if round % 2 == 1 { 2 } else { 1 << 16 },
                ..Limits::default()
            };
            let q = queue(&shared, &format!("n{round}"), limits);
            let (mut pushed, mut popped) = (0usize, 0usize);
            for _ in 0..400 {
                let backlog = pushed - popped;
                if backlog == 0 || (backlog < 40 && next() % 3 != 0) {
                    assert_eq!(q.push(event(pushed), SIZE).await, Pushed::Queued);
                    pushed += 1;
                } else {
                    assert_eq!(pop(&q).await, popped.to_string(), "round {round}");
                    popped += 1;
                }
            }
            while popped < pushed {
                assert_eq!(pop(&q).await, popped.to_string());
                popped += 1;
            }
            let stats = q.stats();
            assert!(stats.spilled > 0 && stats.refilled > 0, "{stats:?}");
            q.finish(true).await;
        }
        assert_eq!(shared.disk.used(), 0, "disk gauge released");
        assert_eq!(shared.memory.used(), 0, "memory gauge released");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn once_on_disk_new_events_follow_until_it_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_events: 2,
                ..Limits::default()
            },
        );
        let file = shared.scene_dir("scene").join("n.db");
        for n in 0..2 {
            q.push(event(n), SIZE).await;
        }
        assert!(!q.stats().spilling);
        assert!(!file.exists(), "nothing spilled, no file");

        for n in 2..6 {
            q.push(event(n), SIZE).await;
        }
        assert!(q.stats().spilling);
        wait_until(&q, "a disk write", |s| s.spilled > 0).await;
        assert!(file.exists(), "created on the first spill");
        // Memory has room after a pop, but the next event still queues behind the disk.
        assert_eq!(pop(&q).await, "0");
        q.push(event(6), SIZE).await;
        for n in 1..=6 {
            assert_eq!(pop(&q).await, n.to_string());
        }
        wait_until(&q, "memory mode", |s| !s.spilling && s.disk_len == 0).await;
        q.push(event(7), SIZE).await;
        assert_eq!(
            (q.stats().len, q.stats().disk_len),
            (1, 0),
            "back to memory"
        );
        q.finish(true).await;
        assert!(!file.exists(), "deleted when the queue finishes");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_disk_applies_the_when_full_policy() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        for when_full in [WhenFull::DropNewest, WhenFull::Block, WhenFull::DropOldest] {
            let name = format!("{when_full:?}");
            let q = queue(
                &shared,
                &name,
                Limits {
                    memory_events: 1,
                    disk_events: 2,
                    when_full,
                    ..Limits::default()
                },
            );
            for n in 0..3 {
                assert_eq!(q.push(event(n), SIZE).await, Pushed::Queued, "{name}");
            }
            let started = std::time::Instant::now();
            let fourth = q.push(event(3), SIZE).await;
            let expected: &[&str] = match when_full {
                WhenFull::DropNewest => {
                    assert_eq!(fourth, Pushed::Dropped(DropReason::Full));
                    &["0", "1", "2"]
                }
                WhenFull::Block => {
                    assert_eq!(fourth, Pushed::Dropped(DropReason::Timeout));
                    assert!(started.elapsed() >= Duration::from_millis(190));
                    &["0", "1", "2"]
                }
                WhenFull::DropOldest => {
                    assert_eq!(fourth, Pushed::Queued);
                    assert_eq!(q.stats().evicted, 1);
                    &["1", "2", "3"]
                }
            };
            for n in expected {
                assert_eq!(pop(&q).await, *n, "{name}");
            }
            q.finish(true).await;
        }
    }

    /// Four 10-byte events in memory, two on disk (written): full, `drop_oldest`.
    async fn full_spill_queue(
        shared: &SpillShared,
        node: &str,
        max: Option<usize>,
    ) -> Arc<NodeQueue> {
        let q = queue(
            shared,
            node,
            Limits {
                memory_events: 4,
                disk_events: 2,
                disk_bytes: 20,
                when_full: WhenFull::DropOldest,
                max_evictions: max,
                ..Limits::default()
            },
        );
        for n in 0..6 {
            assert_eq!(q.push(event(n), SIZE).await, Pushed::Queued);
        }
        wait_until(&q, "two rows written", |s| s.spilled == 2).await;
        q
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_oldest_evicts_enough_memory_for_a_large_event() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        // 25 bytes over a full disk need 25 bytes freed: three events.
        for max in [None, Some(3)] {
            let q = full_spill_queue(&shared, &format!("{max:?}"), max).await;
            assert_eq!(q.push(event(9), 25).await, Pushed::Queued, "{max:?}");
            assert_eq!(q.stats().evicted, 3);
            for n in ["3", "4", "5", "9"] {
                assert_eq!(pop(&q).await, n);
            }
            q.finish(true).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_oldest_refuses_without_evicting_over_the_limit_or_the_hub_wide_disk() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        let q = full_spill_queue(&shared, "limit", Some(2)).await;
        assert_eq!(
            q.push(event(9), 25).await,
            Pushed::Dropped(DropReason::Full)
        );
        let stats = q.stats();
        assert_eq!((stats.evicted, stats.dropped_full), (0, 1));
        q.finish(true).await;

        // The hub-wide disk has room for neither the event nor anything
        // else: nothing is evicted, even with the whole queue to go.
        let shared = SpillShared::new(dir.path().join("hub"), true, 1 << 30, 40, 0);
        let q = full_spill_queue(&shared, "hub", None).await;
        assert_eq!(
            q.push(event(9), 45).await,
            Pushed::Dropped(DropReason::Full)
        );
        assert_eq!(q.stats().evicted, 0);
        for n in 0..6 {
            assert_eq!(pop(&q).await, n.to_string());
        }
        q.finish(true).await;
        assert_eq!(shared.disk.used(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_oldest_evicts_past_memory_into_the_disk_rows() {
        let dir = tempfile::tempdir().unwrap();
        // Evicting from memory frees no hub-wide disk room: 25 bytes on a
        // 40-byte hub disk holding 20 need all of memory and one disk row.
        let shared = SpillShared::new(dir.path().join("hub"), true, 1 << 30, 40, 0);
        let q = full_spill_queue(&shared, "hub", None).await;
        assert_eq!(q.push(event(9), 25).await, Pushed::Queued);
        assert_eq!(q.stats().evicted, 5);
        for n in ["5", "9"] {
            assert_eq!(pop(&q).await, n);
        }
        q.finish(true).await;
        assert_eq!(shared.disk.used(), 0, "disk gauge released");
        assert_eq!(shared.memory.used(), 0, "memory gauge released");

        // A small memory cache in front of a full disk: the event needs
        // three gone, one from memory and two from disk. With one row listed,
        // the push waits for the task to list the second.
        for index in [1 << 16, 1] {
            let shared = SpillShared::new(
                dir.path().join(format!("small{index}")),
                true,
                1 << 30,
                1 << 30,
                0,
            );
            let q = queue(
                &shared,
                "small",
                Limits {
                    memory_events: 1,
                    disk_events: 4,
                    disk_bytes: 40,
                    index_max_events: index,
                    when_full: WhenFull::DropOldest,
                    ..Limits::default()
                },
            );
            for n in 0..5 {
                assert_eq!(q.push(event(n), SIZE).await, Pushed::Queued);
            }
            wait_until(&q, "four rows written", |s| s.spilled == 4).await;
            assert_eq!(q.push(event(9), 25).await, Pushed::Queued, "index {index}");
            assert_eq!(q.stats().evicted, 3);
            for n in ["3", "4", "9"] {
                assert_eq!(pop(&q).await, n);
            }
            q.finish(true).await;
            assert_eq!(shared.disk.used(), 0, "disk gauge released");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_purge_deletes_the_file_and_the_next_spill_starts_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_events: 1,
                ..Limits::default()
            },
        );
        let file = shared.scene_dir("scene").join("n.db");
        for n in 0..4 {
            q.push(event(n), SIZE).await;
        }
        wait_until(&q, "a disk write", |s| s.spilled > 0).await;
        assert!(file.exists());
        assert_eq!(q.purge().await, 4);
        assert!(!file.exists(), "deleted, not emptied");
        assert_eq!(shared.disk.used(), 0);
        // Spilling again starts a fresh file, in order.
        for n in 5..8 {
            q.push(event(n), SIZE).await;
        }
        wait_until(&q, "a disk write", |s| s.disk_len > 0 && s.spilled > 3).await;
        assert!(file.exists());
        for n in 5..8 {
            assert_eq!(pop(&q).await, n.to_string());
        }
        q.finish(true).await;
    }

    /// Deletes `seqs` from a spool file behind its queue's back.
    pub(in crate::modules::director::queue) async fn delete_rows(file: &Path, seqs: &[i64]) {
        let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(file))
            .await
            .unwrap();
        for seq in seqs {
            sqlx::query("DELETE FROM events WHERE seq = $1")
                .bind(seq)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rows_missing_from_the_file_are_skipped_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_events: 1,
                write_batch: 1,
                ..Limits::default()
            },
        );
        for n in 0..6 {
            assert_eq!(q.push(event(n), SIZE).await, Pushed::Queued);
        }
        wait_until(&q, "five rows written", |s| s.spilled == 5).await;
        // Events 1 and 2 (the first rows a refill reads), and 5 (the last).
        delete_rows(&shared.scene_dir("scene").join("n.db"), &[1, 2, 5]).await;
        for n in ["0", "3", "4"] {
            assert_eq!(pop(&q).await, n);
        }
        wait_until(&q, "the disk counted empty", |s| s.disk_len == 0).await;
        assert_eq!(shared.disk.used(), 0, "disk gauge released");
        q.finish(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_free_space_guard_holds_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        // Demand more free space than any disk has.
        let shared = shared(dir.path(), 1 << 30, u64::MAX);
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_events: 1,
                write_batch: 1,
                when_full: WhenFull::DropNewest,
                ..Limits::default()
            },
        );
        q.push(event(0), SIZE).await; // memory
        q.push(event(1), SIZE).await; // pending; the write is refused
        wait_until(&q, "the guard", |s| s.disk_blocked).await;
        assert_eq!(
            q.push(event(2), SIZE).await,
            Pushed::Dropped(DropReason::Full)
        );
        assert!(
            !shared.scene_dir("scene").join("n.db").exists(),
            "nothing written"
        );
        // What was held in memory is still delivered, in order.
        assert_eq!(pop(&q).await, "0");
        assert_eq!(pop(&q).await, "1");
        q.finish(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hub_wide_memory_soft_limit_sends_events_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 35, 0);
        let first = queue(&shared, "first", Limits::default());
        // Two events keep this queue above its refill watermark (1 event, 10
        // bytes). Below it, the spill task could move a pending event straight
        // back to memory and end the spilling state before the check.
        let second = queue(
            &shared,
            "second",
            Limits {
                memory_bytes: 40,
                ..Limits::default()
            },
        );
        first.push(event(0), SIZE).await;
        second.push(event(1), SIZE).await;
        second.push(event(2), SIZE).await;
        assert!(!first.stats().spilling);
        assert!(!second.stats().spilling);
        // Within the queue's own limits, but 40 bytes > 35 hub-wide.
        second.push(event(3), SIZE).await;
        assert!(second.stats().spilling, "{:?}", second.stats());
        for n in 1..=3 {
            assert_eq!(pop(&second).await, n.to_string());
        }
        // Oversized: bigger than the hub-wide hard memory limit.
        assert_eq!(
            second.push(event(9), (1 << 30) + 1).await,
            Pushed::Dropped(DropReason::Oversized)
        );
        first.finish(true).await;
        second.finish(true).await;
        assert_eq!(shared.memory.used(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_over_the_memory_limit_goes_through_disk_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        // Memory holds 25 bytes; one event is 100.
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_bytes: 25,
                ..Limits::default()
            },
        );
        let sizes = [10, 10, 100, 10, 10];
        for (n, size) in sizes.iter().enumerate() {
            assert_eq!(q.push(event(n), *size).await, Pushed::Queued, "event {n}");
        }
        assert!(
            q.stats().spilling,
            "the big event (and those after it) went to disk"
        );
        for n in 0..sizes.len() {
            assert_eq!(pop(&q).await, n.to_string());
        }
        wait_until(&q, "memory mode", |s| !s.spilling && s.disk_len == 0).await;
        q.finish(true).await;
        assert_eq!((shared.disk.used(), shared.memory.used()), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn over_the_node_limits_is_accepted_alone_within_the_hub_limit() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_bytes: 25,
                disk_bytes: 50,
                when_full: WhenFull::DropNewest,
                ..Limits::default()
            },
        );
        assert_eq!(q.push(event(0), 10).await, Pushed::Queued); // memory
        // 100 bytes: over both node limits, but the disk is empty.
        assert_eq!(q.push(event(1), 100).await, Pushed::Queued);
        // With that on disk, the node's disk limit applies again.
        assert_eq!(
            q.push(event(2), 10).await,
            Pushed::Dropped(DropReason::Full)
        );
        assert_eq!(pop(&q).await, "0");
        assert_eq!(pop(&q).await, "1");
        wait_until(&q, "memory mode", |s| !s.spilling).await;
        assert_eq!(q.push(event(3), 10).await, Pushed::Queued);
        assert_eq!(pop(&q).await, "3");
        q.finish(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steady_stream_of_pushes_doesnt_hold_up_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared(dir.path(), 1 << 30, 0);
        // Two in memory at most, one event per write: everything else comes
        // back from disk, between the producer's writes.
        let q = queue(
            &shared,
            "n",
            Limits {
                memory_events: 2,
                disk_events: 1 << 20,
                disk_bytes: 1 << 30,
                write_batch: 1,
                ..Limits::default()
            },
        );
        // The producer keeps the writer busy until the consumer has had its
        // events (or far longer than a pop may wait).
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let producer = {
            let (q, done) = (q.clone(), done.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !done.load(Ordering::Relaxed) && n < 10_000_000 {
                    // A push may time out under load: the order still holds.
                    if q.push(event(n), SIZE).await == Pushed::Queued {
                        n += 1;
                    }
                }
                n
            })
        };
        for n in 0..10 {
            assert_eq!(pop(&q).await, n.to_string());
        }
        done.store(true, Ordering::Relaxed);
        assert!(producer.await.unwrap() >= 10);
        q.finish(true).await;
    }
}
