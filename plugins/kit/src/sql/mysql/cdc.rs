//! Change data capture from MySQL / MariaDB (feature `sql-mysql-cdc`): the
//! server's binary log, read as a replica reads it.
//!
//! - [`Mysql::binlog`]: a connection of its own registered as a replica
//!   (a `server_id` of its own), streaming from a [`Position`] (a binlog
//!   file and an offset in it), with heartbeats asked for, so a dead
//!   connection is noticed ([`Stream::next`], cancel-safe).
//! - [`Decoder`]: the row events of the streamed tables as [`Change`]s,
//!   held until their transaction's commit, then handed on with it
//!   ([`Item::Commit`]: the position after the commit, where a stream may
//!   start again). Values are read as the columns' fields, as the other SQL
//!   plugins read them; the binlog's own forms (TIMESTAMP as seconds, ENUM
//!   and SET as numbers, YEAR as text, signedness only with row metadata)
//!   are turned into those first, by the table's description.
//! - Set-up and checks on a pooled connection: [`current_position`] (where
//!   a new stream starts), [`tables`] (the streamed tables' columns, as
//!   fields), [`check_server`].
//!
//! The server keeps nothing for a replica: the consumer keeps the position
//! of the last commit it handed on and starts from it again (at least
//! once). A position whose file the server has purged can't be streamed
//! from.

use super::{Mysql, error};
use crate::sql::SqlError;
use crate::sql::cdc::{Checked, Op, TableColumns};
use crate::sql::columns::Column;
use crate::sql::dialect::{Dialect, Mysql as My};
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::value::Value;
use futures_util::StreamExt;
use mysql_async::Column as RowColumn;
use mysql_async::binlog::events::{Event, EventData, RowsEventData, TableMapEvent};
use mysql_async::binlog::jsondiff::JsonDiffOperation;
use mysql_async::binlog::value::BinlogValue;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::Queryable;
use mysql_async::{BinlogStream, BinlogStreamRequest};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// A place in the binary log: a file, and the offset of the next event in
/// it; with the transactions the server had there (GTIDs, in its own text
/// form), when it has GTIDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub file: String,
    pub pos: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gtid: Option<String>,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.pos)
    }
}

/// A row's change (or a table's truncation), with its transaction's.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub op: Op,
    /// The table's database.
    pub schema: String,
    pub table: String,
    /// Where its event ends in the binlog.
    pub position: Position,
    /// Where its transaction's commit ends (a stream may start there).
    pub commit: Position,
    /// Its transaction's XID (0 for a commit without one: a statement on a
    /// table that isn't transactional, a TRUNCATE).
    pub xid: u64,
    pub commit_time: pbjson_types::Timestamp,
    /// The row after an insert or update, by column.
    pub new: Option<Vec<(String, Value)>>,
    /// The row before an update or delete (`binlog_row_image = FULL`: all
    /// of it; `MINIMAL`: its key, the others null).
    pub old: Option<Vec<(String, Value)>>,
    /// Columns an update didn't send (`binlog_row_image` other than
    /// `FULL`): null in `new`.
    pub unchanged: Vec<String>,
    /// Values that couldn't be read (left null).
    pub problems: Vec<String>,
}

/// What the stream's events say.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Change(Box<Change>),
    /// A transaction ended (or a statement outside one): once everything
    /// before was handed on, a stream may start at `position`.
    Commit {
        position: Position,
    },
}

/// A table's column as the decoder reads it.
#[derive(Debug, Clone)]
struct ColumnInfo {
    name: String,
    field: FieldDefinition,
    unsigned: bool,
    /// An ENUM's or SET's values, in order.
    values: Vec<String>,
}

#[derive(Debug)]
struct TableInfo {
    columns: Vec<ColumnInfo>,
}

impl TableInfo {
    fn find(&self, name: &str) -> Option<(usize, &ColumnInfo)> {
        // Without row metadata the binlog names columns `@<index>`.
        if let Some(i) = name.strip_prefix('@').and_then(|i| i.parse::<usize>().ok()) {
            return self.columns.get(i).map(|c| (i, c));
        }
        self.columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == name)
    }
}

/// The binary log, as streamed ([`Mysql::binlog`]).
pub struct Stream {
    inner: BinlogStream,
    mariadb: bool,
    /// MariaDB with checksums: the artificial rotate a stream starts with
    /// carries one after the file's name.
    rotate_checksum: bool,
}

impl Stream {
    /// The next event (`None`: the server ended the stream). Cancel-safe.
    pub async fn next(&mut self) -> Result<Option<Event>, SqlError> {
        self.inner.next().await.transpose().map_err(|e| error(&e))
    }

