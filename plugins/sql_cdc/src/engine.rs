//! The changes as events, each one an event (`operations` pick which), up
//! to `max_in_flight` waiting for the hub's answer; a transaction counts as
//! handed on once the hub confirmed every event before its commit, so after
//! a restart (of the node, the hub or the database) what wasn't is sent
//! again: each change is sent at least once.
//!
//! - PostgreSQL: the publication and slot are made if missing, then the
//!   slot's changes stream in; commits are confirmed to the slot. Nothing
//!   is kept in the node's folder: the slot is the checkpoint.
//! - MySQL / MariaDB: the binary log is read as a replica (`server_id`)
//!   from the last position handed on, kept in the node's folder
//!   ([`STATE_FILE`]; written at most once a second, and when a run ends),
//!   or by the server or in the node's own tables in a database
//!   ([`CheckpointStore::Node`], the kit's node state: key `checkpoint`).
//!   A node without one starts at the binlog's end, saved at once.
//!
//! With `snapshot`, each table's rows are sent first (op `snapshot`), read
//! in chunks in primary-key order once the stream's start is fixed (the
//! slot made, the binlog position saved); then the stream follows from
//! that start, so changes made while the rows were read come again, after
//! them and in order. Which tables were read, and how far into the one
//! being read the hub confirmed, is kept in [`STATE_FILE`] (PostgreSQL
//! too), so a restart goes on where it stopped.

use crate::settings::{PositionMode, Settings};
use flwrs_plugin::plugin::core::Unconfirmed;
use flwrs_plugin::plugin::error::SourceError;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::cdc::{Op, TableColumns};
use flwrs_plugin_kit::sql::mysql::Mysql;
use flwrs_plugin_kit::sql::mysql::cdc::{self as binlog, Position};
use flwrs_plugin_kit::sql::postgres::Postgres;
use flwrs_plugin_kit::sql::postgres::cdc::{
    self, Change, Decoder, Frame, Item, Replication, Stream, lsn_text,
};
use flwrs_plugin_kit::state::node::NodeStore;
use flwrs_types::value::{Value, coerce_payload};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

/// The checkpoint in the node's folder: the binlog position (MySQL /
/// MariaDB) and the snapshot's progress.
pub const STATE_FILE: &str = ".flwrs-sql-cdc.json";
/// How often a MySQL / MariaDB server is asked for a heartbeat while it
/// has nothing to send; three missed: the connection is taken for dead.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// How often a moved MySQL / MariaDB checkpoint is written, at most.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// Where the checkpoint is kept.
#[derive(Clone)]
pub enum CheckpointStore {
    /// A file in the node's folder ([`STATE_FILE`]).
    File(PathBuf),
    /// The node's store (`server`, `database`).
    Node(std::sync::Arc<NodeStore>),
}

impl From<PathBuf> for CheckpointStore {
    fn from(path: PathBuf) -> Self {
        CheckpointStore::File(path)
    }
}

/// The node store's key of the checkpoint.
const CHECKPOINT_KEY: &str = "checkpoint";

fn store_error(e: flwrs_plugin_kit::state::node::NodeError) -> SourceError {
    SourceError::new(format!("the checkpoint's store: {}", e.message))
}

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

/// What waits for the hub, in the stream's order.
enum Pending<C> {
    Event(Ticket),
    /// A transaction's end: confirmed once everything before it is.
    Commit(C),
}

/// Where changes come from.
#[expect(clippy::large_enum_variant, reason = "one per node, made once")]
pub enum Source {
    Postgres {
        pg: Postgres,
        replication: Replication,
        slot: String,
        /// The snapshot's progress.
        state: CheckpointStore,
    },
    Mysql {
        my: Mysql,
        server_id: u32,
        /// The checkpoint.
        state: CheckpointStore,
    },
}

/// A change as either server describes it, for its event.
struct Row {
    op: Op,
    schema: String,
    table: String,
    lsn: String,
    commit_lsn: String,
    xid: Value,
    commit_time: pbjson_types::Timestamp,
    new: Option<Vec<(String, Value)>>,
    old: Option<Vec<(String, Value)>>,
    unchanged: Vec<String>,
    problems: Vec<String>,
}

