//! SQLite for async code: `rusqlite` connections in a pool, used on tokio's
//! blocking threads.
//!
//! A [`Conn`] runs closures on its connection with [`Conn::call`]: each call
//! moves the connection to a blocking thread and back, so a slow statement
//! (or one waiting out the busy timeout) never holds up the async threads,
//! even on a single-threaded runtime. Transactions ([`Conn::begin`],
//! [`Tx`]) span `.await`s: they're plain `BEGIN` / `COMMIT` statements on the
//! connection the `Conn` owns, nested ones savepoints. A transaction dropped
//! without [`Tx::commit`] is rolled back before the connection's next call,
//! or when the connection goes back to the pool.
//!
//! The value types here keep what earlier versions of the server stored
//! readable and comparable: times as RFC 3339 text ([`SqlTime`]), JSON as
//! text ([`Json`]), booleans as 0 / 1.

use chrono::{
    DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc,
};
use deadpool::managed::{self, Metrics, RecycleError, RecycleResult};
use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OpenFlags, ToSql};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use rusqlite;
use rusqlite::types::Value;

/// A parameter as an owned value, for calls that run elsewhere
/// ([`Pool::execute`]).
pub trait Arg {
    fn arg(&self) -> Value;
}

macro_rules! arg_via_from {
    ($($t:ty),*) => {$(
        impl Arg for $t {
            fn arg(&self) -> Value {
                Value::from(self.clone())
            }
        }
    )*};
}
arg_via_from!(i64, i32, u32, bool, f64, String, Vec<u8>);

impl Arg for str {
    fn arg(&self) -> Value {
        Value::Text(self.to_owned())
    }
}

impl<T: Arg + ?Sized> Arg for &T {
    fn arg(&self) -> Value {
        (**self).arg()
    }
}

impl<T: Arg> Arg for Option<T> {
    fn arg(&self) -> Value {
        self.as_ref().map_or(Value::Null, Arg::arg)
    }
}

/// Owned parameters ([`Arg`] each), for [`Pool::execute`] / [`Pool::query_one`].
#[macro_export]
macro_rules! sqlite_args {
    ($($x:expr),* $(,)?) => {
        vec![$($crate::sqlite::Arg::arg(&$x)),*]
    };
}
pub use sqlite_args as args;

/// How long a caller waits for a pooled connection before giving up.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Prepared statements kept per connection.
const STATEMENT_CACHE: usize = 100;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// No connection within the wait, or the pool is closed.
    #[error("no database connection: {0}")]
    Unavailable(String),
    /// An earlier call on this connection was cancelled or panicked, which
    /// took the connection with it.
    #[error("database connection lost (an earlier call was cancelled)")]
    Lost,
}

impl Error {
    /// The SQLite error code, if it's an error from SQLite itself.
    pub fn code(&self) -> Option<rusqlite::ErrorCode> {
        match self {
            Error::Sqlite(e) => e.sqlite_error_code(),
            _ => None,
        }
    }
}

/// `PRAGMA synchronous`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Synchronous {
    Off,
    Normal,
    Full,
}

impl Synchronous {
    fn pragma(self) -> &'static str {
        match self {
            Synchronous::Off => "OFF",
            Synchronous::Normal => "NORMAL",
            Synchronous::Full => "FULL",
        }
    }
}

/// How to open a database file and set up each connection.
#[derive(Clone, Debug)]
pub struct Options {
    path: PathBuf,
    create: bool,
    wal: bool,
    auto_vacuum_incremental: bool,
    synchronous: Option<Synchronous>,
    busy_timeout: Duration,
    max_size: usize,
}

