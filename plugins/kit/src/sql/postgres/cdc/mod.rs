//! Change data capture (feature `sql-cdc`): Postgres logical replication
//! through a publication and a replication slot, `pgoutput` in binary.
//!
//! - [`Replication::start`]: a replication connection of our own ([`wire`]),
//!   streaming from the slot's confirmed position. A reader task passes the
//!   WAL data on ([`Stream::next`], cancel-safe); a writer task reports what
//!   the consumer confirmed ([`Stream::confirm`]) every second when it moved,
//!   at least every 10 s, and at once when the server asks, so a consumer
//!   held back (by the hub's credit) doesn't time the connection out.
//! - [`Decoder`]: the messages ([`pgoutput`]) as [`Change`]s, values decoded
//!   by their columns' types (the codec the other SQL plugins use; types that
//!   aren't built in looked up once on a pooled connection).
//! - Set-up and checks on a pooled connection: [`prepare`] (the publication
//!   and the slot, made when missing), [`tables`] (the published tables'
//!   columns, as fields), [`check_server`], [`drop_slot`].
//!
//! A slot keeps every change from its confirmed position on, so a consumer
//! confirms a transaction (its commit's end LSN) only once it has handed all
//! its changes on: after a restart the server sends again what wasn't
//! confirmed (at least once).

pub mod pgoutput;
mod wire;

use super::codec;
use super::{Postgres, error};
pub use crate::sql::cdc::{Checked, Op, TableColumns};
use crate::sql::dialect::{Dialect, Postgres as Pg};
use crate::sql::{Credentials, PostgresConfig, SqlError};
use bytes::{BufMut, Bytes, BytesMut};
use flwrs_types::value::Value;
use pgoutput::{Datum, Message, Tuple};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_postgres::types::Type;
use wire::{Reader, Target, server_error, write};

/// Microseconds from the Unix epoch to Postgres' (2000-01-01).
const PG_EPOCH_MICROS: i64 = 946_684_800_000_000;
/// WAL data waiting for the consumer at most (then the socket waits).
const BUFFER: usize = 1024;
/// A moved confirmation is reported at most this often…
const STATUS_MIN: Duration = Duration::from_secs(1);
/// …and the status at least this often (the server's `wal_sender_timeout`
/// is 60 s by default).
const STATUS_MAX: Duration = Duration::from_secs(10);

/// An LSN as Postgres writes it (`16/B374D848`).
pub fn lsn_text(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF)
}

/// A slot's or publication's name: what the plugin accepts (1 to 63
/// lowercase letters, digits and underscores: never quoted).
pub fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 63
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!(
            "{what} {name:?}: 1 to 63 lowercase letters, digits and underscores"
        ));
    }
    Ok(())
}

/// Replication connections to one server.
pub struct Replication {
    target: Target,
}

/// The stream's WAL data.
#[derive(Debug)]
pub enum Frame {
    /// A message ([`pgoutput::parse`]) and where it is in the WAL.
    Data { lsn: u64, data: Bytes },
    /// The server is alive; everything before `wal_end` was sent.
    KeepAlive { wal_end: u64 },
}

/// A running replication stream; dropping it closes the connection
/// ([`Stream::close`] reports the last confirmation first).
pub struct Stream {
    frames: mpsc::Receiver<Result<Frame, SqlError>>,
    confirmed: Arc<watch::Sender<u64>>,
    stop: Option<oneshot::Sender<()>>,
    writer: Option<tokio::task::JoinHandle<()>>,
    reader: tokio::task::JoinHandle<()>,
}

impl Replication {
    pub fn new(config: &PostgresConfig, credentials: &Credentials) -> Result<Self, SqlError> {
        Ok(Replication {
            target: Target::new(config, credentials)?,
        })
    }