impl From<Change> for Row {
    fn from(c: Change) -> Row {
        Row {
            op: c.op,
            schema: c.schema,
            table: c.table,
            lsn: lsn_text(c.lsn),
            commit_lsn: lsn_text(c.commit_lsn),
            xid: Value::U32(c.xid),
            commit_time: c.commit_time,
            new: c.new,
            old: c.old,
            unchanged: c.unchanged,
            problems: c.problems,
        }
    }
}

impl From<binlog::Change> for Row {
    fn from(c: binlog::Change) -> Row {
        Row {
            op: c.op,
            schema: c.schema,
            table: c.table,
            lsn: c.position.to_string(),
            commit_lsn: c.commit.to_string(),
            xid: Value::U64(c.xid),
            commit_time: c.commit_time,
            new: c.new,
            old: c.old,
            unchanged: c.unchanged,
            problems: c.problems,
        }
    }
}

/// The checkpoint as written.
#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
struct Saved {
    /// The server (and slot) it's about (a position on another one means
    /// nothing).
    server: String,
    /// MySQL / MariaDB: the binlog position handed on.
    #[serde(flatten)]
    position: Option<Position>,
    #[serde(default, skip_serializing_if = "Snapshot::is_empty")]
    snapshot: Snapshot,
}

/// How far the initial snapshot got.
#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
struct Snapshot {
    /// Tables read whole (`schema.table`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    done: Vec<String>,
    /// The table being read, and the key of its last row the hub confirmed
    /// (JSON values; none: from its start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reading: Option<Reading>,
}