impl Options {
    /// The file at `path`: opened only if it exists, foreign keys enforced, a
    /// 5 s busy timeout, up to 10 connections.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            create: false,
            wal: false,
            auto_vacuum_incremental: false,
            synchronous: None,
            busy_timeout: Duration::from_secs(5),
            max_size: 10,
        }
    }

    /// Creates the file if it's missing (not its folder).
    pub fn create_if_missing(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// WAL journal: readers don't block a writer, and a writer doesn't block readers.
    pub fn wal(mut self, wal: bool) -> Self {
        self.wal = wal;
        self
    }

    /// `auto_vacuum = INCREMENTAL` (takes effect on a new file).
    pub fn auto_vacuum_incremental(mut self, on: bool) -> Self {
        self.auto_vacuum_incremental = on;
        self
    }

    pub fn synchronous(mut self, synchronous: Synchronous) -> Self {
        self.synchronous = Some(synchronous);
        self
    }

    pub fn busy_timeout(mut self, timeout: Duration) -> Self {
        self.busy_timeout = timeout;
        self
    }

    /// The most connections the pool opens.
    pub fn max_connections(mut self, n: usize) -> Self {
        self.max_size = n.max(1);
        self
    }

    /// Opens a connection with these settings (blocking).
    fn connect(&self) -> rusqlite::Result<Connection> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if self.create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let conn = Connection::open_with_flags(&self.path, flags)?;
        conn.busy_timeout(self.busy_timeout)?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        // In the order SQLite needs them: auto_vacuum before the journal mode
        // (WAL fixes the page layout of a new file).
        // Only a new file takes it, and setting it takes the write lock: on
        // an existing one, a connection opened while a transaction writes
        // (perhaps the opener's own) would wait for that to end.
        if self.auto_vacuum_incremental
            && conn.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))? == 0
        {
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
        }
        if self.wal {
            // Answers a row (the mode now), so it's queried, not executed.
            conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
        if let Some(sync) = self.synchronous {
            conn.execute_batch(&format!("PRAGMA synchronous = {}", sync.pragma()))?;
        }
        Ok(conn)
    }
}

/// Opens and recycles the pool's connections.
pub struct Manager {
    options: Options,
}

impl managed::Manager for Manager {
    type Type = Connection;
    type Error = rusqlite::Error;

    async fn create(&self) -> Result<Connection, rusqlite::Error> {
        let options = self.options.clone();
        match tokio::task::spawn_blocking(move || options.connect()).await {
            Ok(result) => result,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }

    async fn recycle(&self, conn: &mut Connection, _: &Metrics) -> RecycleResult<rusqlite::Error> {
        // A transaction left open (its `Tx` dropped, or a call cancelled
        // mid-way) ends here. ROLLBACK doesn't wait for locks.
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")
                .map_err(RecycleError::Backend)?;
        }
        Ok(())
    }
}

/// A pool of connections to one database file. Cheap to clone.
#[derive(Clone)]
pub struct Pool {
    inner: managed::Pool<Manager>,
    path: Arc<PathBuf>,
}

impl Pool {
    /// Opens the pool and its first connection (so a bad file fails here).
    pub async fn open(options: Options) -> Result<Pool, Error> {
        let path = Arc::new(options.path.clone());
        let max_size = options.max_size;
        let inner = managed::Pool::builder(Manager { options })
            .max_size(max_size)
            .wait_timeout(Some(WAIT_TIMEOUT))
            .runtime(deadpool::Runtime::Tokio1)
            .build()
            .map_err(|e| Error::Unavailable(e.to_string()))?;
        let pool = Pool { inner, path };
        pool.get().await?;
        Ok(pool)
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A connection, waiting for one if all are in use.
    pub async fn get(&self) -> Result<Conn, Error> {
        match self.inner.get().await {
            Ok(obj) => Ok(Conn {
                obj: Some(obj),
                pending: vec![],
                depth: 0,
            }),
            Err(managed::PoolError::Backend(e)) => Err(Error::Sqlite(e)),
            Err(e) => Err(Error::Unavailable(e.to_string())),
        }
    }

    /// Runs `f` on a connection of its own.
    pub async fn call<T, F>(&self, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.get().await?.call(f).await
    }

    /// Runs one statement with owned parameters ([`args!`]); the rows changed.
    pub async fn execute(
        &self,
        sql: impl Into<String>,
        params: Vec<Value>,
    ) -> Result<usize, Error> {
        let sql = sql.into();
        self.call(move |c| c.execute(&sql, rusqlite::params_from_iter(params)))
            .await
    }

    /// The first column of a query's first row ([`args!`] for parameters).
    pub async fn query_one<T>(&self, sql: impl Into<String>, params: Vec<Value>) -> Result<T, Error>
    where
        T: FromSql + Send + 'static,
    {
        let sql = sql.into();
        self.call(move |c| c.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0)))
            .await
    }

    /// Checks that the database answers (a trivial query on a connection).
    pub async fn ping(&self) -> Result<(), Error> {
        self.call(|c| c.query_row("SELECT 1", [], |_| Ok(()))).await
    }

    /// Closes the pool: connections in use close when they're given back,
    /// the others now, and nothing new is handed out.
    pub fn close(&self) {
        self.inner.close();
    }
}