    pub async fn close(self) {
        let _ = self.inner.close().await;
    }
}

impl Mysql {
    /// Streams the binary log from `from`, as replica `server_id` (unique
    /// among the server's replicas: a second one with the same id makes the
    /// server drop the first), with a heartbeat every `heartbeat` while
    /// nothing else comes.
    pub async fn binlog(
        &self,
        server_id: u32,
        from: &Position,
        heartbeat: Duration,
        by_gtid: bool,
    ) -> Result<Stream, SqlError> {
        let mut conn = self.unpooled().await?;
        conn.query_drop(format!(
            "SET @master_heartbeat_period = {}",
            heartbeat.as_nanos()
        ))
        .await
        .map_err(|e| error(&e))?;
        let version: String = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(|e| error(&e))?
            .unwrap_or_default();
        let mariadb = version.to_ascii_lowercase().contains("mariadb");
        let mut rotate_checksum = false;
        if mariadb {
            // GTID events as they are (not turned into BEGIN queries), and
            // a GTID start.
            conn.query_drop("SET @mariadb_slave_capability = 4")
                .await
                .map_err(|e| error(&e))?;
            let checksum: Option<String> = conn
                .query_first("SELECT @@GLOBAL.binlog_checksum")
                .await
                .map_err(|e| error(&e))?;
            rotate_checksum = checksum.is_some_and(|c| !c.eq_ignore_ascii_case("NONE"));
        }
        let gtid = match (by_gtid, &from.gtid) {
            (false, _) => None,
            (true, Some(g)) => Some(gtid::Gtids::parse(g, mariadb).map_err(SqlError::permanent)?),
            (true, None) => {
                return Err(SqlError::permanent(
                    "no GTID position to start from (the server had GTIDs off)",
                ));
            }
        };
        let sources = gtid.as_ref().map(|g| g.mysql_sources()).unwrap_or_default();
        let request = match &gtid {
            None => BinlogStreamRequest::new(server_id)
                .with_filename(from.file.as_bytes())
                .with_pos(from.pos),
            Some(g @ gtid::Gtids::Mariadb(_)) => {
                conn.exec_drop("SET @slave_connect_state = ?", (g.to_string(),))
                    .await
                    .map_err(|e| error(&e))?;
                conn.query_drop(
                    "SET @slave_gtid_strict_mode = 0, @slave_gtid_ignore_duplicates = 0",
                )
                .await
                .map_err(|e| error(&e))?;
                BinlogStreamRequest::new(server_id).with_pos(4)
            }
            Some(gtid::Gtids::Mysql(_)) => {
                let sids = sources
                    .iter()
                    .map(|s| s.parse::<mysql_async::Sid<'static>>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| SqlError::permanent(format!("a GTID set: {e}")))?;
                BinlogStreamRequest::new(server_id)
                    .with_gtid()
                    .with_gtid_set(sids)
                    .with_pos(4)
            }
        };
        let inner = conn
            .get_binlog_stream(request)
            .await
            .map_err(|e| error(&e))?;
        Ok(Stream {
            inner,
            mariadb,
            rotate_checksum,
        })
    }
}

/// The end of the binary log: where a new stream starts.
pub async fn current_position(my: &Mysql) -> Result<Position, SqlError> {
    let mut conn = my.conn().await?;
    // MySQL 8.2 renamed it; MariaDB and older MySQL know the first name.
    let row: Option<mysql_async::Row> = match conn.query_first("SHOW BINARY LOG STATUS").await {
        Ok(row) => row,
        Err(mysql_async::Error::Server(e)) if e.code == 1064 => conn
            .query_first("SHOW MASTER STATUS")
            .await
            .map_err(|e| error(&e))?,
        Err(e) => return Err(error(&e)),
    };
    let Some(row) = row else {
        return Err(SqlError::permanent(
            "the server keeps no binary log (log_bin is off)",
        ));
    };
    let file: Option<String> = row.get(0);
    let pos: Option<u64> = row.get(1);
    // MySQL: Executed_Gtid_Set (empty with GTIDs off).
    let executed: Option<String> = if row.len() > 4 { row.get(4) } else { None };
    drop(conn);
    match (file, pos) {
        (Some(file), Some(pos)) => {
            let mut p = Position {
                file,
                pos,
                gtid: None,
            };
            p.gtid = match executed {
                Some(set) if !set.trim().is_empty() => Some(
                    gtid::Gtids::parse_mysql(&set)
                        .map_err(SqlError::permanent)?
                        .to_string(),
                ),
                Some(_) => None,
                None => gtid_at(my, &p).await?,
            };
            Ok(p)
        }
        _ => Err(SqlError::permanent(
            "the server's binary log status couldn't be read",
        )),
    }
}

/// MariaDB: the GTID position at a binlog position (`BINLOG_GTID_POS`);
/// MySQL can't say (none).
pub async fn gtid_at(my: &Mysql, at: &Position) -> Result<Option<String>, SqlError> {
    let mut conn = my.conn().await?;
    let version: String = conn
        .query_first("SELECT VERSION()")
        .await
        .map_err(|e| error(&e))?
        .unwrap_or_default();
    if !version.to_ascii_lowercase().contains("mariadb") {
        return Ok(None);
    }
    let pos: Option<Option<String>> = conn
        .exec_first("SELECT BINLOG_GTID_POS(?, ?)", (&at.file, at.pos))
        .await
        .map_err(|e| error(&e))?;
    Ok(pos.flatten())
}

/// Whether the server keeps GTIDs (MariaDB always; MySQL with
/// `gtid_mode = ON`).
pub async fn has_gtids(my: &Mysql) -> Result<bool, SqlError> {
    let mut conn = my.conn().await?;
    let version: String = conn
        .query_first("SELECT VERSION()")
        .await
        .map_err(|e| error(&e))?
        .unwrap_or_default();
    if version.to_ascii_lowercase().contains("mariadb") {
        return Ok(true);
    }
    let mode: Option<String> = conn
        .query_first("SELECT @@GLOBAL.gtid_mode")
        .await
        .map_err(|e| error(&e))?;
    Ok(mode.is_some_and(|m| m.eq_ignore_ascii_case("ON")))
}

/// Whether the server can stream to this user: (problems, warnings).
pub async fn check_server(my: &Mysql) -> Result<(Vec<String>, Vec<String>), SqlError> {
    let mut conn = my.conn().await?;
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_first("SELECT @@log_bin, @@binlog_format, @@binlog_row_image")
        .await
        .map_err(|e| error(&e))?;
    let (log_bin, format, image) = row.unwrap_or_default();
    let mut problems = vec![];
    let mut warnings = vec![];
    if !matches!(log_bin.as_deref(), Some("1" | "ON")) {
        problems.push("the server keeps no binary log: start it with log_bin".into());
    }
    if let Some(format) = format
        && !format.eq_ignore_ascii_case("ROW")
    {
        problems.push(format!(
            "binlog_format is {format}: changes stream only from ROW (SET GLOBAL binlog_format = 'ROW', or binlog_format = ROW in the server's settings)"
        ));
    }
    if let Some(image) = image
        && !image.eq_ignore_ascii_case("FULL")
    {
        warnings.push(format!(
            "binlog_row_image is {image}: old rows come with their key only, and updates without the columns they didn't change (set it to FULL for whole rows)"
        ));
    }
    let grants: Vec<String> = conn.query("SHOW GRANTS").await.map_err(|e| error(&e))?;
    let can = grants.iter().any(|g| {
        let g = g.to_ascii_uppercase();
        g.contains("REPLICATION SLAVE")
            || g.contains("REPLICATION REPLICA")
            || g.contains("ALL PRIVILEGES ON *.*")
    });
    if !can {
        problems.push(
            "the user can't read the binary log: GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO it (MariaDB: REPLICATION SLAVE, BINLOG MONITOR)"
                .into(),
        );
    }
    Ok((problems, warnings))
}

/// `db.table`, or `table` in the URL's database.
fn split_name(my: &Mysql, name: &str) -> Result<(String, String), String> {
    let quoted = My.table(name)?;
    let parts = unquote(&quoted);
    match parts.as_slice() {
        [db, table] => Ok((db.clone(), table.clone())),
        [table] => match my.db_name() {
            Some(db) => Ok((db.to_string(), table.clone())),
            None => Err(format!(
                "table {name:?}: name its database (db.table), the URL names none"
            )),
        },
        _ => Err(format!("table {name:?}: table or database.table")),
    }
}

/// The names in a quoted `` `a`.`b` ``.
fn unquote(quoted: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut chars = quoted.chars().peekable();
    let mut inside = false;
    while let Some(c) = chars.next() {
        match (inside, c) {
            (false, '`') => inside = true,
            (true, '`') if chars.peek() == Some(&'`') => {
                chars.next();
                cur.push('`');
            }
            (true, '`') => {
                inside = false;
                out.push(std::mem::take(&mut cur));
            }
            (true, c) => cur.push(c),
            (false, _) => {}
        }
    }
    out
}

/// The tables `names` names (`db.table`, or `table` in the URL's
/// database), each with its columns.
pub async fn tables(my: &Mysql, names: &[String]) -> Checked<Vec<TableColumns>> {
    if names.is_empty() {
        return Err(Ok(vec![
            "tables: list the tables whose changes stream".into(),
        ]));
    }
    let mut out = vec![];
    let mut problems = vec![];
    for name in names {
        let (db, table) = match split_name(my, name) {
            Ok(n) => n,
            Err(e) => {
                problems.push(format!("tables: {e}"));
                continue;
            }
        };
        match describe(my, &db, &table).await {
            Ok((columns, _)) => {
                let key = primary_key(my, &db, &table).await.map_err(Err)?;
                out.push(TableColumns {
                    schema: db,
                    table,
                    columns,
                    key,
                })
            }
            Err(Ok(p)) => problems.extend(p),
            Err(Err(e)) => return Err(Err(e)),
        }
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(Ok(problems))
    }
}

/// A table's primary key columns, in the key's order.
async fn primary_key(my: &Mysql, db: &str, table: &str) -> Result<Vec<String>, SqlError> {
    let mut conn = my.conn().await?;
    conn.exec(
        "SELECT CAST(COLUMN_NAME AS CHAR) FROM information_schema.KEY_COLUMN_USAGE \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = 'PRIMARY' ORDER BY ORDINAL_POSITION",
        (db, table),
    )
    .await
    .map_err(|e| error(&e))
}

/// A chunk of `table`'s rows in key order, after the row with the key
/// values `after` (an initial snapshot; see [`TableColumns::chunk_sql`]).
pub async fn read_chunk(
    my: &Mysql,
    table: &TableColumns,
    after: Option<&[Value]>,
    limit: usize,
) -> Result<Vec<Vec<Value>>, SqlError> {
    let sql = table.chunk_sql(&My, |_| "?".into(), after.is_some(), limit);
    my.query(&sql, after.unwrap_or_default().to_vec(), &table.columns)
        .await
}

/// A table's columns: as the other plugins describe them, and as the
/// decoder reads them.
async fn describe(my: &Mysql, db: &str, table: &str) -> Checked<(Vec<Column>, Vec<ColumnInfo>)> {
    let mut conn = my.conn().await.map_err(Err)?;
    let listed: Vec<(String, String)> = conn
        .exec(
            "SELECT CAST(COLUMN_NAME AS CHAR), CAST(COLUMN_TYPE AS CHAR) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (db, table),
        )
        .await
        .map_err(|e| Err(error(&e)))?;
    drop(conn);
    if listed.is_empty() {
        return Err(Ok(vec![format!("table {db}.{table} doesn't exist")]));
    }
    let sql = format!("SELECT * FROM {}.{} LIMIT 0", My.quote(db), My.quote(table));
    let described = my.describe_sql(&sql).await?;
    let mut infos = vec![];
    for (name, column_type) in &listed {
        let field = described
            .columns
            .iter()
            .find(|c| &c.name == name)
            .map(|c| c.field.clone())
            .unwrap_or_default();
        let lower = column_type.to_ascii_lowercase();
        let values = if lower.starts_with("enum(") || lower.starts_with("set(") {
            quoted_values(column_type)
        } else {
            vec![]
        };
        infos.push(ColumnInfo {
            name: name.clone(),
            field,
            unsigned: lower.contains("unsigned"),
            values,
        });
    }
    Ok((described.columns, infos))
}

/// The quoted values of `enum('a','b''c')`.
fn quoted_values(column_type: &str) -> Vec<String> {
    let mut out = vec![];
    let mut chars = column_type.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => break,
                '\\' => {
                    if let Some(n) = chars.next() {
                        value.push(n);
                    }
                }
                c => value.push(c),
            }
        }
        out.push(value);
    }
    out
}