    /// Streams `publication`'s changes from `slot`'s confirmed position.
    pub async fn start(&self, slot: &str, publication: &str) -> Result<Stream, SqlError> {
        check_name("slot", slot).map_err(SqlError::permanent)?;
        check_name("publication", publication).map_err(SqlError::permanent)?;
        let mut io = self.target.connect().await?;
        let sql = format!(
            "START_REPLICATION SLOT {slot} LOGICAL 0/0 (proto_version '1', publication_names '\"{publication}\"', binary 'true')"
        );
        let mut buf = BytesMut::new();
        postgres_protocol::message::frontend::query(&sql, &mut buf)
            .map_err(|e| SqlError::permanent(e.to_string()))?;
        write(&mut io, &buf).await?;
        let (read, mut write_half) = tokio::io::split(io);
        let mut reader = Reader::new(read);
        loop {
            let message = reader.read().await?;
            match message.tag {
                // CopyBothResponse: streaming.
                b'W' => break,
                b'E' => return Err(server_error(&message.body)),
                _ => {}
            }
        }
        let (frames_tx, frames) = mpsc::channel(BUFFER);
        let confirmed = Arc::new(watch::Sender::new(0u64));
        let ask = Arc::new(Notify::new());
        let reader = tokio::spawn(read_frames(reader, frames_tx.clone(), ask.clone()));
        let (stop_tx, stop) = oneshot::channel();
        let watch_rx = confirmed.subscribe();
        let writer = tokio::spawn(async move {
            if let Err(e) = write_status(&mut write_half, watch_rx, ask, stop).await {
                let _ = frames_tx.send(Err(e)).await;
            }
        });
        Ok(Stream {
            frames,
            confirmed,
            stop: Some(stop_tx),
            writer: Some(writer),
            reader,
        })
    }
}

impl Stream {
    /// The next WAL data (cancel-safe); an error once the stream broke.
    pub async fn next(&mut self) -> Result<Frame, SqlError> {
        match self.frames.recv().await {
            Some(frame) => frame,
            None => Err(SqlError::retryable("the replication stream ended")),
        }
    }

    /// Everything before `lsn` was handed on: the slot may forget it.
    pub fn confirm(&self, lsn: u64) {
        self.confirmed.send_if_modified(|c| {
            if lsn > *c {
                *c = lsn;
                true
            } else {
                false
            }
        });
    }

    /// Reports the last confirmation and closes the connection.
    pub async fn close(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(writer) = self.writer.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.reader.abort();
        if let Some(writer) = &self.writer {
            writer.abort();
        }
    }
}

async fn read_frames<R: tokio::io::AsyncRead + Unpin>(
    mut reader: Reader<R>,
    tx: mpsc::Sender<Result<Frame, SqlError>>,
    ask: Arc<Notify>,
) {
    loop {
        let frame = match reader.read().await {
            Ok(m) => match m.tag {
                b'd' => match copy_data(m.body, &ask) {
                    Ok(Some(frame)) => Ok(frame),
                    Ok(None) => continue,
                    Err(e) => Err(e),
                },
                b'E' => Err(server_error(&m.body)),
                b'c' => Err(SqlError::retryable(
                    "the server ended the replication stream",
                )),
                _ => continue,
            },
            Err(e) => Err(e),
        };
        let end = frame.is_err();
        if tx.send(frame).await.is_err() || end {
            return;
        }
    }
}

fn copy_data(mut body: Bytes, ask: &Notify) -> Result<Option<Frame>, SqlError> {
    use bytes::Buf;
    let short = || SqlError::permanent("the replication stream: a message cut short");
    if body.is_empty() {
        return Err(short());
    }
    match body.get_u8() {
        b'w' => {
            if body.len() < 24 {
                return Err(short());
            }
            let lsn = body.get_u64();
            let _wal_end = body.get_u64();
            let _send_time = body.get_i64();
            Ok(Some(Frame::Data { lsn, data: body }))
        }
        b'k' => {
            if body.len() < 17 {
                return Err(short());
            }
            let wal_end = body.get_u64();
            let _send_time = body.get_i64();
            if body.get_u8() == 1 {
                ask.notify_one();
            }
            Ok(Some(Frame::KeepAlive { wal_end }))
        }
        _ => Ok(None),
    }
}

/// Standby status updates: what's confirmed as written, flushed and
/// applied.
async fn write_status<W: tokio::io::AsyncWrite + Unpin>(
    io: &mut W,
    mut confirmed: watch::Receiver<u64>,
    ask: Arc<Notify>,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), SqlError> {
    let mut sent_at = Instant::now();
    let mut sent = 0u64;
    let mut tick = tokio::time::interval(STATUS_MIN);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let now_asked = tokio::select! {
            _ = tick.tick() => false,
            _ = ask.notified() => true,
            _ = &mut stop => {
                let lsn = *confirmed.borrow_and_update();
                send_status(io, lsn).await?;
                let mut buf = BytesMut::new();
                postgres_protocol::message::frontend::copy_done(&mut buf);
                postgres_protocol::message::frontend::terminate(&mut buf);
                let _ = write(io, &buf).await;
                return Ok(());
            }
        };
        let lsn = *confirmed.borrow_and_update();
        let due = now_asked
            || sent_at.elapsed() >= STATUS_MAX
            || (lsn != sent && sent_at.elapsed() >= STATUS_MIN);
        if due {
            send_status(io, lsn).await?;
            sent = lsn;
            sent_at = Instant::now();
        }
    }
}