/// Deletes a database's files (its WAL and shared memory too), whose pool
/// was closed; none there is fine. Windows deletes no file that's still open,
/// and a connection in use closes only once it's given back: there, tried
/// again for a while.
pub async fn delete_files(file: &Path) -> std::io::Result<()> {
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    for suffix in ["", "-wal", "-shm"] {
        let mut path = file.as_os_str().to_owned();
        path.push(suffix);
        loop {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if cfg!(windows) && tokio::time::Instant::now() < give_up => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// What an abandoned transaction leaves to undo before the next call.
enum Undo {
    /// The outermost transaction.
    Rollback,
    /// A savepoint at this depth.
    Savepoint(u32),
}

/// A pooled connection. Dropping it gives the connection back (an open
/// transaction is rolled back first).
pub struct Conn {
    obj: Option<managed::Object<Manager>>,
    pending: Vec<Undo>,
    /// Open transactions: 0 = none, 1 = `BEGIN`, more = savepoints.
    depth: u32,
}

impl Drop for Conn {
    /// An abandoned transaction is rolled back before the connection goes
    /// back to the pool: idle there, it would keep holding the write lock.
    fn drop(&mut self) {
        let Some(obj) = self.obj.take() else { return };
        if self.pending.is_empty() && obj.is_autocommit() {
            return; // nothing open: straight back
        }
        let rollback = move || {
            if !obj.is_autocommit()
                && let Err(err) = obj.execute_batch("ROLLBACK")
            {
                log::warn!("SQLite: couldn't roll back an abandoned transaction: {err}");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(rollback)),
            Err(_) => rollback(),
        }
    }
}

impl Conn {
    /// Runs `f` on the connection, on a blocking thread.
    ///
    /// If the returned future is dropped before it finishes, `f` still runs
    /// to its end, the connection goes back to the pool (an open transaction
    /// rolled back), and this `Conn` answers [`Error::Lost`] from then on.
    pub async fn call<T, F>(&mut self, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let mut obj = self.obj.take().ok_or(Error::Lost)?;
        let pending = std::mem::take(&mut self.pending);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let result = undo(&obj, &pending).and_then(|()| f(&mut obj));
            // The caller gone: `obj` goes back to the pool from here.
            let _ = tx.send((obj, result));
        });
        let (obj, result) = rx.await.map_err(|_| Error::Lost)?;
        self.obj = Some(obj);
        Ok(result?)
    }

    /// A write transaction that takes the write lock up front (`BEGIN
    /// IMMEDIATE`), so writers wait for each other (up to the busy timeout)
    /// instead of failing when a read turns into a write. Inside a
    /// transaction, a savepoint.
    pub async fn begin_immediate(&mut self) -> Result<Tx<'_>, Error> {
        self.begin_with("BEGIN IMMEDIATE").await
    }

    /// A deferred transaction (`BEGIN`); inside a transaction, a savepoint.
    pub async fn begin(&mut self) -> Result<Tx<'_>, Error> {
        self.begin_with("BEGIN").await
    }

    async fn begin_with(&mut self, statement: &'static str) -> Result<Tx<'_>, Error> {
        let depth = self.depth + 1;
        let sql = if depth == 1 {
            statement.to_string()
        } else {
            format!("SAVEPOINT {}", savepoint(depth))
        };
        self.call(move |c| c.execute_batch(&sql)).await?;
        self.depth = depth;
        Ok(Tx {
            conn: self,
            depth,
            done: false,
        })
    }
}

fn savepoint(depth: u32) -> String {
    format!("flwrs_sp{depth}")
}