/// The table a `TRUNCATE` statement empties, if it is one.
fn truncated(query: &str, default_db: &str) -> Option<(String, String)> {
    let mut rest = skip_space(query);
    let word = |s: &str, w: &str| {
        s.len() >= w.len()
            && s[..w.len()].eq_ignore_ascii_case(w)
            && !s[w.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    };
    if !word(rest, "truncate") {
        return None;
    }
    rest = skip_space(&rest[8..]);
    if word(rest, "table") {
        rest = skip_space(&rest[5..]);
    }
    let (first, after) = ident(rest)?;
    let after = skip_space(after);
    if let Some(after) = after.strip_prefix('.') {
        let (second, _) = ident(skip_space(after))?;
        Some((first, second))
    } else {
        Some((default_db.to_string(), first))
    }
}

fn skip_space(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(r) = s.strip_prefix("/*") {
            s = r.find("*/").map_or("", |i| &r[i + 2..]);
        } else {
            return s;
        }
    }
}

/// A name, quoted or bare, and what follows it.
fn ident(s: &str) -> Option<(String, &str)> {
    if let Some(r) = s.strip_prefix('`') {
        let mut name = String::new();
        let mut chars = r.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '`' {
                if chars.peek().map(|(_, c)| *c) == Some('`') {
                    chars.next();
                    name.push('`');
                } else {
                    return Some((name, &r[i + 1..]));
                }
            } else {
                name.push(c);
            }
        }
        None
    } else {
        let end = s
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(s.len());
        (end > 0).then(|| (s[..end].to_string(), &s[end..]))
    }
}