impl Snapshot {
    fn is_empty(&self) -> bool {
        self.done.is_empty() && self.reading.is_none()
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Reading {
    table: String,
    after: Option<Vec<serde_json::Value>>,
}

/// A chunk's end in the snapshot, applied once its rows were confirmed.
struct Progress {
    table: String,
    after: Option<Vec<serde_json::Value>>,
    finished: bool,
}

/// What was handed on, and what was last written.
struct Checkpoint {
    store: CheckpointStore,
    state: Saved,
    written: Saved,
    at: Instant,
    /// The server the saved checkpoint is about, when it's another one
    /// (it's dropped, but where GTIDs carry it over: [`Checkpoint::moved`]).
    other: Option<String>,
}

impl Checkpoint {
    fn load(store: &CheckpointStore, server: &str) -> Result<Checkpoint, SourceError> {
        let bytes = match store {
            CheckpointStore::File(path) => std::fs::read(path).ok(),
            // Not read is no checkpoint here: a run fails rather than start
            // over.
            CheckpointStore::Node(node) => node.load(CHECKPOINT_KEY).map_err(store_error)?,
        };
        let saved = bytes.and_then(|b| serde_json::from_slice::<Saved>(&b).ok());
        let other = saved
            .as_ref()
            .filter(|s| s.server != server)
            .map(|s| s.server.clone());
        let state = saved.unwrap_or_else(|| Saved {
            server: server.to_string(),
            ..Saved::default()
        });
        let mut checkpoint = Checkpoint {
            store: store.clone(),
            written: state.clone(),
            state,
            at: Instant::now(),
            other,
        };
        checkpoint.moved(server, false);
        Ok(checkpoint)
    }

    /// When the checkpoint is another server's: carried over to `server`
    /// with `by_gtid` and a GTID position (the transactions are the same
    /// wherever they are), else dropped.
    fn moved(&mut self, server: &str, by_gtid: bool) {
        let Some(other) = self.other.take() else {
            return;
        };
        let gtid = self
            .state
            .position
            .as_ref()
            .is_some_and(|p| p.gtid.is_some());
        if by_gtid && gtid {
            log::info!("the saved checkpoint is {other}'s: going on on {server} by GTID");
            self.state.server = server.to_string();
        } else if by_gtid {
            log::info!("the saved checkpoint is {other}'s, without GTIDs: starting over");
            self.state = Saved {
                server: server.to_string(),
                ..Saved::default()
            };
        } else {
            // Kept for the caller to decide (by GTID or not).
            self.other = Some(other);
        }
    }

    /// Drops a checkpoint of another server.
    fn forget_other(&mut self, server: &str) {
        if let Some(other) = self.other.take() {
            log::info!("the saved checkpoint is {other}'s, not {server}'s: starting over");
            self.state = Saved {
                server: server.to_string(),
                ..Saved::default()
            };
        }
    }

    fn position(&self) -> Option<Position> {
        self.state.position.clone()
    }

    fn confirm(&mut self, position: Position) {
        self.state.position = Some(position);
    }

    fn progress(&mut self, p: Progress) {
        let snapshot = &mut self.state.snapshot;
        if p.finished {
            snapshot.reading = None;
            if !snapshot.done.contains(&p.table) {
                snapshot.done.push(p.table);
            }
        } else {
            snapshot.reading = Some(Reading {
                table: p.table,
                after: p.after,
            });
        }
    }

    /// Writes the checkpoint if it moved (`force`: now, else at most
    /// every [`SAVE_EVERY`]).
    fn save(&mut self, force: bool) -> Result<(), SourceError> {
        if self.state == self.written || (!force && self.at.elapsed() < SAVE_EVERY) {
            return Ok(());
        }
        let text = serde_json::to_vec(&self.state).expect("plain data");
        match &self.store {
            CheckpointStore::File(path) => {
                let tmp = path.with_extension("json.tmp");
                let write = || -> std::io::Result<()> {
                    use std::io::Write;
                    let mut f = std::fs::File::create(&tmp)?;
                    f.write_all(&text)?;
                    f.sync_all()?;
                    std::fs::rename(&tmp, path)
                };
                write().map_err(|e| {
                    SourceError::new(format!(
                        "the checkpoint couldn't be saved ({}): {e}",
                        path.display()
                    ))
                })?;
            }
            CheckpointStore::Node(node) => node
                .save(vec![(CHECKPOINT_KEY.into(), Some(text))])
                .map_err(store_error)?,
        }
        self.written = self.state.clone();
        self.at = Instant::now();
        Ok(())
    }
}

pub struct Engine {
    source: Source,
    settings: Settings,
    out: SchemaDefinition,
    /// Tables already warned about (not in the out schema, or with other
    /// columns).
    warned: parking_lot::Mutex<HashSet<String>>,
}

fn sql_error(e: SqlError) -> SourceError {
    SourceError::new(e.message)
}

fn checked_error(e: Result<Vec<String>, SqlError>) -> SourceError {
    match e {
        Ok(problems) => SourceError::new(problems.join("; ")),
        Err(e) => sql_error(e),
    }
}

/// Where the snapshot's rows are read.
#[derive(Clone, Copy)]
enum Reader<'a> {
    Postgres(&'a Postgres),
    Mysql(&'a Mysql),
}

impl Reader<'_> {
    async fn chunk(
        self,
        table: &TableColumns,
        after: Option<&[Value]>,
        limit: usize,
    ) -> Result<Vec<Vec<Value>>, SqlError> {
        match self {
            Reader::Postgres(pg) => cdc::read_chunk(pg, table, after, limit).await,
            Reader::Mysql(my) => binlog::read_chunk(my, table, after, limit).await,
        }
    }

    /// A snapshot row's transaction id (the type the server's events have).
    fn xid(self) -> Value {
        match self {
            Reader::Postgres(_) => Value::U32(0),
            Reader::Mysql(_) => Value::U64(0),
        }
    }
}

impl Engine {
    pub fn new(source: Source, settings: Settings, out: SchemaDefinition) -> Engine {
        Engine {
            source,
            settings,
            out,
            warned: parking_lot::Mutex::new(HashSet::new()),
        }
    }

    pub fn describe(&self) -> String {
        match &self.source {
            Source::Postgres { pg, slot, .. } => format!(
                "{} (publication {}, slot {})",
                pg.describe(),
                self.settings.publication,
                slot
            ),
            Source::Mysql { my, server_id, .. } => {
                format!("{} (binary log, as replica {server_id})", my.describe())
            }
        }
    }

    pub fn out_schema(&self) -> &SchemaDefinition {
        &self.out
    }

    pub async fn run(&self, out: &impl Output) -> Result<(), SourceError> {
        match &self.source {
            Source::Postgres {
                pg,
                replication,
                slot,
                state,
            } => self.run_postgres(pg, replication, slot, state, out).await,
            Source::Mysql {
                my,
                server_id,
                state,
            } => self.run_mysql(my, *server_id, state, out).await,
        }
    }

    async fn run_postgres(
        &self,
        pg: &Postgres,
        replication: &Replication,
        slot: &str,
        state: &CheckpointStore,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let notes = cdc::prepare(pg, slot, &self.settings.publication, &self.settings.tables)
            .await
            .map_err(|e| match e {
                Ok(problems) => SourceError::new(problems.join("; ")),
                Err(e) => sql_error(e),
            })?;
        for note in notes {
            log::info!("{note}");
        }
        if self.settings.snapshot {
            // The slot is made: what changes while the rows are read is
            // kept for the stream.
            let server = format!("{} slot {slot}", pg.describe());
            let mut checkpoint = Checkpoint::load(state, &server)?;
            checkpoint.forget_other(&server);
            let tables = cdc::tables(pg, &self.settings.publication, &self.settings.tables)
                .await
                .map_err(checked_error)?;
            self.snapshot(Reader::Postgres(pg), &tables, &mut checkpoint, out)
                .await?;
        }
        let mut stream = replication
            .start(slot, &self.settings.publication)
            .await
            .map_err(sql_error)?;
        log::info!("streaming changes from slot {slot}");
        let result = self.stream(pg, &mut stream, out).await;
        // What was confirmed is reported before the connection closes, so
        // the next stream starts right after it.
        stream.close().await;
        result
    }

    async fn run_mysql(
        &self,
        my: &Mysql,
        server_id: u32,
        state: &CheckpointStore,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let server = my.describe();
        let mut checkpoint = Checkpoint::load(state, server)?;
        let mode = self.settings.position;
        checkpoint.moved(server, mode != PositionMode::File);
        checkpoint.forget_other(server);
        let from = match checkpoint.position() {
            // A position saved without GTIDs: MariaDB says which they were.
            Some(mut p) if p.gtid.is_none() && mode != PositionMode::File => {
                p.gtid = binlog::gtid_at(my, &p).await.map_err(sql_error)?;
                p
            }
            Some(p) => p,
            None => {
                let p = binlog::current_position(my).await.map_err(sql_error)?;
                log::info!("no binlog position saved: starting at the binlog's end, {p}");
                checkpoint.confirm(p.clone());
                checkpoint.save(true)?;
                p
            }
        };
        if self.settings.snapshot {
            // The position is saved: the stream follows from before the
            // rows are read.
            let tables = binlog::tables(my, &self.settings.tables)
                .await
                .map_err(checked_error)?;
            self.snapshot(Reader::Mysql(my), &tables, &mut checkpoint, out)
                .await?;
        }
        let by_gtid = match mode {
            PositionMode::File => false,
            PositionMode::Auto => from.gtid.is_some(),
            PositionMode::Gtid => {
                if from.gtid.is_none() {
                    return Err(SourceError::new(
                        "position gtid: the server keeps no GTIDs (MySQL: gtid_mode = ON)",
                    ));
                }
                true
            }
        };
        let mut decoder =
            binlog::Decoder::new(my, &self.settings.tables, &from).map_err(SourceError::new)?;
        let mut stream = my
            .binlog(server_id, &from, HEARTBEAT, by_gtid)
            .await
            .map_err(sql_error)?;
        decoder.follow(&stream);
        match (&from.gtid, by_gtid) {
            (Some(g), true) => {
                log::info!("streaming the binlog after GTIDs {g} as replica {server_id}")
            }
            _ => log::info!("streaming the binlog from {from} as replica {server_id}"),
        }
        let result = self
            .stream_mysql(my, &mut stream, &mut decoder, &mut checkpoint, out)
            .await;
        stream.close().await;
        // What was handed on is written before the run ends, so the next
        // one starts right after it.
        checkpoint.save(true).and(result)
    }

    /// Sends the rows of the tables not read yet (op `snapshot`), chunk by
    /// chunk, noting each chunk once the hub confirmed its rows.
    async fn snapshot(
        &self,
        reader: Reader<'_>,
        tables: &[TableColumns],
        checkpoint: &mut Checkpoint,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let result = self.read_tables(reader, tables, checkpoint, out).await;
        checkpoint.save(true).and(result)
    }

    async fn read_tables(
        &self,
        reader: Reader<'_>,
        tables: &[TableColumns],
        checkpoint: &mut Checkpoint,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let mut queue: VecDeque<Pending<Progress>> = VecDeque::new();
        let mut events = 0usize;
        let chunk = self.settings.snapshot_chunk;
        for t in tables {
            let name = format!("{}.{}", t.schema, t.table);
            if checkpoint.state.snapshot.done.contains(&name) {
                continue;
            }
            // Where an earlier run's reading of it stopped.
            let mut after: Option<Vec<Value>> = match &checkpoint.state.snapshot.reading {
                Some(Reading {
                    table,
                    after: Some(after),
                }) if *table == name => Some(decode_key(t, after).map_err(|e| {
                    SourceError::new(format!("the snapshot's progress in {name}: {e}"))
                })?),
                _ => None,
            };
            if t.key.is_empty() {
                log::warn!(
                    "{name} has no primary key: its snapshot is read in one go, and again from its start after a restart"
                );
            }
            log::info!(
                "snapshot of {name}{}",
                if after.is_some() { ": going on" } else { "" }
            );
            let mut rows_sent = 0u64;
            loop {
                let rows = reader
                    .chunk(t, after.as_deref(), chunk)
                    .await
                    .map_err(sql_error)?;
                let finished = t.key.is_empty() || rows.len() < chunk;
                let last = rows.last().map(|r| t.key_of(r));
                let time = now();
                for row in rows {
                    let new: Vec<(String, Value)> =
                        t.columns.iter().map(|c| c.name.clone()).zip(row).collect();
                    let payload = self.payload(Row {
                        op: Op::Snapshot,
                        schema: t.schema.clone(),
                        table: t.table.clone(),
                        lsn: String::new(),
                        commit_lsn: String::new(),
                        xid: reader.xid(),
                        commit_time: time,
                        new: Some(new),
                        old: None,
                        unchanged: vec![],
                        problems: vec![],
                    })?;
                    let ticket = out.send(payload).await?;
                    queue.push_back(Pending::Event(ticket));
                    events += 1;
                    rows_sent += 1;
                    while events > self.settings.max_in_flight {
                        match queue.pop_front() {
                            Some(Pending::Commit(p)) => checkpoint.progress(p),
                            Some(Pending::Event(ticket)) => {
                                events -= 1;
                                settled(ticket.await)?;
                            }
                            None => break,
                        }
                    }
                    // Chunks the hub confirmed meanwhile.
                    while let Some(Pending::Commit(_)) = queue.front() {
                        if let Some(Pending::Commit(p)) = queue.pop_front() {
                            checkpoint.progress(p);
                        }
                    }
                    checkpoint.save(false)?;
                }
                let after_json = match &last {
                    Some(key) if !finished => Some(
                        key.iter()
                            .map(flwrs_types::json::to_json)
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| SourceError::new(format!("{name}'s key: {e}")))?,
                    ),
                    _ => None,
                };
                queue.push_back(Pending::Commit(Progress {
                    table: name.clone(),
                    after: after_json,
                    finished,
                }));
                if finished {
                    break;
                }
                after = last;
            }
            log::info!("snapshot of {name}: {rows_sent} rows sent");
        }
        // Every row confirmed before the stream starts.
        while let Some(item) = queue.pop_front() {
            match item {
                Pending::Commit(p) => checkpoint.progress(p),
                Pending::Event(ticket) => settled(ticket.await)?,
            }
        }
        Ok(())
    }

    async fn stream_mysql(
        &self,
        my: &Mysql,
        stream: &mut binlog::Stream,
        decoder: &mut binlog::Decoder,
        checkpoint: &mut Checkpoint,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let mut queue: VecDeque<Pending<Position>> = VecDeque::new();
        let mut events = 0usize;
        let mut tick = tokio::time::interval(SAVE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            while let Some(Pending::Commit(_)) = queue.front() {
                if let Some(Pending::Commit(p)) = queue.pop_front() {
                    checkpoint.confirm(p);
                }
            }
            checkpoint.save(false)?;
            let waiting = matches!(queue.front(), Some(Pending::Event(_)));
            tokio::select! {
                biased;
                answer = front(&mut queue), if waiting => {
                    queue.pop_front();
                    events -= 1;
                    settled(answer)?;
                }
                event = tokio::time::timeout(HEARTBEAT * 3, stream.next()) => {
                    let event = event
                        .map_err(|_| SourceError::new(format!(
                            "the server sent nothing for {} s (not even a heartbeat)",
                            (HEARTBEAT * 3).as_secs()
                        )))?
                        .map_err(sql_error)?
                        .ok_or_else(|| SourceError::new("the server ended the binlog stream"))?;
                    for item in decoder.decode(event, my).await.map_err(sql_error)? {
                        match item {
                            binlog::Item::Commit { position } => queue.push_back(Pending::Commit(position)),
                            binlog::Item::Change(change) => {
                                if !self.settings.operations.contains(&change.op) {
                                    continue;
                                }
                                let ticket = out.send(self.payload((*change).into())?).await?;
                                queue.push_back(Pending::Event(ticket));
                                events += 1;
                                while events > self.settings.max_in_flight {
                                    match queue.pop_front() {
                                        Some(Pending::Commit(p)) => checkpoint.confirm(p),
                                        Some(Pending::Event(ticket)) => {
                                            events -= 1;
                                            settled(ticket.await)?;
                                        }
                                        None => break,
                                    }
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {}
            }
        }
    }

    async fn stream(
        &self,
        pg: &Postgres,
        stream: &mut Stream,
        out: &impl Output,
    ) -> Result<(), SourceError> {
        let mut decoder = Decoder::default();
        let mut queue: VecDeque<Pending<u64>> = VecDeque::new();
        let mut events = 0usize;
        loop {
            // Everything before these commits was confirmed.
            while let Some(Pending::Commit(lsn)) = queue.front() {
                stream.confirm(*lsn);
                queue.pop_front();
            }
            let waiting = matches!(queue.front(), Some(Pending::Event(_)));
            tokio::select! {
                biased;
                answer = front(&mut queue), if waiting => {
                    queue.pop_front();
                    events -= 1;
                    settled(answer)?;
                }
                frame = stream.next() => match frame.map_err(sql_error)? {
                    Frame::KeepAlive { wal_end } => {
                        // Nothing of ours is in flight: the slot may move on.
                        if queue.is_empty() && !decoder.in_transaction() {
                            stream.confirm(wal_end);
                        }
                    }
                    Frame::Data { lsn, data } => {
                        let items = decoder.decode(lsn, data, pg).await.map_err(sql_error)?;
                        for item in items {
                            match item {
                                Item::Commit { end_lsn } => queue.push_back(Pending::Commit(end_lsn)),
                                Item::Relation { schema, table, columns } => {
                                    self.check_relation(&schema, &table, &columns)
                                }
                                Item::Change(change) => {
                                    if !self.settings.operations.contains(&change.op) {
                                        continue;
                                    }
                                    let ticket = out.send(self.payload(change.into())?).await?;
                                    queue.push_back(Pending::Event(ticket));
                                    events += 1;
                                    while events > self.settings.max_in_flight {
                                        match queue.pop_front() {
                                            Some(Pending::Commit(lsn)) => stream.confirm(lsn),
                                            Some(Pending::Event(ticket)) => {
                                                events -= 1;
                                                settled(ticket.await)?;
                                            }
                                            None => break,
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
            }
        }
    }

    /// The event of a change.
    fn payload(&self, change: Row) -> Result<PluginPayload, SourceError> {
        for problem in &change.problems {
            log::warn!("a value couldn't be read (sent as null): {problem}");
        }
        let nest = |row: Option<Vec<(String, Value)>>| match row {
            None => Value::Null,
            Some(row) => Value::Object(vec![(
                change.schema.clone(),
                Value::Object(vec![(change.table.clone(), Value::Object(row))]),
            )]),
        };
        let value = Value::Object(vec![
            ("op".into(), Value::String(change.op.name().into())),
            ("schema".into(), Value::String(change.schema.clone())),
            ("table".into(), Value::String(change.table.clone())),
            ("lsn".into(), Value::String(change.lsn)),
            ("commit_lsn".into(), Value::String(change.commit_lsn)),
            ("xid".into(), change.xid),
            ("commit_time".into(), Value::DateTime(change.commit_time)),
            ("new".into(), nest(change.new.clone())),
            ("old".into(), nest(change.old.clone())),
            (
                "unchanged".into(),
                Value::Array(change.unchanged.into_iter().map(Value::String).collect()),
            ),
        ]);
        coerce_payload(value, &self.out)
            .and_then(Value::into_payload)
            .map_err(|e| SourceError::new(format!("{}.{}: {e}", change.schema, change.table)))
    }

    /// Warns (once per table) when the stream's columns aren't the ones the
    /// node was configured with.
    fn check_relation(&self, schema: &str, table: &str, columns: &[String]) {
        let key = format!("{schema}.{table}");
        let configured = self
            .out
            .fields
            .iter()
            .find(|f| f.key == "new")
            .and_then(|f| f.object_fields.iter().find(|s| s.key == schema))
            .and_then(|s| s.object_fields.iter().find(|t| t.key == table))
            .map(|t| {
                t.object_fields
                    .iter()
                    .map(|c| c.key.clone())
                    .collect::<Vec<_>>()
            });
        let warning = match configured {
            None => Some(format!(
                "{key} isn't in the node's payload schema: its changes come without rows (configure the node again)"
            )),
            Some(known) => {
                let new: Vec<&String> = columns.iter().filter(|c| !known.contains(c)).collect();
                let gone: Vec<&String> = known.iter().filter(|c| !columns.contains(c)).collect();
                (!new.is_empty() || !gone.is_empty()).then(|| {
                    format!(
                        "{key}'s columns changed since the node was configured (new: {new:?}, gone: {gone:?}): configure it again"
                    )
                })
            }
        };
        if let Some(w) = warning
            && self.warned.lock().insert(key)
        {
            log::warn!("{w}");
        }
    }
}

/// Now, as an event's time.
fn now() -> pbjson_types::Timestamp {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    pbjson_types::Timestamp {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    }
}

/// A saved key's values, typed as the table's key columns.
fn decode_key(t: &TableColumns, after: &[serde_json::Value]) -> Result<Vec<Value>, String> {
    if after.len() != t.key.len() {
        return Err("the table's primary key changed".into());
    }
    t.key
        .iter()
        .zip(after)
        .map(|(k, v)| {
            let field = t
                .columns
                .iter()
                .find(|c| &c.name == k)
                .map(|c| &c.field)
                .ok_or_else(|| format!("key column {k} is gone"))?;
            flwrs_types::json::decode(v.to_string().as_bytes(), Some(field))
        })
        .collect()
}

/// The front event's answer (the ticket stays in the queue: cancel-safe).
async fn front<C>(queue: &mut VecDeque<Pending<C>>) -> Result<(), Unconfirmed> {
    match queue.front_mut() {
        Some(Pending::Event(ticket)) => ticket.as_mut().await,
        _ => std::future::pending().await,
    }
}

fn settled(answer: Result<(), Unconfirmed>) -> Result<(), SourceError> {
    match answer {
        Ok(()) => Ok(()),
        Err(Unconfirmed::Refused {
            reason,
            retry: false,
        }) => {
            log::warn!("the hub refused a change's event for good: {reason}");
            Ok(())
        }
        // The stream starts again from the last confirmed commit.
        Err(e) => Err(SourceError::new(format!("an event wasn't confirmed: {e}"))),
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