/// Undoes abandoned transactions, innermost first.
fn undo(conn: &Connection, pending: &[Undo]) -> rusqlite::Result<()> {
    for step in pending {
        match step {
            Undo::Rollback => {
                if !conn.is_autocommit() {
                    conn.execute_batch("ROLLBACK")?;
                }
            }
            Undo::Savepoint(depth) => {
                if !conn.is_autocommit() {
                    let sp = savepoint(*depth);
                    conn.execute_batch(&format!("ROLLBACK TO {sp}; RELEASE {sp}"))?;
                }
            }
        }
    }
    Ok(())
}

/// A transaction (or a savepoint in one) on a [`Conn`]: its changes apply at
/// [`Tx::commit`], or not at all if it's dropped.
pub struct Tx<'c> {
    conn: &'c mut Conn,
    depth: u32,
    done: bool,
}

impl Tx<'_> {
    pub async fn commit(mut self) -> Result<(), Error> {
        let sql = if self.depth == 1 {
            "COMMIT".to_string()
        } else {
            format!("RELEASE {}", savepoint(self.depth))
        };
        let result = self.conn.call(move |c| c.execute_batch(&sql)).await;
        if result.is_ok() {
            self.done = true;
            self.conn.depth = self.depth - 1;
        }
        // On failure, dropping `self` undoes the transaction.
        result
    }

    /// A savepoint inside this transaction.
    pub async fn begin(&mut self) -> Result<Tx<'_>, Error> {
        self.conn.begin().await
    }
}

impl std::ops::Deref for Tx<'_> {
    type Target = Conn;

    fn deref(&self) -> &Conn {
        self.conn
    }
}

impl std::ops::DerefMut for Tx<'_> {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.conn.pending.push(if self.depth == 1 {
                Undo::Rollback
            } else {
                Undo::Savepoint(self.depth)
            });
            self.conn.depth = self.depth - 1;
        }
    }
}

/// A time stored as text, as RFC 3339 with the offset (`2026-12-12T10:00:00.123+01:00`).
/// Reads every format SQLite's date functions and earlier versions wrote:
/// `YYYY-MM-DD HH:MM[:SS[.f]]` with an optional `Z` or offset (no offset = UTC),
/// a `T` in place of the space, a date alone, or a Unix time (integer seconds,
/// or a Julian day as a float).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlTime<Tz: TimeZone = Local>(pub DateTime<Tz>);

impl<Tz: TimeZone> ToSql for SqlTime<Tz>
where
    Tz::Offset: std::fmt::Display,
{
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        a.assign_transient_text(time_text(&self.0))
    }
}

/// `time` as stored: RFC 3339, as many fraction digits as it has (0, 3, 6 or 9), the offset.
pub fn time_text<Tz: TimeZone>(time: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    time.to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

impl FromSql for SqlTime<Local> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_time(value).map(|t| SqlTime(t.with_timezone(&Local)))
    }
}

impl FromSql for SqlTime<Utc> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_time(value).map(|t| SqlTime(t.with_timezone(&Utc)))
    }
}

impl FromSql for SqlTime<FixedOffset> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_time(value).map(SqlTime)
    }
}

/// A stored time, whichever way it was written (see [`SqlTime`]).
pub fn parse_time(value: ValueRef<'_>) -> FromSqlResult<DateTime<FixedOffset>> {
    let parsed = match value {
        ValueRef::Text(text) => std::str::from_utf8(text).ok().and_then(parse_time_text),
        ValueRef::Integer(secs) => DateTime::from_timestamp(secs, 0).map(|t| t.fixed_offset()),
        ValueRef::Real(julian_day) => {
            // Julian day 2440587.5 = the Unix epoch.
            let secs = (julian_day - 2_440_587.5) * 86_400.0;
            let whole = secs.floor();
            DateTime::from_timestamp(whole as i64, ((secs - whole) * 1e9) as u32)
                .map(|t| t.fixed_offset())
        }
        _ => return Err(FromSqlError::InvalidType),
    };
    parsed.ok_or_else(|| FromSqlError::Other("not a date and time".into()))
}

fn parse_time_text(text: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t);
    }
    const WITH_OFFSET: [&str; 4] = ["%F %T%.f%:z", "%F %R%:z", "%FT%T%.f%:z", "%FT%R%:z"];
    for format in WITH_OFFSET {
        if let Ok(t) = DateTime::parse_from_str(text, format) {
            return Some(t);
        }
    }
    let utc = text.strip_suffix('Z').unwrap_or(text);
    const NAIVE: [&str; 4] = ["%F %T%.f", "%F %R", "%FT%T%.f", "%FT%R"];
    for format in NAIVE {
        if let Ok(t) = NaiveDateTime::parse_from_str(utc, format) {
            return Some(t.and_utc().fixed_offset());
        }
    }
    NaiveDate::parse_from_str(utc, "%F")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().fixed_offset())
}