/// The binlog's events as changes of the streamed tables.
pub struct Decoder {
    streamed: HashSet<(String, String)>,
    /// The start's GTIDs as text (parsed by [`Decoder::follow`], which
    /// knows the server kind).
    start_gtid: Option<String>,
    /// The transactions handed on, when the server has GTIDs.
    gtids: Option<gtid::Gtids>,
    /// The open transaction's GTID.
    pending_gtid: Option<gtid::Gtid>,
    rotate_checksum: bool,
    file: String,
    /// The end of the last event that had one (events inside a compressed
    /// transaction have none: they end with it).
    pos: u64,
    tmes: HashMap<u64, TableMapEvent<'static>>,
    /// Each streamed table's id in the binlog: a new one means its
    /// definition may have changed.
    ids: HashMap<(String, String), u64>,
    tables: HashMap<(String, String), Arc<TableInfo>>,
    /// The open transaction's changes.
    tx: Vec<Change>,
    in_tx: bool,
}

impl Decoder {
    /// A decoder for `tables` (`db.table`, or `table` in the URL's
    /// database), from `from`.
    pub fn new(my: &Mysql, tables: &[String], from: &Position) -> Result<Decoder, String> {
        let streamed = tables
            .iter()
            .map(|t| split_name(my, t))
            .collect::<Result<_, _>>()?;
        Ok(Decoder {
            streamed,
            start_gtid: from.gtid.clone(),
            gtids: None,
            pending_gtid: None,
            rotate_checksum: false,
            file: from.file.clone(),
            pos: from.pos,
            tmes: HashMap::new(),
            ids: HashMap::new(),
            tables: HashMap::new(),
            tx: vec![],
            in_tx: false,
        })
    }