async fn send_status<W: tokio::io::AsyncWrite + Unpin>(
    io: &mut W,
    lsn: u64,
) -> Result<(), SqlError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
        - PG_EPOCH_MICROS;
    let mut body = BytesMut::with_capacity(34);
    body.put_u8(b'r');
    body.put_u64(lsn);
    body.put_u64(lsn);
    body.put_u64(lsn);
    body.put_i64(now);
    body.put_u8(0);
    let mut buf = BytesMut::new();
    postgres_protocol::message::frontend::CopyData::new(body.freeze())
        .map_err(|e| SqlError::permanent(e.to_string()))?
        .write(&mut buf);
    write(io, &buf).await
}

/// A row's change (or a table's truncation), with its transaction's.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub op: Op,
    pub schema: String,
    pub table: String,
    /// The change's place in the WAL.
    pub lsn: u64,
    /// Its transaction's commit LSN, id and time.
    pub commit_lsn: u64,
    pub xid: u32,
    pub commit_time: pbjson_types::Timestamp,
    /// The row after an insert or update, by column.
    pub new: Option<Vec<(String, Value)>>,
    /// The row before an update or delete: its key columns (the others
    /// null) or, with REPLICA IDENTITY FULL, all of them; updates have it
    /// only when the key changed or with FULL.
    pub old: Option<Vec<(String, Value)>>,
    /// Columns whose values weren't sent because they didn't change
    /// (TOASTed): null in `new`.
    pub unchanged: Vec<String>,
    /// Values that couldn't be decoded (left null).
    pub problems: Vec<String>,
}

/// What the stream's messages say.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Change(Change),
    /// A transaction ended: once its changes were handed on, `end_lsn`
    /// may be confirmed.
    Commit {
        end_lsn: u64,
    },
    /// A table's columns as the stream sends them (before its first
    /// change, and after they changed).
    Relation {
        schema: String,
        table: String,
        columns: Vec<String>,
    },
}

/// A table as the stream described it.
struct Table {
    schema: String,
    name: String,
    columns: Vec<(String, Type)>,
}

struct Tx {
    final_lsn: u64,
    commit_time: i64,
    xid: u32,
}

/// Turns the stream's messages into [`Item`]s.
#[derive(Default)]
pub struct Decoder {
    tables: HashMap<u32, Table>,
    types: HashMap<u32, Type>,
    tx: Option<Tx>,
}