/// A value stored as JSON text.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Json<T>(pub T);

impl<T: serde::Serialize> ToSql for Json<T> {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        let text = serde_json::to_string(&self.0)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        a.assign_transient_text(text)
    }
}

impl<T: serde::de::DeserializeOwned> FromSql for Json<T> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let bytes = match value {
            ValueRef::Text(b) | ValueRef::Blob(b) => b,
            _ => return Err(FromSqlError::InvalidType),
        };
        serde_json::from_slice(bytes)
            .map(Json)
            .map_err(|e| FromSqlError::Other(Box::new(e)))
    }
}

/// `query_row`'s answer without a row as `None`.
pub trait OptionalRow<T> {
    fn optional(self) -> rusqlite::Result<Option<T>>;
}

impl<T> OptionalRow<T> for rusqlite::Result<T> {
    fn optional(self) -> rusqlite::Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool(dir: &tempfile::TempDir) -> Pool {
        Pool::open(
            Options::new(dir.path().join("t.db"))
                .create_if_missing(true)
                .wal(true),
        )
        .await
        .unwrap()
    }

    async fn count(pool: &Pool) -> i64 {
        pool.call(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_dropped_connection_gives_up_its_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::open(
            Options::new(dir.path().join("t.db"))
                .create_if_missing(true)
                .wal(true)
                .busy_timeout(Duration::from_millis(100)),
        )
        .await
        .unwrap();
        pool.call(|c| c.execute_batch("CREATE TABLE t (x INTEGER)"))
            .await
            .unwrap();
        {
            let mut conn = pool.get().await.unwrap();
            let mut tx = conn.begin_immediate().await.unwrap();
            tx.call(|c| c.execute("INSERT INTO t VALUES (1)", []))
                .await
                .unwrap();
        } // the transaction and its connection dropped together
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            // Another connection may write (the rollback runs on a thread).
            let mut other = pool.get().await.unwrap();
            match other.begin_immediate().await {
                Ok(tx) => break tx.commit().await.unwrap(),
                Err(e) if std::time::Instant::now() < deadline => drop(e),
                Err(e) => panic!("still locked: {e}"),
            }
        }
        assert_eq!(count(&pool).await, 0);
    }