    /// Reads `stream`'s server kind (call once the stream is open, before
    /// decoding its events).
    pub fn follow(&mut self, stream: &Stream) {
        self.rotate_checksum = stream.rotate_checksum;
        self.gtids = self
            .start_gtid
            .as_deref()
            .and_then(|g| gtid::Gtids::parse(g, stream.mariadb).ok());
    }

    /// Whether a transaction is open (its changes not handed on yet).
    pub fn in_transaction(&self) -> bool {
        self.in_tx
    }

    fn here(&self) -> Position {
        Position {
            file: self.file.clone(),
            pos: self.pos,
            gtid: self.gtids.as_ref().map(|g| g.to_string()),
        }
    }

    async fn info(
        &mut self,
        my: &Mysql,
        key: &(String, String),
    ) -> Result<Arc<TableInfo>, SqlError> {
        if let Some(info) = self.tables.get(key) {
            return Ok(info.clone());
        }
        let (_, columns) = describe(my, &key.0, &key.1).await.map_err(|e| match e {
            Ok(problems) => SqlError::permanent(problems.join("; ")),
            Err(e) => e,
        })?;
        let info = Arc::new(TableInfo { columns });
        self.tables.insert(key.clone(), info.clone());
        Ok(info)
    }

    /// The items an event makes (a table's description is read when its
    /// first change comes, and again after DDL).
    pub async fn decode(&mut self, event: Event, my: &Mysql) -> Result<Vec<Item>, SqlError> {
        let header = event.header();
        let log_pos = u64::from(header.log_pos());
        if log_pos != 0 {
            self.pos = log_pos;
        }
        let time = pbjson_types::Timestamp {
            seconds: i64::from(header.timestamp()),
            nanos: 0,
        };
        let data = event
            .read_data()
            .map_err(|e| SqlError::permanent(format!("a binlog event couldn't be read: {e}")))?;
        let Some(data) = data else {
            // MariaDB's GTID event (its own type: mysql_common doesn't read
            // it) starts a transaction: sequence number, domain, flags.
            if header.event_type_raw() == MARIADB_GTID_EVENT {
                let body = event.data();
                if body.len() >= 12 {
                    let seq = u64::from_le_bytes(body[0..8].try_into().expect("8 bytes"));
                    let domain = u32::from_le_bytes(body[8..12].try_into().expect("4 bytes"));
                    self.pending_gtid = Some(gtid::Gtid::Mariadb {
                        domain,
                        server: header.server_id(),
                        seq,
                    });
                    self.in_tx = true;
                }
            }
            // Other events mysql_common doesn't know: nothing of ours.
            return Ok(vec![]);
        };
        match data {
            EventData::RotateEvent(r) => {
                let mut name = r.name_raw();
                // The artificial rotate a stream starts with (MariaDB's
                // carries its checksum after the name: it comes before the
                // format description says there's one).
                if log_pos == 0 && self.rotate_checksum && name.len() > 4 {
                    name = &name[..name.len() - 4];
                }
                self.file = String::from_utf8_lossy(name).into_owned();
                self.pos = r.position();
                Ok(vec![])
            }
            EventData::TableMapEvent(t) => {
                let key = (t.database_name().into_owned(), t.table_name().into_owned());
                if self.streamed.contains(&key) {
                    let id = t.table_id();
                    if self
                        .ids
                        .insert(key.clone(), id)
                        .is_some_and(|old| old != id)
                    {
                        self.tables.remove(&key);
                    }
                }
                self.tmes.insert(t.table_id(), t.into_owned());
                Ok(vec![])
            }
            EventData::RowsEvent(rows) => {
                self.in_tx = true;
                self.rows(rows, my).await?;
                Ok(vec![])
            }
            EventData::XidEvent(x) => Ok(self.commit(x.xid, time)),
            EventData::GtidEvent(g) => {
                let uuid = hyphenated(&g.sid());
                let source = match g.tag() {
                    Some(tag) => format!("{uuid}:{tag}"),
                    None => uuid,
                };
                self.pending_gtid = Some(gtid::Gtid::Mysql {
                    source,
                    gno: g.gno(),
                });
                Ok(vec![])
            }
            EventData::QueryEvent(q) => {
                let query = q.query();
                let statement = skip_space(&query);
                if statement.eq_ignore_ascii_case("BEGIN") {
                    self.in_tx = true;
                    return Ok(vec![]);
                }
                if statement.eq_ignore_ascii_case("COMMIT") {
                    return Ok(self.commit(0, time));
                }
                if statement.eq_ignore_ascii_case("ROLLBACK") {
                    self.tx.clear();
                    self.in_tx = false;
                    self.pending_gtid = None;
                    return Ok(vec![]);
                }
                // DDL (it commits on its own): tables may have changed.
                self.tables.clear();
                if let Some(key) = truncated(statement, &q.schema())
                    && self.streamed.contains(&key)
                {
                    self.tx.push(Change {
                        op: Op::Truncate,
                        schema: key.0,
                        table: key.1,
                        position: self.here(),
                        commit: self.here(),
                        xid: 0,
                        commit_time: time,
                        new: None,
                        old: None,
                        unchanged: vec![],
                        problems: vec![],
                    });
                }
                Ok(self.commit(0, time))
            }
            _ => Ok(vec![]),
        }
    }