impl Decoder {
    /// Inside a transaction (between its begin and commit).
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }

    /// The items of a message at `lsn` (`pg`: types that aren't built in
    /// are looked up there).
    pub async fn decode(
        &mut self,
        lsn: u64,
        data: Bytes,
        pg: &Postgres,
    ) -> Result<Vec<Item>, SqlError> {
        let message = pgoutput::parse(data).map_err(SqlError::permanent)?;
        Ok(match message {
            Message::Begin {
                final_lsn,
                commit_time,
                xid,
            } => {
                self.tx = Some(Tx {
                    final_lsn,
                    commit_time,
                    xid,
                });
                vec![]
            }
            Message::Commit { end_lsn, .. } => {
                self.tx = None;
                vec![Item::Commit { end_lsn }]
            }
            Message::Relation(r) => {
                let mut columns = vec![];
                for c in &r.columns {
                    columns.push((c.name.clone(), self.type_of(c.type_oid, pg).await?));
                }
                let schema = if r.namespace.is_empty() {
                    "pg_catalog".to_string()
                } else {
                    r.namespace
                };
                let item = Item::Relation {
                    schema: schema.clone(),
                    table: r.name.clone(),
                    columns: columns.iter().map(|(n, _)| n.clone()).collect(),
                };
                self.tables.insert(
                    r.id,
                    Table {
                        schema,
                        name: r.name,
                        columns,
                    },
                );
                vec![item]
            }
            Message::Insert { relation, new } => {
                vec![Item::Change(self.change(
                    Op::Insert,
                    relation,
                    lsn,
                    Some(&new),
                    None,
                )?)]
            }
            Message::Update { relation, old, new } => vec![Item::Change(self.change(
                Op::Update,
                relation,
                lsn,
                Some(&new),
                old.as_ref().map(|o| o.tuple()),
            )?)],
            Message::Delete { relation, old } => vec![Item::Change(self.change(
                Op::Delete,
                relation,
                lsn,
                None,
                Some(old.tuple()),
            )?)],
            Message::Truncate { relations, .. } => relations
                .into_iter()
                .map(|r| {
                    self.change(Op::Truncate, r, lsn, None, None)
                        .map(Item::Change)
                })
                .collect::<Result<_, _>>()?,
            Message::Type { .. }
            | Message::Origin { .. }
            | Message::Logical { .. }
            | Message::Other(_) => vec![],
        })
    }

    fn change(
        &self,
        op: Op,
        relation: u32,
        lsn: u64,
        new: Option<&Tuple>,
        old: Option<&Tuple>,
    ) -> Result<Change, SqlError> {
        let table = self.tables.get(&relation).ok_or_else(|| {
            SqlError::permanent(format!(
                "the replication stream: a change of relation {relation} before its description"
            ))
        })?;
        let tx = self.tx.as_ref().ok_or_else(|| {
            SqlError::permanent("the replication stream: a change outside a transaction")
        })?;
        let mut unchanged = vec![];
        let mut problems = vec![];
        let mut row = |tuple: &Tuple, unchanged: &mut Vec<String>| -> Vec<(String, Value)> {
            table
                .columns
                .iter()
                .zip(tuple)
                .map(|((name, ty), datum)| {
                    let value = match datum {
                        Datum::Null => Value::Null,
                        Datum::Unchanged => {
                            unchanged.push(name.clone());
                            Value::Null
                        }
                        Datum::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
                        Datum::Binary(b) => codec::decode(ty, b).unwrap_or_else(|e| {
                            problems.push(format!(
                                "{}.{}.{name} ({}): {e}",
                                table.schema,
                                table.name,
                                ty.name()
                            ));
                            Value::Null
                        }),
                    };
                    (name.clone(), value)
                })
                .collect()
        };
        let new = new.map(|t| row(t, &mut unchanged));
        let old = old.map(|t| row(t, &mut vec![]));
        let micros = tx.commit_time + PG_EPOCH_MICROS;
        Ok(Change {
            op,
            schema: table.schema.clone(),
            table: table.name.clone(),
            lsn,
            commit_lsn: tx.final_lsn,
            xid: tx.xid,
            commit_time: pbjson_types::Timestamp {
                seconds: micros.div_euclid(1_000_000),
                nanos: (micros.rem_euclid(1_000_000) * 1_000) as i32,
            },
            new,
            old,
            unchanged,
            problems,
        })
    }

    async fn type_of(&mut self, oid: u32, pg: &Postgres) -> Result<Type, SqlError> {
        if let Some(t) = Type::from_oid(oid).or_else(|| self.types.get(&oid).cloned()) {
            return Ok(t);
        }
        let client = pg.client().await?;
        let row = client
            .query_one("SELECT format_type($1::oid, NULL)", &[&oid])
            .await
            .map_err(|e| error(&e))?;
        let name: String = row.get(0);
        let statement = client
            .prepare(&format!("SELECT NULL::{name}"))
            .await
            .map_err(|e| error(&e))?;
        let ty = statement.columns()[0].type_().clone();
        self.types.insert(oid, ty.clone());
        Ok(ty)
    }
}

/// Whether the server can stream to this user: problems if not.
pub async fn check_server(pg: &Postgres) -> Result<Vec<String>, SqlError> {
    let client = pg.client().await?;
    let row = client
        .query_one(
            "SELECT current_setting('wal_level'), current_setting('server_version_num')::int, \
             (SELECT rolreplication OR rolsuper FROM pg_roles WHERE rolname = current_user)",
            &[],
        )
        .await
        .map_err(|e| error(&e))?;
    let wal_level: String = row.get(0);
    let version: i32 = row.get(1);
    let replication: Option<bool> = row.get(2);
    let mut problems = vec![];
    if wal_level != "logical" {
        problems.push(format!(
            "the server's wal_level is {wal_level}: logical replication needs wal_level = logical (postgresql.conf, then a restart)"
        ));
    }
    if version < 140_000 {
        problems
            .push("logical replication in the binary format needs PostgreSQL 14 or newer".into());
    }
    if replication != Some(true) {
        problems.push(
            "the user may not stream changes: give it the REPLICATION attribute (ALTER ROLE … REPLICATION)"
                .into(),
        );
    }
    Ok(problems)
}