    /// A connection opened while a transaction writes doesn't wait for it
    /// (it may be the opener's own), and a new file is still auto-vacuumed.
    #[tokio::test]
    async fn connections_open_beside_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::open(
            Options::new(dir.path().join("t.db"))
                .create_if_missing(true)
                .wal(true)
                .auto_vacuum_incremental(true)
                .busy_timeout(Duration::from_millis(100)),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        conn.call(|c| c.execute_batch("CREATE TABLE t (x INTEGER)"))
            .await
            .unwrap();
        let mut tx = conn.begin_immediate().await.unwrap();
        tx.call(|c| c.execute("INSERT INTO t VALUES (1)", []))
            .await
            .unwrap();
        assert_eq!(count(&pool).await, 0, "a second connection reads");
        tx.commit().await.unwrap();
        assert_eq!(count(&pool).await, 1);
        let mode = pool
            .call(|c| c.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0)))
            .await
            .unwrap();
        assert_eq!(mode, 2, "incremental");
    }

    #[tokio::test]
    async fn transactions_commit_roll_back_and_nest() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&dir).await;
        let mut conn = pool.get().await.unwrap();
        conn.call(|c| c.execute_batch("CREATE TABLE t (x INTEGER)"))
            .await
            .unwrap();

        let insert = |n: i64| move |c: &mut Connection| c.execute("INSERT INTO t VALUES (?1)", [n]);

        // dropped: rolled back before the next call
        {
            let mut tx = conn.begin_immediate().await.unwrap();
            tx.call(insert(1)).await.unwrap();
        }
        assert_eq!(count(&pool).await, 0);

        // a savepoint dropped inside a committed transaction
        {
            let mut tx = conn.begin_immediate().await.unwrap();
            tx.call(insert(2)).await.unwrap();
            {
                let mut inner = tx.begin().await.unwrap();
                inner.call(insert(3)).await.unwrap();
            }
            let mut inner = tx.begin().await.unwrap();
            inner.call(insert(4)).await.unwrap();
            inner.commit().await.unwrap();
            tx.commit().await.unwrap();
        }
        let rows: Vec<i64> = conn
            .call(|c| {
                c.prepare("SELECT x FROM t ORDER BY x")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .await
            .unwrap();
        assert_eq!(rows, vec![2, 4]);
    }

    #[tokio::test]
    async fn a_connection_given_back_mid_transaction_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&dir).await;
        pool.call(|c| c.execute_batch("CREATE TABLE t (x INTEGER)"))
            .await
            .unwrap();
        {
            let mut conn = pool.get().await.unwrap();
            let tx = conn.begin_immediate().await.unwrap();
            std::mem::forget(tx); // no undo queued: the pool's recycle must end it
        }
        let mut conn = pool.get().await.unwrap();
        conn.call(|c| c.execute("INSERT INTO t VALUES (1)", []))
            .await
            .unwrap();
        assert_eq!(count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_cancelled_call_loses_only_its_connection() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&dir).await;
        let mut conn = pool.get().await.unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        {
            let call = conn.call(move |_| {
                started_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                Ok(())
            });
            tokio::pin!(call);
            tokio::select! {
                _ = &mut call => unreachable!(),
                _ = tokio::task::spawn_blocking(move || started_rx.recv().unwrap()) => {}
            }
        }
        go_tx.send(()).unwrap();
        assert!(matches!(conn.call(|_| Ok(())).await, Err(Error::Lost)));
        pool.call(|_| Ok(())).await.unwrap();
    }

    #[tokio::test]
    async fn constraint_errors_keep_their_code() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&dir).await;
        let mut conn = pool.get().await.unwrap();
        conn.call(|c| {
            c.execute_batch(
                "CREATE TABLE p (id TEXT PRIMARY KEY); CREATE TABLE c (p TEXT REFERENCES p (id))",
            )
        })
        .await
        .unwrap();
        let err = conn
            .call(|c| c.execute("INSERT INTO c VALUES ('x')", []))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(rusqlite::ErrorCode::ConstraintViolation));
    }

    #[test]
    fn times_round_trip_and_older_formats_read() {
        let conn = Connection::open_in_memory().unwrap();
        let now = Local::now();
        let back: SqlTime = conn
            .query_row("SELECT ?1", [SqlTime(now)], |r| r.get(0))
            .unwrap();
        assert_eq!(back.0, now);
        let text: String = conn
            .query_row("SELECT ?1", [SqlTime(now)], |r| r.get(0))
            .unwrap();
        assert_eq!(text, now.to_rfc3339_opts(SecondsFormat::AutoSi, false));

        let utc = |s: &str| -> DateTime<Utc> {
            conn.query_row(&format!("SELECT {s}"), [], |r| r.get::<_, SqlTime<Utc>>(0))
                .unwrap()
                .0
        };
        let expected = Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
        assert_eq!(utc("'2026-12-12 10:00:00'"), expected);
        assert_eq!(utc("'2026-12-12 10:00'"), expected);
        assert_eq!(utc("'2026-12-12T10:00:00Z'"), expected);
        assert_eq!(utc("'2026-12-12 11:00:00+01:00'"), expected);
        assert_eq!(utc("'2026-12-12T10:00:00.000+00:00'"), expected);
        assert_eq!(utc(&expected.timestamp().to_string()), expected);
        assert_eq!(
            utc("'2026-12-12'"),
            Utc.with_ymd_and_hms(2026, 12, 12, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn json_is_text() {
        let conn = Connection::open_in_memory().unwrap();
        let text: String = conn
            .query_row("SELECT ?1", [Json(vec![1, 2])], |r| r.get(0))
            .unwrap();
        assert_eq!(text, "[1,2]");
        let back: Json<Vec<i32>> = conn.query_row("SELECT '[3]'", [], |r| r.get(0)).unwrap();
        assert_eq!(back.0, vec![3]);
    }
}