    /// The open transaction's changes, committed at the current position.
    fn commit(&mut self, xid: u64, time: pbjson_types::Timestamp) -> Vec<Item> {
        if let Some(g) = self.pending_gtid.take()
            && let Some(set) = &mut self.gtids
        {
            let _ = set.add(&g);
        }
        let commit = self.here();
        self.in_tx = false;
        let mut items: Vec<Item> = self
            .tx
            .drain(..)
            .map(|mut c| {
                c.commit = commit.clone();
                c.xid = xid;
                c.commit_time = time;
                Item::Change(Box::new(c))
            })
            .collect();
        items.push(Item::Commit { position: commit });
        items
    }

    async fn rows(&mut self, rows: RowsEventData<'_>, my: &Mysql) -> Result<(), SqlError> {
        let id = rows.table_id();
        let Some(tme) = self.tmes.get(&id) else {
            return Err(SqlError::permanent(format!(
                "a row event for table {id} came without its table map"
            )));
        };
        let key = (
            tme.database_name().into_owned(),
            tme.table_name().into_owned(),
        );
        if !self.streamed.contains(&key) {
            return Ok(());
        }
        let op = match &rows {
            RowsEventData::WriteRowsEventV1(_) | RowsEventData::WriteRowsEvent(_) => Op::Insert,
            RowsEventData::DeleteRowsEventV1(_) | RowsEventData::DeleteRowsEvent(_) => Op::Delete,
            _ => Op::Update,
        };
        let info = self.info(my, &key).await?;
        let position = self.here();
        let tme = self.tmes.get(&id).expect("looked up above");
        for row in rows.rows(tme) {
            let (before, after) = row.map_err(|e| {
                SqlError::permanent(format!("{}.{}: a row couldn't be read: {e}", key.0, key.1))
            })?;
            let mut problems = vec![];
            let before = before.map(|r| (r.columns(), r.unwrap()));
            let mut after = after.map(|r| (r.columns(), r.unwrap()));
            if let Some((columns, values)) = &mut after {
                whole_json(columns, values, before.as_ref(), &mut problems);
            }
            let old = before.map(|(c, v)| read_row(&info, &c, v, &mut problems).0);
            let (new, unchanged) = match after {
                Some((c, v)) => {
                    let (row, missing) = read_row(&info, &c, v, &mut problems);
                    // Inserts are whole; an update's missing columns didn't change.
                    let unchanged = if op == Op::Update { missing } else { vec![] };
                    (Some(row), unchanged)
                }
                None => (None, vec![]),
            };
            self.tx.push(Change {
                op,
                schema: key.0.clone(),
                table: key.1.clone(),
                position: position.clone(),
                commit: position.clone(),
                xid: 0,
                commit_time: pbjson_types::Timestamp::default(),
                new,
                old,
                unchanged,
                problems,
            });
        }
        Ok(())
    }
}