/// The publication's tables (or, before it exists, `tables`), each with
/// the columns the stream sends.
pub async fn tables(
    pg: &Postgres,
    publication: &str,
    tables: &[String],
) -> Checked<Vec<TableColumns>> {
    let client = pg.client().await.map_err(Err)?;
    let db = |e: tokio_postgres::Error| {
        let e = error(&e);
        if e.retryable {
            Err(e)
        } else {
            Ok(vec![e.message])
        }
    };
    let exists = !client
        .query(
            "SELECT 1 FROM pg_publication WHERE pubname = $1",
            &[&publication],
        )
        .await
        .map_err(db)?
        .is_empty();
    // (schema, table, the publication's column list if it has one)
    let mut listed: Vec<(String, String, Option<Vec<String>>)> = vec![];
    if exists {
        let rows = match client
            .query(
                "SELECT schemaname::text, tablename::text, attnames::text[] FROM pg_publication_tables WHERE pubname = $1 ORDER BY 1, 2",
                &[&publication],
            )
            .await
        {
            Ok(rows) => rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect(),
            // Before PostgreSQL 15: no column lists.
            Err(e) if e.code().is_some_and(|c| c.code() == "42703") => client
                .query(
                    "SELECT schemaname::text, tablename::text FROM pg_publication_tables WHERE pubname = $1 ORDER BY 1, 2",
                    &[&publication],
                )
                .await
                .map_err(db)?
                .iter()
                .map(|r| (r.get(0), r.get(1), None))
                .collect(),
            Err(e) => return Err(db(e)),
        };
        listed = rows;
        if listed.is_empty() {
            return Err(Ok(vec![format!(
                "publication {publication:?} has no tables"
            )]));
        }
    } else if tables.is_empty() {
        return Err(Ok(vec![format!(
            "publication {publication:?} doesn't exist: list its tables (it's made with them), or create it (CREATE PUBLICATION {publication} FOR TABLE …)"
        )]));
    } else {
        let mut problems = vec![];
        for t in tables {
            let quoted = match Pg.table(t) {
                Ok(q) => q,
                Err(e) => {
                    problems.push(format!("tables: {e}"));
                    continue;
                }
            };
            match client
                .query_one(
                    "SELECT n.nspname::text, c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = $1::text::regclass",
                    &[&quoted],
                )
                .await
            {
                Ok(row) => listed.push((row.get(0), row.get(1), None)),
                Err(e) if e.as_db_error().is_some() && !error(&e).retryable => {
                    problems.push(format!("tables: {t:?}: {}", error(&e).message))
                }
                Err(e) => return Err(Err(error(&e))),
            }
        }
        if !problems.is_empty() {
            return Err(Ok(problems));
        }
    }
    let mut out = vec![];
    let mut problems = vec![];
    for (schema, table, only) in listed {
        let quoted = format!("{}.{}", Pg.quote(&schema), Pg.quote(&table));
        let names: Vec<String> = client
            .query(
                "SELECT attname::text FROM pg_attribute WHERE attrelid = $1::text::regclass AND attnum > 0 AND NOT attisdropped AND attgenerated = '' ORDER BY attnum",
                &[&quoted],
            )
            .await
            .map_err(db)?
            .iter()
            .map(|r| r.get::<_, String>(0))
            .filter(|n| only.as_ref().is_none_or(|o| o.contains(n)))
            .collect();
        if names.is_empty() {
            problems.push(format!("{schema}.{table} has no columns to stream"));
            continue;
        }
        let sql = format!(
            "SELECT {} FROM {quoted}",
            names
                .iter()
                .map(|n| Pg.quote(n))
                .collect::<Vec<_>>()
                .join(", ")
        );
        // The primary key's columns, in the key's order.
        let key: Vec<String> = client
            .query(
                "SELECT a.attname::text FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                 WHERE i.indrelid = $1::text::regclass AND i.indisprimary ORDER BY array_position(i.indkey, a.attnum)",
                &[&quoted],
            )
            .await
            .map_err(db)?
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect();
        // A key the publication's column list leaves out can't be paged by.
        let key = if key.iter().all(|k| names.contains(k)) {
            key
        } else {
            vec![]
        };
        match super::describe(&client, &sql).await {
            Ok(described) => out.push(TableColumns {
                schema,
                table,
                columns: described.columns,
                key,
            }),
            Err(Ok(p)) => problems.extend(p.into_iter().map(|m| format!("{schema}.{table}: {m}"))),
            Err(Err(e)) => return Err(Err(e)),
        }
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(Ok(problems))
    }
}