/// A row image as the table's columns (those it lacks null), and the names
/// of those it lacked.
fn read_row(
    info: &TableInfo,
    columns: &[RowColumn],
    row: Vec<BinlogValue<'static>>,
    problems: &mut Vec<String>,
) -> (Vec<(String, Value)>, Vec<String>) {
    let mut values: Vec<Option<Value>> = vec![None; info.columns.len()];
    for (column, value) in columns.iter().zip(row) {
        let name = column.name_str();
        let Some((i, info)) = info.find(&name) else {
            problems.push(format!(
                "column {name} isn't in the table's description (its definition changed?)"
            ));
            continue;
        };
        let read = binlog_value(value, column.column_type(), info)
            .and_then(|v| super::read(v, &info.field));
        values[i] = Some(match read {
            Ok(v) => v,
            Err(e) => {
                problems.push(format!("{}: {e}", info.name));
                Value::Null
            }
        });
    }
    let mut missing = vec![];
    let row = info
        .columns
        .iter()
        .zip(values)
        .map(|(c, v)| {
            let v = v.unwrap_or_else(|| {
                missing.push(c.name.clone());
                Value::Null
            });
            (c.name.clone(), v)
        })
        .collect();
    (row, missing)
}

/// An after image's partial JSON updates turned into whole documents: the
/// diffs applied to the before image's document (with a full before
/// image; else the column can't be known: null, with a problem).
fn whole_json(
    columns: &[RowColumn],
    values: &mut [BinlogValue<'static>],
    before: Option<&(Arc<[RowColumn]>, Vec<BinlogValue<'static>>)>,
    problems: &mut Vec<String>,
) {
    for (column, value) in columns.iter().zip(values.iter_mut()) {
        let BinlogValue::JsonDiff(diffs) = value else {
            continue;
        };
        let name = column.name_str();
        let old = before.and_then(|(c, v)| {
            c.iter()
                .position(|o| o.name_str() == name)
                .and_then(|i| v.get(i))
        });
        let result = (|| -> Result<serde_json::Value, String> {
            let mut doc = match old {
                Some(BinlogValue::Jsonb(j)) => serde_json::Value::try_from(j.clone())
                    .map_err(|e| format!("its old document: {e}"))?,
                Some(BinlogValue::Value(mysql_async::Value::Bytes(b))) => {
                    serde_json::from_slice(b).map_err(|e| format!("its old document: {e}"))?
                }
                _ => {
                    return Err("a partial JSON update (binlog_row_value_options = PARTIAL_JSON) without the old document (binlog_row_image isn't FULL): the new one isn't in the binlog".into());
                }
            };
            for d in diffs.iter() {
                let op = match d.operation() {
                    JsonDiffOperation::REPLACE => json_diff::Operation::Replace,
                    JsonDiffOperation::INSERT => json_diff::Operation::Insert,
                    JsonDiffOperation::REMOVE => json_diff::Operation::Remove,
                };
                let v = d
                    .value()
                    .map(|v| serde_json::Value::try_from(v.clone()))
                    .transpose()
                    .map_err(|e| format!("a partial JSON update's value: {e}"))?;
                json_diff::apply(&mut doc, &d.path_str(), op, v)?;
            }
            Ok(doc)
        })();
        *value = match result {
            Ok(doc) => BinlogValue::Value(mysql_async::Value::Bytes(doc.to_string().into_bytes())),
            Err(e) => {
                problems.push(format!("{name}: {e}"));
                BinlogValue::Value(mysql_async::Value::NULL)
            }
        };
    }
}

/// A binlog value in the form the server sends it to clients, so it reads
/// as the column's field does.
fn binlog_value(
    v: BinlogValue<'static>,
    ty: ColumnType,
    info: &ColumnInfo,
) -> Result<mysql_async::Value, String> {
    use mysql_async::Value as M;
    let v = match v {
        BinlogValue::Value(v) => v,
        BinlogValue::Jsonb(_) => {
            return M::try_from(v).map_err(|e| format!("a JSON value: {e}"));
        }
        BinlogValue::JsonDiff(_) => {
            return Err(
                "a partial JSON update (binlog_row_value_options = PARTIAL_JSON): its value isn't in the binlog"
                    .into(),
            );
        }
    };
    if v == M::NULL {
        return Ok(v);
    }
    Ok(match (ty, v) {
        // Signedness is in the binlog only with row metadata: the table's
        // description says.
        (ColumnType::MYSQL_TYPE_TINY, M::Int(n)) if info.unsigned => M::UInt(u64::from(n as u8)),
        (ColumnType::MYSQL_TYPE_SHORT, M::Int(n)) if info.unsigned => M::UInt(u64::from(n as u16)),
        (ColumnType::MYSQL_TYPE_INT24, M::Int(n)) if info.unsigned => M::UInt(n as u64 & 0xFF_FFFF),
        (ColumnType::MYSQL_TYPE_LONG, M::Int(n)) if info.unsigned => M::UInt(u64::from(n as u32)),
        (ColumnType::MYSQL_TYPE_LONGLONG, M::Int(n)) if info.unsigned => M::UInt(n as u64),
        // TIMESTAMP: seconds since the epoch (with a fraction).
        (ColumnType::MYSQL_TYPE_TIMESTAMP2, M::Bytes(b)) => {
            let text = String::from_utf8_lossy(&b);
            let (secs, micros) = match text.split_once('.') {
                Some((s, f)) => (s.parse::<i64>(), f.parse::<u32>()),
                None => (text.parse::<i64>(), Ok(0)),
            };
            match (secs, micros) {
                (Ok(s), Ok(us)) => utc(s, us)?,
                _ => return Err(format!("TIMESTAMP {text:?}")),
            }
        }
        (ColumnType::MYSQL_TYPE_TIMESTAMP, M::Int(s)) => utc(s, 0)?,
        // YEAR: 1900 + the stored number (0 for the year 0000).
        (ColumnType::MYSQL_TYPE_YEAR, M::Bytes(b)) => {
            let year: i64 = String::from_utf8_lossy(&b)
                .parse()
                .map_err(|_| "a YEAR".to_string())?;
            M::Int(if year == 1900 { 0 } else { year })
        }
        (ColumnType::MYSQL_TYPE_ENUM, M::Int(i)) => {
            let text = match i {
                0 => String::new(),
                i => info
                    .values
                    .get(i as usize - 1)
                    .cloned()
                    .ok_or_else(|| format!("ENUM value {i} isn't one of the column's"))?,
            };
            M::Bytes(text.into_bytes())
        }
        (ColumnType::MYSQL_TYPE_SET, M::Bytes(b)) => {
            let bits = b.iter().rev().fold(0u64, |acc, x| acc << 8 | u64::from(*x));
            let names: Vec<&str> = info
                .values
                .iter()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, v)| v.as_str())
                .collect();
            M::Bytes(names.join(",").into_bytes())
        }
        (_, v) => v,
    })
}

/// A Unix time as the server sends a DATETIME in UTC.
fn utc(seconds: i64, micros: u32) -> Result<mysql_async::Value, String> {
    let t = jiff::Timestamp::from_second(seconds)
        .map_err(|e| format!("TIMESTAMP {seconds}: {e}"))?
        .to_zoned(jiff::tz::TimeZone::UTC)
        .datetime();
    Ok(mysql_async::Value::Date(
        t.year() as u16,
        t.month() as u8,
        t.day() as u8,
        t.hour() as u8,
        t.minute() as u8,
        t.second() as u8,
        micros,
    ))
}

mod gtid;
mod json_diff;

pub use gtid::Gtids;

/// A UUID's text form.
fn hyphenated(b: &[u8; 16]) -> String {
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// MariaDB's GTID event type.
const MARIADB_GTID_EVENT: u8 = 162;

#[cfg(test)]
mod tests;