/// Makes what's missing: the publication (with `tables`) and the slot
/// (`pgoutput`, in this database). Notes what it made; problems if what's
/// there doesn't fit.
pub async fn prepare(
    pg: &Postgres,
    slot: &str,
    publication: &str,
    tables: &[String],
) -> Checked<Vec<String>> {
    check_name("slot", slot).map_err(|e| Ok(vec![e]))?;
    check_name("publication", publication).map_err(|e| Ok(vec![e]))?;
    let client = pg.client().await.map_err(Err)?;
    let db = |e: tokio_postgres::Error| {
        let e = error(&e);
        if e.retryable {
            Err(e)
        } else {
            Ok(vec![e.message])
        }
    };
    let mut notes = vec![];
    let exists = !client
        .query(
            "SELECT 1 FROM pg_publication WHERE pubname = $1",
            &[&publication],
        )
        .await
        .map_err(db)?
        .is_empty();
    if !exists {
        if tables.is_empty() {
            return Err(Ok(vec![format!(
                "publication {publication:?} doesn't exist: list its tables (it's made with them), or create it"
            )]));
        }
        let list = tables
            .iter()
            .map(|t| Pg.table(t))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Ok(vec![format!("tables: {e}")]))?;
        match client
            .batch_execute(&format!(
                "CREATE PUBLICATION {publication} FOR TABLE {}",
                list.join(", ")
            ))
            .await
        {
            Ok(()) => notes.push(format!(
                "made publication {publication} for {}",
                tables.join(", ")
            )),
            // Made meanwhile by someone else.
            Err(e) if e.code().is_some_and(|c| c.code() == "42710") => {}
            Err(e) => return Err(db(e)),
        }
    }
    let rows = client
        .query(
            "SELECT slot_type::text, plugin::text, database = current_database() FROM pg_replication_slots WHERE slot_name = $1",
            &[&slot],
        )
        .await
        .map_err(db)?;
    match rows.first() {
        Some(row) => {
            let kind: String = row.get(0);
            let plugin: Option<String> = row.get(1);
            let here: Option<bool> = row.get(2);
            if kind != "logical" || plugin.as_deref() != Some("pgoutput") || here != Some(true) {
                return Err(Ok(vec![format!(
                    "slot {slot:?} is a {kind} slot{}{}: this plugin needs a logical pgoutput slot in this database (name another one)",
                    plugin.map(|p| format!(" of {p}")).unwrap_or_default(),
                    if here == Some(true) { "" } else { " of another database" },
                )]));
            }
        }
        None => match client
            .query("SELECT pg_create_logical_replication_slot($1, 'pgoutput')", &[&slot])
            .await
        {
            Ok(_) => notes.push(format!(
                "made replication slot {slot}: changes from now on are kept for it (drop it once the node is gone: SELECT pg_drop_replication_slot('{slot}'))"
            )),
            Err(e) if e.code().is_some_and(|c| c.code() == "42710") => {}
            Err(e) => return Err(db(e)),
        },
    }
    Ok(notes)
}

/// Drops `slot` (waiting up to `wait` while a session still holds it).
pub async fn drop_slot(pg: &Postgres, slot: &str, wait: Duration) -> Result<(), SqlError> {
    let deadline = Instant::now() + wait;
    loop {
        let client = pg.client().await?;
        match client
            .query(
                "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = $1",
                &[&slot],
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) if error(&e).retryable && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(error(&e)),
        }
    }
}

#[cfg(test)]
mod tests;

/// A chunk of `table`'s rows in key order, after the row with the key
/// values `after` (an initial snapshot; see [`TableColumns::chunk_sql`]).
pub async fn read_chunk(
    pg: &Postgres,
    table: &TableColumns,
    after: Option<&[Value]>,
    limit: usize,
) -> Result<Vec<Vec<Value>>, SqlError> {
    let sql = table.chunk_sql(&Pg, |i| format!("${}", i + 1), after.is_some(), limit);
    let params: Vec<codec::Param> = after
        .unwrap_or_default()
        .iter()
        .cloned()
        .map(codec::Param)
        .collect();
    let client = pg.client().await?;
    super::query(&client, &sql, &params).await
}
